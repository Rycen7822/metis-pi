use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::OnceLock;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::bash_parse::BashParser;
use crate::bpe::{BpeService, TokenCompareRequest, TokenCountRequest};
use crate::json_size::json_escaped_length_utf16;
use crate::result_hash::hash_tool_result;
use crate::session_store_napi as ss;
use crate::write_diff::{handle_write_diff_file, handle_write_diff_rows};

#[allow(non_camel_case_types)]
type napi_env = *mut c_void;
#[allow(non_camel_case_types)]
type napi_value = *mut c_void;
#[allow(non_camel_case_types)]
type napi_callback_info = *mut c_void;
#[allow(non_camel_case_types)]
type napi_status = i32;
#[allow(non_camel_case_types)]
type napi_callback = unsafe extern "C" fn(napi_env, napi_callback_info) -> napi_value;

const NAPI_OK: napi_status = 0;

struct NapiApi {
    get_cb_info: unsafe extern "C" fn(
        napi_env,
        napi_callback_info,
        *mut usize,
        *mut napi_value,
        *mut napi_value,
        *mut *mut c_void,
    ) -> napi_status,
    get_value_string_utf8:
        unsafe extern "C" fn(napi_env, napi_value, *mut c_char, usize, *mut usize) -> napi_status,
    get_value_string_utf16:
        unsafe extern "C" fn(napi_env, napi_value, *mut u16, usize, *mut usize) -> napi_status,
    create_string_utf8:
        unsafe extern "C" fn(napi_env, *const c_char, usize, *mut napi_value) -> napi_status,
    get_value_int64: unsafe extern "C" fn(napi_env, napi_value, *mut i64) -> napi_status,
    create_int64: unsafe extern "C" fn(napi_env, i64, *mut napi_value) -> napi_status,
    get_null: unsafe extern "C" fn(napi_env, *mut napi_value) -> napi_status,
    create_function: unsafe extern "C" fn(
        napi_env,
        *const c_char,
        usize,
        napi_callback,
        *mut c_void,
        *mut napi_value,
    ) -> napi_status,
    set_named_property:
        unsafe extern "C" fn(napi_env, napi_value, *const c_char, napi_value) -> napi_status,
    throw_error: unsafe extern "C" fn(napi_env, *const c_char, *const c_char) -> napi_status,
}

#[cfg(unix)]
unsafe extern "C" {
    fn napi_get_cb_info(
        env: napi_env,
        cbinfo: napi_callback_info,
        argc: *mut usize,
        argv: *mut napi_value,
        this_arg: *mut napi_value,
        data: *mut *mut c_void,
    ) -> napi_status;
    fn napi_get_value_string_utf8(
        env: napi_env,
        value: napi_value,
        buf: *mut c_char,
        bufsize: usize,
        result: *mut usize,
    ) -> napi_status;
    fn napi_get_value_string_utf16(
        env: napi_env,
        value: napi_value,
        buf: *mut u16,
        bufsize: usize,
        result: *mut usize,
    ) -> napi_status;
    fn napi_create_string_utf8(
        env: napi_env,
        str_: *const c_char,
        length: usize,
        result: *mut napi_value,
    ) -> napi_status;
    fn napi_get_value_int64(env: napi_env, value: napi_value, result: *mut i64) -> napi_status;
    fn napi_create_int64(env: napi_env, value: i64, result: *mut napi_value) -> napi_status;
    fn napi_get_null(env: napi_env, result: *mut napi_value) -> napi_status;
    fn napi_create_function(
        env: napi_env,
        utf8name: *const c_char,
        length: usize,
        cb: napi_callback,
        data: *mut c_void,
        result: *mut napi_value,
    ) -> napi_status;
    fn napi_set_named_property(
        env: napi_env,
        object: napi_value,
        utf8name: *const c_char,
        value: napi_value,
    ) -> napi_status;
    fn napi_throw_error(env: napi_env, code: *const c_char, msg: *const c_char) -> napi_status;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(lp_module_name: *const c_char) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const c_char) -> *mut c_void;
}

static NAPI: OnceLock<NapiApi> = OnceLock::new();
static BPE: OnceLock<BpeService> = OnceLock::new();

thread_local! {
    static BASH_PARSER: RefCell<Option<BashParser>> = const { RefCell::new(None) };
    static UTF16_SCRATCH: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
}

