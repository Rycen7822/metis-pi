mod btw;
mod condense;
mod context_view;
mod custom_providers;
mod goal;
mod mcp;
mod subagents;
mod usage;

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use metis_tui_render::{
    CopySpanKind, Rect, RowBreakKind, StyledRow, StyledSpan, Theme, ThemeToken, WrapInputSpan,
    WrapOptions, wrap_spans,
};

use crate::ui::HitTarget;

pub use btw::{BtwAccess, BtwAction, BtwPanel, BtwRowKind};
pub use condense::{
    CondenseField, CondenseFormAction, CondenseFormModal, CondenseOption, CondenseProgressWidget,
};
pub use context_view::{ContextViewAction, ContextViewPanel, ContextViewState};
pub use custom_providers::{
    CpActionSpec, CpDetailField, CpDetailSection, CpFieldEditor, CpItem, CustomProvidersAction,
    CustomProvidersPanel, CustomProvidersState,
};
pub use goal::{
    GoalAction, GoalControlKind, GoalGateView, GoalJudgeAction, GoalJudgeViewer, GoalPopup,
    GoalSnapshot, GoalStatus, GoalWaitBarrier, JudgeTurnView, MAX_JUDGE_VIEWER_LINES,
};
pub use mcp::{McpAction, McpPanel, McpServerItem, McpServerStatus};
pub use subagents::{
    SUBAGENT_FRAME_MS, SubagentSummary, SubagentViewer, SubagentViewerAction, SubagentViewerTab,
    SubagentWidget, SubagentWidgetAction,
};
pub use usage::{UsageAction, UsagePanel, UsagePanelState};

