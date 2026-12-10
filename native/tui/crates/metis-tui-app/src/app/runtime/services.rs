use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use metis_tui_tty::writer::EnvLookup;
use metis_tui_widgets::{
    SearchDaemonClient, ServeIpcClient, ServiceOutcome, WakeCallback,
    shared_search_daemon_endpoint, shared_serve_ipc_endpoint,
};
use tokio::sync::Notify;

use crate::app::{AppCommand, AppState};

const SERVICE_FALLBACK_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct NativeServicesRuntime {
    serve: Option<ServeIpcClient>,
    search: Option<SearchDaemonClient>,
    pub notify: Arc<Notify>,
    git_pending: bool,
    search_pending: bool,
    git_deadline: Option<Instant>,
    search_deadline: Option<Instant>,
}

impl NativeServicesRuntime {
    pub(super) fn from_env(env: &impl EnvLookup) -> Self {
        let notify = Arc::new(Notify::new());
        let wake_cb: WakeCallback = {
            let n = Arc::clone(&notify);
            Arc::new(move || n.notify_one())
        };
        Self {
            serve: resolve_serve_ipc_endpoint(env)
                .map(|ep| ServeIpcClient::new(ep).with_wake_cb(Arc::clone(&wake_cb))),
            search: resolve_search_daemon_endpoint(env)
                .map(|ep| SearchDaemonClient::new(ep).with_wake_cb(wake_cb)),
            notify,
            git_pending: false,
            search_pending: false,
            git_deadline: None,
            search_deadline: None,
        }
    }

    pub(super) fn has_search(&self) -> bool {
        self.search.is_some()
    }

    pub(super) fn has_pending_poll(&self) -> bool {
        self.git_pending || self.search_pending
    }

    pub(super) fn fallback_deadline(&self) -> Option<Instant> {
        [
            self.git_pending.then_some(self.git_deadline).flatten(),
            self.search_pending.then_some(self.search_deadline).flatten(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(super) fn request_git(&mut self, cwd: PathBuf) {
        if let Some(client) = &self.serve {
            client.request_git_changes(cwd);
            self.git_pending = true;
            self.git_deadline = Some(Instant::now() + SERVICE_FALLBACK_TIMEOUT);
        }
    }

    pub(super) fn request_search(
        &mut self,
        state: &mut AppState,
        query: String,
        limit: u32,
    ) -> Option<AppCommand> {
        if let Some(client) = &self.search {
            let daemon_gen = client.request_file_search(state.cwd_path.clone(), query, limit);
            state.set_pending_search_daemon_gen(daemon_gen);
            self.search_pending = true;
            self.search_deadline = Some(Instant::now() + SERVICE_FALLBACK_TIMEOUT);
            None
        } else {
            state.apply_search_daemon_result(ServiceOutcome::Unavailable("disabled".into()))
        }
    }

    pub(super) fn poll(&mut self, state: &mut AppState) -> (bool, Vec<AppCommand>) {
        let now = Instant::now();
        let mut dirty = false;
        let mut cmds = Vec::new();
        if self.git_pending
            && let Some(client) = &self.serve
            && let Some(outcome) = client.poll_git_changes()
        {
            self.git_pending = false;
            self.git_deadline = None;
            if matches!(outcome, ServiceOutcome::Ready(_)) {
                dirty = true;
            }
            state.apply_git_changes(outcome);
        }
        if self.git_pending && self.git_deadline.is_some_and(|d| now >= d) {
            self.git_deadline = None;
        }
        while self.search_pending
            && let Some(client) = &self.search
            && let Some(outcome) = client.poll_file_search()
        {
            if let Some(cmd) = state.apply_search_daemon_result(outcome) {
                cmds.push(cmd);
            }
            self.search_pending = state.has_pending_search();
            if !self.search_pending {
                self.search_deadline = None;
                dirty = true;
            }
        }
        if self.search_pending && self.search_deadline.is_some_and(|d| now >= d) {
            self.search_deadline = None;
        }
        (dirty, cmds)
    }
}

pub(super) fn native_pkg_name() -> &'static str {
    if cfg!(windows) {
        "metis-native-win32-x64"
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "metis-native-darwin-arm64"
        } else {
            "metis-native-darwin-x64"
        }
    } else {
        "metis-native-linux-x64"
    }
}

pub(super) fn native_exe_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

fn find_in_native_root(root: &Path, exe_name: &str) -> Option<PathBuf> {
    let pkg = native_pkg_name();
    let nm = root
        .join("node_modules")
        .join("@rycen7822")
        .join(pkg)
        .join("bin")
        .join(exe_name);
    if nm.is_file() {
        return Some(nm);
    }
    let local = root.join("packages").join(pkg).join("bin").join(exe_name);
    if local.is_file() {
        return Some(local);
    }
    None
}

fn find_in_ancestors(root: &Path, max_depth: usize, exe_name: &str) -> Option<PathBuf> {
    root.ancestors()
        .take(max_depth)
        .find_map(|ancestor| find_in_native_root(ancestor, exe_name))
}

fn find_bundled_native_tool(stem: &str, env: &impl EnvLookup) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    find_bundled_native_tool_with(stem, env, exe.as_deref(), cwd.as_deref())
}

