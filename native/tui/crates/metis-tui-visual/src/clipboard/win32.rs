//! Native Windows raw Win32 FFI clipboard backend (zero external crates).

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use crate::kitty_image::{
    ImageDecodeLimits, ImageDimensions, ImageFormatKind, validate_image_budget,
};

use super::{ClipboardError, dib_to_png};

type Hwnd = *mut c_void;
type Hglobal = *mut c_void;
type Hinstance = *mut c_void;

const HWND_MESSAGE: Hwnd = (-3isize) as Hwnd;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_DIBV5: u32 = 17;
const GMEM_MOVEABLE: u32 = 0x0002;
const OPEN_CLIPBOARD_ATTEMPTS: usize = 10;
const OPEN_CLIPBOARD_RETRY_MS: u32 = 5;

#[link(name = "user32")]
unsafe extern "system" {
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        h_wnd_parent: Hwnd,
        h_menu: *mut c_void,
        h_instance: Hinstance,
        lp_param: *mut c_void,
    ) -> Hwnd;
    fn DestroyWindow(h_wnd: Hwnd) -> i32;
    fn OpenClipboard(h_wnd_new_owner: Hwnd) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(u_format: u32, h_mem: Hglobal) -> Hglobal;
    fn GetClipboardData(u_format: u32) -> Hglobal;
    fn IsClipboardFormatAvailable(format: u32) -> i32;
    fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
    fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> Hglobal;
    fn GlobalLock(h_mem: Hglobal) -> *mut c_void;
    fn GlobalUnlock(h_mem: Hglobal) -> i32;
    fn GlobalSize(h_mem: Hglobal) -> usize;
    fn GlobalFree(h_mem: Hglobal) -> Hglobal;
    fn Sleep(dw_milliseconds: u32);
}

struct ClipboardGuard {
    owner: Hwnd,
}

impl ClipboardGuard {
    fn open(needs_owner: bool) -> Result<Self, ClipboardError> {
        let owner = if needs_owner {
            let class_name: [u16; 7] = [
                b'S' as u16,
                b'T' as u16,
                b'A' as u16,
                b'T' as u16,
                b'I' as u16,
                b'C' as u16,
                0,
            ];
            // SAFETY: Creating a message-only STATIC window with valid NUL-terminated UTF-16 class name.
            let hwnd = unsafe {
                let hinst = GetModuleHandleW(null());
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    null(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    hinst,
                    null_mut(),
                )
            };
            if hwnd.is_null() {
                return Err(ClipboardError::Unavailable(
                    "CreateWindowExW(HWND_MESSAGE) failed".to_string(),
                ));
            }
            hwnd
        } else {
            null_mut()
        };

        let mut opened = false;
        for _ in 0..OPEN_CLIPBOARD_ATTEMPTS {
            // SAFETY: `owner` is either NULL or a valid HWND created on this thread.
            if unsafe { OpenClipboard(owner) } != 0 {
                opened = true;
                break;
            }
            // SAFETY: Short sleep between OpenClipboard contention retries.
            unsafe { Sleep(OPEN_CLIPBOARD_RETRY_MS) };
        }
        if !opened {
            if !owner.is_null() {
                // SAFETY: Destroy the owner window we created on this thread.
                unsafe { DestroyWindow(owner) };
            }
            return Err(ClipboardError::Unavailable(
                "OpenClipboard failed after 10x5ms retries".to_string(),
            ));
        }
        Ok(Self { owner })
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: Clipboard was opened by this guard and owner belongs to this thread.
        unsafe {
            CloseClipboard();
            if !self.owner.is_null() {
                DestroyWindow(self.owner);
            }
        }
    }
}

pub(super) fn write_text(text: &str) -> Result<(), ClipboardError> {
    let _guard = ClipboardGuard::open(true)?;
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    // SAFETY: Allocate moveable HGLOBAL, copy UTF-16 + NUL, hand ownership to Windows via SetClipboardData.
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if handle.is_null() {
            return Err(ClipboardError::Io("GlobalAlloc failed".to_string()));
        }
        let ptr = GlobalLock(handle) as *mut u16;
        if ptr.is_null() {
            GlobalFree(handle);
            return Err(ClipboardError::Io("GlobalLock failed".to_string()));
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        GlobalUnlock(handle);

        if EmptyClipboard() == 0 || SetClipboardData(CF_UNICODETEXT, handle).is_null() {
            GlobalFree(handle);
            return Err(ClipboardError::Unavailable("SetClipboardData failed".to_string()));
        }
    }
    Ok(())
}

pub(super) fn read_text() -> Result<String, ClipboardError> {
    let _guard = ClipboardGuard::open(false)?;
    // SAFETY: Clipboard is open; verify format, lock HGLOBAL, bound scan by GlobalSize, unlock.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT) == 0 {
            return Err(ClipboardError::NoContent);
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        if handle.is_null() {
            return Err(ClipboardError::NoContent);
        }
        let cap_units = GlobalSize(handle) / std::mem::size_of::<u16>();
        let ptr = GlobalLock(handle) as *const u16;
        if ptr.is_null() || cap_units == 0 {
            if !ptr.is_null() {
                GlobalUnlock(handle);
            }
            return Err(ClipboardError::NoContent);
        }
        let slice = std::slice::from_raw_parts(ptr, cap_units);
        let len = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
        let result = String::from_utf16_lossy(&slice[..len]);
        GlobalUnlock(handle);
        Ok(result)
    }
}

fn copy_hglobal_bytes(format: u32) -> Option<Vec<u8>> {
    // SAFETY: Caller holds an open ClipboardGuard.
    unsafe {
        if IsClipboardFormatAvailable(format) == 0 {
            return None;
        }
        let handle = GetClipboardData(format);
        if handle.is_null() {
            return None;
        }
        let size = GlobalSize(handle);
        let ptr = GlobalLock(handle) as *const u8;
        if ptr.is_null() || size == 0 {
            if !ptr.is_null() {
                GlobalUnlock(handle);
            }
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
        GlobalUnlock(handle);
        Some(bytes)
    }
}

pub(super) fn read_image_png(
    limits: &ImageDecodeLimits,
) -> Result<(Vec<u8>, ImageDimensions), ClipboardError> {
    let _guard = ClipboardGuard::open(false)?;
    let png_name: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
    // SAFETY: Valid NUL-terminated UTF-16 clipboard format name.
    let png_fmt = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };

    if png_fmt != 0
        && let Some(png_bytes) = copy_hglobal_bytes(png_fmt)
    {
        let (_, dims) = validate_image_budget(&png_bytes, Some(ImageFormatKind::Png), limits)
            .map_err(|e| ClipboardError::ImageDecode(e.to_string()))?;
        return Ok((png_bytes, dims));
    }
    if let Some(dib_v5) = copy_hglobal_bytes(CF_DIBV5) {
        return dib_to_png(&dib_v5, limits);
    }
    if let Some(dib) = copy_hglobal_bytes(CF_DIB) {
        return dib_to_png(&dib, limits);
    }
    Err(ClipboardError::NoContent)
}
