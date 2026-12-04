//! Bounded parallel single-pass cold pipeline for Code indexing and scope scanning.
use crate::{
    Result,
    digest::sha256,
    index::ScopeIndexWriter,
    lexical::{self, ExactIdentifierMatcher, has_unicode_boundary_hazard},
    models::{CODE_EMBEDDING_DIMENSION, ModelChoice, blink},
    request,
    search::{
        corpus::{Corpus, CorpusBuilder, source_read_error},
        scoring::Scorer,
    },
    source::{self, SourceContents, splitter},
};
use half::f16;
use std::{
    collections::VecDeque,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
};

pub(in crate::search) const PARALLEL_MIN_FILES: usize = 4;
const PARALLEL_STAT_MIN_FILES: usize = 128;
const STAT_CHUNK_FILES: usize = 64;
const SMALL_SCOPE_MAX_FILES: usize = 128;
const MEDIUM_SCOPE_MAX_FILES: usize = 256;
const MAX_INFLIGHT_BYTES: usize = 4 * 1024 * 1024;
const MAX_INFLIGHT_BYTES_CAP: usize = 8 * 1024 * 1024;
const OVERSIZED_FILE_BYTES: usize = 1024 * 1024;
const BATCH_MAX_FILES: usize = 16;
const BATCH_MAX_BYTES: usize = 256 * 1024;
const BATCH_MAX_BYTES_WIDE: usize = 128 * 1024;
const WINDOW_BATCHES_PER_LANE: usize = 4;
const ARENA_RETAIN_STR_BYTES: usize = 512 * 1024;
const ARENA_RETAIN_POSTINGS: usize = 16_384;
const ARENA_RETAIN_VECTORS: usize = 1024;
const ARENA_RETAIN_CHUNKS: usize = 1024;
const ARENA_RETAIN_FILES: usize = 64;
const PROBE_SMALL_MAX_BYTES: u64 = 64 * 1024;
const PROBE_SMALL_LIMIT: usize = 64;
const PROBE_LARGE_LIMIT: usize = 4;

fn desired_lanes_for(file_count: usize, max_threads: usize) -> usize {
    if file_count < PARALLEL_MIN_FILES || max_threads <= 1 {
        return 1;
    }
    let scope_cap = if file_count <= SMALL_SCOPE_MAX_FILES {
        4
    } else if file_count <= MEDIUM_SCOPE_MAX_FILES {
        8
    } else {
        max_threads
    };
    max_threads.min(scope_cap).min(file_count).max(1)
}

fn probe_one(root: &Path, name: &Path) -> Result<Option<bool>> {
    request::check()?;
    let relative = name.strip_prefix(".").unwrap_or(name);
    let Ok(bytes) = std::fs::read(root.join(relative)) else {
        return Ok(None);
    };
    if bytes.contains(&0) {
        return Ok(Some(false));
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(Some(splitter::has_chunks(&text, relative)))
}

/// Confirm before opening Blink that the scope will resolve to `ModelKind::Code` with >= 1 chunk.
/// Falls back to two-pass on read failures so errors keep exact sorted-file ordering.
pub(in crate::search) fn probe_code_candidate(
    root: &Path,
    names: &[PathBuf],
    choice: ModelChoice,
) -> Result<bool> {
    if matches!(choice, ModelChoice::Text) {
        return Ok(false);
    }
    let require_non_prose = matches!(choice, ModelChoice::Auto);
    let mut small_checked = 0usize;
    for name in names {
        if small_checked >= PROBE_SMALL_LIMIT {
            break;
        }
        let relative = name.strip_prefix(".").unwrap_or(name);
        if !splitter::is_code(relative) {
            continue;
        }
        if require_non_prose && source::is_prose(&relative.to_string_lossy()) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(root.join(relative)) else {
            return Ok(false);
        };
        if meta.len() == 0 || meta.len() > PROBE_SMALL_MAX_BYTES {
            continue;
        }
        small_checked += 1;
        match probe_one(root, name)? {
            Some(true) => return Ok(true),
            Some(false) => {}
            None => return Ok(false),
        }
    }
    let mut large_checked = 0usize;
    for name in names {
        if small_checked >= PROBE_SMALL_LIMIT && large_checked >= PROBE_LARGE_LIMIT {
            break;
        }
        let relative = name.strip_prefix(".").unwrap_or(name);
        if require_non_prose && source::is_prose(&relative.to_string_lossy()) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(root.join(relative)) else {
            return Ok(false);
        };
        let len = meta.len();
        if len == 0 {
            continue;
        }
        if len <= PROBE_SMALL_MAX_BYTES {
            if small_checked >= PROBE_SMALL_LIMIT || splitter::is_code(relative) {
                continue;
            }
            small_checked += 1;
        } else {
            if large_checked >= PROBE_LARGE_LIMIT {
                continue;
            }
            large_checked += 1;
        }
        match probe_one(root, name)? {
            Some(true) => return Ok(true),
            Some(false) => {}
            None => return Ok(false),
        }
    }
    Ok(false)
}

#[derive(Clone, Copy)]
struct CodeTarget<'a> {
    encoder: &'a blink::Encoder,
    query: &'a [f32; CODE_EMBEDDING_DIMENSION],
    pack_records: &'a AtomicBool,
}

#[derive(Default)]
struct BatchArena {
    content: String,
    terms: String,
    postings: Vec<(u32, u32, usize)>,
    vectors: Vec<[f16; CODE_EMBEDDING_DIMENSION]>,
    chunks: Vec<ChunkWork>,
}

impl BatchArena {
    fn clear(&mut self) {
        self.content.clear();
        self.terms.clear();
        self.postings.clear();
        self.vectors.clear();
        self.chunks.clear();
    }
}

struct Precounted {
    content_start: usize,
    content_len: usize,
    postings_start: usize,
    postings_len: usize,
    vector_idx: usize,
    hazard: bool,
}

struct ChunkWork {
    start: usize,
    end: usize,
    length: usize,
    matches: Vec<(usize, usize)>,
    exact: bool,
    score: f64,
    tokens: usize,
    precounted: Option<Precounted>,
}

