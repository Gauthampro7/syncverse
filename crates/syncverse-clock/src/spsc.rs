//! Lock-free Single-Producer Single-Consumer (SPSC) circular ring buffer.
//!
//! Features:
//! - Power-of-two capacity for fast bitwise masking.
//! - Independent 128-byte cache-line alignment for head and tail to eliminate false sharing.
//! - Monotonic wrapping atomic counter arithmetic without mutexes or locks.
//! - Acquire-Release memory ordering semantics (no SeqCst).

use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use crate::error::BufferFullError;

/// Wrapper aligning an inner type to a 128-byte boundary to prevent false sharing.
#[repr(align(128))]
pub struct CacheAligned<T>(pub T);

/// Cache-line isolated producer state (head index + exclusivity flag).
struct ProducerState {
    head: AtomicUsize,
    active: AtomicBool,
}

/// Cache-line isolated consumer state (tail index + exclusivity flag).
struct ConsumerState {
    tail: AtomicUsize,
    active: AtomicBool,
}

/// RAII atomic exclusivity guard ensuring single-producer or single-consumer access
/// on direct `&self` operations without blocking.
struct ExclusivityGuard<'a>(&'a AtomicBool);

impl<'a> ExclusivityGuard<'a> {
    #[inline]
    fn try_acquire(flag: &'a AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for ExclusivityGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Lock-free Single-Producer Single-Consumer (SPSC) ring buffer.
///
/// Enforces single-producer and single-consumer exclusivity at runtime via cache-line
/// aligned atomic flags, and also supports zero-overhead split handles via [`Self::split`].
pub struct SpscRingBuffer<T, const CAPACITY: usize> {
    producer: CacheAligned<ProducerState>,
    consumer: CacheAligned<ConsumerState>,
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
}

/// Exclusive producer handle returned by [`SpscRingBuffer::split`].
///
/// Holds producer exclusivity for its lifetime, eliminating per-call atomic exclusivity
/// checks on the hot push path. Releases exclusivity automatically on drop.
pub struct SpscProducer<'a, T, const CAPACITY: usize> {
    ring: &'a SpscRingBuffer<T, CAPACITY>,
}

/// Exclusive consumer handle returned by [`SpscRingBuffer::split`].
///
/// Holds consumer exclusivity for its lifetime, eliminating per-call atomic exclusivity
/// checks on the hot pop path. Releases exclusivity automatically on drop.
pub struct SpscConsumer<'a, T, const CAPACITY: usize> {
    ring: &'a SpscRingBuffer<T, CAPACITY>,
}

impl<T, const CAPACITY: usize> Drop for SpscProducer<'_, T, CAPACITY> {
    fn drop(&mut self) {
        self.ring.producer.0.active.store(false, Ordering::Release);
    }
}

impl<T, const CAPACITY: usize> Drop for SpscConsumer<'_, T, CAPACITY> {
    fn drop(&mut self) {
        self.ring.consumer.0.active.store(false, Ordering::Release);
    }
}

impl<T, const CAPACITY: usize> SpscProducer<'_, T, CAPACITY> {
    /// Attempts to push an item into the ring buffer without blocking.
    ///
    /// Returns `Err(BufferFullError)` if the buffer is full.
    #[inline]
    pub fn try_push(&mut self, item: T) -> Result<(), BufferFullError<T>> {
        // SAFETY: `SpscProducer` holds exclusive producer ownership (`producer.active == true`)
        // and `&mut self` prevents concurrent calls on this handle.
        self.ring.try_push_exclusive(item)
    }

    /// Returns the capacity of the ring buffer.
    #[inline]
    pub const fn capacity(&self) -> usize {
        CAPACITY
    }

    /// Returns the current number of occupied items as observed by the producer.
    #[inline]
    pub fn len(&self) -> usize {
        self.ring.len_producer()
    }

    /// Returns `true` if the buffer currently appears empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T: Copy, const CAPACITY: usize> SpscProducer<'_, T, CAPACITY> {
    /// Pushes as many items as fit from `src` into the ring buffer in a single batch.
    #[inline]
    pub fn push_slice(&mut self, src: &[T]) -> usize {
        // SAFETY: `SpscProducer` holds exclusive producer ownership (`producer.active == true`)
        // and `&mut self` prevents concurrent calls on this handle.
        self.ring.push_slice_exclusive(src)
    }
}

