//! In-memory single-flight cache for the public image routes.
//!
//! The custom profile card thumbnail, custom music score and housing
//! thumbnail routes need no caller authentication (their paths are
//! unguessable content hashes, and consumers rely on fetching them without a
//! token), yet the CP ones fetch through a bot account's authenticated game
//! session on the egress route. Concurrent requests for the same image now
//! share one game fetch, so a burst of identical requests costs one game
//! call instead of one per request. An image whose whole path is content
//! hashes (the custom music score) is also kept for a short while; a cached
//! copy of it cannot go stale. The thumbnails (housing, custom profile card)
//! are keyed by a user hash and an object id that may survive an edit of the
//! object, so they are only coalesced, never kept.
//!
//! Only successes are cached. A failure is shared with the requests that
//! were waiting on the same fetch, never with later ones. A fetch whose
//! caller goes away (a cancelled request) is taken over by a request still
//! waiting on it, and newcomers keep joining it: the in-flight slot lives
//! until the fetch completes or nobody waits for it any more.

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

/// Every caller's hold on an in-flight slot. The slot is removed once its
/// fetch has completed, or when the last caller waiting on it goes away (all
/// cancelled), so a cancelled leader neither leaves a slot behind nor makes
/// newcomers start a second fetch while a follower carries on with it.
struct InflightGuard<'a> {
    cache: &'a ImageCache,
    key: &'a str,
    cell: Option<Cell>,
}

