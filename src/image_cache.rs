//! In-memory single-flight cache for the public image routes.
//!
//! The custom profile card thumbnail, custom music score and housing
//! thumbnail routes need no caller authentication (their paths are
//! unguessable content hashes, and consumers rely on fetching them without a
//! token), yet the CP ones fetch through a bot account's authenticated game
//! session on the egress route. Concurrent requests for the same image now
//! share one game fetch, and a fetched image is kept for a short while, so a
//! burst of identical requests costs one game call instead of one per
//! request. The images are content-addressed, so a cached copy cannot go
//! stale; the window only bounds memory.
//!
//! Only successes are cached. A failure is shared with the requests that
//! were waiting on the same fetch, never with later ones.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;

use crate::error::AppError;

/// How long a fetched image is served from memory.
pub const IMAGE_CACHE_TTL: Duration = Duration::from_secs(60);
/// Bytes held per region (one cache per region router, so at most five
/// times this per process); the oldest go first.
pub const IMAGE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
/// Larger images are served but not kept.
pub const IMAGE_CACHE_MAX_ENTRY_BYTES: usize = 2 * 1024 * 1024;

type Cell = Arc<tokio::sync::OnceCell<Result<Bytes, AppError>>>;

/// How a request was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageCacheOutcome {
    /// From memory.
    Hit,
    /// This request fetched it.
    Miss,
    /// Joined another request's fetch.
    Coalesced,
}

#[derive(Default)]
struct Entries {
    map: HashMap<String, (Instant, Bytes)>,
    /// Insertion order, for eviction (keys may repeat after a refetch; a
    /// stale position is skipped when it no longer matches the entry).
    order: VecDeque<(String, Instant)>,
    bytes: usize,
}

impl Entries {
    fn get(&mut self, key: &str, now: Instant) -> Option<Bytes> {
        match self.map.get(key) {
            Some((expires, bytes)) if now < *expires => Some(bytes.clone()),
            Some(_) => {
                if let Some((_, bytes)) = self.map.remove(key) {
                    self.bytes -= bytes.len();
                }
                None
            }
            None => None,
        }
    }

    fn insert(&mut self, key: String, bytes: Bytes, now: Instant, ttl: Duration, budget: usize) {
        if bytes.len() > IMAGE_CACHE_MAX_ENTRY_BYTES.min(budget) {
            return;
        }
        let expires = now + ttl;
        if let Some((_, old)) = self.map.insert(key.clone(), (expires, bytes.clone())) {
            self.bytes -= old.len();
        }
        self.bytes += bytes.len();
        self.order.push_back((key, expires));
        while self.bytes > budget {
            let Some((key, expires)) = self.order.pop_front() else {
                break;
            };
            if self.map.get(&key).is_some_and(|(at, _)| *at == expires) {
                if let Some((_, old)) = self.map.remove(&key) {
                    self.bytes -= old.len();
                }
            }
        }
        // Drop positions of entries that are gone, so `order` stays bounded.
        if self.order.len() > self.map.len() * 2 + 16 {
            let map = &self.map;
            self.order
                .retain(|(key, expires)| map.get(key).is_some_and(|(at, _)| at == expires));
        }
    }
}

/// See the module docs. One per region router.
pub struct ImageCache {
    ttl: Duration,
    budget: usize,
    entries: Mutex<Entries>,
    inflight: Mutex<HashMap<String, Cell>>,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self::new(IMAGE_CACHE_TTL, IMAGE_CACHE_MAX_BYTES)
    }
}

/// Removes the leader's in-flight slot when its fetch ends or is cancelled,
/// so a cancelled fetch never leaves a slot behind.
struct InflightGuard<'a> {
    cache: &'a ImageCache,
    key: &'a str,
    cell: Cell,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let mut inflight = self.cache.inflight.lock();
        if inflight
            .get(self.key)
            .is_some_and(|cell| Arc::ptr_eq(cell, &self.cell))
        {
            inflight.remove(self.key);
        }
    }
}

