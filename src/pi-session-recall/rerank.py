"""Private, offline CPU OpenVINO scorer for the bundled fleet-reranker 19M model."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import sys
from typing import Any

import numpy as np

LIMIT = 512
BUDGET = 2048
BATCH_SIZE = 16
DEFAULT_THREADS = 8
NATIVE_REQUEST_LIMIT = 1024 * 1024
DEFAULT_MODEL_DIR = Path(__file__).resolve().parent / "assets" / "models" / "fleet-reranker-19m"
PINNED_ETTIN_TOKENIZER = {
    "tokenizer.json": "28c5e078e4c52aa37cf0e6de1a212878f3dbd58dd1c70466298efe0b6b86db35",
    "tokenizer_config.json": "2b85302525d8c528a9e1fbaea2733472bd00d4755eae881441c8c52b90e2d600",
}


class InputLimit(Exception):
    pass


def verify_model_dir(model_dir: Path) -> None:
    manifest_path = model_dir / "manifest.json"
    if not manifest_path.is_file():
        raise FileNotFoundError(f"Missing model manifest: {manifest_path}")
    assets = json.loads(manifest_path.read_text(encoding="utf-8")).get("artifact_sha256")
    if not isinstance(assets, dict) or "scorer.onnx" not in assets:
        raise ValueError(f"Malformed artifact_sha256 in {manifest_path}")
    for name, expected in PINNED_ETTIN_TOKENIZER.items():
        if assets.get(name) != expected:
            raise ValueError(f"Unpinned Ettin tokenizer digest for {name} in {manifest_path}")
    for rel_name, expected in assets.items():
        file_path = model_dir / rel_name
        if not file_path.is_file():
            raise FileNotFoundError(f"Missing model artifact: {file_path}")
        with file_path.open("rb") as handle:
            actual = hashlib.file_digest(handle, "sha256").hexdigest()
        if actual != expected:
            raise ValueError(f"SHA-256 mismatch for {file_path}")


def resolve_precision(requested: str, bf16_supported: bool) -> tuple[str, str]:
    req = requested.strip().lower()
    if req in ("auto", "bf16"):
        return ("bf16", "bf16") if bf16_supported else ("fp32", "f32")
    if req in ("fp32", "f32"):
        return "fp32", "f32"
    raise ValueError(f"Unsupported precision '{requested}'; expected 'auto', 'bf16', or 'fp32'")


class Reranker:
    def __init__(self, directory: Path, *, precision: str = "auto", threads: int = DEFAULT_THREADS) -> None:
        import openvino as ov
        from tokenizers import Tokenizer

        if threads <= 0:
            raise ValueError(f"threads must be positive, got {threads}")
        self.model_dir = directory.resolve()
        verify_model_dir(self.model_dir)

        self.tok = Tokenizer.from_file(str(self.model_dir / "tokenizer.json"))
        self.tok.no_padding()
        self.tok.no_truncation()
        tok_cfg = json.loads((self.model_dir / "tokenizer_config.json").read_text(encoding="utf-8"))
        self.cls_id = self.tok.token_to_id(tok_cfg["cls_token"])
        self.pad_id = self.tok.token_to_id(tok_cfg["pad_token"])
        if self.cls_id is None or self.pad_id is None:
            raise ValueError("Tokenizer is missing CLS or PAD token IDs")

        core = ov.Core()
        bf16_ok = "BF16" in core.get_property("CPU", "OPTIMIZATION_CAPABILITIES")
        self.precision, ov_hint = resolve_precision(precision, bf16_ok)
        self.threads = int(threads)
        ov_cfg = {
            "INFERENCE_NUM_THREADS": self.threads,
            "NUM_STREAMS": 1,
            "INFERENCE_PRECISION_HINT": ov_hint,
        }
        self._compiled = core.compile_model(str(self.model_dir / "scorer.onnx"), "CPU", ov_cfg)
        self._out_port = self._compiled.output("logits")

    def encode_pairs(self, query: str, docs: list[str]) -> list[list[int]]:
        if not docs:
            return []
        rows = [enc.ids for enc in self.tok.encode_batch([(query, doc) for doc in docs])]
        if len(rows) != len(docs) or any((not row) or row[0] != self.cls_id for row in rows):
            raise ValueError("Unexpected Ettin tokenizer output")
        if any(len(row) > LIMIT for row in rows):
            raise InputLimit()
        return rows

    def score_pairs(self, pairs: list[list[int]]) -> list[float]:
        scores: list[float] = []
        for start in range(0, len(pairs), BATCH_SIZE):
            chunk = pairs[start : start + BATCH_SIZE]
            width = max(len(row) for row in chunk)
            ids = np.full((len(chunk), width), self.pad_id, dtype=np.int64)
            mask = np.zeros((len(chunk), width), dtype=np.int64)
            for idx, row in enumerate(chunk):
                ids[idx, : len(row)] = row
                mask[idx, : len(row)] = 1
            logits = self._compiled({"input_ids": ids, "attention_mask": mask})[self._out_port]
            if logits.shape != (len(chunk),) or not np.isfinite(logits).all():
                raise ValueError("Nonfinite or malformed OpenVINO reranker logits")
            scores.extend(logits.tolist())
        return scores

    def rank(self, pairs: list[list[int]], centers: list[dict[str, Any]]) -> list[dict[str, Any]]:
        scores = self.score_pairs(pairs)
        return [centers[i] for i in sorted(range(len(centers)), key=lambda i: (-scores[i], i))]

    def count(self, text: str) -> int:
        return len(self.tok.encode(text, add_special_tokens=False).ids) if text else 0


def render(ordered: list[dict[str, Any]], count, cap: int) -> tuple[list[dict[str, Any]], int]:
    output = ""
    selected: list[dict[str, Any]] = []
    sources: dict[str, set[Any]] = {}
    for item in ordered:
        source, entry = item["source"], item["entry"]
        seen = sources.get(source, set())
        if not item.get("passage") or entry in seen or len(seen) == 3:
            continue
        section = output + item["passage"]
        if count(section) > cap:
            continue
        selected.append(item)
        sources.setdefault(source, set()).add(entry)
        output = section
        if len(selected) == 10:
            break
    return selected, count(output)


def allocate(reference: list[dict[str, Any]], wide: list[dict[str, Any]], count) -> dict[str, Any]:
    old, cap = render(reference, count, BUDGET)
    featured: dict[str, dict[str, Any]] = {}
    for item in old:
        featured.setdefault(item["source"], item)
        if len(featured) == 5:
            break
    prefix = list(featured.values())
    chosen, tokens = render(prefix + wide, count, cap)
    if chosen[: len(prefix)] != prefix:
        chosen, tokens = old, cap
    return {"ids": [x["id"] for x in chosen], "tokens": tokens, "cap": cap}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model_dir", nargs="?", type=Path, default=DEFAULT_MODEL_DIR)
    parser.add_argument(
        "--precision",
        default=os.environ.get("METIS_RERANK_PRECISION", os.environ.get("FLEET_RERANKER_PRECISION", "auto")),
        choices=("auto", "bf16", "fp32"),
    )
    parser.add_argument(
        "--threads",
        type=int,
        default=int(os.environ.get("METIS_RERANK_THREADS", os.environ.get("FLEET_RERANKER_THREADS", str(DEFAULT_THREADS)))),
    )
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args(argv)

    scorer = Reranker(args.model_dir, precision=args.precision, threads=args.threads)
    if args.check:
        pairs = scorer.encode_pairs(
            "Which database did we adopt?",
            [
                "We migrated our session store to PostgreSQL for durability.",
                "The weather forecast predicts light rain tomorrow morning.",
            ],
        )
        scores = scorer.score_pairs(pairs)
        ok = len(scores) == 2 and scores[0] > scores[1]
        print(json.dumps({
            "model_dir": str(scorer.model_dir),
            "precision": scorer.precision,
            "threads": scorer.threads,
            "smoke_scores": [round(s, 6) for s in scores],
            "smoke_ok": ok,
        }))
        return 0 if ok else 1

    raw = sys.stdin.buffer.readline(NATIVE_REQUEST_LIMIT + 1)
    if len(raw) > NATIVE_REQUEST_LIMIT:
        raise ValueError("Recall rerank request exceeds 1 MiB limit")
    request = json.loads(raw)
    query, reference, wide = (request[k] for k in ("query", "reference", "wide"))
    if not 0 < len(reference) <= 16 or not 0 < len(wide) <= 64:
        raise ValueError("Unexpected Recall candidate budget")
    try:
        old_pairs = scorer.encode_pairs(query, [item["text"] for item in reference])
        wide_pairs = scorer.encode_pairs(query, [item["text"] for item in wide])
    except InputLimit:
        return 12
    old = scorer.rank(old_pairs, reference)
    new = scorer.rank(wide_pairs, wide)
    print(json.dumps(allocate(old, new, scorer.count)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