struct FileWork {
    digest: [u8; 32],
    peak_bytes: usize,
    binary: bool,
    chunks_start: usize,
    chunks_len: usize,
}

struct BatchJob {
    batch_id: usize,
    range: Range<usize>,
    estimated_bytes: usize,
}

struct CompletedBatch {
    batch_id: usize,
    range: Range<usize>,
    estimated_bytes: usize,
    files: Vec<Result<FileWork>>,
    arena: BatchArena,
}

#[allow(clippy::too_many_arguments)]
fn process_file(
    root: &Path,
    name: &Path,
    path_buf: &mut PathBuf,
    terms: &[String],
    matcher: &mut lexical::QueryMatcher<'_>,
    pattern: Option<&ExactIdentifierMatcher>,
    code: Option<CodeTarget<'_>>,
    text_scratch: &mut String,
    arena: &mut BatchArena,
) -> Result<FileWork> {
    request::check()?;
    let relative = name.strip_prefix(".").unwrap_or(name);
    path_buf.clear();
    path_buf.push(root);
    path_buf.push(relative);
    let bytes = std::fs::read(&*path_buf).map_err(|error| source_read_error(error.into()))?;
    let digest = sha256(&bytes);
    let mut peak_bytes = bytes.capacity();
    if bytes.contains(&0) {
        return Ok(FileWork {
            digest,
            peak_bytes,
            binary: true,
            chunks_start: arena.chunks.len(),
            chunks_len: 0,
        });
    }
    let source = SourceContents::from_text_bytes(bytes, digest);
    peak_bytes = peak_bytes.max(source.resident_bytes());
    let ranges = splitter::ranges(&source.text, relative, &source.starts)?;
    let display = relative.to_string_lossy();
    let chunks_start = arena.chunks.len();
    arena.chunks.reserve(ranges.len());
    let mut prev_range = None;
    for (start, end) in ranges {
        request::check()?;
        let (start, end) = (start.max(1), end.min(source.lines()));
        if start > end || prev_range == Some((start, end)) {
            continue;
        }
        prev_range = Some((start, end));
        let content = source.part(start, end)?;
        let exact = pattern.is_some_and(|p| p.is_match(content));
        let (length, matches, score, tokens, precounted) = if let Some(target) = code {
            let (vector, tokens) = target.encoder.encode_pair(&display, content)?;
            let rounded = blink::stored(&vector);
            let score = blink::cached_cosine(&rounded, target.query);
            if target.pack_records.load(Ordering::Relaxed) {
                let content_start = arena.content.len();
                arena.content.push_str(content);
                let postings_start = arena.postings.len();
                let (length, matches) = lexical::with_borrowed_term_counts(
                    &display,
                    content,
                    text_scratch,
                    |counts, words| {
                        let matches: Vec<(usize, usize)> = terms
                            .iter()
                            .enumerate()
                            .filter_map(|(id, term)| {
                                counts.get(term.as_str()).map(|&count| (id, count))
                            })
                            .collect();
                        arena.postings.reserve(counts.len());
                        for (&word, &tf) in counts {
                            let off = arena.terms.len();
                            arena.terms.push_str(word);
                            arena.postings.push((off as u32, word.len() as u32, tf));
                        }
                        (words, matches)
                    },
                );
                let vector_idx = arena.vectors.len();
                arena.vectors.push(rounded);
                let pre = Precounted {
                    content_start,
                    content_len: content.len(),
                    postings_start,
                    postings_len: arena.postings.len() - postings_start,
                    vector_idx,
                    hazard: has_unicode_boundary_hazard(content),
                };
                (length, matches, score, tokens, Some(pre))
            } else {
                let (length, matches) = matcher.match_document(&display, content);
                (length, matches, score, tokens, None)
            }
        } else {
            let (length, matches) = matcher.match_document(&display, content);
            (length, matches, 0.0, 0, None)
        };
        arena.chunks.push(ChunkWork {
            start,
            end,
            length,
            matches,
            exact,
            score,
            tokens,
            precounted,
        });
    }
    let chunks_len = arena.chunks.len() - chunks_start;
    Ok(FileWork {
        digest,
        peak_bytes,
        binary: false,
        chunks_start,
        chunks_len,
    })
}

struct QueueState {
    jobs: VecDeque<BatchJob>,
    closed: bool,
}

struct JobQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

impl JobQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn push(&self, job: BatchJob) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.jobs.push_back(job);
        self.ready.notify_one();
    }

    fn finish(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.ready.notify_all();
    }

    fn abort(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.jobs.clear();
        state.closed = true;
        self.ready.notify_all();
    }

    fn pop(&self) -> Option<BatchJob> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = state.jobs.pop_front() {
                return Some(job);
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct JobGuard<'a> {
    done_tx: &'a mpsc::Sender<CompletedBatch>,
    queue: &'a JobQueue,
    job: Option<BatchJob>,
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        if let Some(job) = self.job.take() {
            self.queue.abort();
            let _ = self.done_tx.send(CompletedBatch {
                batch_id: job.batch_id,
                range: job.range,
                estimated_bytes: job.estimated_bytes,
                files: vec![Err("cold indexing worker panicked".into())],
                arena: BatchArena::default(),
            });
        }
    }
}

struct ArenaPool {
    free: Mutex<Vec<(BatchArena, Vec<Result<FileWork>>)>>,
    max_cached: usize,
}

impl ArenaPool {
    fn new(max_cached: usize) -> Self {
        Self {
            free: Mutex::new(Vec::with_capacity(max_cached)),
            max_cached,
        }
    }

