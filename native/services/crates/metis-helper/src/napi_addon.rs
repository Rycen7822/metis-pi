use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::OnceLock;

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
    fn napi_throw_error(
        env: napi_env,
        code: *const c_char,
        msg: *const c_char,
    ) -> napi_status;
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

unsafe fn read_args<const N: usize>(
    env: napi_env,
    info: napi_callback_info,
) -> Result<[napi_value; N], &'static str> {
    let mut argc = N;
    let mut argv = [ptr::null_mut(); N];
    let status = unsafe {
        (api().get_cb_info)(
            env,
            info,
            &mut argc,
            argv.as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if status != NAPI_OK || argc < N {
        return Err("missing required arguments");
    }
    Ok(argv)
}

unsafe fn read_utf8(env: napi_env, val: napi_value) -> Result<String, &'static str> {
    let mut len = 0usize;
    let st = unsafe { (api().get_value_string_utf8)(env, val, ptr::null_mut(), 0, &mut len) };
    if st != NAPI_OK {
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
    let st = unsafe { (api().get_value_int64)(env, val, &mut out) };
    if st != NAPI_OK {
        return Err("expected integer argument");
    }
    Ok(out)
}

unsafe fn js_i64(env: napi_env, value: i64) -> napi_value {
    let mut out: napi_value = ptr::null_mut();
    unsafe { (api().create_int64)(env, value, &mut out) };
    out
}

unsafe fn js_opt_str(env: napi_env, value: Option<String>) -> napi_value {
    match value {
        Some(s) => unsafe { js_str(env, &s) },
        None => unsafe { js_null(env) },
    }
}

unsafe extern "C" fn fn_parse_bash(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([arg0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "parseBashPlainCommands expects 1 string argument") };
    };
    let Ok(script) = (unsafe { read_utf8(env, arg0) }) else {
        return unsafe { throw(env, "parseBashPlainCommands expects a string") };
    };
    let parsed = BASH_PARSER.with(|slot| -> Result<Option<Vec<Vec<String>>>, String> {
        let mut guard = slot.borrow_mut();
        if guard.is_none() {
            *guard = Some(BashParser::new().map_err(|e| e.to_string())?);
        }
        Ok(guard.as_mut().unwrap().parse_plain_commands(&script))
    });
    match parsed {
        Ok(Some(cmds)) => match serde_json::to_string(&cmds) {
            Ok(json) => unsafe { js_str(env, &json) },
            Err(e) => unsafe { throw(env, &e.to_string()) },
        },
        Ok(None) => unsafe { js_null(env) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_json_escaped_length(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([arg0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "jsonEscapedLength expects 1 string argument") };
    };
    let mut len = 0usize;
    let st = unsafe { (api().get_value_string_utf16)(env, arg0, ptr::null_mut(), 0, &mut len) };
    if st != NAPI_OK {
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
        Ok(n) => {
            let mut out: napi_value = ptr::null_mut();
            unsafe { (api().create_int64)(env, n as i64, &mut out) };
            out
        }
        Err(e) => unsafe { throw(env, e) },
    }
}

unsafe extern "C" fn fn_hash_tool_result(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "hashToolResult expects 2 string arguments") };
    };
    let (Ok(tool), Ok(text)) = (unsafe { read_utf8(env, a0) }, unsafe { read_utf8(env, a1) })
    else {
        return unsafe { throw(env, "hashToolResult expects string arguments") };
    };
    let digest = hash_tool_result(&tool, &text);
    unsafe { js_str(env, &digest) }
}

unsafe extern "C" fn fn_count_tokens_json(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "countTokensJson expects 1 string argument") };
    };
    let Ok(raw) = (unsafe { read_utf8(env, a0) }) else {
        return unsafe { throw(env, "countTokensJson expects a JSON string") };
    };
    let req: TokenCountRequest = match serde_json::from_str(&raw) {
        Ok(r) => r,
        Err(e) => return unsafe { throw(env, &e.to_string()) },
    };
    match bpe_service()
        .token_count(req)
        .and_then(|r| Ok(serde_json::to_string(&r)?))
    {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e.to_string()) },
    }
}

