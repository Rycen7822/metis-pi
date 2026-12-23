use std::time::Duration;

use metis_tui_render::{
    CellBuffer, ColorCapability, Rect, RowBreakKind, SelectionExtractor,
    SelectionRange, Style, StyledRow, StyledSpan, Theme, ThemeToken,
};
use metis_tui_widgets::*;
use serde_json::{Value, json};

fn buf_text(buf: &CellBuffer) -> String {
    let mut out = String::new();
    for y in 0..buf.height() {
        for x in 0..buf.width() {
            if let Some(c) = buf.get(x, y)
                && c.width > 0
            {
                out.push_str(&c.grapheme);
            }
        }
        out.push('\n');
    }
    out
}

#[test]
fn working_indicator_shimmer_ticks_reduced_motion_and_zero_idle_timers() {
    let theme = Theme::metis_default();
    let mut w = WorkingIndicator::new();

    assert_eq!(w.next_tick_interval(), None);
    assert!(!w.tick());
    assert!(w.render_row(80, &theme).is_none());

    w.set_snapshot(WorkingSnapshot {
        active: true,
        phase: ActivityPhase::Writing,
        elapsed_ms: 68_000,
        thinking_ms: 4_000,
        thinking_open: false,
        active_tool_first: Some("bash".into()),
        active_tool_count: 3,
        input_tokens: 12_400,
        output_tokens: 950,
        tokens_per_sec: Some(42.5),
        custom_label: None,
    });
    assert_eq!(w.next_tick_interval(), Some(WORKING_TICK_INTERVAL));
    let row0 = w.render_row(120, &theme).expect("active row");
    let plain = row0.plain_text();
    assert!(plain.contains("Writing"), "{plain}");
    assert!(plain.contains("1m 08s"), "{plain}");
    assert!(plain.contains("thought for 4s"), "{plain}");
    assert!(plain.contains("↑12.4k ↓950"), "{plain}");
    assert!(plain.contains("42.5 tok/s"), "{plain}");
    assert!(plain.contains("bash +2"), "{plain}");
    assert!(plain.contains(INTERRUPT_HINT), "{plain}");

    assert_eq!(
        SelectionExtractor::extract(std::slice::from_ref(&row0), SelectionRange::new(0, 0, 0, 120)),
        None
    );

    for _ in 0..8 {
        assert!(w.tick());
    }
    let row8 = w.render_row(120, &theme).expect("ticked row");
    assert_ne!(row0.cells, row8.cells);
    assert!(shimmer_cell_color(0.0).is_some());
    assert!(shimmer_cell_color(5.5).is_none());
    assert!(shimmer_phase(10, 7).head > shimmer_phase(0, 7).head);

    w.reduced_motion = true;
    assert_eq!(w.next_tick_interval(), Some(Duration::from_secs(1)));
    assert!(w.tick());
    let static_row = w.render_row(120, &theme).expect("static row");
    assert!(static_row.plain_text().contains("Writing"));

    w.reduced_motion = false;
    w.set_snapshot(WorkingSnapshot {
        active: true,
        phase: ActivityPhase::WaitingForInput,
        ..Default::default()
    });
    assert!(w.render_row(80, &theme).unwrap().plain_text().contains("Waiting for input"));
    w.set_snapshot(WorkingSnapshot { active: false, ..Default::default() });
    assert_eq!(w.next_tick_interval(), None);
    assert_eq!(w.frame(), 0);
}

#[test]
fn codex_header_and_footer_disclosures_speed_and_goal_click() {
    let theme = Theme::metis_default();
    let header = CodexHeader {
        pi_version: "1.11.0".into(),
        metis_version: "0.9.0".into(),
        session_name: Some("rust-tui".into()),
        model_id: Some("claude-sonnet-4".into()),
        routed_model_id: Some("claude-opus-4".into()),
        is_subscription: true,
        thinking_level: Some("high".into()),
        cwd: "/home/alice/repo".into(),
        git: Some(GitChangeSummary {
            branch: Some("feat/rust-tui".into()),
            additions: 42,
            deletions: 7,
            modified_files: 3,
        }),
    };
    let hrows = header.render_rows(120, &theme);
    assert_eq!(hrows.len(), 2);
    assert_eq!(hrows[0].plain_text(), "Pi 1.11.0 · metis-pi 0.9.0");
    assert_eq!(hrows[1].plain_text(), "claude-sonnet-4 · /home/alice/repo");

    let mut tracker = OutputSpeedTracker::default();
    tracker.record(1_000, 10);
    tracker.record(2_000, 60);
    let est = tracker.sample().expect("live estimate");
    assert!(est.estimated);
    assert!((est.tokens_per_sec - 50.0).abs() < 0.01);
    tracker.record_completed(120, 2_000);
    let cal = tracker.sample().expect("calibrated");
    assert!(!cal.estimated);
    assert!((cal.tokens_per_sec - 60.0).abs() < 0.01);

    let snap = FooterSnapshot {
        cwd: "/home/alice/repo".into(),
        session_name: Some("sprint".into()),
        model_id: Some("claude-sonnet".into()),
        routed_model_id: Some("claude-opus".into()),
        provider: Some("anthropic".into()),
        is_subscription: true,
        billing_label: None,
        thinking_level: Some("high".into()),
        model_context_window: None,
        context_usage: Some(ContextUsageDisplay {
            tokens: Some(165_000),
            context_window: 200_000,
            percent: Some(82.5),
            source: ContextUsageSource::Live,
        }),
        has_session_usage: false,
        session_input_tokens: 18_500,
        session_output_tokens: 2_300,
        cache_hit_pct: Some(91.2),
        cost_usd: Some(0.14),
        speed: Some(cal),
        git: Some(GitChangeSummary {
            branch: Some("main".into()),
            additions: 15,
            deletions: 4,
            modified_files: 2,
        }),
        extension_statuses: vec![
            ExtensionStatus { key: METIS_GOAL_STATUS_ID.into(), text: "Goal: ship widgets".into() },
            ExtensionStatus {
                key: METIS_CONDENSE_STATUS_ID.into(),
                text: "Pruned 3 batches\nSaved 14.2k tokens across 2 rounds".into(),
            },
        ],
    };

    let mut footer = CodexFooter::default();
    let mut buf = CellBuffer::new(120, 8);
    let bounds = buf.bounds();
    let painted = footer.render(&mut buf, bounds, &snap, &theme);
    assert!(painted >= 3);
    let rendered = buf_text(&buf);
    assert!(rendered.contains("claude-sonnet (sub) · high · anthropic"), "{rendered}");
    assert!(rendered.contains("cache 91.2%"), "{rendered}");
    assert!(rendered.contains("gen≈(last) 60 tok/s"), "{rendered}");
    assert!(rendered.contains("+15 -4"), "{rendered}");
    assert!(!rendered.contains("+15 -4 ~2"), "{rendered}");
    assert!(!rendered.contains("~/repo (main)"));

    let loc_rect = footer
        .hit_targets()
        .iter()
        .find(|t| t.value == FooterTarget::Location)
        .expect("location hit")
        .rect;
    assert_eq!(
        footer.handle_mouse(MouseEvent::left_click(loc_rect.x, loc_rect.y)),
        Some(FooterAction::ToggledLocation(true))
    );
    buf.clear();
    footer.render(&mut buf, bounds, &snap, &theme);
    assert!(buf_text(&buf).contains("~/repo (main)"));

    let goal_rect = footer
        .hit_targets()
        .iter()
        .find(|t| t.value == FooterTarget::Goal)
        .expect("goal hit")
        .rect;
    assert_eq!(footer.handle_mouse(MouseEvent::left_press(goal_rect.x, goal_rect.y)), None);
    assert_eq!(
        footer.handle_mouse(MouseEvent::new(MouseKind::Drag, MouseButton::Left, goal_rect.x + 1, goal_rect.y)),
        None
    );
    assert_eq!(footer.handle_mouse(MouseEvent::left_release(goal_rect.x, goal_rect.y)), None);

    assert_eq!(footer.handle_mouse(MouseEvent::left_press(goal_rect.x, goal_rect.y)), None);
    assert_eq!(
        footer.handle_mouse(MouseEvent::left_release(goal_rect.x, goal_rect.y)),
        Some(FooterAction::OpenGoal)
    );

    let prune_rect = footer
        .hit_targets()
        .iter()
        .find(|t| t.value == FooterTarget::Prune)
        .expect("prune hit")
        .rect;
    assert_eq!(
        footer.handle_mouse(MouseEvent::left_click(prune_rect.x, prune_rect.y)),
        Some(FooterAction::ToggledPrune(true))
    );
    buf.clear();
    footer.render(&mut buf, bounds, &snap, &theme);
    assert!(buf_text(&buf).contains("Saved 14.2k tokens"));
}