impl<T, const CAPACITY: usize> SpscConsumer<'_, T, CAPACITY> {
    /// Attempts to pop an item from the ring buffer without blocking.
    ///
    /// Returns `None` if the buffer is empty.
    #[inline]
    pub fn try_pop(&mut self) -> Option<T> {
        // SAFETY: `SpscConsumer` holds exclusive consumer ownership (`consumer.active == true`)
        // and `&mut self` prevents concurrent calls on this handle.
        self.ring.try_pop_exclusive()
    }

    /// Returns the capacity of the ring buffer.
    #[inline]
    pub const fn capacity(&self) -> usize {
        CAPACITY
    }

    /// Returns the current number of occupied items as observed by the consumer.
    #[inline]
    pub fn len(&self) -> usize {
        self.ring.len_consumer()
    }

    /// Returns `true` if the buffer currently appears empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T: Copy, const CAPACITY: usize> SpscConsumer<'_, T, CAPACITY> {
    /// Pops as many available items as fit into `dst` from the ring buffer in a single batch.
    #[inline]
    pub fn pop_slice(&mut self, dst: &mut [T]) -> usize {
        // SAFETY: `SpscConsumer` holds exclusive consumer ownership (`consumer.active == true`)
        // and `&mut self` prevents concurrent calls on this handle.
        self.ring.pop_slice_exclusive(dst)
    }
}

// SAFETY: SpscRingBuffer manages synchronized ownership transfer of `T: Send` items between threads.
unsafe impl<T: Send, const CAPACITY: usize> Send for SpscRingBuffer<T, CAPACITY> {}
// SAFETY: Head, tail, and exclusivity flags are atomic; slot access is strictly serialized by
// `producer.active` / `consumer.active` so concurrent multi-producer or multi-consumer data races
// are impossible even through `&self`.
unsafe impl<T: Send, const CAPACITY: usize> Sync for SpscRingBuffer<T, CAPACITY> {}

impl<T, const CAPACITY: usize> SpscRingBuffer<T, CAPACITY> {
    /// Constructs a new `SpscRingBuffer`.
    ///
    /// # Panics
    /// Panics if `CAPACITY` is zero or not a power of two.
    pub fn new() -> Self {
        assert!(
            CAPACITY > 0 && CAPACITY.is_power_of_two(),
            "CAPACITY must be a power of two"
        );

        let mut slots_vec = Vec::with_capacity(CAPACITY);
        for _ in 0..CAPACITY {
            slots_vec.push(UnsafeCell::new(MaybeUninit::uninit()));
        }

        Self {
            producer: CacheAligned(ProducerState {
                head: AtomicUsize::new(0),
                active: AtomicBool::new(false),
            }),
            consumer: CacheAligned(ConsumerState {
                tail: AtomicUsize::new(0),
                active: AtomicBool::new(false),
            }),
            slots: slots_vec.into_boxed_slice(),
        }
    }

