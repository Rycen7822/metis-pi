//! Request-owned state for the shared process. Never mutate process env or cwd.
use crate::Result;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsString,
    fmt::{self, Write as _},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

thread_local! { static CURRENT: RefCell<Option<Arc<Context>>> = const { RefCell::new(None) }; }
pub(crate) const VARIABLES: &[&str] = &[
    "SGREP_CACHE_POLICY_REQUEST",
    "SGREP_CACHE_DIR",
    "SGREP_CACHE_MAX_BYTES",
    "SGREP_STAGE_TIMINGS_PATH",
    "SGREP_RETRIEVAL_TRACE_PATH",
    "SGREP_CACHE_DIAGNOSTICS_PATH",
    "SGREP_DIAGNOSTICS_PATH",
];
pub(crate) struct Context {
    pub vars: BTreeMap<String, Option<String>>,
    pub control: Arc<Control>,
}
#[derive(Debug)]
struct Cancelled;
impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CANCELLED: semantic request cancelled or expired")
    }
}
impl std::error::Error for Cancelled {}

pub(crate) struct Control {
    cancelled: AtomicBool,
    deadline: Instant,
    log: Mutex<String>,
    metrics: Mutex<serde_json::Value>,
}
impl Control {
    pub fn new(timeout: Duration) -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            deadline: Instant::now() + timeout,
            log: Mutex::new(String::new()),
            metrics: Mutex::new(serde_json::json!({})),
        }
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    pub fn check(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            self.cancel();
        }
        if self.cancelled.load(Ordering::Acquire) {
            Err(Box::new(Cancelled))
        } else {
            Ok(())
        }
    }
    pub fn poll(&self) {
        if self.cancelled.load(Ordering::Acquire) || Instant::now() >= self.deadline {
            self.cancel();
        }
    }
    pub fn note(&self, args: fmt::Arguments<'_>) {
        let mut text = self.log.lock().unwrap_or_else(|e| e.into_inner());
        if text.len() < 65536 {
            let _ = writeln!(text, "{args}");
            if text.len() > 65536 {
                let mut end = 65536;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
        }
    }
    pub fn log(&self) -> String {
        self.log.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub fn metrics(&self) -> serde_json::Value {
        self.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn work(&self, value: serde_json::Value) {
        self.metrics.lock().unwrap_or_else(|e| e.into_inner())["work"] = value;
    }
}
pub(crate) fn computing_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
}

pub(crate) fn offline_assets() -> bool {
    matches!(
        std::env::var("HF_HUB_OFFLINE")
            .unwrap_or_default()
            .to_uppercase()
            .as_str(),
        "1" | "TRUE" | "YES" | "ON"
    )
}

pub(crate) fn current() -> Option<Arc<Context>> {
    CURRENT.with(|c| c.borrow().clone())
}
pub(crate) fn enter<T>(context: Arc<Context>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<Context>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|c| *c.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(CURRENT.with(|c| c.replace(Some(context))));
    run()
}
pub(crate) fn check() -> Result<()> {
    CURRENT.with(|c| match c.borrow().as_deref() {
        Some(ctx) => ctx.control.check(),
        None => Ok(()),
    })
}
pub(crate) fn var_os(name: &str) -> Option<OsString> {
    if let Some(c) = current() {
        if let Some(v) = c.vars.get(name) {
            return v.as_ref().map(OsString::from);
        }
    }
    std::env::var_os(name)
}
pub(crate) fn var(name: &str) -> std::result::Result<String, std::env::VarError> {
    match var_os(name) {
        Some(s) => s.into_string().map_err(std::env::VarError::NotUnicode),
        None => Err(std::env::VarError::NotPresent),
    }
}
pub(crate) fn diagnostic(args: fmt::Arguments<'_>) {
    if let Some(c) = current() {
        c.control.note(args);
    } else {
        eprintln!("{args}");
    }
}
/// Admission may wait for this user's writer; eviction probes must NOT use it.
pub(crate) fn lock_exclusive(file: &std::fs::File) -> Result<()> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if current().is_some() => {
                check()?;
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
}
