use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::Duration;

use metis_tui_render::{
    CellBuffer, Color, ColorCapability, Rect, RowBreakKind, SanitizeMode, Style, StyledRow,
    StyledSpan, Theme, ThemeToken, clip_styled_spans, display_width, sanitize_untrusted,
    truncate_to_width,
};

use crate::input::{MouseEvent, MouseKind};
use crate::ui::{
    HitTarget, hit_test, paint_rows_clamped, shorten_home, write_duration_ms, write_pct,
    write_tokens_compact,
};

pub const WORKING_TICK_INTERVAL: Duration = Duration::from_millis(32);
pub const INTERRUPT_HINT: &str = "esc to interrupt";
pub const METIS_GOAL_STATUS_ID: &str = "metis-goal";
pub const METIS_CONDENSE_STATUS_ID: &str = "metis-condense";

const SHIMMER_TRAIL: f64 = 5.0;
const SHIMMER_CELLS_PER_FRAME: f64 = 0.25;
const SHIMMER_PAUSE_FRAMES: usize = 16;
const BULLET_STEP_FRAMES: usize = 2;

const SHIMMER_RAMP: [(u8, u8, u8); 8] = [
    (205, 228, 255),
    (178, 210, 254),
    (152, 192, 252),
    (137, 180, 250),
    (112, 156, 240),
    (88, 127, 217),
    (67, 99, 183),
    (50, 74, 142),
];

