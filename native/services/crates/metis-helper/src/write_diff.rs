use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
const MAX_DIFF_LINES: usize = 10_000;
const MAX_DIFF_TRACE_BYTES: usize = 4 * 1024 * 1024;
const DIFF_CONTEXT: usize = 3;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffRow {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_number: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_number: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_number: Option<usize>,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct BuildDiffRowsResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<DiffRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub added: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub removed: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct WriteDiffResult {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<DiffRow>>,
    pub added: usize,
    pub removed: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DiffRowsRequest {
    pub before: String,
    pub after: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WriteDiffFileRequest {
    pub pre_existed: bool,
    #[serde(default)]
    pub pre_content: Option<String>,
    #[serde(default)]
    pub pre_binary: bool,
    #[serde(default)]
    pub pre_truncated: bool,
    #[serde(default)]
    pub pre_error: Option<String>,
    pub path: String,
    #[serde(default)]
    pub expected_content: Option<String>,
    #[serde(default)]
    pub oversized_expected: bool,
}

struct Snapshot {
    existed: bool,
    content: Option<String>,
    binary: bool,
    truncated: bool,
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum OpSign {
    Context,
    Remove,
    Add,
}

struct HunkOp<'a> {
    sign: OpSign,
    old_line: Option<usize>,
    new_line: Option<usize>,
    text: &'a str,
}

fn normalize_lf(text: &str) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else if text.contains('\r') {
        text.replace('\r', "\n")
    } else {
        text.to_owned()
    }
}

fn to_lines(text: &str) -> Vec<&str> {
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('\n').collect()
    }
}

fn within_diff_budget(before: &[&str], after: &[&str]) -> bool {
    if before.len() + after.len() > MAX_DIFF_LINES {
        return false;
    }
    let mut utf16_units = 0usize;
    for line in before {
        utf16_units += line.encode_utf16().count() + 1;
    }
    for line in after {
        utf16_units += line.encode_utf16().count() + 1;
    }
    utf16_units <= MAX_SNAPSHOT_BYTES * 2
}

fn diff_line_ops<'a>(before: &[&'a str], after: &[&'a str]) -> Option<Vec<HunkOp<'a>>> {
    let n = before.len();
    let m = after.len();
    let mut start = 0usize;
    while start < n && start < m && before[start] == after[start] {
        start += 1;
    }
    let mut end_before = n;
    let mut end_after = m;
    while end_before > start && end_after > start && before[end_before - 1] == after[end_after - 1] {
        end_before -= 1;
        end_after -= 1;
    }

    let mut ops = Vec::with_capacity(n + m);
    for (i, &text) in before.iter().enumerate().take(start) {
        ops.push(HunkOp {
            sign: OpSign::Context,
            old_line: Some(i + 1),
            new_line: Some(i + 1),
            text,
        });
    }

    let mid_before = &before[start..end_before];
    let mid_after = &after[start..end_after];

    let old_set: HashSet<&str> = mid_before.iter().copied().collect();
    if !mid_after.iter().any(|line| old_set.contains(line)) {
        for (idx, &text) in mid_before.iter().enumerate() {
            ops.push(HunkOp {
                sign: OpSign::Remove,
                old_line: Some(start + idx + 1),
                new_line: None,
                text,
            });
        }
        for (idx, &text) in mid_after.iter().enumerate() {
            ops.push(HunkOp {
                sign: OpSign::Add,
                old_line: None,
                new_line: Some(start + idx + 1),
                text,
            });
        }
    } else {
        let max = mid_before.len() + mid_after.len();
        let offset = max as isize;
        let mut v = vec![0i32; 2 * max + 1];
        let mut trace: Vec<Vec<i32>> = Vec::new();
        let mut trace_bytes = v.len() * std::mem::size_of::<i32>();
        let mut found_d: Option<usize> = None;

        'search: for d in 0..=max {
            let d_isize = d as isize;
            trace_bytes += (2 * d + 1) * std::mem::size_of::<i32>();
            if trace_bytes > MAX_DIFF_TRACE_BYTES {
                return None;
            }
            let lo = (offset - d_isize) as usize;
            let hi = (offset + d_isize) as usize;
            trace.push(v[lo..=hi].to_vec());

            let mut k = -d_isize;
            while k <= d_isize {
                let mut x = if k == -d_isize
                    || (k != d_isize && v[(offset + k - 1) as usize] < v[(offset + k + 1) as usize])
                {
                    v[(offset + k + 1) as usize]
                } else {
                    v[(offset + k - 1) as usize] + 1
                };
                let mut y = x as isize - k;
                while (x as usize) < mid_before.len()
                    && (y as usize) < mid_after.len()
                    && mid_before[x as usize] == mid_after[y as usize]
                {
                    x += 1;
                    y += 1;
                }
                v[(offset + k) as usize] = x;
                if (x as usize) >= mid_before.len() && (y as usize) >= mid_after.len() {
                    found_d = Some(d);
                    break 'search;
                }
                k += 2;
            }
        }

        let found_d = found_d?;
        let mut middle = Vec::new();
        let mut x = mid_before.len() as isize;
        let mut y = mid_after.len() as isize;

        for d in (1..=found_d).rev() {
            let d_isize = d as isize;
            let v_prev = &trace[d];
            let k = x - y;
            let prev_k = if k == -d_isize
                || (k != d_isize
                    && v_prev[(d_isize + k - 1) as usize] < v_prev[(d_isize + k + 1) as usize])
            {
                k + 1
            } else {
                k - 1
            };
            let prev_x = v_prev[(d_isize + prev_k) as usize] as isize;
            let prev_y = prev_x - prev_k;
            while x > prev_x && y > prev_y {
                middle.push(HunkOp {
                    sign: OpSign::Context,
                    old_line: Some(start + x as usize),
                    new_line: Some(start + y as usize),
                    text: mid_before[(x - 1) as usize],
                });
                x -= 1;
                y -= 1;
            }
            if prev_k == k - 1 {
                middle.push(HunkOp {
                    sign: OpSign::Remove,
                    old_line: Some(start + x as usize),
                    new_line: None,
                    text: mid_before[(x - 1) as usize],
                });
                x -= 1;
            } else {
                middle.push(HunkOp {
                    sign: OpSign::Add,
                    old_line: None,
                    new_line: Some(start + y as usize),
                    text: mid_after[(y - 1) as usize],
                });
                y -= 1;
            }
        }

        while x > 0 && y > 0 {
            middle.push(HunkOp {
                sign: OpSign::Context,
                old_line: Some(start + x as usize),
                new_line: Some(start + y as usize),
                text: mid_before[(x - 1) as usize],
            });
            x -= 1;
            y -= 1;
        }
        middle.reverse();
        ops.extend(middle);
    }

    let mut old_line = end_before;
    let mut new_line = end_after;
    while old_line < n && new_line < m {
        ops.push(HunkOp {
            sign: OpSign::Context,
            old_line: Some(old_line + 1),
            new_line: Some(new_line + 1),
            text: before[old_line],
        });
        old_line += 1;
        new_line += 1;
    }
    Some(ops)
}

