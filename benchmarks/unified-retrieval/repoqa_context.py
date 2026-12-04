"""Ground observed RepoQA excerpts in the corpus, then measure their o200k line costs."""
import bisect
from functools import lru_cache
import hashlib
import json
from pathlib import Path
import sys
from importlib.metadata import version

from workspace import DATA

CACHE = DATA / "vendor" / "tiktoken"
ENCODING_SHA = "446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d"
ENCODING_NAME = "fb374d419588a4632f3f557e76b4b70aebbca790"


def observe(root, batches):
    from os import environ
    import tiktoken

    if version("tiktoken") != "0.13.0":
        raise RuntimeError("RepoQA context scoring requires tiktoken==0.13.0 in BENCH_PYTHON")
    asset = CACHE / ENCODING_NAME
    if not asset.is_file() or hashlib.sha256(asset.read_bytes()).hexdigest() != ENCODING_SHA:
        raise RuntimeError("Missing or changed o200k tokenizer asset; see REPOQA-COSQA.md")
    environ["TIKTOKEN_CACHE_DIR"] = str(CACHE)
    encoding = tiktoken.get_encoding("o200k_base")

    @lru_cache(maxsize=128)
    def source(path):
        data = (root / path).read_bytes()
        starts = [0]
        for line in data.split(b"\n"):
            starts.append(starts[-1] + len(line) + 1)
        return data, starts

    def measure(hits):
        seen, sequence, complete = set(), bytearray(), []
        unknown = False
        for rank, hit in enumerate(hits):
            if "startByte" not in hit or "start" not in hit:
                unknown = True
                break
            a, b = hit["startByte"], hit["endByte"]
            data, starts = source(hit["path"])
            if not 0 <= a < b <= len(data):
                raise ValueError("Excerpt extends past source file")
            first, last = bisect.bisect_right(starts, a) - 1, bisect.bisect_right(starts, b - 1) - 1
            if not hit["start"] <= first + 1 <= last + 1 <= hit["end"]:
                raise ValueError("Excerpt byte offsets disagree with source lines")
            for i in range(first, last + 1):
                identity = (hit["path"], i)
                if identity in seen:
                    continue
                seen.add(identity)
                lo, hi = starts[i], min(starts[i + 1], len(data))
                left, right = max(a, lo), min(b, hi)
                whole = left == lo and (right == hi or (right == hi - 1 and data[right:hi] == b"\n"))
                # Restore only a verified line's ending separator, never missing source text.
                sequence.extend(data[lo:hi] if whole else data[left:right])
                if whole:
                    complete.append([rank, i + 1, len(sequence)])
        tokens = encoding.encode_ordinary(sequence.decode())
        cutoffs = [len(encoding.decode_bytes(tokens[:budget])) if not unknown or len(tokens) > budget else None
                   for budget in (2000, 8000)]
        return {"cutoffs": cutoffs, "complete": complete}

    return [measure(hits) for hits in batches]


if __name__ == "__main__":
    print(json.dumps(observe(Path(sys.argv[1]), json.load(sys.stdin)), separators=(",", ":")))
