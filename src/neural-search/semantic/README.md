# Metis Semantic

`semantic` is the Metis CPU search engine for code and text on Linux x64 with glibc 2.39+.
It uses Rust with prepared model and parser assets. See [licensing](LICENSE) and [third-party notices](notices/).

## Code layout

- [`main.rs`](src/main.rs) handles CLI arguments and output. [`service.rs`](src/service.rs) owns the
  shared process, queue and resident encoders. [`request.rs`](src/request.rs) carries cancellation
  and request-local settings, not models.
- [`search.rs`](src/search.rs) coordinates cache hits, rebuilds, scoring, ranking and source checks.
  The warm path treats results as provisional until the complete source snapshot matches. The cold
  path can stop writing an index without restarting document scoring.
- [`models/`](src/models/) contains asset verification and Blink inference; [`models.rs`](src/models.rs)
  selects and loads Blink or Bekko. [`source/`](src/source/) owns discovery, chunking, source snapshots
  and Linux `inotify` scope/ledger watchers ([`source/watch.rs`](src/source/watch.rs)).
- [`index.rs`](src/index.rs) and [`index/`](src/index/) own the on-disk format, resident verified handle
  caching ([`index/resident.rs`](src/index/resident.rs)), scans (including exact Top-200 branch-and-bound
  in [`index/scan/bnb.rs`](src/index/scan/bnb.rs)), record reuse, quota and publication. They do not load
  encoders, control ranking or parse CLI options.

## Retrieval

`--model auto` uses Bekko128 for prose-only scopes, and Blink-Code-16M INT8 for code and mixed scopes.
Explicit `text` and `code` select the same engines regardless of scope. Every in-scope chunk is scored
with 75% semantic / 25% BM25 fusion, including exact identifier priority in the native candidate order.
No ANN, FFF prefilter or frecency enters semantic search.

Lexical queries and document counts share the same term rules. ASCII inputs scan letter and digit
runs directly while preserving CamelCase boundaries; non-ASCII inputs retain Unicode casing and
word matching. Both paths apply the same stop words and keep path terms in document counts.

Blink can tokenize plain ASCII directly for compatible BERT WordPiece assets. It uses the same
vocabulary, segmentation and truncation; other inputs or tokenizer configurations use the full tokenizer.
The optimization does not change vector arithmetic, cache format or ranking.

