"""Restore sgrep's full retrieval questions from pinned public dataset artifacts."""
import argparse
import hashlib
import json
from pathlib import Path, PurePosixPath
import re
import tempfile
import urllib.request

from workspace import DATA, PROJECT

CACHE = DATA / "vendor" / "sgrep-datasets"
RECEIPT = PROJECT / "references" / "sgrep" / "benchmarks" / "full-suite"
REPOQA = "repoqa-2024-06-23.json"
COQUERY = "cosqa-retrieval-test-500.json"
COCODE = "code_idx_map.txt"
COCLR = "https://raw.githubusercontent.com/Jun-jie-Huang/CoCLR/14ebcacf9e9bc3e7109102632bc63047876f27d2/data/search/"
ASSETS = {
    REPOQA: (
        "https://github.com/evalplus/repoqa/releases/download/dev-dataset/" + REPOQA,
        "bd3f7cab47283cdeccee20daea31af587b680cf8f9db192ab4da1037730cd6e2",
    ),
    COQUERY: (COCLR + COQUERY, "27d3552b2e7dd86cf9f9a0b3c135e6777d4faafa9c29fb1b9b01ece945974ad6"),
    COCODE: (COCLR + COCODE, "be8a910ca03cb9f1b38a0eba6dc8109eeb8040a40aaba1a467a7b8426d261f3f"),
}


def digest(data):
    return hashlib.sha256(data).hexdigest()


def decode(p):
    return json.loads(p.read_bytes())


def asset(name, fetch):
    url, sha = ASSETS[name]
    path = CACHE / name
    if not path.is_file():
        if not fetch:
            raise FileNotFoundError(f"{name}: use prepare --fetch, or run repoqa_cosqa_data.py --fetch")
        CACHE.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=CACHE, delete=False) as out:
            tmp = Path(out.name)
            try:
                with urllib.request.urlopen(url, timeout=60) as source:
                    while block := source.read(1024 * 1024):
                        out.write(block)
                out.close()
                if digest(tmp.read_bytes()) != sha:
                    raise ValueError(f"unexpected download digest: {name}")
                tmp.replace(path)
            finally:
                tmp.unlink(missing_ok=True)
    data = path.read_bytes()
    if digest(data) != sha:
        raise ValueError(f"cached input digest mismatch: {path}")
    return json.loads(data)


def repo_scope(language, repo):
    return language + "-" + repo["repo"].replace("/", "__")


def repo_sources(fetch):
    for lang, repos in asset(REPOQA, fetch).items():
        for repo in repos:
            yield repo_scope(lang, repo), lang, repo


def repo_hash(files):
    # This is the exact dictionary serializer used in sgrep's replay_latency.py.
    return digest(json.dumps(files, sort_keys=True).encode())


def snippet_name(index):
    if type(index) is not int or not 0 <= index < 6267:
        raise ValueError(f"invalid CoSQA snippet index: {index}")
    return f"snippet-{index:04d}.py"


def snippets(fetch):
    items = asset(COCODE, fetch)
    if len(items) != 6267 or set(items.values()) != set(range(6267)):
        raise ValueError("CoSQA snippet map is incomplete or ambiguous")
    return items


def corpus_ref(name, **fields):
    return {"type": "sgrep-snapshot", "asset": name, "sha256": ASSETS[name][1], **fields}


def catalog(fetch):
    witness = decode(RECEIPT / "latency-replay.json")
    rows = []
    for scope, lang, repo in repo_sources(fetch):
        files = repo["content"]
        sha = repo_hash(files)
        if sha != witness["source_hashes"].get(scope):
            raise ValueError(f"RepoQA snapshot hash mismatch: {scope}")
        corpus = corpus_ref(REPOQA, sourceSha256=sha, sourceRevision=repo["commit_sha"])
        for i, needle in enumerate(repo["needles"]):
            start, end = needle["start_line"], needle["end_line"]
            a, b = needle["start_byte"], needle["end_byte"]
            data = files[needle["path"]].encode()
            if not (0 <= a < b <= len(data) and 0 <= start < end):
                raise ValueError(f"invalid RepoQA Gold span: {scope}/{i}")
            if data[:a].count(b"\n") != start or data[:b].count(b"\n") + 1 != end:
                raise ValueError(f"RepoQA Gold line and byte coordinates disagree: {scope}/{i}")
            data[a:b].decode("utf-8")
            rows.append(dict(suite="repoqa", scope=scope, id=f"{scope}-{i:02d}", language=lang,
                             query=needle["description"], corpus=corpus,
                             gold=dict(path=needle["path"], start=start + 1, end=end, startByte=a, endByte=b)))
    codes = snippets(fetch)
    for q in asset(COQUERY, fetch):
        index = q["retrieval_idx"]
        if q["label"] != 1 or codes.get(q["code"]) != index:
            raise ValueError(f"CoSQA query does not match its positive: {q['idx']}")
        rows.append(dict(suite="cosqa", scope="corpus", id=q["idx"], language="python", query=q["doc"],
                         corpus=corpus_ref(COCODE), gold=dict(path=snippet_name(index), snippetIndex=index)))
    observed = {(r["suite"], r["id"]): r for r in rows}
    expected = {(r["dataset"], r["id"]) for r in decode(RECEIPT / "results.json")["rows"]}
    if len(rows) != len(observed) or set(observed) != expected:
        raise ValueError("Dataset question IDs differ from the published run")
    for case in witness["cases"]:
        row = observed[case["dataset"], case["id"]]
        if row["scope"] != case["scope"] or digest(row["query"].encode()) != case["query_sha256"]:
            raise ValueError(f"Query differs from upstream latency receipt: {case['id']}")
    return rows


def write_sources(root, files):
    root.mkdir()
    for path, content in files:
        relative = PurePosixPath(path)
        if relative.is_absolute() or str(relative) != path or {".", "..", ".git"}.intersection(relative.parts):
            raise ValueError(f"invalid dataset source path: {path}")
        dest = root / relative
        dest.parent.mkdir(parents=True, exist_ok=True)
        with dest.open("xb") as out:
            out.write(content.encode())


def materialize(task, dest, fetch):
    corpus = task["corpus"]
    if task["suite"] == "cosqa":
        if corpus != corpus_ref(COCODE):
            raise ValueError("wrong CoSQA corpus pin")
        write_sources(dest, ((snippet_name(i), text) for text, i in snippets(fetch).items()))
    elif task["suite"] == "repoqa":
        for scope, _, repo in repo_sources(fetch):
            if scope != task["scope"]:
                continue
            files = repo["content"]
            if corpus != corpus_ref(REPOQA, sourceSha256=repo_hash(files), sourceRevision=repo["commit_sha"]):
                raise ValueError("wrong RepoQA snapshot pin")
            write_sources(dest, files.items())
            return
        raise ValueError("unknown RepoQA scope: " + task["scope"])
    else:
        raise ValueError("not an sgrep retrieval suite")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fetch", action="store_true")
    args = parser.parse_args()
    rows = catalog(args.fetch)
    path = CACHE / "catalog.json"
    data = (json.dumps(rows, ensure_ascii=False, separators=(",", ":")) + "\n").encode()
    with tempfile.NamedTemporaryFile(dir=CACHE, delete=False) as out:
        tmp = Path(out.name)
        try:
            out.write(data)
            out.close()
            tmp.replace(path)
        finally:
            tmp.unlink(missing_ok=True)
    print(f"{path}: {len(rows)} queries; SHA256 {digest(data)}")