    /// Splits this ring buffer into a pair of exclusive `(SpscProducer, SpscConsumer)` handles.
    ///
    /// Returns `None` if either the producer or consumer side is currently active (already split
    /// or mid-operation). Dropping both handles releases exclusivity so `split` or direct `&self`
    /// methods may be used again.
    pub fn split(&self) -> Option<(SpscProducer<'_, T, CAPACITY>, SpscConsumer<'_, T, CAPACITY>)> {
        if self
            .producer
            .0
            .active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        if self
            .consumer
            .0
            .active
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            self.producer.0.active.store(false, Ordering::Release);
            return None;
        }
        Some((SpscProducer { ring: self }, SpscConsumer { ring: self }))
    }

    /// Internal exclusive push. Caller MUST hold `producer.active == true`.
    #[inline]
    fn try_push_exclusive(&self, item: T) -> Result<(), BufferFullError<T>> {
        let head = self.producer.0.head.load(Ordering::Relaxed);
        let tail = self.consumer.0.tail.load(Ordering::Acquire);

        // Buffer full check: head.wrapping_sub(tail) == CAPACITY
        if head.wrapping_sub(tail) == CAPACITY {
            return Err(BufferFullError::new(item));
        }

        let slot_idx = head & (CAPACITY - 1);

        // SAFETY: Caller holds exclusive producer access (`producer.active == true`), so no
        // other producer can concurrently access `slot_idx`. The consumer cannot read this slot
        // until `head` is published via `store(Release)`.
        unsafe {
            let slot_ptr = self.slots[slot_idx].get();
            (*slot_ptr).write(item);
        }

        // Publish written slot to consumer
        self.producer
            .0
            .head
            .store(head.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Internal exclusive pop. Caller MUST hold `consumer.active == true`.
    #[inline]
    fn try_pop_exclusive(&self) -> Option<T> {
        let tail = self.consumer.0.tail.load(Ordering::Relaxed);
        let head = self.producer.0.head.load(Ordering::Acquire);

        // Buffer empty check: head == tail
        if head == tail {
            return None;
        }

        let slot_idx = tail & (CAPACITY - 1);

        // SAFETY: Caller holds exclusive consumer access (`consumer.active == true`), so no
        // other consumer can concurrently read `slot_idx`. The producer cannot overwrite this
        // slot until `tail` is updated via `store(Release)`.
        let item = unsafe {
            let slot_ptr = self.slots[slot_idx].get();
            (*slot_ptr).assume_init_read()
        };

        // Publish freed slot to producer
        self.consumer
            .0
            .tail
            .store(tail.wrapping_add(1), Ordering::Release);
        Some(item)
    }

    /// Attempts to push an item into the ring buffer.
    ///
    /// Returns `Err(BufferFullError)` if the buffer is full or if another producer is
    /// concurrently active, without blocking.
    pub fn try_push(&self, item: T) -> Result<(), BufferFullError<T>> {
        let Some(_guard) = ExclusivityGuard::try_acquire(&self.producer.0.active) else {
            return Err(BufferFullError::new(item));
        };
        self.try_push_exclusive(item)
    }

    /// Attempts to pop an item from the ring buffer.
    ///
    /// Returns `None` if the buffer is empty or if another consumer is concurrently active,
    /// without blocking.
    pub fn try_pop(&self) -> Option<T> {
        let _guard = ExclusivityGuard::try_acquire(&self.consumer.0.active)?;
        self.try_pop_exclusive()
    }

    /// Returns the capacity of the buffer.
    #[inline]
    pub const fn capacity(&self) -> usize {
        CAPACITY
    }

    /// Returns the current number of occupied items using `Ordering::Acquire` on both indices.
    ///
    /// Safe to invoke from either the producer or consumer thread without inverted memory ordering.
    pub fn len(&self) -> usize {
        let head = self.producer.0.head.load(Ordering::Acquire);
        let tail = self.consumer.0.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail)
    }

    /// Returns the current number of occupied items as observed by the producer thread.
    ///
    /// Loads `head` with `Ordering::Relaxed` (owned by producer) and `tail` with `Ordering::Acquire`.
    #[inline]
    pub fn len_producer(&self) -> usize {
        let head = self.producer.0.head.load(Ordering::Relaxed);
        let tail = self.consumer.0.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail)
    }

    /// Returns the current number of occupied items as observed by the consumer thread.
    ///
    /// Loads `tail` with `Ordering::Relaxed` (owned by consumer) and `head` with `Ordering::Acquire`.
    #[inline]
    pub fn len_consumer(&self) -> usize {
        let tail = self.consumer.0.tail.load(Ordering::Relaxed);
        let head = self.producer.0.head.load(Ordering::Acquire);
        head.wrapping_sub(tail)
    }

    /// Returns true if the buffer contains zero items.
    pub fn is_empty(&self) -> bool {
        self.producer.0.head.load(Ordering::Acquire) == self.consumer.0.tail.load(Ordering::Acquire)
    }

    /// Returns memory offset difference between head and tail to verify 128-byte cache-line separation.
    pub fn cache_line_distance(&self) -> usize {
        let head_addr = &self.producer as *const _ as usize;
        let tail_addr = &self.consumer as *const _ as usize;
        head_addr.abs_diff(tail_addr)
    }
}

