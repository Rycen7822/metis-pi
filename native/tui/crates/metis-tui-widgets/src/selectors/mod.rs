//! Unified Pi fuzzy matcher (`fuzzy.ts` parity), built-in selectors/modals
//! (`/model`, `/thinking`, `/scoped-models`, `/tree`, `/resume`, `/settings`,
//! `/login`, `/logout`, `/hotkeys`, `/session`), and `Ctrl+Shift+F` `SearchOverlay`.

mod fuzzy;
mod info;
mod model;
mod search;
mod session;
mod settings_auth;

pub use crate::tool_cards::BashExecutionCard;
pub use crate::ui::SelectorOutcome;
pub use fuzzy::{FuzzyMatch, fuzzy_filter, fuzzy_filter_indices, fuzzy_match};
pub use info::{CacheWasteBreakdown, HotkeyEntry, HotkeysModal, SessionStatsData, SessionStatsModal};
pub use model::{
    ModelChoice, ModelSelector, ModelSelectorAction, ScopedModelEntry, ScopedModelsAction,
    ScopedModelsSelector, ThinkingLevelChoice, ThinkingSelector, ThinkingSelectorAction,
};
pub use search::{
    SearchButton, SearchOverlay, SearchOverlayAction, find_normalized_matches,
    normalize_search_whitespace,
};
pub use session::{
    ResumeScope, ResumeSelector, ResumeSelectorAction, ResumeSessionItem, ResumeSort,
    TreeFilterMode, TreeNode, TreeSelector, TreeSelectorAction,
};
pub use settings_auth::{
    AuthLoginAction, AuthLoginModal, AuthLoginPhase, CredentialChoice, LogoutAction,
    LogoutSelector, SettingItem, SettingKind, SettingsAction, SettingsSelector,
};