#[test]
fn tool_cards_all_builtin_verbs_generic_cap_and_nested_codemode_tree() {
    let theme = Theme::metis_default();
    let known = [
        "read", "edit", "write", "bash", "powershell", "find", "grep", "ls", "codemode", "tool_search",
        "neural-search", "session_recall", "web-access", "condense", "subagents",
    ];
    for name in known {
        assert_ne!(KnownToolKind::classify(name), KnownToolKind::Generic, "{name}");
    }
    assert_eq!(KnownToolKind::classify("third_party_magic"), KnownToolKind::Generic);

    let mut generic = CompactToolCard::new("t-ext", "custom_ext");
    generic.status = ToolCardStatus::Succeeded { duration_ms: Some(250) };
    generic.output_preview = (0..120)
        .map(|i| format!("\x1b[31mline {i}\x1b[0m"))
        .collect::<Vec<_>>()
        .join("\n");
    let collapsed = generic.render_rows(80, &theme, false, ColorCapability::TrueColor);
    assert!(collapsed.len() <= COLLAPSED_PREVIEW_LINES + 2);
    assert!(collapsed[0].plain_text().contains("ext"));
    let expanded = generic.render_rows(80, &theme, true, ColorCapability::TrueColor);
    assert!(expanded.len() <= GENERIC_FALLBACK_MAX_LINES + 3);
    assert!(!expanded[1].plain_text().contains('\x1b'));

    let mut mcp_json = CompactToolCard::new("t-pwc", "paperswithcode/search_papers");
    mcp_json.status = ToolCardStatus::Succeeded { duration_ms: Some(4000) };
    let json_items = (0..40)
        .map(|i| format!(r#"{{"id":"{i}","title":"Spatial Reasoning Paper {i}"}}"#))
        .collect::<Vec<_>>()
        .join(",");
    mcp_json.output_preview = format!(r#"{{"results":[{json_items}]}}"#);
    let mcp_json_collapsed = mcp_json.render_rows(80, &theme, false, ColorCapability::TrueColor);
    assert_eq!(mcp_json_collapsed.len(), COLLAPSED_PREVIEW_LINES + 2);
    assert!(mcp_json_collapsed.last().unwrap().plain_text().contains("(Ctrl+O to expand)"));
    let mcp_json_expanded = mcp_json.render_rows(80, &theme, true, ColorCapability::TrueColor);
    assert!(mcp_json_expanded.len() > COLLAPSED_PREVIEW_LINES + 2);

    let mut mcp_para = CompactToolCard::new("t-ax", "alphaxiv/discover_papers");
    mcp_para.status = ToolCardStatus::Succeeded { duration_ms: Some(900) };
    mcp_para.output_preview = (1..=8)
        .map(|i| format!("{i}. [ID=2611.0000{i}] {}", "long wrapped abstract text ".repeat(12)))
        .collect::<Vec<_>>()
        .join("\n");
    let mcp_para_collapsed = mcp_para.render_rows(80, &theme, false, ColorCapability::TrueColor);
    assert_eq!(mcp_para_collapsed.len(), COLLAPSED_PREVIEW_LINES + 2);
    assert!(mcp_para_collapsed.last().unwrap().plain_text().contains("(Ctrl+O to expand)"));

    let mut root = CompactToolCard::new("cm-1", "codemode");
    root.args_summary = Some(r#"{"code":"const x = 1;"}"#.into());
    root.codemode_script = Some("const x = await tools.read({ path: 'src/lib.rs' });\nreturn x;".into());
    root.output_preview = "Script completed\nWall time 0.4 seconds\nOutput:\n==> text 1/1 <==\n{\"raw\":true}".into();
    root.status = ToolCardStatus::Succeeded { duration_ms: Some(400) };

    let mut child0 = CompactToolCard::new("c-0", "bash");
    child0.parent_tool_call_id = Some("cm-1".into());
    child0.args_summary = Some("printf ok".into());
    child0.output_preview = "ok".into();
    child0.status = ToolCardStatus::Succeeded { duration_ms: Some(15) };

    let mut child1 = CompactToolCard::new("c-1", "read");
    child1.parent_tool_call_id = Some("cm-1".into());
    child1.args_summary = Some("src/lib.rs".into());
    child1.output_preview = "fn main() {}".into();
    child1.status = ToolCardStatus::Succeeded { duration_ms: Some(12) };

    let mut child2 = CompactToolCard::new("c-2", "grep");
    child2.parent_tool_call_id = Some("cm-1".into());
    child2.args_summary = Some("WorkingIndicator".into());
    child2.status = ToolCardStatus::Succeeded { duration_ms: Some(18) };

    let trees = CodemodeTreeCard::from_flat_calls(vec![root, child0, child1, child2]);
    assert_eq!(trees.len(), 1);
    assert_eq!(trees[0].children.len(), 3);
    let rows = trees[0].render_rows(90, &theme, false, ColorCapability::TrueColor);
    let joined: String = rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
    assert_eq!(rows[0].plain_text().trim(), "codemode", "{joined}");
    assert!(!joined.contains(r#"{"code""#), "must not dump raw JSON args: {joined}");
    assert!(!joined.contains("Script completed"), "collapsed codemode must hide raw output: {joined}");
    assert!(!joined.contains("{\"raw\":true}"), "collapsed codemode must hide JSON output: {joined}");
    assert!(joined.contains("• Ran printf ok"), "{joined}");
    assert!(joined.contains("• Explored"), "{joined}");
    assert!(joined.contains("Read src/lib.rs"), "{joined}");
    assert!(joined.contains("Search WorkingIndicator"), "{joined}");
    assert!(!joined.contains("fn main() {}"), "collapsed exploration read must hide file body: {joined}");
    assert!(joined.contains("Took 0.4s"), "{joined}");

    let exp_rows = trees[0].render_rows(90, &theme, true, ColorCapability::TrueColor);
    let exp_joined: String = exp_rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
    assert!(exp_joined.contains("const x = await tools.read"), "expanded codemode shows script: {exp_joined}");
    assert!(exp_joined.contains("Script output"), "expanded codemode shows script output heading: {exp_joined}");
    assert!(exp_joined.contains("{\"raw\":true}"), "expanded codemode shows stripped script output: {exp_joined}");
    assert!(!exp_joined.contains("Script completed"), "expanded codemode strips redundant header: {exp_joined}");
}

#[test]
fn diff_card_and_thinking_block_copy_provenance_exclude_gutters_and_hidden_text() {
    let theme = Theme::metis_default();
    let mut edit = CompactToolCard::new("ed-1", "edit");
    edit.args_summary = Some("src/main.rs".into());
    edit.status = ToolCardStatus::Succeeded { duration_ms: Some(50) };
    edit.diff = Some(ToolDiffPayload::BeforeAfter {
        old: "fn greet() {\n    println!(\"old\");\n}\n".into(),
        new: "fn greet() {\n    println!(\"new\");\n}\n".into(),
        language: Some("rs".into()),
    });

    let rows = edit.render_rows(90, &theme, true, ColorCapability::TrueColor);
    let copied = SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, rows.len() - 1, 90))
        .expect("diff body copyable");
    assert!(copied.contains("println!(\"new\");"), "{copied}");
    assert!(!copied.contains("│"), "{copied}");
    assert!(copied.contains("Edited src/main.rs"), "{copied}");

    let mut state = CardDisplayState::default();
    assert!(state.handle_key(KeyEvent::ctrl('o')));
    assert!(state.tools_expanded);
    assert!(state.handle_key(KeyEvent::ctrl('t')));
    assert_eq!(state.thinking_mode, ThinkingDisplayMode::Peek);
    assert!(state.handle_key(KeyEvent::ctrl('t')));
    assert_eq!(state.thinking_mode, ThinkingDisplayMode::Expanded);
    assert!(state.handle_key(KeyEvent::ctrl('t')));
    assert_eq!(state.thinking_mode, ThinkingDisplayMode::Hidden);

    let thinking = ThinkingBlockCard::new("SECRET_CHAIN_OF_THOUGHT_LINE", Some(3200));
    let hidden_rows = thinking.render_rows(80, &theme, ThinkingDisplayMode::Hidden);
    assert!(!hidden_rows[0].plain_text().contains("SECRET_CHAIN_OF_THOUGHT"));
    assert_eq!(
        SelectionExtractor::extract(&hidden_rows, SelectionRange::new(0, 0, hidden_rows.len() - 1, 80)),
        None
    );

    let peek_rows = thinking.render_rows(80, &theme, ThinkingDisplayMode::Peek);
    assert!(peek_rows.iter().any(|r| r.plain_text().contains("SECRET_CHAIN_OF_THOUGHT")));
    assert_eq!(
        SelectionExtractor::extract(&peek_rows, SelectionRange::new(0, 0, peek_rows.len() - 1, 80)),
        Some("SECRET_CHAIN_OF_THOUGHT_LINE".to_string())
    );

    let exp_rows = thinking.render_rows(80, &theme, ThinkingDisplayMode::Expanded);
    let exp_copied = SelectionExtractor::extract(&exp_rows, SelectionRange::new(0, 0, exp_rows.len() - 1, 80))
        .expect("expanded thinking copyable");
    assert_eq!(exp_copied, "SECRET_CHAIN_OF_THOUGHT_LINE");

    let long_thinking = ThinkingBlockCard::new(
        (1..=12).map(|i| format!("step {i}\n")).collect::<Vec<_>>().join("\n"),
        Some(4_000),
    );
    let (tail_peek, total_body) = long_thinking.render_rows_with_options(
        80,
        &theme,
        ThinkingDisplayMode::Peek,
        ThinkingRenderOptions::default(),
    );
    assert!(total_body > THINKING_PEEK_LINES);
    assert!(tail_peek[0].plain_text().contains("above of"));
    assert!(tail_peek.last().unwrap().plain_text().contains("step 12"));

    let group = ExplorationGroupCard {
        members: vec![
            ExplorationMember {
                tool_call_id: "e1".into(),
                tool_name: "read".into(),
                args_summary: Some("src/lib.rs:1-40".into()),
                status: ToolCardStatus::Succeeded { duration_ms: Some(5) },
                output_preview: "hidden body".into(),
                image_count: 1,
            },
            ExplorationMember {
                tool_call_id: "e2".into(),
                tool_name: "grep".into(),
                args_summary: Some("\"foo\" in src/".into()),
                status: ToolCardStatus::Succeeded { duration_ms: Some(9) },
                output_preview: "hidden match".into(),
                image_count: 0,
            },
        ],
    };
    let g_rows = group.render_rows(90, &theme, false, ColorCapability::TrueColor);
    let g_text: String = g_rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
    assert!(g_text.contains("• Explored"), "{g_text}");
    assert!(g_text.contains("  └ Read src/lib.rs:1-40"), "{g_text}");
    assert!(g_text.contains("    Search \"foo\" in src/"), "{g_text}");
    assert!(g_text.contains("1 image"), "{g_text}");
    assert!(!g_text.contains("hidden body"), "{g_text}");

    let mut shell = CompactToolCard::new("sh-1", "bash");
    shell.args_summary = Some("echo a\necho b\necho c\necho d".into());
    shell.status = ToolCardStatus::Succeeded { duration_ms: Some(15) };
    shell.output_preview = (1..=10).map(|i| format!("line-{i}")).collect::<Vec<_>>().join("\n");
    let sh_rows = shell.render_rows(80, &theme, false, ColorCapability::TrueColor);
    let sh_text: String = sh_rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
    assert!(sh_text.contains("• Ran echo a"), "{sh_text}");
    assert!(sh_text.contains("  │ echo b"), "{sh_text}");
    assert!(sh_text.contains("  └ line-1"), "{sh_text}");
    assert!(sh_text.contains("line-10"), "{sh_text}");
    assert!(sh_text.contains("… +6 lines"), "{sh_text}");
}

#[test]
fn fuzzy_matching_matches_pi_tui_contiguous_and_alpha_digit_swap() {
    let exact = fuzzy_match("opus", "opus");
    let contig = fuzzy_match("opus", "openrouter/anthropic/claude-opus");
    let scattered = fuzzy_match("opus", "openrouter/anthropic/claude-oxpxuxs");
    assert!(exact.matches && contig.matches && scattered.matches);
    assert!(exact.score < contig.score);
    assert!(contig.score < scattered.score);

    assert!(!fuzzy_match("zzz", "claude-opus").matches);

    let direct = fuzzy_match("o4", "openai/o4-mini");
    let swapped = fuzzy_match("4o", "openai/o4-mini");
    assert!(direct.matches && swapped.matches);
    assert!((swapped.score - (direct.score + 5.0)).abs() < 1e-6);

    let swap_rev = fuzzy_match("o4", "openai/gpt-4o");
    assert!(swap_rev.matches);

    let models = vec![
        "anthropic/claude-opus-4".to_string(),
        "openai/gpt-4o".to_string(),
        "openai/o4-mini".to_string(),
    ];
    let filtered = fuzzy_filter(&models, "openai 4o", |s| s.clone());
    assert_eq!(filtered, vec!["openai/gpt-4o", "openai/o4-mini"]);
}

#[test]
fn pi_selectors_state_transitions_and_host_actions() {
    let mut ms = ModelSelector::new(vec![
        ModelChoice {
            provider: "anthropic".into(),
            model_id: "claude-opus-4".into(),
            display_name: "Claude Opus 4".into(),
            label: None,
            rank: 0,
            context_window: Some(200_000),
            input_cost_per_m: Some(15.0),
            output_cost_per_m: Some(75.0),
            is_subscription: false,
            is_current: false,
        },
        ModelChoice {
            provider: "openai".into(),
            model_id: "gpt-4o".into(),
            display_name: "GPT-4o".into(),
            label: None,
            rank: 0,
            context_window: Some(128_000),
            input_cost_per_m: Some(2.5),
            output_cost_per_m: Some(10.0),
            is_subscription: true,
            is_current: true,
        },
    ]);
    for ch in "opus".chars() {
        ms.handle_key(KeyEvent::char(ch));
    }
    assert_eq!(ms.filtered_len(), 1);
    assert_eq!(
        ms.handle_key(KeyEvent::ctrl('s')),
        SelectorOutcome::Action(ModelSelectorAction::Select {
            provider: "anthropic".into(),
            model_id: "claude-opus-4".into(),
            persist: true,
        })
    );

    let mut ts = ThinkingSelector::default_levels("medium");
    ts.handle_key(KeyEvent::named(KeyCode::Down));
    assert_eq!(
        ts.handle_key(KeyEvent::ctrl('s')),
        SelectorOutcome::Action(ThinkingSelectorAction::Select {
            level: "high".into(),
            persist: true,
        })
    );

    let mut sm = ScopedModelsSelector::new(vec![
        ScopedModelEntry {
            provider: "anthropic".into(),
            model_id: "sonnet".into(),
            label: None,
            rank: 0,
            enabled: true,
        },
        ScopedModelEntry {
            provider: "anthropic".into(),
            model_id: "opus".into(),
            label: None,
            rank: 0,
            enabled: false,
        },
        ScopedModelEntry {
            provider: "openai".into(),
            model_id: "o4-mini".into(),
            label: None,
            rank: 0,
            enabled: false,
        },
    ]);
    sm.handle_key(KeyEvent::ctrl('p'));
    assert_eq!(sm.enabled_models(), vec!["anthropic/sonnet", "anthropic/opus"]);
    sm.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::ALT));
    assert_eq!(sm.enabled_models(), vec!["anthropic/opus", "anthropic/sonnet"]);
    assert_eq!(
        sm.handle_key(KeyEvent::ctrl('s')),
        SelectorOutcome::Action(ScopedModelsAction::Save {
            models: vec!["anthropic/opus".into(), "anthropic/sonnet".into()],
        })
    );

    let mut tree = TreeSelector::new(vec![
        TreeNode {
            entry_id: "e1".into(),
            parent_id: None,
            depth: 0,
            entry_type: "message".into(),
            role: Some("user".into()),
            timestamp: "10:00".into(),
            label: None,
            preview: "hello".into(),
            is_active_branch: true,
            has_children: true,
        },
        TreeNode {
            entry_id: "e2".into(),
            parent_id: Some("e1".into()),
            depth: 1,
            entry_type: "tool_result".into(),
            role: Some("toolResult".into()),
            timestamp: "10:01".into(),
            label: Some("checkpoint".into()),
            preview: "read ok".into(),
            is_active_branch: false,
            has_children: false,
        },
    ]);
    tree.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CTRL));
    assert_eq!(tree.visible_indices(), vec![0]);
    tree.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CTRL));
    assert_eq!(tree.visible_indices(), vec![0, 1]);
    tree.handle_key(KeyEvent::ctrl('l'));
    assert_eq!(tree.visible_indices(), vec![1]);
    tree.handle_key(KeyEvent::ctrl('u'));
    assert_eq!(tree.visible_indices(), vec![0]);
    tree.handle_key(KeyEvent::ctrl('o'));
    assert_eq!(tree.visible_indices(), vec![1]);
    tree.handle_key(KeyEvent::ctrl('t'));
    assert_eq!(tree.visible_indices(), vec![0]);
    tree.handle_key(KeyEvent::ctrl('a'));
    assert_eq!(tree.visible_indices(), vec![0, 1]);
    tree.handle_key(KeyEvent::shift('T'));
    assert!(tree.show_timestamps);
    tree.handle_key(KeyEvent::shift('L'));
    assert!(tree.is_editing_label());
    for ch in "main".chars() {
        tree.handle_key(KeyEvent::char(ch));
    }
    assert_eq!(
        tree.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(TreeSelectorAction::SetLabel {
            entry_id: "e1".into(),
            label: Some("main".into()),
        })
    );
    tree.handle_key(KeyEvent::named(KeyCode::Enter));
    assert!(tree.is_prompting_summarize());
    tree.handle_key(KeyEvent::named(KeyCode::Down));
    assert_eq!(
        tree.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(TreeSelectorAction::Navigate {
            entry_id: "e1".into(),
            summarize: true,
            custom_instructions: None,
        })
    );

    let mut rs = ResumeSelector::new(vec![
        ResumeSessionItem {
            session_id: "s1".into(),
            name: Some("Alpha".into()),
            cwd: "/work/a".into(),
            path: "/home/u/.pi/s1.jsonl".into(),
            updated_at_ms: 100,
            message_count: 5,
            preview: "first".into(),
            is_local: true,
            parent_session_path: None,
        },
        ResumeSessionItem {
            session_id: "s2".into(),
            name: None,
            cwd: "/work/b".into(),
            path: "/home/u/.pi/s2.jsonl".into(),
            updated_at_ms: 200,
            message_count: 20,
            preview: "global".into(),
            is_local: false,
            parent_session_path: None,
        },
    ]);
    assert_eq!(rs.visible_indices().len(), 1);
    rs.handle_key(KeyEvent::named(KeyCode::Tab));
    assert_eq!(rs.visible_indices().len(), 2);
    rs.handle_key(KeyEvent::ctrl('n'));
    assert_eq!(rs.visible_indices(), vec![0]);
    rs.handle_key(KeyEvent::ctrl('p'));
    assert!(rs.show_paths);
    rs.handle_key(KeyEvent::ctrl('r'));
    rs.handle_key(KeyEvent::char('2'));
    assert_eq!(
        rs.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(ResumeSelectorAction::Rename {
            session_id: "s1".into(),
            name: "Alpha2".into(),
        })
    );
    rs.handle_key(KeyEvent::ctrl('d'));
    assert!(rs.is_confirming_delete());
    assert_eq!(
        rs.handle_key(KeyEvent::char('y')),
        SelectorOutcome::Action(ResumeSelectorAction::Delete { session_id: "s1".into() })
    );

    let mut ss = SettingsSelector::new(vec![
        SettingItem {
            id: "compact".into(),
            label: "Compact Mode".into(),
            description: "Toggle compact cards".into(),
            kind: SettingKind::Bool(false),
        },
        SettingItem {
            id: "display".into(),
            label: "Display".into(),
            description: "Display submenu".into(),
            kind: SettingKind::Submenu(vec![SettingItem {
                id: "scrollbar".into(),
                label: "Scrollbar".into(),
                description: "Scrollbar mode".into(),
                kind: SettingKind::Choice {
                    options: vec!["auto".into(), "always".into(), "never".into()],
                    index: 0,
                },
            }]),
        },
    ]);
    assert_eq!(
        ss.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(SettingsAction::Update { id: "compact".into(), value: json!(true) })
    );
    ss.handle_key(KeyEvent::named(KeyCode::Down));
    ss.handle_key(KeyEvent::named(KeyCode::Enter));
    assert_eq!(ss.depth(), 1);
    assert_eq!(
        ss.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(SettingsAction::Update {
            id: "scrollbar".into(),
            value: json!("always"),
        })
    );
    assert_eq!(ss.handle_key(KeyEvent::named(KeyCode::Esc)), SelectorOutcome::Handled);
    assert_eq!(ss.depth(), 0);
    assert_eq!(ss.handle_key(KeyEvent::named(KeyCode::Esc)), SelectorOutcome::Closed);

    let mut auth = AuthLoginModal::api_key("openai", "Enter OPENAI_API_KEY");
    for ch in "sk-secret-999".chars() {
        auth.handle_key(KeyEvent::char(ch));
    }
    assert!(!format!("{auth:?}").contains("sk-secret-999"));
    let mut buf = CellBuffer::new(80, 12);
    let abounds = buf.bounds();
    auth.render(&mut buf, abounds, &Theme::metis_default());
    let screen = buf_text(&buf);
    assert!(!screen.contains("sk-secret-999"));
    assert!(screen.contains("•••••••••••••"));
    assert_eq!(
        auth.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(AuthLoginAction::SubmitApiKey {
            provider: "openai".into(),
            api_key: "sk-secret-999".into(),
        })
    );

    let theme = Theme::metis_default();
    let rows = vec![
        StyledRow::decoration(vec![StyledSpan::new("hello    world   again", Style::new())], RowBreakKind::HardNewline),
        StyledRow::decoration(vec![StyledSpan::new("second HELLO\tworld hit", Style::new())], RowBreakKind::HardNewline),
    ];
    let mut search = SearchOverlay::new();
    for ch in "hello world".chars() {
        search.handle_key(KeyEvent::char(ch), &rows);
    }
    assert_eq!(search.matches.len(), 2);
    assert_eq!(search.current_index, 0);
    let mut sbuf = CellBuffer::new(60, 1);
    let sbounds = sbuf.bounds();
    search.render(&mut sbuf, sbounds, &theme);
    let next_btn = search.button_targets().iter().find(|b| b.value == SearchButton::Next).unwrap().rect;
    assert_eq!(
        search.handle_mouse(MouseEvent::left_click(next_btn.x, next_btn.y)),
        SelectorOutcome::Action(SearchOverlayAction::JumpToRow { row: 1, match_index: 1 })
    );
    let prev_btn = search.button_targets().iter().find(|b| b.value == SearchButton::Prev).unwrap().rect;
    assert_eq!(
        search.handle_mouse(MouseEvent::left_click(prev_btn.x, prev_btn.y)),
        SelectorOutcome::Action(SearchOverlayAction::JumpToRow { row: 0, match_index: 0 })
    );
    let close_btn = search.button_targets().iter().find(|b| b.value == SearchButton::Close).unwrap().rect;
    assert_eq!(
        search.handle_mouse(MouseEvent::left_click(close_btn.x, close_btn.y)),
        SelectorOutcome::Closed
    );

    let mut bash = BashExecutionCard::new("ls -la", true);
    bash.running = false;
    bash.exit_code = Some(0);
    bash.output = "file1.rs\nfile2.rs".into();
    let brows = bash.render_rows(80, &theme);
    assert!(brows[0].plain_text().contains("────"));
    assert!(brows[1].plain_text().contains("$ ls -la"));
    assert!(!brows[1].plain_text().contains(" ok"));
    assert!(brows.last().unwrap().plain_text().contains("────"));
    let copied = SelectionExtractor::extract(&brows, SelectionRange::new(0, 0, brows.len() - 1, 80)).unwrap();
    assert_eq!(copied, "ls -la\nfile1.rs\nfile2.rs");
}

