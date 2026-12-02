//! Out-of-process async NDJSON search daemon wrapping `fff-core`.
//!
//! Reads newline-delimited JSON requests from stdin, dispatches search/index
//! operations concurrently across a bounded worker pool, and writes correlated
//! NDJSON responses atomically to stdout. Cleanly drops all handles and exits
//! on `shutdown`, stdin EOF, broken stdout pipe, or idle timeout.

mod protocol;

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use fff::file_picker::FilePicker;
use fff::frecency::FrecencyTracker;
use fff::query_tracker::QueryTracker;
use fff::shared::SharedQueryTracker;
use fff::{
    DbHealthChecker, FuzzySearchOptions, PaginationArgs, QueryParser, SharedFilePicker,
    SharedFrecency,
};
use fff_query_parser::Constraint;
use parking_lot::{Condvar, Mutex};

use crate::protocol::{
    CreateData, CreateParams, FilesParams, GrepModeWire, GrepParams, GrepResultData, HealthParams,
    MAX_LINE_BYTES, MixedParams, MixedSearchResultData, MultiGrepParams, Operation, ProgressData,
    Request, Response, SearchResultData, WaitForScanData, WaitForScanParams,
};

const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000;
const MAX_CONCURRENT_WAITERS: usize = 64;
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

const TYPE_ERROR: &str = "Unsupported type: filter. Use an extension or glob filter instead.";
const CONTENT_CURSOR_ERROR: &str = "Content index changed; restart the query without a cursor.";
const NUL_PATH_ERROR: &str = "NUL is not supported in an index path.";
const NUL_INPUT_ERROR: &str = "NUL is not supported in native search input.";
const CLOSED_ERROR: &str = "Neural Search instance is closed";
const DESTROYED_ERROR: &str = "FileFinder instance has been destroyed.";

struct Instance {
    picker: SharedFilePicker,
    frecency: SharedFrecency,
    query_tracker: SharedQueryTracker,
    closed_mu: Mutex<bool>,
    closed_cv: Condvar,
}

impl Instance {
    fn new(
        picker: SharedFilePicker,
        frecency: SharedFrecency,
        query_tracker: SharedQueryTracker,
    ) -> Self {
        Self {
            picker,
            frecency,
            query_tracker,
            closed_mu: Mutex::new(false),
            closed_cv: Condvar::new(),
        }
    }

    fn is_closed(&self) -> bool {
        *self.closed_mu.lock()
    }

    fn signal_close(&self) {
        {
            let mut closed = self.closed_mu.lock();
            if *closed {
                return;
            }
            *closed = true;
        }
        self.closed_cv.notify_all();
        self.picker.cancel();
    }

    fn close_resources(&self) {
        self.signal_close();
        drop(self.picker.write().take());
        if let Ok(mut guard) = self.frecency.write() {
            *guard = None;
        }
        if let Ok(mut guard) = self.query_tracker.write() {
            *guard = None;
        }
    }

    /// Wait up to `duration` or return early if `signal_close()` fires.
    /// Returns `true` if closed.
    fn wait_closed_for(&self, duration: Duration) -> bool {
        let mut closed = self.closed_mu.lock();
        if *closed {
            return true;
        }
        self.closed_cv.wait_for(&mut closed, duration);
        *closed
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.close_resources();
    }
}

struct Lifecycle {
    active_handles: usize,
    in_flight: usize,
    last_activity: Instant,
    shutting_down: bool,
    shutdown_request_id: Option<u64>,
    stdin_eof: bool,
}

struct DaemonState {
    handles: Mutex<HashMap<u64, Arc<Instance>>>,
    next_handle: AtomicU64,
    lifecycle_mu: Mutex<Lifecycle>,
    lifecycle_cv: Condvar,
    active_waiters: AtomicUsize,
}

impl DaemonState {
    fn new() -> Self {
        Self {
            handles: Mutex::new(HashMap::new()),
            next_handle: AtomicU64::new(1),
            lifecycle_mu: Mutex::new(Lifecycle {
                active_handles: 0,
                in_flight: 0,
                last_activity: Instant::now(),
                shutting_down: false,
                shutdown_request_id: None,
                stdin_eof: false,
            }),
            lifecycle_cv: Condvar::new(),
            active_waiters: AtomicUsize::new(0),
        }
    }

    fn begin_work(self: &Arc<Self>) -> Option<WorkGuard> {
        let mut lc = self.lifecycle_mu.lock();
        if lc.shutting_down {
            return None;
        }
        lc.in_flight += 1;
        lc.last_activity = Instant::now();
        self.lifecycle_cv.notify_all();
        Some(WorkGuard {
            state: Arc::clone(self),
        })
    }

    fn insert_instance(&self, instance: Arc<Instance>) -> Result<u64, String> {
        let mut handles = self.handles.lock();
        let mut lc = self.lifecycle_mu.lock();
        if lc.shutting_down {
            drop(lc);
            drop(handles);
            instance.close_resources();
            return Err("Search daemon is shutting down.".to_owned());
        }
        let handle = self.next_handle.fetch_add(1, Ordering::Relaxed);
        handles.insert(handle, instance);
        lc.active_handles = handles.len();
        lc.last_activity = Instant::now();
        self.lifecycle_cv.notify_all();
        Ok(handle)
    }

    fn get_instance(&self, handle: u64) -> Option<Arc<Instance>> {
        self.handles.lock().get(&handle).cloned()
    }

    /// Immediately detach the handle and signal close so any concurrent
    /// `wait_for_scan` wakes up without waiting on the worker queue.
    fn detach_instance(&self, handle: u64) -> Option<Arc<Instance>> {
        let removed = {
            let mut handles = self.handles.lock();
            let removed = handles.remove(&handle);
            let mut lc = self.lifecycle_mu.lock();
            lc.active_handles = handles.len();
            lc.last_activity = Instant::now();
            self.lifecycle_cv.notify_all();
            removed
        };
        if let Some(ref instance) = removed {
            instance.signal_close();
        }
        removed
    }

