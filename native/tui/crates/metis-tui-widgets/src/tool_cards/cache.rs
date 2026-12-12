use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use metis_tui_render::{ColorCapability, StyledRow, Theme, ThemeToken};

use super::{
    BashExecutionCard, CodemodeExpansionState, CodemodeGroupStatus, CodemodeTreeCard,
    CompactToolCard, ThinkingBlockCard, ThinkingDisplayMode, ToolCardClickRegion, ToolCardStatus,
    ToolDiffPayload,
};

const TOOL_CARD_CACHE_CAP: usize = 128;
const TOOL_CARD_MAX_CACHED_ROWS: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct ToolCardCacheKey {
    hash_a: u64,
    hash_b: u64,
}

type CachedCardOutput = (Arc<[StyledRow]>, Arc<[ToolCardClickRegion]>);

#[derive(Default)]
struct ToolCardRowCache {
    map: HashMap<ToolCardCacheKey, CachedCardOutput>,
    order: VecDeque<ToolCardCacheKey>,
}

impl ToolCardRowCache {
    fn get(&mut self, key: ToolCardCacheKey) -> Option<CachedCardOutput> {
        self.map.get(&key).cloned()
    }

    fn insert(&mut self, key: ToolCardCacheKey, value: CachedCardOutput) {
        if value.0.len() > TOOL_CARD_MAX_CACHED_ROWS {
            return;
        }
        if let Some(slot) = self.map.get_mut(&key) {
            *slot = value;
            return;
        }
        while self.order.len() >= TOOL_CARD_CACHE_CAP {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(key);
        self.map.insert(key, value);
    }
}

thread_local! {
    static TOOL_CARD_CACHE: RefCell<ToolCardRowCache> = RefCell::new(ToolCardRowCache::default());
}

pub(super) fn cached_rows_or_build(
    key: ToolCardCacheKey,
    build: impl FnOnce() -> Vec<StyledRow>,
) -> Arc<[StyledRow]> {
    if let Some((hit, _)) = TOOL_CARD_CACHE.with(|c| c.borrow_mut().get(key)) {
        return hit;
    }
    let rows: Arc<[StyledRow]> = Arc::from(build());
    let empty: Arc<[ToolCardClickRegion]> = Arc::from([]);
    TOOL_CARD_CACHE.with(|c| c.borrow_mut().insert(key, (Arc::clone(&rows), empty)));
    rows
}

pub(super) fn cached_rows_and_regions_or_build(
    key: ToolCardCacheKey,
    build: impl FnOnce() -> (Vec<StyledRow>, Vec<ToolCardClickRegion>),
) -> CachedCardOutput {
    if let Some(hit) = TOOL_CARD_CACHE.with(|c| c.borrow_mut().get(key)) {
        return hit;
    }
    let (rows, regions) = build();
    let val: CachedCardOutput = (Arc::from(rows), Arc::from(regions));
    TOOL_CARD_CACHE.with(|c| c.borrow_mut().insert(key, (Arc::clone(&val.0), Arc::clone(&val.1))));
    val
}

struct DualHasher {
    h1: DefaultHasher,
    h2: u64,
}

impl DualHasher {
    fn new(tag: u8) -> Self {
        let mut s = Self {
            h1: DefaultHasher::new(),
            h2: 0xcbf29ce484222325,
        };
        s.write_u64(u64::from(tag));
        s
    }

    fn write_u64(&mut self, v: u64) {
        v.hash(&mut self.h1);
        self.h2 ^= v;
        self.h2 = self.h2.wrapping_mul(0x100000001b3);
    }

    fn write_str(&mut self, s: &str) {
        s.hash(&mut self.h1);
        self.write_u64(s.len() as u64);
        for &b in s.as_bytes() {
            self.h2 ^= u64::from(b);
            self.h2 = self.h2.wrapping_mul(0x100000001b3);
        }
    }

    fn write_opt_str(&mut self, s: Option<&str>) {
        match s {
            Some(v) => {
                self.write_u64(1);
                self.write_str(v);
            }
            None => self.write_u64(0),
        }
    }

    fn write_theme(&mut self, theme: &Theme) {
        self.write_str(&theme.name);
        theme.appearance.hash(&mut self.h1);
        for &(tok, _) in ThemeToken::ALL {
            let st = theme.fg(tok);
            st.hash(&mut self.h1);
            self.write_u64(u64::from(st.modifiers.bits()));
        }
    }

