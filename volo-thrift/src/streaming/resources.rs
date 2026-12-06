//! Per-stream local resource observations. This accounts framework-owned buffers,
//! not arbitrary clones retained by application code.
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

// Independent process-wide budgets are written by different I/O tasks. Keep
// their atomics off the same cache line without changing quota accounting.
#[repr(align(128))]
pub(crate) struct SharedByteCounter(AtomicUsize);

impl SharedByteCounter {
    pub(crate) const fn new() -> Self {
        Self(AtomicUsize::new(0))
    }
}

impl std::ops::Deref for SharedByteCounter {
    type Target = AtomicUsize;

    fn deref(&self) -> &AtomicUsize {
        &self.0
    }
}

/// Reserve `bytes` on `counter` if the result stays within `limit`.
///
/// Returns the counter value observed at the failed attempt.
pub(crate) fn reserve_bytes(
    counter: &AtomicUsize,
    bytes: usize,
    limit: usize,
) -> Result<usize, usize> {
    let mut old = counter.load(Ordering::Relaxed);
    loop {
        let Some(next) = old.checked_add(bytes).filter(|n| *n <= limit) else {
            return Err(old);
        };
        match counter.compare_exchange_weak(old, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(value) => return Ok(value),
            Err(value) => old = value,
        }
    }
}

/// Budgets below this size keep exact per-reservation accounting: thread-local
/// chunks could otherwise strand a large fraction of a small limit.
pub(crate) const CHUNKED_LIMIT_FLOOR: usize = 1024 * 1024;
/// Largest quota one thread may hold between reservations.
const MAX_CHUNK: usize = 64 * 1024;
const MIN_CHUNK: usize = 1024;
/// Per-thread chunks are limited to `limit / CHUNK_BUDGET_DIVISOR`, so many
/// workers cannot strand a small shared budget between them.
const CHUNK_BUDGET_DIVISOR: usize = 64;

/// Thread-local cache in front of a process-wide byte budget.
///
/// Every DATA frame used to load and compare-exchange the shared counter, so
/// the counter's cache line bounced between all I/O workers. The cache moves
/// quota into thread-local storage in chunks and keeps the shared counter
/// untouched until the chunk runs out, preserving the invariant
/// `global = Σ cached quota + Σ in-flight reservations`: refills never exceed
/// the configured limit and releases return quota the cache cannot retain, so
/// the limit stays a hard upper bound. The per-thread cache is capped relative
/// to the limit and shrinks under pressure, and limits below
/// `CHUNKED_LIMIT_FLOOR` bypass it to keep exact accounting.
pub(crate) struct ChunkCache {
    counter: &'static SharedByteCounter,
    remaining: usize,
    limit: usize,
}

impl ChunkCache {
    pub(crate) const fn new(counter: &'static SharedByteCounter) -> Self {
        Self {
            counter,
            remaining: 0,
            limit: 0,
        }
    }

    /// Largest chunk this cache may hold for the current limit.
    fn max_chunk(&self) -> usize {
        (self.limit / CHUNK_BUDGET_DIVISOR).clamp(MIN_CHUNK, MAX_CHUNK)
    }

    pub(crate) fn reserve(&mut self, bytes: usize, limit: usize) -> Result<(), usize> {
        if limit < CHUNKED_LIMIT_FLOOR {
            self.flush();
            // Exact releases must go straight back to the shared counter.
            self.limit = 0;
            return reserve_bytes(self.counter, bytes, limit).map(|_| ());
        }
        if limit != self.limit {
            self.flush();
            self.limit = limit;
        }
        if bytes <= self.remaining {
            self.remaining -= bytes;
            return Ok(());
        }
        // Refill only what a following reservation can amortize; a frame larger
        // than the cache is charged exactly instead of growing the cache.
        let max_chunk = self.max_chunk();
        if bytes <= max_chunk {
            let free = limit.saturating_sub(self.counter.load(Ordering::Relaxed));
            // Never reserve less than this frame, otherwise the cached
            // remainder would underflow below.
            let mut chunk = (free / 4).clamp(MIN_CHUNK, max_chunk).max(bytes);
            loop {
                if reserve_bytes(self.counter, chunk, limit).is_ok() {
                    // `bytes <= chunk`, so the sum stays within `max_chunk`.
                    self.remaining += chunk - bytes;
                    return Ok(());
                }
                if chunk == bytes {
                    break;
                }
                chunk = (chunk / 2).max(bytes);
            }
        }
        let result = reserve_bytes(self.counter, bytes, limit);
        if result.is_err() && self.remaining != 0 {
            // The shared counter is at its limit partly because of this
            // thread's own cache; return it and retry once.
            self.flush();
            return reserve_bytes(self.counter, bytes, limit).map(|_| ());
        }
        result.map(|_| ())
    }