On x86-64 with AVX2 and AVX-VNNI, Blink uses exact integer accumulation for eligible INT8 inputs.
Other CPUs and longer inputs accumulate in FP32. Both paths use the same embedding representation.
See [the pooling decision](../../../docs/decisions.md#blink-int8-的精确池化).

Guarded A reranks the code head from the first 50 native candidates. It locks its first two, reserves
one representative per file, and admits up to four similarly scored new files only when there is
proof that a retained excerpt covers at least 80% of a displaced excerpt's bytes. Queries explicitly
looking for tests lift only the test-path penalty. Unselected candidates keep native order. Explained
scores describe the native fusion; the displayed order reflects the rerank. Text and requests supplying
ripgrep matches keep native ordering. See [the decision record](../../../docs/decisions.md#semantic-的资产身份与代码重排).

## CLI and shared service

Metis installation and update prepare the runtime; normal users do not need a compiler or Python.
`METIS_SEMANTIC_RUNTIME_DIR` can select a trusted independent bundle. A prepared bundle contains `bin/metis_semantic`,
parser assets and a catalog for `bekko128` and `blink-code`.
`--check-runtime` loads and scores both models offline before a new installation is selected.
On unsupported platforms only semantic is unavailable.

```sh
"$METIS_SEMANTIC_RUNTIME_DIR/bin/metis_semantic" --shared-service --json 'query' /path/to/repository
"$METIS_SEMANTIC_RUNTIME_DIR/bin/metis_semantic" --service-control status
"$METIS_SEMANTIC_RUNTIME_DIR/bin/metis_semantic" --service-control stop
```

One private Unix-socket service per UID/canonical HOME lazily keeps the two encoders, a bounded LRU
of verified read-only index leases (up to four scopes and 64 MiB mapped bytes), and Linux `inotify`
scope watchers resident. At most three searches run at once; warm scoring and status keep up to four
compute lanes per request, while large cold Code builds adaptively scale up to 16 worker lanes divided
across active requests. Excess requests wait in a bounded FIFO. The Node.js host client connects
directly over Protocol v2 Unix-domain RPC after verifying socket ownership, permissions and binary
environment identity, and falls back transparently to spawning the CLI when no matching daemon is
running. Use the standalone CLI for `--stdin`, `--rg-json` or `--cache-dir`.
Cancellation stops only the request. The service exits after the queue and active work drain and
the idle timeout expires. Use `--service-control stop` to drain the service before replacing it manually.

Ordinary CLI JSON is a result array. `--json --metis-protocol 1` emits
`{protocol:1,results:[...]}` and treats an empty result as success. See
[the search guide](../../../docs/features/neural-search.md#语义搜索) for Pi request and output limits.

## Corpus cache

Complete indexes store file positions, source fragments, lexical statistics and one FP16 vector per
chunk. Blink stores 256 values without padding, while Bekko stores 128 values and its inverse norm.
Cached Blink scoring expands FP16 values in batches and preserves the coordinate order of both
floating-point accumulations. On CPUs with AVX2, F16C and FMA, cached code searches can use exact
Top-200 branch-and-bound. Traced and ripgrep-augmented searches score every vector exactly.
The columnar index stores 64-byte-aligned vectors, an inverted term index, source snapshots and
64 KiB Zstd excerpt blocks. Ordinary warm queries decompress only ranked excerpts; identifier
queries can filter blocks by postings without losing matches. The service keeps up to 64 MiB mapped
across resident hits. Larger indexes release consumed pages incrementally. Unreadable indexes are rebuilt from source.

Cache hits are provisional until the current complete source snapshot matches. In the shared daemon,
Linux `inotify` watchers armed before a full verified snapshot validate unchanged scopes incrementally
(re-hashing only modified regular files on in-place writes and falling back to full SHA-256 on
directory, ignore-file, overflow or cap events); standalone CLI runs and watcher fallbacks overlap
in-process `ignore` discovery and SHA-256 verification with index open and scoring. Cold Blink
indexing uses a bounded single-pass parallel pipeline (with adaptive lane scaling, parallel metadata
stat and single exact-size reservation). When rebuilding a source-changed code
scope, the request can reuse scores of unchanged records or records with the same normalized content
under the same raw path. This does not change current document statistics or ranking. Reuse never
crosses a query, scope or verified artifact; ambiguous paths or corrupt records fall back to complete
evaluation.

`[neuralSearch.semantic].cacheBudgetMiB` permits 256, 512 and 1024 (default 512). One private ledger
per canonical HOME covers registered corpus cache roots; model assets are outside the corpus quota.
Writers hold quota locks only for admission and publication, never for model encoding. Allocated
blocks, reader leases and in-flight writes count toward the limit. Eviction reclaims idle indexes
without waiting on readers. A recoverable writer failure stops publication and the same request
continues scoring, without replaying its encodes. Index headers, records and the storage
transaction are defined in [`index/`](src/index/) and [`index.rs`](src/index.rs); source proofs live
in [`source/snapshot.rs`](src/source/snapshot.rs).

## Prepared assets and maintainers

The bundle catalog pins model revisions and file checksums. The engine verifies prepared files and
reuses receipts only while the file identities match. Only the installer downloads model assets;
a standalone bundle with missing or damaged files must be prepared again.

Build with the Rust toolchain from `Cargo.toml` and stage the resulting `target/release/metis_semantic`
as `bin/metis_semantic` alongside the parsers, notices and prepared Bekko assets. Stage the original
[license](LICENSE) as `notices/semantic-upstream-LICENSE`. From the repository root:

```sh
cargo build --locked --release --manifest-path src/neural-search/semantic/Cargo.toml
node scripts/prepare-semantic-blink.mjs --source "$BLINK_SNAPSHOT" --runtime "$STAGED_RUNTIME"
node scripts/build-semantic-assets.mjs --runtime "$STAGED_RUNTIME" --release "$RELEASE_TAG" --output "$ASSET_DIR"
```

`$BLINK_SNAPSHOT` must match the [Blink preparation manifest](manifests/blink-code.json) and include
the upstream model card. The staged output includes engine and changed-model archives and a
candidate distribution. Unchanged model assets retain their URLs. Only select the candidate
distribution after its release URLs are available and verified.

## Diagnostics

- `METIS_SEMANTIC_STAGE_TIMINGS_PATH`: cache phases, encode and complete-scope counters. A warm hit has no
  document encodes and still scores every chunk.
- `METIS_SEMANTIC_SERVICE_INFO_PATH`: timing, model loads and the service PID.
- `METIS_SEMANTIC_RETRIEVAL_TRACE_PATH`: native candidate lanes, final IDs and source verification status.
  Traces add work and should stay outside the scope.

See [the benchmarks](../../../benchmarks/README.md) for cross-engine retrieval checks and
[optimization history](OPTIMIZATION_HISTORY.md) for previous implementations and their evidence.