#[cfg(unix)]
fn init_api() -> Option<&'static NapiApi> {
    Some(NAPI.get_or_init(|| NapiApi {
        get_cb_info: napi_get_cb_info,
        get_value_string_utf8: napi_get_value_string_utf8,
        get_value_string_utf16: napi_get_value_string_utf16,
        create_string_utf8: napi_create_string_utf8,
        get_value_int64: napi_get_value_int64,
        create_int64: napi_create_int64,
        get_null: napi_get_null,
        create_function: napi_create_function,
        set_named_property: napi_set_named_property,
        throw_error: napi_throw_error,
    }))
}

#[cfg(windows)]
unsafe fn load_sym<T>(module: *mut c_void, name: &CStr) -> Option<T> {
    let ptr = unsafe { GetProcAddress(module, name.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { std::mem::transmute_copy(&ptr) })
}

#[cfg(windows)]
fn init_api() -> Option<&'static NapiApi> {
    if let Some(api) = NAPI.get() {
        return Some(api);
    }
    let module = unsafe { GetModuleHandleA(ptr::null()) };
    if module.is_null() {
        return None;
    }
    let api = unsafe {
        NapiApi {
            get_cb_info: load_sym(module, c"napi_get_cb_info")?,
            get_value_string_utf8: load_sym(module, c"napi_get_value_string_utf8")?,
            get_value_string_utf16: load_sym(module, c"napi_get_value_string_utf16")?,
            create_string_utf8: load_sym(module, c"napi_create_string_utf8")?,
            get_value_int64: load_sym(module, c"napi_get_value_int64")?,
            create_int64: load_sym(module, c"napi_create_int64")?,
            get_null: load_sym(module, c"napi_get_null")?,
            create_function: load_sym(module, c"napi_create_function")?,
            set_named_property: load_sym(module, c"napi_set_named_property")?,
            throw_error: load_sym(module, c"napi_throw_error")?,
        }
    };
    let _ = NAPI.set(api);
    NAPI.get()
}

fn api() -> &'static NapiApi {
    NAPI.get().expect("napi initialized")
}

fn bpe_service() -> &'static BpeService {
    BPE.get_or_init(BpeService::new)
}

unsafe fn throw(env: napi_env, msg: &str) -> napi_value {
    let cmsg = CString::new(msg).unwrap_or_else(|_| CString::new("native addon error").unwrap());
    unsafe { (api().throw_error)(env, ptr::null(), cmsg.as_ptr()) };
    ptr::null_mut()
}

unsafe fn js_null(env: napi_env) -> napi_value {
    let mut out: napi_value = ptr::null_mut();
    unsafe { (api().get_null)(env, &mut out) };
    out
}

unsafe fn js_str(env: napi_env, s: &str) -> napi_value {
    let mut out: napi_value = ptr::null_mut();
    let status = unsafe { (api().create_string_utf8)(env, s.as_ptr().cast(), s.len(), &mut out) };
    if status != NAPI_OK {
        return unsafe { throw(env, "failed to create JS string") };
    }
    out
}

unsafe fn js_i64(env: napi_env, value: i64) -> napi_value {
    let mut out: napi_value = ptr::null_mut();
    unsafe { (api().create_int64)(env, value, &mut out) };
    out
}

unsafe fn read_args<const N: usize>(
    env: napi_env,
    info: napi_callback_info,
) -> Result<[napi_value; N], &'static str> {
    let mut argc = N;
    let mut argv = [ptr::null_mut(); N];
    let status = unsafe {
        (api().get_cb_info)(env, info, &mut argc, argv.as_mut_ptr(), ptr::null_mut(), ptr::null_mut())
    };
    if status != NAPI_OK || argc < N {
        return Err("missing required arguments");
    }
    Ok(argv)
}

unsafe fn read_utf8(env: napi_env, val: napi_value) -> Result<String, &'static str> {
    let mut len = 0usize;
    if unsafe { (api().get_value_string_utf8)(env, val, ptr::null_mut(), 0, &mut len) } != NAPI_OK {
        return Err("expected string argument");
    }
    let mut buf = vec![0u8; len + 1];
    let mut copied = 0usize;
    let st = unsafe {
        (api().get_value_string_utf8)(env, val, buf.as_mut_ptr().cast(), buf.len(), &mut copied)
    };
    if st != NAPI_OK {
        return Err("failed to read UTF-8 string");
    }
    buf.truncate(copied);
    String::from_utf8(buf).map_err(|_| "invalid UTF-8 string")
}