    fn close_all_handles(&self) {
        let drained: Vec<Arc<Instance>> = {
            let mut handles = self.handles.lock();
            let drained = handles.drain().map(|(_, inst)| inst).collect();
            let mut lc = self.lifecycle_mu.lock();
            lc.active_handles = 0;
            lc.last_activity = Instant::now();
            self.lifecycle_cv.notify_all();
            drained
        };
        for instance in &drained {
            instance.signal_close();
        }
        for instance in drained {
            instance.close_resources();
        }
    }

    fn request_shutdown(&self, request_id: Option<u64>) {
        let mut lc = self.lifecycle_mu.lock();
        lc.shutting_down = true;
        if lc.shutdown_request_id.is_none() {
            lc.shutdown_request_id = request_id;
        }
        self.lifecycle_cv.notify_all();
    }

    fn mark_stdin_eof(&self) {
        let mut lc = self.lifecycle_mu.lock();
        lc.stdin_eof = true;
        lc.shutting_down = true;
        self.lifecycle_cv.notify_all();
    }

    fn wait_for_in_flight_zero(&self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        let mut lc = self.lifecycle_mu.lock();
        while lc.in_flight > 0 {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            self.lifecycle_cv.wait_for(&mut lc, remaining);
        }
    }
}

struct WorkGuard {
    state: Arc<DaemonState>,
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        let mut lc = self.state.lifecycle_mu.lock();
        lc.in_flight = lc.in_flight.saturating_sub(1);
        lc.last_activity = Instant::now();
        self.state.lifecycle_cv.notify_all();
    }
}

struct WaiterGuard {
    state: Arc<DaemonState>,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        self.state.active_waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

struct WorkQueue {
    mu: Mutex<(VecDeque<Job>, bool)>,
    cv: Condvar,
}

impl WorkQueue {
    fn new() -> Self {
        Self {
            mu: Mutex::new((VecDeque::new(), false)),
            cv: Condvar::new(),
        }
    }

    fn push(&self, job: Job) -> bool {
        let mut guard = self.mu.lock();
        if guard.1 {
            return false;
        }
        guard.0.push_back(job);
        self.cv.notify_one();
        true
    }

    fn pop(&self) -> Option<Job> {
        let mut guard = self.mu.lock();
        loop {
            if let Some(job) = guard.0.pop_front() {
                return Some(job);
            }
            if guard.1 {
                return None;
            }
            self.cv.wait(&mut guard);
        }
    }

