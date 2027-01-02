//! Common foundational types, readers, CRC32, and error definitions for Syncverse.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod bookmarks;
pub mod chapters;
pub mod crc;
pub mod error;
pub mod keybindings;
pub mod path;
pub mod reader;
pub mod subtitle_search;
pub mod subtitles;
pub mod time;
pub mod userdata;

pub use bookmarks::{
    build_unified_timeline, MediaBookmark, MediaBookmarkStore, TimelineEntryKind,
    TimelineJumpEntry, MAX_BOOKMARKS_PER_MEDIA, MAX_BOOKMARK_MEDIA_KEYS,
};

pub use chapters::{
    classify_chapter_title, find_skippable_chapter, ChapterCategory, ChapterSkipDecision,
    ChapterSkipPolicy, ChapterSkipTracker, SkippableChapterHit, SleepTimer, SleepTimerEvent,
    SleepTimerMode, DEFAULT_MAX_SKIPPABLE_CHAPTER_MS, SLEEP_TIMER_FADE_MS,
    SLEEP_TIMER_PRESET_MINUTES,
};
pub use crc::Crc32;
pub use error::CommonError;
pub use keybindings::{KeyAction, KeyBindings, KeyCombo, KeybindPreset, LogicalKey};
pub use path::{find_next_episode, normalize_target_path};
pub use reader::{BitReader, ByteReader};
pub use subtitle_search::{
    export_subtitles, export_subtitles_to_path, format_hms_timestamp, format_srt_timestamp,
    format_vtt_timestamp, search_subtitle_cues, SubtitleExportFormat, SubtitleSearchHit,
};
pub use subtitles::{
    normalize_lang_tag, select_initial_subtitle_track_by_langs, SubtitleCue, SubtitleSource,
    SubtitleTextSpan, SubtitleTrack,
};
pub use time::{MediaTime, WallTime};
pub use userdata::{
    atomic_write, FileKey, MediaProfile, MediaProfileStore, ResumeEntry, ResumeStore, Settings,
    UserDataError, UserDirs, DEFAULT_SDR_WHITE_NITS, DEFAULT_TONEMAP_OPERATOR,
    MEDIA_PROFILE_CAPACITY,
};
