"""List/export the pinned E2E tasks, validate archived ledgers, or stage an offline rerun workspace."""
from collections import Counter
import csv
import hashlib
import json
from math import isclose
from pathlib import Path
import re
import subprocess
import sys

from workspace import DATA, PROJECT, SOURCES

REF = PROJECT / "references" / "sgrep"
ROOT = REF / "benchmarks" / "swe-bench"
HARNESS = ROOT / "harness"
PIN = SOURCES["sgrep"]["revision"]
SAFE = ("instance_id", "repo", "base_commit", "image", "problem_statement", "difficulty")
ARMS = ("ripgrep", "sgrep-pipe", "sgrep", "ck-semantic", "ck-hybrid", "jevgrep", "colgrep", "colgrep-agent")


def require(ok, message):
    if not ok:
        raise ValueError(message)


def read_json(path):
    return json.loads(path.read_bytes())


def rows(name):
    with (ROOT / "results" / name).open(newline="", encoding="utf-8") as f:
        return list(csv.DictReader(f))


def frozen_tasks():
    def git(*args):
        return subprocess.check_output(["git", "-C", REF, *args], text=True).strip()
    require(git("rev-parse", "HEAD") == PIN and not git("status", "--porcelain", "--untracked-files=no"),
            "expected clean sgrep reference at " + PIN)
    frozen = read_json(HARNESS / "frozen-manifest.json")
    require((frozen["tasks"], frozen["attempts"], frozen["repeats"]) == (50, 800, 2), "unexpected frozen study scope")
    for name, expected in frozen["hashes"].items():
        require(hashlib.sha256((HARNESS / name).read_bytes()).hexdigest() == expected, f"frozen source changed: {name}")
    safe = [{k: row[k] for k in SAFE} for row in read_json(HARNESS / "tasks.json")]
    grader = read_json(HARNESS / "selected-evaluator-only.json")
    def identity(row):
        return tuple(row[k] for k in ("instance_id", "repo", "base_commit"))
    require(len(safe) == len(grader) == 50 and len({r["instance_id"] for r in safe}) == 50, "expected 50 distinct tasks")
    require({identity(r) for r in safe} == {identity(r) for r in grader}, "agent and grader task identities differ")
    require(len({r["repo"] for r in safe}) == 12, "unexpected number of SWE-bench repositories")
    return safe, frozen


def select(safe, options):
    chosen = [t for t in safe if options.get("id", t["instance_id"]) == t["instance_id"]]
    take = options.get("take")
    if take is not None:
        require(re.fullmatch("[1-9][0-9]*", take), "--take must be a positive count")
        chosen = chosen[:int(take)]
    require(chosen, "empty SWE-bench Verified selection")
    return chosen


def export(chosen, options, frozen):
    name = options.get("out", "")
    require(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9._-]{0,90}", name), "use --out with a simple new manifest name")
    out = DATA / "manifests" / name
    out.mkdir(parents=True)
    data = (json.dumps(chosen, ensure_ascii=False, indent=2) + "\n").encode()
    (out / "safe-tasks.json").write_bytes(data)
    lock = dict(track="agent", suite="swe-verified", sgrep=PIN, tasks=len(chosen), taskSha256=hashlib.sha256(data).hexdigest(),
                upstreamSafeTaskSha256=frozen["hashes"]["tasks.json"], model=frozen["model"])
    (out / "lock.json").write_text(json.dumps(lock, indent=2) + "\n", encoding="utf-8")
    print(f"{out}: {len(chosen)} agent tasks (no evaluator gold)")