fn sample_two_questions(mode: QuestionMode) -> QuestionParams {
    QuestionParams {
        mode,
        questions: vec![
            QuestionData {
                header: "Auth".into(),
                question: "Which auth method should we use?".into(),
                multi_select: false,
                options: vec![
                    QuestionOption {
                        label: "OAuth (Recommended)".into(),
                        description: "Browser flow".into(),
                        preview: Some("```ts\nloginWithOAuth()\n```".into()),
                    },
                    QuestionOption {
                        label: "API Key".into(),
                        description: "Manual token".into(),
                        preview: None,
                    },
                ],
            },
            QuestionData {
                header: "Features".into(),
                question: "Which features should we enable?".into(),
                multi_select: true,
                options: vec![
                    QuestionOption {
                        label: "LaTeX".into(),
                        description: "Math rendering".into(),
                        preview: Some("should never echo on multi".into()),
                    },
                    QuestionOption {
                        label: "Mermaid".into(),
                        description: "Diagram rendering".into(),
                        preview: None,
                    },
                ],
            },
        ],
    }
}

#[test]
fn questionnaire_byte_exact_json_contract_preview_notes_and_global_note_omission() {
    let params = sample_two_questions(QuestionMode::Blocking);
    assert!(validate_question_params(&params).is_ok());

    let mut q = QuestionnaireModal::new("req-1", params);
    assert!(q.take_bell_flag());
    assert!(!q.take_bell_flag());

    q.handle_key(KeyEvent::char('n'));
    for ch in "prefer PKCE".chars() {
        q.handle_key(KeyEvent::char(ch));
    }
    q.handle_key(KeyEvent::named(KeyCode::Enter));
    assert_eq!(q.toggle_collapsed(), QuestionnaireOutcome::CollapsedChanged(true));
    assert_eq!(q.toggle_collapsed(), QuestionnaireOutcome::CollapsedChanged(false));
    assert_eq!(q.handle_key(KeyEvent::named(KeyCode::Enter)), QuestionnaireOutcome::Handled);

    q.handle_key(KeyEvent::char(' '));
    q.handle_key(KeyEvent::named(KeyCode::Down));
    q.handle_key(KeyEvent::named(KeyCode::Down));
    assert!(q.input_mode);
    match q.handle_key(KeyEvent::ctrl('g')) {
        QuestionnaireOutcome::OpenExternalEditor { target, .. } => {
            q.apply_external_editor_result(target, Some("also Kitty".into()));
        }
        other => panic!("expected external editor handoff, got {other:?}"),
    }
    q.handle_key(KeyEvent::named(KeyCode::Enter));
    assert!(q.is_on_submit_tab());

    let result = match q.handle_key(KeyEvent::named(KeyCode::Enter)) {
        QuestionnaireOutcome::Done(r) => r,
        other => panic!("expected Done, got {other:?}"),
    };
    let val: Value = serde_json::to_value(&result).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(obj.get("cancelled"), Some(&json!(false)));
    assert!(!obj.contains_key("globalNote"), "globalNote must be omitted when empty: {val}");
    assert!(!obj.contains_key("timedOut"), "timedOut must be omitted: {val}");
    assert!(!obj.contains_key("unanswered"), "unanswered must be omitted on full submit: {val}");
    assert!(!obj.contains_key("error"));

    let answers = val["answers"].as_array().unwrap();
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0]["kind"], json!("option"));
    assert_eq!(answers[0]["answer"], json!("OAuth (Recommended)"));
    assert_eq!(answers[0]["notes"], json!("prefer PKCE"));
    assert_eq!(answers[0]["preview"], json!("```ts\nloginWithOAuth()\n```"));
    assert!(answers[0].as_object().unwrap().get("selected").is_none());

    assert_eq!(answers[1]["kind"], json!("multi"));
    assert_eq!(answers[1]["selected"], json!(["LaTeX"]));
    assert_eq!(answers[1]["answer"], json!("also Kitty"));
    assert!(answers[1].as_object().unwrap().get("preview").is_none());
}

#[test]
fn questionnaire_skip_timeout_is_never_approval_and_cancel_preserves_global_note() {
    let mut skip_q = QuestionnaireModal::new("req-skip", sample_two_questions(QuestionMode::Skip));
    assert_eq!(skip_q.remaining_skip_ms(), Some(SKIP_TIMEOUT_MS));
    assert_eq!(skip_q.tick(Duration::from_secs(300)), QuestionnaireOutcome::Handled);
    assert_eq!(skip_q.remaining_skip_ms(), Some(SKIP_TIMEOUT_MS / 2));

    let timed_out_res = match skip_q.tick(Duration::from_secs(300)) {
        QuestionnaireOutcome::Done(r) => r,
        other => panic!("expected timeout Done, got {other:?}"),
    };
    let val: Value = serde_json::to_value(&timed_out_res).unwrap();
    assert_eq!(val["cancelled"], json!(true));
    assert_eq!(val["timedOut"], json!(true));
    assert_eq!(val["unanswered"], json!([0, 1]));

    let mut cancel_q = QuestionnaireModal::new("req-cancel", sample_two_questions(QuestionMode::Skip));
    cancel_q.handle_key(KeyEvent::named(KeyCode::Tab));
    cancel_q.handle_key(KeyEvent::named(KeyCode::Tab));
    assert!(cancel_q.is_on_submit_tab());
    cancel_q.handle_key(KeyEvent::char('n'));
    for ch in "need more context".chars() {
        cancel_q.handle_key(KeyEvent::char(ch));
    }
    cancel_q.handle_key(KeyEvent::named(KeyCode::Enter));
    let cancel_res = match cancel_q.handle_key(KeyEvent::named(KeyCode::Esc)) {
        QuestionnaireOutcome::Done(r) => r,
        other => panic!("expected cancel Done, got {other:?}"),
    };
    let cval: Value = serde_json::to_value(&cancel_res).unwrap();
    assert_eq!(cval["cancelled"], json!(true));
    assert!(cval.as_object().unwrap().get("timedOut").is_none());
    assert!(cval.as_object().unwrap().get("unanswered").is_none());
    assert_eq!(cval["globalNote"], json!("need more context"));

    let single = QuestionParams {
        mode: QuestionMode::Blocking,
        questions: vec![sample_two_questions(QuestionMode::Blocking).questions[0].clone()],
    };
    let mut custom_q = QuestionnaireModal::new("req-custom", single);
    custom_q.handle_key(KeyEvent::named(KeyCode::Down));
    custom_q.handle_key(KeyEvent::named(KeyCode::Down));
    let empty_custom = match custom_q.handle_key(KeyEvent::named(KeyCode::Enter)) {
        QuestionnaireOutcome::Done(r) => r,
        other => panic!("expected Done, got {other:?}"),
    };
    let ev: Value = serde_json::to_value(&empty_custom).unwrap();
    assert_eq!(ev["answers"][0]["kind"], json!("custom"));
    assert_eq!(ev["answers"][0].as_object().unwrap().get("answer"), Some(&Value::Null));
    assert!(ev["answers"][0].as_object().unwrap().get("preview").is_none());
}

