"""Paths shared by the local benchmark data builders."""
import json
import os
from pathlib import Path

CODE = Path(__file__).resolve().parent
PROJECT = CODE.parents[1]
DATA = Path(os.environ.get("UNIFIED_BENCH_DATA", CODE / "data")).resolve()
SOURCES = json.loads((CODE / "sources.json").read_bytes())