    fn close(&self) {
        let mut guard = self.mu.lock();
        guard.1 = true;
        self.cv.notify_all();
    }
}

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

fn send_response(writer: &SharedWriter, state: &DaemonState, response: &Response) {
    let mut line = match serde_json::to_string(response) {
        Ok(json) => json,
        Err(error) => {
            let fallback = Response::err(
                response.request_id,
                format!("Failed to serialize response: {error}"),
            );
            serde_json::to_string(&fallback).unwrap_or_else(|_| {
                format!(
                    "{{\"request_id\":{},\"ok\":false,\"error\":\"Serialization failed\"}}",
                    response.request_id
                )
            })
        }
    };
    line.push('\n');
    let mut guard = writer.lock();
    if guard.write_all(line.as_bytes()).is_err() || guard.flush().is_err() {
        state.request_shutdown(None);
    }
}

fn unsupported_type(constraints: &[Constraint<'_>]) -> bool {
    constraints.iter().any(|constraint| match constraint {
        Constraint::FileType(_) => true,
        Constraint::Not(inner) => unsupported_type(std::slice::from_ref(inner.as_ref())),
        _ => false,
    })
}

fn limit(value: u32, default: u32) -> usize {
    (if value == 0 { default } else { value }) as usize
}

fn contains_nul(s: &str) -> bool {
    s.as_bytes().contains(&0)
}

fn with_picker<T>(
    state: &DaemonState,
    handle: u64,
    action: impl FnOnce(&Instance, &FilePicker) -> Result<T, String>,
) -> Result<T, String> {
    let Some(instance) = state.get_instance(handle) else {
        return Err(CLOSED_ERROR.to_owned());
    };
    if instance.is_closed() {
        return Err(CLOSED_ERROR.to_owned());
    }
    let guard = instance.picker.read();
    match guard.as_ref() {
        Some(picker) => action(&instance, picker),
        None => Err(CLOSED_ERROR.to_owned()),
    }
}

fn guarded_response(request_id: u64, action: impl FnOnce() -> Response) -> Response {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(action))
        .unwrap_or_else(|_| Response::err(request_id, "Neural Search operation panicked"))
}

fn handle_create(state: &DaemonState, request_id: u64, params: CreateParams) -> Response {
    if contains_nul(&params.base_path)
        || contains_nul(&params.frecency_db_path)
        || contains_nul(&params.history_db_path)
    {
        return Response::err(request_id, NUL_PATH_ERROR);
    }
    if params.base_path.is_empty() {
        return Response::err(request_id, "Base path is empty or invalid UTF-8");
    }

    let picker = SharedFilePicker::default();
    let frecency = SharedFrecency::default();
    let query_tracker = SharedQueryTracker::default();

    if !params.frecency_db_path.is_empty()
        && let Err(error) =
            FrecencyTracker::open(&params.frecency_db_path).and_then(|tracker| frecency.init(tracker))
    {
        return Response::err(
            request_id,
            format!("Failed to open frecency database: {error}"),
        );
    }
    if !params.history_db_path.is_empty()
        && let Err(error) =
            QueryTracker::open(&params.history_db_path).and_then(|tracker| query_tracker.init(tracker))
    {
        return Response::err(
            request_id,
            format!("Failed to open history database: {error}"),
        );
    }

    if let Err(error) = FilePicker::new_with_shared_state(
        picker.clone(),
        frecency.clone(),
        fff::FilePickerOptions {
            base_path: params.base_path,
            watch: true,
            cache_budget: None,
            follow_symlinks: params.follow_symlinks,
            enable_fs_root_scanning: params.enable_fs_root_scanning,
            enable_home_dir_scanning: params.enable_home_dir_scanning,
            git_recency: Default::default(),
        },
    ) {
        return Response::err(request_id, error.to_string());
    }

    let instance = Arc::new(Instance::new(picker, frecency, query_tracker));
    match state.insert_instance(instance) {
        Ok(handle) => Response::ok(request_id, CreateData { handle }),
        Err(error) => Response::err(request_id, error),
    }
}

fn handle_files(state: &DaemonState, request_id: u64, params: FilesParams) -> Response {
    if contains_nul(&params.query) {
        return Response::err(request_id, NUL_INPUT_ERROR);
    }
    let query = QueryParser::default().parse(&params.query);
    if unsupported_type(&query.constraints) {
        return Response::err(request_id, TYPE_ERROR);
    }
    match with_picker(state, params.handle, |instance, picker| {
        let tracker = instance
            .query_tracker
            .read()
            .map_err(|error| error.to_string())?;
        let options = FuzzySearchOptions {
            max_threads: 0,
            current_file: None,
            project_path: Some(picker.base_path()),
            combo_boost_score_multiplier: 100,
            min_combo_count: 3,
            pagination: PaginationArgs {
                offset: params.offset as usize,
                limit: limit(params.page_size, 100),
            },
        };
        Ok(SearchResultData::new(
            &picker.fuzzy_search(&query, tracker.as_ref(), options),
            picker,
        ))
    }) {
        Ok(data) => Response::ok(request_id, data),
        Err(error) => Response::err(request_id, error),
    }
}

fn handle_mixed(state: &DaemonState, request_id: u64, params: MixedParams) -> Response {
    if contains_nul(&params.query) {
        return Response::err(request_id, NUL_INPUT_ERROR);
    }
    let query = QueryParser::new(fff_query_parser::MixedSearchConfig).parse(&params.query);
    if unsupported_type(&query.constraints) {
        return Response::err(request_id, TYPE_ERROR);
    }
    match with_picker(state, params.handle, |instance, picker| {
        let tracker = instance
            .query_tracker
            .read()
            .map_err(|error| error.to_string())?;
        let options = FuzzySearchOptions {
            max_threads: 0,
            current_file: None,
            project_path: Some(picker.base_path()),
            combo_boost_score_multiplier: 100,
            min_combo_count: 3,
            pagination: PaginationArgs {
                offset: 0,
                limit: limit(params.page_size, 100),
            },
        };
        Ok(MixedSearchResultData::new(
            &picker.fuzzy_search_mixed(&query, tracker.as_ref(), options),
            picker,
        ))
    }) {
        Ok(data) => Response::ok(request_id, data),
        Err(error) => Response::err(request_id, error),
    }
}

fn handle_grep(state: &DaemonState, request_id: u64, params: GrepParams) -> Response {
    if contains_nul(&params.pattern) || contains_nul(&params.constraints) {
        return Response::err(request_id, NUL_INPUT_ERROR);
    }
    let constraints =
        QueryParser::new(fff_query_parser::AiGrepConfig).parse_constraints(&params.constraints);
    if unsupported_type(&constraints) {
        return Response::err(request_id, TYPE_ERROR);
    }
    let options = fff::GrepSearchOptions {
        max_file_size: if params.max_file_size == 0 {
            10 * 1024 * 1024
        } else {
            params.max_file_size
        },
        max_matches_per_file: params.max_matches_per_file as usize,
        casing: if params.smart_case {
            fff::Casing::Smart
        } else {
            fff::Casing::Sensitive
        },
        file_offset: params.file_offset as usize,
        page_limit: limit(params.page_size, 50),
        mode: match params.mode {
            GrepModeWire::Regex => fff::GrepMode::Regex,
            GrepModeWire::Fuzzy => fff::GrepMode::Fuzzy,
            GrepModeWire::Plain => fff::GrepMode::PlainText,
        },
        time_budget_ms: params.time_budget_ms,
        enforce_time_budget: params.enforce_time_budget,
        before_context: params.before_context as usize,
        after_context: params.after_context as usize,
        ..Default::default()
    };
    match with_picker(state, params.handle, |_, picker| {
        if (params.file_offset != 0 || params.expected_index_version != 0)
            && params.expected_index_version != picker.index_version()
        {
            return Err(CONTENT_CURSOR_ERROR.to_owned());
        }
        Ok(GrepResultData::new(
            &picker.grep_pattern(&params.pattern, &constraints, &options),
            picker,
        ))
    }) {
        Ok(data) => Response::ok(request_id, data),
        Err(error) => Response::err(request_id, error),
    }
}

fn handle_multi_grep(state: &DaemonState, request_id: u64, params: MultiGrepParams) -> Response {
    if params.patterns.is_empty()
        || (params.patterns.len() == 1 && params.patterns[0].is_empty())
    {
        return Response::err(request_id, "Patterns must not be empty");
    }
    if params.patterns.iter().any(|pattern| pattern.contains('\n')) {
        return Response::err(
            request_id,
            "multiGrep patterns must not contain LF; use a single grep for multiline content.",
        );
    }
    if params.patterns.iter().any(|p| contains_nul(p)) || contains_nul(&params.constraints) {
        return Response::err(request_id, NUL_INPUT_ERROR);
    }
    let constraints =
        QueryParser::new(fff_query_parser::AiGrepConfig).parse_constraints(&params.constraints);
    if unsupported_type(&constraints) {
        return Response::err(request_id, TYPE_ERROR);
    }
    let options = fff::GrepSearchOptions {
        max_file_size: if params.max_file_size == 0 {
            10 * 1024 * 1024
        } else {
            params.max_file_size
        },
        max_matches_per_file: params.max_matches_per_file as usize,
        casing: if params.smart_case {
            fff::Casing::Smart
        } else {
            fff::Casing::Sensitive
        },
        file_offset: params.file_offset as usize,
        page_limit: limit(params.page_size, 50),
        time_budget_ms: params.time_budget_ms,
        enforce_time_budget: params.enforce_time_budget,
        before_context: params.before_context as usize,
        after_context: params.after_context as usize,
        ..Default::default()
    };
    let pattern_refs: Vec<&str> = params.patterns.iter().map(String::as_str).collect();
    match with_picker(state, params.handle, |_, picker| {
        if (params.file_offset != 0 || params.expected_index_version != 0)
            && params.expected_index_version != picker.index_version()
        {
            return Err(CONTENT_CURSOR_ERROR.to_owned());
        }
        picker
            .multi_grep(&pattern_refs, &constraints, &options)
            .map(|result| GrepResultData::new(&result, picker))
            .map_err(|error| format!("Failed to build search patterns: {error}"))
    }) {
        Ok(data) => Response::ok(request_id, data),
        Err(error) => Response::err(request_id, error),
    }
}

fn handle_scan(state: &DaemonState, request_id: u64, handle: u64) -> Response {
    let Some(instance) = state.get_instance(handle) else {
        return Response::err(request_id, CLOSED_ERROR);
    };
    if instance.is_closed() {
        return Response::err(request_id, CLOSED_ERROR);
    }
    match instance
        .picker
        .trigger_full_rescan_async(&instance.frecency)
    {
        Ok(()) => Response::ok_empty(request_id),
        Err(error) => Response::err(request_id, error.to_string()),
    }
}

fn handle_progress(state: &DaemonState, request_id: u64, handle: u64) -> Response {
    match with_picker(state, handle, |_, picker| {
        Ok(ProgressData::from(picker.get_scan_progress()))
    }) {
        Ok(data) => Response::ok(request_id, data),
        Err(error) => Response::err(request_id, error),
    }
}

fn handle_wait_for_scan(
    state: &DaemonState,
    request_id: u64,
    params: WaitForScanParams,
) -> Response {
    let Some(instance) = state.get_instance(params.handle) else {
        return Response::err(request_id, DESTROYED_ERROR);
    };
    let deadline = Instant::now() + Duration::from_millis(params.timeout_ms);
    loop {
        if instance.is_closed() {
            return Response::err(request_id, DESTROYED_ERROR);
        }
        let progress = {
            let guard = instance.picker.read();
            match guard.as_ref() {
                Some(picker) => picker.get_scan_progress(),
                None => return Response::err(request_id, DESTROYED_ERROR),
            }
        };
        if !progress.is_scanning
            && let Some(scan_error) = progress.scan_error.as_deref().filter(|s| !s.is_empty())
        {
            return Response::err(request_id, scan_error);
        }
        if progress.is_ready {
            return Response::ok(request_id, WaitForScanData { ready: true });
        }
        if !progress.is_scanning
            && progress
                .watcher_error
                .as_deref()
                .is_some_and(|s| !s.is_empty())
        {
            return Response::ok(request_id, WaitForScanData { ready: false });
        }
        let now = Instant::now();
        if now >= deadline {
            return Response::ok(request_id, WaitForScanData { ready: false });
        }
        let sleep_for = (deadline - now).min(WAIT_POLL_INTERVAL);
        if instance.wait_closed_for(sleep_for) {
            return Response::err(request_id, DESTROYED_ERROR);
        }
    }
}

fn database_health<T: DbHealthChecker>(database: Option<&T>) -> serde_json::Value {
    match database {
        None => serde_json::json!({ "initialized": false }),
        Some(database) => match database.get_health() {
            Ok(health) => serde_json::json!({
                "initialized": true,
                "dbHealthcheck": {
                    "path": health.path,
                    "diskSize": health.disk_size,
                    "healthy": health.healthy
                }
            }),
            Err(error) => serde_json::json!({ "initialized": true, "error": error.to_string() }),
        },
    }
}

fn handle_health(state: &DaemonState, request_id: u64, params: HealthParams) -> Response {
    if contains_nul(&params.path) {
        return Response::err(request_id, NUL_INPUT_ERROR);
    }
    let path = if params.path.is_empty() {
        std::env::current_dir().unwrap_or_default()
    } else {
        PathBuf::from(&params.path)
    };
    match with_picker(state, params.handle, |instance, picker| {
        let version = git2::Version::get().libgit2_version();
        let mut git = match git2::Repository::discover(&path) {
            Ok(repo) => {
                let mut info = serde_json::json!({
                    "available": true,
                    "repositoryFound": true
                });
                if let Some(workdir) = repo.workdir() {
                    info["workdir"] = workdir.to_string_lossy().into_owned().into();
                }
                info
            }
            Err(error) => serde_json::json!({
                "available": true,
                "repositoryFound": false,
                "error": error.message()
            }),
        };
        git["libgit2Version"] = format!("{}.{}.{}", version.0, version.1, version.2).into();

        let frecency = match instance.frecency.read() {
            Ok(guard) => database_health(guard.as_ref()),
            Err(error) => serde_json::json!({ "error": error.to_string() }),
        };
        let history = match instance.query_tracker.read() {
            Ok(guard) => database_health(guard.as_ref()),
            Err(error) => serde_json::json!({ "error": error.to_string() }),
        };
        let mut health = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "git": git,
            "filePicker": {
                "initialized": true,
                "basePath": picker.base_path(),
                "isScanning": picker.is_scan_active(),
                "indexedFiles": picker.live_file_count()
            },
            "frecency": frecency,
            "queryTracker": history
        });
        if let Some(error) = picker.scan_error() {
            health["filePicker"]["error"] = error.into();
        }
        Ok(health)
    }) {
        Ok(data) => Response::ok(request_id, data),
        Err(error) => Response::err(request_id, error),
    }
}

