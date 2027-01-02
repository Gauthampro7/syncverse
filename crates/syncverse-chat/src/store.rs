//! Unified chat store providing persistent logging, in-memory indexing, search, and slash commands.

use std::path::Path;

use crate::commands::{
    parse_clear_mode, ClearMode, DispatchAction, ExportFormat, SlashCommandDispatcher,
};
use crate::dedup::ChatDeduplicator;
use crate::error::ChatError;
use crate::export::{export_history_json, export_transcript_markdown};
use crate::index::{tokenize_spec, InvertedIndexFts};
use crate::record::{ChatRecord, FLAG_TOMBSTONE, UNANCHORED_MEDIA_PTS};
use crate::storage::{ChatLogStorage, CompactionPolicy, RecoveryStats};

/// Persistent timeline bookmark entry recovered from `syncplay_chat.bin`.
///
/// Suitable for rendering seekbar timeline pins and jumping directly to bookmarked timestamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkEntry {
    /// Media presentation timestamp in milliseconds where the bookmark is pinned.
    pub media_timestamp_ms: u64,
    /// Physical UTC wall-clock timestamp in milliseconds when the bookmark was created.
    pub wall_timestamp_utc_ms: u64,
    /// 16-byte UUID of the user who created the bookmark.
    pub sender_id: [u8; 16],
    /// Display name of the user who created the bookmark.
    pub sender_name: String,
    /// Optional descriptive label for the bookmark pin.
    pub label: Option<String>,
}

/// Summary report returned after a `/clear` log rotation and compaction pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClearReport {
    /// Number of records removed by compaction.
    pub removed_records: usize,
    /// Number of live records retained (e.g. preserved bookmarks).
    pub retained_records: usize,
}

/// Result item produced by a full-text search query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    /// 0-based index of the matching record.
    pub record_index: usize,
    /// Matching chat record.
    pub record: ChatRecord,
    /// Specific terms from the search query that matched.
    pub matched_terms: Vec<String>,
}

/// Trait abstraction defining the interface for chat store backends.
pub trait ChatStoreTrait: Send + Sync {
    /// Appends a new chat record.
    fn append(&mut self, record: &ChatRecord) -> Result<u64, ChatError>;
    /// Searches stored records for a query string.
    fn search(&self, query: &str) -> Vec<SearchResult>;
    /// Queries records in a timeline window around `media_ts`.
    fn query_timeline_window(&self, media_ts: u64, window_ms: u64) -> Vec<ChatRecord>;
    /// Exports conversation history to JSON string.
    fn export_history_json(&self) -> String;
}

/// Unified chat store binding crash-resilient file persistence, inverted index FTS,
/// and interactive slash commands.
#[derive(Debug, Default)]
pub struct ChatStore {
    storage: Option<ChatLogStorage>,
    index: InvertedIndexFts,
    dispatcher: SlashCommandDispatcher,
    recovery_stats: Option<RecoveryStats>,
    auto_compacted_on_open: bool,
}

impl ChatStore {
    /// Creates a new in-memory chat store without disk persistence.
    pub fn new_in_memory() -> Self {
        Self::default()
    }

