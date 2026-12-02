use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(not(unix))]
use std::io::{Seek, SeekFrom};
#[cfg(all(not(unix), not(windows)))]
use std::time::UNIX_EPOCH;

#[cfg(windows)]
fn windows_file_ino_and_mtime_ms(file: &File) -> io::Result<(u64, f64)> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        dw_volume_serial_number: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
        n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(handle: *mut c_void, info: *mut ByHandleFileInformation) -> i32;
    }

    let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle().cast::<c_void>(), &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let ino = ((info.n_file_index_high as u64) << 32) | (info.n_file_index_low as u64);
    let ft = ((info.ft_last_write_time.dw_high_date_time as u64) << 32)
        | (info.ft_last_write_time.dw_low_date_time as u64);
    const WINDOWS_EPOCH_DIFF_100NS: u64 = 116_444_736_000_000_000;
    let mtime_ms = if ft >= WINDOWS_EPOCH_DIFF_100NS {
        let delta = ft - WINDOWS_EPOCH_DIFF_100NS;
        let sec = delta / 10_000_000;
        let nsec = (delta % 10_000_000) * 100;
        (sec as f64) * 1000.0 + (nsec as f64) / 1_000_000.0
    } else {
        0.0
    };
    Ok((ino, mtime_ms))
}

const STREAM_BUF_BYTES: usize = 64 * 1024;
const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobError {
    pub message: String,
    pub code: Option<String>,
}

impl BlobError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
        }
    }

    pub fn with_code(message: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: Some(code.into()),
        }
    }
}

impl fmt::Display for BlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BlobError {}

impl From<io::Error> for BlobError {
    fn from(err: io::Error) -> Self {
        let code = io_error_code(&err).map(str::to_owned);
        Self {
            message: err.to_string(),
            code,
        }
    }
}

