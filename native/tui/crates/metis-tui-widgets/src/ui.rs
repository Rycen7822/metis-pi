use metis_tui_render::{
    CellBuffer, Color, Rect, Style, StyledRow, Theme, ThemeToken, display_width, truncate_to_width,
};

use crate::input::{KeyCode, KeyEvent, MouseEvent, MouseKind};

pub const CODEX_ORANGE: Color = Color::Rgb(217, 119, 6);
pub const CODEX_SURFACE_BG: Color = Color::Rgb(31, 31, 31);

#[derive(Debug, Clone, PartialEq)]
pub enum SelectorOutcome<A> {
    Ignored,
    Handled,
    Action(A),
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HitTarget<T> {
    pub rect: Rect,
    pub value: T,
}

impl<T> HitTarget<T> {
    pub const fn new(rect: Rect, value: T) -> Self {
        Self { rect, value }
    }
}

pub fn hit_test<T>(targets: &[HitTarget<T>], x: u16, y: u16) -> Option<&T> {
    targets.iter().find(|t| t.rect.contains(x, y)).map(|t| &t.value)
}

pub fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    if area.is_empty() {
        return Rect::new(area.x, area.y, 0, 0);
    }
    let w = width.min(area.width).max(1);
    let h = height.min(area.height).max(1);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    Rect::new(x, y, w, h)
}

pub fn centered_percent_rect(area: Rect, width_pct: u16, height_pct: u16) -> Rect {
    if area.is_empty() {
        return Rect::new(area.x, area.y, 0, 0);
    }
    let w = ((u32::from(area.width) * u32::from(width_pct.min(100))) / 100)
        .max(1)
        .min(u32::from(area.width)) as u16;
    let h = ((u32::from(area.height) * u32::from(height_pct.min(100))) / 100)
        .max(1)
        .min(u32::from(area.height)) as u16;
    centered_rect(area, w, h)
}

fn paint_header_title_and_badge(
    buf: &mut CellBuffer,
    x0: u16,
    x1: u16,
    y0: u16,
    title: &str,
    right_badge: Option<&str>,
    title_style: Style,
    badge_style: Style,
    inset: u16,
) {
    let inner_top_w = x1.saturating_sub(x0).saturating_sub(inset.saturating_mul(2));
    if !title.is_empty() && inner_top_w > 0 {
        let badge_w = right_badge.map_or(0, |b| display_width(b) + 2);
        let title_budget = usize::from(inner_top_w).saturating_sub(badge_w).max(1);
        let title_str = format!(" {} ", truncate_to_width(title, title_budget, "…"));
        buf.write_str(x0 + inset, y0, x1, &title_str, title_style, None);
    }
    if let Some(badge) = right_badge
        && !badge.is_empty()
        && inner_top_w >= 4
    {
        let label = format!(" {} ", truncate_to_width(badge, usize::from(inner_top_w) / 2, "…"));
        let w = display_width(&label) as u16;
        let bx = x1.saturating_sub(w + inset.saturating_sub(1)).max(x0 + inset);
        buf.write_str(bx, y0, x1, &label, badge_style, None);
    }
}

/// Paint a rounded panel box with optional left title and right badge; returns inner content `Rect`.
pub fn draw_panel_box(
    buf: &mut CellBuffer,
    area: Rect,
    title: &str,
    right_badge: Option<&str>,
    theme: &Theme,
) -> Rect {
    let clip = area.intersect(buf.bounds());
    if clip.is_empty() {
        return clip;
    }
    let bg = theme.color(ThemeToken::CustomMessageBg);
    let bg_style = Style::new().bg(bg);
    buf.fill_rect(clip, ' ', bg_style);

    let title_style = theme.fg(ThemeToken::Accent).bg(bg).bold();
    if clip.width < 4 || clip.height < 3 {
        if !title.is_empty() {
            paint_clipped(buf, clip.x, clip.y, clip.width, title, title_style);
        }
        return clip;
    }

    let border = theme.fg(ThemeToken::Border).bg(bg);
    let badge_style = theme.fg(ThemeToken::Muted).bg(bg);

    let x0 = clip.x;
    let y0 = clip.y;
    let x1 = clip.right() - 1;
    let y1 = clip.bottom() - 1;

    buf.set_cell(x0, y0, "╭", 1, border, 0);
    buf.set_cell(x1, y0, "╮", 1, border, 0);
    buf.set_cell(x0, y1, "╰", 1, border, 0);
    buf.set_cell(x1, y1, "╯", 1, border, 0);
    for x in (x0 + 1)..x1 {
        buf.set_cell(x, y0, "─", 1, border, 0);
        buf.set_cell(x, y1, "─", 1, border, 0);
    }
    for y in (y0 + 1)..y1 {
        buf.set_cell(x0, y, "│", 1, border, 0);
        buf.set_cell(x1, y, "│", 1, border, 0);
    }

    paint_header_title_and_badge(buf, x0, x1, y0, title, right_badge, title_style, badge_style, 2);

    Rect::new(x0 + 2, y0 + 1, clip.width.saturating_sub(4), clip.height.saturating_sub(2))
}