    /// Opens or creates a binary log file at `path`, recovers all valid records,
    /// auto-compacts using [`CompactionPolicy::default`] when needed (always preserving live
    /// bookmarks), indexes them into memory, and prepares the store for appending.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ChatError> {
        Self::open_with_policy(path, CompactionPolicy::default())
    }

    /// Opens or creates a binary log file at `path`, evaluating `policy` to decide whether to
    /// auto-compact on open.
    ///
    /// Auto-compaction runs when:
    /// - `stats.corrupted_chunks + stats.torn_writes > 0`, or
    /// - dead bytes exceed `policy.dead_ratio` of file size (with default `0.5`, i.e., `file_size > 2 * live_bytes`), or
    /// - `policy.max_records > 0` and live record count exceeds `policy.max_records`, or
    /// - `policy.max_file_bytes > 0` and file size exceeds `policy.max_file_bytes` with dead space present.
    ///
    /// Live `RECORD_TYPE_BOOKMARK` records are **always** preserved during auto-compaction.
    pub fn open_with_policy(
        path: impl AsRef<Path>,
        policy: CompactionPolicy,
    ) -> Result<Self, ChatError> {
        let mut storage = ChatLogStorage::open(path)?;
        let file_size = storage.file_size_bytes()?;
        let (records, stats) = storage.recover()?;

        let mut live_records: Vec<ChatRecord> = Vec::with_capacity(records.len());
        let mut live_bytes: u64 = 16; // fixed SPCH file header
        let mut has_tombstones = false;
        for rec in &records {
            if rec.is_tombstoned() {
                has_tombstones = true;
            } else {
                if let Ok(encoded) = rec.try_serialize_record() {
                    live_bytes = live_bytes.saturating_add(encoded.len() as u64);
                }
                live_records.push(rec.clone());
            }
        }

        let dead_bytes = file_size.saturating_sub(live_bytes);
        let corruption_detected = stats.corrupted_chunks.saturating_add(stats.torn_writes) > 0;
        let dead_ratio_exceeded = file_size > 16
            && (dead_bytes as f64) > (file_size as f64) * (policy.dead_ratio.clamp(0.0, 1.0) as f64);
        let max_records_exceeded =
            policy.max_records > 0 && live_records.len() > policy.max_records;
        let max_bytes_exceeded =
            policy.max_file_bytes > 0 && file_size > policy.max_file_bytes && dead_bytes > 0;

        let should_compact = corruption_detected
            || dead_ratio_exceeded
            || max_records_exceeded
            || max_bytes_exceeded;

        let (final_records, auto_compacted_on_open) = if should_compact {
            let compacted = if max_records_exceeded {
                // Trim oldest non-bookmark records while ALWAYS preserving every live bookmark.
                let bookmark_count = live_records.iter().filter(|r| r.is_bookmark()).count();
                let non_bookmark_budget = policy.max_records.saturating_sub(bookmark_count);
                let total_non_bookmarks = live_records.len().saturating_sub(bookmark_count);
                let mut skip_non_bookmarks =
                    total_non_bookmarks.saturating_sub(non_bookmark_budget);
                let mut kept = Vec::with_capacity(live_records.len().min(policy.max_records.max(bookmark_count)));
                for rec in live_records {
                    if rec.is_bookmark() {
                        kept.push(rec);
                    } else if skip_non_bookmarks > 0 {
                        skip_non_bookmarks -= 1;
                    } else {
                        kept.push(rec);
                    }
                }
                kept
            } else {
                live_records
            };
            storage.rewrite(&compacted)?;
            (compacted, true)
        } else {
            let _ = has_tombstones;
            (records, false)
        };

        let mut index = InvertedIndexFts::new();
        for rec in final_records {
            index.insert(rec);
        }

        Ok(Self {
            storage: Some(storage),
            index,
            dispatcher: SlashCommandDispatcher::new(),
            recovery_stats: Some(stats),
            auto_compacted_on_open,
        })
    }

    /// Returns `true` if opening this store triggered an automatic log compaction pass.
    pub const fn auto_compacted_on_open(&self) -> bool {
        self.auto_compacted_on_open
    }

    /// Returns the total number of `sync_data()` / `sync_all()` barriers issued by the backing
    /// storage handle (`0` for in-memory stores).
    pub fn storage_sync_count(&self) -> u64 {
        self.storage.as_ref().map_or(0, ChatLogStorage::sync_count)
    }

    /// Flushes any pending coalesced `sync_data()` write to disk (`Ok(false)` if clean or in-memory).
    pub fn flush_sync(&mut self) -> Result<bool, ChatError> {
        match self.storage.as_mut() {
            Some(storage) => storage.flush_sync(std::time::Instant::now()),
            None => Ok(false),
        }
    }

    /// Appends a new chat record to the persistent log (if open) and indexes it in memory.
    ///
    /// Returns the byte offset in the log file, or the record index for in-memory stores.
    pub fn append(&mut self, record: &ChatRecord) -> Result<u64, ChatError> {
        let pos = match self.storage.as_mut() {
            Some(storage) => storage.append(record)?,
            None => self.index.len() as u64,
        };
        self.index.insert(record.clone());
        Ok(pos)
    }

    /// Appends `record` only if `dedup` accepts it as a fresh (non-duplicate) message.
    ///
    /// Returns `Ok(Some(pos))` when persisted and indexed, or `Ok(None)` when dropped
    /// as a duplicate UDP retransmit.
    pub fn append_deduplicated(
        &mut self,
        record: &ChatRecord,
        dedup: &mut ChatDeduplicator,
    ) -> Result<Option<u64>, ChatError> {
        if !dedup.accept(record) {
            return Ok(None);
        }
        self.append(record).map(Some)
    }

    /// Returns all live persistent `/bookmark` records (`record_type = 3`, non-tombstoned,
    /// media-anchored) sorted chronologically by `(media_timestamp_ms, wall_timestamp_utc_ms)`.
    ///
    /// Recovered automatically on [`ChatStore::open`] from `syncplay_chat.bin` so seekbar
    /// timeline pins survive player restarts.
    pub fn bookmarks(&self) -> Vec<BookmarkEntry> {
        let mut entries: Vec<BookmarkEntry> = self
            .index
            .all_records()
            .iter()
            .filter(|rec| rec.is_bookmark() && rec.media_timestamp_ms != UNANCHORED_MEDIA_PTS)
            .map(|rec| BookmarkEntry {
                media_timestamp_ms: rec.media_timestamp_ms,
                wall_timestamp_utc_ms: rec.wall_timestamp_utc_ms,
                sender_id: rec.sender_id,
                sender_name: rec.sender_name.clone(),
                label: rec.bookmark_label(),
            })
            .collect();
        entries.sort_by_key(|b| (b.media_timestamp_ms, b.wall_timestamp_utc_ms));
        entries
    }

    /// Returns live persistent `/bookmark` records scoped to the specified `media_hash`.
    ///
    /// - When `media_hash` is non-zero, only bookmarks explicitly tagged with that exact
    ///   32-byte SHA-256 media hash are returned, preventing timeline pins from leaking across
    ///   different media files.
    /// - When `media_hash` is all zeros (`[0u8; 32]`), returns bookmarks tagged with `[0u8; 32]`
    ///   plus legacy un-hashed bookmarks (records without [`crate::FLAG_HAS_MEDIA_HASH`]).
    ///
    /// Entries are sorted chronologically by `(media_timestamp_ms, wall_timestamp_utc_ms)`.
    pub fn bookmarks_for_media(&self, media_hash: [u8; 32]) -> Vec<BookmarkEntry> {
        let mut entries: Vec<BookmarkEntry> = self
            .index
            .all_records()
            .iter()
            .filter(|rec| {
                if !rec.is_bookmark() || rec.media_timestamp_ms == UNANCHORED_MEDIA_PTS {
                    return false;
                }
                match rec.bookmark_media_hash() {
                    Some(h) => h == media_hash,
                    None => media_hash == [0u8; 32],
                }
            })
            .map(|rec| BookmarkEntry {
                media_timestamp_ms: rec.media_timestamp_ms,
                wall_timestamp_utc_ms: rec.wall_timestamp_utc_ms,
                sender_id: rec.sender_id,
                sender_name: rec.sender_name.clone(),
                label: rec.bookmark_label(),
            })
            .collect();
        entries.sort_by_key(|b| (b.media_timestamp_ms, b.wall_timestamp_utc_ms));
        entries
    }

    /// Clears chat records according to `mode` and compacts/rotates the backing log file
    /// via [`Self::compact`], reclaiming space on disk and rebuilding the inverted FTS index.
    pub fn clear_and_compact(&mut self, mode: ClearMode) -> Result<ClearReport, ChatError> {
        let before_count = self.index.len();
        let mut marked = InvertedIndexFts::new();
        for rec in self.index.all_records() {
            let mut copy = rec.clone();
            let keep = match mode {
                ClearMode::PreserveBookmarks => copy.is_bookmark(),
                ClearMode::All => false,
            };
            if !keep {
                copy.flags |= FLAG_TOMBSTONE;
            }
            marked.insert(copy);
        }
        self.index = marked;
        let retained_records = self.compact()?;
        Ok(ClearReport {
            removed_records: before_count.saturating_sub(retained_records),
            retained_records,
        })
    }

    /// Parses a `/clear` (or `/cls`) slash command and executes log rotation/compaction
    /// via [`Self::clear_and_compact`].
    pub fn apply_clear_command(&mut self, input: &str) -> Result<ClearReport, ChatError> {
        let mode = match parse_clear_mode(input) {
            Some(res) => res?,
            None => {
                return Err(ChatError::InvalidCommand(format!(
                    "expected /clear command, got: {}",
                    input
                )))
            }
        };
        self.clear_and_compact(mode)
    }

    /// Executes a multi-term Boolean AND search across the full-text inverted index.
    ///
    /// Each [`SearchResult::record_index`] reflects the true 0-based index in [`Self::records`].
    pub fn search(&self, query: &str) -> Vec<SearchResult> {
        let terms = tokenize_spec(query);
        self.index
            .search_with_indices(query)
            .into_iter()
            .map(|(idx, rec)| SearchResult {
                record_index: idx,
                record: rec.clone(),
                matched_terms: terms.clone(),
            })
            .collect()
    }

    /// Compacts the in-memory index and backing log file (if persistent), removing tombstoned
    /// records (`flags & 1 != 0`) and any corrupted/torn tail bytes on disk.
    ///
    /// Returns the number of live records retained after compaction.
    pub fn compact(&mut self) -> Result<usize, ChatError> {
        let live: Vec<ChatRecord> = self
            .index
            .all_records()
            .iter()
            .filter(|r| (r.flags & 1) == 0)
            .cloned()
            .collect();

        if let Some(storage) = self.storage.as_mut() {
            storage.rewrite(&live)?;
        }

        let mut new_index = InvertedIndexFts::new();
        for rec in live {
            new_index.insert(rec);
        }
        let retained = new_index.len();
        self.index = new_index;
        Ok(retained)
    }

    /// Searches for records matching `query` and returns direct references.
    pub fn search_records(&self, query: &str) -> Vec<&ChatRecord> {
        self.index.search(query)
    }

    /// Queries all records anchored within `[media_ts - window_ms, media_ts + window_ms]`.
    pub fn query_timeline_window(&self, media_ts: u64, window_ms: u64) -> Vec<ChatRecord> {
        self.index
            .query_timeline_window(media_ts, window_ms, window_ms)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Queries records anchored within asymmetric window `[current_pts - past_ms, current_pts + future_ms]`.
    pub fn query_timeline_range(
        &self,
        current_pts: u64,
        past_ms: u64,
        future_ms: u64,
    ) -> Vec<ChatRecord> {
        self.index
            .query_timeline_window(current_pts, past_ms, future_ms)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Dispatches a raw slash-command string through the internal dispatcher.
    pub fn dispatch_command(
        &mut self,
        input: &str,
        current_pts_ms: Option<u64>,
    ) -> Result<DispatchAction, ChatError> {
        self.dispatcher.dispatch(input, current_pts_ms)
    }

    /// Exports stored messages in JSON format.
    pub fn export_history_json(&self) -> String {
        export_history_json(self.records())
    }

    /// Exports stored messages in Markdown transcript format.
    pub fn export_transcript_markdown(&self) -> String {
        export_transcript_markdown(self.records())
    }

    /// Exports stored messages directly to `path` in the requested [`ExportFormat`]
    /// (`Markdown` or `Json`), returning the number of bytes written.
    pub fn export_to_path(&self, path: &Path, format: ExportFormat) -> Result<usize, ChatError> {
        let content = match format {
            ExportFormat::Markdown => self.export_transcript_markdown(),
            ExportFormat::Json => self.export_history_json(),
        };
        std::fs::write(path, content.as_bytes()).map_err(|e| ChatError::Io(e.to_string()))?;
        Ok(content.len())
    }

    /// Returns a slice of all stored records.
    pub fn records(&self) -> &[ChatRecord] {
        self.index.all_records()
    }

    /// Returns the total number of records stored.
    pub fn record_count(&self) -> usize {
        self.index.len()
    }

    /// Returns a reference to the internal slash-command dispatcher.
    pub fn dispatcher(&self) -> &SlashCommandDispatcher {
        &self.dispatcher
    }

    /// Returns a mutable reference to the internal slash-command dispatcher.
    pub fn dispatcher_mut(&mut self) -> &mut SlashCommandDispatcher {
        &mut self.dispatcher
    }

    /// Returns recovery statistics if the store was opened from a file.
    pub fn recovery_stats(&self) -> Option<RecoveryStats> {
        self.recovery_stats
    }

    /// Returns a reference to the underlying inverted index.
    pub fn index(&self) -> &InvertedIndexFts {
        &self.index
    }
}

impl ChatStoreTrait for ChatStore {
    fn append(&mut self, record: &ChatRecord) -> Result<u64, ChatError> {
        ChatStore::append(self, record)
    }

    fn search(&self, query: &str) -> Vec<SearchResult> {
        ChatStore::search(self, query)
    }

    fn query_timeline_window(&self, media_ts: u64, window_ms: u64) -> Vec<ChatRecord> {
        ChatStore::query_timeline_window(self, media_ts, window_ms)
    }

    fn export_history_json(&self) -> String {
        ChatStore::export_history_json(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_memory_chat_store() {
        let mut store = ChatStore::new_in_memory();
        let sid = [7u8; 16];

        let r1 = ChatRecord::new_text(1000, 10000, sid, "User1".into(), "Intro Scene #cool");
        let r2 = ChatRecord::new_text(1010, 20000, sid, "User2".into(), "Awesome Guitar Solo #cool");

        store.append(&r1).unwrap();
        store.append(&r2).unwrap();

        assert_eq!(store.record_count(), 2);

        // Search
        let results = store.search("#cool");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].record.sender_name, "User1");

        let results_guitar = store.search("guitar");
        assert_eq!(results_guitar.len(), 1);
        assert_eq!(results_guitar[0].record.sender_name, "User2");

        // Timeline window: around 10000 with 2000 window -> [8000, 12000]
        let window = store.query_timeline_window(10000, 2000);
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].sender_name, "User1");

        // Slash command
        let action = store.dispatch_command("/seek 15:00", None).unwrap();
        assert_eq!(action, DispatchAction::Seek { target_pts_ms: 900000 });

        // Export
        let md = store.export_transcript_markdown();
        assert!(md.contains("User1"));
        assert!(md.contains("User2"));

        let json = store.export_history_json();
        assert!(json.contains("User1"));
        assert!(json.contains("User2"));
    }

    #[test]
    fn test_search_true_record_index_sender_name_cjk_and_compact() {
        let mut store = ChatStore::new_in_memory();
        let sid = [9u8; 16];

        // Record 0: filler
        store
            .append(&ChatRecord::new_text(1000, 1000, sid, "Alice".into(), "hello world"))
            .unwrap();
        // Record 1: tombstoned record
        let mut deleted = ChatRecord::new_text(1001, 2000, sid, "Bob".into(), "secret target");
        deleted.flags = 1;
        store.append(&deleted).unwrap();
        // Record 2: target with Japanese Hiragana/Katakana + Hangul
        store
            .append(&ChatRecord::new_text(
                1002,
                3000,
                sid,
                "Sakura".into(),
                "アニメ こんにちは 안녕하세요",
            ))
            .unwrap();

        // Search via ChatStoreTrait returns true record_index == 2 (not 0)
        let trait_store: &dyn ChatStoreTrait = &store;
        let res_sender = trait_store.search("sakura");
        assert_eq!(res_sender.len(), 1);
        assert_eq!(res_sender[0].record_index, 2);

        let res_kana = trait_store.search("アニメ");
        assert_eq!(res_kana.len(), 1);
        assert_eq!(res_kana[0].record_index, 2);

        let res_hangul = trait_store.search("안녕");
        assert_eq!(res_hangul.len(), 1);
        assert_eq!(res_hangul[0].record_index, 2);

        // Compact removes the tombstoned record -> 2 live records remain
        let retained = store.compact().unwrap();
        assert_eq!(retained, 2);
        assert_eq!(store.record_count(), 2);
        assert_eq!(store.search("sakura")[0].record_index, 1);
    }

    #[test]
    fn test_export_to_path_markdown_and_json() {
        let mut store = ChatStore::new_in_memory();
        let sid = [3u8; 16];
        store
            .append(&ChatRecord::new_text(1000, 12_000, sid, "Alice".into(), "Great scene!"))
            .unwrap();

        let dir = std::env::temp_dir().join(format!(
            "syncverse_chat_export_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let md_path = dir.join("transcript.md");
        let json_path = dir.join("transcript.json");

        let md_bytes = store.export_to_path(&md_path, ExportFormat::Markdown).unwrap();
        assert!(md_bytes > 0);
        let md_content = std::fs::read_to_string(&md_path).unwrap();
        assert!(md_content.contains("Alice"));
        assert!(md_content.contains("Great scene!"));

        let json_bytes = store.export_to_path(&json_path, ExportFormat::Json).unwrap();
        assert!(json_bytes > 0);
        let json_content = std::fs::read_to_string(&json_path).unwrap();
        assert!(json_content.contains("\"sender_name\": \"Alice\""));
        assert!(json_content.contains("Great scene!"));

        let _ = std::fs::remove_file(&md_path);
        let _ = std::fs::remove_file(&json_path);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn test_bookmarks_for_media_scoping_and_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_chat_media_bm_test_{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("syncplay_chat.bin");
        let _ = std::fs::remove_file(&log_path);

        let hash_a = [0x11u8; 32];
        let hash_b = [0x22u8; 32];
        let sid = [5u8; 16];

        {
            let mut store = ChatStore::open(&log_path).unwrap();
            store
                .append(&ChatRecord::new_bookmark(
                    100,
                    5_000,
                    sid,
                    "Legacy".into(),
                    Some("Unscoped"),
                ))
                .unwrap();
            store
                .append(&ChatRecord::new_bookmark_for_media(
                    200,
                    15_000,
                    sid,
                    "Alice".into(),
                    Some("Movie A Act 1"),
                    hash_a,
                ))
                .unwrap();
            store
                .append(&ChatRecord::new_bookmark_for_media(
                    300,
                    10_000,
                    sid,
                    "Bob".into(),
                    Some("Movie A Cold Open"),
                    hash_a,
                ))
                .unwrap();
            store
                .append(&ChatRecord::new_bookmark_for_media(
                    400,
                    25_000,
                    sid,
                    "Carol".into(),
                    Some("Movie B Climax"),
                    hash_b,
                ))
                .unwrap();
        }

        // Reopen from disk to prove syncplay_chat.bin persistence + backward compatibility.
        let store = ChatStore::open(&log_path).unwrap();
        assert_eq!(store.bookmarks().len(), 4);

        let bm_a = store.bookmarks_for_media(hash_a);
        assert_eq!(bm_a.len(), 2);
        assert_eq!(bm_a[0].media_timestamp_ms, 10_000);
        assert_eq!(bm_a[0].label.as_deref(), Some("Movie A Cold Open"));
        assert_eq!(bm_a[1].media_timestamp_ms, 15_000);
        assert_eq!(bm_a[1].label.as_deref(), Some("Movie A Act 1"));

        let bm_b = store.bookmarks_for_media(hash_b);
        assert_eq!(bm_b.len(), 1);
        assert_eq!(bm_b[0].label.as_deref(), Some("Movie B Climax"));

        let bm_zero = store.bookmarks_for_media([0u8; 32]);
        assert_eq!(bm_zero.len(), 1);
        assert_eq!(bm_zero[0].label.as_deref(), Some("Unscoped"));

        let _ = std::fs::remove_file(&log_path);
        let _ = std::fs::remove_dir(&dir);
    }
}