    fn write_compact(&mut self, card: &CompactToolCard) {
        self.write_str(&card.tool_call_id);
        self.write_opt_str(card.parent_tool_call_id.as_deref());
        self.write_opt_str(card.group_id.as_deref());
        self.write_u64(card.call_sequence.unwrap_or(u64::MAX));
        self.write_str(&card.tool_name);
        self.write_opt_str(card.args_summary.as_deref());
        self.write_opt_str(card.tool_summary.as_deref());
        self.write_opt_str(card.codemode_script.as_deref());
        self.write_u64(card.codemode_groups.len() as u64);
        for group in &card.codemode_groups {
            self.write_str(&group.id);
            self.write_str(&group.summary);
            self.write_opt_str(group.parent_group_id.as_deref());
            self.write_u64(match group.status {
                CodemodeGroupStatus::Running => 1,
                CodemodeGroupStatus::Succeeded => 2,
                CodemodeGroupStatus::Failed => 3,
            });
            self.write_u64(group.sequence);
            self.write_opt_str(group.error.as_deref());
        }
        match card.status {
            ToolCardStatus::Pending => self.write_u64(1),
            ToolCardStatus::Running => self.write_u64(2),
            ToolCardStatus::Succeeded { duration_ms } => {
                self.write_u64(3);
                duration_ms.hash(&mut self.h1);
                self.write_u64(duration_ms.unwrap_or(u64::MAX));
            }
            ToolCardStatus::Failed { duration_ms, exit_code } => {
                self.write_u64(4);
                duration_ms.hash(&mut self.h1);
                exit_code.hash(&mut self.h1);
                self.write_u64(duration_ms.unwrap_or(u64::MAX));
                self.write_u64(exit_code.unwrap_or(-1) as u64);
            }
        }
        self.write_str(&card.output_preview);
        match &card.diff {
            None => self.write_u64(0),
            Some(ToolDiffPayload::BeforeAfter { old, new, language }) => {
                self.write_u64(1);
                self.write_str(old);
                self.write_str(new);
                self.write_opt_str(language.as_deref());
            }
            Some(ToolDiffPayload::Unified { diff, language }) => {
                self.write_u64(2);
                self.write_str(diff);
                self.write_opt_str(language.as_deref());
            }
        }
        self.write_opt_str(card.language.as_deref());
        self.write_u64(u64::from(card.truncated));
        self.write_u64(u64::from(card.background));
        self.write_u64(u64::from(card.history_missing_result));
        self.write_u64(card.total_lines.unwrap_or(usize::MAX) as u64);
        match &card.custom_rendered_lines {
            None => self.write_u64(0),
            Some(lines) => {
                self.write_u64(1);
                self.write_u64(lines.len() as u64);
                for line in lines {
                    self.write_str(line);
                }
            }
        }
        self.write_u64(match card.expanded_override {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        });
    }

    fn write_tree(&mut self, tree: &CodemodeTreeCard, depth: usize) {
        self.write_u64(depth as u64);
        self.write_compact(&tree.root);
        self.write_u64(tree.children.len() as u64);
        if depth <= 16 {
            for child in &tree.children {
                self.write_tree(child, depth + 1);
            }
        }
    }

    fn write_codemode_expansion(&mut self, expansion: Option<&CodemodeExpansionState>) {
        let Some(exp) = expansion else {
            self.write_u64(0);
            return;
        };
        self.write_u64(1);
        for flag in [exp.script, exp.output, exp.all_calls] {
            self.write_u64(match flag {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            });
        }
        let mut sorted: Vec<(&str, bool)> = exp.children.iter().map(|(k, &v)| (k.as_str(), v)).collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));
        self.write_u64(sorted.len() as u64);
        for (k, v) in sorted {
            self.write_str(k);
            self.write_u64(u64::from(v));
        }
    }

    fn finish(self) -> ToolCardCacheKey {
        ToolCardCacheKey {
            hash_a: self.h1.finish(),
            hash_b: self.h2,
        }
    }
}

pub(super) fn cache_key_compact(
    card: &CompactToolCard,
    width: usize,
    theme: &Theme,
    global_expanded: bool,
    color_cap: ColorCapability,
) -> ToolCardCacheKey {
    let mut h = DualHasher::new(1);
    h.write_u64(width as u64);
    h.write_u64(u64::from(global_expanded));
    color_cap.hash(&mut h.h1);
    h.write_u64(color_cap as u64);
    h.write_theme(theme);
    h.write_compact(card);
    h.finish()
}

pub(super) fn cache_key_tree(
    tree: &CodemodeTreeCard,
    width: usize,
    theme: &Theme,
    global_expanded: bool,
    expansion: Option<&CodemodeExpansionState>,
    color_cap: ColorCapability,
) -> ToolCardCacheKey {
    let mut h = DualHasher::new(2);
    h.write_u64(width as u64);
    h.write_u64(u64::from(global_expanded));
    color_cap.hash(&mut h.h1);
    h.write_u64(color_cap as u64);
    h.write_theme(theme);
    h.write_tree(tree, 0);
    h.write_codemode_expansion(expansion);
    h.finish()
}

pub(super) fn cache_key_thinking(
    card: &ThinkingBlockCard,
    width: usize,
    theme: &Theme,
    mode: ThinkingDisplayMode,
) -> ToolCardCacheKey {
    let mut h = DualHasher::new(3);
    h.write_u64(width as u64);
    h.write_u64(mode as u64);
    h.write_theme(theme);
    h.write_str(&card.text);
    h.write_u64(card.duration_ms.unwrap_or(u64::MAX));
    h.finish()
}

pub(super) fn cache_key_bash(card: &BashExecutionCard, width: usize, theme: &Theme) -> ToolCardCacheKey {
    let mut h = DualHasher::new(4);
    h.write_u64(width as u64);
    h.write_theme(theme);
    h.write_str(&card.command);
    h.write_u64(u64::from(card.exclude_from_context));
    h.write_u64(u64::from(card.running));
    h.write_u64(card.exit_code.unwrap_or(-1) as u64);
    card.exit_code.hash(&mut h.h1);
    h.write_u64(card.duration_ms.unwrap_or(u64::MAX));
    h.write_str(&card.output);
    h.write_u64(u64::from(card.expanded));
    h.finish()
}