pub fn draw_inline_panel(
    buf: &mut CellBuffer,
    area: Rect,
    title: &str,
    right_badge: Option<&str>,
    border_tok: ThemeToken,
    theme: &Theme,
) -> Rect {
    let clip = area.intersect(buf.bounds());
    if clip.is_empty() {
        return clip;
    }
    buf.fill_rect(clip, ' ', Style::default());

    let title_style = theme.fg(ThemeToken::Accent).bold();
    if clip.width < 4 || clip.height < 3 {
        if !title.is_empty() {
            paint_clipped(buf, clip.x, clip.y, clip.width, title, title_style);
        }
        return clip;
    }

    let border = theme.fg(border_tok);
    let badge_style = theme.fg(ThemeToken::Muted);
    let x0 = clip.x;
    let y0 = clip.y;
    let x1 = clip.right();
    let y1 = clip.bottom() - 1;
    let rule = "─".repeat(usize::from(clip.width));
    buf.write_str(x0, y0, x1, &rule, border, None);
    buf.write_str(x0, y1, x1, &rule, border, None);
    paint_header_title_and_badge(buf, x0, x1, y0, title, right_badge, title_style, badge_style, 1);

    let pad = u16::from(clip.width >= 4);
    Rect::new(x0 + pad, y0 + 1, clip.width.saturating_sub(pad * 2), clip.height.saturating_sub(2))
}

/// Paint a Codex left-rail surface box (`▏` accent bar + tinted background); returns inner `Rect`.
pub fn draw_codex_rail_surface(buf: &mut CellBuffer, area: Rect, rail_fg: Color, bg: Color) -> Rect {
    let clip = area.intersect(buf.bounds());
    if clip.is_empty() {
        return clip;
    }
    buf.fill_rect(clip, ' ', Style::new().bg(bg));
    if clip.width < 5 {
        return clip;
    }
    let rail_style = Style::new().fg(rail_fg).bg(bg);
    for y in clip.y..clip.bottom() {
        buf.set_cell(clip.x, y, "▏", 1, rail_style, 0);
    }
    Rect::new(clip.x + 2, clip.y, clip.width.saturating_sub(3), clip.height)
}

/// Write `text` truncated with `…` to fit `max_width` columns at `(x, y)`. Returns next column.
pub fn paint_clipped(
    buf: &mut CellBuffer,
    x: u16,
    y: u16,
    max_width: u16,
    text: &str,
    style: Style,
) -> u16 {
    if max_width == 0 || y >= buf.height() || x >= buf.width() {
        return x;
    }
    let clipped = truncate_to_width(text, usize::from(max_width), "…");
    let right = x.saturating_add(max_width).min(buf.width());
    buf.write_str(x, y, right, &clipped, style, None)
}

pub fn paint_selectable_row(
    buf: &mut CellBuffer,
    rect: Rect,
    text: &str,
    selected: bool,
    normal_style: Style,
    sel_bg: Color,
) {
    let style = if selected {
        normal_style.bg(sel_bg).bold()
    } else {
        normal_style
    };
    if selected {
        buf.fill_rect(rect, ' ', style);
    }
    paint_clipped(buf, rect.x, rect.y, rect.width, text, style);
}

/// Paint `rows` clamped to `area.height`, returning the number of rows painted.
pub fn paint_rows_clamped(buf: &mut CellBuffer, area: Rect, rows: &[StyledRow]) -> u16 {
    if area.is_empty() {
        return 0;
    }
    let h = (rows.len() as u16).min(area.height);
    buf.paint_rows(&rows[..usize::from(h)], area, 0);
    h
}