#[test]
fn metis_feature_panels_key_and_mouse_interactions() {
    let theme = Theme::metis_default();

    let mut btw = BtwPanel::new();
    let r = BtwPanel::modal_rect(Rect::new(0, 0, 100, 40));
    assert_eq!((r.width, r.height), (90, 28));
    assert_eq!(
        btw.handle_key(KeyEvent::alt('p')),
        SelectorOutcome::Action(BtwAction::ToggleAccess(BtwAccess::ReadWrite))
    );
    for ch in "explain diff".chars() {
        btw.handle_key(KeyEvent::char(ch));
    }
    assert_eq!(
        btw.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(BtwAction::Submit("explain diff".into()))
    );
    assert_eq!(btw.handle_key(KeyEvent::ctrl('r')), SelectorOutcome::Action(BtwAction::Reset));
    assert_eq!(btw.handle_key(KeyEvent::ctrl('h')), SelectorOutcome::Action(BtwAction::Handoff));

    let mut goal = GoalPopup::new(GoalSnapshot {
        id: "g1".into(),
        objective: "Ship Rust TUI".into(),
        status: GoalStatus::Active,
        contract: Some("Zero warnings".into()),
        gates: vec![GoalGateView { mode: "auto".into(), command: "cargo test".into(), status: Some("pass".into()) }],
        last_judge_verdict: Some("continue".into()),
        last_judge_reason: Some("Tests green".into()),
        last_judge_next_step: Some("Add panels".into()),
        wait_barrier: None,
        notes: Vec::new(),
        active_op_id: Some("op-judge-42".into()),
    });
    assert_eq!(
        goal.handle_key(KeyEvent::named(KeyCode::Esc)),
        SelectorOutcome::Action(GoalAction::CancelOp { op_id: "op-judge-42".into() })
    );
    goal.goal.active_op_id = None;
    goal.handle_key(KeyEvent::char('n'));
    for ch in "keep concise".chars() {
        goal.handle_key(KeyEvent::char(ch));
    }
    assert_eq!(
        goal.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(GoalAction::AddNote {
            goal_id: "g1".into(),
            note: "keep concise".into(),
        })
    );
    assert_eq!(goal.handle_key(KeyEvent::named(KeyCode::Esc)), SelectorOutcome::Action(GoalAction::Close));

    let mut jv = GoalJudgeViewer::new(
        "Judge",
        vec![JudgeTurnView {
            turn: 1,
            verdict: "continue".into(),
            reason: "Progressing".into(),
            next_step: None,
        }],
        Some("op-j1".into()),
    );
    assert_eq!(
        jv.handle_key(KeyEvent::named(KeyCode::Esc)),
        SelectorOutcome::Action(GoalJudgeAction::CancelOp { op_id: "op-j1".into() })
    );

    let mut sw = SubagentWidget::new();
    sw.agents = vec![
        SubagentSummary {
            id: "a-run".into(),
            name: "builder".into(),
            state: "running".into(),
            active_tools: vec!["bash".into()],
            tool_uses: 3,
            total_tokens: 4500,
            thinking: false,
            elapsed_secs: 14,
            running_elapsed_ms: 900,
        },
        SubagentSummary {
            id: "a-wait".into(),
            name: "reviewer".into(),
            state: "needs_input".into(),
            active_tools: Vec::new(),
            tool_uses: 1,
            total_tokens: 1200,
            thinking: false,
            elapsed_secs: 8,
            running_elapsed_ms: 0,
        },
    ];
    assert!(sw.tick(Duration::from_millis(200)));
    let mut sbuf = CellBuffer::new(90, 10);
    let sw_bounds = sbuf.bounds();
    sw.render(&mut sbuf, sw_bounds, &theme);
    assert_eq!(
        sw.handle_mouse(MouseEvent::left_click(4, 1)),
        Some(SubagentWidgetAction::OpenAgent("a-wait".into()))
    );

    let mut viewer = SubagentViewer::new(
        vec![
            SubagentViewerTab {
                agent_id: "a-wait".into(),
                name: "reviewer".into(),
                state: "needs_input".into(),
                model: Some("sonnet".into()),
                rows: Vec::new(),
                next_cursor: Some(10),
                scroll: 0,
            },
            SubagentViewerTab {
                agent_id: "a-run".into(),
                name: "builder".into(),
                state: "running".into(),
                model: None,
                rows: Vec::new(),
                next_cursor: None,
                scroll: 0,
            },
        ],
        Some("a-wait"),
    );
    viewer.handle_key(KeyEvent::char('a'));
    for ch in "proceed".chars() {
        viewer.handle_key(KeyEvent::char(ch));
    }
    assert_eq!(
        viewer.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(SubagentViewerAction::Answer {
            agent_id: "a-wait".into(),
            text: "proceed".into(),
        })
    );
    assert_eq!(
        viewer.handle_key(KeyEvent::ctrl('x')),
        SelectorOutcome::Action(SubagentViewerAction::Interrupt { agent_id: "a-wait".into() })
    );
    assert_eq!(
        viewer.handle_key(KeyEvent::named(KeyCode::Tab)),
        SelectorOutcome::Action(SubagentViewerAction::Inspect {
            agent_id: "a-run".into(),
            after: None,
        })
    );

    let mut cf = CondenseFormModal::default_pruner_form();
    cf.handle_key(KeyEvent::named(KeyCode::Enter));
    match cf.handle_key(KeyEvent::ctrl('s')) {
        SelectorOutcome::Action(CondenseFormAction::Save(map)) => {
            assert_eq!(map.get("pruneOn"), Some(&json!("on-demand")));
        }
        other => panic!("expected Save, got {other:?}"),
    }

    let mut mcp = McpPanel::new(vec![
        McpServerItem {
            name: "github".into(),
            transport: "stdio".into(),
            status: McpServerStatus::Connected,
            enabled: true,
            tool_count: 14,
            resource_count: 2,
            tools: vec!["create_issue".into(), "list_prs".into()],
        },
        McpServerItem {
            name: "remote".into(),
            transport: "http".into(),
            status: McpServerStatus::AuthRequired,
            enabled: true,
            tool_count: 2,
            resource_count: 0,
            tools: vec!["search".into()],
        },
    ]);
    assert_eq!(
        mcp.handle_key(KeyEvent::char('r')),
        SelectorOutcome::Action(McpAction::Reconnect { server: "github".into() })
    );
    assert_eq!(mcp.handle_key(KeyEvent::char('a')), SelectorOutcome::Handled);
    assert_eq!(
        mcp.handle_key(KeyEvent::char('t')),
        SelectorOutcome::Action(McpAction::ToggleEnabled { server: "github".into(), enabled: false })
    );
    assert_eq!(mcp.handle_key(KeyEvent::named(KeyCode::Down)), SelectorOutcome::Handled);
    assert_eq!(
        mcp.handle_key(KeyEvent::char('a')),
        SelectorOutcome::Action(McpAction::Authenticate { server: "remote".into() })
    );
}

#[test]
fn additional_edge_cases_cycles_validation_oauth_stats_and_overflow() {
    let theme = Theme::metis_default();

    let mut a = CompactToolCard::new("a", "codemode");
    a.parent_tool_call_id = Some("b".into());
    let mut b = CompactToolCard::new("b", "read");
    b.parent_tool_call_id = Some("a".into());
    let trees = CodemodeTreeCard::from_flat_calls(vec![a, b]);
    assert_eq!(trees.len(), 1);
    assert_eq!(trees[0].children.len(), 1);

    assert_eq!(
        validate_question_params(&QuestionParams { questions: vec![], mode: QuestionMode::Blocking }),
        Err(QuestionnaireValidationError::NoQuestions)
    );
    let mut bad_reserved = sample_two_questions(QuestionMode::Blocking);
    bad_reserved.questions[0].options[0].label = SENTINEL_OTHER.into();
    assert_eq!(
        validate_question_params(&bad_reserved),
        Err(QuestionnaireValidationError::ReservedLabel)
    );
    let mut bad_dup = sample_two_questions(QuestionMode::Blocking);
    bad_dup.questions[0].options[1].label = bad_dup.questions[0].options[0].label.clone();
    assert_eq!(
        validate_question_params(&bad_dup),
        Err(QuestionnaireValidationError::DuplicateOptionLabel)
    );

    let mut partial = QuestionnaireModal::new("req-p", sample_two_questions(QuestionMode::Blocking));
    partial.handle_key(KeyEvent::named(KeyCode::Enter));
    partial.handle_key(KeyEvent::named(KeyCode::Tab));
    let pres = match partial.handle_key(KeyEvent::named(KeyCode::Enter)) {
        QuestionnaireOutcome::Done(r) => r,
        other => panic!("expected Done, got {other:?}"),
    };
    let pval: Value = serde_json::to_value(&pres).unwrap();
    assert_eq!(pval["cancelled"], json!(false));
    assert_eq!(pval["unanswered"], json!([1]));
    assert!(pval.as_object().unwrap().get("timedOut").is_none());

    let mut oauth = AuthLoginModal::oauth("anthropic", "l-42", "https://auth.example", "Paste code");
    for ch in "code-xyz".chars() {
        oauth.handle_key(KeyEvent::char(ch));
    }
    assert_eq!(
        oauth.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(AuthLoginAction::SubmitOAuthCode {
            login_id: "l-42".into(),
            code: "code-xyz".into(),
        })
    );
    assert_eq!(
        oauth.handle_key(KeyEvent::named(KeyCode::Esc)),
        SelectorOutcome::Action(AuthLoginAction::Cancel { login_id: Some("l-42".into()) })
    );
    let mut logout = LogoutSelector::new(vec![CredentialChoice {
        provider: "openai".into(),
        kind: "api_key".into(),
        label: "work".into(),
    }]);
    assert_eq!(
        logout.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(LogoutAction::Logout { provider: "openai".into() })
    );

    let mut hk = HotkeysModal::new(vec![
        HotkeyEntry { category: "View".into(), shortcut: "Ctrl+O".into(), description: "Expand tools".into() },
        HotkeyEntry { category: "Search".into(), shortcut: "Ctrl+Shift+F".into(), description: "Find in chat".into() },
    ]);
    for ch in "find".chars() {
        hk.handle_key(KeyEvent::char(ch));
    }
    assert_eq!(hk.filtered().len(), 1);
    assert_eq!(hk.filtered()[0].shortcut, "Ctrl+Shift+F");

    let stats = SessionStatsModal::new(SessionStatsData {
        session_name: Some("audit".into()),
        cache_hit_pct: Some(74.5),
        cache_waste: vec![
            CacheWasteBreakdown { reason: "system prompt edited".into(), wasted_tokens: 4_000, occurrences: 1 },
            CacheWasteBreakdown { reason: "tool schema churn".into(), wasted_tokens: 2_500, occurrences: 3 },
        ],
        ..Default::default()
    });
    assert_eq!(stats.data.total_wasted_tokens(), 6_500);
    assert!(stats.lines().iter().any(|l| l.contains("6.5k tokens")));

    let mut sw = SubagentWidget::new();
    sw.reduced_motion = true;
    for i in 0..7 {
        sw.agents.push(SubagentSummary {
            id: format!("a-{i}"),
            name: format!("worker-{i}"),
            state: "running".into(),
            active_tools: Vec::new(),
            tool_uses: 1,
            total_tokens: 500,
            thinking: true,
            elapsed_secs: 5,
            running_elapsed_ms: 1000,
        });
    }
    assert_eq!(sw.next_tick_interval(), None);
    let rows = sw.render_rows_at(0, 0, 80, &theme);
    assert!(rows.last().unwrap().plain_text().contains("+2 more active"));

    let inactive = CondenseProgressWidget {
        active: false,
        phase: "idle".into(),
        completed: 0,
        total: 0,
        saved_tokens: 0,
    };
    assert!(inactive.render_row(80, &theme).is_none());
    let mut cf = CondenseFormModal::default_pruner_form();
    cf.handle_key(KeyEvent::named(KeyCode::Enter));
    assert!(cf.dirty);
    cf.handle_key(KeyEvent::ctrl('r'));
    assert_eq!(cf.values_map().get("pruneOn"), Some(&json!("agent-message")));

    assert_eq!(GoalStatus::Active.controls(), &[GoalControlKind::Pause]);
    assert_eq!(GoalStatus::Paused.controls(), &[GoalControlKind::Resume, GoalControlKind::Clear]);
    assert_eq!(GoalStatus::Complete.controls(), &[GoalControlKind::Clear]);
}

