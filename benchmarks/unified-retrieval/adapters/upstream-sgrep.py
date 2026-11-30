"""Invoke upstream sgrep with an isolated, scope-local index."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from local import location

NO_TERMS = "sgrep: query has no searchable words"


def search(binary, env, root, model, query, limit):
    args = [binary, "--json", "--model", model, "-n", str(limit), "--", query, root]
    proc = subprocess.run(args, cwd=root, env=env, capture_output=True, timeout=900)
    message = proc.stderr.decode("utf-8", errors="replace").strip()
    if proc.returncode == 2 and message == NO_TERMS:
        return {"rejected": message}
    if proc.returncode not in (0, 1):
        raise RuntimeError(f"sgrep exit {proc.returncode}: {message[-900:]}")
    rows = json.loads(proc.stdout)
    if not isinstance(rows, list) or len(rows) > limit:
        raise ValueError("sgrep --json returned an invalid result list")
    return {"hits": [location(root, row["path"], row["start"], row["end"], row["content"]) for row in rows]}


def main():
    request = json.load(sys.stdin)
    root = Path(request["root"]).resolve(strict=True)
    model = "text" if request["suite"] in {"duretrieval", "beir"} else "code"
    limit = request["limit"]
    if type(limit) is not int or limit < 1:
        raise ValueError("result limit must be a positive integer")

    binary = Path(os.environ["BENCH_SGREP_BIN"])
    assets = Path(os.environ["BENCH_SGREP_ASSETS"])
    private = ("SGREP_", "HF_", "HUGGINGFACE_", "TREE_SITTER_")
    env = {k: v for k, v in os.environ.items() if not k.startswith(private)}
    with tempfile.TemporaryDirectory(prefix="upstream-sgrep-") as index:
        env.update(
            HF_HUB_OFFLINE="1",
            TSLP_OFFLINE="1",
            HF_HUB_CACHE=str(assets / "hub"),
            TREE_SITTER_LANGUAGE_PACK_CACHE_DIR=str(assets),
            SGREP_CACHE_DIR=index,
            SGREP_CACHE_MAX_BYTES=str(4 * 1024 ** 3),
        )
        for task in request["queries"]:
            started = time.monotonic()
            try:
                record = search(binary, env, root, model, task["query"], limit)
            except (OSError, ValueError, KeyError, RuntimeError, subprocess.TimeoutExpired) as exc:
                record = {"error": str(exc)}
            print(json.dumps({"id": task["id"], "ms": (time.monotonic() - started) * 1000, **record}), flush=True)


if __name__ == "__main__":
    main()