pub(super) fn find_bundled_native_tool_with(
    stem: &str,
    env: &impl EnvLookup,
    exe: Option<&Path>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let exe_name = native_exe_name(stem);
    if let Some(bin_dir) = env.get("METIS_NATIVE_BIN_DIR").filter(|s| !s.trim().is_empty()) {
        let candidate = PathBuf::from(bin_dir.trim()).join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    if let Some(pkg_root) = env.get("METIS_PACKAGE_ROOT").filter(|s| !s.trim().is_empty())
        && let Some(found) = find_in_ancestors(&PathBuf::from(pkg_root.trim()), 4, &exe_name)
    {
        return Some(found);
    }
    if let Some(exe_path) = exe {
        if let Some(bin_dir) = exe_path.parent() {
            let sibling = bin_dir.join(&exe_name);
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Ok(raw_root) = std::fs::read_to_string(bin_dir.join("metis-package-root.txt")) {
                let trimmed = raw_root.trim();
                if !trimmed.is_empty()
                    && let Some(found) = find_in_ancestors(&PathBuf::from(trimmed), 4, &exe_name)
                {
                    return Some(found);
                }
            }
        }
        if let Some(found) = find_in_ancestors(exe_path, 7, &exe_name) {
            return Some(found);
        }
    }
    if let Some(cwd_path) = cwd
        && let Some(found) = find_in_ancestors(cwd_path, 6, &exe_name)
    {
        return Some(found);
    }
    None
}

fn resolve_serve_ipc_endpoint(env: &impl EnvLookup) -> Option<String> {
    if let Some(ep) = env.get("METIS_SERVE_IPC_ENDPOINT").filter(|s| !s.trim().is_empty()) {
        return Some(ep);
    }
    if let Some(bin) = env.get("METIS_SERVE_IPC_BIN").filter(|s| !s.trim().is_empty()) {
        return shared_serve_ipc_endpoint(&bin);
    }
    let bin = find_bundled_native_tool("metis_serve_ipc", env)?;
    shared_serve_ipc_endpoint(&bin.to_string_lossy())
}

fn resolve_search_daemon_endpoint(env: &impl EnvLookup) -> Option<String> {
    if env.get("METIS_SEARCH_NO_DAEMON").as_deref() == Some("1")
        || env.get("METIS_SEARCH_DAEMON_BIN").is_some()
    {
        return None;
    }
    if let Some(ep) = env
        .get("METIS_SEARCH_DAEMON_ENDPOINT")
        .filter(|s| !s.trim().is_empty())
    {
        return Some(ep);
    }
    let bin = find_bundled_native_tool("metis_search_daemon", env)?;
    Some(shared_search_daemon_endpoint(&bin.to_string_lossy()))
}