enum ReadLineStatus {
    Line(String),
    TooLong,
    Eof,
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<ReadLineStatus> {
    let mut buf = Vec::new();
    let mut overflow = false;
    let mut saw_any = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if !saw_any {
                return Ok(ReadLineStatus::Eof);
            }
            break;
        }
        saw_any = true;
        if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
            if !overflow {
                if buf.len() + newline_pos > max_bytes {
                    overflow = true;
                } else {
                    buf.extend_from_slice(&available[..newline_pos]);
                }
            }
            reader.consume(newline_pos + 1);
            break;
        } else {
            if !overflow {
                if buf.len() + available.len() > max_bytes {
                    overflow = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(available);
                }
            }
            let len = available.len();
            reader.consume(len);
        }
    }

    if overflow {
        return Ok(ReadLineStatus::TooLong);
    }
    if buf.ends_with(b"\r") {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(ReadLineStatus::Line)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Request line is not valid UTF-8"))
}

fn dispatch_request(
    request: Request,
    state: &Arc<DaemonState>,
    queue: &Arc<WorkQueue>,
    writer: &SharedWriter,
) -> bool {
    let request_id = request.request_id;
    match request.op {
        Operation::Shutdown => {
            state.request_shutdown(Some(request_id));
            return false;
        }
        Operation::Destroy(params) => {
            // Detach and signal close immediately on the reader loop so any
            // blocked `wait_for_scan` unblocks even under heavy search load.
            let detached = state.detach_instance(params.handle);
            let Some(work_guard) = state.begin_work() else {
                drop(detached);
                send_response(
                    writer,
                    state,
                    &Response::err(request_id, "Search daemon is shutting down."),
                );
                return false;
            };
            let state_cl = Arc::clone(state);
            let writer_cl = Arc::clone(writer);
            let pushed = queue.push(Box::new(move || {
                let _guard = work_guard;
                let response = guarded_response(request_id, || {
                    if let Some(instance) = detached {
                        instance.close_resources();
                    }
                    Response::ok_empty(request_id)
                });
                send_response(&writer_cl, &state_cl, &response);
            }));
            if !pushed {
                send_response(
                    writer,
                    state,
                    &Response::err(request_id, "Search daemon is shutting down."),
                );
                return false;
            }
        }
        Operation::WaitForScan(params) => {
            // Run on a dedicated bounded waiter thread so blocking scan waits
            // can never starve the search/grep worker pool.
            let Some(work_guard) = state.begin_work() else {
                send_response(
                    writer,
                    state,
                    &Response::err(request_id, "Search daemon is shutting down."),
                );
                return false;
            };
            let prev = state.active_waiters.fetch_add(1, Ordering::AcqRel);
            if prev >= MAX_CONCURRENT_WAITERS {
                state.active_waiters.fetch_sub(1, Ordering::AcqRel);
                drop(work_guard);
                send_response(
                    writer,
                    state,
                    &Response::err(request_id, "Too many concurrent wait_for_scan operations."),
                );
                return true;
            }
            let waiter_guard = WaiterGuard {
                state: Arc::clone(state),
            };
            let state_cl = Arc::clone(state);
            let writer_cl = Arc::clone(writer);
            let spawn_res = thread::Builder::new()
                .name("search-wait".to_owned())
                .spawn(move || {
                    let _work_guard = work_guard;
                    let _waiter_guard = waiter_guard;
                    let response = guarded_response(request_id, || {
                        handle_wait_for_scan(&state_cl, request_id, params)
                    });
                    send_response(&writer_cl, &state_cl, &response);
                });
            if let Err(error) = spawn_res {
                send_response(
                    writer,
                    state,
                    &Response::err(
                        request_id,
                        format!("Failed to spawn wait_for_scan thread: {error}"),
                    ),
                );
            }
        }
        op => {
            let Some(work_guard) = state.begin_work() else {
                send_response(
                    writer,
                    state,
                    &Response::err(request_id, "Search daemon is shutting down."),
                );
                return false;
            };
            let state_cl = Arc::clone(state);
            let writer_cl = Arc::clone(writer);
            let pushed = queue.push(Box::new(move || {
                let _guard = work_guard;
                let response = guarded_response(request_id, || match op {
                    Operation::Create(params) => handle_create(&state_cl, request_id, params),
                    Operation::Files(params) => handle_files(&state_cl, request_id, params),
                    Operation::Mixed(params) => handle_mixed(&state_cl, request_id, params),
                    Operation::Grep(params) => handle_grep(&state_cl, request_id, params),
                    Operation::MultiGrep(params) => {
                        handle_multi_grep(&state_cl, request_id, params)
                    }
                    Operation::Scan(params) => handle_scan(&state_cl, request_id, params.handle),
                    Operation::Progress(params) => {
                        handle_progress(&state_cl, request_id, params.handle)
                    }
                    Operation::Health(params) => handle_health(&state_cl, request_id, params),
                    Operation::Destroy(_) | Operation::WaitForScan(_) | Operation::Shutdown => {
                        unreachable!()
                    }
                });
                send_response(&writer_cl, &state_cl, &response);
            }));
            if !pushed {
                send_response(
                    writer,
                    state,
                    &Response::err(request_id, "Search daemon is shutting down."),
                );
                return false;
            }
        }
    }
    true
}

