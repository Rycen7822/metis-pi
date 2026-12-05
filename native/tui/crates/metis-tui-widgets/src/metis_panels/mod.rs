mod bg_shell;
mod btw;
mod condense;
mod goal;
mod mcp;
mod subagents;

use metis_tui_render::{RowBreakKind, StyledRow, WrapInputSpan, WrapOptions, wrap_spans};

pub use bg_shell::{BackgroundShellWidget, BgShellAction, BgShellSession};
pub use btw::{BtwAccess, BtwAction, BtwPanel};
pub use condense::{
    CondenseField, CondenseFormAction, CondenseFormModal, CondenseOption, CondenseProgressWidget,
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

pub(super) fn wrap_panel_rows(rows: &[StyledRow], width: usize) -> Vec<StyledRow> {
    let wrap_w = width.max(1);
    let opts = WrapOptions {
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: true,
        ..WrapOptions::default()
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if row.cells.is_empty() {
            out.push(row.clone());
            continue;
        }
        let inputs: Vec<WrapInputSpan> = row
            .cells
            .iter()
            .map(|s| WrapInputSpan::content(s.text.clone(), s.style))
            .collect();
        out.extend(wrap_spans(&inputs, wrap_w, &opts));
    }
    out
}