    fn take(&self, files_cap: usize) -> (BatchArena, Vec<Result<FileWork>>) {
        match self.free.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            Some(pair) => pair,
            None => (BatchArena::default(), Vec::with_capacity(files_cap)),
        }
    }

    fn recycle(&self, mut arena: BatchArena, mut files: Vec<Result<FileWork>>) {
        if arena.content.capacity() > ARENA_RETAIN_STR_BYTES
            || arena.terms.capacity() > ARENA_RETAIN_STR_BYTES
            || arena.postings.capacity() > ARENA_RETAIN_POSTINGS
            || arena.vectors.capacity() > ARENA_RETAIN_VECTORS
            || arena.chunks.capacity() > ARENA_RETAIN_CHUNKS
            || files.capacity() > ARENA_RETAIN_FILES
        {
            return;
        }
        arena.clear();
        files.clear();
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        if free.len() < self.max_cached {
            free.push((arena, files));
        }
    }
}

struct StatPhase {
    sizes: Vec<AtomicUsize>,
    next: AtomicUsize,
    aborted: AtomicBool,
    remaining: Mutex<usize>,
    done: Condvar,
}

impl StatPhase {
    fn new(file_count: usize, participants: usize) -> Self {
        Self {
            sizes: (0..file_count).map(|_| AtomicUsize::new(0)).collect(),
            next: AtomicUsize::new(0),
            aborted: AtomicBool::new(false),
            remaining: Mutex::new(participants),
            done: Condvar::new(),
        }
    }

    fn run_worker(&self, root: &Path, names: &[PathBuf], path_buf: &mut PathBuf) {
        struct DoneGuard<'a>(&'a StatPhase);
        impl Drop for DoneGuard<'_> {
            fn drop(&mut self) {
                let mut rem = self.0.remaining.lock().unwrap_or_else(|e| e.into_inner());
                *rem = rem.saturating_sub(1);
                if *rem == 0 {
                    self.0.done.notify_all();
                }
            }
        }
        let _guard = DoneGuard(self);
        loop {
            if self.aborted.load(Ordering::Relaxed) || request::check().is_err() {
                self.aborted.store(true, Ordering::Relaxed);
                return;
            }
            let start = self.next.fetch_add(STAT_CHUNK_FILES, Ordering::Relaxed);
            if start >= names.len() {
                return;
            }
            let end = (start + STAT_CHUNK_FILES).min(names.len());
            for (idx, name) in names[start..end].iter().enumerate() {
                let relative = name.strip_prefix(".").unwrap_or(name);
                path_buf.clear();
                path_buf.push(root);
                path_buf.push(relative);
                let sz = match std::fs::metadata(&*path_buf) {
                    Ok(meta) => usize::try_from(meta.len()).unwrap_or(usize::MAX),
                    Err(_) => 0,
                };
                self.sizes[start + idx].store(sz, Ordering::Relaxed);
            }
        }
    }

    fn wait(&self) {
        let mut rem = self.remaining.lock().unwrap_or_else(|e| e.into_inner());
        while *rem > 0 {
            rem = self.done.wait(rem).unwrap_or_else(|e| e.into_inner());
        }
    }
}