unsafe fn read_i64(env: napi_env, val: napi_value) -> Result<i64, &'static str> {
    let mut out = 0i64;
    if unsafe { (api().get_value_int64)(env, val, &mut out) } != NAPI_OK {
        return Err("expected integer argument");
    }
    Ok(out)
}

trait FromJs: Sized {
    unsafe fn from_js(env: napi_env, val: napi_value) -> Result<Self, &'static str>;
}

impl FromJs for String {
    unsafe fn from_js(env: napi_env, val: napi_value) -> Result<Self, &'static str> {
        unsafe { read_utf8(env, val) }
    }
}

impl FromJs for i64 {
    unsafe fn from_js(env: napi_env, val: napi_value) -> Result<Self, &'static str> {
        unsafe { read_i64(env, val) }
    }
}

impl FromJs for bool {
    unsafe fn from_js(env: napi_env, val: napi_value) -> Result<Self, &'static str> {
        unsafe { read_i64(env, val) }.map(|v| v != 0)
    }
}

trait ToJs {
    unsafe fn to_js(self, env: napi_env) -> napi_value;
}

impl ToJs for String {
    unsafe fn to_js(self, env: napi_env) -> napi_value {
        unsafe { js_str(env, &self) }
    }
}

impl ToJs for Option<String> {
    unsafe fn to_js(self, env: napi_env) -> napi_value {
        match self {
            Some(s) => unsafe { js_str(env, &s) },
            None => unsafe { js_null(env) },
        }
    }
}

impl ToJs for i64 {
    unsafe fn to_js(self, env: napi_env) -> napi_value {
        unsafe { js_i64(env, self) }
    }
}

impl ToJs for () {
    unsafe fn to_js(self, env: napi_env) -> napi_value {
        unsafe { js_i64(env, 1) }
    }
}

fn run_json_call<Req: DeserializeOwned, Res: Serialize>(
    raw: &str,
    f: impl FnOnce(Req) -> anyhow::Result<Res>,
) -> Result<String, String> {
    let req: Req = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    let res = f(req).map_err(|e| e.to_string())?;
    serde_json::to_string(&res).map_err(|e| e.to_string())
}

macro_rules! napi_fn {
    ($fn_name:ident, $js_name:literal, ($($arg:ident : $ty:ty),+ $(,)?) => $body:expr) => {
        unsafe extern "C" fn $fn_name(env: napi_env, info: napi_callback_info) -> napi_value {
            const ARGC: usize = [$(stringify!($arg)),+].len();
            let Ok(argv) = (unsafe { read_args::<ARGC>(env, info) }) else {
                return unsafe { throw(env, concat!($js_name, ": missing required arguments")) };
            };
            let mut idx = 0usize;
            $(
                let $arg: $ty = match unsafe { <$ty as FromJs>::from_js(env, argv[idx]) } {
                    Ok(v) => v,
                    Err(e) => {
                        let msg = format!("{}: {e}", $js_name);
                        return unsafe { throw(env, &msg) };
                    }
                };
                idx += 1;
            )+
            let _ = idx;
            match (|| -> Result<_, String> { $body })() {
                Ok(val) => unsafe { ToJs::to_js(val, env) },
                Err(err) => unsafe { throw(env, &err) },
            }
        }
    };
}

unsafe extern "C" fn fn_json_escaped_length(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([arg0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "jsonEscapedLength expects 1 string argument") };
    };
    let mut len = 0usize;
    if unsafe { (api().get_value_string_utf16)(env, arg0, ptr::null_mut(), 0, &mut len) } != NAPI_OK {
        return unsafe { throw(env, "jsonEscapedLength expects a string") };
    }
    let escaped = UTF16_SCRATCH.with(|slot| -> Result<usize, &'static str> {
        let mut buf = slot.borrow_mut();
        buf.resize(len + 1, 0);
        let mut copied = 0usize;
        let st = unsafe {
            (api().get_value_string_utf16)(env, arg0, buf.as_mut_ptr(), buf.len(), &mut copied)
        };
        if st != NAPI_OK {
            return Err("failed to read UTF-16 string");
        }
        let result = json_escaped_length_utf16(&buf[..copied]);
        if buf.capacity() > 1024 * 1024 {
            *buf = Vec::new();
        }
        Ok(result)
    });
    match escaped {
        Ok(n) => unsafe { js_i64(env, n as i64) },
        Err(e) => unsafe { throw(env, e) },
    }
}