const BULLET_SHADES: [(u8, u8, u8); 4] = [
    (124, 130, 150),
    (137, 180, 250),
    (180, 190, 254),
    (137, 180, 250),
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ActivityPhase {
    #[default]
    Working,
    Writing,
    WaitingForInput,
}

impl ActivityPhase {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Working => "Working",
            Self::Writing => "Writing",
            Self::WaitingForInput => "Waiting for input",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkingSnapshot {
    pub active: bool,
    pub phase: ActivityPhase,
    pub elapsed_ms: u64,
    pub thinking_ms: u64,
    pub thinking_open: bool,
    pub active_tool_first: Option<String>,
    pub active_tool_count: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub tokens_per_sec: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkingShow {
    pub elapsed: bool,
    pub thought: bool,
    pub tool: bool,
    pub tokens: bool,
    pub speed: bool,
}

impl Default for WorkingShow {
    fn default() -> Self {
        Self {
            elapsed: true,
            thought: true,
            tool: true,
            tokens: true,
            speed: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShimmerPhase {
    pub bullet_step: usize,
    pub head: f64,
}

/// Compute comet head position (`-1.0 ..= word_len + SHIMMER_TRAIL`) and bullet pulse index.
pub fn shimmer_phase(frame: usize, word_len: usize) -> ShimmerPhase {
    let travel = (word_len as f64) + SHIMMER_TRAIL + 1.0;
    let sweep = (travel / SHIMMER_CELLS_PER_FRAME).ceil() as usize;
    let cycle = (sweep + SHIMMER_PAUSE_FRAMES).max(1);
    let f = frame % cycle;
    const BULLET_STEPS: [usize; 4] = [0, 1, 2, 1];
    let bullet_step = BULLET_STEPS[(f / BULLET_STEP_FRAMES) % 4];
    let head = ((f as f64) * SHIMMER_CELLS_PER_FRAME).min(travel) - 1.0;
    ShimmerPhase { bullet_step, head }
}

/// Interpolated RGB color for a character `dist` cells behind the comet head (`0.0` = head).
pub fn shimmer_cell_color(dist: f64) -> Option<Color> {
    if !(0.0..SHIMMER_TRAIL).contains(&dist) {
        return None;
    }
    let t = dist / SHIMMER_TRAIL;
    let pos = t * ((SHIMMER_RAMP.len() - 1) as f64);
    let i = (pos.floor() as usize).min(SHIMMER_RAMP.len() - 1);
    let frac = pos - (i as f64);
    let a = SHIMMER_RAMP[i];
    let b = SHIMMER_RAMP[(i + 1).min(SHIMMER_RAMP.len() - 1)];
    let lerp = |u: u8, v: u8| -> u8 { ((f64::from(u) + (f64::from(v) - f64::from(u)) * frac).round()) as u8 };
    Some(Color::Rgb(lerp(a.0, b.0), lerp(a.1, b.1), lerp(a.2, b.2)))
}

#[derive(Debug, Clone)]
pub struct WorkingIndicator {
    pub snapshot: WorkingSnapshot,
    pub show: WorkingShow,
    pub reduced_motion: bool,
    pub color_cap: ColorCapability,
    frame: usize,
}

impl Default for WorkingIndicator {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkingIndicator {
    pub fn new() -> Self {
        Self {
            snapshot: WorkingSnapshot::default(),
            show: WorkingShow::default(),
            reduced_motion: false,
            color_cap: ColorCapability::TrueColor,
            frame: 0,
        }
    }

    pub fn frame(&self) -> usize {
        self.frame
    }

    pub fn set_snapshot(&mut self, snapshot: WorkingSnapshot) {
        let was_active = self.snapshot.active;
        self.snapshot = snapshot;
        if !self.snapshot.active || !was_active {
            self.frame = 0;
        }
    }

    pub fn is_animating(&self) -> bool {
        self.snapshot.active && !self.reduced_motion && self.color_cap == ColorCapability::TrueColor
    }

    /// Returns `Some(32ms)` while animating, or `None` when idle or in reduced-motion mode.
    /// Callers MUST cancel any timer when this returns `None` (zero idle timers invariant).
    pub fn next_tick_interval(&self) -> Option<Duration> {
        self.is_animating().then_some(WORKING_TICK_INTERVAL)
    }

    /// Advance animation by one 32ms frame. Returns `true` if visual state changed.
    pub fn tick(&mut self) -> bool {
        if !self.is_animating() {
            return false;
        }
        self.frame = self.frame.wrapping_add(1);
        true
    }

    /// Build the pure-`Decoration` `StyledRow` for this indicator, or `None` when idle.
    pub fn render_row(&self, width: usize, theme: &Theme) -> Option<StyledRow> {
        let mut details = String::new();
        let mut spans = Vec::new();
        self.render_row_with_scratch(width, theme, &mut details, &mut spans)
    }

    pub fn render_row_with_scratch(
        &self,
        width: usize,
        theme: &Theme,
        details: &mut String,
        spans: &mut Vec<StyledSpan>,
    ) -> Option<StyledRow> {
        if !self.snapshot.active || width == 0 {
            return None;
        }
        let message = self.snapshot.phase.label();
        let dim = theme.fg(ThemeToken::Dim);
        let normal = theme.fg(ThemeToken::Text);
        let accent = theme.fg(ThemeToken::Accent);

        spans.clear();
        if self.is_animating() {
            let phase = shimmer_phase(self.frame, message.chars().count());
            let (br, bg, bb) = BULLET_SHADES[phase.bullet_step % BULLET_SHADES.len()];
            spans.push(StyledSpan::new("•", Style::new().fg(Color::Rgb(br, bg, bb))));
            spans.push(StyledSpan::new(" ", Style::new()));
            let mut run_start: Option<usize> = None;
            let mut run_style = Style::new();
            for (i, (byte_idx, _)) in message.char_indices().enumerate() {
                let style = shimmer_cell_color(phase.head - (i as f64))
                    .map_or(dim, |c| Style::new().fg(c));
                if let Some(start) = run_start {
                    if style != run_style {
                        spans.push(StyledSpan::new(&message[start..byte_idx], run_style));
                        run_start = Some(byte_idx);
                        run_style = style;
                    }
                } else {
                    run_start = Some(byte_idx);
                    run_style = style;
                }
            }
            if let Some(start) = run_start {
                spans.push(StyledSpan::new(&message[start..], run_style));
            }
        } else {
            spans.push(StyledSpan::new("•", accent));
            spans.push(StyledSpan::new(" ", Style::new()));
            spans.push(StyledSpan::new(message, normal));
        }

        self.write_details_into(details);
        spans.push(StyledSpan::new(details.as_str(), dim));

        if self.show.tool
            && let Some(first) = &self.snapshot.active_tool_first
        {
            let clean = sanitize_untrusted(first, SanitizeMode::SingleLine);
            details.clear();
            details.push_str(" · ");
            details.push_str(&clean);
            if self.snapshot.active_tool_count > 1 {
                let _ = write!(details, " +{}", self.snapshot.active_tool_count - 1);
            }
            spans.push(StyledSpan::new(details.as_str(), dim));
        }

        let clipped = clip_styled_spans(spans, width);
        Some(StyledRow::decoration(clipped, RowBreakKind::HardNewline))
    }

    fn write_details_into(&self, details: &mut String) {
        details.clear();
        details.push_str(" (");
        let mut has_item = false;
        if self.show.elapsed {
            write_duration_ms(details, self.snapshot.elapsed_ms);
            has_item = true;
        }
        if self.show.thought && self.snapshot.thinking_ms > 0 {
            if has_item {
                details.push_str(" · ");
            }
            if self.snapshot.thinking_open {
                details.push_str("thinking ");
            } else {
                details.push_str("thought for ");
            }
            write_duration_ms(details, self.snapshot.thinking_ms);
            has_item = true;
        }
        if self.show.tokens && (self.snapshot.input_tokens > 0 || self.snapshot.output_tokens > 0) {
            if has_item {
                details.push_str(" · ");
            }
            details.push('↑');
            write_tokens_compact(details, self.snapshot.input_tokens);
            details.push_str(" ↓");
            write_tokens_compact(details, self.snapshot.output_tokens);
            has_item = true;
        }
        if self.show.speed
            && let Some(tps) = self.snapshot.tokens_per_sec
            && tps.is_finite()
            && tps > 0.0
        {
            if has_item {
                details.push_str(" · ");
            }
            let _ = write!(details, "{tps:.1} tok/s");
            has_item = true;
        }
        if has_item {
            details.push_str(" · ");
        }
        details.push_str(INTERRUPT_HINT);
        details.push(')');
    }

    /// Paint the indicator into `area` (1 line). Returns `true` if painted.
    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> bool {
        let clip = area.intersect(buf.bounds());
        if !self.snapshot.active || clip.is_empty() {
            return false;
        }
        let message = self.snapshot.phase.label();
        let dim = theme.fg(ThemeToken::Dim);
        let normal = theme.fg(ThemeToken::Text);
        let accent = theme.fg(ThemeToken::Accent);
        let y = clip.y;
        let limit = clip.right();
        let mut col = clip.x;

        if self.is_animating() {
            let phase = shimmer_phase(self.frame, message.chars().count());
            let (br, bg, bb) = BULLET_SHADES[phase.bullet_step % BULLET_SHADES.len()];
            col = buf.write_str_sanitized(col, y, limit, "•", Style::new().fg(Color::Rgb(br, bg, bb)), None);
            col = buf.write_str_sanitized(col, y, limit, " ", Style::new(), None);
            let mut run_start: Option<usize> = None;
            let mut run_style = Style::new();
            for (i, (byte_idx, _)) in message.char_indices().enumerate() {
                let style = shimmer_cell_color(phase.head - (i as f64))
                    .map_or(dim, |c| Style::new().fg(c));
                if let Some(start) = run_start {
                    if style != run_style {
                        col = buf.write_str_sanitized(col, y, limit, &message[start..byte_idx], run_style, None);
                        if col >= limit {
                            return true;
                        }
                        run_start = Some(byte_idx);
                        run_style = style;
                    }
                } else {
                    run_start = Some(byte_idx);
                    run_style = style;
                }
            }
            if let Some(start) = run_start {
                col = buf.write_str_sanitized(col, y, limit, &message[start..], run_style, None);
            }
        } else {
            col = buf.write_str_sanitized(col, y, limit, "•", accent, None);
            col = buf.write_str_sanitized(col, y, limit, " ", Style::new(), None);
            col = buf.write_str_sanitized(col, y, limit, message, normal, None);
        }

        if col < limit {
            let mut details = String::with_capacity(64);
            self.write_details_into(&mut details);
            let next_col = buf.write_str_sanitized(col, y, limit, &details, dim, None);
            let expected_end = col.saturating_add(display_width(&details) as u16);
            col = next_col;
            if col < limit
                && next_col >= expected_end
                && self.show.tool
                && let Some(first) = &self.snapshot.active_tool_first
            {
                let clean = sanitize_untrusted(first, SanitizeMode::SingleLine);
                details.clear();
                details.push_str(" · ");
                details.push_str(&clean);
                if self.snapshot.active_tool_count > 1 {
                    let _ = write!(details, " +{}", self.snapshot.active_tool_count - 1);
                }
                let _ = buf.write_str_sanitized(col, y, limit, &details, dim, None);
            }
        }
        true
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitChangeSummary {
    pub branch: Option<String>,
    pub additions: u64,
    pub deletions: u64,
    pub modified_files: usize,
}

impl GitChangeSummary {
    pub fn has_changes(&self) -> bool {
        self.additions > 0 || self.deletions > 0 || self.modified_files > 0
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ContextUsageSource {
    #[default]
    Live,
    PreviousRequest,
    CondenseEstimate,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextUsageDisplay {
    pub tokens: Option<u64>,
    pub context_window: u64,
    pub percent: Option<f64>,
    pub source: ContextUsageSource,
}

#[derive(Debug, Clone, Copy)]
struct TokenSample {
    timestamp_ms: u64,
    cumulative_output_tokens: u64,
}

#[derive(Debug, Clone)]
pub struct OutputSpeedTracker {
    samples: VecDeque<TokenSample>,
    window_ms: u64,
    calibrated_tps: Option<f64>,
}

impl Default for OutputSpeedTracker {
    fn default() -> Self {
        Self::new(5_000)
    }
}

impl OutputSpeedTracker {
    pub fn new(window_ms: u64) -> Self {
        Self {
            samples: VecDeque::new(),
            window_ms: window_ms.max(250),
            calibrated_tps: None,
        }
    }

    /// Record a streaming token observation at monotonic timestamp `now_ms`.
    pub fn record(&mut self, now_ms: u64, cumulative_output_tokens: u64) {
        if let Some(last) = self.samples.back()
            && (now_ms < last.timestamp_ms || cumulative_output_tokens < last.cumulative_output_tokens)
        {
            self.samples.clear();
        }
        self.samples.push_back(TokenSample {
            timestamp_ms: now_ms,
            cumulative_output_tokens,
        });
        while let Some(oldest) = self.samples.front() {
            if now_ms.saturating_sub(oldest.timestamp_ms) > self.window_ms && self.samples.len() > 2 {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    /// Finalize a completed generation turn with exact provider token count and elapsed ms.
    pub fn record_completed(&mut self, output_tokens: u64, elapsed_ms: u64) {
        if output_tokens > 0 && elapsed_ms > 0 {
            self.calibrated_tps = Some((output_tokens as f64) / ((elapsed_ms as f64) / 1000.0));
        }
        self.samples.clear();
    }

    pub fn reset(&mut self) {
        self.samples.clear();
        self.calibrated_tps = None;
    }

    /// Current live estimate or latest calibrated completion speed.
    pub fn sample(&self) -> Option<OutputSpeedSample> {
        if self.samples.len() >= 2 {
            let first = *self.samples.front()?;
            let last = *self.samples.back()?;
            let dt = last.timestamp_ms.saturating_sub(first.timestamp_ms);
            let dtok = last.cumulative_output_tokens.saturating_sub(first.cumulative_output_tokens);
            if dt >= 100 && dtok > 0 {
                return Some(OutputSpeedSample {
                    tokens_per_sec: (dtok as f64) / ((dt as f64) / 1000.0),
                    estimated: true,
                });
            }
        }
        self.calibrated_tps.map(|tps| OutputSpeedSample {
            tokens_per_sec: tps,
            estimated: false,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OutputSpeedSample {
    pub tokens_per_sec: f64,
    pub estimated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexHeader {
    pub pi_version: String,
    pub metis_version: String,
    pub session_name: Option<String>,
    pub model_id: Option<String>,
    pub routed_model_id: Option<String>,
    pub is_subscription: bool,
    pub thinking_level: Option<String>,
    pub cwd: String,
    pub git: Option<GitChangeSummary>,
}

impl CodexHeader {
    pub fn render_rows(&self, width: usize, theme: &Theme) -> Vec<StyledRow> {
        if width == 0 {
            return Vec::new();
        }
        let dim = theme.fg(ThemeToken::Dim);
        let accent = theme.fg(ThemeToken::Accent);
        let text = theme.fg(ThemeToken::Text);
        let add_style = theme.fg(ThemeToken::ToolDiffAdded);
        let del_style = theme.fg(ThemeToken::ToolDiffRemoved);

        let mut line1: Vec<StyledSpan> = Vec::new();
        let mut identity = Vec::new();
        if !self.pi_version.is_empty() {
            identity.push(format!("Pi {}", sanitize_untrusted(&self.pi_version, SanitizeMode::SingleLine)));
        }
        if !self.metis_version.is_empty() {
            identity.push(format!(
                "metis-pi {}",
                sanitize_untrusted(&self.metis_version, SanitizeMode::SingleLine)
            ));
        }
        if !identity.is_empty() {
            line1.push(StyledSpan::new(identity.join(" · "), dim));
        }
        if let Some(name) = self.session_name.as_deref().filter(|s| !s.trim().is_empty()) {
            if !line1.is_empty() {
                line1.push(StyledSpan::new(" · ", dim));
            }
            line1.push(StyledSpan::new(
                sanitize_untrusted(name.trim(), SanitizeMode::SingleLine),
                accent,
            ));
        }

        let mut line2: Vec<StyledSpan> = Vec::new();
        if let Some(model) = self.model_id.as_deref().filter(|s| !s.is_empty()) {
            line2.push(StyledSpan::new(
                sanitize_untrusted(model, SanitizeMode::SingleLine),
                text,
            ));
            if let Some(routed) = self
                .routed_model_id
                .as_deref()
                .filter(|r| !r.is_empty() && *r != model)
            {
                line2.push(StyledSpan::new(" → ", dim));
                line2.push(StyledSpan::new(
                    sanitize_untrusted(routed, SanitizeMode::SingleLine),
                    accent,
                ));
            }
            if self.is_subscription {
                line2.push(StyledSpan::new(" (sub)", accent));
            }
        }
        if let Some(thinking) = self.thinking_level.as_deref().filter(|s| !s.is_empty()) {
            if !line2.is_empty() {
                line2.push(StyledSpan::new(" · ", dim));
            }
            line2.push(StyledSpan::new(
                sanitize_untrusted(thinking, SanitizeMode::SingleLine),
                accent,
            ));
        }
        if !self.cwd.is_empty() {
            if !line2.is_empty() {
                line2.push(StyledSpan::new(" · ", dim));
            }
            let dir = shorten_home(&sanitize_untrusted(&self.cwd, SanitizeMode::SingleLine));
            line2.push(StyledSpan::new(dir, dim));
        }
        if let Some(git) = &self.git {
            if let Some(branch) = git.branch.as_deref().filter(|b| !b.is_empty()) {
                line2.push(StyledSpan::new(
                    format!(" ({})", sanitize_untrusted(branch, SanitizeMode::SingleLine)),
                    dim,
                ));
            }
            if git.has_changes() {
                line2.push(StyledSpan::new(" ", dim));
                line2.push(StyledSpan::new(format!("+{}", git.additions), add_style));
                line2.push(StyledSpan::new(" ", dim));
                line2.push(StyledSpan::new(format!("-{}", git.deletions), del_style));
                if git.modified_files > 0 {
                    line2.push(StyledSpan::new(format!(" ~{}", git.modified_files), dim));
                }
            }
        }

        let mut rows = Vec::new();
        if !line1.is_empty() {
            rows.push(StyledRow::decoration(clip_styled_spans(&line1, width), RowBreakKind::HardNewline));
        }
        if !line2.is_empty() {
            rows.push(StyledRow::decoration(clip_styled_spans(&line2, width), RowBreakKind::HardNewline));
        }
        rows
    }

    pub fn render(&self, buf: &mut CellBuffer, area: Rect, theme: &Theme) -> u16 {
        if area.is_empty() {
            return 0;
        }
        let rows = self.render_rows(usize::from(area.width), theme);
        paint_rows_clamped(buf, area, &rows)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionStatus {
    pub key: String,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FooterSnapshot {
    pub cwd: String,
    pub session_name: Option<String>,
    pub model_id: Option<String>,
    pub routed_model_id: Option<String>,
    pub provider: Option<String>,
    pub is_subscription: bool,
    pub thinking_level: Option<String>,
    pub context_usage: Option<ContextUsageDisplay>,
    pub session_input_tokens: u64,
    pub session_output_tokens: u64,
    pub cache_hit_pct: Option<f64>,
    pub cost_usd: Option<f64>,
    pub speed: Option<OutputSpeedSample>,
    pub git: Option<GitChangeSummary>,
    pub extension_statuses: Vec<ExtensionStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FooterShow {
    pub metadata: bool,
    pub details: bool,
    pub show_cache: bool,
    pub show_changes: bool,
    pub show_speed: bool,
    pub show_cost: bool,
}

impl Default for FooterShow {
    fn default() -> Self {
        Self {
            metadata: true,
            details: true,
            show_cache: true,
            show_changes: true,
            show_speed: true,
            show_cost: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterTarget {
    Location,
    Prune,
    Goal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FooterAction {
    ToggledLocation(bool),
    ToggledPrune(bool),
    OpenGoal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Normal,
    Dim,
    Accent,
    Warning,
    Add,
    Del,
}

#[derive(Debug, Clone)]
struct Seg {
    text: String,
    tone: Tone,
}

impl Seg {
    fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self { text: text.into(), tone }
    }

    fn width(&self) -> usize {
        display_width(&self.text)
    }
}

struct FooterField {
    segs: Vec<Seg>,
    sep: Seg,
}

#[derive(Debug, Clone)]
struct FooterRenderCache {
    snapshot: FooterSnapshot,
    show: FooterShow,
    location_expanded: bool,
    prune_expanded: bool,
    origin_x: u16,
    origin_y: u16,
    width: usize,
    theme: Theme,
    rows: Vec<StyledRow>,
    targets: Vec<HitTarget<FooterTarget>>,
}

#[derive(Debug, Clone)]
pub struct CodexFooter {
    pub show: FooterShow,
    pub location_expanded: bool,
    pub prune_expanded: bool,
    targets: Vec<HitTarget<FooterTarget>>,
    pressed: Option<(FooterTarget, u16, u16)>,
    cache: Option<FooterRenderCache>,
}

impl Default for CodexFooter {
    fn default() -> Self {
        Self::new(FooterShow::default())
    }
}

impl CodexFooter {
    pub fn new(show: FooterShow) -> Self {
        Self {
            show,
            location_expanded: false,
            prune_expanded: false,
            targets: Vec::new(),
            pressed: None,
            cache: None,
        }
    }

    pub fn hit_targets(&self) -> &[HitTarget<FooterTarget>] {
        &self.targets
    }

    fn ensure_cache(
        &mut self,
        snapshot: &FooterSnapshot,
        origin_x: u16,
        origin_y: u16,
        width: usize,
        theme: &Theme,
    ) {
        if let Some(cached) = &self.cache
            && cached.width == width
            && cached.origin_x == origin_x
            && cached.origin_y == origin_y
            && cached.show == self.show
            && cached.location_expanded == self.location_expanded
            && cached.prune_expanded == self.prune_expanded
            && &cached.snapshot == snapshot
            && &cached.theme == theme
        {
            self.targets.clone_from(&cached.targets);
            return;
        }
        let rows = self.compute_rows_at(snapshot, origin_x, origin_y, width, theme);
        self.cache = Some(FooterRenderCache {
            snapshot: snapshot.clone(),
            show: self.show,
            location_expanded: self.location_expanded,
            prune_expanded: self.prune_expanded,
            origin_x,
            origin_y,
            width,
            theme: theme.clone(),
            rows,
            targets: self.targets.clone(),
        });
    }

    pub fn render_rows_at_ref(
        &mut self,
        snapshot: &FooterSnapshot,
        origin_x: u16,
        origin_y: u16,
        width: usize,
        theme: &Theme,
    ) -> &[StyledRow] {
        self.ensure_cache(snapshot, origin_x, origin_y, width, theme);
        self.cache.as_ref().map_or(&[], |c| c.rows.as_slice())
    }

    /// Render the footer into `StyledRow`s and record clickable hit regions relative to `(origin_x, origin_y)`.
    pub fn render_rows_at(
        &mut self,
        snapshot: &FooterSnapshot,
        origin_x: u16,
        origin_y: u16,
        width: usize,
        theme: &Theme,
    ) -> Vec<StyledRow> {
        self.render_rows_at_ref(snapshot, origin_x, origin_y, width, theme).to_vec()
    }

    fn compute_rows_at(
        &mut self,
        snapshot: &FooterSnapshot,
        origin_x: u16,
        origin_y: u16,
        width: usize,
        theme: &Theme,
    ) -> Vec<StyledRow> {
        self.targets.clear();
        if width <= 2 {
            return Vec::new();
        }
        let dir = shorten_home(&sanitize_untrusted(&snapshot.cwd, SanitizeMode::SingleLine));
        let branch = snapshot
            .git
            .as_ref()
            .and_then(|g| g.branch.as_deref())
            .filter(|b| !b.is_empty())
            .map(|b| sanitize_untrusted(b, SanitizeMode::SingleLine));
        let has_location = !dir.is_empty() || branch.is_some();

        let metrics_width = if !has_location { width } else { width.saturating_sub(2) };
        let mut metric_rows = layout_footer_fields(snapshot, self.show, metrics_width);
        let mut rows: Vec<StyledRow> = metric_rows
            .drain(..)
            .map(|segs| segs_to_row(segs, theme))
            .collect();

        if has_location {
            if rows.is_empty() {
                rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
            }
            let y_idx = rows.len() - 1;
            let glyph = if self.location_expanded { "▼" } else { "▶" };
            let target = append_disclosure(
                &mut rows[y_idx],
                origin_x,
                origin_y + y_idx as u16,
                width,
                glyph,
                FooterTarget::Location,
                theme,
            );
            self.targets.push(target);
            if self.location_expanded {
                let location = match (dir.is_empty(), &branch) {
                    (true, None) => String::new(),
                    (true, Some(b)) => format!("({b})"),
                    (false, None) => dir,
                    (false, Some(b)) => format!("{dir} ({b})"),
                };
                append_plain_dim_lines(&location, width, theme, &mut rows);
            }
        }

        for status in &snapshot.extension_statuses {
            let raw = if status.text.is_empty() {
                status.key.as_str()
            } else {
                status.text.as_str()
            };
            let is_condense = status.key == METIS_CONDENSE_STATUS_ID;
            let (summary, detail) = if is_condense {
                match raw.split_once('\n') {
                    Some((first, rest)) => (first, rest),
                    None => (raw, ""),
                }
            } else {
                (raw, "")
            };
            let foldable = is_condense && !detail.is_empty();
            let summary_clean = sanitize_untrusted(summary, SanitizeMode::SingleLine);
            let avail = if foldable { width.saturating_sub(2) } else { width };
            let clipped = truncate_to_width(&summary_clean, avail, "…");
            let summary_w = display_width(&clipped) as u16;
            let dim = theme.fg(ThemeToken::Dim);
            let row_idx = rows.len();
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(clipped, dim)],
                RowBreakKind::HardNewline,
            ));

            if status.key == METIS_GOAL_STATUS_ID && summary_w > 0 {
                self.targets.push(HitTarget::new(
                    Rect::new(origin_x, origin_y + row_idx as u16, summary_w, 1),
                    FooterTarget::Goal,
                ));
            }
            if foldable {
                let glyph = if self.prune_expanded { "▼" } else { "▶" };
                let target = append_disclosure(
                    &mut rows[row_idx],
                    origin_x,
                    origin_y + row_idx as u16,
                    width,
                    glyph,
                    FooterTarget::Prune,
                    theme,
                );
                self.targets.push(target);
                if self.prune_expanded {
                    append_plain_dim_lines(detail, width, theme, &mut rows);
                }
            }
        }

        rows
    }

    pub fn render(
        &mut self,
        buf: &mut CellBuffer,
        area: Rect,
        snapshot: &FooterSnapshot,
        theme: &Theme,
    ) -> u16 {
        if area.is_empty() {
            self.targets.clear();
            return 0;
        }
        self.ensure_cache(snapshot, area.x, area.y, usize::from(area.width), theme);
        let rows = self.cache.as_ref().map_or(&[][..], |c| c.rows.as_slice());
        paint_footer_rows(&mut self.targets, buf, area, 0, rows)
    }

    pub fn paint_precomputed(
        &mut self,
        buf: &mut CellBuffer,
        area: Rect,
        y_offset: u16,
        rows: &[StyledRow],
    ) -> u16 {
        paint_footer_rows(&mut self.targets, buf, area, y_offset, rows)
    }

    pub fn handle_mouse(&mut self, event: MouseEvent) -> Option<FooterAction> {
        let hit = hit_test(&self.targets, event.x, event.y).copied();
        match event.kind {
            MouseKind::Press => {
                self.pressed = if event.is_plain_left() {
                    hit.map(|t| (t, event.x, event.y))
                } else {
                    None
                };
                None
            }
            MouseKind::Drag | MouseKind::WheelUp | MouseKind::WheelDown => {
                self.pressed = None;
                None
            }
            MouseKind::Release => {
                if let Some((target, px, py)) = self.pressed {
                    self.pressed = None;
                    if event.is_plain_left() && event.x == px && event.y == py && hit == Some(target) {
                        return Some(self.activate(target));
                    }
                }
                None
            }
            MouseKind::Click => {
                let target = match self.pressed.take() {
                    Some((t, px, py)) if event.x == px && event.y == py && hit == Some(t) => Some(t),
                    None if event.is_plain_left() => hit,
                    _ => None,
                }?;
                Some(self.activate(target))
            }
            MouseKind::Move => None,
        }
    }

    fn activate(&mut self, target: FooterTarget) -> FooterAction {
        match target {
            FooterTarget::Location => {
                self.location_expanded = !self.location_expanded;
                FooterAction::ToggledLocation(self.location_expanded)
            }
            FooterTarget::Prune => {
                self.prune_expanded = !self.prune_expanded;
                FooterAction::ToggledPrune(self.prune_expanded)
            }
            FooterTarget::Goal => FooterAction::OpenGoal,
        }
    }
}

fn paint_footer_rows(
    targets: &mut Vec<HitTarget<FooterTarget>>,
    buf: &mut CellBuffer,
    area: Rect,
    y_offset: u16,
    rows: &[StyledRow],
) -> u16 {
    if area.is_empty() {
        targets.clear();
        return 0;
    }
    if y_offset > 0 {
        for target in targets.iter_mut() {
            target.rect.y = target.rect.y.saturating_add(y_offset);
        }
    }
    let painted = paint_rows_clamped(buf, area, rows);
    let bottom = area.bottom();
    targets.retain(|t| t.rect.y < bottom);
    painted
}

fn layout_footer_fields(snapshot: &FooterSnapshot, show: FooterShow, width: usize) -> Vec<Vec<Seg>> {
    if width <= 2 {
        return Vec::new();
    }
    let sep = || Seg::new(" · ", Tone::Dim);
    let space = || Seg::new(" ", Tone::Dim);
    let mut fields: Vec<FooterField> = Vec::new();

    if let Some(name) = snapshot.session_name.as_deref().filter(|s| !s.trim().is_empty()) {
        fields.push(FooterField {
            segs: vec![Seg::new(sanitize_untrusted(name.trim(), SanitizeMode::SingleLine), Tone::Accent)],
            sep: sep(),
        });
    }

    if show.metadata {
        if let Some(model) = snapshot.model_id.as_deref().filter(|s| !s.is_empty()) {
            let mut m = vec![Seg::new(sanitize_untrusted(model, SanitizeMode::SingleLine), Tone::Normal)];
            if let Some(routed) = snapshot
                .routed_model_id
                .as_deref()
                .filter(|r| !r.is_empty() && *r != model)
            {
                m.push(Seg::new("→", Tone::Dim));
                m.push(Seg::new(sanitize_untrusted(routed, SanitizeMode::SingleLine), Tone::Accent));
            }
            if snapshot.is_subscription {
                m.push(Seg::new(" (sub)", Tone::Accent));
            }
            fields.push(FooterField { segs: m, sep: sep() });
        }
        if let Some(thinking) = snapshot.thinking_level.as_deref().filter(|s| !s.is_empty()) {
            fields.push(FooterField {
                segs: vec![Seg::new(sanitize_untrusted(thinking, SanitizeMode::SingleLine), Tone::Accent)],
                sep: sep(),
            });
        }
        if let Some(provider) = snapshot.provider.as_deref().filter(|s| !s.is_empty()) {
            fields.push(FooterField {
                segs: vec![Seg::new(sanitize_untrusted(provider, SanitizeMode::SingleLine), Tone::Dim)],
                sep: sep(),
            });
        }
        if let Some(ctx) = &snapshot.context_usage {
            let ctx_segs = format_context_field(ctx);
            if !ctx_segs.is_empty() {
                fields.push(FooterField { segs: ctx_segs, sep: sep() });
            }
        }
    }

    if show.details && (snapshot.session_input_tokens > 0 || snapshot.session_output_tokens > 0) {
        let mut inp = String::with_capacity(10);
        inp.push('↑');
        write_tokens_compact(&mut inp, snapshot.session_input_tokens);
        let mut io = vec![Seg::new(inp, Tone::Normal)];
        if snapshot.session_output_tokens > 0 {
            let mut out = String::with_capacity(11);
            out.push_str(" ↓");
            write_tokens_compact(&mut out, snapshot.session_output_tokens);
            io.push(Seg::new(out, Tone::Normal));
        }
        fields.push(FooterField { segs: io, sep: space() });
        if show.show_cache {
            let mut pct = String::with_capacity(8);
            if let Some(val) = snapshot.cache_hit_pct
                && write_pct(&mut pct, val)
            {
                fields.push(FooterField {
                    segs: vec![Seg::new("cache ", Tone::Dim), Seg::new(pct, Tone::Normal)],
                    sep: sep(),
                });
            }
        }
    }

    if show.show_cost
        && let Some(cost) = snapshot.cost_usd
        && cost.is_finite()
        && cost > 0.0
    {
        let label = if cost < 0.01 {
            format!("${cost:.4}")
        } else {
            format!("${cost:.2}")
        };
        fields.push(FooterField {
            segs: vec![Seg::new(label, Tone::Dim)],
            sep: sep(),
        });
    }

    if show.show_speed
        && let Some(speed) = snapshot.speed
        && speed.tokens_per_sec.is_finite()
        && speed.tokens_per_sec > 0.0
    {
        let prefix = if speed.estimated { "~" } else { "" };
        fields.push(FooterField {
            segs: vec![
                Seg::new(format!("{prefix}{:.1}", speed.tokens_per_sec), Tone::Normal),
                Seg::new(" tok/s", Tone::Dim),
            ],
            sep: sep(),
        });
    }

    if show.show_changes
        && let Some(git) = &snapshot.git
        && git.has_changes()
    {
        let mut segs = vec![
            Seg::new(format!("+{}", git.additions), Tone::Add),
            Seg::new(format!(" -{}", git.deletions), Tone::Del),
        ];
        if git.modified_files > 0 {
            segs.push(Seg::new(format!(" ~{}", git.modified_files), Tone::Dim));
        }
        fields.push(FooterField { segs, sep: space() });
    }

    wrap_fields(fields, width)
}

fn format_context_field(ctx: &ContextUsageDisplay) -> Vec<Seg> {
    if ctx.context_window == 0 {
        return Vec::new();
    }
    let mut main = String::with_capacity(28);
    if ctx.source == ContextUsageSource::PreviousRequest {
        main.push_str("ctx —/");
        write_tokens_compact(&mut main, ctx.context_window);
        if let Some(tok) = ctx.tokens {
            main.push_str(" · last request ");
            write_tokens_compact(&mut main, tok);
        } else {
            main.push_str(" · awaiting usage");
        }
        return vec![Seg::new(main, Tone::Dim)];
    }
    let approx = if ctx.source == ContextUsageSource::CondenseEstimate { "~" } else { "" };
    main.push_str("ctx ");
    main.push_str(approx);
    if let Some(tok) = ctx.tokens {
        write_tokens_compact(&mut main, tok);
    } else {
        main.push('—');
    }
    main.push('/');
    write_tokens_compact(&mut main, ctx.context_window);
    let mut segs = vec![Seg::new(main, Tone::Dim)];
    if let Some(pct_val) = ctx.percent {
        let mut pct_str = String::with_capacity(12);
        pct_str.push_str(" · ");
        pct_str.push_str(approx);
        if write_pct(&mut pct_str, pct_val) {
            let tone = if pct_val >= 80.0 { Tone::Warning } else { Tone::Dim };
            segs.push(Seg::new(pct_str, tone));
        }
    }
    segs
}

fn wrap_fields(fields: Vec<FooterField>, width: usize) -> Vec<Vec<Seg>> {
    let mut rows: Vec<Vec<Seg>> = Vec::new();
    let mut cur: Vec<Seg> = Vec::new();
    let mut cur_w = 0usize;
    for field in fields {
        if field.segs.is_empty() {
            continue;
        }
        let field_w: usize = field.segs.iter().map(Seg::width).sum();
        let sep_w = if cur.is_empty() { 0 } else { field.sep.width() };
        if !cur.is_empty() && cur_w + sep_w + field_w > width {
            rows.push(cur);
            cur = Vec::new();
            cur_w = 0;
        }
        if cur.is_empty() {
            cur = truncate_segs(field.segs, width);
            cur_w = cur.iter().map(Seg::width).sum();
        } else {
            cur.push(field.sep);
            cur.extend(field.segs);
            cur_w += sep_w + field_w;
        }
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows
}

fn truncate_segs(segs: Vec<Seg>, max_width: usize) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut used = 0usize;
    for seg in segs {
        let w = seg.width();
        if used + w <= max_width {
            used += w;
            out.push(seg);
            continue;
        }
        let budget = max_width.saturating_sub(used);
        if budget >= 2 {
            out.push(Seg::new(truncate_to_width(&seg.text, budget, "…"), seg.tone));
        }
        break;
    }
    out
}

fn tone_style(tone: Tone, theme: &Theme) -> Style {
    match tone {
        Tone::Normal => theme.fg(ThemeToken::Text),
        Tone::Dim => theme.fg(ThemeToken::Dim),
        Tone::Accent => theme.fg(ThemeToken::Accent),
        Tone::Warning => theme.fg(ThemeToken::Warning),
        Tone::Add => theme.fg(ThemeToken::ToolDiffAdded),
        Tone::Del => theme.fg(ThemeToken::ToolDiffRemoved),
    }
}

fn segs_to_row(segs: Vec<Seg>, theme: &Theme) -> StyledRow {
    let spans = segs
        .into_iter()
        .map(|s| StyledSpan::new(s.text, tone_style(s.tone, theme)))
        .collect();
    StyledRow::decoration(spans, RowBreakKind::HardNewline)
}

fn append_disclosure(
    row: &mut StyledRow,
    origin_x: u16,
    y: u16,
    width: usize,
    glyph: &str,
    target: FooterTarget,
    theme: &Theme,
) -> HitTarget<FooterTarget> {
    let cur_w = row.display_width();
    let gap = if cur_w > 0 { " " } else { "" };
    let glyph_x = cur_w + gap.len();
    let dim = theme.fg(ThemeToken::Dim);
    row.append(&[(
        StyledSpan::new(format!("{gap}{glyph}"), dim),
        metis_tui_render::CopySpanKind::Decoration,
    )]);
    let x_rel = glyph_x.saturating_sub(2);
    let end_rel = (glyph_x + display_width(glyph) + 2).min(width);
    HitTarget::new(
        Rect::new(
            origin_x.saturating_add(x_rel as u16),
            y,
            end_rel.saturating_sub(x_rel).max(1) as u16,
            1,
        ),
        target,
    )
}

fn append_plain_dim_lines(text: &str, width: usize, theme: &Theme, rows: &mut Vec<StyledRow>) {
    let dim = theme.fg(ThemeToken::Dim);
    for raw_line in text.lines() {
        let clean = sanitize_untrusted(raw_line, SanitizeMode::SingleLine);
        let clipped = truncate_to_width(&clean, width, "…");
        rows.push(StyledRow::decoration(
            vec![StyledSpan::new(clipped, dim)],
            RowBreakKind::HardNewline,
        ));
    }
}