impl<T: Copy, const CAPACITY: usize> SpscRingBuffer<T, CAPACITY> {
    /// Internal exclusive batch push. Caller MUST hold `producer.active == true`.
    #[inline]
    fn push_slice_exclusive(&self, src: &[T]) -> usize {
        if src.is_empty() {
            return 0;
        }

        let head = self.producer.0.head.load(Ordering::Relaxed);
        let tail = self.consumer.0.tail.load(Ordering::Acquire);
        let occupied = head.wrapping_sub(tail);
        let free = CAPACITY.saturating_sub(occupied);
        let count = src.len().min(free);
        if count == 0 {
            return 0;
        }

        let start_idx = head & (CAPACITY - 1);
        let first_len = count.min(CAPACITY - start_idx);
        let second_len = count - first_len;

        // SAFETY:
        // - Caller holds exclusive producer access (`producer.active == true`), so only this
        //   producer writes to `[head, head + count)`.
        // - `occupied + count <= CAPACITY`, so written slots are disjoint from consumer's live `[tail, head)`.
        // - `UnsafeCell<MaybeUninit<T>>` is `#[repr(transparent)]` over `T`, so `[UnsafeCell<MaybeUninit<T>>]`
        //   has identical size, alignment, and stride to `[T]`.
        // - `UnsafeCell::raw_get` preserves full slice provenance without forming aliasing references.
        // - `start_idx + first_len <= CAPACITY` and `second_len <= start_idx`, so both ranges are
        //   in-bounds and non-overlapping with `src`.
        // - Consumer cannot observe these slots until `head` is published via `Ordering::Release`.
        unsafe {
            let base = self.slots.as_ptr();
            let first_dst = UnsafeCell::raw_get(base.add(start_idx)).cast::<T>();
            std::ptr::copy_nonoverlapping(src.as_ptr(), first_dst, first_len);
            if second_len > 0 {
                let second_dst = UnsafeCell::raw_get(base).cast::<T>();
                std::ptr::copy_nonoverlapping(src.as_ptr().add(first_len), second_dst, second_len);
            }
        }

        self.producer
            .0
            .head
            .store(head.wrapping_add(count), Ordering::Release);
        count
    }

