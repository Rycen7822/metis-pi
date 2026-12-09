use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn resolve_agent_dir_with<F>(get_env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(dir) = get_env("PI_CODING_AGENT_DIR") {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let home = get_env("HOME")
        .filter(|s| !s.is_empty())
        .or_else(|| get_env("USERPROFILE").filter(|s| !s.is_empty()))?;
    Some(PathBuf::from(home).join(".pi").join("agent"))
}

pub fn resolve_agent_dir() -> Option<PathBuf> {
    resolve_agent_dir_with(|key| std::env::var(key).ok())
}

pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(dir)?;
        let meta = fs::symlink_metadata(dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing non-directory or symlink private dir: {}", dir.display()),
            ));
        }
        let euid = unsafe { geteuid() };
        if meta.uid() != euid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "private dir {} is owned by uid {}, expected {}",
                    dir.display(),
                    meta.uid(),
                    euid
                ),
            ));
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        let final_meta = fs::symlink_metadata(dir)?;
        if final_meta.file_type().is_symlink()
            || !final_meta.is_dir()
            || final_meta.uid() != euid
            || (final_meta.mode() & 0o077) != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("private dir {} failed permission verification", dir.display()),
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

pub fn set_private_file_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

pub fn atomic_write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_private_dir(parent)?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".{}.{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id(),
        seq
    );
    let tmp_path = path
        .parent()
        .map(|p| p.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(&tmp_name));

    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        let _ = set_private_file_permissions(&tmp_path);
        f.write_all(data)?;
        f.flush()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn file_dev_ino(path: &Path) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

pub fn parse_iso8601_ms_str(s: &str) -> Option<i64> {
    parse_iso8601_ms(s.as_bytes())
}

pub fn parse_iso8601_ms(b: &[u8]) -> Option<i64> {
    if b.len() < 19 {
        return None;
    }
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't' && b[10] != b' ') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let year = parse_digits(&b[0..4])? as i64;
    let month = parse_digits(&b[5..7])? as u32;
    let day = parse_digits(&b[8..10])? as u32;
    let hour = parse_digits(&b[11..13])? as i64;
    let min = parse_digits(&b[14..16])? as i64;
    let sec = parse_digits(&b[17..19])? as i64;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 60 {
        return None;
    }

    let mut idx = 19;
    let mut millis: i64 = 0;
    if idx < b.len() && b[idx] == b'.' {
        idx += 1;
        let start = idx;
        let mut scale = 100i64;
        while idx < b.len() && b[idx].is_ascii_digit() {
            if scale > 0 {
                millis += (b[idx] - b'0') as i64 * scale;
                scale /= 10;
            }
            idx += 1;
        }
        if idx == start {
            return None;
        }
    }

    let mut tz_offset_secs: i64 = 0;
    if idx < b.len() {
        match b[idx] {
            b'Z' | b'z' => {
                idx += 1;
            }
            b'+' | b'-' => {
                let sign = if b[idx] == b'+' { 1i64 } else { -1i64 };
                idx += 1;
                if idx + 2 > b.len() {
                    return None;
                }
                let tz_h = parse_digits(&b[idx..idx + 2])? as i64;
                idx += 2;
                let mut tz_m = 0i64;
                if idx < b.len() && b[idx] == b':' {
                    idx += 1;
                }
                if idx + 2 <= b.len() && b[idx].is_ascii_digit() {
                    tz_m = parse_digits(&b[idx..idx + 2])? as i64;
                    idx += 2;
                }
                if tz_h > 23 || tz_m > 59 {
                    return None;
                }
                tz_offset_secs = sign * (tz_h * 3600 + tz_m * 60);
            }
            _ => return None,
        }
    }
    if idx != b.len() {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let total_secs = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs;
    Some(total_secs * 1000 + millis)
}

fn parse_digits(slice: &[u8]) -> Option<u64> {
    let mut val = 0u64;
    for &c in slice {
        if !c.is_ascii_digit() {
            return None;
        }
        val = val * 10 + (c - b'0') as u64;
    }
    Some(val)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_agent_dir_with_env_priority() {
        let dir = resolve_agent_dir_with(|k| match k {
            "PI_CODING_AGENT_DIR" => Some("  /custom/agent  ".into()),
            "HOME" => Some("/home/ignored".into()),
            _ => None,
        });
        assert_eq!(dir, Some(PathBuf::from("/custom/agent")));

        let fallback = resolve_agent_dir_with(|k| match k {
            "PI_CODING_AGENT_DIR" => Some("   ".into()),
            "HOME" => Some("/home/user".into()),
            _ => None,
        });
        assert_eq!(fallback, Some(PathBuf::from("/home/user/.pi/agent")));
    }

    #[test]
    fn parses_iso8601_utc_and_offset_timestamps() {
        assert_eq!(parse_iso8601_ms(b"1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(parse_iso8601_ms(b"2026-04-12T10:20:30.456Z"), Some(1_775_989_230_456));
        assert_eq!(
            parse_iso8601_ms(b"2026-04-12T18:20:30.456+08:00"),
            Some(1_775_989_230_456)
        );
        assert_eq!(parse_iso8601_ms(b"not-a-timestamp"), None);
    }

    #[test]
    fn atomic_write_private_creates_private_file() {
        let dir = std::env::temp_dir().join(format!("metis-sys-test-{}", std::process::id()));
        let target = dir.join("nested").join("secret.txt");
        atomic_write_private(&target, b"hello").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