/// Paint a horizontal strip of clickable action buttons separated by single spaces, returning next X.
pub fn paint_hit_bar<T: Copy>(
    buf: &mut CellBuffer,
    mut x: u16,
    y: u16,
    limit: u16,
    items: &[(&str, Style, T)],
    hits: &mut Vec<HitTarget<T>>,
) -> u16 {
    for &(label, style, target) in items {
        if x >= limit {
            break;
        }
        let end = buf.write_str(x, y, limit, label, style, None);
        if end > x {
            hits.push(HitTarget::new(Rect::new(x, y, end - x, 1), target));
        }
        x = end.saturating_add(1);
    }
    x
}

/// Paint a 1-column vertical scrollbar inside `area` (rightmost column).
pub fn paint_scrollbar(
    buf: &mut CellBuffer,
    area: Rect,
    total_items: usize,
    visible_items: usize,
    scroll_top: usize,
    theme: &Theme,
) {
    if area.is_empty() || total_items <= visible_items || visible_items == 0 {
        return;
    }
    let x = area.right().saturating_sub(1);
    let track_h = usize::from(area.height);
    let thumb_h = ((visible_items * track_h) / total_items).max(1).min(track_h);
    let max_scroll = total_items.saturating_sub(visible_items).max(1);
    let thumb_top = (scroll_top.min(max_scroll) * (track_h.saturating_sub(thumb_h))) / max_scroll;
    let track_style = theme.fg(ThemeToken::ScrollbarTrack);
    let thumb_style = theme.fg(ThemeToken::ScrollbarThumb);
    for dy in 0..track_h {
        let y = area.y + dy as u16;
        let cell_bg = buf.get(x, y).map_or(Color::Default, |c| c.bg);
        let (glyph, style) = if dy >= thumb_top && dy < thumb_top + thumb_h {
            ("█", thumb_style)
        } else {
            ("│", track_style)
        };
        buf.set_cell(x, y, glyph, 1, style.bg(cell_bg), 0);
    }
}

/// Step a modular index in `0..len` by `delta` (`0` when `len == 0`).
pub fn wrap_step(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    ((current as isize + delta).rem_euclid(len as isize)) as usize
}