napi_fn!(fn_parse_bash, "parseBashPlainCommands", (script: String) => {
    let parsed = BASH_PARSER.with(|slot| -> Result<Option<Vec<Vec<String>>>, String> {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(BashParser::new().map_err(|e| e.to_string())?);
        }
        Ok(guard.as_mut().unwrap().parse_plain_commands(&script))
    })?;
    parsed.map(|cmds| serde_json::to_string(&cmds).map_err(|e| e.to_string())).transpose()
});

napi_fn!(fn_hash_tool_result, "hashToolResult", (tool: String, text: String) => {
    Ok::<_, String>(hash_tool_result(&tool, &text))
});

napi_fn!(fn_count_tokens_json, "countTokensJson", (raw: String) => {
    run_json_call::<TokenCountRequest, _>(&raw, |r| bpe_service().token_count(r))
});

napi_fn!(fn_compare_tokens_json, "compareTokensJson", (raw: String) => {
    run_json_call::<TokenCompareRequest, _>(&raw, |r| bpe_service().token_compare(r))
});

napi_fn!(fn_write_diff_rows_json, "writeDiffRowsJson", (before: String, after: String) => {
    handle_write_diff_rows(serde_json::json!({ "before": before, "after": after }))
        .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
});

napi_fn!(fn_write_diff_file_json, "writeDiffFileJson", (raw: String) => {
    let payload: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    handle_write_diff_file(payload)
        .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
});

napi_fn!(fn_ss_open, "sessionStoreOpen", (req: String) => ss::handle_open(&req));
napi_fn!(fn_ss_close, "sessionStoreClose", (h: i64, tr: bool) => ss::handle_close(h, tr));
napi_fn!(fn_ss_set_header, "sessionStoreSetHeader", (h: i64, hdr: String) => ss::handle_set_header(h, &hdr));
napi_fn!(fn_ss_get_header, "sessionStoreGetHeader", (h: i64) => ss::handle_get_header(h));
napi_fn!(fn_ss_append, "sessionStoreAppend", (h: i64, line: String) => ss::handle_append(h, &line));
napi_fn!(fn_ss_append_batch, "sessionStoreAppendBatch", (h: i64, lines: String) => ss::handle_append_batch(h, &lines));
napi_fn!(fn_ss_rewrite, "sessionStoreRewrite", (h: i64, hdr: String, lines: String) => ss::handle_rewrite(h, &hdr, &lines));
napi_fn!(fn_ss_read_meta_all, "sessionStoreReadMetaAll", (h: i64) => ss::handle_read_meta_all(h));
napi_fn!(fn_ss_read_meta_extras, "sessionStoreReadMetaExtras", (h: i64, seqs: String) => {
    ss::handle_read_meta_extras(h, &seqs)
});
napi_fn!(fn_ss_read_entry_by_seq, "sessionStoreReadEntryBySeq", (h: i64, seq: i64, rest: bool) => ss::handle_read_entry_by_seq(h, seq, rest));
napi_fn!(fn_ss_read_entry_by_id, "sessionStoreReadEntryById", (h: i64, id: String, rest: bool) => ss::handle_read_entry_by_id(h, &id, rest));
napi_fn!(fn_ss_read_entries_by_seqs, "sessionStoreReadEntriesBySeqs", (h: i64, seqs: String, rest: bool) => {
    ss::handle_read_entries_by_seqs(h, &seqs, rest)
});
napi_fn!(fn_ss_read_tail_visible, "sessionStoreReadTailVisible", (h: i64, lim: i64, rest: bool) => {
    ss::handle_read_tail_visible(h, lim, rest)
});
napi_fn!(fn_ss_read_active_context, "sessionStoreReadActiveContext", (h: i64, leaf: String, rest: bool) => {
    ss::handle_read_active_context(h, &leaf, rest)
});
napi_fn!(fn_ss_seal_cold, "sessionStoreSealCold", (h: i64, max_b: i64, ign: bool) => {
    ss::handle_seal_cold(h, max_b, ign)
});
napi_fn!(fn_ss_checkpoint, "sessionStoreCheckpoint", (h: i64, mode: String) => ss::handle_checkpoint(h, &mode));
napi_fn!(fn_ss_wal_bytes, "sessionStoreWalBytes", (h: i64) => ss::handle_wal_bytes(h));
napi_fn!(fn_ss_export_jsonl, "sessionStoreExportJsonl", (h: i64, out: String) => ss::handle_export_jsonl(h, &out));
napi_fn!(fn_ss_quick_check_status, "sessionStoreQuickCheckStatus", (h: i64) => ss::handle_quick_check_status(h));
napi_fn!(fn_ss_summary, "sessionStoreSummary", (path: String) => ss::handle_summary(&path));
napi_fn!(fn_ss_read_usage_lines, "sessionStoreReadUsageLines", (path: String, after: i64) => {
    ss::handle_read_usage_lines(&path, after)
});
napi_fn!(fn_ss_migrate_jsonl, "sessionStoreMigrateJsonl", (src: String, dst: String, sync: String, keep: bool) => {
    ss::handle_migrate_jsonl(&src, &dst, &sync, keep)
});