impl ImageCache {
    pub fn new(ttl: Duration, budget: usize) -> Self {
        Self {
            ttl,
            budget,
            entries: Mutex::new(Entries::default()),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// The image under `key`: from memory, from a fetch already running for
    /// the same key, or from `fetch`.
    pub async fn get_or_fetch<F, Fut>(
        &self,
        key: &str,
        fetch: F,
    ) -> (Result<Bytes, AppError>, ImageCacheOutcome)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Bytes, AppError>>,
    {
        if let Some(bytes) = self.entries.lock().get(key, Instant::now()) {
            return (Ok(bytes), ImageCacheOutcome::Hit);
        }
        let (cell, leader) = {
            let mut inflight = self.inflight.lock();
            match inflight.get(key) {
                Some(cell) => (cell.clone(), false),
                None => {
                    let cell: Cell = Arc::new(tokio::sync::OnceCell::new());
                    inflight.insert(key.to_string(), cell.clone());
                    (cell, true)
                }
            }
        };
        let _guard = leader.then(|| InflightGuard {
            cache: self,
            key,
            cell: cell.clone(),
        });
        let mut ran = false;
        let result = cell
            .get_or_init(|| {
                ran = true;
                async move {
                    let result = fetch().await;
                    if let Ok(bytes) = &result {
                        self.entries.lock().insert(
                            key.to_string(),
                            bytes.clone(),
                            Instant::now(),
                            self.ttl,
                            self.budget,
                        );
                    }
                    result
                }
            })
            .await
            .clone();
        let outcome = if ran {
            ImageCacheOutcome::Miss
        } else {
            ImageCacheOutcome::Coalesced
        };
        (result, outcome)
    }

    /// Bytes currently held (tests and diagnostics).
    pub fn held_bytes(&self) -> usize {
        self.entries.lock().bytes
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn image(len: usize) -> Bytes {
        Bytes::from(vec![7u8; len])
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_fetch_and_later_ones_hit_memory() {
        let cache = Arc::new(ImageCache::default());
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..16 {
            let cache = cache.clone();
            let fetches = fetches.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_fetch("cp:a/b", || async move {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        Ok(image(10))
                    })
                    .await
            }));
        }
        let mut outcomes = Vec::new();
        for task in tasks {
            let (result, outcome) = task.await.unwrap();
            assert_eq!(result.unwrap().len(), 10);
            outcomes.push(outcome);
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        assert_eq!(
            outcomes
                .iter()
                .filter(|o| **o == ImageCacheOutcome::Miss)
                .count(),
            1
        );
        let (result, outcome) = cache
            .get_or_fetch("cp:a/b", || async { panic!("served from memory") })
            .await;
        assert_eq!(
            (result.unwrap().len(), outcome),
            (10, ImageCacheOutcome::Hit)
        );
        assert!(cache.inflight.lock().is_empty());
    }

    #[tokio::test]
    async fn failures_are_shared_only_while_in_flight_and_never_cached() {
        let cache = ImageCache::default();
        let (result, _) = cache
            .get_or_fetch("k", || async {
                Err(AppError::Unknown {
                    status: 404,
                    body: "missing".to_string(),
                })
            })
            .await;
        assert!(matches!(result, Err(AppError::Unknown { status: 404, .. })));
        let (result, outcome) = cache.get_or_fetch("k", || async { Ok(image(3)) }).await;
        assert_eq!(
            (result.unwrap().len(), outcome),
            (3, ImageCacheOutcome::Miss)
        );
    }

    #[tokio::test]
    async fn entries_expire_and_the_byte_budget_evicts_the_oldest() {
        let cache = ImageCache::new(Duration::from_millis(30), 25);
        for key in ["a", "b"] {
            cache
                .get_or_fetch(key, || async { Ok(image(10)) })
                .await
                .0
                .unwrap();
        }
        assert_eq!(cache.held_bytes(), 20);
        // A third image pushes the oldest out.
        cache
            .get_or_fetch("c", || async { Ok(image(10)) })
            .await
            .0
            .unwrap();
        assert_eq!(cache.held_bytes(), 20);
        let (_, outcome) = cache.get_or_fetch("a", || async { Ok(image(10)) }).await;
        assert_eq!(outcome, ImageCacheOutcome::Miss, "evicted");
        // Larger than the budget: served, not kept.
        let (result, _) = cache.get_or_fetch("big", || async { Ok(image(40)) }).await;
        assert_eq!(result.unwrap().len(), 40);
        assert!(!cache.entries.lock().map.contains_key("big"));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let (_, outcome) = cache.get_or_fetch("c", || async { Ok(image(10)) }).await;
        assert_eq!(outcome, ImageCacheOutcome::Miss, "expired");
    }

    #[tokio::test]
    async fn a_cancelled_fetch_leaves_no_slot_behind() {
        let cache = ImageCache::default();
        let pending = cache.get_or_fetch("k", std::future::pending::<Result<Bytes, AppError>>);
        assert!(tokio::time::timeout(Duration::from_millis(20), pending)
            .await
            .is_err());
        assert!(cache.inflight.lock().is_empty());
        let (result, outcome) = cache.get_or_fetch("k", || async { Ok(image(1)) }).await;
        assert_eq!(
            (result.unwrap().len(), outcome),
            (1, ImageCacheOutcome::Miss)
        );
    }
}