    /// Internal exclusive batch pop. Caller MUST hold `consumer.active == true`.
    #[inline]
    fn pop_slice_exclusive(&self, dst: &mut [T]) -> usize {
        if dst.is_empty() {
            return 0;
        }

        let tail = self.consumer.0.tail.load(Ordering::Relaxed);
        let head = self.producer.0.head.load(Ordering::Acquire);
        let available = head.wrapping_sub(tail);
        let count = dst.len().min(available);
        if count == 0 {
            return 0;
        }

        let start_idx = tail & (CAPACITY - 1);
        let first_len = count.min(CAPACITY - start_idx);
        let second_len = count - first_len;

        // SAFETY:
        // - Caller holds exclusive consumer access (`consumer.active == true`), so only this
        //   consumer reads `[tail, tail + count)`.
        // - `head` was loaded with `Ordering::Acquire`, synchronizing with the producer's
        //   `Ordering::Release` store, so all `count` slots are initialized.
        // - `UnsafeCell<MaybeUninit<T>>` is `#[repr(transparent)]` over `T`, and `UnsafeCell::raw_get`
        //   preserves full slice provenance without creating aliasing references.
        // - `start_idx + first_len <= CAPACITY` and `second_len <= start_idx`, so both ranges are
        //   in-bounds and non-overlapping with `dst`.
        // - `T: Copy`, so copying values out cannot cause double-drop; producer cannot overwrite
        //   freed slots until `tail` is published via `Ordering::Release`.
        unsafe {
            let base = self.slots.as_ptr();
            let first_src = UnsafeCell::raw_get(base.add(start_idx)).cast::<T>() as *const T;
            std::ptr::copy_nonoverlapping(first_src, dst.as_mut_ptr(), first_len);
            if second_len > 0 {
                let second_src = UnsafeCell::raw_get(base).cast::<T>() as *const T;
                std::ptr::copy_nonoverlapping(
                    second_src,
                    dst.as_mut_ptr().add(first_len),
                    second_len,
                );
            }
        }

        self.consumer
            .0
            .tail
            .store(tail.wrapping_add(count), Ordering::Release);
        count
    }

    /// Pushes as many items as fit from `src` into the ring buffer in a single batch.
    ///
    /// Performs at most two contiguous slice copies (for wrap-around) and publishes the
    /// updated producer index with a single `Ordering::Release` store.
    ///
    /// Returns the number of items actually pushed (`0..=src.len()`), or `0` if another
    /// producer is concurrently active.
    pub fn push_slice(&self, src: &[T]) -> usize {
        if src.is_empty() {
            return 0;
        }
        let Some(_guard) = ExclusivityGuard::try_acquire(&self.producer.0.active) else {
            return 0;
        };
        self.push_slice_exclusive(src)
    }

    /// Pops as many available items as fit into `dst` from the ring buffer in a single batch.
    ///
    /// Performs at most two contiguous slice copies (for wrap-around) and publishes the
    /// updated consumer index with a single `Ordering::Release` store.
    ///
    /// Returns the number of items actually popped (`0..=dst.len()`), or `0` if another
    /// consumer is concurrently active.
    pub fn pop_slice(&self, dst: &mut [T]) -> usize {
        if dst.is_empty() {
            return 0;
        }
        let Some(_guard) = ExclusivityGuard::try_acquire(&self.consumer.0.active) else {
            return 0;
        };
        self.pop_slice_exclusive(dst)
    }
}

impl<T, const CAPACITY: usize> Drop for SpscRingBuffer<T, CAPACITY> {
    fn drop(&mut self) {
        while self.try_pop().is_some() {}
    }
}

impl<T, const CAPACITY: usize> Default for SpscRingBuffer<T, CAPACITY> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spsc_capacity_and_fifo() {
        let buf = SpscRingBuffer::<i32, 64>::new();
        assert!(buf.is_empty());
        assert_eq!(buf.try_pop(), None);

        // Push 64 items
        for i in 0..64 {
            buf.try_push(i).unwrap();
        }
        assert_eq!(buf.len(), 64);

        // 65th push fails
        let err = buf.try_push(999);
        assert!(err.is_err());
        assert_eq!(err.unwrap_err().item, 999);

