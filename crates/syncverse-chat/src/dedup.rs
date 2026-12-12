//! Bounded UDP chat message deduplicator for dropping duplicate retransmits.
//!
//! Watch-party chat messages travel over unreliable UDP and may be retransmitted or
//! echoed across network blips and host migrations. [`ChatDeduplicator`] maintains a
//! fixed-capacity FIFO ring paired with an $O(1)$ hash set keyed by
//! `(sender_id, wall_ts_ms, content_hash)` so duplicate deliveries are dropped cleanly
//! in bounded memory.

use std::collections::{HashSet, VecDeque};

use crate::record::ChatRecord;

/// Default bounded capacity of [`ChatDeduplicator`] (512 recent chat messages).
pub const DEFAULT_DEDUP_CAPACITY: usize = 512;

/// FNV-1a 64-bit offset basis.
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// Computes a deterministic 64-bit FNV-1a content hash over raw payload bytes.
#[inline]
pub fn content_hash_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

/// Computes a deterministic 64-bit content hash for a [`ChatRecord`] combining
/// its `record_type` and `payload` bytes.
#[inline]
pub fn record_content_hash(record: &ChatRecord) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS;
    hash ^= record.record_type as u64;
    hash = hash.wrapping_mul(FNV1A_PRIME);
    for &b in &record.payload {
        hash ^= b as u64;
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

/// Deduplication key identifying a chat message across UDP retransmits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChatDedupKey {
    /// 16-byte sender UUID.
    pub sender_id: [u8; 16],
    /// Sender wall-clock timestamp in milliseconds.
    pub wall_ts_ms: u64,
    /// Deterministic 64-bit hash of the record type and payload bytes.
    pub content_hash: u64,
}

impl ChatDedupKey {
    /// Constructs a [`ChatDedupKey`] directly from tuple components.
    #[inline]
    pub const fn new(sender_id: [u8; 16], wall_ts_ms: u64, content_hash: u64) -> Self {
        Self {
            sender_id,
            wall_ts_ms,
            content_hash,
        }
    }

    /// Derives the [`ChatDedupKey`] for a [`ChatRecord`].
    #[inline]
    pub fn from_record(record: &ChatRecord) -> Self {
        Self {
            sender_id: record.sender_id,
            wall_ts_ms: record.wall_timestamp_utc_ms,
            content_hash: record_content_hash(record),
        }
    }
}

/// Bounded FIFO ring + set deduplicator dropping duplicate UDP chat retransmits.
///
/// Lookup, insertion, and oldest-entry eviction are all $O(1)$ amortized, and memory
/// usage is strictly capped at `capacity` keys (default [`DEFAULT_DEDUP_CAPACITY`] = 512).
#[derive(Debug, Clone)]
pub struct ChatDeduplicator {
    capacity: usize,
    ring: VecDeque<ChatDedupKey>,
    seen: HashSet<ChatDedupKey>,
}

impl Default for ChatDeduplicator {
    fn default() -> Self {
        Self::new(DEFAULT_DEDUP_CAPACITY)
    }
}

