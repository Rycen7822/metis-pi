use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;

type HANDLE = *mut c_void;
type BOOL = i32;
type DWORD = u32;
type ULONG = u32;

const INVALID_HANDLE_VALUE: HANDLE = (-1isize) as HANDLE;
const PROCESS_QUERY_LIMITED_INFORMATION: DWORD = 0x1000;
const SYNCHRONIZE: DWORD = 0x0010_0000;
const TOKEN_QUERY: DWORD = 0x0008;
const TOKEN_USER: DWORD = 1;
const WAIT_OBJECT_0: DWORD = 0;
const LOCKFILE_FAIL_IMMEDIATELY: DWORD = 0x0000_0001;
const LOCKFILE_EXCLUSIVE_LOCK: DWORD = 0x0000_0002;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_LOCK_VIOLATION: i32 = 33;
const ERROR_INVALID_PARAMETER: i32 = 87;
const ERROR_ALREADY_EXISTS: i32 = 183;
const ERROR_MORE_DATA: i32 = 234;
const HANDLE_FLAG_INHERIT: DWORD = 0x0000_0001;
const STD_INPUT_HANDLE: DWORD = (-10i32) as DWORD;
const STD_OUTPUT_HANDLE: DWORD = (-11i32) as DWORD;
const STD_ERROR_HANDLE: DWORD = (-12i32) as DWORD;
const FILE_ATTRIBUTE_REPARSE_POINT: DWORD = 0x0400;
const INVALID_FILE_ATTRIBUTES: DWORD = 0xFFFF_FFFF;
const JOB_OBJECT_BASIC_PROCESS_ID_LIST: DWORD = 3;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: DWORD = 9;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: DWORD = 0x2000;
const SDDL_REVISION_1: DWORD = 1;

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    low: DWORD,
    high: DWORD,
}

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: DWORD,
    offset_high: DWORD,
    event: HANDLE,
}

#[repr(C)]
struct SidAndAttributes {
    sid: *mut c_void,
    attributes: DWORD,
}

#[repr(C)]
struct TokenUserBuf {
    user: SidAndAttributes,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInfo {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: DWORD,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: DWORD,
    affinity: usize,
    priority_class: DWORD,
    scheduling_class: DWORD,
}

#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_op: u64,
    write_op: u64,
    other_op: u64,
    read_transfer: u64,
    write_transfer: u64,
    other_transfer: u64,
}

#[repr(C)]
struct SecurityAttributes {
    length: DWORD,
    security_descriptor: *mut c_void,
    inherit_handle: BOOL,
}

#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInfo {
    basic: JobObjectBasicLimitInfo,
    io: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(h: HANDLE) -> BOOL;
    fn GetStdHandle(std_handle: DWORD) -> HANDLE;
    fn SetHandleInformation(obj: HANDLE, mask: DWORD, flags: DWORD) -> BOOL;
    fn GetCurrentProcess() -> HANDLE;
    fn OpenProcess(access: DWORD, inherit: BOOL, pid: DWORD) -> HANDLE;
    fn GetProcessTimes(
        h: HANDLE,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> BOOL;
    fn WaitForSingleObject(h: HANDLE, ms: DWORD) -> DWORD;
    fn LockFileEx(
        h: HANDLE,
        flags: DWORD,
        reserved: DWORD,
        low: DWORD,
        high: DWORD,
        ov: *mut Overlapped,
    ) -> BOOL;
    fn UnlockFileEx(h: HANDLE, reserved: DWORD, low: DWORD, high: DWORD, ov: *mut Overlapped) -> BOOL;
    fn GetFileAttributesW(path: *const u16) -> DWORD;
    fn GetNamedPipeServerProcessId(pipe: HANDLE, server_pid: *mut ULONG) -> BOOL;
    fn CreateJobObjectW(sa: *const SecurityAttributes, name: *const u16) -> HANDLE;
    fn QueryInformationJobObject(
        job: HANDLE,
        class: DWORD,
        info: *mut c_void,
        len: DWORD,
        ret_len: *mut DWORD,
    ) -> BOOL;
    fn SetInformationJobObject(job: HANDLE, class: DWORD, info: *const c_void, len: DWORD) -> BOOL;
    fn AssignProcessToJobObject(job: HANDLE, proc: HANDLE) -> BOOL;
    fn TerminateJobObject(job: HANDLE, code: u32) -> BOOL;
    fn LocalFree(ptr: *mut c_void) -> *mut c_void;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(proc: HANDLE, access: DWORD, token: *mut HANDLE) -> BOOL;
    fn GetTokenInformation(
        token: HANDLE,
        class: DWORD,
        info: *mut c_void,
        len: DWORD,
        ret_len: *mut DWORD,
    ) -> BOOL;
    fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> BOOL;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: DWORD,
        out_sd: *mut *mut c_void,
        out_len: *mut DWORD,
    ) -> BOOL;
}

fn token_sid(proc_handle: HANDLE) -> io::Result<String> {
    let mut token: HANDLE = ptr::null_mut();
    if unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let res = (|| {
        let mut needed: DWORD = 0;
        unsafe { GetTokenInformation(token, TOKEN_USER, ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf = vec![0u8; needed as usize];
        if unsafe {
            GetTokenInformation(token, TOKEN_USER, buf.as_mut_ptr().cast(), needed, &mut needed)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let tu = unsafe { &*(buf.as_ptr().cast::<TokenUserBuf>()) };
        let mut wide: *mut u16 = ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(tu.user.sid, &mut wide) } == 0 || wide.is_null() {
            return Err(io::Error::last_os_error());
        }
        let mut len = 0usize;
        while unsafe { *wide.add(len) } != 0 {
            len += 1;
        }
        let s = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(wide, len) });
        unsafe { LocalFree(wide.cast()) };
        Ok(s)
    })();
    unsafe { CloseHandle(token) };
    res
}