/// Handle `Up`/`Down`/`Ctrl+P`/`Ctrl+N`/`PageUp`/`PageDown`/`Home`/`End` list selection with modular Up/Down wrap.
pub fn move_list_selection(key: KeyEvent, len: usize, selected: &mut usize, page: usize) -> bool {
    if key.is_ctrl('p') {
        if len > 0 {
            *selected = wrap_step(*selected, len, -1);
        }
        return true;
    }
    if key.is_ctrl('n') {
        if len > 0 {
            *selected = wrap_step(*selected, len, 1);
        }
        return true;
    }
    if !key.modifiers.is_empty() {
        return false;
    }
    if len == 0 {
        *selected = 0;
        return matches!(
            key.code,
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End
        );
    }
    match key.code {
        KeyCode::Up => {
            *selected = wrap_step(*selected, len, -1);
            true
        }
        KeyCode::Down => {
            *selected = wrap_step(*selected, len, 1);
            true
        }
        KeyCode::PageUp => {
            *selected = selected.saturating_sub(page);
            true
        }
        KeyCode::PageDown => {
            *selected = (*selected + page).min(len - 1);
            true
        }
        KeyCode::Home => {
            *selected = 0;
            true
        }
        KeyCode::End => {
            *selected = len - 1;
            true
        }
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterListKey {
    Ignored,
    Navigated,
    QueryChanged,
}

pub fn handle_filterable_list_key(
    key: KeyEvent,
    query: &mut crate::input::TextField,
    len: usize,
    selected: &mut usize,
    page: usize,
) -> FilterListKey {
    if matches!(key.code, KeyCode::Home | KeyCode::End)
        && key.modifiers.is_empty()
        && !query.text().is_empty()
    {
        let _ = query.handle_key(key);
        return FilterListKey::Navigated;
    }
    if move_list_selection(key, len, selected, page) {
        return FilterListKey::Navigated;
    }
    if query.handle_key(key) {
        return FilterListKey::QueryChanged;
    }
    FilterListKey::Ignored
}

/// Handle `Up`/`Down`/`PageUp`/`PageDown` scroll movement clamped to `0..=max_scroll`.
pub fn handle_scroll_key(key: KeyEvent, scroll: &mut usize, max_scroll: usize, page: usize) -> bool {
    if !key.modifiers.is_empty() {
        return false;
    }
    match key.code {
        KeyCode::Up => *scroll = scroll.saturating_sub(1),
        KeyCode::Down => *scroll = scroll.saturating_add(1).min(max_scroll),
        KeyCode::PageUp => *scroll = scroll.saturating_sub(page),
        KeyCode::PageDown => *scroll = scroll.saturating_add(page).min(max_scroll),
        _ => return false,
    }
    true
}

pub fn handle_wheel_scroll(
    event: MouseEvent,
    scroll: &mut usize,
    max_scroll: usize,
    step: usize,
) -> bool {
    match event.kind {
        MouseKind::WheelUp => {
            *scroll = scroll.saturating_sub(step);
            true
        }
        MouseKind::WheelDown => {
            *scroll = scroll.saturating_add(step).min(max_scroll);
            true
        }
        _ => false,
    }
}

fn write_scaled(out: &mut String, value: f64, suffix: &str) {
    use std::fmt::Write as _;
    if value >= 100.0 {
        let _ = write!(out, "{}{suffix}", value.round() as u64);
    } else if value >= 10.0 {
        let rounded = (value * 10.0).round() / 10.0;
        if (rounded - rounded.trunc()).abs() < f64::EPSILON {
            let _ = write!(out, "{}{suffix}", rounded as u64);
        } else {
            let _ = write!(out, "{rounded:.1}{suffix}");
        }
    } else {
        let _ = write!(out, "{value:.1}{suffix}");
    }
}

pub(crate) fn write_tokens_compact(out: &mut String, tokens: u64) {
    use std::fmt::Write as _;
    if tokens >= 1_000_000 {
        write_scaled(out, tokens as f64 / 1_000_000.0, "M");
    } else if tokens >= 1_000 {
        write_scaled(out, tokens as f64 / 1_000.0, "k");
    } else {
        let _ = write!(out, "{tokens}");
    }
}

/// Compact token/count formatter matching `src/presentation/segments.ts` (`formatCount`).
/// `172000 -> "172k"`, `9200 -> "9.2k"`, `1_000_000 -> "1.0M"`.
pub fn format_tokens_compact(tokens: u64) -> String {
    let mut out = String::with_capacity(8);
    write_tokens_compact(&mut out, tokens);
    out
}

pub(crate) fn write_pct(out: &mut String, pct: f64) -> bool {
    use std::fmt::Write as _;
    if !pct.is_finite() {
        return false;
    }
    let rounded = (pct * 10.0).round() / 10.0;
    if (rounded - rounded.trunc()).abs() < f64::EPSILON {
        let _ = write!(out, "{}%", rounded as i64);
    } else {
        let _ = write!(out, "{rounded:.1}%");
    }
    true
}

/// Format a percentage matching `segments.ts` (`17.2 -> "17.2%"`, `20.0 -> "20%"`).
pub fn format_pct(pct: f64) -> Option<String> {
    let mut out = String::with_capacity(8);
    write_pct(&mut out, pct).then_some(out)
}

pub(crate) fn write_duration_ms(out: &mut String, ms: u64) {
    use std::fmt::Write as _;
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        let _ = write!(out, "{hours}h {minutes:02}m {seconds:02}s");
    } else if minutes > 0 {
        let _ = write!(out, "{minutes}m {seconds:02}s");
    } else {
        let _ = write!(out, "{seconds}s");
    }
}

/// Codex duration grammar matching `segments.ts`: `"38s"`, `"1m 08s"`, `"1h 02m 03s"`.
pub fn format_duration_ms(ms: u64) -> String {
    let mut out = String::with_capacity(12);
    write_duration_ms(&mut out, ms);
    out
}

/// Shorten Unix/macOS home directory prefix (`/home/user/...` or `/Users/user/...`) to `~`.
pub fn shorten_home(path: &str) -> String {
    for prefix in ["/home/", "/Users/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            if let Some(idx) = rest.find('/') {
                return format!("~{}", &rest[idx..]);
            }
            return "~".to_string();
        }
    }
    path.to_string()
}

pub fn scroll_window(total: usize, selected: usize, visible: usize, prev_scroll: usize) -> usize {
    if visible == 0 || total <= visible {
        return 0;
    }
    let max_scroll = total - visible;
    let mut scroll = prev_scroll.min(max_scroll);
    if selected < scroll {
        scroll = selected;
    } else if selected >= scroll + visible {
        scroll = selected + 1 - visible;
    }
    scroll.min(max_scroll)
}
