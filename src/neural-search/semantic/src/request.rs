//! Request-owned state for the shared process. Never mutate process env or cwd.
use crate::Result;
use std::{
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsString,
    fmt::{self, Write as _},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

thread_local! { static CURRENT: RefCell<Option<Arc<Context>>> = const { RefCell::new(None) }; }
static ACTIVE_REQUESTS: AtomicUsize = AtomicUsize::new(0);
const MAX_COLD_THREADS: usize = 16;
pub(crate) const VARIABLES: &[&str] = &[
    "METIS_SEMANTIC_CACHE_POLICY_REQUEST",
    "METIS_SEMANTIC_CACHE_DIR",
    "METIS_SEMANTIC_CACHE_MAX_BYTES",
    "METIS_SEMANTIC_STAGE_TIMINGS_PATH",
    "METIS_SEMANTIC_RETRIEVAL_TRACE_PATH",
    "METIS_SEMANTIC_CACHE_DIAGNOSTICS_PATH",
    "METIS_SEMANTIC_DIAGNOSTICS_PATH",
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
    active_depth: AtomicUsize,
}
impl Control {
    pub fn new(timeout: Duration) -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            deadline: Instant::now() + timeout,
            log: Mutex::new(String::new()),
            metrics: Mutex::new(serde_json::json!({})),
            active_depth: AtomicUsize::new(0),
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

pub(crate) fn active_requests() -> usize {
    ACTIVE_REQUESTS.load(Ordering::Acquire).max(1)
}

pub(crate) fn cold_threads_for(avail: usize, active: usize) -> usize {
    (avail / active.max(1)).clamp(1, MAX_COLD_THREADS)
}

pub(crate) fn cold_computing_threads() -> usize {
    let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
    cold_threads_for(avail, active_requests())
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
    struct Restore {
        prev: Option<Arc<Context>>,
        control: Arc<Control>,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            CURRENT.with(|c| *c.borrow_mut() = self.prev.take());
            if self.control.active_depth.fetch_sub(1, Ordering::AcqRel) == 1 {
                ACTIVE_REQUESTS.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
    let control = Arc::clone(&context.control);
    if control.active_depth.fetch_add(1, Ordering::AcqRel) == 0 {
        ACTIVE_REQUESTS.fetch_add(1, Ordering::AcqRel);
    }
    let _restore = Restore {
        prev: CURRENT.with(|c| c.replace(Some(context))),
        control,
    };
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn cold_threads_scale_proportionally_with_active_requests() {
        assert_eq!(cold_threads_for(20, 0), 16);
        assert_eq!(cold_threads_for(20, 1), 16);
        assert_eq!(cold_threads_for(20, 2), 10);
        assert_eq!(cold_threads_for(20, 3), 6);
        assert_eq!(cold_threads_for(4, 1), 4);
        assert_eq!(cold_threads_for(4, 2), 2);
        assert_eq!(cold_threads_for(4, 3), 1);
        assert_eq!(cold_threads_for(1, 3), 1);
    }

    #[test]
    fn enter_counts_distinct_requests_and_restores_on_panic() {
        let base = ACTIVE_REQUESTS.load(Ordering::Acquire);
        let ctx_a = Arc::new(Context {
            vars: BTreeMap::new(),
            control: Arc::new(Control::new(Duration::from_secs(30))),
        });
        let ctx_b = Arc::new(Context {
            vars: BTreeMap::new(),
            control: Arc::new(Control::new(Duration::from_secs(30))),
        });
        enter(Arc::clone(&ctx_a), || {
            let after_a = ACTIVE_REQUESTS.load(Ordering::Acquire);
            assert!(after_a >= base + 1);
            std::thread::scope(|scope| {
                let c1 = Arc::clone(&ctx_a);
                let h1 = scope.spawn(move || {
                    let ctrl = Arc::clone(&c1.control);
                    enter(c1, || ctrl.active_depth.load(Ordering::Acquire))
                });
                assert!(h1.join().unwrap() >= 2);
            });
            assert_eq!(ctx_a.control.active_depth.load(Ordering::Acquire), 1);
            let ready = Arc::new(Barrier::new(2));
            let release = Arc::new(Barrier::new(2));
            let r1 = Arc::clone(&ready);
            let rel1 = Arc::clone(&release);
            let cb = Arc::clone(&ctx_b);
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    enter(cb, || {
                        r1.wait();
                        rel1.wait();
                    });
                });
                ready.wait();
                assert!(ACTIVE_REQUESTS.load(Ordering::Acquire) >= base + 2);
                release.wait();
            });
            assert_eq!(ctx_b.control.active_depth.load(Ordering::Acquire), 0);
        });
        assert_eq!(ctx_a.control.active_depth.load(Ordering::Acquire), 0);

        let ctx_p = Arc::new(Context {
            vars: BTreeMap::new(),
            control: Arc::new(Control::new(Duration::from_secs(30))),
        });
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            enter(Arc::clone(&ctx_p), || panic!("boom"));
        }));
        assert!(res.is_err());
        assert_eq!(ctx_p.control.active_depth.load(Ordering::Acquire), 0);
    }
}