#[test]
fn regressions_for_verifier_60_utf8_head_single_tab_input_and_int_clamp() {
    let tmp = std::env::temp_dir().join(format!("metis-utf8-head-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join(".git")).unwrap();
    std::fs::write(tmp.join(".git/HEAD"), "abcdef中xyz\n").unwrap();
    let (_, branch) = find_git_root_and_branch(&tmp).expect("git root");
    assert_eq!(branch.as_deref(), Some("abcdef中"));
    let _ = std::fs::remove_dir_all(&tmp);

    let single = QuestionParams {
        mode: QuestionMode::Blocking,
        questions: vec![sample_two_questions(QuestionMode::Blocking).questions[0].clone()],
    };
    let mut q = QuestionnaireModal::new("req-single-tab", single);
    q.handle_key(KeyEvent::named(KeyCode::Down));
    q.handle_key(KeyEvent::named(KeyCode::Down));
    assert!(q.input_mode);
    q.handle_key(KeyEvent::char('x'));
    assert_eq!(q.handle_key(KeyEvent::named(KeyCode::Tab)), QuestionnaireOutcome::Ignored);
    assert!(q.input_mode);
    assert_eq!(q.handle_key(KeyEvent::named(KeyCode::BackTab)), QuestionnaireOutcome::Ignored);
    assert!(q.input_mode);
    let res = match q.handle_key(KeyEvent::named(KeyCode::Enter)) {
        QuestionnaireOutcome::Done(r) => r,
        other => panic!("expected Done preserving custom text, got {other:?}"),
    };
    assert_eq!(res.answers[0].answer.as_deref(), Some("x"));

    let mut ss = SettingsSelector::new(vec![
        SettingItem {
            id: "max_overflow".into(),
            label: "Overflow".into(),
            description: "Extreme step".into(),
            kind: SettingKind::Int {
                value: i64::MAX - 1,
                min: 0,
                max: i64::MAX,
                step: i64::MAX,
            },
        },
        SettingItem {
            id: "inverted_bounds".into(),
            label: "Inverted".into(),
            description: "min > max".into(),
            kind: SettingKind::Int { value: 5, min: 20, max: 10, step: 2 },
        },
    ]);
    assert_eq!(
        ss.handle_key(KeyEvent::named(KeyCode::Right)),
        SelectorOutcome::Action(SettingsAction::Update {
            id: "max_overflow".into(),
            value: json!(i64::MAX),
        })
    );
    ss.handle_key(KeyEvent::named(KeyCode::Down));
    assert_eq!(
        ss.handle_key(KeyEvent::named(KeyCode::Right)),
        SelectorOutcome::Action(SettingsAction::Update {
            id: "inverted_bounds".into(),
            value: json!(10),
        })
    );
}

#[test]
fn perf_15_working_indicator_render_matches_render_row_and_footer_cache_invalidates() {
    let theme = Theme::metis_default();
    let mut wi = WorkingIndicator::new();
    wi.set_snapshot(WorkingSnapshot {
        active: true,
        phase: ActivityPhase::WaitingForInput,
        elapsed_ms: 12_345,
        thinking_ms: 4_000,
        thinking_open: true,
        active_tool_first: Some("grep_files".into()),
        active_tool_count: 2,
        input_tokens: 1_500,
        output_tokens: 320,
        tokens_per_sec: Some(25.4),
        custom_label: None,
    });

    for width in [12u16, 42, 120] {
        for tick_idx in 0..10 {
            let mut direct = CellBuffer::new(width, 1);
            let mut via_row = CellBuffer::new(width, 1);
            let bounds = direct.bounds();
            assert!(wi.render(&mut direct, bounds, &theme));
            let row = wi.render_row(usize::from(width), &theme).unwrap();
            via_row.paint_rows(&[row], bounds, 0);
            for x in 0..width {
                assert_eq!(
                    direct.get(x, 0),
                    via_row.get(x, 0),
                    "mismatch at x={x} width={width} tick={tick_idx}"
                );
            }
            wi.tick();
        }
    }

    let mut footer = CodexFooter::default();
    let mut snap = FooterSnapshot {
        cwd: "/home/alice/proj".into(),
        model_id: Some("claude-opus-4".into()),
        git: Some(GitChangeSummary {
            branch: Some("main".into()),
            additions: 3,
            deletions: 1,
            modified_files: 1,
        }),
        ..Default::default()
    };
    let rows1 = footer.render_rows_at(&snap, 0, 0, 80, &theme);
    let rows2 = footer.render_rows_at(&snap, 0, 0, 80, &theme);
    assert_eq!(rows1, rows2);
    snap.model_id = Some("gpt-5".into());
    let rows3 = footer.render_rows_at(&snap, 0, 0, 80, &theme);
    assert_ne!(rows1, rows3);
    assert!(rows3[0].plain_text().contains("gpt-5"));
}

#[test]
fn perf_16_caches_invalidate_on_content_width_and_mode_changes() {
    let theme = Theme::metis_default();

    let mut card = CompactToolCard::new("c1", "read");
    card.args_summary = Some("lib.rs".into());
    card.language = Some("rs".into());
    card.output_preview = "fn a() {}\nfn b() {}".into();
    let r1 = card.render_rows_arc(60, &theme, false, ColorCapability::TrueColor);
    let r2 = card.render_rows_arc(60, &theme, false, ColorCapability::TrueColor);
    assert!(std::sync::Arc::ptr_eq(&r1, &r2));
    card.output_preview.push_str("\nfn c() {}");
    let r3 = card.render_rows_arc(60, &theme, false, ColorCapability::TrueColor);
    assert!(!std::sync::Arc::ptr_eq(&r1, &r3));
    assert_ne!(r1.as_ref(), r3.as_ref());

    let mut btw = BtwPanel::new();
    btw.rows.push(StyledRow::decoration(
        vec![StyledSpan::new("first line of side question", Style::new())],
        RowBreakKind::HardNewline,
    ));
    let mut buf1 = CellBuffer::new(50, 12);
    let b1 = buf1.bounds();
    btw.render(&mut buf1, b1, &theme);
    assert!(buf_text(&buf1).contains("first line"));

    btw.rows.push(StyledRow::decoration(
        vec![StyledSpan::new("second line updated", Style::new())],
        RowBreakKind::HardNewline,
    ));
    let mut buf2 = CellBuffer::new(50, 12);
    let b2 = buf2.bounds();
    btw.render(&mut buf2, b2, &theme);
    assert!(buf_text(&buf2).contains("second line updated"));

    let mut viewer = SubagentViewer::new(
        vec![
            SubagentViewerTab {
                agent_id: "a1".into(),
                name: "one".into(),
                state: "running".into(),
                model: None,
                rows: vec![StyledRow::decoration(
                    vec![StyledSpan::new("alpha output", Style::new())],
                    RowBreakKind::HardNewline,
                )],
                next_cursor: None,
                scroll: 0,
            },
            SubagentViewerTab {
                agent_id: "a2".into(),
                name: "two".into(),
                state: "running".into(),
                model: None,
                rows: vec![StyledRow::decoration(
                    vec![StyledSpan::new("beta output", Style::new())],
                    RowBreakKind::HardNewline,
                )],
                next_cursor: None,
                scroll: 0,
            },
        ],
        None,
    );
    let mut sbuf = CellBuffer::new(70, 14);
    let sb = sbuf.bounds();
    viewer.render(&mut sbuf, sb, &theme);
    assert!(buf_text(&sbuf).contains("alpha output"));
    viewer.handle_key(KeyEvent::named(KeyCode::Tab));
    sbuf.clear();
    viewer.render(&mut sbuf, sb, &theme);
    assert!(buf_text(&sbuf).contains("beta output"));

    let mut qm = QuestionnaireModal::new("q-cache", sample_two_questions(QuestionMode::Blocking));
    let mut qbuf = CellBuffer::new(100, 24);
    let qb = qbuf.bounds();
    qm.render(&mut qbuf, qb, &theme);
    assert!(buf_text(&qbuf).contains("loginWithOAuth"));
    qm.params.questions[0].options[0].preview = Some("```rs\nfn updated_preview() {}\n```".into());
    qbuf.clear();
    qm.render(&mut qbuf, qb, &theme);
    assert!(buf_text(&qbuf).contains("updated_preview"));
}

#[test]
fn perf_17_fuzzy_and_normalized_search_match_unicode_tabs_and_scratch_helpers() {
    let items = vec![
        "src/selectors/search.rs".to_string(),
        "src/selectors/fuzzy.rs".to_string(),
        "README_中文.md".to_string(),
        "openai/gpt-4o".to_string(),
        "openai/o4-mini".to_string(),
    ];
    let idx_compat = fuzzy_filter_indices(&items, "openai 4o", |s| s.clone());
    let idx_into = fuzzy_filter_indices_into(&items, "openai 4o", |s, buf| buf.push_str(s));
    assert_eq!(idx_compat, idx_into);
    assert_eq!(idx_into, vec![3, 4]);

    let idx_uni = fuzzy_filter_indices_into(&items, "中文", |s, buf| buf.push_str(s));
    assert_eq!(idx_uni, vec![2]);

    let rows = vec![
        StyledRow::decoration(
            vec![StyledSpan::new("  alpha   BETA\tgamma  ", Style::new())],
            RowBreakKind::HardNewline,
        ),
        StyledRow::decoration(
            vec![StyledSpan::new("中文  BETA\u{00A0}gamma", Style::new())],
            RowBreakKind::HardNewline,
        ),
        StyledRow::decoration(
            vec![StyledSpan::new("just alpha beta", Style::new())],
            RowBreakKind::HardNewline,
        ),
    ];
    let m1 = find_normalized_matches(&rows, "beta   gamma");
    let parsed = NormalizedSearchQuery::new("beta   gamma");
    let mut scratch = SearchScratch::default();
    let mut m2 = Vec::new();
    find_normalized_matches_with(rows.iter(), &parsed, &mut scratch, &mut m2);
    assert_eq!(m1, m2);
    assert_eq!(m1.len(), 2);
    assert_eq!((m1[0].row, m1[0].col_start, m1[0].col_end), (0, 10, 22));
    assert_eq!((m1[1].row, m1[1].col_start, m1[1].col_end), (1, 6, 16));
}

#[test]
fn perf_24_batch_paste_helpers_match_char_by_char_input() {
    let mut ms_char = ModelSelector::new(vec![
        ModelChoice {
            provider: "anthropic".into(),
            model_id: "claude-opus-4".into(),
            display_name: "Opus".into(),
            label: None,
            rank: 0,
            context_window: None,
            input_cost_per_m: None,
            output_cost_per_m: None,
            is_subscription: false,
            is_current: false,
        },
        ModelChoice {
            provider: "openai".into(),
            model_id: "gpt-4o".into(),
            display_name: "GPT-4o".into(),
            label: None,
            rank: 0,
            context_window: None,
            input_cost_per_m: None,
            output_cost_per_m: None,
            is_subscription: false,
            is_current: false,
        },
    ]);
    let mut ms_paste = ms_char.clone();
    for ch in "opus".chars() {
        ms_char.handle_key(KeyEvent::char(ch));
    }
    assert!(ms_paste.handle_paste("opus\x07"));
    assert_eq!(ms_char.filtered_len(), ms_paste.filtered_len());
    assert_eq!(ms_char.selected_choice(), ms_paste.selected_choice());

    let rows = vec![StyledRow::decoration(
        vec![StyledSpan::new("match pasted needle here", Style::new())],
        RowBreakKind::HardNewline,
    )];
    let mut search = SearchOverlay::new();
    assert_eq!(
        search.handle_paste("pasted needle", &rows),
        SelectorOutcome::Action(SearchOverlayAction::JumpToRow { row: 0, match_index: 0 })
    );
    assert_eq!(search.matches.len(), 1);

    let mut btw = BtwPanel::new();
    assert!(btw.handle_paste("batch\x00 paste"));
    assert_eq!(btw.draft.text(), "batch paste");

    let single = QuestionParams {
        mode: QuestionMode::Blocking,
        questions: vec![sample_two_questions(QuestionMode::Blocking).questions[0].clone()],
    };
    let mut q = QuestionnaireModal::new("q-paste", single);
    q.handle_key(KeyEvent::named(KeyCode::Down));
    q.handle_key(KeyEvent::named(KeyCode::Down));
    assert!(q.input_mode);
    assert_eq!(q.handle_paste("custom pasted"), QuestionnaireOutcome::Handled);
    let res = match q.handle_key(KeyEvent::named(KeyCode::Enter)) {
        QuestionnaireOutcome::Done(r) => r,
        other => panic!("expected Done, got {other:?}"),
    };
    assert_eq!(res.answers[0].answer.as_deref(), Some("custom pasted"));
}

#[test]
fn parity_background_shell_subagent_and_codemode_missing_result() {
    let theme = Theme::metis_default();

    for (tool_name, summary, running, expected) in [
        ("bash", "#42 (poll)", false, "Waited for background shell #42"),
        ("bash", "#42 (poll)", true, "Waiting for background shell #42"),
        ("bash", "#42 (input)", false, "↳ Interacted with background shell #42"),
        ("bash", "#42 (input)", true, "↳ Interacting with background shell #42"),
        ("bash", "#42 (kill)", false, "Stopped background shell #42"),
        ("powershell", "#42 (kill)", true, "Stopping background shell #42"),
    ] {
        let mut bg_card = CompactToolCard::new("tc-bg", tool_name);
        bg_card.args_summary = Some(summary.into());
        bg_card.status = if running { ToolCardStatus::Running } else { ToolCardStatus::Succeeded { duration_ms: None } };
        bg_card.background = !running && summary.ends_with("(poll)");
        bg_card.output_preview = "ok\n".into();
        let rows = bg_card.render_rows(90, &theme, false, ColorCapability::TrueColor);
        let text: Vec<String> = rows.iter().map(|r| r.plain_text()).collect();
        assert!(text[0].contains(expected), "tool={tool_name} summary={summary} got: {:?}", text);
        if bg_card.background {
            assert_eq!(rows[0].cells[0].style, theme.fg(ThemeToken::Dim), "background handoff keeps dim bullet");
        }
    }

    let mut wait_card = CompactToolCard::new("tc-wait", "subagents_wait_agent");
    wait_card.args_summary = Some("worker-1".into());
    wait_card.status = ToolCardStatus::Succeeded { duration_ms: Some(5000) };
    wait_card.output_preview = r#"{"timed_out":true,"agents":[{"name":"worker-1","status":"running"}]}"#.into();
    let wait_collapsed: Vec<String> = wait_card
        .render_rows(90, &theme, false, ColorCapability::TrueColor)
        .iter()
        .map(|r| r.plain_text())
        .collect();
    assert!(wait_collapsed[0].contains("Waited for subagents worker-1"), "got: {:?}", wait_collapsed);
    assert!(wait_collapsed.iter().any(|l| l.contains("Wait timed out")), "got: {:?}", wait_collapsed);
    assert!(!wait_collapsed.iter().any(|l| l.contains("\"timed_out\"")), "got: {:?}", wait_collapsed);
    let wait_expanded: Vec<String> = wait_card
        .render_rows(90, &theme, true, ColorCapability::TrueColor)
        .iter()
        .map(|r| r.plain_text())
        .collect();
    assert!(wait_expanded.iter().any(|l| l.contains("\"timed_out\"")), "got: {:?}", wait_expanded);

    let mut cm_root = CompactToolCard::new("tc-cm", "codemode");
    cm_root.status = ToolCardStatus::Succeeded { duration_ms: Some(400) };
    let mut nested_bash = CompactToolCard::new("tc-cm-b", "bash");
    nested_bash.args_summary = Some("ls -la".into());
    nested_bash.status = ToolCardStatus::Succeeded { duration_ms: Some(20) };
    nested_bash.history_missing_result = true;
    let tree = CodemodeTreeCard {
        root: cm_root,
        children: vec![CodemodeTreeCard::new(nested_bash)],
    };
    let tree_text: Vec<String> = tree
        .render_rows(100, &theme, false, ColorCapability::TrueColor)
        .iter()
        .map(|r| r.plain_text())
        .collect();
    assert!(!tree_text.iter().any(|l| l.contains("(no output)")), "got: {:?}", tree_text);
    assert!(
        tree_text
            .iter()
            .any(|l| l.contains("Nested results unavailable (history or display cache limit)")),
        "got: {:?}",
        tree_text
    );
}

#[test]
fn parity_batch1_model_scope_scoped_enter_tree_search_and_ctrl_c() {
    let mut ms = ModelSelector::with_scoped_keys(
        vec![
            ModelChoice {
                provider: "openai".into(),
                model_id: "gpt-6.2".into(),
                display_name: "GPT 6.2".into(),
                label: None,
                rank: 0,
                context_window: None,
                input_cost_per_m: None,
                output_cost_per_m: None,
                is_subscription: false,
                is_current: true,
            },
            ModelChoice {
                provider: "anthropic".into(),
                model_id: "claude-opus".into(),
                display_name: "Opus".into(),
                label: None,
                rank: 0,
                context_window: None,
                input_cost_per_m: None,
                output_cost_per_m: None,
                is_subscription: false,
                is_current: false,
            },
        ],
        vec!["openai/gpt-6.2".into()],
    );
    assert_eq!(ms.filtered_len(), 1);
    ms.handle_key(KeyEvent::named(KeyCode::Tab));
    assert_eq!(ms.filtered_len(), 2);
    ms.handle_key(KeyEvent::char('o'));
    assert_eq!(ms.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Handled);
    assert!(ms.query.text().is_empty());
    assert_eq!(ms.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Closed);

    let mut sm = ScopedModelsSelector::new(vec![
        ScopedModelEntry { provider: "openai".into(), model_id: "a".into(), label: None, rank: 0, enabled: false },
        ScopedModelEntry { provider: "openai".into(), model_id: "b".into(), label: None, rank: 0, enabled: false },
    ]);
    assert_eq!(sm.handle_key(KeyEvent::named(KeyCode::Enter)), SelectorOutcome::Handled);
    assert_eq!(sm.enabled_models(), vec!["openai/a"]);
    assert_eq!(sm.handle_key(KeyEvent::char(' ')), SelectorOutcome::Handled);
    assert!(sm.enabled_models().is_empty());
    sm.handle_key(KeyEvent::char('o'));
    assert_eq!(sm.query.text(), "o");
    assert_eq!(sm.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Handled);
    assert_eq!(sm.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Closed);

    let mut tree = TreeSelector::new(vec![
        TreeNode {
            entry_id: "t1".into(),
            parent_id: None,
            depth: 0,
            entry_type: "thinking_level_change".into(),
            role: None,
            timestamp: "10:00".into(),
            label: None,
            preview: String::new(),
            is_active_branch: true,
            has_children: true,
        },
        TreeNode {
            entry_id: "u1".into(),
            parent_id: Some("t1".into()),
            depth: 1,
            entry_type: "message".into(),
            role: Some("user".into()),
            timestamp: "10:01".into(),
            label: None,
            preview: "hello world".into(),
            is_active_branch: true,
            has_children: false,
        },
    ]);
    assert_eq!(tree.visible_indices(), vec![1]);
    assert_eq!(
        tree.handle_key(KeyEvent::ctrl('x')),
        SelectorOutcome::Action(TreeSelectorAction::CopyText("hello world".into()))
    );
    tree.handle_key(KeyEvent::named(KeyCode::Enter));
    assert_eq!(
        tree.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(TreeSelectorAction::Navigate {
            entry_id: "u1".into(),
            summarize: false,
            custom_instructions: None,
        })
    );
}

#[test]
fn parity_batch2_exploration_cards_diff_cap_and_uncapped_thinking() {
    let theme = Theme::metis_default();
    assert!(is_exploration_tool_name("neural_search", Some("find Cargo.toml")));
    assert!(is_exploration_tool_name("neural_search", Some("grep foo src/")));
    assert!(!is_exploration_tool_name("neural_search", Some("search semantic")));
    assert!(is_exploration_tool_name("bash", Some("git status && rg foo src/")));
    assert!(!is_exploration_tool_name("bash", Some("git status && rm -rf tmp")));
    assert!(!is_exploration_tool_name("bash", Some("[tty] cat foo")));
    assert!(!is_exploration_tool_name("bash", Some("#42 (poll)")));
    assert!(!is_exploration_tool_name("bash", Some("#42 (input)")));
    assert!(!is_exploration_tool_name("bash", Some("#42 (kill)")));
    assert!(!is_exploration_tool_name("powershell", Some("cat foo")));

    let mut ts = CompactToolCard::new("ts-1", "tool_search");
    ts.args_summary = Some("browser".into());
    ts.status = ToolCardStatus::Succeeded { duration_ms: Some(15) };
    ts.output_preview = r#"{"tools":[{"name":"browser_open"},{"name":"browser_click"}]}"#.into();
    let ts_rows: Vec<String> = ts
        .render_rows(90, &theme, false, ColorCapability::TrueColor)
        .iter()
        .map(|r| r.plain_text())
        .collect();
    assert!(ts_rows.iter().any(|l| l.contains("2 tools: browser_open, browser_click")), "{ts_rows:?}");

    let mut web = CompactToolCard::new("web-1", "web_search");
    web.args_summary = Some("rust ratatui".into());
    web.status = ToolCardStatus::Succeeded { duration_ms: None };
    web.output_preview = "1. Ratatui docs\n2. Ratatui guide".into();
    let web_rows: Vec<String> = web
        .render_rows(90, &theme, false, ColorCapability::TrueColor)
        .iter()
        .map(|r| r.plain_text())
        .collect();
    assert!(web_rows[0].contains("Web"), "{web_rows:?}");

    let mut add_w = CompactToolCard::new("w-add", "write");
    add_w.args_summary = Some("new.rs".into());
    add_w.status = ToolCardStatus::Succeeded { duration_ms: None };
    add_w.diff = Some(ToolDiffPayload::Unified {
        diff: "@@ -0,0 +1,8 @@\n+l1\n+l2\n+l3\n+l4\n+l5\n+l6\n+l7\n+l8".into(),
        language: Some("rs".into()),
    });
    let add_rows: Vec<String> = add_w
        .render_rows(90, &theme, false, ColorCapability::TrueColor)
        .iter()
        .map(|r| r.plain_text())
        .collect();
    assert!(add_rows[0].contains("Added"), "{add_rows:?}");
    let diff_body_rows = &add_rows[1..];
    assert_eq!(diff_body_rows.len(), 6, "collapsed diff must show 5 preview rows + expand hint: {diff_body_rows:?}");
    assert!(diff_body_rows[5].contains("… (click to expand)"), "{diff_body_rows:?}");

    let long_thinking = (1..=230).map(|i| format!("- thought line {i}")).collect::<Vec<_>>().join("\n");
    let tb = ThinkingBlockCard::new(&long_thinking, Some(13_400));
    let tb_hidden = tb.render_rows(90, &theme, ThinkingDisplayMode::Hidden);
    assert!(tb_hidden[0].plain_text().contains("Thought for 13s"), "{}", tb_hidden[0].plain_text());
    let tb_expanded = tb.render_rows(90, &theme, ThinkingDisplayMode::Expanded);
    assert!(tb_expanded.len() > 220, "expanded thinking must not cap at 200 rows: {}", tb_expanded.len());
}

#[test]
fn parity_batch3_footer_fallback_speed_thinking_filter_and_session_models() {
    let theme = Theme::metis_default();
    let slow = OutputSpeedSample {
        tokens_per_sec: 0.0567,
        estimated: false,
        kind: OutputSpeedKind::Calibrated,
        sample_count: 1,
    };
    assert_eq!(slow.format_value(), "0.057");

    let mut footer = CodexFooter::default();
    let snap = FooterSnapshot {
        cwd: "/repo".into(),
        model_id: Some("gpt-5".into()),
        model_context_window: Some(200_000),
        has_session_usage: true,
        cache_hit_pct: Some(0.0),
        ..Default::default()
    };
    let rows = footer.render_rows_at(&snap, 0, 0, 120, &theme);
    let line = rows[0].plain_text();
    assert!(line.contains("ctx —/200k"), "{line}");
    assert!(line.contains("↑0"), "{line}");
    assert!(line.contains("cache 0%"), "{line}");

    let mut ts = ThinkingSelector::for_levels(&["off".into(), "medium".into(), "high".into()], "medium");
    assert_eq!(ts.filtered_len(), 3);
    ts.handle_key(KeyEvent::char('h'));
    ts.handle_key(KeyEvent::char('i'));
    assert_eq!(ts.filtered_len(), 1);
    assert_eq!(
        ts.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(ThinkingSelectorAction::Select {
            level: "high".into(),
            persist: false,
        })
    );
    assert_eq!(ts.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Handled);
    assert_eq!(ts.filtered_len(), 3);
    assert_eq!(ts.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Closed);

    let stats = SessionStatsModal::new(SessionStatsData {
        model_id: Some("gpt-5".into()),
        by_model: vec![ModelCostBreakdown {
            model: "gpt-5".into(),
            input_tokens: 12_000,
            output_tokens: 3_500,
            cost_usd: 0.042,
        }],
        ..Default::default()
    });
    assert!(stats.lines().iter().any(|l| l.contains("Per-Model Usage:")));
    assert!(stats.lines().iter().any(|l| l.contains("gpt-5 — ↑12k ↓3.5k · $0.0420")));
}

#[test]
fn ext_render_custom_tool_card_mcp_fallback_and_ansi_footer_status() {
    let theme = Theme::metis_default();
    let mut custom = CompactToolCard::new("tc-canary", "canary_probe");
    custom.status = ToolCardStatus::Succeeded { duration_ms: Some(12) };
    custom.custom_rendered_lines = Some(vec![
        "\x1b[38;2;180;120;240m◆ CanaryProbe\x1b[39m src/main.rs".into(),
        "line1\nline2".into(),
    ]);
    let rows = custom.render_rows(80, &theme, false, ColorCapability::TrueColor);
    let plain: Vec<String> = rows.iter().map(|r| r.plain_text()).collect();
    assert_eq!(plain, vec!["◆ CanaryProbe src/main.rs", "line1", "line2"]);
    assert_eq!(rows[0].cells[0].style.fg, metis_tui_render::Color::Rgb(180, 120, 240));

    let mut mcp = CompactToolCard::new("tc-mcp", "mcp__demo__fetch");
    mcp.status = ToolCardStatus::Succeeded { duration_ms: None };
    mcp.output_preview = "{\"status\":200}".into();
    let mcp_rows = mcp.render_rows(80, &theme, false, ColorCapability::TrueColor);
    assert!(mcp_rows[0].plain_text().contains("demo/fetch"), "{}", mcp_rows[0].plain_text());
    assert!(!mcp_rows[0].plain_text().contains("· ext"), "{}", mcp_rows[0].plain_text());

    let mut footer = CodexFooter::default();
    let snap = FooterSnapshot {
        cwd: "/repo".into(),
        model_id: Some("mock-1".into()),
        extension_statuses: vec![ExtensionStatus {
            key: "canary".into(),
            text: "\x1b[38;2;80;200;120m● canary:ready\x1b[39m".into(),
        }],
        ..Default::default()
    };
    let f_rows = footer.render_rows_at(&snap, 0, 0, 100, &theme);
    let status_row = f_rows
        .iter()
        .find(|r| r.plain_text().contains("canary:ready"))
        .expect("extension status row");
    assert!(
        status_row
            .cells
            .iter()
            .any(|s| s.text.contains("canary:ready") && s.style.fg == metis_tui_render::Color::Rgb(80, 200, 120)),
        "extension status must preserve ANSI SGR color"
    );
}

#[test]
fn cutover_widget_contracts_btw_mcp_panel_ctrl_c_and_kitty_shift_yn() {
    let theme = Theme::metis_default();
    let dim = theme.fg(metis_tui_render::ThemeToken::Dim);
    let row = |s: &str| {
        StyledRow::from_parts(
            vec![(StyledSpan::new(s, dim), metis_tui_render::CopySpanKind::Literal(s.to_string()))],
            RowBreakKind::HardNewline,
        )
    };
    let mut btw = BtwPanel::new();
    btw.push_tagged_row(row("secret thought"), BtwRowKind::Thinking);
    btw.push_tagged_row(row("tool sum"), BtwRowKind::ToolSummary);
    btw.push_tagged_row(row("tool detail"), BtwRowKind::ToolDetail);
    let mut buf = CellBuffer::new(80, 20);
    btw.render(&mut buf, Rect::new(0, 0, 80, 20), &theme);
    let collapsed = buf_text(&buf);
    assert!(!collapsed.contains("secret thought"));
    assert!(!collapsed.contains("tool detail"));
    assert_eq!(btw.handle_key(KeyEvent::ctrl('t')), SelectorOutcome::Handled);
    assert_eq!(btw.handle_key(KeyEvent::ctrl('o')), SelectorOutcome::Handled);
    buf.clear();
    btw.render(&mut buf, Rect::new(0, 0, 80, 20), &theme);
    let expanded = buf_text(&buf);
    assert!(expanded.contains("secret thought"));
    assert!(expanded.contains("tool detail"));

    let mut mcp = McpPanel::new(vec![McpServerItem {
        name: "demo".into(),
        transport: "http".into(),
        status: McpServerStatus::AuthRequired,
        enabled: true,
        tool_count: 1,
        resource_count: 0,
        tools: vec!["ping".into()],
    }]);
    assert_eq!(
        mcp.handle_key(KeyEvent::char('x')),
        SelectorOutcome::Action(McpAction::Logout { server: "demo".into() })
    );
    assert_eq!(
        mcp.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT)),
        SelectorOutcome::Action(McpAction::Reload)
    );

    let u_state: UsagePanelState =
        serde_json::from_value(json!({ "status": "ready", "view": "graph", "graph": { "series": [] } })).unwrap();
    let mut usage = UsagePanel::new(u_state);
    assert_eq!(usage.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Action(UsageAction::Close));
    assert_eq!(usage.handle_key(KeyEvent::ctrl('r')), SelectorOutcome::Ignored);

    let c_state: ContextViewState =
        serde_json::from_value(json!({ "tab": "usage", "usage": { "level": 1, "legend": [] } })).unwrap();
    let mut ctx = ContextViewPanel::new(c_state);
    assert_eq!(ctx.handle_key(KeyEvent::ctrl('c')), SelectorOutcome::Action(ContextViewAction::Close));
    assert_eq!(ctx.handle_key(KeyEvent::ctrl('r')), SelectorOutcome::Ignored);

    let mk = |id: &str, path: &str, ts: u64| ResumeSessionItem {
        session_id: id.into(),
        name: None,
        cwd: "/work".into(),
        path: path.into(),
        updated_at_ms: ts,
        message_count: 1,
        preview: id.into(),
        is_local: true,
        parent_session_path: None,
    };
    let mut resume = ResumeSelector::new(vec![mk("cur", "/a", 2), mk("old", "/b", 1)]);
    resume.current_session_path = Some("/a".into());
    resume.delete_enabled = true;
    resume.handle_key(KeyEvent::named(KeyCode::Down));
    resume.handle_key(KeyEvent::ctrl('d'));
    assert_eq!(
        resume.handle_key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT)),
        SelectorOutcome::Action(ResumeSelectorAction::Delete { session_id: "old".into() })
    );

    let cp_init: CustomProvidersState = serde_json::from_value(json!({
        "screen": "settings",
        "title": "Settings",
        "formMode": true,
        "actions": [
            { "id": "save", "label": "Save" },
            { "id": "delete", "label": "Delete" },
            { "id": "back", "label": "Back" }
        ]
    }))
    .unwrap();
    let mut cp = CustomProvidersPanel::new(cp_init);
    cp.handle_key(KeyEvent::named(KeyCode::Tab));
    cp.handle_key(KeyEvent::named(KeyCode::Right));
    cp.handle_key(KeyEvent::named(KeyCode::Right));
    let cp_err: CustomProvidersState = serde_json::from_value(json!({
        "screen": "settings",
        "title": "Settings",
        "formMode": true,
        "fieldError": "Provider removed",
        "actions": [{ "id": "back", "label": "Back" }]
    }))
    .unwrap();
    cp.apply_state(cp_err);
    assert_eq!(
        cp.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(CustomProvidersAction::Invoke { action_id: "back".into(), item_value: None })
    );
}