pub fn build_diff_rows(before_text: &str, after_text: &str) -> Option<(Vec<DiffRow>, usize, usize)> {
    let norm_before = normalize_lf(before_text);
    let norm_after = normalize_lf(after_text);
    let before = to_lines(&norm_before);
    let after = to_lines(&norm_after);
    if !within_diff_budget(&before, &after) {
        return None;
    }

    let ops = diff_line_ops(&before, &after)?;
    let mut intervals: Vec<(usize, usize)> = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;

    for (index, op) in ops.iter().enumerate() {
        match op.sign {
            OpSign::Context => continue,
            OpSign::Add => added += 1,
            OpSign::Remove => removed += 1,
        }
        let start = index.saturating_sub(DIFF_CONTEXT);
        let end = (index + DIFF_CONTEXT).min(ops.len() - 1);
        if let Some(last) = intervals.last_mut() {
            if start <= last.1 + 1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        intervals.push((start, end));
    }

    let mut rows = Vec::new();
    let mut previous_end: Option<usize> = None;
    for (start, end) in intervals {
        if let Some(prev) = previous_end {
            if start > prev + 1 {
                rows.push(DiffRow {
                    kind: "separator",
                    old_number: None,
                    new_number: None,
                    line_number: None,
                    content: "…".to_owned(),
                });
            }
        }
        for op in &ops[start..=end] {
            match op.sign {
                OpSign::Context => rows.push(DiffRow {
                    kind: "context",
                    old_number: None,
                    new_number: op.new_line,
                    line_number: op.new_line,
                    content: op.text.to_owned(),
                }),
                OpSign::Remove => rows.push(DiffRow {
                    kind: "remove",
                    old_number: op.old_line,
                    new_number: None,
                    line_number: op.old_line,
                    content: op.text.to_owned(),
                }),
                OpSign::Add => rows.push(DiffRow {
                    kind: "add",
                    old_number: None,
                    new_number: op.new_line,
                    line_number: op.new_line,
                    content: op.text.to_owned(),
                }),
            }
        }
        previous_end = Some(end);
    }

    Some((rows, added, removed))
}

fn build_add_rows(content: &str) -> (Vec<DiffRow>, usize) {
    let norm = normalize_lf(content);
    let lines = to_lines(&norm);
    let count = lines.len();
    let rows = lines
        .into_iter()
        .enumerate()
        .map(|(index, line)| DiffRow {
            kind: "add",
            old_number: None,
            new_number: Some(index + 1),
            line_number: Some(index + 1),
            content: line.to_owned(),
        })
        .collect();
    (rows, count)
}

fn snapshot_file(path: &str) -> Snapshot {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                return Snapshot {
                    existed: false,
                    content: None,
                    binary: false,
                    truncated: false,
                    error: None,
                };
            }
            let code = match err.kind() {
                std::io::ErrorKind::PermissionDenied => "EACCES",
                _ => "unreadable",
            };
            return Snapshot {
                existed: false,
                content: None,
                binary: false,
                truncated: false,
                error: Some(code.to_owned()),
            };
        }
    };
    if !meta.is_file() {
        return Snapshot {
            existed: true,
            content: None,
            binary: false,
            truncated: false,
            error: Some("not a regular file".to_owned()),
        };
    }
    if meta.len() > MAX_SNAPSHOT_BYTES as u64 {
        return Snapshot {
            existed: true,
            content: None,
            binary: false,
            truncated: true,
            error: None,
        };
    }
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return Snapshot {
                existed: false,
                content: None,
                binary: false,
                truncated: false,
                error: Some("unreadable".to_owned()),
            };
        }
    };
    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_SNAPSHOT_BYTES) + 1);
    let mut limited = file.by_ref().take((MAX_SNAPSHOT_BYTES + 1) as u64);
    if limited.read_to_end(&mut buf).is_err() {
        return Snapshot {
            existed: false,
            content: None,
            binary: false,
            truncated: false,
            error: Some("unreadable".to_owned()),
        };
    }
    if buf.len() > MAX_SNAPSHOT_BYTES {
        return Snapshot {
            existed: true,
            content: None,
            binary: false,
            truncated: true,
            error: None,
        };
    }
    let probe_len = buf.len().min(BINARY_PROBE_BYTES);
    if buf[..probe_len].contains(&0) {
        return Snapshot {
            existed: true,
            content: None,
            binary: true,
            truncated: false,
            error: None,
        };
    }
    match String::from_utf8(buf) {
        Ok(content) => Snapshot {
            existed: true,
            content: Some(content),
            binary: false,
            truncated: false,
            error: None,
        },
        Err(_) => Snapshot {
            existed: true,
            content: None,
            binary: true,
            truncated: false,
            error: None,
        },
    }
}

