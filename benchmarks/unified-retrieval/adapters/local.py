"""One clean engine instance per corpus; protocol is documented in README.md."""
from contextlib import contextmanager
import functools
import json
import os
from pathlib import Path
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parents[1]


@functools.lru_cache(maxsize=12)
def source(path):
    data = path.read_bytes()
    starts = [0]
    offset = 0
    while (pos := data.find(b"\n", offset)) >= 0:
        offset = pos + 1
        starts.append(offset)
    return data, starts


def location(root, relative, start, end, text):
    path = (root / relative).resolve(strict=True)
    if not path.is_relative_to(root) or not 1 <= start <= end:
        raise ValueError(f"invalid result location: {relative}:{start}-{end}")
    hit = {"path": path.relative_to(root).as_posix(), "start": start, "end": end}
    # Never expand an excerpt to entire lines: that would manufacture Entity hits.
    data, starts = source(path)
    if start <= len(starts) and text:
        a = starts[start - 1]
        b = starts[end] if end < len(starts) else len(data)
        piece = text.encode("utf-8")
        i = data.find(piece, a, b)
        if i >= 0 and data.find(piece, i + 1, b) < 0:
            hit.update(startByte=i, endByte=i + len(piece))
    return hit


@contextmanager
def metis(root, kind):
    binary = Path(os.environ["METIS_BIN"]).resolve(strict=True)
    runtime = Path(os.environ["METIS_RUNTIME"]).resolve(strict=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith("METIS_SEMANTIC_") and k not in {"LD_LIBRARY_PATH", "LD_PRELOAD"}}
    env.update(METIS_SEMANTIC_RUNTIME_DIR=str(runtime), TREE_SITTER_LANGUAGE_PACK_CACHE_DIR=str(runtime / "parsers"), TSLP_OFFLINE="1")

    def search(query, limit):
        cmd = [binary, "--shared-service", "--json", "--metis-protocol", "1", "--model", kind, "-n", str(limit)]
        cmd.extend(("--", query, str(root)))
        proc = subprocess.run(cmd, cwd=root, env=env, capture_output=True, timeout=900)
        if proc.returncode:
            message = proc.stderr.decode(errors="replace").strip()
            if proc.returncode == 2 and message == "semantic: query has no searchable words":
                return {"rejected":message}
            raise RuntimeError(f"semantic exit {proc.returncode}: {message[-900:]}")
        result = json.loads(proc.stdout)
        if result["protocol"] != 1:
            raise ValueError("wrong semantic JSON protocol")
        return {"hits":[location(root, h["path"], h["start"], h["end"], h["content"]) for h in result["results"]]}
    try:
        yield search
    finally:
        subprocess.run([binary, "--service-control", "stop"], env=env, check=True, stdout=sys.stderr, timeout=30)


@contextmanager
def semble(root, kind):
    deps = Path(os.environ["UNIFIED_BENCH_DATA"]) / "vendor/py"
    sys.path[:0] = [str(HERE.parents[1] / "references/semble/src"), str(deps)]
    from semble import SembleIndex
    from semble.types import ContentType
    model = Path(os.environ["SEMBLE_MODEL_DIR"]).resolve(strict=True)
    index = SembleIndex.from_path(root, model_path=str(model), content=ContentType.CODE if kind == "code" else ContentType.DOCS)
    def search(query, limit):
        items = (r.chunk for r in index.search(query, top_k=limit))
        return {"hits":[location(root, c.file_path, c.start_line, c.end_line, c.content) for c in items]}
    yield search


def main():
    body = json.load(sys.stdin)
    root = Path(body["root"]).resolve(strict=True)
    factory = {"metis":metis, "semble":semble}[sys.argv[1]]
    with factory(root, "text" if body["suite"] in ("duretrieval", "beir") else "code") as search:
        for task in body["queries"]:
            start = time.monotonic()
            try:
                record = search(task["query"], body["limit"])
            except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as exc:
                record = {"error":str(exc)}
            print(json.dumps({"id":task["id"], "ms":1000 * (time.monotonic()-start), **record}), flush=True)


if __name__ == "__main__":
    main()