fn stream_scope(
    root: &Path,
    names: &[PathBuf],
    terms: &[String],
    pattern: Option<&ExactIdentifierMatcher>,
    code: Option<CodeTarget<'_>>,
    mut on_file: impl FnMut(usize, FileWork, &mut BatchArena) -> Result<()>,
) -> Result<usize> {
    let lanes = desired_lanes_for(names.len(), request::cold_computing_threads());
    if lanes <= 1 || names.len() < PARALLEL_MIN_FILES {
        let mut path_buf = PathBuf::new();
        let mut matcher = lexical::QueryMatcher::new(terms);
        let mut text_scratch = String::new();
        let mut arena = BatchArena::default();
        let mut live_peak = 0usize;
        for (index, name) in names.iter().enumerate() {
            arena.clear();
            let work = process_file(
                root,
                name,
                &mut path_buf,
                terms,
                &mut matcher,
                pattern,
                code,
                &mut text_scratch,
                &mut arena,
            )?;
            live_peak = live_peak.max(work.peak_bytes);
            on_file(index, work, &mut arena)?;
        }
        return Ok(live_peak);
    }

    let queue = JobQueue::new();
    let arenas = ArenaPool::new(lanes * 2);
    let stat_phase = (names.len() >= PARALLEL_STAT_MIN_FILES)
        .then(|| StatPhase::new(names.len(), lanes));
    let (done_tx, done_rx) = mpsc::channel::<CompletedBatch>();
    let context = request::current();

    thread::scope(|scope| -> Result<usize> {
        let mut handles = Vec::with_capacity(lanes);
        for _ in 0..lanes {
            let queue = &queue;
            let arenas = &arenas;
            let stat_phase = stat_phase.as_ref();
            let done_tx = done_tx.clone();
            let context = context.clone();
            let handle = match thread::Builder::new()
                .name("semantic-cold".into())
                .spawn_scoped(scope, move || {
                    let run = || {
                        let mut path_buf = PathBuf::new();
                        if let Some(stat) = stat_phase {
                            stat.run_worker(root, names, &mut path_buf);
                        }
                        let mut matcher = lexical::QueryMatcher::new(terms);
                        let mut text_scratch = String::new();
                        while let Some(job) = queue.pop() {
                            let range = job.range.clone();
                            let mut guard = JobGuard {
                                done_tx: &done_tx,
                                queue,
                                job: Some(job),
                            };
                            let (mut arena, mut files) = arenas.take(range.len());
                            for index in range {
                                let outcome = process_file(
                                    root,
                                    &names[index],
                                    &mut path_buf,
                                    terms,
                                    &mut matcher,
                                    pattern,
                                    code,
                                    &mut text_scratch,
                                    &mut arena,
                                );
                                let failed = outcome.is_err();
                                files.push(outcome);
                                if failed {
                                    break;
                                }
                            }
                            let job = guard.job.take().expect("active job");
                            if done_tx
                                .send(CompletedBatch {
                                    batch_id: job.batch_id,
                                    range: job.range,
                                    estimated_bytes: job.estimated_bytes,
                                    files,
                                    arena,
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                    };
                    match context {
                        Some(ctx) => request::enter(ctx, run),
                        None => run(),
                    }
                }) {
                Ok(handle) => handle,
                Err(error) => {
                    if let Some(stat) = stat_phase.as_ref() {
                        stat.aborted.store(true, Ordering::Relaxed);
                    }
                    queue.abort();
                    return Err(error.into());
                }
            };
            handles.push(handle);
        }
        drop(done_tx);

        let batch_max_files = (names.len() / (lanes * 4)).clamp(1, BATCH_MAX_FILES);
        let batch_max_bytes = if lanes > 4 {
            BATCH_MAX_BYTES_WIDE
        } else {
            BATCH_MAX_BYTES
        };
        let max_inflight_bytes = (lanes * 512 * 1024).clamp(MAX_INFLIGHT_BYTES, MAX_INFLIGHT_BYTES_CAP);
        let window_cap = lanes * WINDOW_BATCHES_PER_LANE;
        struct CommitWindow {
            reorder: Vec<Option<CompletedBatch>>,
            next_commit: usize,
            in_flight_batches: usize,
            in_flight_bytes: usize,
            live_peak: usize,
        }
        impl CommitWindow {
            fn drain_ready(&mut self, done_rx: &mpsc::Receiver<CompletedBatch>) {
                let cap = self.reorder.len();
                while let Ok(more) = done_rx.try_recv() {
                    let slot = more.batch_id % cap;
                    self.reorder[slot] = Some(more);
                }
            }
            fn commit_one(
                &mut self,
                arenas: &ArenaPool,
                on_file: &mut impl FnMut(usize, FileWork, &mut BatchArena) -> Result<()>,
            ) -> Result<bool> {
                let cap = self.reorder.len();
                let Some(mut batch) = self.reorder[self.next_commit % cap].take() else {
                    return Ok(false);
                };
                self.in_flight_batches -= 1;
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(batch.estimated_bytes);
                for (offset, outcome) in batch.files.drain(..).enumerate() {
                    request::check()?;
                    let work = outcome?;
                    self.live_peak = self.live_peak.max(work.peak_bytes);
                    on_file(batch.range.start + offset, work, &mut batch.arena)?;
                }
                arenas.recycle(batch.arena, batch.files);
                self.next_commit += 1;
                Ok(true)
            }
            fn receive(
                &mut self,
                done_rx: &mpsc::Receiver<CompletedBatch>,
                arenas: &ArenaPool,
                on_file: &mut impl FnMut(usize, FileWork, &mut BatchArena) -> Result<()>,
                drain_all_contiguous: bool,
            ) -> Result<()> {
                let cap = self.reorder.len();
                self.drain_ready(done_rx);
                if self.reorder[self.next_commit % cap].is_none() {
                    let first = done_rx.recv().map_err(|_| "cold indexing worker stopped")?;
                    let slot = first.batch_id % cap;
                    self.reorder[slot] = Some(first);
                    self.drain_ready(done_rx);
                }
                request::check()?;
                if drain_all_contiguous {
                    while self.commit_one(arenas, on_file)? {}
                } else {
                    self.commit_one(arenas, on_file)?;
                }
                Ok(())
            }
            fn push_in_flight(&mut self, bytes: usize) {
                self.in_flight_batches += 1;
                self.in_flight_bytes = self.in_flight_bytes.saturating_add(bytes);
                self.live_peak = self.live_peak.max(self.in_flight_bytes);
            }
        }
        let mut window = CommitWindow {
            reorder: (0..window_cap).map(|_| None).collect(),
            next_commit: 0,
            in_flight_batches: 0,
            in_flight_bytes: 0,
            live_peak: 0,
        };
        let mut next_dispatch = 0usize;
        let mut next_batch_id = 0usize;
        let mut stat_path = PathBuf::new();
        let mut next_size: Option<usize> = None;

        let run = (|| -> Result<usize> {
            if let Some(stat) = stat_phase.as_ref() {
                stat.wait();
                request::check()?;
            }
            let mut file_size = |idx: usize| -> usize {
                if let Some(stat) = stat_phase.as_ref() {
                    return stat.sizes[idx].load(Ordering::Relaxed);
                }
                let relative = names[idx].strip_prefix(".").unwrap_or(&names[idx]);
                stat_path.clear();
                stat_path.push(root);
                stat_path.push(relative);
                match std::fs::metadata(&stat_path) {
                    Ok(meta) => usize::try_from(meta.len()).unwrap_or(usize::MAX),
                    Err(_) => 0,
                }
            };

            while next_dispatch < names.len() {
                request::check()?;
                let first_size = next_size.take().unwrap_or_else(|| file_size(next_dispatch));
                if first_size > OVERSIZED_FILE_BYTES {
                    while window.in_flight_batches > 0 {
                        window.receive(&done_rx, &arenas, &mut on_file, true)?;
                    }
                    queue.push(BatchJob {
                        batch_id: next_batch_id,
                        range: next_dispatch..next_dispatch + 1,
                        estimated_bytes: first_size,
                    });
                    next_batch_id += 1;
                    next_dispatch += 1;
                    window.push_in_flight(first_size);
                    while window.in_flight_batches > 0 {
                        window.receive(&done_rx, &arenas, &mut on_file, true)?;
                    }
                    continue;
                }
                let start = next_dispatch;
                let mut end = start + 1;
                let mut batch_bytes = first_size;
                while end < names.len() && end - start < batch_max_files {
                    let sz = file_size(end);
                    if sz > OVERSIZED_FILE_BYTES
                        || batch_bytes.saturating_add(sz) > batch_max_bytes
                    {
                        next_size = Some(sz);
                        break;
                    }
                    batch_bytes = batch_bytes.saturating_add(sz);
                    end += 1;
                }
                while window.in_flight_batches >= window_cap
                    || (window.in_flight_batches > 0
                        && window.in_flight_bytes.saturating_add(batch_bytes) > max_inflight_bytes)
                {
                    window.receive(&done_rx, &arenas, &mut on_file, false)?;
                }
                queue.push(BatchJob {
                    batch_id: next_batch_id,
                    range: start..end,
                    estimated_bytes: batch_bytes,
                });
                next_batch_id += 1;
                next_dispatch = end;
                window.push_in_flight(batch_bytes);
            }
            queue.finish();
            while window.in_flight_batches > 0 {
                window.receive(&done_rx, &arenas, &mut on_file, true)?;
            }
            Ok(window.live_peak)
        })();

        if run.is_err() {
            queue.abort();
        }
        let mut join_err: Result<()> = Ok(());
        for handle in handles {
            if handle.join().is_err() && join_err.is_ok() {
                join_err = Err("cold indexing worker panicked".into());
            }
        }
        run.and_then(|peak| join_err.map(|()| peak))
    })
}

pub(in crate::search) fn scan_scope(
    root: &Path,
    names: &[PathBuf],
    terms: &[String],
    builder: &mut CorpusBuilder<'_>,
) -> Result<()> {
    let pattern = builder.take_pattern();
    let mut path_buf = PathBuf::new();
    let result = stream_scope(
        root,
        names,
        terms,
        pattern.as_ref(),
        None,
        |index, work, arena| {
            let name = &names[index];
            builder.push_snapshot_file(name, work.digest, work.peak_bytes)?;
            if work.binary || work.chunks_len == 0 {
                return Ok(());
            }
            let relative = name.strip_prefix(".").unwrap_or(name);
            path_buf.clear();
            path_buf.push(root);
            path_buf.push(relative);
            let display = relative.to_string_lossy();
            let file = builder.register_scope_file(&path_buf, work.digest, &display)?;
            let chunks = &mut arena.chunks[work.chunks_start..work.chunks_start + work.chunks_len];
            for chunk in chunks {
                builder.push_precomputed_chunk(
                    file,
                    &display,
                    chunk.start,
                    chunk.end,
                    chunk.length,
                    std::mem::take(&mut chunk.matches),
                    chunk.exact,
                )?;
            }
            Ok(())
        },
    );
    builder.restore_pattern(pattern);
    result.map(|_| ())
}

#[allow(clippy::too_many_arguments)]
pub(in crate::search) fn build_code_scope(
    root: &Path,
    names: &[PathBuf],
    query: &str,
    scope: &Path,
    terms: &[String],
    scorer: &mut Scorer,
    index_writer: &mut Option<ScopeIndexWriter>,
) -> Result<(Corpus, Vec<f64>, usize)> {
    let (encoder, query_vec) = scorer
        .code_parts()
        .ok_or("single-pass cold pipeline requires code model")?;
    let mut builder = CorpusBuilder::new(query, terms, scope, names.len())?;
    let pattern = builder.take_pattern();
    let pack_records = AtomicBool::new(
        index_writer
            .as_mut()
            .and_then(ScopeIndexWriter::active)
            .is_some(),
    );
    let target = CodeTarget {
        encoder: &encoder,
        query: &query_vec,
        pack_records: &pack_records,
    };
    let mut similarities = Vec::new();
    let mut path_buf = PathBuf::new();
    let live_peak = stream_scope(
        root,
        names,
        terms,
        pattern.as_ref(),
        Some(target),
        |index, work, arena| {
            let name = &names[index];
            builder.push_snapshot_file(name, work.digest, work.peak_bytes)?;
            if work.binary || work.chunks_len == 0 {
                return Ok(());
            }
            let relative = name.strip_prefix(".").unwrap_or(name);
            path_buf.clear();
            path_buf.push(root);
            path_buf.push(relative);
            let display = relative.to_string_lossy();
            let file = builder.register_scope_file(&path_buf, work.digest, &display)?;
            let chunks_end = work.chunks_start + work.chunks_len;
            for chunk_idx in work.chunks_start..chunks_end {
                let (start, end, length, exact, score, tokens, matches, precounted) = {
                    let chunk = &mut arena.chunks[chunk_idx];
                    (
                        chunk.start,
                        chunk.end,
                        chunk.length,
                        chunk.exact,
                        chunk.score,
                        chunk.tokens,
                        std::mem::take(&mut chunk.matches),
                        chunk.precounted.take(),
                    )
                };
                let inserted = builder.push_precomputed_chunk(
                    file, &display, start, end, length, matches, exact,
                )?;
                if !inserted {
                    continue;
                }
                similarities.push(score);
                scorer.record_encoded_score(tokens);
                if let Some(writer) = index_writer.as_mut().and_then(ScopeIndexWriter::active) {
                    let pre = precounted
                        .ok_or("missing precounted chunk for active index writer")?;
                    let content = &arena.content[pre.content_start..pre.content_start + pre.content_len];
                    let postings = &arena.postings[pre.postings_start..pre.postings_start + pre.postings_len];
                    let counts = postings.iter().map(|&(off, len, tf)| {
                        (&arena.terms[off as usize..(off + len) as usize], tf)
                    });
                    let flow = writer.append_code_precounted(
                        &display,
                        start,
                        end,
                        content,
                        &arena.vectors[pre.vector_idx],
                        length,
                        counts,
                        pre.hazard,
                    )?;
                    if flow.is_break() {
                        pack_records.store(false, Ordering::Relaxed);
                    }
                }
            }
            Ok(())
        },
    )?;
    builder.restore_pattern(pattern);
    Ok((builder.finish_scope(), similarities, live_peak))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        index::{ScopeIndexWriter, storage::IndexCache},
        models::{Assets, ModelKind},
        search::{
            cold,
            corpus::{ChunkReader, Provided},
        },
        source::snapshot::SourceSnapshot,
    };
    use std::{
        collections::BTreeMap,
        fs,
        sync::Arc,
        time::Duration,
    };

    fn synthetic_blink_encoder(dir: &Path) -> Result<Arc<blink::Encoder>> {
        let mut table = vec![0u8; 62_500 * CODE_EMBEDDING_DIMENSION];
        for row in 0..64usize {
            for col in 0..CODE_EMBEDDING_DIMENSION {
                let v = (((row * 31 + col * 17) % 121) as i32 - 60) as i8;
                table[row * CODE_EMBEDDING_DIMENSION + col] = v as u8;
            }
        }
        let view = safetensors::tensor::TensorView::new(
            safetensors::Dtype::I8,
            vec![62_500, CODE_EMBEDDING_DIMENSION],
            &table,
        )?;
        let raw = safetensors::serialize([("embeddings", view)], None)?;
        fs::write(dir.join("model.safetensors"), raw)?;
        let vocab = serde_json::json!({
            "[UNK]": 0,
            "alpha": 1,
            "beta": 2,
            "cache": 3,
            "set": 4,
            "active": 5,
            "cell": 6,
            "fn": 7,
            "def": 8,
            "return": 9,
            "src": 10,
            "rs": 11,
            "py": 12,
            "txt": 13,
            "value": 14,
            "sheet": 15,
            "token": 16
        });
        let tokenizer = serde_json::json!({
            "version": "1.0",
            "truncation": null,
            "padding": null,
            "added_tokens": [
                {"id": 0, "content": "[UNK]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true}
            ],
            "normalizer": {
                "type": "BertNormalizer",
                "clean_text": true,
                "handle_chinese_chars": true,
                "strip_accents": null,
                "lowercase": true
            },
            "pre_tokenizer": {"type": "BertPreTokenizer"},
            "post_processor": null,
            "decoder": {"type": "WordPiece", "prefix": "##", "cleanup": true},
            "model": {
                "type": "WordPiece",
                "unk_token": "[UNK]",
                "continuing_subword_prefix": "##",
                "max_input_chars_per_word": 100,
                "vocab": vocab
            }
        });
        fs::write(dir.join("tokenizer.json"), tokenizer.to_string())?;
        Ok(Arc::new(blink::Encoder::open(dir)?))
    }

    #[test]
    fn probe_code_candidate_distinguishes_prose_binary_empty_and_code() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::write(root.join("README.md"), "# Prose only\n")?;
        fs::write(root.join("notes.txt"), "plain text\n")?;
        let prose_names = vec![PathBuf::from("README.md"), PathBuf::from("notes.txt")];
        assert!(!probe_code_candidate(root, &prose_names, ModelChoice::Auto)?);
        assert!(!probe_code_candidate(root, &prose_names, ModelChoice::Text)?);
        assert!(probe_code_candidate(root, &prose_names, ModelChoice::Code)?);

        fs::write(root.join("logo.bin"), b"\x89PNG\0\x01binary")?;
        fs::write(root.join("empty.rs"), "")?;
        fs::write(root.join("blank.py"), "   \n\t\r\n")?;
        let mixed = vec![
            PathBuf::from("README.md"),
            PathBuf::from("blank.py"),
            PathBuf::from("empty.rs"),
            PathBuf::from("logo.bin"),
        ];
        assert!(!probe_code_candidate(root, &mixed, ModelChoice::Auto)?);
        assert!(probe_code_candidate(root, &mixed, ModelChoice::Code)?);

        let no_chunks = vec![
            PathBuf::from("blank.py"),
            PathBuf::from("empty.rs"),
            PathBuf::from("logo.bin"),
        ];
        assert!(!probe_code_candidate(root, &no_chunks, ModelChoice::Auto)?);
        assert!(!probe_code_candidate(root, &no_chunks, ModelChoice::Code)?);

        fs::write(root.join("config.toml"), "key = 1\n")?;
        let toml_names = vec![PathBuf::from("README.md"), PathBuf::from("config.toml")];
        assert!(probe_code_candidate(root, &toml_names, ModelChoice::Auto)?);

        fs::write(root.join("app.rs"), "fn main() {}\n")?;
        let code_names = vec![PathBuf::from("README.md"), PathBuf::from("app.rs")];
        assert!(probe_code_candidate(root, &code_names, ModelChoice::Auto)?);
        assert!(!probe_code_candidate(root, &code_names, ModelChoice::Text)?);
        Ok(())
    }

    #[test]
    fn single_pass_code_pipeline_matches_two_pass_with_empty_binary_and_oversized() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let model_dir = dir.path().join("model");
        let scope_dir = dir.path().join("scope");
        fs::create_dir_all(&model_dir)?;
        fs::create_dir_all(&scope_dir)?;
        let encoder = synthetic_blink_encoder(&model_dir)?;

        fs::write(scope_dir.join("00_empty.rs"), "")?;
        fs::write(scope_dir.join("01_blank.py"), "   \r\n\t  ")?;
        fs::write(scope_dir.join("02_binary.dat"), b"abc\0def\0")?;
        for i in 0..8usize {
            let content = format!(
                "pub fn helper_{i}(sheet: usize) -> usize {{\r\n    let active = setActiveCell(sheet + {i});\r\n    active + {i}\r\n}}\r\n"
            );
            fs::write(scope_dir.join(format!("10_mod_{i}.rs")), content)?;
        }
        let oversized = "alpha beta cache value\n".repeat((OVERSIZED_FILE_BYTES / 23) + 64);
        assert!(oversized.len() > OVERSIZED_FILE_BYTES);
        fs::write(scope_dir.join("20_oversized.txt"), oversized)?;

        let query = "setActiveCell sheet alpha cache";
        let mut terms = lexical::lexical_terms(query);
        terms.sort();
        terms.dedup();
        let exclude = |_: &Path| false;
        let (root, names) = crate::source::snapshot::discover_files(&scope_dir, &exclude)?;
        assert!(names.len() >= PARALLEL_MIN_FILES);

        let mut single_scorer = Scorer::from_code_encoder(Arc::clone(&encoder), query)?;
        let mut no_writer = None;
        let (single_corpus, single_scores, _peak) = build_code_scope(
            root,
            &names,
            query,
            &scope_dir,
            &terms,
            &mut single_scorer,
            &mut no_writer,
        )?;

        let mut reuse = None;
        let two_corpus = Corpus::scan(
            query,
            Provided::None,
            &scope_dir,
            &exclude,
            &terms,
            &mut reuse,
            Some((root, names)),
        )?;
        let mut two_scorer = Scorer::from_code_encoder(Arc::clone(&encoder), query)?;
        let (two_scores, _) = cold::score(&two_corpus, &mut two_scorer, &mut None)?;

        assert_eq!(single_corpus.len(), two_corpus.len());
        assert_eq!(single_corpus.corpus_len, two_corpus.corpus_len);
        assert_eq!(single_corpus.prose_only, two_corpus.prose_only);
        assert_eq!(single_corpus.metadata_bytes, two_corpus.metadata_bytes);
        assert!(single_corpus.source_snapshot == two_corpus.source_snapshot);
        assert_eq!(single_corpus.exact(), two_corpus.exact());
        assert_eq!(
            single_corpus
                .lexical(terms.len())
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            two_corpus
                .lexical(terms.len())
                .iter()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            single_scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            two_scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        assert_eq!(
            serde_json::to_value(single_scorer.work())?,
            serde_json::to_value(two_scorer.work())?
        );

        let mut r1 = ChunkReader::for_ranking();
        let mut r2 = ChunkReader::for_ranking();
        for id in 0..single_corpus.len() {
            let a = r1.chunk(&single_corpus, id)?;
            let b = r2.chunk(&two_corpus, id)?;
            assert_eq!(
                (a.path, a.start, a.end, a.content),
                (b.path, b.start, b.end, b.content)
            );
        }
        Ok(())
    }

    #[test]
    fn pipeline_respects_cancellation_without_hanging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let scope_dir = dir.path();
        for i in 0..12usize {
            fs::write(
                scope_dir.join(format!("f_{i:02}.rs")),
                format!("fn alpha_{i}() {{ let x = {i}; }}\n"),
            )?;
        }
        let exclude = |_: &Path| false;
        let (root, names) = crate::source::snapshot::discover_files(scope_dir, &exclude)?;
        let terms = lexical::lexical_terms("alpha");

        let control = Arc::new(request::Control::new(Duration::from_secs(60)));
        control.cancel();
        let ctx = Arc::new(request::Context {
            vars: BTreeMap::new(),
            control,
        });
        let err = request::enter(ctx, || {
            let mut builder = CorpusBuilder::new("alpha", &terms, scope_dir, names.len())?;
            scan_scope(root, &names, &terms, &mut builder)
        })
        .unwrap_err();
        assert!(err.to_string().contains("CANCELLED"), "unexpected error: {err}");

        let control = Arc::new(request::Control::new(Duration::from_secs(60)));
        let cancel_on_commit = Arc::clone(&control);
        let ctx = Arc::new(request::Context {
            vars: BTreeMap::new(),
            control,
        });
        let err = request::enter(ctx, || {
            let mut seen = 0usize;
            stream_scope(root, &names, &terms, None, None, |_, _, _| {
                seen += 1;
                if seen == 1 {
                    cancel_on_commit.cancel();
                }
                Ok(())
            })
        })
        .unwrap_err();
        assert!(err.to_string().contains("CANCELLED"), "unexpected error: {err}");
        Ok(())
    }

    #[test]
    fn writer_recoverable_pack_error_disables_output_and_keeps_scoring() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home_dir = dir.path().join("home");
        let cache_dir = dir.path().join("cache");
        let runtime_dir = dir.path().join("runtime");
        let model_dir = runtime_dir.join("models/blink-code");
        let scope_dir = dir.path().join("scope");
        fs::create_dir_all(&home_dir)?;
        fs::create_dir_all(&cache_dir)?;
        fs::create_dir_all(&model_dir)?;
        fs::create_dir_all(&scope_dir)?;

        let encoder = synthetic_blink_encoder(&model_dir)?;
        let revision = "1".repeat(40);
        fs::write(
            model_dir.join("manifest.json"),
            serde_json::json!({"revision": revision}).to_string(),
        )?;
        fs::write(model_dir.join("config.json"), "{}")?;
        let mut files = serde_json::Map::new();
        for name in [
            "manifest.json",
            "tokenizer.json",
            "model.safetensors",
            "config.json",
        ] {
            let bytes = fs::read(model_dir.join(name))?;
            let hex: String = sha256(&bytes)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            files.insert(
                name.into(),
                serde_json::json!({"bytes": bytes.len(), "sha256": hex}),
            );
        }
        let catalog = serde_json::json!({
            "format_version": 2,
            "models": {
                "blink-code": {"revision": revision, "files": files},
                "bekko128": {
                    "revision": "2".repeat(40),
                    "files": {
                        "manifest.json": {"bytes": 1, "sha256": "0".repeat(64)},
                        "tokenizer.json": {"bytes": 1, "sha256": "0".repeat(64)},
                        "bekko128.pack": {"bytes": 1, "sha256": "0".repeat(64)}
                    }
                }
            }
        });
        fs::write(runtime_dir.join("assets.json"), catalog.to_string())?;

        for i in 0..8usize {
            let body = format!(
                "fn alpha_{i}() {{\n{}\n}}\n",
                "    let cache = beta;\n".repeat(40)
            );
            fs::write(scope_dir.join(format!("m_{i:02}.rs")), body)?;
        }

        let query = "alpha cache beta";
        let mut terms = lexical::lexical_terms(query);
        terms.sort();
        terms.dedup();
        let exclude = |_: &Path| false;
        let (root, names) = crate::source::snapshot::discover_files(&scope_dir, &exclude)?;

        // 1) Normal quota publishes a complete index that the warm path can read.
        let mut normal_vars = BTreeMap::new();
        normal_vars.insert("HOME".into(), Some(home_dir.to_string_lossy().into_owned()));
        normal_vars.insert("METIS_SEMANTIC_CACHE_MAX_BYTES".into(), Some("16777216".into()));
        let normal_ctx = Arc::new(request::Context {
            vars: normal_vars,
            control: Arc::new(request::Control::new(Duration::from_secs(60))),
        });
        let expected_scores = request::enter(normal_ctx, || -> Result<Vec<f64>> {
            let cache = IndexCache::new(Some(&cache_dir))?.expect("index cache");
            let assets = Assets::for_runtime_test(&runtime_dir);
            let target = cache.target(&scope_dir, ModelChoice::Code);
            let mut writer = Some(ScopeIndexWriter::begin(
                &cache,
                &target,
                SourceSnapshot {
                    scope: Vec::new(),
                    files: Vec::new(),
                },
                &assets,
                ModelKind::Code,
                false,
            )?);
            let mut scorer = Scorer::from_code_encoder(Arc::clone(&encoder), query)?;
            let (corpus, scores, _) = build_code_scope(
                root,
                &names,
                query,
                &scope_dir,
                &terms,
                &mut scorer,
                &mut writer,
            )?;
            let mut writer = writer.expect("writer");
            assert!(writer.active().is_some());
            writer.set_source_metadata(
                corpus.source_snapshot.clone().expect("snapshot"),
                corpus.prose_only,
            );
            writer.finish(corpus.len())?;

            let budget = crate::source::snapshot::LaneBudget::new(4, 0);
            let index = crate::index::ScopeIndex::open(
                &cache,
                &target,
                &scope_dir,
                &assets,
                ModelChoice::Code,
                &terms,
                &budget,
            )?;
            assert_eq!(index.len(), corpus.len());
            let mut warm_scorer = Scorer::from_code_encoder(Arc::clone(&encoder), query)?;
            let mut scan = index.scan(query)?;
            let warm_scores = warm_scorer.score_scope(&mut scan, &budget)?;
            assert_eq!(
                scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                warm_scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
            );
            Ok(scores)
        })?;

        // 2) Exhausted quota triggers recoverable write disable while all chunks still score.
        let small_home = dir.path().join("home-small");
        let small_cache = dir.path().join("cache-small");
        fs::create_dir_all(&small_home)?;
        fs::create_dir_all(&small_cache)?;
        let mut small_vars = BTreeMap::new();
        small_vars.insert(
            "HOME".into(),
            Some(small_home.to_string_lossy().into_owned()),
        );
        small_vars.insert("METIS_SEMANTIC_CACHE_MAX_BYTES".into(), Some("65536".into()));
        let small_ctx = Arc::new(request::Context {
            vars: small_vars,
            control: Arc::new(request::Control::new(Duration::from_secs(60))),
        });
        let recovered_scores = request::enter(small_ctx, || -> Result<Vec<f64>> {
            let cache = IndexCache::new(Some(&small_cache))?.expect("index cache");
            let assets = Assets::for_runtime_test(&runtime_dir);
            let target = cache.target(&scope_dir, ModelChoice::Code);
            let mut writer = Some(ScopeIndexWriter::begin(
                &cache,
                &target,
                SourceSnapshot {
                    scope: Vec::new(),
                    files: Vec::new(),
                },
                &assets,
                ModelKind::Code,
                false,
            )?);
            let mut scorer = Scorer::from_code_encoder(Arc::clone(&encoder), query)?;
            let (corpus, scores, _) = build_code_scope(
                root,
                &names,
                query,
                &scope_dir,
                &terms,
                &mut scorer,
                &mut writer,
            )?;
            assert_eq!(scores.len(), corpus.len());
            assert_eq!(scorer.work().semantic_scored_chunks, corpus.len());
            assert!(writer.as_mut().and_then(ScopeIndexWriter::active).is_none());
            if let Some(writer) = writer {
                writer.finish(corpus.len())?;
            }
            assert!(!target.exists());
            Ok(scores)
        })?;
        assert_eq!(
            recovered_scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            expected_scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn desired_lanes_scales_with_scope_size_and_thread_budget() {
        assert_eq!(desired_lanes_for(0, 16), 1);
        assert_eq!(desired_lanes_for(3, 16), 1);
        assert_eq!(desired_lanes_for(26, 16), 4);
        assert_eq!(desired_lanes_for(128, 16), 4);
        assert_eq!(desired_lanes_for(200, 16), 8);
        assert_eq!(desired_lanes_for(500, 16), 16);
        assert_eq!(desired_lanes_for(500, 4), 4);
        assert_eq!(desired_lanes_for(500, 1), 1);
    }

    #[test]
    fn parallel_stat_and_wide_pipeline_match_two_pass_on_large_scope() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let model_dir = dir.path().join("model");
        let scope_dir = dir.path().join("scope");
        fs::create_dir_all(&model_dir)?;
        fs::create_dir_all(&scope_dir)?;
        let encoder = synthetic_blink_encoder(&model_dir)?;

        for i in 0..160usize {
            let content = format!(
                "pub fn sheet_fn_{i}(cell: usize) -> usize {{\n    let v = setActiveCell(cell + {i});\n    v + cache\n}}\n"
            );
            fs::write(scope_dir.join(format!("mod_{i:03}.rs")), content)?;
        }

        let query = "setActiveCell sheet cache";
        let mut terms = lexical::lexical_terms(query);
        terms.sort();
        terms.dedup();
        let exclude = |_: &Path| false;
        let (root, names) = crate::source::snapshot::discover_files(&scope_dir, &exclude)?;
        assert!(names.len() >= PARALLEL_STAT_MIN_FILES);

        let mut single_scorer = Scorer::from_code_encoder(Arc::clone(&encoder), query)?;
        let mut no_writer = None;
        let (single_corpus, single_scores, _) = build_code_scope(
            root,
            &names,
            query,
            &scope_dir,
            &terms,
            &mut single_scorer,
            &mut no_writer,
        )?;

        let mut reuse = None;
        let two_corpus = Corpus::scan(
            query,
            Provided::None,
            &scope_dir,
            &exclude,
            &terms,
            &mut reuse,
            Some((root, names)),
        )?;
        let mut two_scorer = Scorer::from_code_encoder(Arc::clone(&encoder), query)?;
        let (two_scores, _) = cold::score(&two_corpus, &mut two_scorer, &mut None)?;

        assert_eq!(single_corpus.len(), two_corpus.len());
        assert!(single_corpus.source_snapshot == two_corpus.source_snapshot);
        assert_eq!(
            single_scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            two_scores.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        Ok(())
    }
}