unsafe extern "C" fn fn_compare_tokens_json(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "compareTokensJson expects 1 string argument") };
    };
    let Ok(raw) = (unsafe { read_utf8(env, a0) }) else {
        return unsafe { throw(env, "compareTokensJson expects a JSON string") };
    };
    let req: TokenCompareRequest = match serde_json::from_str(&raw) {
        Ok(r) => r,
        Err(e) => return unsafe { throw(env, &e.to_string()) },
    };
    match bpe_service()
        .token_compare(req)
        .and_then(|r| Ok(serde_json::to_string(&r)?))
    {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e.to_string()) },
    }
}

unsafe extern "C" fn fn_write_diff_rows_json(
    env: napi_env,
    info: napi_callback_info,
) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "writeDiffRowsJson expects 2 string arguments") };
    };
    let (Ok(before), Ok(after)) = (unsafe { read_utf8(env, a0) }, unsafe { read_utf8(env, a1) })
    else {
        return unsafe { throw(env, "writeDiffRowsJson expects string arguments") };
    };
    let payload = serde_json::json!({ "before": before, "after": after });
    match handle_write_diff_rows(payload)
        .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
    {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_write_diff_file_json(
    env: napi_env,
    info: napi_callback_info,
) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "writeDiffFileJson expects 1 string argument") };
    };
    let Ok(raw) = (unsafe { read_utf8(env, a0) }) else {
        return unsafe { throw(env, "writeDiffFileJson expects a JSON string") };
    };
    let payload: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return unsafe { throw(env, &e.to_string()) },
    };
    match handle_write_diff_file(payload)
        .and_then(|v| serde_json::to_string(&v).map_err(|e| e.to_string()))
    {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_open(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreOpen expects 1 JSON string argument") };
    };
    let Ok(req) = (unsafe { read_utf8(env, a0) }) else {
        return unsafe { throw(env, "sessionStoreOpen expects a string") };
    };
    match ss::handle_open(&req) {
        Ok(id) => unsafe { js_i64(env, id) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_close(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreClose expects 2 integer arguments") };
    };
    let (Ok(h), Ok(tr)) = (unsafe { read_i64(env, a0) }, unsafe { read_i64(env, a1) }) else {
        return unsafe { throw(env, "sessionStoreClose expects integer arguments") };
    };
    match ss::handle_close(h, tr != 0) {
        Ok(()) => unsafe { js_i64(env, 1) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_set_header(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreSetHeader expects 2 arguments") };
    };
    let (Ok(h), Ok(hdr)) = (unsafe { read_i64(env, a0) }, unsafe { read_utf8(env, a1) }) else {
        return unsafe { throw(env, "sessionStoreSetHeader expects (int, string)") };
    };
    match ss::handle_set_header(h, &hdr) {
        Ok(()) => unsafe { js_i64(env, 1) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_get_header(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreGetHeader expects 1 argument") };
    };
    let Ok(h) = (unsafe { read_i64(env, a0) }) else {
        return unsafe { throw(env, "sessionStoreGetHeader expects int handle") };
    };
    match ss::handle_get_header(h) {
        Ok(v) => unsafe { js_opt_str(env, v) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_append(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreAppend expects 2 arguments") };
    };
    let (Ok(h), Ok(line)) = (unsafe { read_i64(env, a0) }, unsafe { read_utf8(env, a1) }) else {
        return unsafe { throw(env, "sessionStoreAppend expects (int, string)") };
    };
    match ss::handle_append(h, &line) {
        Ok(seq) => unsafe { js_i64(env, seq) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_append_batch(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreAppendBatch expects 2 arguments") };
    };
    let (Ok(h), Ok(lines)) = (unsafe { read_i64(env, a0) }, unsafe { read_utf8(env, a1) }) else {
        return unsafe { throw(env, "sessionStoreAppendBatch expects (int, string)") };
    };
    match ss::handle_append_batch(h, &lines) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_rewrite(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1, a2]) = (unsafe { read_args::<3>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreRewrite expects 3 arguments") };
    };
    let (Ok(h), Ok(hdr), Ok(lines)) = (
        unsafe { read_i64(env, a0) },
        unsafe { read_utf8(env, a1) },
        unsafe { read_utf8(env, a2) },
    ) else {
        return unsafe { throw(env, "sessionStoreRewrite expects (int, string, string)") };
    };
    match ss::handle_rewrite(h, &hdr, &lines) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_read_meta_all(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreReadMetaAll expects 1 argument") };
    };
    let Ok(h) = (unsafe { read_i64(env, a0) }) else {
        return unsafe { throw(env, "sessionStoreReadMetaAll expects int handle") };
    };
    match ss::handle_read_meta_all(h) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_read_entry_by_seq(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1, a2]) = (unsafe { read_args::<3>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreReadEntryBySeq expects 3 arguments") };
    };
    let (Ok(h), Ok(seq), Ok(rest)) = (
        unsafe { read_i64(env, a0) },
        unsafe { read_i64(env, a1) },
        unsafe { read_i64(env, a2) },
    ) else {
        return unsafe { throw(env, "sessionStoreReadEntryBySeq expects (int, int, int)") };
    };
    match ss::handle_read_entry_by_seq(h, seq, rest != 0) {
        Ok(v) => unsafe { js_opt_str(env, v) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_read_entry_by_id(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1, a2]) = (unsafe { read_args::<3>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreReadEntryById expects 3 arguments") };
    };
    let (Ok(h), Ok(id), Ok(rest)) = (
        unsafe { read_i64(env, a0) },
        unsafe { read_utf8(env, a1) },
        unsafe { read_i64(env, a2) },
    ) else {
        return unsafe { throw(env, "sessionStoreReadEntryById expects (int, string, int)") };
    };
    match ss::handle_read_entry_by_id(h, &id, rest != 0) {
        Ok(v) => unsafe { js_opt_str(env, v) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_read_entries_by_seqs(
    env: napi_env,
    info: napi_callback_info,
) -> napi_value {
    let Ok([a0, a1, a2]) = (unsafe { read_args::<3>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreReadEntriesBySeqs expects 3 arguments") };
    };
    let (Ok(h), Ok(seqs), Ok(rest)) = (
        unsafe { read_i64(env, a0) },
        unsafe { read_utf8(env, a1) },
        unsafe { read_i64(env, a2) },
    ) else {
        return unsafe { throw(env, "sessionStoreReadEntriesBySeqs expects (int, string, int)") };
    };
    match ss::handle_read_entries_by_seqs(h, &seqs, rest != 0) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_read_tail_visible(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1, a2]) = (unsafe { read_args::<3>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreReadTailVisible expects 3 arguments") };
    };
    let (Ok(h), Ok(lim), Ok(rest)) = (
        unsafe { read_i64(env, a0) },
        unsafe { read_i64(env, a1) },
        unsafe { read_i64(env, a2) },
    ) else {
        return unsafe { throw(env, "sessionStoreReadTailVisible expects (int, int, int)") };
    };
    match ss::handle_read_tail_visible(h, lim, rest != 0) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_read_active_context(
    env: napi_env,
    info: napi_callback_info,
) -> napi_value {
    let Ok([a0, a1, a2]) = (unsafe { read_args::<3>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreReadActiveContext expects 3 arguments") };
    };
    let (Ok(h), Ok(leaf), Ok(rest)) = (
        unsafe { read_i64(env, a0) },
        unsafe { read_utf8(env, a1) },
        unsafe { read_i64(env, a2) },
    ) else {
        return unsafe { throw(env, "sessionStoreReadActiveContext expects (int, string, int)") };
    };
    match ss::handle_read_active_context(h, &leaf, rest != 0) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_seal_cold(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1, a2]) = (unsafe { read_args::<3>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreSealCold expects 3 arguments") };
    };
    let (Ok(h), Ok(max_b), Ok(ign)) = (
        unsafe { read_i64(env, a0) },
        unsafe { read_i64(env, a1) },
        unsafe { read_i64(env, a2) },
    ) else {
        return unsafe { throw(env, "sessionStoreSealCold expects (int, int, int)") };
    };
    match ss::handle_seal_cold(h, max_b, ign != 0) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_checkpoint(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreCheckpoint expects 2 arguments") };
    };
    let (Ok(h), Ok(mode)) = (unsafe { read_i64(env, a0) }, unsafe { read_utf8(env, a1) }) else {
        return unsafe { throw(env, "sessionStoreCheckpoint expects (int, string)") };
    };
    match ss::handle_checkpoint(h, &mode) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_wal_bytes(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreWalBytes expects 1 argument") };
    };
    let Ok(h) = (unsafe { read_i64(env, a0) }) else {
        return unsafe { throw(env, "sessionStoreWalBytes expects int handle") };
    };
    match ss::handle_wal_bytes(h) {
        Ok(n) => unsafe { js_i64(env, n) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_export_jsonl(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreExportJsonl expects 2 arguments") };
    };
    let (Ok(h), Ok(out)) = (unsafe { read_i64(env, a0) }, unsafe { read_utf8(env, a1) }) else {
        return unsafe { throw(env, "sessionStoreExportJsonl expects (int, string)") };
    };
    match ss::handle_export_jsonl(h, &out) {
        Ok(n) => unsafe { js_i64(env, n) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_quick_check_status(
    env: napi_env,
    info: napi_callback_info,
) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreQuickCheckStatus expects 1 argument") };
    };
    let Ok(h) = (unsafe { read_i64(env, a0) }) else {
        return unsafe { throw(env, "sessionStoreQuickCheckStatus expects int handle") };
    };
    match ss::handle_quick_check_status(h) {
        Ok(s) => unsafe { js_str(env, &s) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_summary(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0]) = (unsafe { read_args::<1>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreSummary expects 1 string argument") };
    };
    let Ok(path) = (unsafe { read_utf8(env, a0) }) else {
        return unsafe { throw(env, "sessionStoreSummary expects a string") };
    };
    match ss::handle_summary(&path) {
        Ok(v) => unsafe { js_opt_str(env, v) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_read_usage_lines(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1]) = (unsafe { read_args::<2>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreReadUsageLines expects 2 arguments") };
    };
    let (Ok(path), Ok(after)) = (unsafe { read_utf8(env, a0) }, unsafe { read_i64(env, a1) }) else {
        return unsafe { throw(env, "sessionStoreReadUsageLines expects (string, int)") };
    };
    match ss::handle_read_usage_lines(&path, after) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe extern "C" fn fn_ss_migrate_jsonl(env: napi_env, info: napi_callback_info) -> napi_value {
    let Ok([a0, a1, a2, a3]) = (unsafe { read_args::<4>(env, info) }) else {
        return unsafe { throw(env, "sessionStoreMigrateJsonl expects 4 arguments") };
    };
    let (Ok(src), Ok(dst), Ok(sync), Ok(keep)) = (
        unsafe { read_utf8(env, a0) },
        unsafe { read_utf8(env, a1) },
        unsafe { read_utf8(env, a2) },
        unsafe { read_i64(env, a3) },
    ) else {
        return unsafe {
            throw(env, "sessionStoreMigrateJsonl expects (string, string, string, int)")
        };
    };
    match ss::handle_migrate_jsonl(&src, &dst, &sync, keep != 0) {
        Ok(json) => unsafe { js_str(env, &json) },
        Err(e) => unsafe { throw(env, &e) },
    }
}

unsafe fn export_fn(
    env: napi_env,
    exports: napi_value,
    name: &CStr,
    cb: napi_callback,
) -> bool {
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
