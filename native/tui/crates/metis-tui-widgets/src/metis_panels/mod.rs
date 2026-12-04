//! First-class Metis native UI panels and widgets:
//! - `BtwPanel`: 90%x70% side-session modal with read-only/read-write toggle & draft prompt
//! - `GoalPopup` & `GoalJudgeViewer`: scrollable plan/gate/judge views, inline note, `Esc -> op.cancel`
//! - `SubagentWidget` & `SubagentViewer`: animated clickable tree + multi-tab live transcript viewer
//! - `BackgroundShellWidget`: collapsible bottom shell tail panel (`alt+w/q/e/r` + click)
//! - `CondenseFormModal` & `CondenseProgressWidget`: `/pruner` structured form + live progress
//! - `McpPanel`: Pi built-in `/mcp` native management overlay

mod bg_shell;
mod btw;
mod condense;
mod goal;
mod mcp;
mod subagents;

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