pub fn current_user_sid() -> io::Result<String> {
    token_sid(unsafe { GetCurrentProcess() })
}

pub fn process_sid(pid: u32) -> io::Result<String> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return Err(io::Error::last_os_error());
    }
    let res = token_sid(h);
    unsafe { CloseHandle(h) };
    res
}

pub fn named_pipe_server_pid(handle: HANDLE) -> io::Result<u32> {
    let mut pid: ULONG = 0;
    if unsafe { GetNamedPipeServerProcessId(handle, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
}

pub fn handle_identity(handle: HANDLE) -> Option<String> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let (mut c, mut e, mut k, mut u) = (
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
        FileTime::default(),
    );
    if unsafe { GetProcessTimes(handle, &mut c, &mut e, &mut k, &mut u) } != 0 {
        let created = ((c.high as u64) << 32) | (c.low as u64);
        if created != 0 {
            Some(format!("win:{created:016x}"))
        } else {
            Some("unknown".to_string())
        }
    } else {
        Some("unknown".to_string())
    }
}

pub fn process_identity(pid: i32) -> Option<String> {
    if pid <= 0 {
        return None;
    }
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid as DWORD) };
    if h.is_null() {
        let err = io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return if err == ERROR_INVALID_PARAMETER || err == ERROR_FILE_NOT_FOUND {
            None
        } else {
            Some("unknown".to_string())
        };
    }
    let res = if unsafe { WaitForSingleObject(h, 0) } == WAIT_OBJECT_0 {
        None
    } else {
        handle_identity(h)
    };
    unsafe { CloseHandle(h) };
    res
}

pub fn try_lock_file(file: &File) -> io::Result<bool> {
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: ptr::null_mut(),
    };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle().cast(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut ov,
        )
    };
    if ok != 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_LOCK_VIOLATION) {
        return Ok(false);
    }
    Err(err)
}

pub fn unlock_file(file: &File) -> io::Result<()> {
    let mut ov = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: ptr::null_mut(),
    };
    let ok = unsafe { UnlockFileEx(file.as_raw_handle().cast(), 0, 1, 0, &mut ov) };
    if ok != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub fn disable_stdio_inheritance() {
    for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let h = unsafe { GetStdHandle(std_id) };
        if !h.is_null() && h != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

pub fn is_reparse_point(path: &Path) -> bool {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = s.encode_utf16().collect();
    wide.push(0);
    wide
}

fn private_security_descriptor(user_sid: &str) -> io::Result<*mut c_void> {
    let sddl = to_wide_nul(&format!("D:P(A;OICI;GA;;;SY)(A;OICI;GA;;;{user_sid})"));
    let mut sd: *mut c_void = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(sd)
}

pub struct JobObject(HANDLE);

impl JobObject {
    pub fn create_named_for_self(pid: u32) -> io::Result<Self> {
        let sid = current_user_sid()?;
        let name = format!("metis-subagent.{sid}.{pid}");
        let wide_name = to_wide_nul(&name);
        let sd = private_security_descriptor(&sid)?;
        let sa = SecurityAttributes {
            length: std::mem::size_of::<SecurityAttributes>() as DWORD,
            security_descriptor: sd,
            inherit_handle: 0,
        };
        let h = unsafe { CreateJobObjectW(&sa, wide_name.as_ptr()) };
        let create_err = io::Error::last_os_error();
        unsafe { LocalFree(sd) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return Err(create_err);
        }
        if create_err.raw_os_error() == Some(ERROR_ALREADY_EXISTS) {
            unsafe { CloseHandle(h) };
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("Managed child job already exists: {name}"),
            ));
        }
        let job = Self(h);
        let mut info = JobObjectExtendedLimitInfo::default();
        info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe {
            SetInformationJobObject(
                job.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const JobObjectExtendedLimitInfo).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInfo>() as DWORD,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if unsafe { AssignProcessToJobObject(job.0, GetCurrentProcess()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if !job.members()?.contains(&pid) {
            return Err(io::Error::other("Managed child job does not contain its own guard"));
        }
        Ok(job)
    }

    pub fn members(&self) -> io::Result<Vec<u32>> {
        let mut slots = 1usize + 4096;
        loop {
            let mut buf = vec![0usize; slots];
            let byte_len = (buf.len() * std::mem::size_of::<usize>()) as DWORD;
            let mut written: DWORD = 0;
            if unsafe {
                QueryInformationJobObject(
                    self.0,
                    JOB_OBJECT_BASIC_PROCESS_ID_LIST,
                    buf.as_mut_ptr().cast(),
                    byte_len,
                    &mut written,
                )
            } != 0
            {
                let raw_bytes = unsafe {
                    std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), 8)
                };
                let count = u32::from_ne_bytes([raw_bytes[4], raw_bytes[5], raw_bytes[6], raw_bytes[7]]) as usize;
                let max_entries = buf.len().saturating_sub(1);
                let n = count.min(max_entries);
                return Ok(buf[1..1 + n].iter().map(|&p| p as u32).collect());
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(ERROR_MORE_DATA) {
                slots = slots.saturating_mul(2);
                continue;
            }
            return Err(err);
        }
    }

    pub fn terminate(&self, code: u32) {
        unsafe {
            let _ = TerminateJobObject(self.0, code);
        }
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}