def audit_replay(safe):
    attempts = rows("attempts.csv")
    archived = read_json(ROOT / "results" / "analysis.json")
    task_repo = {r["instance_id"]: r["repo"] for r in safe}
    expected = {(t, arm, str(repeat)) for t in task_repo for arm in ARMS for repeat in (1, 2)}
    actual = {(r["task"], r["arm"], r["repeat"]) for r in attempts}
    require(len(attempts) == len(expected) == 800 and actual == expected and archived["complete"], "incomplete attempt matrix")
    by_attempt = {r["id"]: r for r in attempts}
    require(len(by_attempt) == 800, "duplicate attempt id")
    for row in attempts:
        require(row["repo"] == task_repo[row["task"]] and row["resolved"] in ("0", "1")
                and row["accounting_complete"] in ("True", "False"), "invalid attempt row")
        cost = float(row["api_cost_usd"])
        require(cost >= 0 and isclose(cost, float(row["coding_cost_usd"]) + float(row["retrieval_cost_usd"]), abs_tol=1e-12),
                f"incorrect API cost: {row['id']}")
    statuses = dict(Counter(r["status"] for r in attempts))
    require(statuses == archived["status_counts"], "attempt status counts disagree")
    search_counts = Counter()
    timeouts = Counter()
    for s in rows("searches.csv"):
        ref = by_attempt[s["id"]]
        require(all(s[k] == ref[k] for k in ("task", "arm", "repeat")), "search row belongs to another attempt")
        search_counts[s["arm"]] += 1
        if s["exit_code"] == "124":
            timeouts[s["arm"]] += 1
    published = {r["arm"]: r for r in archived["summary"]}
    report = []
    for arm in ARMS:
        group = [r for r in attempts if r["arm"] == arm]
        actual = dict(arm=arm, attempts=len(group), resolved=sum(int(r["resolved"]) for r in group),
                      mean_api_usd=sum(float(r["api_cost_usd"]) for r in group) / len(group),
                      mean_api_upper_usd=sum(float(r["api_cost_upper_usd"]) for r in group) / len(group),
                      attempt_errors=sum(r["status"] == "error" for r in group), grading_errors=sum(bool(r["grading_error"]) for r in group),
                      incomplete_accounting=sum(r["accounting_complete"] == "False" for r in group),
                      searches=search_counts[arm], search_timeouts=timeouts[arm])
        for k in actual.keys() - {"arm"}:
            require(isclose(actual[k], published[arm][k], rel_tol=1e-12, abs_tol=1e-12), f"archive mismatch: {arm} {k}")
        report.append(actual)
    baseline, pipe = report[:2]
    saving = 100 * (1 - pipe["mean_api_usd"] / baseline["mean_api_usd"])
    published_pair = next(p for p in archived["paired"] if p["arm"] == "sgrep-pipe")
    accuracy_diff = (pipe["resolved"] - baseline["resolved"]) / 100
    require(published_pair["paired_tasks"] == 50 and isclose(accuracy_diff, published_pair["resolved"]["difference"]),
            "published paired accuracy point estimate disagrees")
    require(isclose(saving, -100 * published_pair["api_cost_usd"]["relative_change"]), "published savings mismatch")
    return statuses, report, saving, published_pair["resolved"]["ci95"]


def replay(safe):
    statuses, report, saving, ci = audit_replay(safe)
    print("swe-verified\t50 tasks / 12 repositories\t8 configurations x 2 repeats = 800 archived attempts (not a new run)")
    print("arm\tresolved/attempts\tmean LLM API USD\tsetup/attempt errors\tsearch timeouts\tchart")
    for r in report:
        mean = ("≥" if r["incomplete_accounting"] else "") + f"${r['mean_api_usd']:.5f}"
        chart = "omitted" if r["attempt_errors"] or r["search_timeouts"] else "included"
        row = [r["arm"], f"{r['resolved']}/{r['attempts']}", mean, r["attempt_errors"], r["search_timeouts"], chart]
        print("\t".join(map(str, row)))
    print(f"sgrep-pipe vs ripgrep: {saving:.1f}% less LLM API spend; published paired 95% CI {ci[0]:+.0%} to {ci[1]:+.0%}")
    print("All scheduled attempts are counted: " + json.dumps(statuses, sort_keys=True))


def main(command, options):
    safe, frozen = frozen_tasks()
    if command == "list":
        chosen = select(safe, options)
        print(f"swe-verified\t{len(chosen)}/50 tasks\tAgent E2E (separate track)")
        if options.get("queries"):
            for row in chosen:
                print(json.dumps(row, ensure_ascii=False))
    elif command == "export":
        export(select(safe, options), options, frozen)
    elif command == "replay":
        replay(safe)
    elif command == "prepare":
        name = options.get("out", "")
        require(re.fullmatch("[a-z0-9][a-z0-9-]{0,39}", name), "prepare needs --out with a new lowercase study ID (max 40)")
        out = DATA / "workbench" / "swe-verified" / name
        out.parent.mkdir(parents=True, exist_ok=True)
        out.mkdir(mode=0o700)
        # The upstream script requires a new destination. Keep its output within a private evaluator workspace.
        subprocess.run([sys.executable, "-B", ROOT / "prepare_run.py", out / "harness", "--run-id", name], check=True)
        print("Prepared locally: evaluator-only workspace; no cloud setup, API calls, or grading were run.")
    else:
        raise ValueError("unknown SWE-bench Verified command")


if __name__ == "__main__":
    try:
        main(sys.argv[1], json.load(sys.stdin))
    except (ValueError, OSError, subprocess.CalledProcessError) as e:
        sys.exit(str(e))