#[test]
fn pi_19_model_label_rank_and_auth_login_label() {
    let theme = Theme::metis_default();
    let mut ms = ModelSelector::new(vec![
        ModelChoice {
            provider: "llama".into(),
            model_id: "alpha-mini".into(),
            display_name: "Alpha Mini".into(),
            label: Some("2.4 GB · local".into()),
            rank: 1,
            context_window: None,
            input_cost_per_m: None,
            output_cost_per_m: None,
            is_subscription: false,
            is_current: false,
        },
        ModelChoice {
            provider: "llama".into(),
            model_id: "alpha-preset".into(),
            display_name: "Alpha Preset".into(),
            label: Some("8.1 GB · fast".into()),
            rank: 0,
            context_window: None,
            input_cost_per_m: None,
            output_cost_per_m: None,
            is_subscription: false,
            is_current: false,
        },
    ]);
    ms.set_query("alpha");
    assert_eq!(ms.selected_choice().map(|m| m.model_id.as_str()), Some("alpha-preset"));
    ms.set_query("local");
    assert_eq!(ms.filtered_len(), 1);
    assert_eq!(ms.selected_choice().map(|m| m.model_id.as_str()), Some("alpha-mini"));

    let mut buf = CellBuffer::new(96, 20);
    ms.render(&mut buf, Rect::new(0, 0, 96, 20), &theme);
    let rendered = buf_text(&buf);
    assert!(rendered.contains("alpha-mini · 2.4 GB · local"), "{rendered}");

    let mut auth = AuthLoginModal::pick_provider_choices(vec![AuthProviderChoice {
        id: "openai-codex".into(),
        display_label: "OpenAI Codex".into(),
        login_label: Some("Sign in with ChatGPT".into()),
        signed_in_label: Some("Signed in with ChatGPT".into()),
    }]);
    let mut auth_buf = CellBuffer::new(96, 16);
    auth.render(&mut auth_buf, Rect::new(0, 0, 96, 16), &theme);
    let auth_text = buf_text(&auth_buf);
    assert!(auth_text.contains("openai-codex — Sign in with ChatGPT"), "{auth_text}");
    assert_eq!(
        auth.handle_key(KeyEvent::named(KeyCode::Enter)),
        SelectorOutcome::Action(AuthLoginAction::SelectProvider {
            provider: "openai-codex".into(),
        })
    );
}

