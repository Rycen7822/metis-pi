mod bg_shell;
mod btw;
mod condense;
mod context_view;
mod custom_providers;
mod goal;
mod mcp;
mod subagents;
mod usage;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use metis_tui_render::{CopySpanKind, RowBreakKind, StyledRow, WrapInputSpan, WrapOptions, wrap_spans};

pub use bg_shell::{BackgroundShellWidget, BgShellAction, BgShellSession};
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

pub(super) fn wrap_panel_rows(rows: &[StyledRow], width: usize) -> Vec<StyledRow> {
    let wrap_w = width.max(1);
    let opts = WrapOptions {
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: true,
        ..WrapOptions::default()
    };
    let mut out = Vec::with_capacity(rows.len());
    let mut inputs: Vec<WrapInputSpan> = Vec::new();
    for row in rows {
        if row.cells.is_empty() {
            out.push(row.clone());
            continue;
        }
        inputs.clear();
        for s in &row.cells {
            inputs.push(WrapInputSpan::content(s.text.as_str(), s.style));
        }
        out.extend(wrap_spans(&inputs, wrap_w, &opts));
    }
    out
}
