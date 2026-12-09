pub mod attachments;
pub mod codec;
pub mod metadata;
pub mod safety;
pub mod store;

pub use attachments::{
    CODEC_ATTACH_RAW, CODEC_ATTACH_ZSTD, ExtractedAttachment, MIN_ATTACHMENT_RAW_BYTES,
    hex_decode_32, hex_encode, might_contain_base64_attachment, restore_base64_attachments,
    strip_base64_attachments,
};
pub use codec::{
    CODEC_RAW, CODEC_ZSTD, CODEC_ZSTD_CDICT, ZstdCodecs, default_pi_dict, train_cover_dict,
};
pub use metadata::{
    ETYPE_BRANCH_SUMMARY, ETYPE_COMPACTION, ETYPE_CONTEXT_EDIT, ETYPE_CUSTOM,
    ETYPE_CUSTOM_MESSAGE, ETYPE_LABEL, ETYPE_MESSAGE, ETYPE_MODEL_CHANGE, ETYPE_SESSION_INFO,
    ETYPE_THINKING_LEVEL_CHANGE, ETYPE_UNKNOWN, ETYPE_USAGE, EntryMeta, FLAG_CHAT_VISIBLE,
    FLAG_DISPLAY_FALSE, FLAG_HAS_ATTACHMENT, FLAG_HAS_META_EXTRA, FLAG_IS_COMPACTION,
    MAX_META_EXTRA_BYTES, ROLE_ASSISTANT, ROLE_BASH_EXECUTION, ROLE_CUSTOM, ROLE_NONE, ROLE_OTHER,
    ROLE_SYSTEM, ROLE_TOOL_RESULT, ROLE_USER, entry_type_str, extract_meta_extra, parse_entry_meta,
    parse_iso8601_ms, role_str,
};
pub use safety::{
    JournalPolicy, QuickCheckOutcome, SyncMode, is_nfs_dir, is_sqlite_file,
    is_sqlite_session_path, quick_check_budgeted, restrict_db_permissions,
};
pub use store::{
    DEFAULT_COLD_BLOCK_LRU_BYTES, DEFAULT_COLD_LEVEL, DEFAULT_COLD_MAX_RAW_BYTES,
    DEFAULT_COLD_MAX_ROWS, DEFAULT_COLD_SKIP_RAW_BYTES, DEFAULT_DICT_MAX_BYTES,
    DEFAULT_HOT_TAIL_KEEP, DEFAULT_QUICK_CHECK_BUDGET_MS, DEFAULT_WAL_CAP_BYTES,
    DEFAULT_WAL_IDLE_BYTES, DbDepthRow, DbStatReport, DbStatRow, EntryRowMeta, ImportStats,
    MigrateStats, STORAGE_COLD_BLOCK, STORAGE_HOT_SINGLE, SealStats, SessionStore,
    SessionSummary, StoreOptions, UsageScanBatch,
};
