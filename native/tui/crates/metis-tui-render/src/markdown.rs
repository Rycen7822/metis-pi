use crate::highlight::highlight_code;
use crate::provenance::{
    CopySpan, CopySpanKind, RowBreakKind, StyledRow, StyledSpan, TableRowCopyMeta, WrapInputSpan,
    WrapOptions, wrap_spans,
};
use crate::text::{
    SanitizeMode, display_width, raw_prefix_for_sanitized_multiline, sanitize_osc8_url,
    sanitize_untrusted,
};
use crate::theme::{Style, Theme, ThemeToken};
use pulldown_cmark::{
    Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

const MAX_UNBROKEN_WORD_WIDTH: usize = 30;

/// Pluggable hooks allowing external renderers (LaTeX 2D math, Mermaid diagrams)
/// to render specialized Markdown blocks without creating circular crate dependencies.
pub trait MarkdownHooks {
    /// Render a display math block (`$$...$$`). Return `None` for built-in fallback.
    fn render_math_block(
        &self,
        _latex: &str,
        _width: usize,
        _theme: &Theme,
    ) -> Option<Vec<StyledRow>> {
        None
    }

    /// Render an inline math expression (`$...$`). Return `None` for built-in fallback.
    fn render_inline_math(
        &self,
        _latex: &str,
        _base_style: Style,
        _theme: &Theme,
    ) -> Option<Vec<StyledSpan>> {
        None
    }

    /// Render a ```mermaid fenced block. Return `None` for built-in code block fallback.
    fn render_mermaid_block(
        &self,
        _source: &str,
        _width: usize,
        _theme: &Theme,
    ) -> Option<Vec<StyledRow>> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopMarkdownHooks;

impl MarkdownHooks for NoopMarkdownHooks {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceKind {
    Outside,
    Markdown,
    Other,
}

#[derive(Clone, Copy, Debug)]
struct Fence {
    marker: char,
    len: usize,
    is_blockquoted: bool,
    kind: FenceKind,
}

impl Fence {
    fn open(line: &str) -> Option<Self> {
        let line = strip_fence_indent(line)?;
        let text = strip_blockquote_prefix(line);
        let (marker, len) = parse_fence_marker(text)?;
        let info = text[len..].split_whitespace().next().unwrap_or_default();
        let kind = if info.eq_ignore_ascii_case("md") || info.eq_ignore_ascii_case("markdown") {
            FenceKind::Markdown
        } else {
            FenceKind::Other
        };
        Some(Self {
            marker,
            len,
            is_blockquoted: line.trim_start().starts_with('>'),
            kind,
        })
    }

    fn closes(self, line: &str) -> bool {
        let Some(line) = strip_fence_indent(line) else {
            return false;
        };
        let text = if self.is_blockquoted {
            if !line.trim_start().starts_with('>') {
                return false;
            }
            strip_blockquote_prefix(line)
        } else {
            line
        };
        parse_fence_marker(text).is_some_and(|(marker, len)| {
            marker == self.marker && len >= self.len && text[len..].trim().is_empty()
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct FenceTracker {
    state: Option<Fence>,
}

impl FenceTracker {
    pub fn new() -> Self {
        Self { state: None }
    }

    pub fn advance(&mut self, raw_line: &str) {
        match self.state {
            None => self.state = Fence::open(raw_line),
            Some(fence) if fence.closes(raw_line) => self.state = None,
            Some(_) => {}
        }
    }

    pub fn kind(&self) -> FenceKind {
        self.state.map_or(FenceKind::Outside, |f| f.kind)
    }

    fn open_fence(&self) -> Option<Fence> {
        self.state
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableHoldbackState {
    /// No active streaming table; completed prefix blocks can stay cached.
    None,
    /// Trailing non-blank line looks like a table header; hold back in case a delimiter follows.
    PendingHeader { header_start: usize },
    /// Header + delimiter confirmed; hold back from `table_start` until the table block completes.
    Confirmed { table_start: usize },
}

#[derive(Clone, Copy, Debug)]
struct PreviousLineState {
    source_start: usize,
    fence_kind: FenceKind,
    is_header: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TableHoldbackScanner {
    source_offset: usize,
    fence_tracker: FenceTracker,
    previous_line: Option<PreviousLineState>,
    pending_header_start: Option<usize>,
    confirmed_table_start: Option<usize>,
    in_table: bool,
}

impl TableHoldbackScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn state(&self) -> TableHoldbackState {
        if let Some(table_start) = self.confirmed_table_start {
            TableHoldbackState::Confirmed { table_start }
        } else if let Some(header_start) = self.pending_header_start {
            TableHoldbackState::PendingHeader { header_start }
        } else {
            TableHoldbackState::None
        }
    }

    /// Byte offset from which content must remain mutable tail, if any.
    pub fn holdback_start(&self) -> Option<usize> {
        match self.state() {
            TableHoldbackState::Confirmed { table_start } => Some(table_start),
            TableHoldbackState::PendingHeader { header_start } => Some(header_start),
            TableHoldbackState::None => None,
        }
    }

    /// Partial trailing prose can be previewed only outside tables and fenced blocks.
    pub fn allows_prose_preview(&self) -> bool {
        !self.in_table
            && !self.previous_line.is_some_and(|l| l.is_header)
            && self.fence_tracker.kind() == FenceKind::Outside
    }

    /// Incrementally scan complete (`\n`-terminated) lines in `source`, releasing holdback
    /// once a containing top-level block finishes. Unterminated trailing lines are left
    /// unscanned until their newline arrives so mid-line chunks never split delimiters/fences.
    pub fn scan(&mut self, source: &str, completed_source_len: usize) {
        let complete_end = source.rfind('\n').map_or(0, |idx| idx + 1);
        let completed = completed_source_len.min(complete_end);
        let holdback = self.holdback_start();
        if self.source_offset > complete_end
            || self.source_offset <= completed
            || !source.is_char_boundary(self.source_offset)
            || holdback.is_some_and(|s| s < completed)
        {
            self.reset();
            self.source_offset = if source.is_char_boundary(completed) {
                completed
            } else {
                0
            };
        }
        let chunk = &source[self.source_offset..complete_end];
        if chunk.is_empty() {
            return;
        }
        for line in chunk.split_inclusive('\n') {
            self.push_line(line);
        }
    }

    fn push_line(&mut self, source_line: &str) {
        let line = source_line.strip_suffix('\n').unwrap_or(source_line);
        let source_start = self.source_offset;
        let fence_kind = self.fence_tracker.kind();

        let segs = if fence_kind == FenceKind::Other {
            None
        } else {
            parse_table_segments(strip_blockquote_prefix(line).trim())
        };
        let is_header = segs.as_deref().is_some_and(is_table_header_segments);
        let is_delimiter = segs.as_deref().is_some_and(is_table_delimiter_segments);

        if strip_blockquote_prefix(line).is_empty() || (self.in_table && segs.is_none()) {
            self.in_table = false;
            self.confirmed_table_start = None;
        }
        if let Some(prev) = self.previous_line
            && prev.fence_kind != FenceKind::Other
            && fence_kind != FenceKind::Other
            && prev.is_header
            && is_delimiter
        {
            self.confirmed_table_start.get_or_insert(prev.source_start);
            self.pending_header_start = None;
            self.in_table = true;
        }

        if self.confirmed_table_start.is_none() && !line.trim().is_empty() {
            if fence_kind != FenceKind::Other && is_header {
                self.pending_header_start = Some(source_start);
            } else {
                self.pending_header_start = None;
            }
        }

        self.previous_line = Some(PreviousLineState {
            source_start,
            fence_kind,
            is_header,
        });

        self.fence_tracker.advance(line);
        if fence_kind != FenceKind::Outside && self.fence_tracker.kind() == FenceKind::Outside {
            self.in_table = false;
            self.confirmed_table_start = None;
        } else if fence_kind == FenceKind::Outside && self.fence_tracker.kind() != FenceKind::Outside {
            self.in_table = false;
            self.confirmed_table_start = None;
            self.pending_header_start = None;
        }
        self.source_offset = self.source_offset.saturating_add(source_line.len());
    }
}

fn strip_fence_indent(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches(' ');
    (line.len() - trimmed.len() < 4 && !trimmed.starts_with('\t')).then_some(trimmed)
}

fn parse_fence_marker(line: &str) -> Option<(char, usize)> {
    let first = *line.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = line.bytes().take_while(|&b| b == first).count();
    (len >= 3).then_some((first as char, len))
}

pub fn strip_blockquote_prefix(line: &str) -> &str {
    let mut rest = line.trim_start();
    loop {
        let Some(stripped) = rest.strip_prefix('>') else {
            return rest;
        };
        rest = stripped.strip_prefix(' ').unwrap_or(stripped).trim_start();
    }
}

fn split_unescaped_pipe(content: &str) -> Vec<&str> {
    let mut out = Vec::with_capacity(8);
    let mut start = 0;
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == b'|' {
            out.push(&content[start..i]);
            start = i + 1;
            i += 1;
        } else {
            i += 1;
        }
    }
    out.push(&content[start..]);
    out
}

fn parse_table_segments(line: &str) -> Option<Vec<&str>> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let has_outer = trimmed.starts_with('|') || trimmed.ends_with('|');
    let content = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let content = content.strip_suffix('|').unwrap_or(content);
    let raw = split_unescaped_pipe(content);
    if !has_outer && raw.len() <= 1 {
        return None;
    }
    let segs: Vec<&str> = raw.into_iter().map(str::trim).collect();
    (!segs.is_empty()).then_some(segs)
}

fn is_table_header_segments(segs: &[&str]) -> bool {
    segs.iter().any(|s| !s.is_empty())
}

fn is_table_delimiter_segments(segs: &[&str]) -> bool {
    segs.iter().all(|seg| {
        let t = seg.trim();
        if t.is_empty() {
            return false;
        }
        let t = t.strip_prefix(':').unwrap_or(t);
        let t = t.strip_suffix(':').unwrap_or(t);
        t.len() >= 3 && t.chars().all(|c| c == '-')
    })
}

/// Trim a streaming partial closing fence (e.g. trailing `` ` `` or `` `` `` inside
/// an open ```` ``` ```` block) so code blocks do not flicker as the final fence streams in.
pub fn trim_partial_closing_fence(source: &str) -> &str {
    let mut tracker = FenceTracker::new();
    let mut last_line_start = 0usize;
    let mut offset = 0usize;
    for segment in source.split_inclusive('\n') {
        last_line_start = offset;
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        if offset + segment.len() < source.len() {
            tracker.advance(line);
        }
        offset += segment.len();
    }
    let Some(fence) = tracker.open_fence() else {
        return source;
    };
    let last_line = &source[last_line_start..];
    if last_line.ends_with('\n') {
        return source;
    }
    let check = if fence.is_blockquoted {
        strip_blockquote_prefix(last_line)
    } else {
        last_line.trim_start_matches(' ')
    };
    if !check.is_empty()
        && check.len() < fence.len
        && check.chars().all(|c| c == fence.marker)
    {
        return source[..last_line_start].trim_end_matches('\n');
    }
    source
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkdownOptions {
    /// Emit OSC 8 hyperlink metadata on link spans (`true`) or inline ` (url)` fallback (`false`).
    pub enable_osc8_links: bool,
    /// Decorative left indent prepended to code block lines (default: `"  "`).
    pub code_block_indent: String,
    pub base_style: Style,
}

impl Default for MarkdownOptions {
    fn default() -> Self {
        Self {
            enable_osc8_links: true,
            code_block_indent: "  ".to_string(),
            base_style: Style::new(),
        }
    }
}

fn fnv1a_bytes(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BlockCacheKey {
    source: String,
    width: usize,
    has_next_block: bool,
}

pub struct StreamingMarkdown {
    options: MarkdownOptions,
    scanner: TableHoldbackScanner,
    cached_width: usize,
    cached_theme: Option<Theme>,
    block_cache: HashMap<BlockCacheKey, Vec<StyledRow>>,
    stable_block_count: usize,
    cache_hits: usize,
    block_renders: usize,
    committed_raw: String,
    committed_rows: Vec<StyledRow>,
    committed_block_count: usize,
    has_link_ref_defs: bool,
    has_mermaid_blocks: bool,
    last_is_final: bool,
    last_tail_hash: u64,
    last_tail_len: usize,
}

impl Default for StreamingMarkdown {
    fn default() -> Self {
        Self::new(MarkdownOptions::default())
    }
}

impl StreamingMarkdown {
    pub fn new(options: MarkdownOptions) -> Self {
        Self {
            options,
            scanner: TableHoldbackScanner::new(),
            cached_width: 0,
            cached_theme: None,
            block_cache: HashMap::new(),
            stable_block_count: 0,
            cache_hits: 0,
            block_renders: 0,
            committed_raw: String::new(),
            committed_rows: Vec::new(),
            committed_block_count: 0,
            has_link_ref_defs: false,
            has_mermaid_blocks: false,
            last_is_final: false,
            last_tail_hash: 0,
            last_tail_len: 0,
        }
    }

    /// Clear all cached blocks and reset holdback scanner (e.g. on theme change or new message).
    pub fn invalidate(&mut self) {
        self.block_cache.clear();
        self.cached_theme = None;
        self.scanner.reset();
        self.stable_block_count = 0;
        self.reset_incremental();
    }

    fn reset_incremental(&mut self) {
        self.committed_raw.clear();
        self.committed_rows.clear();
        self.committed_block_count = 0;
        self.has_link_ref_defs = false;
        self.has_mermaid_blocks = false;
        self.last_tail_hash = 0;
        self.last_tail_len = 0;
        self.scanner.reset();
    }

    pub fn stable_block_count(&self) -> usize {
        self.stable_block_count
    }

    pub fn cache_hits(&self) -> usize {
        self.cache_hits
    }

    /// Total block renders performed (excluding cache hits).
    pub fn block_renders(&self) -> usize {
        self.block_renders
    }

    /// Render streaming or complete Markdown into `Vec<StyledRow>` with full `CopySpan` provenance.
    ///
    /// Pass `is_final = false` while tokens are still streaming so incomplete tables stay
    /// in the mutable tail and partial closing fences are trimmed without flickering.
    pub fn render(
        &mut self,
        markdown: &str,
        width: usize,
        theme: &Theme,
        hooks: &dyn MarkdownHooks,
        is_final: bool,
    ) -> Vec<StyledRow> {
        let width = width.max(1);
        if self.cached_width != width || self.cached_theme.as_ref() != Some(theme) {
            self.block_cache.clear();
            self.reset_incremental();
            self.cached_width = width;
            self.cached_theme = Some(theme.clone());
        }

        let mermaid_final_flip = is_final && !self.last_is_final && self.has_mermaid_blocks;
        let final_reverted = !is_final && self.last_is_final;
        let prefix_ok = markdown.starts_with(&self.committed_raw);
        let tail_prefix_changed = prefix_ok && self.last_tail_len > 0 && {
            let cur_tail = &markdown[self.committed_raw.len()..];
            cur_tail.len() < self.last_tail_len
                || !cur_tail.is_char_boundary(self.last_tail_len)
                || fnv1a_bytes(&cur_tail.as_bytes()[..self.last_tail_len]) != self.last_tail_hash
        };
        if self.has_link_ref_defs || !prefix_ok || mermaid_final_flip || final_reverted {
            self.reset_incremental();
        } else if tail_prefix_changed {
            self.scanner.reset();
        }
        self.last_is_final = is_final;

        let mut raw_tail = &markdown[self.committed_raw.len()..];
        let mut sanitized_tail = sanitize_untrusted(raw_tail, SanitizeMode::Multiline);

        if !self.has_link_ref_defs && may_contain_link_ref_def(&sanitized_tail) {
            self.has_link_ref_defs = true;
            if !self.committed_raw.is_empty() {
                self.reset_incremental();
                self.has_link_ref_defs = true;
                raw_tail = markdown;
                sanitized_tail = sanitize_untrusted(raw_tail, SanitizeMode::Multiline);
            }
        }

        let mut prepared_tail = if is_final {
            sanitized_tail.as_ref()
        } else {
            trim_partial_closing_fence(&sanitized_tail)
        };

        if prepared_tail.trim().is_empty() {
            if !self.committed_raw.is_empty() {
                self.reset_incremental();
                raw_tail = markdown;
                sanitized_tail = sanitize_untrusted(raw_tail, SanitizeMode::Multiline);
                prepared_tail = if is_final {
                    sanitized_tail.as_ref()
                } else {
                    trim_partial_closing_fence(&sanitized_tail)
                };
            }
            if prepared_tail.trim().is_empty() {
                self.scanner.reset();
                self.stable_block_count = 0;
                return Vec::new();
            }
        }

        let mut blocks = split_top_level_blocks(prepared_tail);
        if blocks.is_empty() {
            if !self.committed_raw.is_empty() {
                self.reset_incremental();
                raw_tail = markdown;
                sanitized_tail = sanitize_untrusted(raw_tail, SanitizeMode::Multiline);
                prepared_tail = if is_final {
                    sanitized_tail.as_ref()
                } else {
                    trim_partial_closing_fence(&sanitized_tail)
                };
                blocks = split_top_level_blocks(prepared_tail);
            }
            if blocks.is_empty() {
                self.stable_block_count = 0;
                return Vec::new();
            }
        }

        if is_final {
            self.scanner.reset();
        } else {
            self.scanner.scan(prepared_tail, 0);
        }

        let holdback_start = if is_final {
            None
        } else {
            self.scanner.holdback_start()
        };

        let total = blocks.len();
        let mut commit_count = 0usize;
        if !is_final && !self.has_link_ref_defs {
            for (idx, range) in blocks.iter().enumerate() {
                let has_next = idx + 1 < total;
                let is_stable = has_next && holdback_start.is_none_or(|hb| range.end <= hb);
                if !is_stable {
                    break;
                }
                let next_start = blocks[idx + 1].start;
                if !has_blank_line_before(prepared_tail, next_start) {
                    break;
                }
                commit_count = idx + 1;
            }
        }

        let commit_raw_advance = if commit_count > 0 {
            let san_end = blocks[commit_count].start;
            match &sanitized_tail {
                Cow::Borrowed(_) => Some(san_end),
                Cow::Owned(_) => raw_prefix_for_sanitized_multiline(raw_tail, san_end),
            }
        } else {
            None
        };
        if commit_raw_advance.is_none() {
            commit_count = 0;
        }

        self.cache_hits += self.committed_block_count;
        let mut next_cache: HashMap<BlockCacheKey, Vec<StyledRow>> = HashMap::new();
        let mut tail_output: Vec<StyledRow> = Vec::new();
        let mut tail_stable_blocks = 0usize;

        for (idx, range) in blocks.iter().enumerate() {
            let block_src = &prepared_tail[range.start..range.end];
            let has_next = idx + 1 < total;
            let is_stable = is_final
                || (has_next && holdback_start.is_none_or(|hb| range.end <= hb));

            if idx < commit_count {
                tail_stable_blocks += 1;
                if block_src.contains("mermaid") {
                    self.has_mermaid_blocks = true;
                }
                let key = BlockCacheKey {
                    source: block_src.to_string(),
                    width,
                    has_next_block: has_next,
                };
                let rendered = if let Some(cached) = self.block_cache.remove(&key) {
                    self.cache_hits += 1;
                    cached
                } else {
                    self.block_renders += 1;
                    let norm_src = normalize_latex_delimiters(block_src);
                    render_block_markdown(
                        norm_src.as_ref(),
                        width,
                        theme,
                        &self.options,
                        hooks,
                        has_next,
                    )
                };
                self.committed_rows.extend(rendered);
                self.committed_block_count += 1;
            } else if is_stable {
                tail_stable_blocks += 1;
                let key = BlockCacheKey {
                    source: block_src.to_string(),
                    width,
                    has_next_block: has_next,
                };
                if let Some(cached) = self.block_cache.remove(&key) {
                    self.cache_hits += 1;
                    tail_output.extend(cached.iter().cloned());
                    next_cache.insert(key, cached);
                    continue;
                }
                self.block_renders += 1;
                let norm_src = normalize_latex_delimiters(block_src);
                let rendered = render_block_markdown(
                    norm_src.as_ref(),
                    width,
                    theme,
                    &self.options,
                    hooks,
                    has_next,
                );
                tail_output.extend(rendered.iter().cloned());
                next_cache.insert(key, rendered);
            } else {
                self.block_renders += 1;
                let norm_src = normalize_latex_delimiters(block_src);
                let rendered = render_block_markdown(
                    norm_src.as_ref(),
                    width,
                    theme,
                    &self.options,
                    hooks,
                    has_next,
                );
                tail_output.extend(rendered);
            }
        }

        if let Some(raw_adv) = commit_raw_advance {
            self.committed_raw.push_str(&raw_tail[..raw_adv]);
            self.scanner.reset();
        }
        let rem_tail = &markdown[self.committed_raw.len()..];
        self.last_tail_len = rem_tail.len();
        self.last_tail_hash = fnv1a_bytes(rem_tail.as_bytes());
        self.block_cache = next_cache;
        self.stable_block_count = self.committed_block_count + tail_stable_blocks - commit_count;

        let mut output = Vec::with_capacity(self.committed_rows.len() + tail_output.len());
        output.extend(self.committed_rows.iter().cloned());
        output.extend(tail_output);
        output
    }

    pub fn render_arc(
        &mut self,
        markdown: &str,
        width: usize,
        theme: &Theme,
        hooks: &dyn MarkdownHooks,
        is_final: bool,
    ) -> Arc<[StyledRow]> {
        Arc::from(self.render(markdown, width, theme, hooks, is_final))
    }
}

fn has_blank_line_before(src: &str, offset: usize) -> bool {
    let bytes = src.as_bytes();
    if offset < 2 || offset > bytes.len() || bytes[offset - 1] != b'\n' {
        return false;
    }
    let mut pos = offset - 1;
    while pos > 0 && (bytes[pos - 1] == b' ' || bytes[pos - 1] == b'\t') {
        pos -= 1;
    }
    pos > 0 && bytes[pos - 1] == b'\n'
}

fn may_contain_link_ref_def(src: &str) -> bool {
    if !src.contains("]:") {
        return false;
    }
    let mut tracker = FenceTracker::new();
    for segment in src.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        if tracker.kind() == FenceKind::Outside && line.contains("]:") {
            return true;
        }
        tracker.advance(line);
    }
    false
}

fn normalize_latex_delimiters(src: &str) -> std::borrow::Cow<'_, str> {
    if !src.contains("\\(") && !src.contains("\\[") {
        return std::borrow::Cow::Borrowed(src);
    }
    let mut out = String::with_capacity(src.len() + 16);
    let mut tracker = FenceTracker::new();
    for segment in src.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let has_nl = segment.ends_with('\n');
        if tracker.kind() != FenceKind::Outside {
            out.push_str(segment);
            tracker.advance(line);
            continue;
        }
        tracker.advance(line);
        let bytes = line.as_bytes();
        let mut i = 0usize;
        let mut in_code = false;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_code = !in_code;
                out.push('`');
                i += 1;
                continue;
            }
            if !in_code && bytes[i] == b'\\' && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'(' | b')' => {
                        out.push('$');
                        i += 2;
                        continue;
                    }
                    b'[' | b']' => {
                        out.push_str("$$");
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            let ch = line[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        if has_nl {
            out.push('\n');
        }
    }
    std::borrow::Cow::Owned(out)
}

fn block_starts_with_list(src: &str) -> bool {
    let trimmed = src.trim_start();
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    digits > 0
        && trimmed.len() > digits + 1
        && matches!(trimmed.as_bytes()[digits], b'.' | b')')
        && trimmed.as_bytes()[digits + 1] == b' '
}

fn block_is_plain_paragraph(src: &str) -> bool {
    let t = src.trim_start();
    !t.is_empty()
        && !t.starts_with('#')
        && !t.starts_with("```")
        && !t.starts_with("~~~")
        && !t.starts_with('>')
        && !t.starts_with('|')
        && !block_starts_with_list(t)
}

pub fn render_markdown(
    markdown: &str,
    width: usize,
    theme: &Theme,
    options: &MarkdownOptions,
    hooks: &dyn MarkdownHooks,
) -> Vec<StyledRow> {
    let width = width.max(1);
    let sanitized = sanitize_untrusted(markdown, SanitizeMode::Multiline);
    let normalized = normalize_latex_delimiters(sanitized.as_ref());
    let prepared = normalized.as_ref();
    if prepared.trim().is_empty() {
        return Vec::new();
    }
    let blocks = split_top_level_blocks(prepared);
    let total = blocks.len();
    let mut output = Vec::new();
    for (idx, range) in blocks.iter().enumerate() {
        let block_src = &prepared[range.start..range.end];
        let next_is_list = blocks
            .get(idx + 1)
            .is_some_and(|nr| block_starts_with_list(&prepared[nr.start..nr.end]));
        let trailing_spacer = idx + 1 < total && !(block_is_plain_paragraph(block_src) && next_is_list);
        output.extend(render_block_markdown(block_src, width, theme, options, hooks, trailing_spacer));
    }
    output
}

fn parser_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH
}

fn split_top_level_blocks(src: &str) -> Vec<std::ops::Range<usize>> {
    let mut blocks: Vec<std::ops::Range<usize>> = Vec::new();
    let mut depth = 0usize;
    let mut current_start: Option<usize> = None;

    for (event, range) in Parser::new_ext(src, parser_options()).into_offset_iter() {
        match event {
            Event::Start(_) => {
                if depth == 0 {
                    current_start = Some(range.start);
                }
                depth += 1;
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(start) = current_start.take()
                {
                    push_or_merge_block(&mut blocks, start..range.end);
                }
            }
            Event::Rule | Event::Html(_) | Event::DisplayMath(_) if depth == 0 => {
                push_or_merge_block(&mut blocks, range);
            }
            _ => {}
        }
    }

    if let Some(start) = current_start {
        push_or_merge_block(&mut blocks, start..src.len());
    }
    blocks
}

fn push_or_merge_block(blocks: &mut Vec<std::ops::Range<usize>>, range: std::ops::Range<usize>) {
    if range.start >= range.end {
        return;
    }
    if let Some(last) = blocks.last_mut()
        && range.start < last.end
    {
        last.end = last.end.max(range.end);
        return;
    }
    blocks.push(range);
}

fn strip_html_comments(input: &str) -> String {
    if !input.contains("<!--") {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(idx) = rest.find("<!--") {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + 4..];
        if let Some(end) = after.find("-->") {
            rest = &after[end + 3..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

type PrefixList = Vec<(StyledSpan, CopySpanKind)>;

struct BlockRenderer<'a> {
    width: usize,
    theme: &'a Theme,
    opts: &'a MarkdownOptions,
    hooks: &'a dyn MarkdownHooks,
    rows: Vec<StyledRow>,
    style_stack: Vec<Style>,
    link_url: Option<String>,
    link_label_buf: String,
    blockquote_depth: usize,
    list_stack: Vec<ListState>,
    inline_buf: Vec<WrapInputSpan>,
    in_code_block: bool,
    code_lang: Option<String>,
    code_buf: String,
    heading_level: Option<HeadingLevel>,
    table: Option<TableBuilder>,
    drop_leading_space: bool,
}

#[derive(Clone, Debug)]
struct ListState {
    ordered: bool,
    next_number: u64,
    item_started_row: bool,
    pending_task: Option<bool>,
}

#[derive(Clone, Debug)]
struct TableBuilder {
    alignments: Vec<Alignment>,
    in_head: bool,
    header: Vec<Vec<WrapInputSpan>>,
    rows: Vec<Vec<Vec<WrapInputSpan>>>,
    current_row: Vec<Vec<WrapInputSpan>>,
    current_cell: Vec<WrapInputSpan>,
    in_cell: bool,
}

fn render_block_markdown(
    src: &str,
    width: usize,
    theme: &Theme,
    opts: &MarkdownOptions,
    hooks: &dyn MarkdownHooks,
    add_trailing_spacer: bool,
) -> Vec<StyledRow> {
    let mut r = BlockRenderer {
        width,
        theme,
        opts,
        hooks,
        rows: Vec::new(),
        style_stack: vec![opts.base_style],
        link_url: None,
        link_label_buf: String::new(),
        blockquote_depth: 0,
        list_stack: Vec::new(),
        inline_buf: Vec::new(),
        in_code_block: false,
        code_lang: None,
        code_buf: String::new(),
        heading_level: None,
        table: None,
        drop_leading_space: false,
    };

    for event in Parser::new_ext(src, parser_options()) {
        r.handle_event(event);
    }
    r.flush_inline(RowBreakKind::BlockBoundary);

    if add_trailing_spacer && !r.rows.is_empty() {
        r.rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::BlockBoundary));
    }
    r.rows
}

impl<'a> BlockRenderer<'a> {
    fn current_style(&self) -> Style {
        let mut s = *self.style_stack.last().unwrap_or(&self.opts.base_style);
        if self.blockquote_depth > 0 {
            s = s.fg(self.theme.color(ThemeToken::MdQuote)).italic();
        }
        s
    }

    fn quote_prefix(&self) -> PrefixList {
        let mut p = Vec::new();
        let border_style = self.theme.fg(ThemeToken::MdQuoteBorder);
        let max_depth = if self.width >= 3 {
            self.blockquote_depth.min((self.width - 1) / 2)
        } else {
            0
        };
        for _ in 0..max_depth {
            p.push((StyledSpan::new("│ ", border_style), CopySpanKind::Decoration));
        }
        p
    }

    fn push_inline_span(&mut self, span: WrapInputSpan) {
        if let Some(table) = self.table.as_mut()
            && table.in_cell
        {
            table.current_cell.push(span);
            return;
        }
        self.inline_buf.push(span);
    }

    fn handle_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(tag) => self.end_tag(tag),
            Event::Text(text) => {
                if self.in_code_block {
                    self.code_buf.push_str(&text);
                    return;
                }
                let text_slice = if self.drop_leading_space {
                    self.drop_leading_space = false;
                    text.trim_start_matches([' ', '\t'])
                } else {
                    text.as_ref()
                };
                if text_slice.is_empty() {
                    return;
                }
                if self.link_url.is_some() {
                    self.link_label_buf.push_str(text_slice);
                }
                let style = self.current_style();
                let span = if let Some(url) = &self.link_url {
                    if self.opts.enable_osc8_links {
                        WrapInputSpan::link(text_slice, style, url.clone())
                    } else {
                        WrapInputSpan::content(text_slice, style)
                    }
                } else {
                    WrapInputSpan::content(text_slice, style)
                };
                self.push_inline_span(span);
            }
            Event::Code(code) => {
                let style = self.current_style().fg(self.theme.color(ThemeToken::MdCode));
                if self.link_url.is_some() {
                    self.link_label_buf.push_str(&code);
                }
                self.push_inline_span(WrapInputSpan::content(code.as_ref(), style));
            }
            Event::InlineMath(latex) => {
                let base = self.current_style();
                if let Some(spans) = self.hooks.render_inline_math(&latex, base, self.theme) {
                    for s in spans {
                        self.push_inline_span(WrapInputSpan {
                            span: s,
                            is_decoration: false,
                            source_offset: None,
                        });
                    }
                } else {
                    let style = base.fg(self.theme.color(ThemeToken::MdCode));
                    self.push_inline_span(WrapInputSpan::content(latex.as_ref(), style));
                }
            }
            Event::DisplayMath(latex) => {
                self.flush_inline(RowBreakKind::HardNewline);
                let block_p = self.display_block_prefix();
                let prefix_w: usize = block_p.iter().map(|(s, _)| s.display_width()).sum();
                let avail = self.width.saturating_sub(prefix_w).max(1);
                if let Some(mut custom_rows) = self.hooks.render_math_block(&latex, avail, self.theme) {
                    for row in &mut custom_rows {
                        row.prepend(&block_p);
                    }
                    self.rows.extend(custom_rows);
                } else {
                    let style = self.current_style().fg(self.theme.color(ThemeToken::MdCodeBlock));
                    let wrap_opts = WrapOptions {
                        first_prefix: block_p.clone(),
                        continuation_prefix: block_p,
                        final_break: RowBreakKind::BlockBoundary,
                        preserve_whitespace: true,
                    };
                    self.rows.extend(wrap_spans(
                        &[WrapInputSpan::content(latex.trim(), style)],
                        self.width,
                        &wrap_opts,
                    ));
                }
            }
            Event::SoftBreak => {
                if self.in_code_block {
                    self.code_buf.push('\n');
                } else {
                    let style = self.current_style();
                    self.push_inline_span(WrapInputSpan::content(" ", style));
                }
            }
            Event::HardBreak => {
                if self.in_code_block {
                    self.code_buf.push('\n');
                } else {
                    let style = self.current_style();
                    self.push_inline_span(WrapInputSpan::content("\n", style));
                }
            }
            Event::Rule => {
                self.flush_inline(RowBreakKind::BlockBoundary);
                let quote_p = self.quote_prefix();
                let rule_w = self.width.saturating_sub(quote_p.len() * 2).clamp(1, 80);
                let mut row = StyledRow::decoration(
                    vec![StyledSpan::new("─".repeat(rule_w), self.theme.fg(ThemeToken::MdHr))],
                    RowBreakKind::BlockBoundary,
                );
                row.prepend(&quote_p);
                self.rows.push(row);
            }
            Event::TaskListMarker(checked) => {
                if let Some(list) = self.list_stack.last_mut() {
                    list.pending_task = Some(checked);
                }
            }
            Event::Html(html) => {
                let stripped = strip_html_comments(&html);
                let text = stripped.trim();
                if !text.is_empty() {
                    let style = self.current_style();
                    self.push_inline_span(WrapInputSpan::content(text, style));
                }
            }
            Event::InlineHtml(html) => {
                let stripped = strip_html_comments(&html);
                if stripped.is_empty() {
                    let prev_ended_space = self
                        .inline_buf
                        .last()
                        .is_none_or(|s| s.span.text.ends_with([' ', '\t']));
                    self.drop_leading_space = prev_ended_space;
                } else {
                    self.drop_leading_space = false;
                    let style = self.current_style();
                    self.push_inline_span(WrapInputSpan::content(stripped, style));
                }
            }
            _ => {}
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { level, .. } => {
                self.flush_inline(RowBreakKind::BlockBoundary);
                self.heading_level = Some(level);
                let mut style = self.theme.fg(ThemeToken::MdHeading).bold();
                if level == HeadingLevel::H1 {
                    style = style.underline();
                }
                self.style_stack.push(style);
            }
            Tag::Paragraph => {}
            Tag::BlockQuote(_) => {
                self.flush_inline(RowBreakKind::BlockBoundary);
                self.blockquote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline(RowBreakKind::BlockBoundary);
                self.in_code_block = true;
                self.code_buf.clear();
                self.code_lang = match kind {
                    CodeBlockKind::Fenced(lang) => {
                        let first = lang.split_whitespace().next().unwrap_or("").to_string();
                        (!first.is_empty()).then_some(first)
                    }
                    CodeBlockKind::Indented => None,
                };
            }
            Tag::List(start_num) => {
                self.flush_inline(RowBreakKind::HardNewline);
                self.list_stack.push(ListState {
                    ordered: start_num.is_some(),
                    next_number: start_num.unwrap_or(1),
                    item_started_row: false,
                    pending_task: None,
                });
            }
            Tag::Item => {
                self.flush_inline(RowBreakKind::HardNewline);
                if let Some(list) = self.list_stack.last_mut() {
                    list.item_started_row = false;
                    list.pending_task = None;
                }
            }
            Tag::Emphasis => {
                let next = self.current_style().italic();
                self.style_stack.push(next);
            }
            Tag::Strong => {
                let next = self.current_style().bold();
                self.style_stack.push(next);
            }
            Tag::Strikethrough => {
                let next = self.current_style().strikethrough();
                self.style_stack.push(next);
            }
            Tag::Link { dest_url, .. } => {
                let clean_url = sanitize_osc8_url(&dest_url);
                self.link_url = Some(clean_url);
                self.link_label_buf.clear();
                let next = self.current_style().fg(self.theme.color(ThemeToken::MdLink)).underline();
                self.style_stack.push(next);
            }
            Tag::Table(alignments) => {
                self.flush_inline(RowBreakKind::BlockBoundary);
                self.table = Some(TableBuilder {
                    alignments,
                    in_head: false,
                    header: Vec::new(),
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    current_cell: Vec::new(),
                    in_cell: false,
                });
            }
            Tag::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.in_head = true;
                    t.current_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    t.current_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(t) = self.table.as_mut() {
                    t.current_cell.clear();
                    t.in_cell = true;
                }
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Heading(_) => {
                let level = self.heading_level.take();
                let style = self.style_stack.pop().unwrap_or(self.opts.base_style);
                let mut prefix = self.quote_prefix();
                let depth = match level {
                    Some(HeadingLevel::H3) => 3,
                    Some(HeadingLevel::H4) => 4,
                    Some(HeadingLevel::H5) => 5,
                    Some(HeadingLevel::H6) => 6,
                    _ => 0,
                };
                if depth >= 3 {
                    let hashes = format!("{} ", "#".repeat(depth));
                    prefix.push((
                        StyledSpan::new(hashes.clone(), style),
                        CopySpanKind::Literal(hashes),
                    ));
                }
                let spans = std::mem::take(&mut self.inline_buf);
                let opts = WrapOptions {
                    first_prefix: prefix.clone(),
                    continuation_prefix: self.quote_prefix(),
                    final_break: RowBreakKind::BlockBoundary,
                    preserve_whitespace: false,
                };
                self.rows.extend(wrap_spans(&spans, self.width, &opts));
            }
            TagEnd::Paragraph => {
                let break_kind = if self.list_stack.is_empty() {
                    RowBreakKind::BlockBoundary
                } else {
                    RowBreakKind::HardNewline
                };
                self.flush_inline(break_kind);
            }
            TagEnd::BlockQuote(_) => {
                self.flush_inline(RowBreakKind::BlockBoundary);
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                self.in_code_block = false;
                let lang = self.code_lang.take();
                let code = std::mem::take(&mut self.code_buf);
                let trimmed = code.strip_suffix('\n').unwrap_or(&code);
                self.emit_code_block(trimmed, lang.as_deref());
            }
            TagEnd::List(_) => {
                self.flush_inline(RowBreakKind::HardNewline);
                self.list_stack.pop();
            }
            TagEnd::Item => {
                self.flush_inline(RowBreakKind::HardNewline);
                if let Some(list) = self.list_stack.last_mut()
                    && list.ordered
                {
                    list.next_number = list.next_number.saturating_add(1);
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                if self.style_stack.len() > 1 {
                    self.style_stack.pop();
                }
            }
            TagEnd::Link => {
                if self.style_stack.len() > 1 {
                    self.style_stack.pop();
                }
                let url = self.link_url.take();
                let label = std::mem::take(&mut self.link_label_buf);
                if let Some(url) = url
                    && !self.opts.enable_osc8_links
                    && !url.is_empty()
                {
                    let cmp_url = url.strip_prefix("mailto:").unwrap_or(&url);
                    if label != url && label != cmp_url {
                        let url_style = self.theme.fg(ThemeToken::MdLinkUrl);
                        self.push_inline_span(WrapInputSpan::content(format!(" ({url})"), url_style));
                    }
                }
            }
            TagEnd::TableCell => {
                if let Some(t) = self.table.as_mut() {
                    t.in_cell = false;
                    let cell = std::mem::take(&mut t.current_cell);
                    t.current_row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = self.table.as_mut() {
                    t.header = std::mem::take(&mut t.current_row);
                    t.in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = self.table.as_mut() {
                    let row = std::mem::take(&mut t.current_row);
                    if t.in_head {
                        t.header = row;
                    } else {
                        t.rows.push(row);
                    }
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.emit_table(table);
                }
            }
            _ => {}
        }
    }

    fn flush_inline(&mut self, break_kind: RowBreakKind) {
        if self.inline_buf.is_empty() {
            return;
        }
        let spans = std::mem::take(&mut self.inline_buf);
        let (first_prefix, cont_prefix) = self.build_line_prefixes();
        let wrap_opts = WrapOptions {
            first_prefix,
            continuation_prefix: cont_prefix,
            final_break: break_kind,
            preserve_whitespace: false,
        };
        self.rows.extend(wrap_spans(&spans, self.width, &wrap_opts));
    }

    fn display_block_prefix(&self) -> PrefixList {
        let mut p = self.quote_prefix();
        if let Some(list) = self.list_stack.last() {
            let depth = self.list_stack.len().saturating_sub(1);
            if depth > 0 {
                p.push((StyledSpan::new("    ".repeat(depth), Style::new()), CopySpanKind::Decoration));
            }
            let marker_w = if list.ordered {
                display_width(&format!("{}. ", list.next_number))
            } else {
                2
            };
            p.push((StyledSpan::new(" ".repeat(marker_w), Style::new()), CopySpanKind::Decoration));
        }
        p
    }

    fn build_line_prefixes(&mut self) -> (PrefixList, PrefixList) {
        let mut first = self.quote_prefix();
        let mut cont = self.quote_prefix();

        let depth = self.list_stack.len().saturating_sub(1);
        if let Some(list) = self.list_stack.last_mut() {
            if depth > 0 {
                let indent = "    ".repeat(depth);
                first.push((StyledSpan::new(indent.clone(), Style::new()), CopySpanKind::Decoration));
                cont.push((StyledSpan::new(indent, Style::new()), CopySpanKind::Decoration));
            }
            let bullet = if list.ordered {
                format!("{}. ", list.next_number)
            } else {
                "- ".to_string()
            };
            let task = match list.pending_task.take() {
                Some(true) => "[x] ",
                Some(false) => "[ ] ",
                None => "",
            };
            let marker = format!("{bullet}{task}");
            let pad = " ".repeat(display_width(&marker));
            if !list.item_started_row {
                first.push((
                    StyledSpan::new(marker.clone(), self.theme.fg(ThemeToken::MdListBullet)),
                    CopySpanKind::Literal(marker),
                ));
                list.item_started_row = true;
            } else {
                first.push((StyledSpan::new(pad.clone(), Style::new()), CopySpanKind::Decoration));
            }
            cont.push((StyledSpan::new(pad, Style::new()), CopySpanKind::Decoration));
        }

        (first, cont)
    }

    fn emit_code_block(&mut self, code: &str, lang: Option<&str>) {
        let quote_p = self.quote_prefix();
        let avail = self.width.saturating_sub(quote_p.len() * 2).max(1);

        if lang.is_some_and(|l| l.eq_ignore_ascii_case("mermaid"))
            && let Some(mut mermaid_rows) = self.hooks.render_mermaid_block(code, avail, self.theme)
        {
            for row in &mut mermaid_rows {
                row.prepend(&quote_p);
            }
            self.rows.extend(mermaid_rows);
            return;
        }

        let border_style = self.theme.fg(ThemeToken::MdCodeBlockBorder);
        let fence_open = format!("```{}", lang.unwrap_or(""));
        let mut open_row = StyledRow::decoration(
            vec![StyledSpan::new(fence_open, border_style)],
            RowBreakKind::HardNewline,
        );
        open_row.prepend(&quote_p);
        self.rows.push(open_row);

        let base_code_style = self.theme.fg(ThemeToken::MdCodeBlock);
        let highlighted = highlight_code(code, lang, self.theme, base_code_style);

        let mut code_prefix = quote_p.clone();
        if !self.opts.code_block_indent.is_empty() {
            code_prefix.push((
                StyledSpan::new(self.opts.code_block_indent.clone(), Style::new()),
                CopySpanKind::Decoration,
            ));
        }
        let wrap_opts = WrapOptions {
            first_prefix: code_prefix.clone(),
            continuation_prefix: code_prefix,
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: true,
        };

        if highlighted.is_empty() {
            let mut empty = StyledRow::empty_logical(RowBreakKind::HardNewline);
            empty.prepend(&wrap_opts.first_prefix);
            self.rows.push(empty);
        } else {
            for line_spans in highlighted {
                let inputs: Vec<WrapInputSpan> = line_spans
                    .into_iter()
                    .map(|span| WrapInputSpan {
                        span,
                        is_decoration: false,
                        source_offset: None,
                    })
                    .collect();
                self.rows.extend(wrap_spans(&inputs, self.width, &wrap_opts));
            }
        }

        let mut close_row = StyledRow::decoration(
            vec![StyledSpan::new("```", border_style)],
            RowBreakKind::BlockBoundary,
        );
        close_row.prepend(&quote_p);
        self.rows.push(close_row);
    }

    fn emit_table(&mut self, table: TableBuilder) {
        let num_cols = table.header.len();
        if num_cols == 0 {
            return;
        }
        let quote_p = self.quote_prefix();
        let avail_width = self.width.saturating_sub(quote_p.len() * 2);
        let border_overhead = 3 * num_cols + 1;
        if avail_width < border_overhead + num_cols {
            self.emit_narrow_table_fallback(&table, &quote_p);
            return;
        }
        let available_for_cells = avail_width - border_overhead;

        let mut natural = vec![1usize; num_cols];
        let mut min_word = vec![1usize; num_cols];
        for row in std::iter::once(&table.header).chain(table.rows.iter()) {
            for (col, cell) in row.iter().take(num_cols).enumerate() {
                let plain = cell_plain_text(cell);
                natural[col] = natural[col].max(display_width(&plain));
                min_word[col] = min_word[col].max(longest_word_width(&plain, MAX_UNBROKEN_WORD_WIDTH));
            }
        }

        let col_widths = compute_table_column_widths(&natural, &min_word, available_for_cells);
        let border_style = self.theme.fg(ThemeToken::BorderMuted);

        let make_border = |left: &str, mid: &str, right: &str, brk: RowBreakKind| {
            let segs: Vec<String> = col_widths.iter().map(|&w| "─".repeat(w)).collect();
            let line = format!("{left}{}{right}", segs.join(mid));
            let mut row = StyledRow::decoration(vec![StyledSpan::new(line, border_style)], brk);
            row.prepend(&quote_p);
            row
        };

        self.rows.push(make_border("┌─", "─┬─", "─┐", RowBreakKind::HardNewline));

        let bold_header: Vec<Vec<WrapInputSpan>> = table
            .header
            .iter()
            .map(|cell| {
                cell.iter()
                    .map(|s| {
                        let mut c = s.clone();
                        c.span.style = c.span.style.bold();
                        c
                    })
                    .collect()
            })
            .collect();
        self.emit_table_row(&bold_header, &col_widths, &table.alignments, true, border_style, &quote_p);

        self.rows.push(make_border("├─", "─┼─", "─┤", RowBreakKind::HardNewline));

        for (idx, row) in table.rows.iter().enumerate() {
            self.emit_table_row(row, &col_widths, &table.alignments, false, border_style, &quote_p);
            if idx + 1 < table.rows.len() {
                self.rows.push(make_border("├─", "─┼─", "─┤", RowBreakKind::HardNewline));
            }
        }

        self.rows.push(make_border("└─", "─┴─", "─┘", RowBreakKind::BlockBoundary));
    }

    fn emit_table_row(
        &mut self,
        cells: &[Vec<WrapInputSpan>],
        col_widths: &[usize],
        alignments: &[Alignment],
        is_header: bool,
        border_style: Style,
        quote_p: &[(StyledSpan, CopySpanKind)],
    ) {
        let wrapped_cols: Vec<Vec<StyledRow>> = col_widths
            .iter()
            .enumerate()
            .map(|(col, &w)| {
                let cell_spans = cells.get(col).map(Vec::as_slice).unwrap_or(&[]);
                if cell_spans.is_empty() {
                    vec![StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline)]
                } else {
                    wrap_spans(cell_spans, w, &WrapOptions::default())
                }
            })
            .collect();

        let row_height = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1);

        for line_idx in 0..row_height {
            let mut out_cells: Vec<StyledSpan> = Vec::new();
            let mut out_copy: Vec<CopySpan> = Vec::new();
            let mut cursor_col = 0usize;

            let push_dec = |out_cells: &mut Vec<StyledSpan>,
                            out_copy: &mut Vec<CopySpan>,
                            cursor_col: &mut usize,
                            text: &str,
                            style: Style| {
                let w = display_width(text);
                if w == 0 {
                    return;
                }
                out_cells.push(StyledSpan::new(text, style));
                out_copy.push(CopySpan {
                    col_start: *cursor_col,
                    col_end: *cursor_col + w,
                    kind: CopySpanKind::Decoration,
                });
                *cursor_col += w;
            };

            push_dec(&mut out_cells, &mut out_copy, &mut cursor_col, "│ ", border_style);

            for (col_idx, col_lines) in wrapped_cols.iter().enumerate() {
                if col_idx > 0 {
                    let sep_w = display_width(" │ ");
                    out_cells.push(StyledSpan::new(" │ ", border_style));
                    out_copy.push(CopySpan {
                        col_start: cursor_col,
                        col_end: cursor_col + sep_w,
                        kind: CopySpanKind::Separator("\t".to_string()),
                    });
                    cursor_col += sep_w;
                }
                let col_w = col_widths[col_idx];
                let align = alignments.get(col_idx).copied().unwrap_or(Alignment::None);
                let sub = col_lines.get(line_idx);
                let content_w = sub.map_or(0, StyledRow::display_width);
                let pad_total = col_w.saturating_sub(content_w);
                let (left_pad, right_pad) = match align {
                    Alignment::Right => (pad_total, 0),
                    Alignment::Center => (pad_total / 2, pad_total - pad_total / 2),
                    Alignment::Left | Alignment::None => (0, pad_total),
                };

                if left_pad > 0 {
                    let spaces = " ".repeat(left_pad);
                    push_dec(&mut out_cells, &mut out_copy, &mut cursor_col, &spaces, Style::new());
                }
                if let Some(sub_row) = sub {
                    for s in &sub_row.cells {
                        out_cells.push(s.clone());
                    }
                    for cs in &sub_row.copy_spans {
                        out_copy.push(CopySpan {
                            col_start: cursor_col + cs.col_start,
                            col_end: cursor_col + cs.col_end,
                            kind: cs.kind.clone(),
                        });
                    }
                    cursor_col += content_w;
                }
                if right_pad > 0 {
                    let spaces = " ".repeat(right_pad);
                    push_dec(&mut out_cells, &mut out_copy, &mut cursor_col, &spaces, Style::new());
                }
            }

            push_dec(&mut out_cells, &mut out_copy, &mut cursor_col, " │", border_style);

            let cell_bridges = wrapped_cols
                .iter()
                .map(|col_lines| {
                    col_lines.get(line_idx).map_or_else(String::new, |r| match r.line_break {
                        RowBreakKind::SoftWrap => r.soft_wrap_bridge.clone(),
                        RowBreakKind::HardNewline | RowBreakKind::BlockBoundary => " ".to_string(),
                    })
                })
                .collect();
            let header_delimiters = if is_header && line_idx == 0 {
                (0..col_widths.len())
                    .map(|col| match alignments.get(col).copied().unwrap_or(Alignment::None) {
                        Alignment::Left => ":---",
                        Alignment::Center => ":---:",
                        Alignment::Right => "---:",
                        Alignment::None => "---",
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let mut row = StyledRow {
                cells: out_cells,
                copy_spans: out_copy,
                line_break: RowBreakKind::HardNewline,
                soft_wrap_bridge: String::new(),
                table_row: Some(Box::new(TableRowCopyMeta {
                    is_continuation: line_idx > 0,
                    header_delimiters,
                    cell_bridges,
                })),
            };
            row.prepend(quote_p);
            self.rows.push(row);
        }
    }

    fn emit_narrow_table_fallback(
        &mut self,
        table: &TableBuilder,
        quote_p: &[(StyledSpan, CopySpanKind)],
    ) {
        let wrap_opts = WrapOptions {
            first_prefix: quote_p.to_vec(),
            continuation_prefix: quote_p.to_vec(),
            final_break: RowBreakKind::HardNewline,
            preserve_whitespace: false,
        };
        for row in std::iter::once(&table.header).chain(table.rows.iter()) {
            let line = row.iter().map(|c| cell_plain_text(c)).collect::<Vec<_>>().join(" | ");
            self.rows.extend(wrap_spans(
                &[WrapInputSpan::content(line, self.opts.base_style)],
                self.width,
                &wrap_opts,
            ));
        }
    }
}

fn cell_plain_text(cell: &[WrapInputSpan]) -> String {
    let mut s = String::new();
    for item in cell {
        s.push_str(&item.span.text);
    }
    s
}

fn longest_word_width(text: &str, cap: usize) -> usize {
    let longest = text
        .split_whitespace()
        .map(display_width)
        .max()
        .unwrap_or(1);
    longest.min(cap).max(1)
}

fn compute_table_column_widths(
    natural: &[usize],
    min_word: &[usize],
    available_for_cells: usize,
) -> Vec<usize> {
    let num_cols = natural.len();
    let mut min_cols = min_word.to_vec();
    let mut min_sum: usize = min_cols.iter().sum();

    if min_sum > available_for_cells {
        min_cols = vec![1; num_cols];
        let remaining = available_for_cells.saturating_sub(num_cols);
        if remaining > 0 {
            let total_weight: usize = min_word.iter().map(|&w| w.saturating_sub(1)).sum();
            let mut allocated = 0usize;
            for i in 0..num_cols {
                let weight = min_word[i].saturating_sub(1);
                let grow = (weight * remaining).checked_div(total_weight).unwrap_or(0);
                min_cols[i] += grow;
                allocated += grow;
            }
            let mut leftover = remaining.saturating_sub(allocated);
            for col in &mut min_cols {
                if leftover == 0 {
                    break;
                }
                *col += 1;
                leftover -= 1;
            }
        }
        min_sum = min_cols.iter().sum();
    }

    let natural_sum: usize = natural.iter().sum();
    if natural_sum <= available_for_cells {
        return natural
            .iter()
            .zip(min_cols.iter())
            .map(|(&n, &m)| n.max(m))
            .collect();
    }

    let total_grow_potential: usize = natural
        .iter()
        .zip(min_cols.iter())
        .map(|(&n, &m)| n.saturating_sub(m))
        .sum();
    let extra = available_for_cells.saturating_sub(min_sum);

    let mut widths: Vec<usize> = (0..num_cols)
        .map(|i| {
            let delta = natural[i].saturating_sub(min_cols[i]);
            let grow = (delta * extra).checked_div(total_grow_potential).unwrap_or(0);
            min_cols[i] + grow
        })
        .collect();

    let allocated: usize = widths.iter().sum();
    let mut remaining = available_for_cells.saturating_sub(allocated);
    while remaining > 0 {
        let mut grew = false;
        for i in 0..num_cols {
            if remaining == 0 {
                break;
            }
            if widths[i] < natural[i] {
                widths[i] += 1;
                remaining -= 1;
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }

    widths
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::{SelectionExtractor, SelectionRange};

    #[test]
    fn streaming_stable_prefix_caches_completed_blocks_without_rerendering() {
        let theme = Theme::metis_default();
        let hooks = NoopMarkdownHooks;
        let mut md = StreamingMarkdown::default();

        let step1 = "First stable paragraph.\n\nSecond streaming";
        let rows1 = md.render(step1, 60, &theme, &hooks, false);
        assert!(!rows1.is_empty());
        assert_eq!(md.stable_block_count(), 1);
        assert_eq!(md.cache_hits(), 0);
        let renders_after_1 = md.block_renders();

        let step2 = "First stable paragraph.\n\nSecond streaming paragraph grows.";
        let _rows2 = md.render(step2, 60, &theme, &hooks, false);
        assert_eq!(md.stable_block_count(), 1);
        assert_eq!(md.cache_hits(), 1);
        assert_eq!(md.block_renders(), renders_after_1 + 1);

        let step3 = "First stable paragraph.\n\nSecond streaming paragraph grows.\n\nThird block";
        let _rows3 = md.render(step3, 60, &theme, &hooks, false);
        assert_eq!(md.stable_block_count(), 2);
        assert!(md.cache_hits() >= 2);
    }

    #[test]
    fn table_holdback_scanner_holds_pending_header_and_confirmed_table_but_ignores_code_fences() {
        let mut scanner = TableHoldbackScanner::new();

        let in_code = "```rust\n| a | b |\n| --- | --- |\n```\n";
        scanner.scan(in_code, 0);
        assert_eq!(scanner.state(), TableHoldbackState::None);

        scanner.reset();
        let pending = "Intro line.\n\n| Name | Value |\n";
        scanner.scan(pending, 0);
        assert!(matches!(scanner.state(), TableHoldbackState::PendingHeader { .. }));
        assert!(!scanner.allows_prose_preview());

        let confirmed = "Intro line.\n\n| Name | Value |\n| --- | --- |\n| foo | bar |\n";
        scanner.scan(confirmed, 0);
        assert_eq!(
            scanner.state(),
            TableHoldbackState::Confirmed {
                table_start: "Intro line.\n\n".len()
            }
        );

        let theme = Theme::metis_default();
        let mut md = StreamingMarkdown::default();
        let rows = md.render(confirmed, 50, &theme, &NoopMarkdownHooks, false);
        assert_eq!(md.stable_block_count(), 1);
        assert!(rows.iter().any(|r| r.plain_text().contains('┌')));
    }

    #[test]
    fn partial_closing_fence_is_trimmed_while_streaming() {
        let partial = "```rust\nfn main() {}\n``";
        assert_eq!(trim_partial_closing_fence(partial), "```rust\nfn main() {}");

        let complete = "```rust\nfn main() {}\n```";
        assert_eq!(trim_partial_closing_fence(complete), complete);

        let theme = Theme::metis_default();
        let mut md = StreamingMarkdown::default();
        let rows = md.render(partial, 60, &theme, &NoopMarkdownHooks, false);
        assert!(rows.iter().all(|r| !r.plain_text().contains("  ``")));
    }

    #[test]
    fn gfm_table_wraps_cells_proportionally_and_copies_as_markdown_table() {
        let theme = Theme::metis_default();
        let src = "| Column | Description |\n| :--- | ---: |\n| alpha | a fairly long description that wraps |\n";
        let rows = render_markdown(src, 36, &theme, &MarkdownOptions::default(), &NoopMarkdownHooks);

        assert!(rows.iter().all(|r| r.display_width() <= 36));
        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 0, 36)), None);
        let header_copy = SelectionExtractor::extract(&rows, SelectionRange::new(1, 0, 1, 36))
            .expect("header row has copyable text");
        assert_eq!(header_copy, "| Column | Description |");

        let full_copy = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 36))
            .expect("full table has copyable markdown");
        assert_eq!(
            full_copy,
            "| Column | Description |\n| :--- | ---: |\n| alpha | a fairly long description that wraps |"
        );

        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(1, 0, 1, 9)).as_deref(),
            Some("Column")
        );
        let div_col = rows[1].plain_text().find(" │ ").map(|b| display_width(&rows[1].plain_text()[..b])).unwrap();
        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(1, div_col, 1, div_col + 3)),
            None
        );
    }

    #[test]
    fn gfm_table_copy_rejoins_wrapped_cjk_and_escapes_pipes_with_surrounding_prose() {
        let theme = Theme::metis_default();
        let src = concat!(
            "三个出口的现状\n\n",
            "| 出口 | 渲染位置 | 现状 |\n",
            "| --- | --- | --- |\n",
            "| footer 摘要行 │ prune: ON · 12k->8k (-33%) | 输入框下方 footer（chrome.rs:864 起） | 仍在，条件 `a \\|\\| b` |\n",
            "| ui.notify toast | dock 顶部 | boot 横幅改成 4 秒、每会话一次 |\n\n",
            "后续说明\n",
        );
        let rows = render_markdown(src, 64, &theme, &MarkdownOptions::default(), &NoopMarkdownHooks);
        let copied = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 64))
            .expect("document copyable");
        assert_eq!(
            copied,
            concat!(
                "三个出口的现状\n",
                "| 出口 | 渲染位置 | 现状 |\n",
                "| --- | --- | --- |\n",
                "| footer 摘要行 │ prune: ON · 12k->8k (-33%) | 输入框下方 footer（chrome.rs:864 起） | 仍在，条件 a \\|\\| b |\n",
                "| ui.notify toast | dock 顶部 | boot 横幅改成 4 秒、每会话一次 |\n",
                "后续说明",
            )
        );
    }

    #[test]
    fn html_comments_inside_code_blocks_and_inline_code_are_preserved() {
        let theme = Theme::metis_default();
        let src = concat!(
            "Inline `<!-- kept -->` and text a <!-- dropped --> b.\n\n",
            "```html\n<!-- block comment -->\n<!-- unclosed\n<div>ok</div>\n```\n\n",
            "After code block.\n",
        );
        let rows = render_markdown(src, 80, &theme, &MarkdownOptions::default(), &NoopMarkdownHooks);
        let all: String = rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");

        assert!(all.contains("<!-- kept -->"), "inline code comment was stripped: {all}");
        assert!(all.contains("a b."), "adjacent space after stripped inline comment not collapsed: {all}");
        assert!(!all.contains("dropped"), "real inline HTML comment leaked: {all}");
        assert!(all.contains("<!-- block comment -->"), "fenced HTML comment was stripped: {all}");
        assert!(all.contains("<!-- unclosed"), "unclosed comment in code block was stripped: {all}");
        assert!(all.contains("After code block."), "unclosed comment in code truncated document: {all}");
    }

    #[test]
    fn table_holdback_scanner_handles_mid_line_streaming_chunks_and_split_fences() {
        let mut scanner = TableHoldbackScanner::new();
        let prefix = "Intro\n\n";

        scanner.scan("Intro\n\n| A | B |\n| ---", 0);
        assert_eq!(
            scanner.state(),
            TableHoldbackState::PendingHeader {
                header_start: prefix.len()
            }
        );

        scanner.scan("Intro\n\n| A | B |\n| --- | --- |\n", 0);
        assert_eq!(
            scanner.state(),
            TableHoldbackState::Confirmed {
                table_start: prefix.len()
            }
        );

        scanner.reset();
        scanner.scan("``", 0);
        scanner.scan("```rust\n| a | b |\n| --- | --- |\n", 0);
        assert_eq!(scanner.state(), TableHoldbackState::None);
    }

    #[test]
    fn streaming_cache_invalidates_when_theme_colors_change_with_same_name() {
        use crate::theme::{Color, ColorCapability};
        let tc_theme = Theme::metis_default();
        let c256_theme = tc_theme.downgrade(ColorCapability::Ansi256);
        assert_eq!(tc_theme.name, c256_theme.name);

        let mut md = StreamingMarkdown::default();
        let src = "# Heading\n\nBody text";
        let rows_tc = md.render(src, 60, &tc_theme, &NoopMarkdownHooks, true);
        let rows_256 = md.render(src, 60, &c256_theme, &NoopMarkdownHooks, true);

        assert!(matches!(rows_tc[0].cells[0].style.fg, Color::Rgb(_, _, _)));
        assert!(matches!(rows_256[0].cells[0].style.fg, Color::Indexed256(_)));
    }

    #[test]
    fn code_block_copy_excludes_fences_and_margins_while_preserving_indent() {
        let theme = Theme::metis_default();
        let src = "```rust\nfn main() {\n    let x = 1;\n}\n```\n";
        let rows = render_markdown(src, 60, &theme, &MarkdownOptions::default(), &NoopMarkdownHooks);
        assert_eq!(SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 0, 20)), None);
        let copied = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 60));
        assert_eq!(copied.as_deref(), Some("fn main() {\n    let x = 1;\n}"));
    }

    #[test]
    fn pluggable_math_and_mermaid_hooks_override_default_rendering() {
        struct FakeVisualHooks;
        impl MarkdownHooks for FakeVisualHooks {
            fn render_math_block(&self, latex: &str, _w: usize, _t: &Theme) -> Option<Vec<StyledRow>> {
                Some(vec![StyledRow::from_parts(
                    vec![(
                        StyledSpan::new(format!("[MATH:{latex}]"), Style::new().bold()),
                        CopySpanKind::Literal(latex.to_string()),
                    )],
                    RowBreakKind::BlockBoundary,
                )])
            }
            fn render_inline_math(&self, latex: &str, base: Style, _t: &Theme) -> Option<Vec<StyledSpan>> {
                Some(vec![StyledSpan::new(format!("⟨{latex}⟩"), base.italic())])
            }
            fn render_mermaid_block(&self, source: &str, _w: usize, _t: &Theme) -> Option<Vec<StyledRow>> {
                Some(vec![StyledRow::from_parts(
                    vec![(
                        StyledSpan::new("[MERMAID-BOX]", Style::new()),
                        CopySpanKind::Literal(source.to_string()),
                    )],
                    RowBreakKind::BlockBoundary,
                )])
            }
        }

        let theme = Theme::metis_default();
        let src = "Inline $x^2$ here.\n\n$$\n\\frac{1}{2}\n$$\n\n```mermaid\ngraph TD; A-->B;\n```\n";
        let rows = render_markdown(src, 60, &theme, &MarkdownOptions::default(), &FakeVisualHooks);
        let all_text: String = rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
        assert!(all_text.contains("⟨x^2⟩"), "inline math hook missing: {all_text}");
        assert!(all_text.contains("[MATH:"), "block math hook missing: {all_text}");
        assert!(all_text.contains("[MERMAID-BOX]"), "mermaid hook missing: {all_text}");
    }

    #[test]
    fn blockquotes_lists_comments_links_and_escape_sanitization_end_to_end() {
        let theme = Theme::metis_default();
        let src = concat!(
            "> Quoted \x1b[31mred\x1b[0m text\n\n",
            "- [x] Done <!-- hidden comment --> item\n",
            "- [ ] Next [site](https://example.com/\x07\x1b]52;c;evil\x07ok)\n",
        );
        let rows = render_markdown(src, 60, &theme, &MarkdownOptions::default(), &NoopMarkdownHooks);
        let joined: String = rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");

        assert!(!joined.contains('\x1b'));
        assert!(!joined.contains("hidden comment"));
        assert!(joined.contains("│ Quoted red text"));
        assert!(joined.contains("- [x] Done"));
        assert!(joined.contains("- [ ] Next site"));

        let link_span = rows
            .iter()
            .flat_map(|r| r.cells.iter())
            .find(|s| s.hyperlink.is_some())
            .expect("link span present");
        assert_eq!(link_span.hyperlink.as_deref(), Some("https://example.com/ok"));

        assert_eq!(
            SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 0, 60)).as_deref(),
            Some("Quoted red text")
        );

        let no_osc8 = MarkdownOptions {
            enable_osc8_links: false,
            ..Default::default()
        };
        let fb_rows = render_markdown("[docs](https://example.com)", 60, &theme, &no_osc8, &NoopMarkdownHooks);
        assert_eq!(fb_rows[0].plain_text(), "docs (https://example.com)");
    }

    #[test]
    fn incremental_streaming_matches_fresh_render_at_every_prefix() {
        let theme = Theme::metis_default();
        let hooks = NoopMarkdownHooks;

        let corpus = concat!(
            "# Title\r\n\r\n",
            "Intro paragraph with `inline`, **bold**, *em*, and [ref-link][r1].\n\n",
            "> Outer quote\n> > Inner quote\n> > - nested quoted item\n\n",
            "1. First ordered\n   - Nested bullet\n   - [x] Task done\n2. Second ordered\n\n",
            "| Col A | Col B |\n| :--- | ---: |\n| alpha | beta |\n| gamma | delta |\n\n",
            "```rust\nfn main() {\n    let s = \"```\";\n    println!(\"{s}\");\n}\n```\n\n",
            "Inline math $x^2 + y^2 = z^2$ and display:\n\n",
            "$$\n\\frac{a}{b}\n$$\n\n",
            "Final para with \x1b[31mescape\x1b[0m and CJK 你好世界.\n\n",
            "[r1]: https://example.com/ref\n",
        );

        let mut md = StreamingMarkdown::default();
        let boundaries: Vec<usize> = corpus.char_indices().map(|(i, c)| i + c.len_utf8()).collect();

        for &end in &boundaries {
            let prefix = &corpus[..end];
            let inc_rows = md.render(prefix, 48, &theme, &hooks, false);
            let mut fresh = StreamingMarkdown::default();
            let fresh_rows = fresh.render(prefix, 48, &theme, &hooks, false);
            assert_eq!(inc_rows, fresh_rows, "mismatch at streaming prefix len={end}");
        }

        let inc_final = md.render(corpus, 48, &theme, &hooks, true);
        let mut fresh_final_md = StreamingMarkdown::default();
        let fresh_final = fresh_final_md.render(corpus, 48, &theme, &hooks, true);
        assert_eq!(inc_final, fresh_final, "mismatch at final render");
        assert_eq!(
            Arc::from(inc_final.clone()),
            md.render_arc(corpus, 48, &theme, &hooks, true)
        );

        let no_ref_corpus = concat!(
            "# Heading 1\n\n",
            "Paragraph with [inline](https://example.com) and **bold**.\n\n",
            "> Blockquote\n> > Nested quote\n\n",
            "- Bullet 1\n  - Nested 1a\n  - [x] Done\n- Bullet 2\n\n",
            "| A | B |\n| - | - |\n| 1 | 2 |\n\n",
            "```rs\nlet x = 42;\n```\n\n",
            "End paragraph.",
        );
        let mut inc_md = StreamingMarkdown::default();
        let nr_bounds: Vec<usize> = no_ref_corpus
            .char_indices()
            .map(|(i, c)| i + c.len_utf8())
            .collect();
        for &end in &nr_bounds {
            let prefix = &no_ref_corpus[..end];
            let inc_rows = inc_md.render(prefix, 48, &theme, &hooks, false);
            let mut fresh = StreamingMarkdown::default();
            assert_eq!(inc_rows, fresh.render(prefix, 48, &theme, &hooks, false));
        }
        assert!(inc_md.committed_block_count >= 5);
        assert_eq!(
            inc_md.render(no_ref_corpus, 48, &theme, &hooks, true),
            StreamingMarkdown::default().render(no_ref_corpus, 48, &theme, &hooks, true)
        );
    }

    #[test]
    fn incremental_streaming_handles_non_append_edits_and_width_changes() {
        let theme = Theme::metis_default();
        let hooks = NoopMarkdownHooks;
        let mut md = StreamingMarkdown::default();

        let doc1 = "Block A.\n\nBlock B.\n\nBlock C.";
        let _ = md.render(doc1, 50, &theme, &hooks, false);

        let doc_edited = "Block A edited.\n\nBlock B.\n\nBlock C.";
        let r_edited = md.render(doc_edited, 50, &theme, &hooks, false);
        let mut fresh = StreamingMarkdown::default();
        assert_eq!(r_edited, fresh.render(doc_edited, 50, &theme, &hooks, false));

        let r_narrow = md.render(doc_edited, 20, &theme, &hooks, true);
        let mut fresh_narrow = StreamingMarkdown::default();
        assert_eq!(r_narrow, fresh_narrow.render(doc_edited, 20, &theme, &hooks, true));
    }

    #[test]
    fn incremental_streaming_preserves_non_blank_continuations_and_link_defs() {
        let theme = Theme::metis_default();
        let hooks = NoopMarkdownHooks;
        let cases = [
            "> a\n--",
            "- a\n\n  b\n---- c",
            "- [r]: https://a.b\n---- [",
            "foo\n---",
            "[foo\nbar]: https://example.com\n\n[foo\nbar]",
            "See [foo\nbar].\n\nMiddle block.\n\n[foo\nbar]: https://example.com\n",
        ];

        for doc in cases {
            let mut inc = StreamingMarkdown::default();
            for (i, ch) in doc.char_indices() {
                let end = i + ch.len_utf8();
                let prefix = &doc[..end];
                let inc_rows = inc.render(prefix, 48, &theme, &hooks, false);
                let fresh_rows = StreamingMarkdown::default().render(prefix, 48, &theme, &hooks, false);
                assert_eq!(inc_rows, fresh_rows, "mismatch for {doc:?} at len={end}");
            }
            let inc_final = inc.render(doc, 48, &theme, &hooks, true);
            let fresh_final = StreamingMarkdown::default().render(doc, 48, &theme, &hooks, true);
            assert_eq!(inc_final, fresh_final, "final mismatch for {doc:?}");
        }
    }
}