fn io_error_code(err: &io::Error) -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    if let Some(raw) = err.raw_os_error() {
        let mapped = match raw {
            1 => Some("EPERM"),
            2 => Some("ENOENT"),
            5 => Some("EIO"),
            9 => Some("EBADF"),
            11 => Some("EAGAIN"),
            12 => Some("ENOMEM"),
            13 => Some("EACCES"),
            16 => Some("EBUSY"),
            17 => Some("EEXIST"),
            18 => Some("EXDEV"),
            20 => Some("ENOTDIR"),
            21 => Some("EISDIR"),
            22 => Some("EINVAL"),
            23 => Some("ENFILE"),
            24 => Some("EMFILE"),
            27 => Some("EFBIG"),
            28 => Some("ENOSPC"),
            30 => Some("EROFS"),
            32 => Some("EPIPE"),
            36 => Some("ENAMETOOLONG"),
            40 => Some("ELOOP"),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }

    match err.kind() {
        ErrorKind::NotFound => Some("ENOENT"),
        ErrorKind::PermissionDenied => Some("EACCES"),
        ErrorKind::AlreadyExists => Some("EEXIST"),
        ErrorKind::InvalidInput => Some("EINVAL"),
        ErrorKind::BrokenPipe => Some("EPIPE"),
        ErrorKind::WouldBlock => Some("EAGAIN"),
        ErrorKind::TimedOut => Some("ETIMEDOUT"),
        ErrorKind::IsADirectory => Some("EISDIR"),
        ErrorKind::NotADirectory => Some("ENOTDIR"),
        ErrorKind::StorageFull => Some("ENOSPC"),
        ErrorKind::ReadOnlyFilesystem => Some("EROFS"),
        ErrorKind::FileTooLarge => Some("EFBIG"),
        ErrorKind::InvalidFilename => Some("ENAMETOOLONG"),
        _ => None,
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CopyArchiveRequest {
    pub source_path: PathBuf,
    pub target_path: PathBuf,
    pub expected_bytes: u64,
    pub preview_max_bytes: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CopyArchiveResult {
    pub bytes_written: u64,
    pub sha256: String,
    pub head_preview: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WriteBlobRequest {
    pub target_path: PathBuf,
    pub text: String,
    pub preview_max_bytes: usize,
    #[serde(default)]
    pub tool_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct WriteBlobResult {
    pub bytes_written: u64,
    pub sha256: String,
    pub head_preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReadPageRequest {
    pub path: PathBuf,
    #[serde(default)]
    pub prefix: String,
    pub offset: u64,
    pub budget: usize,
    #[serde(default)]
    pub snapshot_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReadPageResult {
    pub text: String,
    pub bytes_consumed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_bytes_base64: Option<String>,
    pub total: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ms: f64,
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_LOWER[(b >> 4) as usize] as char);
        out.push(HEX_LOWER[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex_lower(&digest)
}

pub fn hash_tool_result(tool_name: &str, result_text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update(b"\0");
    hasher.update(result_text.as_bytes());
    format!("exact-v1:{}", encode_hex_lower(&hasher.finalize()))
}

/// Head of `text` capped at `max_bytes` (UTF-8 safe), preferring a line boundary.
/// Matches `headPreview` in `src/condense/spill.ts`.
pub fn head_preview(text: &str, max_bytes: usize) -> String {
    head_preview_from_prefix(text.as_bytes(), text.len() as u64, max_bytes)
}

/// Compute `head_preview` from a prefix buffer captured during streaming.
/// `captured` must hold at least `min(total_bytes, max_bytes + 1)` leading bytes.
pub fn head_preview_from_prefix(captured: &[u8], total_bytes: u64, max_bytes: usize) -> String {
    if total_bytes <= max_bytes as u64 {
        return String::from_utf8_lossy(captured).into_owned();
    }
    let mut end = max_bytes.min(captured.len());
    while end > 0 && end < captured.len() && (captured[end] & 0xc0) == 0x80 {
        end -= 1;
    }
    let mut slice = String::from_utf8_lossy(&captured[..end]).into_owned();
    if let Some(last_nl) = slice.rfind('\n')
        && last_nl > 0
    {
        slice.truncate(last_nl);
    }
    slice
}

fn create_dir_all_private(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

fn open_private_write(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let file = opts.open(path)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn is_same_file(source_meta: &fs::Metadata, source_path: &Path, target_path: &Path) -> bool {
    #[cfg(unix)]
    {
        let _ = source_path;
        if let Ok(target_meta) = fs::metadata(target_path) {
            return source_meta.dev() == target_meta.dev() && source_meta.ino() == target_meta.ino();
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = source_meta;
        if let (Ok(src), Ok(dst)) = (fs::canonicalize(source_path), fs::canonicalize(target_path)) {
            return src == dst;
        }
        false
    }
}

fn read_retry<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn read_at_portable(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    #[cfg(unix)]
    {
        loop {
            match file.read_at(buf, offset) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let mut handle = file;
        handle.seek(SeekFrom::Start(offset))?;
        loop {
            match handle.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

fn copy_archive_from_reader<R: Read>(
    reader: &mut R,
    target_path: &Path,
    expected_bytes: u64,
    preview_max_bytes: usize,
) -> Result<CopyArchiveResult, BlobError> {
    if let Some(parent) = target_path.parent() {
        create_dir_all_private(parent)?;
    }

    let mut target_file = open_private_write(target_path)?;
    let copy_result = (|| -> Result<CopyArchiveResult, BlobError> {
        let preview_capture_limit = if expected_bytes <= preview_max_bytes as u64 {
            expected_bytes as usize
        } else {
            preview_max_bytes.saturating_add(1)
        };
        let mut preview_buf = Vec::with_capacity(preview_capture_limit.min(8192));
        let mut hasher = Sha256::new();
        let mut remaining = expected_bytes;

        if remaining > 0 {
            let mut buf = vec![0u8; (remaining as usize).min(STREAM_BUF_BYTES)];
            while remaining > 0 {
                let to_read = (remaining as usize).min(buf.len());
                let n = read_retry(reader, &mut buf[..to_read])?;
                if n == 0 {
                    return Err(BlobError::new("Output archive changed during capture"));
                }
                let chunk = &buf[..n];
                hasher.update(chunk);
                if preview_buf.len() < preview_capture_limit {
                    let take = (preview_capture_limit - preview_buf.len()).min(chunk.len());
                    preview_buf.extend_from_slice(&chunk[..take]);
                }
                target_file.write_all(chunk)?;
                remaining -= n as u64;
            }
        }

        target_file.flush()?;
        let written_len = target_file.metadata()?.len();
        if written_len != expected_bytes {
            return Err(BlobError::new("Output archive changed during capture"));
        }

        let sha256 = encode_hex_lower(&hasher.finalize());
        let head_preview = head_preview_from_prefix(&preview_buf, expected_bytes, preview_max_bytes);
        Ok(CopyArchiveResult {
            bytes_written: expected_bytes,
            sha256,
            head_preview,
        })
    })();

    drop(target_file);
    if copy_result.is_err() {
        let _ = fs::remove_file(target_path);
    }
    copy_result
}

/// Stream exactly `expected_bytes` from `source_path` to `target_path` (mode `0o600`,
/// parent dir `0o700`), computing SHA-256 and a UTF-8 safe `head_preview` in bounded memory.
/// Unlinks `target_path` on any error after creation.
pub fn condense_copy_archive(req: &CopyArchiveRequest) -> Result<CopyArchiveResult, BlobError> {
    let mut source_file = File::open(&req.source_path)?;
    let source_meta = source_file.metadata()?;
    if !source_meta.is_file() {
        return Err(BlobError::new("Source path is not a regular file"));
    }
    if source_meta.len() < req.expected_bytes {
        return Err(BlobError::new("Incomplete output archive snapshot"));
    }
    if is_same_file(&source_meta, &req.source_path, &req.target_path) {
        return Err(BlobError::new("Source and target paths refer to the same file"));
    }

    copy_archive_from_reader(
        &mut source_file,
        &req.target_path,
        req.expected_bytes,
        req.preview_max_bytes,
    )
}

/// Write a UTF-8 blob file with `0o600` permissions (parent dir `0o700`),
/// computing byte length, SHA-256 hex, optional tool-result content hash, and UTF-8 safe `head_preview`.
pub fn condense_write_blob(req: &WriteBlobRequest) -> Result<WriteBlobResult, BlobError> {
    if let Some(parent) = req.target_path.parent() {
        create_dir_all_private(parent)?;
    }

    let bytes = req.text.as_bytes();
    let expected_len = bytes.len() as u64;
    let mut target_file = open_private_write(&req.target_path)?;

    let write_result = (|| -> Result<WriteBlobResult, BlobError> {
        if !bytes.is_empty() {
            target_file.write_all(bytes)?;
        }
        target_file.flush()?;
        if target_file.metadata()?.len() != expected_len {
            return Err(BlobError::new("Blob file size changed during write"));
        }
        let sha256 = sha256_hex(bytes);
        let head_preview = head_preview(&req.text, req.preview_max_bytes);
        let content_hash = req
            .tool_name
            .as_deref()
            .map(|name| hash_tool_result(name, &req.text));
        Ok(WriteBlobResult {
            bytes_written: expected_len,
            sha256,
            head_preview,
            content_hash,
        })
    })();

    drop(target_file);
    if write_result.is_err() {
        let _ = fs::remove_file(&req.target_path);
    }
    write_result
}

/// Read only the bounded window `[offset, offset + budget + 4)` from an archive (including optional `prefix`),
/// validating `snapshot_bytes` and trimming trailing incomplete UTF-8 at the read window boundary.
pub fn condense_read_page(req: &ReadPageRequest) -> Result<ReadPageResult, BlobError> {
    let file = File::open(&req.path)?;
    let meta = file.metadata()?;
    if meta.is_dir() {
        return Err(BlobError::with_code("Path is a directory", "EISDIR"));
    }

    let size = meta.len();
    #[cfg(unix)]
    let (ino, mtime_ms) = (
        meta.ino(),
        (meta.mtime() as f64) * 1000.0 + (meta.mtime_nsec() as f64) / 1_000_000.0,
    );
    #[cfg(windows)]
    let (ino, mtime_ms) = windows_file_ino_and_mtime_ms(&file)?;
    #[cfg(all(not(unix), not(windows)))]
    let (ino, mtime_ms) = (
        0u64,
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs() as f64) * 1000.0 + (d.subsec_nanos() as f64) / 1_000_000.0)
            .unwrap_or(0.0),
    );

    let body_bytes = req.snapshot_bytes.unwrap_or(size);
    if size < body_bytes {
        return Err(BlobError::new("Archived snapshot is incomplete"));
    }

    let prefix_bytes = req.prefix.as_bytes();
    let prefix_len = prefix_bytes.len() as u64;
    let total = prefix_len
        .checked_add(body_bytes)
        .ok_or_else(|| BlobError::new("Archive total byte length overflow"))?;

    let window_cap = req.budget.saturating_add(4) as u64;
    let remaining = total.saturating_sub(req.offset);
    let read_len = window_cap.min(remaining) as usize;

    let mut buf = vec![0u8; read_len];
    let prefix_copied = if req.offset < prefix_len && read_len > 0 {
        let start = req.offset as usize;
        let copy_len = (prefix_bytes.len() - start).min(read_len);
        buf[..copy_len].copy_from_slice(&prefix_bytes[start..start + copy_len]);
        copy_len
    } else {
        0
    };

    let mut filled = prefix_copied;
    if filled < read_len {
        let mut file_pos = req.offset.saturating_sub(prefix_len);
        while filled < read_len {
            let n = read_at_portable(&file, &mut buf[filled..read_len], file_pos)?;
            if n == 0 {
                break;
            }
            filled += n;
            file_pos += n as u64;
        }
    }
    buf.truncate(filled);

    let reached_end = req.offset.saturating_add(buf.len() as u64) >= total;
    let (text, bytes_consumed, raw_bytes_base64) = match std::str::from_utf8(&buf) {
        Ok(s) => (s.to_owned(), buf.len(), None),
        Err(err) => {
            let valid = err.valid_up_to();
            let valid_str = std::str::from_utf8(&buf[..valid]).unwrap_or("").to_owned();
            if err.error_len().is_none() && !reached_end {
                // Window read split a multi-byte UTF-8 sequence at `offset + budget + 4`.
                // Trimming drops at most 3 bytes, leaving >= `budget + 1` valid UTF-8 bytes.
                (valid_str, valid, None)
            } else {
                // Corrupt UTF-8 inside the window or an incomplete UTF-8 sequence at EOF.
                // Keep valid prefix in `text` and supply raw bytes so `query-tool.ts` matches
                // Node's fatal TextDecoder semantics.
                (valid_str, valid, Some(BASE64_STANDARD.encode(&buf)))
            }
        }
    };

    Ok(ReadPageResult {
        text,
        bytes_consumed,
        raw_bytes_base64,
        total,
        ino,
        size,
        mtime_ms,
    })
}

/// Dispatch a condense-blob RPC op by name. Returns `None` when `op` is not owned by this module,
/// allowing `metis_helper` to compose multiple op handlers cleanly.
pub fn dispatch_op(op: &str, payload: Value) -> Option<Result<Value, BlobError>> {
    match op {
        "condense_copy_archive" => Some(
            serde_json::from_value::<CopyArchiveRequest>(payload)
                .map_err(|e| BlobError::with_code(format!("Invalid condense_copy_archive params: {e}"), "EINVAL"))
                .and_then(|req| condense_copy_archive(&req))
                .and_then(|res| {
                    serde_json::to_value(res).map_err(|e| BlobError::new(format!("Serialization failed: {e}")))
                }),
        ),
        "condense_write_blob" => Some(
            serde_json::from_value::<WriteBlobRequest>(payload)
                .map_err(|e| BlobError::with_code(format!("Invalid condense_write_blob params: {e}"), "EINVAL"))
                .and_then(|req| condense_write_blob(&req))
                .and_then(|res| {
                    serde_json::to_value(res).map_err(|e| BlobError::new(format!("Serialization failed: {e}")))
                }),
        ),
        "condense_read_page" => Some(
            serde_json::from_value::<ReadPageRequest>(payload)
                .map_err(|e| BlobError::with_code(format!("Invalid condense_read_page params: {e}"), "EINVAL"))
                .and_then(|req| condense_read_page(&req))
                .and_then(|res| {
                    serde_json::to_value(res).map_err(|e| BlobError::new(format!("Serialization failed: {e}")))
                }),
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "metis-condense-blobs-{label}-{}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn head_preview_handles_utf8_boundaries_and_line_breaks() {
        assert_eq!(head_preview("", 10), "");
        assert_eq!(head_preview("hello\nworld", 100), "hello\nworld");
        assert_eq!(head_preview("hello\nworld", 11), "hello\nworld");
        assert_eq!(head_preview("hello\nworld", 8), "hello");
        // Leading newline at byte 0 is preserved (matches JS `if (lastNl > 0)`).
        assert_eq!(head_preview("\nhello world", 6), "\nhello");
        assert_eq!(head_preview("abcdef", 3), "abc");
        assert_eq!(head_preview("hello", 0), "");

        // 4-byte emoji boundaries: 'a' (1) + '😀' (4) + 'b' (1) = 6 bytes.
        assert_eq!(head_preview("a😀b", 1), "a");
        assert_eq!(head_preview("a😀b", 2), "a");
        assert_eq!(head_preview("a😀b", 3), "a");
        assert_eq!(head_preview("a😀b", 4), "a");
        assert_eq!(head_preview("a😀b", 5), "a😀");
        assert_eq!(head_preview("a😀b", 6), "a😀b");
        assert_eq!(head_preview("😀", 2), "");

        // 3-byte CJK + newline boundary.
        assert_eq!(head_preview("中\n文😀", 5), "中");
        assert_eq!(head_preview("a\n😀", 4), "a");
        assert_eq!(head_preview("中文", 4), "中");
    }

    #[test]
    fn sha256_and_tool_result_hash_match_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        let expected = format!("exact-v1:{}", sha256_hex(b"read\0payload"));
        assert_eq!(hash_tool_result("read", "payload"), expected);
    }

    #[test]
    fn copy_archive_streams_exact_bytes_permissions_and_preview() {
        let tmp = TempDir::new("copy");
        let src = tmp.path().join("source.log");
        let target_dir = tmp.path().join("nested").join("blobs");
        let target = target_dir.join("output-1@3.txt");

        // Larger than 64 KiB stream buffer + trailing bytes beyond expected_bytes.
        let line = "line-α😀-content\n";
        let kept = line.repeat(5000);
        let full = format!("{kept}TRAILING_SHOULD_NOT_COPY");
        fs::write(&src, &full).unwrap();

        let res = condense_copy_archive(&CopyArchiveRequest {
            source_path: src.clone(),
            target_path: target.clone(),
            expected_bytes: kept.len() as u64,
            preview_max_bytes: 40,
        })
        .unwrap();

        assert_eq!(res.bytes_written, kept.len() as u64);
        assert_eq!(res.sha256, sha256_hex(kept.as_bytes()));
        assert_eq!(res.head_preview, head_preview(&kept, 40));
        assert_eq!(fs::read_to_string(&target).unwrap(), kept);

        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(&target_dir).unwrap().mode() & 0o777, 0o700);
            assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn copy_archive_handles_zero_bytes_and_validation_errors() {
        let tmp = TempDir::new("copy-edge");
        let empty_src = tmp.path().join("empty.log");
        let empty_dst = tmp.path().join("blobs").join("empty.txt");
        fs::write(&empty_src, "").unwrap();

        let zero = condense_copy_archive(&CopyArchiveRequest {
            source_path: empty_src.clone(),
            target_path: empty_dst.clone(),
            expected_bytes: 0,
            preview_max_bytes: 2048,
        })
        .unwrap();
        assert_eq!(zero.bytes_written, 0);
        assert_eq!(zero.head_preview, "");
        assert_eq!(
            zero.sha256,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(fs::read(&empty_dst).unwrap(), b"");

        // Incomplete snapshot rejected without creating target.
        let incomplete_dst = tmp.path().join("blobs").join("incomplete.txt");
        let err = condense_copy_archive(&CopyArchiveRequest {
            source_path: empty_src.clone(),
            target_path: incomplete_dst.clone(),
            expected_bytes: 10,
            preview_max_bytes: 64,
        })
        .unwrap_err();
        assert_eq!(err.message, "Incomplete output archive snapshot");
        assert!(!incomplete_dst.exists());

        // Directory is not a regular file.
        let dir_err = condense_copy_archive(&CopyArchiveRequest {
            source_path: tmp.path().to_path_buf(),
            target_path: incomplete_dst.clone(),
            expected_bytes: 0,
            preview_max_bytes: 64,
        })
        .unwrap_err();
        assert_eq!(dir_err.message, "Source path is not a regular file");

        // Same file rejected without clobbering source.
        let non_empty = tmp.path().join("same.txt");
        fs::write(&non_empty, "keep-me").unwrap();
        let same_err = condense_copy_archive(&CopyArchiveRequest {
            source_path: non_empty.clone(),
            target_path: non_empty.clone(),
            expected_bytes: 7,
            preview_max_bytes: 64,
        })
        .unwrap_err();
        assert_eq!(same_err.message, "Source and target paths refer to the same file");
        assert_eq!(fs::read_to_string(&non_empty).unwrap(), "keep-me");
    }

    #[test]
    fn write_blob_creates_private_file_and_computes_metadata() {
        let tmp = TempDir::new("write");
        let target = tmp.path().join("sub").join("blob.txt");
        let text = "first line α\nsecond line 😀\nthird line";

        let res = condense_write_blob(&WriteBlobRequest {
            target_path: target.clone(),
            text: text.to_owned(),
            preview_max_bytes: 20,
            tool_name: Some("bash".to_owned()),
        })
        .unwrap();

        assert_eq!(res.bytes_written, text.len() as u64);
        assert_eq!(res.sha256, sha256_hex(text.as_bytes()));
        assert_eq!(res.head_preview, "first line α");
        assert_eq!(res.content_hash, Some(hash_tool_result("bash", text)));
        assert_eq!(fs::read_to_string(&target).unwrap(), text);

        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(target.parent().unwrap()).unwrap().mode() & 0o777, 0o700);
            assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn read_page_handles_prefix_utf8_boundaries_snapshots_and_offsets() {
        let tmp = TempDir::new("read");
        let file = tmp.path().join("archive.txt");
        let body = "\u{FEFF}a😀中文\nTAIL";
        fs::write(&file, body).unwrap();

        // Prefix + body spanning multiple offsets.
        let prefix = "HDR😀\n";
        let combined = format!("{prefix}{body}");

        // Small budget splits inside multi-byte sequences at window boundary (offset + budget + 4).
        let page0 = condense_read_page(&ReadPageRequest {
            path: file.clone(),
            prefix: prefix.to_owned(),
            offset: 0,
            budget: 1, // window = 5 bytes: "HDR" (3) + first 2 bytes of '😀' -> trims to "HDR" (3 >= 1+1)
            snapshot_bytes: None,
        })
        .unwrap();
        assert_eq!(page0.text, "HDR");
        assert_eq!(page0.bytes_consumed, 3);
        assert_eq!(page0.raw_bytes_base64, None);
        assert_eq!(page0.total, combined.len() as u64);
        assert_eq!(page0.size, body.len() as u64);

        // Full sequential paging across prefix and file body.
        let mut offset = 0u64;
        let mut collected = String::new();
        while offset < combined.len() as u64 {
            let page = condense_read_page(&ReadPageRequest {
                path: file.clone(),
                prefix: prefix.to_owned(),
                offset,
                budget: 4,
                snapshot_bytes: None,
            })
            .unwrap();
            assert!(page.bytes_consumed > 0);
            assert_eq!(page.raw_bytes_base64, None);
            // Advance by at most `budget` bytes respecting UTF-8 boundaries, mimicking query-tool.ts.
            let bytes = page.text.as_bytes();
            let mut end = bytes.len().min(4);
            while end > 0 && end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
                end -= 1;
            }
            let step = std::str::from_utf8(&bytes[..end]).unwrap();
            assert!(!step.is_empty());
            collected.push_str(step);
            offset += step.len() as u64;
        }
        assert_eq!(collected, combined);

        // Offset at and past EOF returns empty slice without error (matching query-tool.ts).
        let at_eof = condense_read_page(&ReadPageRequest {
            path: file.clone(),
            prefix: prefix.to_owned(),
            offset: combined.len() as u64,
            budget: 1024,
            snapshot_bytes: None,
        })
        .unwrap();
        assert_eq!(at_eof.text, "");
        assert_eq!(at_eof.bytes_consumed, 0);
        assert_eq!(at_eof.total, combined.len() as u64);

        let past_eof = condense_read_page(&ReadPageRequest {
            path: file.clone(),
            prefix: prefix.to_owned(),
            offset: combined.len() as u64 + 50,
            budget: 1024,
            snapshot_bytes: None,
        })
        .unwrap();
        assert_eq!(past_eof.text, "");
        assert_eq!(past_eof.bytes_consumed, 0);

        // Snapshot pinning hides later appends.
        let pinned_len = body.len() as u64;
        let mut grown = fs::OpenOptions::new().append(true).open(&file).unwrap();
        grown.write_all(b"_APPENDED_LATER").unwrap();
        drop(grown);

        let pinned = condense_read_page(&ReadPageRequest {
            path: file.clone(),
            prefix: String::new(),
            offset: 0,
            budget: 1024,
            snapshot_bytes: Some(pinned_len),
        })
        .unwrap();
        assert_eq!(pinned.text, body);
        assert_eq!(pinned.total, pinned_len);
        assert!(pinned.size > pinned_len);

        // Incomplete snapshot error.
        let incomplete = condense_read_page(&ReadPageRequest {
            path: file.clone(),
            prefix: String::new(),
            offset: 0,
            budget: 1024,
            snapshot_bytes: Some(pinned.size + 1),
        })
        .unwrap_err();
        assert_eq!(incomplete.message, "Archived snapshot is incomplete");
        assert_eq!(incomplete.code, None);
    }

    #[test]
    fn read_page_handles_zero_byte_missing_dir_and_non_utf8() {
        let tmp = TempDir::new("read-edge");
        let empty = tmp.path().join("empty.txt");
        fs::write(&empty, "").unwrap();

        let res = condense_read_page(&ReadPageRequest {
            path: empty.clone(),
            prefix: String::new(),
            offset: 0,
            budget: 2048,
            snapshot_bytes: Some(0),
        })
        .unwrap();
        assert_eq!(res.text, "");
        assert_eq!(res.bytes_consumed, 0);
        assert_eq!(res.total, 0);

        // Prefix only with zero-byte file.
        let with_prefix = condense_read_page(&ReadPageRequest {
            path: empty,
            prefix: "only-prefix\n".to_owned(),
            offset: 5,
            budget: 2048,
            snapshot_bytes: Some(0),
        })
        .unwrap();
        assert_eq!(with_prefix.text, "prefix\n");
        assert_eq!(with_prefix.total, 12);

        // Missing file preserves ENOENT code.
        let missing = condense_read_page(&ReadPageRequest {
            path: tmp.path().join("does-not-exist.txt"),
            prefix: String::new(),
            offset: 0,
            budget: 2048,
            snapshot_bytes: None,
        })
        .unwrap_err();
        assert_eq!(missing.code.as_deref(), Some("ENOENT"));

        // Directory preserves EISDIR code.
        let dir_err = condense_read_page(&ReadPageRequest {
            path: tmp.path().to_path_buf(),
            prefix: String::new(),
            offset: 0,
            budget: 2048,
            snapshot_bytes: None,
        })
        .unwrap_err();
        assert_eq!(dir_err.code.as_deref(), Some("EISDIR"));

        // Invalid UTF-8 bytes populate raw_bytes_base64 while keeping valid prefix in text.
        let binary = tmp.path().join("bin.dat");
        fs::write(&binary, b"ok\xff\xfe").unwrap();
        let bin_res = condense_read_page(&ReadPageRequest {
            path: binary,
            prefix: String::new(),
            offset: 0,
            budget: 16,
            snapshot_bytes: None,
        })
        .unwrap();
        assert_eq!(bin_res.text, "ok");
        assert_eq!(bin_res.bytes_consumed, 2);
        assert_eq!(bin_res.raw_bytes_base64.as_deref(), Some("b2v//g=="));
    }

    #[test]
    fn copy_archive_unlinks_target_on_mid_stream_error_or_truncation() {
        struct ShortReader {
            data: Vec<u8>,
            pos: usize,
            fail_after: bool,
        }
        impl Read for ShortReader {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if self.pos < self.data.len() {
                    let n = (self.data.len() - self.pos).min(out.len());
                    out[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                    self.pos += n;
                    return Ok(n);
                }
                if self.fail_after {
                    Err(io::Error::new(ErrorKind::Other, "injected read error"))
                } else {
                    Ok(0)
                }
            }
        }

        let tmp = TempDir::new("copy-cleanup");

        // Early EOF (source truncated mid-copy) must unlink partial target.
        let target_trunc = tmp.path().join("blobs").join("truncated.txt");
        let mut trunc_reader = ShortReader {
            data: b"partial".to_vec(),
            pos: 0,
            fail_after: false,
        };
        let trunc_err = copy_archive_from_reader(&mut trunc_reader, &target_trunc, 100, 64).unwrap_err();
        assert_eq!(trunc_err.message, "Output archive changed during capture");
        assert!(!target_trunc.exists());

        // Mid-stream I/O error must unlink partial target.
        let target_io = tmp.path().join("blobs").join("io-fail.txt");
        let mut fail_reader = ShortReader {
            data: b"partial".to_vec(),
            pos: 0,
            fail_after: true,
        };
        let io_err = copy_archive_from_reader(&mut fail_reader, &target_io, 100, 64).unwrap_err();
        assert!(io_err.message.contains("injected read error"));
        assert!(!target_io.exists());
    }

    #[test]
    fn dispatch_op_handles_valid_malformed_and_unknown_ops() {
        assert!(dispatch_op("unknown_op", serde_json::json!({})).is_none());

        let bad = dispatch_op("condense_write_blob", serde_json::json!({})).unwrap().unwrap_err();
        assert_eq!(bad.code.as_deref(), Some("EINVAL"));

        let tmp = TempDir::new("rpc");
        let target = tmp.path().join("rpc-blob.txt");
        let body = dispatch_op(
            "condense_write_blob",
            serde_json::json!({
                "target_path": target,
                "text": "hello\nworld",
                "preview_max_bytes": 8,
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(body["bytes_written"], 11);
        assert_eq!(body["head_preview"], "hello");
    }
}