    pub(crate) fn release(&mut self, bytes: usize) {
        if self.limit < CHUNKED_LIMIT_FLOOR {
            self.counter.fetch_sub(bytes, Ordering::Relaxed);
            return;
        }
        // Above the watermark, return this frame and the rest of the cache
        // instead of parking more quota in an idle worker. Otherwise enough
        // workers can strand a small budget and a reservation fails with no
        // bytes in flight.
        if self.counter.load(Ordering::Relaxed) >= self.limit - self.limit / 4 {
            let returned = bytes + self.remaining;
            self.remaining = 0;
            self.counter.fetch_sub(returned, Ordering::Relaxed);
            return;
        }
        let keep = bytes.min(self.max_chunk() - self.remaining);
        self.remaining += keep;
        if keep < bytes {
            self.counter.fetch_sub(bytes - keep, Ordering::Relaxed);
        }
    }

    fn flush(&mut self) {
        if self.remaining != 0 {
            self.counter.fetch_sub(self.remaining, Ordering::Relaxed);
            self.remaining = 0;
        }
    }
}

impl Drop for ChunkCache {
    fn drop(&mut self) {
        // Thread exit must not strand quota the process could reuse.
        self.flush();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamResources {
    pub send_buffer_bytes: u64,
    pub send_high_water_bytes: u64,
    pub queued_messages: u64,
    pub queued_bytes: u64,
    pub high_water_messages: u64,
    pub high_water_bytes: u64,
    pub read_pauses: u64,
    pub read_pause_nanos: u64,
    /// Time queued for the per-target opening mutex or pool capacity, including
    /// abandoned waits. Excludes this caller's dial and HEADER enqueue work.
    pub pool_wait_nanos: u64,
    pub control_queue_delay_nanos: u64,
    pub buffer_limit_resets: u64,
    /// Local service/method lookup failures; does not count remote application errors.
    pub route_failures: u64,
    /// Local duplicate active or quarantined stream-ID rejection decisions.
    pub duplicate_sid_rejections: u64,
}
#[derive(Debug, Default)]
pub(crate) struct ResourceCounters {
    pub send_buffer_bytes: AtomicU64,
    pub send_high_water_bytes: AtomicU64,
    pub queued_messages: AtomicU64,
    pub queued_bytes: AtomicU64,
    pub high_water_messages: AtomicU64,
    pub high_water_bytes: AtomicU64,
    pub read_pauses: AtomicU64,
    pub read_pause_nanos: AtomicU64,
    pub pool_wait_nanos: AtomicU64,
    pub control_queue_delay_nanos: AtomicU64,
    pub buffer_limit_resets: AtomicU64,
    pub route_failures: AtomicU64,
    pub duplicate_sid_rejections: AtomicU64,
}
impl ResourceCounters {
    pub fn snapshot(&self) -> StreamResources {
        StreamResources {
            send_buffer_bytes: self.send_buffer_bytes.load(Ordering::Relaxed),
            send_high_water_bytes: self.send_high_water_bytes.load(Ordering::Relaxed),
            queued_messages: self.queued_messages.load(Ordering::Relaxed),
            queued_bytes: self.queued_bytes.load(Ordering::Relaxed),
            high_water_messages: self.high_water_messages.load(Ordering::Relaxed),
            high_water_bytes: self.high_water_bytes.load(Ordering::Relaxed),
            read_pauses: self.read_pauses.load(Ordering::Relaxed),
            read_pause_nanos: self.read_pause_nanos.load(Ordering::Relaxed),
            pool_wait_nanos: self.pool_wait_nanos.load(Ordering::Relaxed),
            control_queue_delay_nanos: self.control_queue_delay_nanos.load(Ordering::Relaxed),
            buffer_limit_resets: self.buffer_limit_resets.load(Ordering::Relaxed),
            route_failures: self.route_failures.load(Ordering::Relaxed),
            duplicate_sid_rejections: self.duplicate_sid_rejections.load(Ordering::Relaxed),
        }
    }
}

// Peaks only increase for the lifetime of a context. Avoid taking exclusive
// cache-line ownership when the current observation cannot raise the peak.
pub(crate) fn raise_high_water(counter: &AtomicU64, value: u64) {
    if counter.load(Ordering::Relaxed) < value {
        counter.fetch_max(value, Ordering::Relaxed);
    }
}

pub(crate) fn nanos(duration: std::time::Duration) -> u64 {
    duration.as_nanos().min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A limit large enough for the per-thread chunk cap to stay at `MAX_CHUNK`.
    const LARGE_LIMIT: usize = 8 * CHUNKED_LIMIT_FLOOR;

    fn counter() -> &'static SharedByteCounter {
        Box::leak(Box::new(SharedByteCounter::new()))
    }

    #[test]
    fn refill_is_amortized_and_release_stays_local() {
        let counter = counter();
        let mut cache = ChunkCache::new(counter);
        cache.reserve(1000, LARGE_LIMIT).unwrap();
        let chunk = counter.load(Ordering::Relaxed);
        assert_eq!(chunk, MAX_CHUNK);
        cache.release(1000);
        assert_eq!(counter.load(Ordering::Relaxed), chunk);
        // The cached quota serves the following reservations without touching
        // the shared counter again.
        cache.reserve(MAX_CHUNK - 1, LARGE_LIMIT).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), chunk);
        assert_eq!(cache.remaining, 1);
    }

    #[test]
    fn oversized_reservations_are_charged_exactly() {
        let counter = counter();
        let mut cache = ChunkCache::new(counter);
        let len = MAX_CHUNK + 1;
        cache.reserve(len, CHUNKED_LIMIT_FLOOR).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), len);
        assert_eq!(cache.remaining, 0);
        cache.release(len);
        // The cache retains at most one chunk and returns the remainder.
        let chunk = CHUNKED_LIMIT_FLOOR / CHUNK_BUDGET_DIVISOR;
        assert_eq!(counter.load(Ordering::Relaxed), chunk);
        assert_eq!(cache.remaining, chunk);
    }

    #[test]
    fn small_limits_keep_exact_accounting() {
        let counter = counter();
        let mut cache = ChunkCache::new(counter);
        let limit = CHUNKED_LIMIT_FLOOR - 1;
        cache.reserve(100, limit).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 100);
        cache.release(100);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
        assert!(cache.reserve(limit + 1, limit).is_err());
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn zero_limit_refuses_without_charging() {
        let counter = counter();
        let mut cache = ChunkCache::new(counter);
        assert!(cache.reserve(4, 0).is_err());
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn dropping_the_cache_returns_retained_quota() {
        let counter = counter();
        let mut cache = ChunkCache::new(counter);
        cache.reserve(1, CHUNKED_LIMIT_FLOOR).unwrap();
        assert_eq!(
            counter.load(Ordering::Relaxed),
            CHUNKED_LIMIT_FLOOR / CHUNK_BUDGET_DIVISOR
        );
        drop(cache);
        // Only the one-byte reservation is still in flight.
        assert_eq!(counter.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn limit_change_returns_the_previous_chunk() {
        let counter = counter();
        let mut cache = ChunkCache::new(counter);
        cache.reserve(1, CHUNKED_LIMIT_FLOOR).unwrap();
        cache.release(1);
        cache.reserve(1, 2 * CHUNKED_LIMIT_FLOOR).unwrap();
        assert!(counter.load(Ordering::Relaxed) <= MAX_CHUNK);
    }

    #[test]
    fn many_workers_cannot_strand_a_small_limit() {
        let counter = counter();
        let limit = CHUNKED_LIMIT_FLOOR;
        // Enough workers to cover the whole budget with old 64 KiB chunks.
        let mut caches: Vec<_> = (0..64).map(|_| ChunkCache::new(counter)).collect();
        for cache in &mut caches {
            cache.reserve(1, limit).unwrap();
            cache.release(1);
        }
        let retained = counter.load(Ordering::Relaxed);
        assert!(retained < limit, "cached quota must leave headroom");
        // A fresh worker still reserves with no bytes in flight.
        let mut fresh = ChunkCache::new(counter);
        fresh.reserve(1, limit).unwrap();
        assert!(counter.load(Ordering::Relaxed) <= limit);
    }

    #[test]
    fn release_flushes_the_cache_under_pressure() {
        let counter = counter();
        let limit = CHUNKED_LIMIT_FLOOR;
        let mut cache = ChunkCache::new(counter);
        cache.reserve(1, limit).unwrap();
        // Another worker fills the budget up to the release watermark.
        let mut other = ChunkCache::new(counter);
        other
            .reserve(limit - limit / 4 - counter.load(Ordering::Relaxed), limit)
            .unwrap();
        cache.release(1);
        assert_eq!(cache.remaining, 0);
        assert!(counter.load(Ordering::Relaxed) < limit);
    }

    #[test]
    fn reservation_reclaims_its_own_cache_when_shared_counter_is_full() {
        let counter = counter();
        let limit = 4 * CHUNKED_LIMIT_FLOOR;
        let mut cache = ChunkCache::new(counter);
        cache.reserve(1, limit).unwrap();
        let cached = cache.remaining;
        // Fill the shared counter so only this thread's cached chunk remains.
        let mut other = ChunkCache::new(counter);
        other
            .reserve(limit - counter.load(Ordering::Relaxed) - 30 * 1024, limit)
            .unwrap();
        // The frame needs more than what is free until the local chunk returns.
        cache.reserve(64 * 1024, limit).unwrap();
        assert!(counter.load(Ordering::Relaxed) <= limit);
        // The cache held a full chunk minus the one byte it just reserved.
        assert_eq!(cached, MAX_CHUNK - 1);
    }
}
