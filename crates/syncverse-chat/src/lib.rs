//! Smart in-player chat, binary log storage, inverted index FTS, and slash commands.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod announcements;
pub mod commands;
pub mod dedup;
pub mod error;
pub mod export;
pub mod index;
pub mod record;
pub mod storage;
pub mod store;

pub use announcements::{
    format_timecode, format_timecode_hms, RoomAnnouncement, RoomAnnouncementEvent,
    SYSTEM_SENDER_ID, SYSTEM_SENDER_NAME,
};

pub use commands::{
    format_help, format_sync_status_report, format_who_report, parse_clear_mode,
    parse_clip_frame_accurate, parse_delay_ms, parse_dj_command, parse_export_command,
    parse_moderation_or_export_command, parse_poll_close_command, parse_time_to_ms,
    parse_transfer_host_command, ActivePoll, Bookmark, ClearMode, ClipDefinition, DispatchAction,
    DjCommand, ExportFormat, ModerationOrExportCommand, ParsedCommand, ParsedSlashCommand,
    RoomMemberSummary, SlashCommandDispatcher, SlashCommandParser, SyncDiagnostics,
};
pub use dedup::{
    content_hash_64, record_content_hash, ChatDedupKey, ChatDeduplicator, DEFAULT_DEDUP_CAPACITY,
};
pub use error::ChatError;
pub use export::{
    export_bookmarks_markdown, export_chat_records, export_chat_to_path, export_history_json,
    export_transcript_markdown, format_media_timecode, ChatExportFormat, TranscriptFormat,
};
pub use index::{is_cjk, tokenize_spec, InvertedIndexFts, STOP_WORDS};
pub use record::{
    make_file_header, ChatNetworkPacket, ChatRecord, FLAG_HAS_MEDIA_HASH, FLAG_TOMBSTONE,
    HEADER_MAGIC, HEADER_VERSION, MAX_RECORD_LEN, RECORD_TYPE_BOOKMARK, RECORD_TYPE_COMMAND,
    RECORD_TYPE_REACTION, RECORD_TYPE_TEXT, SYNC_WORD, UNANCHORED_MEDIA_PTS,
};
pub use storage::{
    ChatLogStorage, ChatRecoveryScanner, CompactionPolicy, RecoveryStats, SYNC_COALESCE_INTERVAL,
};
pub use store::{BookmarkEntry, ChatStore, ChatStoreTrait, ClearReport, SearchResult};