fn unavailable(reason: impl Into<String>) -> WriteDiffResult {
    WriteDiffResult {
        kind: "unavailable",
        rows: None,
        added: 0,
        removed: 0,
        reason: Some(reason.into()),
    }
}

fn handle_write_diff_rows_req(req: DiffRowsRequest) -> BuildDiffRowsResult {
    match build_diff_rows(&req.before, &req.after) {
        Some((rows, added, removed)) => BuildDiffRowsResult {
            ok: true,
            rows: Some(rows),
            added: Some(added),
            removed: Some(removed),
        },
        None => BuildDiffRowsResult {
            ok: false,
            rows: None,
            added: None,
            removed: None,
        },
    }
}

pub fn handle_write_diff_rows(payload: Value) -> Result<Value, String> {
    let req: DiffRowsRequest =
        serde_json::from_value(payload).map_err(|e| format!("invalid write_diff_rows params: {e}"))?;
    serde_json::to_value(handle_write_diff_rows_req(req)).map_err(|e| e.to_string())
}

fn handle_write_diff_file_req(req: WriteDiffFileRequest) -> Result<WriteDiffResult, String> {
    let post = snapshot_file(&req.path);
    if req.oversized_expected
        && post.error.is_none()
        && !post.binary
        && !post.truncated
        && post.existed
        && post.content.is_some()
    {
        return Ok(unavailable(
            "post-write mismatch (content changed by another writer)",
        ));
    }

    let result = if let Some(err) = req.pre_error {
        unavailable(format!("pre-image unreadable ({err})"))
    } else if req.pre_binary {
        unavailable("existing file is binary")
    } else if req.pre_truncated {
        unavailable("existing file too large to diff")
    } else if let Some(err) = post.error {
        unavailable(format!("post-image unreadable ({err})"))
    } else if post.binary {
        unavailable("written file is binary")
    } else if post.truncated {
        unavailable("written file too large to diff")
    } else if !post.existed || post.content.is_none() {
        unavailable("post-write mismatch (file missing)")
    } else {
        let post_content = post.content.as_deref().unwrap_or("");
        if let Some(ref expected) = req.expected_content {
            if post_content != expected.as_str() {
                return Ok(unavailable(
                    "post-write mismatch (content changed by another writer)",
                ));
            }
        }
        let target = req.expected_content.as_deref().unwrap_or(post_content);
        if !req.pre_existed {
            let (rows, added) = build_add_rows(target);
            WriteDiffResult {
                kind: "add",
                rows: Some(rows),
                added,
                removed: 0,
                reason: None,
            }
        } else {
            let before = req.pre_content.as_deref().unwrap_or("");
            if normalize_lf(before) == normalize_lf(target) {
                WriteDiffResult {
                    kind: "unchanged",
                    rows: Some(Vec::new()),
                    added: 0,
                    removed: 0,
                    reason: None,
                }
            } else {
                match build_diff_rows(before, target) {
                    Some((rows, added, removed)) => WriteDiffResult {
                        kind: "update",
                        rows: Some(rows),
                        added,
                        removed,
                        reason: None,
                    },
                    None => unavailable("diff budget exceeded"),
                }
            }
        }
    };

    Ok(result)
}