        // Pop all 64 items
        for i in 0..64 {
            assert_eq!(buf.try_pop(), Some(i));
        }
        assert!(buf.is_empty());
        assert_eq!(buf.try_pop(), None);
    }

    #[test]
    fn test_cache_line_alignment() {
        let buf = SpscRingBuffer::<usize, 128>::new();
        assert!(
            buf.cache_line_distance() >= 128,
            "Head and tail must be on separate 128-byte cache lines, distance is {}",
            buf.cache_line_distance()
        );
    }

    #[test]
    fn test_concurrent_spsc() {
        use std::sync::Arc;
        use std::thread;

        let buf = Arc::new(SpscRingBuffer::<usize, 128>::new());
        let buf_producer = Arc::clone(&buf);
        let total_items = 50_000usize;

        let producer = thread::spawn(move || {
            for i in 0..total_items {
                let mut val = i;
                loop {
                    match buf_producer.try_push(val) {
                        Ok(()) => break,
                        Err(e) => {
                            val = e.item;
                            std::hint::spin_loop();
                        }
                    }
                }
            }
        });

        let consumer = thread::spawn(move || {
            let mut received = Vec::with_capacity(total_items);
            while received.len() < total_items {
                if let Some(item) = buf.try_pop() {
                    received.push(item);
                } else {
                    std::hint::spin_loop();
                }
            }
            received
        });

        producer.join().unwrap();
        let received = consumer.join().unwrap();
        assert_eq!(received.len(), total_items);
        for (idx, &item) in received.iter().enumerate() {
            assert_eq!(item, idx);
        }
    }

    #[test]
    fn test_push_pop_slice_wraparound_and_bounds() {
        let buf = SpscRingBuffer::<u32, 16>::new();
        assert_eq!(buf.len_producer(), 0);
        assert_eq!(buf.len_consumer(), 0);

        // Empty slice no-ops
        assert_eq!(buf.push_slice(&[]), 0);
        assert_eq!(buf.pop_slice(&mut []), 0);

        // Push 10, pop 6 -> head=10, tail=6
        let a: Vec<u32> = (0..10).collect();
        assert_eq!(buf.push_slice(&a), 10);
        assert_eq!(buf.len_producer(), 10);
        assert_eq!(buf.len_consumer(), 10);

        let mut out = [0u32; 6];
        assert_eq!(buf.pop_slice(&mut out), 6);
        assert_eq!(out, [0, 1, 2, 3, 4, 5]);
        assert_eq!(buf.len(), 4);

        // Push 15 items when only 12 fit -> wraps across slot 15 -> 0..5, returns 12
        let b: Vec<u32> = (10..25).collect();
        assert_eq!(buf.push_slice(&b), 12);
        assert_eq!(buf.len_producer(), 16);
        assert_eq!(buf.len_consumer(), 16);

        // Buffer full -> push_slice returns 0
        assert_eq!(buf.push_slice(&[999]), 0);

        // Pop all 16 across wrap boundary in one call
        let mut full = [0u32; 20];
        assert_eq!(buf.pop_slice(&mut full), 16);
        let expected: Vec<u32> = (6..22).collect();
        assert_eq!(&full[..16], expected.as_slice());
        assert!(buf.is_empty());
        assert_eq!(buf.pop_slice(&mut full), 0);
    }

    #[test]
    fn test_concurrent_batch_spsc() {
        use std::sync::Arc;
        use std::thread;

        let buf = Arc::new(SpscRingBuffer::<u32, 256>::new());
        let prod_buf = Arc::clone(&buf);
        let total = 200_000u32;

        let producer = thread::spawn(move || {
            let mut next = 0u32;
            let mut batch = [0u32; 37];
            while next < total {
                let n = ((total - next) as usize).min(batch.len());
                for (i, slot) in batch[..n].iter_mut().enumerate() {
                    *slot = next + i as u32;
                }
                let mut offset = 0;
                while offset < n {
                    let pushed = prod_buf.push_slice(&batch[offset..n]);
                    if pushed == 0 {
                        std::hint::spin_loop();
                    } else {
                        offset += pushed;
                    }
                }
                next += n as u32;
            }
        });

        let consumer = thread::spawn(move || {
            let mut expected = 0u32;
            let mut recv = [0u32; 53];
            while expected < total {
                let popped = buf.pop_slice(&mut recv);
                if popped == 0 {
                    std::hint::spin_loop();
                    continue;
                }
                for &val in &recv[..popped] {
                    assert_eq!(val, expected, "FIFO mismatch in batch SPSC");
                    expected += 1;
                }
            }
            expected
        });

        producer.join().unwrap();
        assert_eq!(consumer.join().unwrap(), total);
    }

    #[test]
    fn test_split_handles_exclusivity_and_reuse() {
        let buf = SpscRingBuffer::<u32, 16>::new();

        {
            let (mut prod, mut cons) = buf.split().expect("initial split must succeed");
            assert_eq!(prod.capacity(), 16);
            assert_eq!(cons.capacity(), 16);
            assert!(prod.is_empty());
            assert!(cons.is_empty());

            // Second split while handles are alive must fail.
            assert!(buf.split().is_none());

            // Direct &self calls must be rejected while split handles hold exclusivity.
            assert!(buf.try_push(99).is_err());
            assert_eq!(buf.push_slice(&[1, 2, 3]), 0);
            assert_eq!(buf.try_pop(), None);

            // Split handles operate with zero contention.
            prod.try_push(10).unwrap();
            assert_eq!(prod.push_slice(&[20, 30, 40]), 3);
            assert_eq!(prod.len(), 4);
            assert_eq!(cons.len(), 4);

            // Direct pop still rejected while consumer handle is alive.
            assert_eq!(buf.try_pop(), None);
            let mut tmp = [0u32; 4];
            assert_eq!(buf.pop_slice(&mut tmp), 0);

            assert_eq!(cons.try_pop(), Some(10));
            let mut out = [0u32; 3];
            assert_eq!(cons.pop_slice(&mut out), 3);
            assert_eq!(out, [20, 30, 40]);
            assert!(cons.is_empty());
        }

        // After dropping both handles, direct &self calls and re-splitting succeed.
        buf.try_push(77).unwrap();
        assert_eq!(buf.try_pop(), Some(77));
        let (mut prod2, mut cons2) = buf.split().expect("re-split after drop must succeed");
        prod2.try_push(88).unwrap();
        assert_eq!(cons2.try_pop(), Some(88));
    }

    #[test]
    fn test_concurrent_multi_producer_multi_consumer_exclusivity_soundness() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Arc, Barrier};
        use std::thread;

        let buf = Arc::new(SpscRingBuffer::<usize, 64>::new());
        let barrier = Arc::new(Barrier::new(4));
        let per_producer = 2_000usize;
        let total_expected = per_producer * 2;
        let total_popped = Arc::new(AtomicUsize::new(0));

        // Spawn 2 concurrent producers and 2 concurrent consumers sharing `&SpscRingBuffer`
        // to verify the RAII atomic exclusivity guard prevents data-race UB.
        let mut producers = Vec::new();
        for p in 0..2usize {
            let b = Arc::clone(&buf);
            let bar = Arc::clone(&barrier);
            producers.push(thread::spawn(move || {
                bar.wait();
                for i in 0..per_producer {
                    let mut val = (p << 24) | i;
                    loop {
                        match b.try_push(val) {
                            Ok(()) => break,
                            Err(e) => {
                                val = e.item;
                                std::hint::spin_loop();
                            }
                        }
                    }
                }
            }));
        }

        let mut consumers = Vec::new();
        for _ in 0..2usize {
            let b = Arc::clone(&buf);
            let bar = Arc::clone(&barrier);
            let popped = Arc::clone(&total_popped);
            consumers.push(thread::spawn(move || {
                bar.wait();
                let mut local = 0usize;
                while popped.load(Ordering::Acquire) < total_expected {
                    if let Some(val) = b.try_pop() {
                        let p = val >> 24;
                        let idx = val & 0x00ff_ffff;
                        assert!(p < 2 && idx < per_producer, "corrupted item: {val}");
                        local += 1;
                        popped.fetch_add(1, Ordering::AcqRel);
                    } else {
                        std::hint::spin_loop();
                    }
                }
                local
            }));
        }

        for h in producers {
            h.join().unwrap();
        }
        let sum: usize = consumers.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(sum, total_expected);
        assert!(buf.is_empty());
    }
}