unsafe fn export_fn(env: napi_env, exports: napi_value, name: &CStr, cb: napi_callback) -> bool {
    let mut func: napi_value = ptr::null_mut();
    let len = name.to_bytes().len();
    let st = unsafe {
        (api().create_function)(env, name.as_ptr(), len, cb, ptr::null_mut(), &mut func)
    };
    if st != NAPI_OK {
        return false;
    }
    unsafe { (api().set_named_property)(env, exports, name.as_ptr(), func) == NAPI_OK }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_register_module_v1(
    env: napi_env,
    exports: napi_value,
) -> napi_value {
    if init_api().is_none() {
        return ptr::null_mut();
    }
    let funcs: &[(&CStr, napi_callback)] = &[
        (c"parseBashPlainCommands", fn_parse_bash),
        (c"jsonEscapedLength", fn_json_escaped_length),
        (c"hashToolResult", fn_hash_tool_result),
        (c"countTokensJson", fn_count_tokens_json),
        (c"compareTokensJson", fn_compare_tokens_json),
        (c"writeDiffRowsJson", fn_write_diff_rows_json),
        (c"writeDiffFileJson", fn_write_diff_file_json),
        (c"sessionStoreOpen", fn_ss_open),
        (c"sessionStoreClose", fn_ss_close),
        (c"sessionStoreSetHeader", fn_ss_set_header),
        (c"sessionStoreGetHeader", fn_ss_get_header),
        (c"sessionStoreAppend", fn_ss_append),
        (c"sessionStoreAppendBatch", fn_ss_append_batch),
        (c"sessionStoreRewrite", fn_ss_rewrite),
        (c"sessionStoreReadMetaAll", fn_ss_read_meta_all),
        (c"sessionStoreReadMetaExtras", fn_ss_read_meta_extras),
        (c"sessionStoreReadEntryBySeq", fn_ss_read_entry_by_seq),
        (c"sessionStoreReadEntryById", fn_ss_read_entry_by_id),
        (c"sessionStoreReadEntriesBySeqs", fn_ss_read_entries_by_seqs),
        (c"sessionStoreReadTailVisible", fn_ss_read_tail_visible),
        (c"sessionStoreReadActiveContext", fn_ss_read_active_context),
        (c"sessionStoreSealCold", fn_ss_seal_cold),
        (c"sessionStoreCheckpoint", fn_ss_checkpoint),
        (c"sessionStoreWalBytes", fn_ss_wal_bytes),
        (c"sessionStoreExportJsonl", fn_ss_export_jsonl),
        (c"sessionStoreQuickCheckStatus", fn_ss_quick_check_status),
        (c"sessionStoreSummary", fn_ss_summary),
        (c"sessionStoreReadUsageLines", fn_ss_read_usage_lines),
        (c"sessionStoreMigrateJsonl", fn_ss_migrate_jsonl),
    ];
    for &(name, cb) in funcs {
        if !unsafe { export_fn(env, exports, name, cb) } {
            return ptr::null_mut();
        }
    }
    exports
}