#[derive(Debug, PartialEq, Eq)]
enum ExitReason {
    StdinEof,
    ShutdownOp,
    IdleTimeout,
}

fn run_server<R, W>(reader: R, writer: W, idle_timeout_ms: u64) -> ExitReason
where
    R: BufRead + Send + 'static,
    W: Write + Send + 'static,
{
    let state = Arc::new(DaemonState::new());
    let queue = Arc::new(WorkQueue::new());
    let shared_writer: SharedWriter = Arc::new(Mutex::new(Box::new(writer)));

    let num_workers = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 16);
    let mut workers = Vec::with_capacity(num_workers);
    for idx in 0..num_workers {
        let q = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name(format!("search-worker-{idx}"))
            .spawn(move || {
                while let Some(job) = q.pop() {
                    job();
                }
            })
            .expect("spawn search worker thread");
        workers.push(handle);
    }

    let reader_state = Arc::clone(&state);
    let reader_queue = Arc::clone(&queue);
    let reader_writer = Arc::clone(&shared_writer);
    let reader_thread = thread::Builder::new()
        .name("search-stdin".to_owned())
        .spawn(move || {
            let mut reader = reader;
            loop {
                match read_bounded_line(&mut reader, MAX_LINE_BYTES) {
                    Ok(ReadLineStatus::Eof) => {
                        reader_state.mark_stdin_eof();
                        break;
                    }
                    Ok(ReadLineStatus::TooLong) => {
                        send_response(
                            &reader_writer,
                            &reader_state,
                            &Response::err(0, "Request exceeds maximum frame size"),
                        );
                    }
                    Ok(ReadLineStatus::Line(line)) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        match Request::parse(trimmed) {
                            Ok(req) => {
                                if !dispatch_request(
                                    req,
                                    &reader_state,
                                    &reader_queue,
                                    &reader_writer,
                                ) {
                                    break;
                                }
                            }
                            Err((request_id, error)) => {
                                send_response(
                                    &reader_writer,
                                    &reader_state,
                                    &Response::err(request_id, error),
                                );
                            }
                        }
                    }
                    Err(error) => {
                        if error.kind() == io::ErrorKind::InvalidData {
                            send_response(
                                &reader_writer,
                                &reader_state,
                                &Response::err(0, error.to_string()),
                            );
                            continue;
                        }
                        reader_state.mark_stdin_eof();
                        break;
                    }
                }
            }
        })
        .expect("spawn stdin reader thread");

    let idle_timeout = if idle_timeout_ms == 0 {
        None
    } else {
        Some(Duration::from_millis(idle_timeout_ms))
    };

    let (exit_reason, shutdown_request_id) = {
        let mut lc = state.lifecycle_mu.lock();
        loop {
            if lc.shutting_down {
                let reason = if lc.shutdown_request_id.is_some() {
                    ExitReason::ShutdownOp
                } else {
                    ExitReason::StdinEof
                };
                break (reason, lc.shutdown_request_id);
            }
            if let Some(timeout) = idle_timeout
                && lc.active_handles == 0
                && lc.in_flight == 0
            {
                let elapsed = lc.last_activity.elapsed();
                if elapsed >= timeout {
                    lc.shutting_down = true;
                    break (ExitReason::IdleTimeout, None);
                }
                state.lifecycle_cv.wait_for(&mut lc, timeout - elapsed);
            } else {
                state.lifecycle_cv.wait(&mut lc);
            }
        }
    };

    // Release all active pickers/watchers/DBs before draining workers so any
    // in-flight `wait_for_scan` threads wake up immediately.
    state.close_all_handles();
    queue.close();
    for worker in workers {
        let _ = worker.join();
    }
    state.wait_for_in_flight_zero(Duration::from_secs(2));

    if let Some(req_id) = shutdown_request_id {
        send_response(&shared_writer, &state, &Response::ok_empty(req_id));
    }
    let _ = shared_writer.lock().flush();

    if exit_reason == ExitReason::StdinEof {
        let _ = reader_thread.join();
    }

    exit_reason
}

