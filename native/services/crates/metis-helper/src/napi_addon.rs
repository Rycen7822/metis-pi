use std::cell::RefCell;
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use crate::bash_parse::BashParser;
use crate::bpe::{BpeService, TokenCompareRequest, TokenCountRequest};
use crate::json_size::json_escaped_length_utf16;
use crate::result_hash::hash_tool_result;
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
static BPE: OnceLock<Mutex<BpeService>> = OnceLock::new();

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

fn bpe_service() -> &'static Mutex<BpeService> {
    BPE.get_or_init(|| Mutex::new(BpeService::new()))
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
    let mut svc = bpe_service().lock().unwrap_or_else(|e| e.into_inner());
    match svc.token_count(req).and_then(|r| Ok(serde_json::to_string(&r)?)) {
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
    let mut svc = bpe_service().lock().unwrap_or_else(|e| e.into_inner());
    match svc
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
    ];
    for &(name, cb) in funcs {
        if !unsafe { export_fn(env, exports, name, cb) } {
            return ptr::null_mut();
        }
    }
    exports
}