#[test]
fn tool_summary_renders_diamond_status_colors_yellow_title_and_shell_bullet() {
    let theme = Theme::metis_default();
    assert_eq!(metis_tui_render::display_width("⬩"), 1);

    let mut direct_bash = CompactToolCard::new("b1", "bash");
    direct_bash.tool_summary = Some("Inspect repo status".into());
    direct_bash.args_summary = Some("git status\ngit log -1\necho a\necho b".into());
    direct_bash.status = ToolCardStatus::Succeeded { duration_ms: Some(25) };
    let bash_rows = direct_bash.render_rows(96, &theme, false, ColorCapability::TrueColor);
    assert!(bash_rows[0].plain_text().starts_with("• Inspect repo status"));
    assert!(!bash_rows[0].plain_text().contains('⬩'));
    assert_eq!(bash_rows[0].cells[1].style.fg, theme.fg(metis_tui_render::ThemeToken::MdHeading).fg);
    let bash_all: String = bash_rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(bash_all.contains("│ git status"), "{bash_all}");
    assert!(bash_all.contains("… +1 more command line"), "{bash_all}");

    let mut generic_card = CompactToolCard::new("g-custom", "custom_check");
    generic_card.tool_summary = Some("Run custom verifier".into());
    generic_card.status = ToolCardStatus::Succeeded { duration_ms: Some(15) };
    let generic_rows = generic_card.render_rows(96, &theme, false, ColorCapability::TrueColor);
    assert!(generic_rows[0].plain_text().starts_with("• Run custom verifier"));
    assert_eq!(generic_rows[0].cells[1].style.fg, theme.fg(metis_tui_render::ThemeToken::MdHeading).fg);

    let mut plain_cm_root = CompactToolCard::new("cm-plain", "codemode");
    plain_cm_root.tool_summary = Some("Top-level codemode goal".into());
    plain_cm_root.status = ToolCardStatus::Succeeded { duration_ms: Some(100) };
    let mut plain_child = CompactToolCard::new("cm-plain/1", "bash");
    plain_child.parent_tool_call_id = Some("cm-plain".into());
    plain_child.args_summary = Some("echo hi".into());
    plain_child.status = ToolCardStatus::Succeeded { duration_ms: Some(10) };
    let plain_tree = CodemodeTreeCard {
        root: plain_cm_root,
        children: vec![CodemodeTreeCard::new(plain_child)],
    };
    let plain_rows = plain_tree.render_rows(96, &theme, false, ColorCapability::TrueColor);
    assert!(plain_rows[0].plain_text().contains("codemode  Top-level codemode goal"));
    let plain_text: String = plain_rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(!plain_text.contains('⬩'), "{plain_text}");

    let mut cm_root = CompactToolCard::new("cm1", "codemode");
    cm_root.tool_summary = Some("Verify build and tests".into());
    cm_root.status = ToolCardStatus::Succeeded { duration_ms: Some(300) };
    cm_root.codemode_groups = vec![
        CodemodeSummaryGroup {
            id: "g1".into(),
            summary: "All ok group".into(),
            parent_group_id: None,
            status: CodemodeGroupStatus::Succeeded,
            sequence: 0,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "g2".into(),
            summary: "All failed group".into(),
            parent_group_id: None,
            status: CodemodeGroupStatus::Succeeded,
            sequence: 1,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "g3".into(),
            summary: "Mixed group".into(),
            parent_group_id: None,
            status: CodemodeGroupStatus::Succeeded,
            sequence: 2,
            error: None,
        },
    ];
    let mk_child = |id: &str, gid: &str, name: &str, args: &str, status: ToolCardStatus| {
        let mut c = CompactToolCard::new(id, name);
        c.parent_tool_call_id = Some("cm1".into());
        c.group_id = Some(gid.into());
        c.args_summary = Some(args.into());
        c.status = status;
        CodemodeTreeCard::new(c)
    };
    let tree = CodemodeTreeCard {
        root: cm_root,
        children: vec![
            mk_child("cm1/1", "g1", "read", "Cargo.toml", ToolCardStatus::Succeeded { duration_ms: Some(5) }),
            mk_child("cm1/2", "g1", "grep", "foo", ToolCardStatus::Succeeded { duration_ms: Some(5) }),
            mk_child(
                "cm1/3",
                "g2",
                "bash",
                "cargo test",
                ToolCardStatus::Failed { duration_ms: Some(20), exit_code: Some(1) },
            ),
            mk_child("cm1/4", "g3", "bash", "npm run lint", ToolCardStatus::Succeeded { duration_ms: Some(10) }),
            mk_child(
                "cm1/5",
                "g3",
                "bash",
                "npm test",
                ToolCardStatus::Failed { duration_ms: Some(15), exit_code: Some(1) },
            ),
        ],
    };
    let rows = tree.render_rows(96, &theme, false, ColorCapability::TrueColor);
    let find_group_row = |label: &str| {
        rows.iter()
            .find(|r| r.plain_text().contains(label))
            .unwrap_or_else(|| panic!("missing group row {label}"))
    };
    let g1_row = find_group_row("All ok group");
    let g2_row = find_group_row("All failed group");
    let g3_row = find_group_row("Mixed group");
    assert_eq!(g1_row.cells[0].text, "⬩ ");
    assert_eq!(g1_row.cells[0].style.fg, theme.fg(metis_tui_render::ThemeToken::Success).fg);
    assert_eq!(g1_row.cells[1].style.fg, theme.fg(metis_tui_render::ThemeToken::MdHeading).fg);
    assert_eq!(g2_row.cells[0].style.fg, theme.fg(metis_tui_render::ThemeToken::Error).fg);
    assert_eq!(g3_row.cells[0].style.fg, theme.fg(metis_tui_render::ThemeToken::Dim).fg);

    let full_text: String = rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(full_text.contains("│ • Explored"), "{full_text}");
    assert!(full_text.contains("│ • Failed cargo test"), "{full_text}");
    assert!(full_text.contains("│ • Ran npm run lint"), "{full_text}");
}

