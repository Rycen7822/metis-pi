pub mod builder;
pub mod catalog;
pub mod format;
pub mod io_ext;
pub mod reader;
pub mod scanner;

pub use builder::{BuildStats, build_index, build_index_bytes, compute_boundary_crcs};
pub use catalog::{
    CatalogListResult, CatalogScanStats, SessionCatalog, SessionCatalogEntry, catalog_cache_path,
    default_session_dir_for_cwd, list_all_sessions, list_local_sessions, local_uncached_bytes,
    paths_equal, session_cwd_matches,
};
pub use format::{
    HFLAG_HAS_COMPACTION, HFLAG_HAS_LABELS, HFLAG_HAS_SESSION_NAME, HFLAG_HAS_SIDE_BRANCHES,
    HFLAG_HAS_SPARSE_SPECIAL, HFLAG_HAS_THINKING_ENTRY, IDX_FORMAT_MINOR_V1_1, IDX_HEADER_SIZE,
    IDX_MAGIC, IDX_RECORD_STRIDE, IDX_VERSION, IdxHeader, NO_IDX, OVERSIZED_LINE_BYTES,
    RFLAG_OVERSIZED, Record64, SFLAG_ON_ACTIVE_BRANCH, SPECIAL_COMPACTION, SPECIAL_CUSTOM,
    SPECIAL_CUSTOM_MESSAGE, SPECIAL_MODEL_CHANGE, SPECIAL_SYSTEM_MSG,
    SPECIAL_THINKING_LEVEL_CHANGE, SparseSlot, cache_path_for_session, canonical_key_for_platform,
    canonical_session_key, entry_type_str, format_iso8601_ms, role_str, sha256_hex, thinking_str,
};
pub use reader::{
    RawLineSliceResult, SessionIndex, TreeChildrenPage, TreeWindowItem, TreeWindowResult,
    is_chat_visible_record, trim_incomplete_utf8_tail,
};

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Write;

    use super::*;

    #[test]
    fn builds_reads_mtsx_v1_1_sparse_rollups_tree_and_raw_slice() {
        let dir = std::env::temp_dir().join(format!("metis-idx-v11-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("sample.jsonl");
        let idx = cache_path_for_session(&dir, &jsonl);

        let mut f = File::create(&jsonl).unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"session","version":3,"id":"sess-v11","#,
                r#""timestamp":"2026-12-01T00:00:00.000Z","cwd":"/tmp/ws"}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"sys1","parentId":null,"timestamp":"2026-12-01T00:00:01.000Z","#,
                r#""message":{{"role":"system","content":"sys prompt"}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"custom","id":"c1","parentId":"sys1","timestamp":"2026-12-01T00:00:02.000Z","#,
                r#""customType":"goal-state","data":{{"ok":true}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"u1","parentId":"c1","timestamp":"2026-12-01T00:00:03.000Z","#,
                r#""message":{{"role":"user","content":"hello"}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"a1","parentId":"u1","timestamp":"2026-12-01T00:00:04.000Z","#,
                r#""message":{{"role":"assistant","provider":"openai","model":"gpt-5","#,
                r#""content":[{{"type":"text","text":"reply 1"}}],"#,
                r#""usage":{{"input":100,"output":20,"cacheRead":10,"cacheWrite":5,"cost":{{"total":0.5}}}}}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"usage","id":"us1","parentId":"a1","timestamp":"2026-12-01T00:00:05.000Z","#,
                r#""provider":"openai","model":"gpt-5","#,
                r#""usage":{{"input":50,"output":10,"cacheRead":0,"cacheWrite":0,"cost":{{"total":0.25}}}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"side1","parentId":"u1","timestamp":"2026-12-01T00:00:06.000Z","#,
                r#""message":{{"role":"assistant","content":[{{"type":"text","text":"side alt"}}]}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"compaction","id":"cmp1","parentId":"us1","timestamp":"2026-12-01T00:00:07.000Z","#,
                r#""summary":"compacted summary","firstKeptEntryId":"u1","tokensBefore":1234,"#,
                r#""usage":{{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"cost":{{"total":0.1}}}}}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"thinking_level_change","id":"th1","parentId":"cmp1","#,
                r#""timestamp":"2026-12-01T00:00:08.000Z","thinkingLevel":"high"}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"model_change","id":"mc1","parentId":"th1","#,
                r#""timestamp":"2026-12-01T00:00:09.000Z","provider":"anthropic","modelId":"claude-4"}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"label","id":"lb1","parentId":"mc1","timestamp":"2026-12-01T00:00:10.000Z","#,
                r#""targetId":"u1","label":"checkpoint"}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"session_info","id":"si1","parentId":"lb1","#,
                r#""timestamp":"2026-12-01T00:00:11.000Z","name":"My Session"}}"#
            )
        )
        .unwrap();
        writeln!(
            f,
            concat!(
                r#"{{"type":"message","id":"u2","parentId":"si1","timestamp":"2026-12-01T00:00:12.000Z","#,
                r#""message":{{"role":"user","content":"after compaction 你好世界"}}}}"#
            )
        )
        .unwrap();
        drop(f);

        let stats = build_index(&jsonl, &idx, 2).unwrap();
        assert_eq!(stats.record_count, 12);
        assert_eq!(stats.sparse_special_count, 5);
        assert_eq!(stats.compaction_count, 1);
        assert_eq!(stats.label_count, 1);

        let reader = SessionIndex::open(&jsonl, &idx).unwrap();
        let hdr = reader.header();
        assert_eq!(hdr.format_minor, IDX_FORMAT_MINOR_V1_1);
        assert_ne!(hdr.flags & HFLAG_HAS_SPARSE_SPECIAL, 0);
        assert_ne!(hdr.flags & HFLAG_HAS_THINKING_ENTRY, 0);
        assert_eq!(hdr.rollup_input_tokens, 160);
        assert_eq!(hdr.rollup_output_tokens, 35);
        assert!((hdr.rollup_cost_total - 0.85).abs() < 1e-9);
        assert_eq!(reader.read_session_name().unwrap().as_deref(), Some("My Session"));
        assert_eq!(reader.active_thinking_level(), Some("high"));
        assert_eq!(
            reader.read_active_provider_model().unwrap(),
            (Some("anthropic".into()), Some("claude-4".into()))
        );

        let specials = reader.read_sparse_specials().unwrap();
        assert_eq!(
            specials.iter().map(|s| s.special_kind).collect::<Vec<_>>(),
            vec![
                SPECIAL_SYSTEM_MSG,
                SPECIAL_CUSTOM,
                SPECIAL_COMPACTION,
                SPECIAL_THINKING_LEVEL_CHANGE,
                SPECIAL_MODEL_CHANGE,
            ]
        );
        assert!(specials.iter().all(|s| (s.slot_flags & SFLAG_ON_ACTIVE_BRANCH) != 0));
        assert_eq!(reader.lookup_id("u2").unwrap(), Some(11));

        let tree = reader.build_tree_window(None, 256).unwrap();
        assert!(tree.items.iter().any(|it| it.entry_id == "side1"));
        assert!(tree.items.iter().any(|it| it.entry_id == "u1" && it.label.as_deref() == Some("checkpoint")));

        let slice = reader.read_raw_line_slice("u2", 0, 120).unwrap().unwrap();
        assert!(slice.text.contains("u2"));
        assert!(!slice.text.ends_with('\u{FFFD}'));

        let seq = reader.select_compaction_aware_fast(hdr.leaf_idx).unwrap();
        assert_eq!(seq[0].0, hdr.latest_compaction_idx);
        assert_eq!(seq.last().unwrap().0, hdr.leaf_idx);

        let mem_reader = SessionIndex::from_jsonl_in_memory(&jsonl).unwrap();
        assert_eq!(mem_reader.header().record_count, 12);

        let root_children = reader.read_tree_children(None, 0, 10).unwrap();
        assert_eq!(root_children.items.len(), 1);
        assert_eq!(root_children.items[0].entry_id, "sys1");
        assert!(!root_children.has_more);

        let u1_children_p1 = reader.read_tree_children(Some("u1"), 0, 1).unwrap();
        assert_eq!(u1_children_p1.items.len(), 1);
        assert_eq!(u1_children_p1.items[0].entry_id, "a1");
        assert!(u1_children_p1.has_more);
        assert_eq!(u1_children_p1.next_cursor, Some(1));
        let u1_children_p2 = reader.read_tree_children(Some("u1"), 1, 10).unwrap();
        assert_eq!(u1_children_p2.items.len(), 1);
        assert_eq!(u1_children_p2.items[0].entry_id, "side1");
        assert!(!u1_children_p2.has_more);

        let orig_bytes = fs::read(&jsonl).unwrap();
        fs::write(&jsonl, &orig_bytes[..orig_bytes.len() - 10]).unwrap();
        assert!(SessionIndex::open(&jsonl, &idx).is_err());

        let mut corrupted = orig_bytes.clone();
        corrupted[10] = b'X';
        fs::write(&jsonl, &corrupted).unwrap();
        assert!(SessionIndex::open(&jsonl, &idx).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snaps_indexed_bytes_back_to_last_complete_line_on_partial_tail() {
        let dir = std::env::temp_dir().join(format!("metis-idx-partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let jsonl = dir.join("partial.jsonl");
        let idx = dir.join("partial.v1.idx");

        let complete = concat!(
            r#"{"type":"session","version":3,"id":"s-part","timestamp":"2026-11-01T00:00:00.000Z","cwd":"/tmp"}"#,
            "\n",
            r#"{"type":"message","id":"u1","parentId":null,"timestamp":"2026-11-01T00:00:01.000Z","message":{"role":"user","content":"hi"}}"#,
            "\n"
        );
        let partial_fragment = r#"{"type":"message","id":"u2","parentId":"u1","message":{"role":"user","content":"incom"#;
        fs::write(&jsonl, format!("{complete}{partial_fragment}")).unwrap();

        let stats = build_index(&jsonl, &idx, 1).unwrap();
        assert_eq!(stats.record_count, 1);

        let reader = SessionIndex::open(&jsonl, &idx).unwrap();
        assert_eq!(reader.header().indexed_bytes, complete.len() as u64);
        assert_eq!(reader.tail_unindexed_bytes, partial_fragment.len() as u64);

        let _ = fs::remove_dir_all(&dir);
    }
}