impl ChatDeduplicator {
    /// Creates a new [`ChatDeduplicator`] with the given maximum ring capacity (minimum 1).
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            ring: VecDeque::with_capacity(cap),
            seen: HashSet::with_capacity(cap),
        }
    }

    /// Returns the configured maximum number of tracked keys.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of currently tracked keys.
    #[inline]
    pub fn len(&self) -> usize {
        self.ring.len()
    }

    /// Returns `true` if no keys are currently tracked.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ring.is_empty()
    }

    /// Clears all tracked deduplication keys.
    pub fn clear(&mut self) {
        self.ring.clear();
        self.seen.clear();
    }

    /// Checks whether `record` has already been seen without mutating state.
    #[inline]
    pub fn is_duplicate(&self, record: &ChatRecord) -> bool {
        let key = ChatDedupKey::from_record(record);
        self.seen.contains(&key)
    }

    /// Evaluates a [`ChatRecord`]: returns `true` if the message is **new** (and records
    /// its key, evicting the oldest entry if full), or `false` if it is a **duplicate**
    /// that should be dropped.
    pub fn accept(&mut self, record: &ChatRecord) -> bool {
        let key = ChatDedupKey::from_record(record);
        self.accept_key(key.sender_id, key.wall_ts_ms, key.content_hash)
    }

    /// Evaluates raw `(sender_id, wall_ts_ms, content)` fields: returns `true` if fresh,
    /// `false` if duplicate.
    pub fn accept_raw(&mut self, sender_id: [u8; 16], wall_ts_ms: u64, content: &[u8]) -> bool {
        self.accept_key(sender_id, wall_ts_ms, content_hash_64(content))
    }

    /// Evaluates an explicit `(sender_id, wall_ts_ms, content_hash)` tuple: returns `true`
    /// if fresh (inserted into the bounded ring), or `false` if already present (duplicate).
    pub fn accept_key(
        &mut self,
        sender_id: [u8; 16],
        wall_ts_ms: u64,
        content_hash: u64,
    ) -> bool {
        let key = ChatDedupKey::new(sender_id, wall_ts_ms, content_hash);
        if self.seen.contains(&key) {
            return false;
        }
        if self.ring.len() >= self.capacity {
            if let Some(evicted) = self.ring.pop_front() {
                self.seen.remove(&evicted);
            }
        }
        self.ring.push_back(key);
        self.seen.insert(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deduplicator_drops_exact_retransmits_and_allows_distinct_messages() {
        let mut dedup = ChatDeduplicator::default();
        assert_eq!(dedup.capacity(), 512);
        assert!(dedup.is_empty());

        let alice = [1u8; 16];
        let bob = [2u8; 16];

        let msg1 = ChatRecord::new_text(10_000, 5_000, alice, "Alice".into(), "Hello!");
        assert!(dedup.accept(&msg1));
        assert!(dedup.is_duplicate(&msg1));
        // Exact duplicate UDP retransmit is dropped
        assert!(!dedup.accept(&msg1));

        // Same text at different wall timestamp is NOT a duplicate
        let msg2 = ChatRecord::new_text(10_001, 5_001, alice, "Alice".into(), "Hello!");
        assert!(dedup.accept(&msg2));

        // Same text and timestamp from different sender is NOT a duplicate
        let msg3 = ChatRecord::new_text(10_000, 5_000, bob, "Bob".into(), "Hello!");
        assert!(dedup.accept(&msg3));

        // Different content at same wall timestamp from same sender is NOT a duplicate
        let msg4 = ChatRecord::new_text(10_000, 5_000, alice, "Alice".into(), "World!");
        assert!(dedup.accept(&msg4));

        // Bookmark with same label/timestamp as text message has distinct record_type -> NOT duplicate
        let bm = ChatRecord::new_bookmark(10_000, 5_000, alice, "Alice".into(), Some("Hello!"));
        assert!(dedup.accept(&bm));
        assert!(!dedup.accept(&bm));

        assert_eq!(dedup.len(), 5);
    }

    #[test]
    fn test_deduplicator_bounded_ring_fifo_eviction() {
        let mut dedup = ChatDeduplicator::new(4);
        let sender = [9u8; 16];

        for i in 0..4u64 {
            let rec = ChatRecord::new_text(1000 + i, i * 100, sender, "A".into(), &format!("m{}", i));
            assert!(dedup.accept(&rec));
        }
        assert_eq!(dedup.len(), 4);

        // Insert 5th message -> evicts 0th message
        let rec4 = ChatRecord::new_text(1004, 400, sender, "A".into(), "m4");
        assert!(dedup.accept(&rec4));
        assert_eq!(dedup.len(), 4);

        // Message 1..4 are still tracked as duplicates
        let rec1 = ChatRecord::new_text(1001, 100, sender, "A".into(), "m1");
        assert!(!dedup.accept(&rec1));

        // Message 0 was evicted and is now accepted again
        let rec0 = ChatRecord::new_text(1000, 0, sender, "A".into(), "m0");
        assert!(dedup.accept(&rec0));
        assert_eq!(dedup.len(), 4);
    }
}