pub(super) fn rows_fingerprint(rows: &[StyledRow]) -> (usize, u64, u64) {
    let mut h1 = DefaultHasher::new();
    let mut h2: u64 = 0xcbf29ce484222325;
    let mix = |acc: &mut u64, v: u64| {
        *acc ^= v;
        *acc = acc.wrapping_mul(0x100000001b3);
    };
    rows.len().hash(&mut h1);
    mix(&mut h2, rows.len() as u64);
    for row in rows {
        row.line_break.hash(&mut h1);
        mix(&mut h2, row.line_break as u64);
        row.soft_wrap_bridge.hash(&mut h1);
        mix(&mut h2, row.soft_wrap_bridge.len() as u64);
        row.cells.len().hash(&mut h1);
        mix(&mut h2, row.cells.len() as u64);
        for span in &row.cells {
            span.text.hash(&mut h1);
            span.style.hash(&mut h1);
            span.hyperlink.hash(&mut h1);
            for &b in span.text.as_bytes() {
                mix(&mut h2, u64::from(b));
            }
            mix(&mut h2, span.text.len() as u64);
            mix(&mut h2, u64::from(span.style.modifiers.bits()));
            if let Some(url) = &span.hyperlink {
                mix(&mut h2, url.len() as u64);
            }
        }
        row.copy_spans.len().hash(&mut h1);
        for cs in &row.copy_spans {
            cs.col_start.hash(&mut h1);
            cs.col_end.hash(&mut h1);
            match &cs.kind {
                CopySpanKind::LogicalRange { text, byte_start, byte_end } => {
                    0u8.hash(&mut h1);
                    text.hash(&mut h1);
                    byte_start.hash(&mut h1);
                    byte_end.hash(&mut h1);
                }
                CopySpanKind::Literal(s) => {
                    1u8.hash(&mut h1);
                    s.hash(&mut h1);
                }
                CopySpanKind::Separator(s) => {
                    2u8.hash(&mut h1);
                    s.hash(&mut h1);
                }
                CopySpanKind::Decoration => 3u8.hash(&mut h1),
            }
        }
        row.table_row.hash(&mut h1);
    }
    (rows.len(), h1.finish(), h2)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PanelRowToggle {
    Thinking(usize),
    Tool(usize),
}

pub(super) fn toggle_bool_override(map: &mut HashMap<usize, bool>, idx: usize, base: bool) {
    let next = !map.get(&idx).copied().unwrap_or(base);
    if next == base {
        map.remove(&idx);
    } else {
        map.insert(idx, next);
    }
}

pub(super) fn push_panel_toggle_hits<T>(
    rect: Rect,
    scroll: usize,
    toggles: &[Option<PanelRowToggle>],
    hits: &mut Vec<HitTarget<T>>,
    map_hit: impl Fn(PanelRowToggle) -> T,
) {
    for vis_y in 0..usize::from(rect.height) {
        if let Some(Some(toggle)) = toggles.get(scroll + vis_y) {
            hits.push(HitTarget {
                rect: Rect::new(rect.x, rect.y + vis_y as u16, rect.width, 1),
                value: map_hit(*toggle),
            });
        }
    }
}

pub(super) fn overrides_fingerprint(
    thinking_overrides: &HashMap<usize, bool>,
    tool_overrides: &HashMap<usize, bool>,
) -> u64 {
    if thinking_overrides.is_empty() && tool_overrides.is_empty() {
        return 0;
    }
    let mut h = 0xcbf29ce484222325u64;
    let mut mix = |v: u64| {
        h ^= v;
        h = h.wrapping_mul(0x100000001b3);
    };
    let mut t_entries: Vec<(usize, bool)> = thinking_overrides.iter().map(|(&k, &v)| (k, v)).collect();
    t_entries.sort_unstable();
    mix(1);
    for (k, v) in t_entries {
        mix(k as u64);
        mix(u64::from(v));
    }
    let mut tool_entries: Vec<(usize, bool)> = tool_overrides.iter().map(|(&k, &v)| (k, v)).collect();
    tool_entries.sort_unstable();
    mix(2);
    for (k, v) in tool_entries {
        mix(k as u64);
        mix(u64::from(v));
    }
    h.max(1)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn project_tagged_panel_rows(
    rows: &[StyledRow],
    row_kinds: &[BtwRowKind],
    width: usize,
    theme: &Theme,
    thinking_visible: bool,
    tools_expanded: bool,
    thinking_overrides: &HashMap<usize, bool>,
    tool_overrides: &HashMap<usize, bool>,
) -> (Vec<StyledRow>, Vec<Option<PanelRowToggle>>) {
    let wrap_w = width.max(1);
    let opts = WrapOptions {
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: true,
        ..WrapOptions::default()
    };
    let dim = theme.fg(ThemeToken::Dim);
    let mut out_rows = Vec::with_capacity(rows.len());
    let mut out_toggles: Vec<Option<PanelRowToggle>> = Vec::with_capacity(rows.len());
    let mut inputs: Vec<WrapInputSpan> = Vec::new();
    let mut push_wrapped = |row: &StyledRow, toggle: Option<PanelRowToggle>| {
        if row.cells.is_empty() {
            out_rows.push(row.clone());
            out_toggles.push(toggle);
            return;
        }
        inputs.clear();
        for s in &row.cells {
            inputs.push(WrapInputSpan::content(s.text.as_str(), s.style));
        }
        let wrapped = wrap_spans(&inputs, wrap_w, &opts);
        let count = wrapped.len();
        out_rows.extend(wrapped);
        out_toggles.extend(std::iter::repeat_n(toggle, count));
    };

    let mut idx = 0usize;
    let mut thinking_block = 0usize;
    let mut tool_block = 0usize;
    let mut current_tool: Option<(usize, bool)> = None;
    while idx < rows.len() {
        let kind = row_kinds.get(idx).copied().unwrap_or(BtwRowKind::Normal);
        match kind {
            BtwRowKind::Thinking => {
                current_tool = None;
                let block_id = thinking_block;
                thinking_block += 1;
                let expanded = thinking_overrides
                    .get(&block_id)
                    .copied()
                    .unwrap_or(thinking_visible);
                let start = idx;
                while idx < rows.len()
                    && row_kinds.get(idx).copied().unwrap_or(BtwRowKind::Normal) == BtwRowKind::Thinking
                {
                    idx += 1;
                }
                if expanded {
                    for row in &rows[start..idx] {
                        push_wrapped(row, Some(PanelRowToggle::Thinking(block_id)));
                    }
                } else {
                    let placeholder = StyledRow::from_parts(
                        vec![(
                            StyledSpan::new("▸ Thinking (click or Ctrl+T to expand)", dim),
                            CopySpanKind::Decoration,
                        )],
                        RowBreakKind::HardNewline,
                    );
                    push_wrapped(&placeholder, Some(PanelRowToggle::Thinking(block_id)));
                }
            }
            BtwRowKind::ToolSummary => {
                let block_id = tool_block;
                tool_block += 1;
                let has_details = row_kinds.get(idx + 1).copied() == Some(BtwRowKind::ToolDetail);
                let expanded = tool_overrides
                    .get(&block_id)
                    .copied()
                    .unwrap_or(tools_expanded);
                let toggle = has_details.then_some(PanelRowToggle::Tool(block_id));
                if has_details {
                    let mut summary_row = rows[idx].clone();
                    let cue = if expanded { " ▾" } else { " ▸" };
                    summary_row.cells.push(StyledSpan::new(cue, dim));
                    push_wrapped(&summary_row, toggle);
                } else {
                    push_wrapped(&rows[idx], toggle);
                }
                current_tool = has_details.then_some((block_id, expanded));
                idx += 1;
            }
            BtwRowKind::ToolDetail => {
                if let Some((block_id, expanded)) = current_tool {
                    if expanded {
                        push_wrapped(&rows[idx], Some(PanelRowToggle::Tool(block_id)));
                    }
                } else if tools_expanded {
                    push_wrapped(&rows[idx], None);
                }
                idx += 1;
            }
            BtwRowKind::Normal => {
                current_tool = None;
                push_wrapped(&rows[idx], None);
                idx += 1;
            }
        }
    }
    (out_rows, out_toggles)
}