pub fn handle_write_diff_file(payload: Value) -> Result<Value, String> {
    let req: WriteDiffFileRequest =
        serde_json::from_value(payload).map_err(|e| format!("invalid write_diff_file params: {e}"))?;
    let result = handle_write_diff_file_req(req)?;
    serde_json::to_value(result).map_err(|e| e.to_string())
}

pub fn dispatch_op_raw(op: &str, raw: &str) -> Option<Result<Box<serde_json::value::RawValue>, String>> {
    match op {
        "write_diff_rows" => Some(
            serde_json::from_str::<DiffRowsRequest>(raw)
                .map_err(|e| format!("invalid write_diff_rows params: {e}"))
                .and_then(|req| {
                    serde_json::value::to_raw_value(&handle_write_diff_rows_req(req))
                        .map_err(|e| e.to_string())
                }),
        ),
        "write_diff_file" => Some(
            serde_json::from_str::<WriteDiffFileRequest>(raw)
                .map_err(|e| format!("invalid write_diff_file params: {e}"))
                .and_then(|req| {
                    let value = handle_write_diff_file_req(req)?;
                    serde_json::value::to_raw_value(&value).map_err(|e| e.to_string())
                }),
        ),
        _ => None,
    }
}

pub fn dispatch_op(op: &str, payload: Value) -> Option<Result<Value, String>> {
    match op {
        "write_diff_rows" => Some(handle_write_diff_rows(payload)),
        "write_diff_file" => Some(handle_write_diff_file(payload)),
        _ => None,
    }
}