#[test]
fn codemode_group_ordering_empty_phases_and_bash_tool_summary_skip_exploration() {
    let theme = Theme::metis_default();
    let mut root = CompactToolCard::new("cm-ord", "codemode");
    root.tool_summary = Some("Ordered parallel phases".into());
    root.status = ToolCardStatus::Succeeded { duration_ms: Some(120) };
    root.codemode_groups = vec![
        CodemodeSummaryGroup {
            id: "g-empty-first".into(),
            summary: "Phase 0 empty prep".into(),
            parent_group_id: None,
            status: CodemodeGroupStatus::Succeeded,
            sequence: 0,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "g-a".into(),
            summary: "Phase A".into(),
            parent_group_id: None,
            status: CodemodeGroupStatus::Succeeded,
            sequence: 1,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "g-b".into(),
            summary: "Phase B".into(),
            parent_group_id: None,
            status: CodemodeGroupStatus::Succeeded,
            sequence: 2,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "g-b-sub".into(),
            summary: "Phase B child".into(),
            parent_group_id: Some("g-b".into()),
            status: CodemodeGroupStatus::Succeeded,
            sequence: 4,
            error: None,
        },
    ];
    let mk_bash = |id: &str, gid: &str, cmd: &str, summary: Option<&str>| {
        let mut c = CompactToolCard::new(id, "bash");
        c.parent_tool_call_id = Some("cm-ord".into());
        c.group_id = Some(gid.into());
        c.args_summary = Some(cmd.into());
        c.tool_summary = summary.map(str::to_string);
        c.status = ToolCardStatus::Succeeded { duration_ms: Some(5) };
        CodemodeTreeCard::new(c)
    };
    let tree = CodemodeTreeCard {
        root,
        children: vec![
            mk_bash("cm-ord/1", "g-b", "ls -la", Some("Inspect directory via bash")),
            mk_bash("cm-ord/2", "g-b-sub", "echo sub", None),
            mk_bash("cm-ord/3", "g-b", "echo after-sub", None),
            mk_bash("cm-ord/4", "g-a", "echo from-a", None),
        ],
    };
    let rows = tree.render_rows(100, &theme, false, ColorCapability::TrueColor);
    let text: String = rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    let pos_empty = text.find("⬩ Phase 0 empty prep").expect("missing empty first group");
    let pos_a = text.find("⬩ Phase A").expect("missing Phase A");
    let pos_b = text.find("⬩ Phase B").expect("missing Phase B");
    let pos_b_first = text.find("• Inspect directory via bash").expect("bash toolSummary must not be swallowed");
    let pos_b_sub = text.find("⬩ Phase B child").expect("missing Phase B child");
    let pos_b_after = text.find("• Ran echo after-sub").expect("missing call after sub");
    assert!(pos_empty < pos_a && pos_a < pos_b, "groups must follow sequence order:\n{text}");
    assert!(pos_b < pos_b_first && pos_b_first < pos_b_sub && pos_b_sub < pos_b_after, "interleaved sub-group order:\n{text}");
    assert!(!text.contains("Explored"), "read-only bash with explicit toolSummary must not fold into Explored:\n{text}");
    assert_eq!(rows[0].cells[2].style.fg, theme.fg(metis_tui_render::ThemeToken::MdHeading).fg);
    assert!(rows[0].cells[2].style.modifiers.contains(metis_tui_render::Modifiers::BOLD));
    assert_eq!(
        SelectionExtractor::extract(&rows, SelectionRange::new(0, 0, 0, 100)).as_deref(),
        Some("Ordered parallel phases"),
    );

    let mut edge_root = CompactToolCard::new("cm-edge", "codemode");
    edge_root.status = ToolCardStatus::Succeeded { duration_ms: Some(50) };
    edge_root.codemode_groups = vec![
        CodemodeSummaryGroup {
            id: "cyc-1".into(),
            summary: "Cycle A".into(),
            parent_group_id: Some("cyc-2".into()),
            status: CodemodeGroupStatus::Succeeded,
            sequence: 0,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "cyc-2".into(),
            summary: "Cycle B".into(),
            parent_group_id: Some("cyc-1".into()),
            status: CodemodeGroupStatus::Succeeded,
            sequence: 1,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "mix-parent".into(),
            summary: "Mixed empty parent".into(),
            parent_group_id: None,
            status: CodemodeGroupStatus::Succeeded,
            sequence: 2,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "mix-ok".into(),
            summary: "Empty ok child".into(),
            parent_group_id: Some("mix-parent".into()),
            status: CodemodeGroupStatus::Succeeded,
            sequence: 3,
            error: None,
        },
        CodemodeSummaryGroup {
            id: "mix-err".into(),
            summary: "Empty failed child".into(),
            parent_group_id: Some("mix-parent".into()),
            status: CodemodeGroupStatus::Failed,
            sequence: 4,
            error: Some("validation mismatch".into()),
        },
    ];
    let edge_rows = CodemodeTreeCard::new(edge_root).render_rows(100, &theme, false, ColorCapability::TrueColor);
    let edge_text: String = edge_rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(edge_text.contains("Cycle A") && edge_text.contains("Cycle B"), "cycles must not drop groups:\n{edge_text}");
    assert!(edge_text.contains("validation mismatch"), "empty failed group error must render:\n{edge_text}");
    let mix_row = edge_rows
        .iter()
        .find(|r| r.plain_text().contains("Mixed empty parent"))
        .expect("missing mixed empty parent");
    assert_eq!(mix_row.cells[0].style.fg, theme.fg(metis_tui_render::ThemeToken::Dim).fg);

    let mut long_bash = CompactToolCard::new("b-wrap", "bash");
    let long_summary = "验证非常长的工具摘要在窄终端下自动折行且不丢失尾部退出码信息";
    long_bash.tool_summary = Some(long_summary.into());
    long_bash.args_summary = Some("false".into());
    long_bash.status = ToolCardStatus::Failed {
        duration_ms: Some(15),
        exit_code: Some(2),
    };
    let wrapped = long_bash.render_rows(32, &theme, false, ColorCapability::TrueColor);
    let header_end = wrapped
        .iter()
        .position(|r| r.plain_text().contains("│ false"))
        .expect("missing command rail");
    assert!(header_end >= 2, "long toolSummary should wrap across >=2 rows");
    let header_text: String = wrapped[..header_end].iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(header_text.contains("· exit 2"), "wrapped header must keep exit code:\n{header_text}");
    assert!(!header_text.contains('…'), "wrapped header must not ellipsis-truncate:\n{header_text}");
    assert!(wrapped[1].plain_text().starts_with("  "), "continuation line must hanging-indent");
    let copied = SelectionExtractor::extract(&wrapped, SelectionRange::new(0, 0, header_end - 1, 32))
        .expect("wrapped header copyable");
    assert_eq!(copied, format!("{long_summary} · exit 2"));
}

#[test]
fn codemode_and_exploration_granular_click_regions_and_panel_toggles() {
    let theme = Theme::metis_default();
    let mut root = CompactToolCard::new("cm-gran", "codemode");
    root.tool_summary = Some("Inspect build and tests".into());
    root.codemode_script = Some("const a = await tools.bash({ command: 'echo 1' });\nreturn a;".into());
    root.status = ToolCardStatus::Succeeded { duration_ms: Some(320) };
    root.output_preview = "Script completed\nWall time 0.3 seconds\nOutput:\n{\"ok\":true}".into();
    root.codemode_groups = vec![CodemodeSummaryGroup {
        id: "g1".into(),
        summary: "Phase 1".into(),
        parent_group_id: None,
        status: CodemodeGroupStatus::Succeeded,
        sequence: 0,
        error: None,
    }];

    let mut c1 = CompactToolCard::new("cm-gran/1", "bash");
    c1.parent_tool_call_id = Some("cm-gran".into());
    c1.group_id = Some("g1".into());
    c1.call_sequence = Some(1);
    c1.args_summary = Some("echo 1".into());
    c1.status = ToolCardStatus::Succeeded { duration_ms: Some(10) };
    c1.output_preview = (1..=8).map(|i| format!("c1-line-{i}")).collect::<Vec<_>>().join("\n");

    let mut c2 = CompactToolCard::new("cm-gran/2", "bash");
    c2.parent_tool_call_id = Some("cm-gran".into());
    c2.group_id = Some("g1".into());
    c2.call_sequence = Some(2);
    c2.args_summary = Some("echo 2".into());
    c2.status = ToolCardStatus::Succeeded { duration_ms: Some(10) };
    c2.output_preview = (1..=8).map(|i| format!("c2-line-{i}")).collect::<Vec<_>>().join("\n");

    let mut c_prev = CompactToolCard::new("cm-gran/?", "bash");
    c_prev.parent_tool_call_id = Some("cm-gran".into());
    c_prev.group_id = Some("g1".into());
    c_prev.call_sequence = Some(3);
    c_prev.args_summary = Some("echo preview".into());
    c_prev.status = ToolCardStatus::Running;

    let tree = CodemodeTreeCard::from_flat_calls(vec![root, c1, c2, c_prev]).pop().unwrap();
    let (rows0, regs0) = tree.render_rows_with_regions(96, &theme, false, None, ColorCapability::TrueColor);
    let text0: String = rows0.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(!text0.contains("const a = await"), "collapsed hides script");
    assert!(!text0.contains("c1-line-4"), "collapsed caps child 1 output");
    assert!(!text0.contains("Script output"), "collapsed hides script output");

    let group_row = rows0.iter().position(|r| r.plain_text().contains("Phase 1")).unwrap();
    assert!(
        !regs0.iter().any(|r| group_row >= r.start_row && group_row < r.end_row),
        "group header must not trigger expansion"
    );
    assert!(
        regs0.iter().any(|r| r.target == ToolCardClickTarget::CodemodeScript && r.start_row == 0 && r.end_row == 1),
        "only top codemode line should map to CodemodeScript: {regs0:?}"
    );
    assert!(
        regs0.iter().any(|r| r.target == ToolCardClickTarget::CodemodeChild("cm-gran/1".into())),
        "non-preview child 1 must have its own region"
    );
    assert!(
        !regs0.iter().any(|r| r.target == ToolCardClickTarget::CodemodeChild("cm-gran/?".into())),
        "preview /? child must not have click region"
    );
    assert!(
        regs0.iter().any(|r| r.target == ToolCardClickTarget::CodemodeOutput),
        "Took footer must map to CodemodeOutput when script output exists"
    );

    let mut exp_child1 = CodemodeExpansionState::default();
    exp_child1.children.insert("cm-gran/1".into(), true);
    let (rows1, _) = tree.render_rows_with_regions(96, &theme, false, Some(&exp_child1), ColorCapability::TrueColor);
    let text1: String = rows1.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(!text1.contains("const a = await"), "expanding child 1 must not expand script");
    assert!(text1.contains("c1-line-4"), "expanding child 1 shows full child 1 output");
    assert!(!text1.contains("c2-line-4"), "expanding child 1 must not expand child 2");
    assert!(!text1.contains("Script output"), "expanding child 1 must not expand script output");

    let exp_script = CodemodeExpansionState {
        script: Some(true),
        ..CodemodeExpansionState::default()
    };
    let (rows_s, _) = tree.render_rows_with_regions(96, &theme, false, Some(&exp_script), ColorCapability::TrueColor);
    let text_s: String = rows_s.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(text_s.contains("const a = await"), "toggling script shows script");
    assert!(!text_s.contains("c1-line-4"), "toggling script must not expand child 1");
    assert!(!text_s.contains("Script output"), "toggling script must not expand script output");

    let exp_out = CodemodeExpansionState {
        output: Some(true),
        ..CodemodeExpansionState::default()
    };
    let (rows_o, _) = tree.render_rows_with_regions(96, &theme, false, Some(&exp_out), ColorCapability::TrueColor);
    let text_o: String = rows_o.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(text_o.contains("Script output") && text_o.contains("{\"ok\":true}"), "toggling output shows script output");
    assert!(!text_o.contains("const a = await"), "toggling output must not expand script");

    let group = ExplorationGroupCard {
        members: vec![
            ExplorationMember {
                tool_call_id: "e1".into(),
                tool_name: "read".into(),
                args_summary: Some("a.rs".into()),
                status: ToolCardStatus::Succeeded { duration_ms: Some(5) },
                output_preview: "body-of-a".into(),
                image_count: 0,
            },
            ExplorationMember {
                tool_call_id: "e2".into(),
                tool_name: "read".into(),
                args_summary: Some("b.rs".into()),
                status: ToolCardStatus::Succeeded { duration_ms: Some(5) },
                output_preview: "body-of-b".into(),
                image_count: 0,
            },
        ],
    };
    let mut mem_ov = std::collections::HashMap::new();
    mem_ov.insert("e2".to_string(), true);
    let (eg_rows, eg_regs) = group.render_rows_with_regions(80, &theme, false, Some(&mem_ov), ColorCapability::TrueColor);
    let eg_text: String = eg_rows.iter().map(|r| r.plain_text()).collect::<Vec<_>>().join("\n");
    assert!(!eg_text.contains("body-of-a"), "member e1 must stay collapsed");
    assert!(eg_text.contains("body-of-b"), "member e2 must expand independently");
    assert_eq!(eg_regs.len(), 2);

    let mut btw = BtwPanel::new();
    btw.push_tagged_row(
        StyledRow::decoration(vec![StyledSpan::new("secret thought", Style::default())], RowBreakKind::HardNewline),
        BtwRowKind::Thinking,
    );
    btw.push_tagged_row(
        StyledRow::decoration(vec![StyledSpan::new("• bash", Style::default())], RowBreakKind::HardNewline),
        BtwRowKind::ToolSummary,
    );
    btw.push_tagged_row(
        StyledRow::decoration(vec![StyledSpan::new("  detail-out", Style::default())], RowBreakKind::HardNewline),
        BtwRowKind::ToolDetail,
    );
    let mut buf = CellBuffer::new(90, 20);
    btw.render(&mut buf, Rect::new(0, 0, 90, 20), &theme);
    let before = buf_text(&buf);
    assert!(!before.contains("secret thought") && !before.contains("detail-out"));
    let modal = BtwPanel::modal_rect(Rect::new(0, 0, 90, 20));
    let click_tool = MouseEvent {
        x: modal.x + 3,
        y: modal.y + 3,
        button: MouseButton::Left,
        kind: MouseKind::Click,
        modifiers: KeyModifiers::default(),
    };
    assert_eq!(btw.handle_mouse(click_tool), SelectorOutcome::Handled);
    let mut buf2 = CellBuffer::new(90, 20);
    btw.render(&mut buf2, Rect::new(0, 0, 90, 20), &theme);
    let after = buf_text(&buf2);
    assert!(!after.contains("secret thought"), "clicking tool must not expand thinking");
    assert!(after.contains("detail-out"), "clicking tool must expand its details");
}

#[test]
fn fuzzy_model_ranking_matches_pi_1_11_anchor_and_swap() {
    let opus = "anthropic anthropic/claude-opus-5-5 anthropic claude-opus-5-5 Claude Opus 5.5";
    let sonnet = "anthropic anthropic/claude-sonnet-5-5 anthropic claude-sonnet-5-5 Claude Sonnet 5.5";
    for query in ["opus55", "opus5", "55opus"] {
        let om = fuzzy_match(query, opus);
        let sm = fuzzy_match(query, sonnet);
        assert!(om.matches && sm.matches);
        assert!(om.score < sm.score, "{query}: opus={} sonnet={}", om.score, sm.score);
    }
    assert!((fuzzy_match("55opus", opus).score - (fuzzy_match("opus55", opus).score + 5.0)).abs() < 1e-6);

    let models = vec![sonnet.to_string(), opus.to_string()];
    for query in ["opus55", "opus5", "55opus"] {
        let ranked = fuzzy_filter(&models, query, |s| s.clone());
        assert_eq!(ranked.first(), Some(&opus.to_string()), "{query} ranking");
    }
}

#[test]
fn footer_billing_label_prefers_payg_and_falls_back_to_subscription() {
    let theme = Theme::metis_default();
    let mut footer = CodexFooter::default();
    let mut buf = CellBuffer::new(120, 8);
    let bounds = buf.bounds();
    let mut snap = FooterSnapshot {
        model_id: Some("claude-opus-5-5".into()),
        is_subscription: true,
        billing_label: Some("(payg)".into()),
        ..Default::default()
    };
    footer.render(&mut buf, bounds, &snap, &theme);
    let rendered = buf_text(&buf);
    assert!(rendered.contains("claude-opus-5-5 (payg)"), "{rendered}");
    assert!(!rendered.contains("(sub)"), "{rendered}");

    snap.billing_label = None;
    buf.clear();
    footer.render(&mut buf, bounds, &snap, &theme);
    assert!(buf_text(&buf).contains("claude-opus-5-5 (sub)"));
}