fn parse_args() -> Result<u64, String> {
    let mut idle_timeout_ms = DEFAULT_IDLE_TIMEOUT_MS;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--idle-timeout-ms" {
            let value = args
                .next()
                .ok_or_else(|| "Missing value for --idle-timeout-ms".to_owned())?;
            idle_timeout_ms = value
                .parse::<u64>()
                .map_err(|_| format!("Invalid --idle-timeout-ms value: {value}"))?;
        } else if let Some(value) = arg.strip_prefix("--idle-timeout-ms=") {
            idle_timeout_ms = value
                .parse::<u64>()
                .map_err(|_| format!("Invalid --idle-timeout-ms value: {value}"))?;
        } else {
            return Err(format!("Unknown argument: {arg}"));
        }
    }
    Ok(idle_timeout_ms)
}

fn main() {
    let idle_timeout_ms = match parse_args() {
        Ok(value) => value,
        Err(error) => {
            eprintln!("metis_search_daemon: {error}");
            std::process::exit(2);
        }
    };

    let reader = BufReader::new(io::stdin());
    let writer = BufWriter::new(io::stdout());
    let reason = run_server(reader, writer, idle_timeout_ms);
    // On ShutdownOp or IdleTimeout, the stdin reader thread may still be
    // blocked in read(0). All handles/workers/stdout are already cleanly
    // flushed and dropped, so exit cleanly now.
    if reason != ExitReason::StdinEof {
        std::process::exit(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Cursor, PipeReader, PipeWriter};
    use tempfile::TempDir;

    fn make_fixture_repo() -> TempDir {
        let dir = TempDir::new().expect("create temp dir");
        fs::create_dir_all(dir.path().join("src/utils")).unwrap();
        fs::create_dir_all(dir.path().join("docs")).unwrap();
        fs::write(
            dir.path().join("src/main.rs"),
            "fn main() {\n    let alpha = 1;\n    println!(\"hello alpha\");\n    let beta = 2;\n}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/utils/helper.rs"),
            "// Helper module\npub fn compute_alpha(x: i32) -> i32 {\n    x + 42\n}\npub fn compute_gamma() {}\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("docs/guide.md"),
            "# Guide\nLine before\nNeedleToken ALPHA_UPPER\nLine after\n",
        )
        .unwrap();
        for idx in 0..8 {
            fs::write(
                dir.path().join(format!("src/page_{idx:02}.txt")),
                format!("paginated_token in file {idx}\nsecond line {idx}\n"),
            )
            .unwrap();
        }
        dir
    }

    fn pipe_pair() -> (PipeReader, PipeWriter) {
        io::pipe().expect("create os pipe")
    }

    struct TestClient {
        req_tx: PipeWriter,
        resp_rx: BufReader<PipeReader>,
        next_id: u64,
    }

    impl TestClient {
        fn send(&mut self, op: &str, params: serde_json::Value) -> Response {
            let id = self.next_id;
            self.next_id += 1;
            let payload = serde_json::json!({
                "request_id": id,
                "op": op,
                "params": params,
            });
            writeln!(self.req_tx, "{payload}").unwrap();
            self.req_tx.flush().unwrap();
            let mut line = String::new();
            self.resp_rx.read_line(&mut line).unwrap();
            let resp: Response = serde_json::from_str(&line).expect("parse response json");
            assert_eq!(resp.request_id, id);
            resp
        }
    }

    fn start_test_server(idle_timeout_ms: u64) -> (TestClient, thread::JoinHandle<ExitReason>) {
        let (req_rx, req_tx) = pipe_pair();
        let (resp_rx, resp_tx) = pipe_pair();
        let handle = thread::spawn(move || {
            run_server(BufReader::new(req_rx), BufWriter::new(resp_tx), idle_timeout_ms)
        });
        let client = TestClient {
            req_tx,
            resp_rx: BufReader::new(resp_rx),
            next_id: 1,
        };
        (client, handle)
    }

    #[test]
    fn full_search_lifecycle_and_pagination() {
        let repo = make_fixture_repo();
        let db_dir = TempDir::new().unwrap();
        let frecency_path = db_dir.path().join("frecency");
        let history_path = db_dir.path().join("history");

        let (mut client, server) = start_test_server(0);

        // 1. Create with frecency & history DBs
        let created = client.send(
            "create",
            serde_json::json!({
                "basePath": repo.path().to_string_lossy(),
                "frecencyDbPath": frecency_path.to_string_lossy(),
                "historyDbPath": history_path.to_string_lossy(),
                "enableFsRootScanning": false,
                "enableHomeDirScanning": false,
                "followSymlinks": false
            }),
        );
        assert!(created.ok, "create failed: {:?}", created.error);
        let handle = created.data.unwrap()["handle"].as_u64().unwrap();
        assert!(handle >= 1);

        // 2. Wait for scan
        let waited = client.send(
            "wait_for_scan",
            serde_json::json!({ "handle": handle, "timeoutMs": 10_000 }),
        );
        assert!(waited.ok, "wait_for_scan failed: {:?}", waited.error);
        assert_eq!(waited.data.unwrap()["ready"], true);

        // 3. Progress check
        let progress = client.send("progress", serde_json::json!({ "handle": handle }));
        assert!(progress.ok);
        let prog_data: ProgressData = serde_json::from_value(progress.data.unwrap()).unwrap();
        assert!(prog_data.is_ready);
        assert!(prog_data.scanned_files_count >= 11);
        assert!(prog_data.index_version >= 1);

        // 4. File search (fuzzy + glob + unsupported type:)
        let files = client.send(
            "files",
            serde_json::json!({ "handle": handle, "query": "helper.rs", "offset": 0, "pageSize": 10 }),
        );
        assert!(files.ok, "files failed: {:?}", files.error);
        let files_data: SearchResultData = serde_json::from_value(files.data.unwrap()).unwrap();
        assert!(files_data.total_matched >= 1);
        assert!(files_data
            .items
            .iter()
            .any(|item| item.relative_path.ends_with("src/utils/helper.rs")));

        let bad_type = client.send(
            "files",
            serde_json::json!({ "handle": handle, "query": "type:rust main", "offset": 0, "pageSize": 10 }),
        );
        assert!(!bad_type.ok);
        assert_eq!(bad_type.error.as_deref(), Some(TYPE_ERROR));

        // 5. Mixed search (files and directories)
        let mixed = client.send(
            "mixed",
            serde_json::json!({ "handle": handle, "query": "utils", "pageSize": 20 }),
        );
        assert!(mixed.ok, "mixed failed: {:?}", mixed.error);
        let mixed_data: MixedSearchResultData =
            serde_json::from_value(mixed.data.unwrap()).unwrap();
        assert!(!mixed_data.items.is_empty());

        // 6. Grep with context + smart_case + regex + regex fallback
        let grep = client.send(
            "grep",
            serde_json::json!({
                "handle": handle,
                "pattern": "NeedleToken",
                "constraints": "docs/**",
                "mode": "plain",
                "smartCase": false,
                "beforeContext": 1,
                "afterContext": 1,
                "pageSize": 20
            }),
        );
        assert!(grep.ok, "grep failed: {:?}", grep.error);
        let grep_data: GrepResultData = serde_json::from_value(grep.data.unwrap()).unwrap();
        assert_eq!(grep_data.items.len(), 1);
        assert_eq!(grep_data.items[0].relative_path, "docs/guide.md");
        assert_eq!(grep_data.items[0].line_number, 3);
        assert_eq!(
            grep_data.items[0].context_before.as_deref(),
            Some(&["Line before".to_owned()][..])
        );
        assert_eq!(
            grep_data.items[0].context_after.as_deref(),
            Some(&["Line after".to_owned()][..])
        );

        let bad_regex = client.send(
            "grep",
            serde_json::json!({
                "handle": handle,
                "pattern": "[unterminated",
                "mode": "regex",
                "pageSize": 20
            }),
        );
        assert!(bad_regex.ok);
        let bad_regex_data: GrepResultData =
            serde_json::from_value(bad_regex.data.unwrap()).unwrap();
        assert!(bad_regex_data.regex_fallback_error.is_some());

        // 7. Grep cursor pagination + stale index_version rejection
        let page1 = client.send(
            "grep",
            serde_json::json!({
                "handle": handle,
                "pattern": "paginated_token",
                "mode": "plain",
                "pageSize": 2
            }),
        );
        assert!(page1.ok);
        let page1_data: GrepResultData = serde_json::from_value(page1.data.unwrap()).unwrap();
        assert_eq!(page1_data.items.len(), 2);
        assert!(page1_data.next_file_offset > 0);
        assert!(page1_data.index_version > 0);

        let page2 = client.send(
            "grep",
            serde_json::json!({
                "handle": handle,
                "pattern": "paginated_token",
                "mode": "plain",
                "pageSize": 2,
                "fileOffset": page1_data.next_file_offset,
                "expectedIndexVersion": page1_data.index_version
            }),
        );
        assert!(page2.ok, "page2 failed: {:?}", page2.error);
        let page2_data: GrepResultData = serde_json::from_value(page2.data.unwrap()).unwrap();
        assert_eq!(page2_data.items.len(), 2);
        assert_ne!(
            page1_data.items[0].relative_path,
            page2_data.items[0].relative_path
        );

        let stale = client.send(
            "grep",
            serde_json::json!({
                "handle": handle,
                "pattern": "paginated_token",
                "mode": "plain",
                "pageSize": 2,
                "fileOffset": page1_data.next_file_offset,
                "expectedIndexVersion": page1_data.index_version + 999
            }),
        );
        assert!(!stale.ok);
        assert_eq!(stale.error.as_deref(), Some(CONTENT_CURSOR_ERROR));

        // 8. Multi-grep
        let multi = client.send(
            "multi_grep",
            serde_json::json!({
                "handle": handle,
                "patterns": ["compute_gamma", "NeedleToken"],
                "pageSize": 20
            }),
        );
        assert!(multi.ok, "multi_grep failed: {:?}", multi.error);
        let multi_data: GrepResultData = serde_json::from_value(multi.data.unwrap()).unwrap();
        assert_eq!(multi_data.items.len(), 2);

        let bad_multi = client.send(
            "multi_grep",
            serde_json::json!({
                "handle": handle,
                "patterns": ["line1\nline2"],
                "pageSize": 20
            }),
        );
        assert!(!bad_multi.ok);

        // 9. Rescan + Health check
        let scan = client.send("scan", serde_json::json!({ "handle": handle }));
        assert!(scan.ok, "scan failed: {:?}", scan.error);

        let health = client.send(
            "health",
            serde_json::json!({ "handle": handle, "path": repo.path().to_string_lossy() }),
        );
        assert!(health.ok, "health failed: {:?}", health.error);
        let health_val = health.data.unwrap();
        assert_eq!(health_val["version"], "0.11.0");
        assert_eq!(health_val["filePicker"]["initialized"], true);
        assert_eq!(health_val["frecency"]["initialized"], true);
        assert_eq!(health_val["queryTracker"]["initialized"], true);
        assert_eq!(health_val["git"]["available"], true);

        // 10. Destroy + verify post-destroy rejection
        let destroyed = client.send("destroy", serde_json::json!({ "handle": handle }));
        assert!(destroyed.ok);

        let after_destroy = client.send("progress", serde_json::json!({ "handle": handle }));
        assert!(!after_destroy.ok);
        assert_eq!(after_destroy.error.as_deref(), Some(CLOSED_ERROR));

        // 11. Clean shutdown op
        let shutdown = client.send("shutdown", serde_json::json!({}));
        assert!(shutdown.ok);
        drop(client);
        assert_eq!(server.join().unwrap(), ExitReason::ShutdownOp);
    }

    #[test]
    fn idle_timeout_exits_when_no_handles_active() {
        let (_client, server) = start_test_server(80);
        let reason = server.join().unwrap();
        assert_eq!(reason, ExitReason::IdleTimeout);
    }

    #[test]
    fn stdin_eof_cleans_up_active_handles() {
        let repo = make_fixture_repo();
        let (mut client, server) = start_test_server(0);
        let created = client.send(
            "create",
            serde_json::json!({ "basePath": repo.path().to_string_lossy() }),
        );
        assert!(created.ok);
        // Drop client without destroying handle -> EOF should drop handle and exit cleanly.
        drop(client);
        assert_eq!(server.join().unwrap(), ExitReason::StdinEof);
    }

    #[test]
    fn bounded_line_reader_rejects_oversized_frame_without_losing_sync() {
        let data = b"12345678901\nok\n";
        let mut cursor = Cursor::new(&data[..]);
        assert!(matches!(
            read_bounded_line(&mut cursor, 5).unwrap(),
            ReadLineStatus::TooLong
        ));
        match read_bounded_line(&mut cursor, 5).unwrap() {
            ReadLineStatus::Line(line) => assert_eq!(line, "ok"),
            _ => panic!("expected synced second line"),
        }
        assert!(matches!(
            read_bounded_line(&mut cursor, 5).unwrap(),
            ReadLineStatus::Eof
        ));
    }

    #[test]
    fn concurrent_multi_handle_and_malformed_request_recovery() {
        let repo_a = make_fixture_repo();
        let repo_b = TempDir::new().unwrap();
        fs::write(repo_b.path().join("only_in_b.txt"), "unique_token_beta\n").unwrap();

        let (mut client, server) = start_test_server(0);

        let create_a = client.send(
            "create",
            serde_json::json!({ "basePath": repo_a.path().to_string_lossy() }),
        );
        let create_b = client.send(
            "create",
            serde_json::json!({ "basePath": repo_b.path().to_string_lossy() }),
        );
        assert!(create_a.ok && create_b.ok);
        let handle_a = create_a.data.unwrap()["handle"].as_u64().unwrap();
        let handle_b = create_b.data.unwrap()["handle"].as_u64().unwrap();
        assert_ne!(handle_a, handle_b);

        assert_eq!(
            client
                .send(
                    "wait_for_scan",
                    serde_json::json!({ "handle": handle_a, "timeoutMs": 10_000 })
                )
                .data
                .unwrap()["ready"],
            true
        );
        assert_eq!(
            client
                .send(
                    "wait_for_scan",
                    serde_json::json!({ "handle": handle_b, "timeoutMs": 10_000 })
                )
                .data
                .unwrap()["ready"],
            true
        );

        // Send an unknown op + two searches back-to-back before reading any response.
        let id_unknown = client.next_id;
        let id_a = client.next_id + 1;
        let id_b = client.next_id + 2;
        client.next_id += 3;
        writeln!(
            client.req_tx,
            "{}",
            serde_json::json!({ "request_id": id_unknown, "op": "bogus_op", "params": {} })
        )
        .unwrap();
        writeln!(
            client.req_tx,
            "{}",
            serde_json::json!({
                "request_id": id_a,
                "op": "grep",
                "params": { "handle": handle_a, "pattern": "NeedleToken", "pageSize": 10 }
            })
        )
        .unwrap();
        writeln!(
            client.req_tx,
            "{}",
            serde_json::json!({
                "request_id": id_b,
                "op": "grep",
                "params": { "handle": handle_b, "pattern": "unique_token_beta", "pageSize": 10 }
            })
        )
        .unwrap();
        client.req_tx.flush().unwrap();

        let mut responses = HashMap::new();
        for _ in 0..3 {
            let mut line = String::new();
            client.resp_rx.read_line(&mut line).unwrap();
            let resp: Response = serde_json::from_str(&line).unwrap();
            responses.insert(resp.request_id, resp);
        }

        assert!(!responses[&id_unknown].ok);
        assert!(responses[&id_a].ok);
        assert!(responses[&id_b].ok);
        let grep_a: GrepResultData =
            serde_json::from_value(responses[&id_a].data.clone().unwrap()).unwrap();
        let grep_b: GrepResultData =
            serde_json::from_value(responses[&id_b].data.clone().unwrap()).unwrap();
        assert_eq!(grep_a.items[0].relative_path, "docs/guide.md");
        assert_eq!(grep_b.items[0].relative_path, "only_in_b.txt");

        assert!(client.send("destroy", serde_json::json!({ "handle": handle_a })).ok);
        assert!(client.send("destroy", serde_json::json!({ "handle": handle_b })).ok);
        assert!(client.send("shutdown", serde_json::json!({})).ok);
        drop(client);
        assert_eq!(server.join().unwrap(), ExitReason::ShutdownOp);
    }
}