impl InflightGuard<'_> {
    fn cell(&self) -> &Cell {
        self.cell.as_ref().expect("held until drop")
    }
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let mut inflight = self.cache.inflight.lock();
        let Some(cell) = self.cell.take() else {
            return;
        };
        let Some(slot) = inflight
            .get(self.key)
            .filter(|slot| Arc::ptr_eq(slot, &cell))
        else {
            return;
        };
        let initialized = cell.initialized();
        // Clones are only taken under this lock, and ours is released under
        // it too, so the count is exact: 1 means nobody else waits on it.
        drop(cell);
        if initialized || Arc::strong_count(slot) == 1 {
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
    /// the same key, or from `fetch`. With `keep` false the image is never
    /// read from or kept in memory, only coalesced with a running fetch.
    pub async fn get_or_fetch<F, Fut>(
        &self,
        key: &str,
        keep: bool,
        fetch: F,
    ) -> (Result<Bytes, AppError>, ImageCacheOutcome)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Bytes, AppError>>,
    {
        if keep {
            if let Some(bytes) = self.entries.lock().get(key, Instant::now()) {
                return (Ok(bytes), ImageCacheOutcome::Hit);
            }
        }
        let guard = {
            let mut inflight = self.inflight.lock();
            let cell = inflight
                .entry(key.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::OnceCell::new()))
                .clone();
            InflightGuard {
                cache: self,
                key,
                cell: Some(cell),
            }
        };
        let mut ran = false;
        let result = guard
            .cell()
            .get_or_init(|| {
                ran = true;
                async move {
                    let result = fetch().await;
                    if let (true, Ok(bytes)) = (keep, &result) {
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
        drop(guard);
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
                    .get_or_fetch("cp:a/b", true, || async move {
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
            .get_or_fetch("cp:a/b", true, || async { panic!("served from memory") })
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
            .get_or_fetch("k", true, || async {
                Err(AppError::Unknown {
                    status: 404,
                    body: "missing".to_string(),
                })
            })
            .await;
        assert!(matches!(result, Err(AppError::Unknown { status: 404, .. })));
        let (result, outcome) = cache
            .get_or_fetch("k", true, || async { Ok(image(3)) })
            .await;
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
                .get_or_fetch(key, true, || async { Ok(image(10)) })
                .await
                .0
                .unwrap();
        }
        assert_eq!(cache.held_bytes(), 20);
        // A third image pushes the oldest out.
        cache
            .get_or_fetch("c", true, || async { Ok(image(10)) })
            .await
            .0
            .unwrap();
        assert_eq!(cache.held_bytes(), 20);
        let (_, outcome) = cache
            .get_or_fetch("a", true, || async { Ok(image(10)) })
            .await;
        assert_eq!(outcome, ImageCacheOutcome::Miss, "evicted");
        // Larger than the budget: served, not kept.
        let (result, _) = cache
            .get_or_fetch("big", true, || async { Ok(image(40)) })
            .await;
        assert_eq!(result.unwrap().len(), 40);
        assert!(!cache.entries.lock().map.contains_key("big"));
        tokio::time::sleep(Duration::from_millis(40)).await;
        let (_, outcome) = cache
            .get_or_fetch("c", true, || async { Ok(image(10)) })
            .await;
        assert_eq!(outcome, ImageCacheOutcome::Miss, "expired");
    }

    #[tokio::test]
    async fn a_cancelled_fetch_leaves_no_slot_behind() {
        let cache = ImageCache::default();
        let pending =
            cache.get_or_fetch("k", true, std::future::pending::<Result<Bytes, AppError>>);
        assert!(tokio::time::timeout(Duration::from_millis(20), pending)
            .await
            .is_err());
        assert!(cache.inflight.lock().is_empty());
        let (result, outcome) = cache
            .get_or_fetch("k", true, || async { Ok(image(1)) })
            .await;
        assert_eq!(
            (result.unwrap().len(), outcome),
            (1, ImageCacheOutcome::Miss)
        );
    }

    // The leader's caller goes away while others wait: a follower takes the
    // fetch over, and a request arriving meanwhile joins it instead of
    // starting another game fetch.
    #[tokio::test]
    async fn a_cancelled_leader_hands_its_fetch_to_the_waiting_requests() {
        let cache = Arc::new(ImageCache::default());
        let fetches = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Notify::new());
        let request = |cache: Arc<ImageCache>| {
            let fetches = fetches.clone();
            let release = release.clone();
            tokio::spawn(async move {
                cache
                    .get_or_fetch("cp:a/b", true, || async move {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        release.notified().await;
                        Ok(image(5))
                    })
                    .await
            })
        };
        let leader = request(cache.clone());
        while fetches.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        let follower = request(cache.clone());
        tokio::time::sleep(Duration::from_millis(10)).await;
        leader.abort();
        assert!(leader.await.unwrap_err().is_cancelled());
        // The follower runs the fetch now.
        while fetches.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(cache.inflight.lock().len(), 1, "the slot survives");
        let late = request(cache.clone());
        tokio::time::sleep(Duration::from_millis(10)).await;
        release.notify_waiters();
        let (follower, late) = (follower.await.unwrap(), late.await.unwrap());
        assert_eq!(follower.0.unwrap().len(), 5);
        assert_eq!(late.0.unwrap().len(), 5);
        assert_eq!(follower.1, ImageCacheOutcome::Miss);
        assert_eq!(late.1, ImageCacheOutcome::Coalesced);
        assert_eq!(fetches.load(Ordering::SeqCst), 2, "no third fetch");
        assert!(cache.inflight.lock().is_empty());
    }

    // Every waiter cancelled: the slot goes with the last of them.
    #[tokio::test]
    async fn the_slot_goes_when_every_waiter_is_cancelled() {
        let cache = Arc::new(ImageCache::default());
        let mut tasks = Vec::new();
        for _ in 0..3 {
            let cache = cache.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_fetch("k", true, std::future::pending::<Result<Bytes, AppError>>)
                    .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(cache.inflight.lock().len(), 1);
        for task in tasks {
            task.abort();
            let _ = task.await;
        }
        assert!(cache.inflight.lock().is_empty());
    }

    // Images that are not content-addressed (thumbnails) are coalesced but
    // never kept.
    #[tokio::test]
    async fn unkept_images_are_coalesced_but_never_served_from_memory() {
        let cache = Arc::new(ImageCache::default());
        let fetches = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..4 {
            let cache = cache.clone();
            let fetches = fetches.clone();
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_fetch("housing", false, || async move {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        Ok(image(4))
                    })
                    .await
            }));
        }
        for task in tasks {
            assert_eq!(task.await.unwrap().0.unwrap().len(), 4);
        }
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        assert_eq!(cache.held_bytes(), 0);
        let (_, outcome) = cache
            .get_or_fetch("housing", false, || async { Ok(image(4)) })
            .await;
        assert_eq!(outcome, ImageCacheOutcome::Miss, "fetched again");
    }
}
