//! The Hydra signing keys (JWKS): fetched with a timeout, refreshed on a
//! schedule and when a token names an unknown key id (rate-limited,
//! single-flight), and kept on disk so a restart while the issuer is down
//! still validates tokens. A failed fetch never drops the keys in use.
//!
//! The rate limit covers only the fetches unknown key ids trigger: the
//! startup and scheduled fetches never use up its window, so a token with
//! a key the issuer just rotated in triggers a fetch even right after a
//! scheduled one. A token that waited for a fetch which then failed does
//! not start another (the issuer just failed to answer; a second try would
//! only double its wait).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jsonwebtoken::jwk::{AlgorithmParameters, Jwk, PublicKeyUse};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey};
use parking_lot::RwLock;
use serde::Deserialize;
use tracing::{info, warn};

/// Largest key set accepted (a JWKS is a few KiB).
const MAX_JWKS_BYTES: usize = 1024 * 1024;

/// Where the keys in use came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// None loaded yet: Hydra tokens cannot be validated.
    None,
    /// The disk cache, loaded at startup; no fetch has worked since.
    Disk,
    /// The issuer.
    Remote,
}

impl KeySource {
    pub fn as_str(self) -> &'static str {
        match self {
            KeySource::None => "none",
            KeySource::Disk => "disk",
            KeySource::Remote => "remote",
        }
    }
}

/// One usable signing key.
pub struct SigningKey {
    pub key: DecodingKey,
    /// The JWK's `alg`, when it names one: a token must use exactly it.
    pub algorithm: Option<Algorithm>,
    pub family: AlgorithmFamily,
}

/// The key set in use, by key id.
struct KeySet {
    keys: HashMap<String, Arc<SigningKey>>,
    source: KeySource,
}

/// The state of the key set for `/health`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JwksStatus {
    pub keys: usize,
    pub source: KeySource,
    /// Unix ms of the last fetch that worked.
    pub last_refresh_at: Option<u64>,
    /// Unix ms of the last fetch that failed, when it is later than the
    /// last one that worked.
    pub last_failure_at: Option<u64>,
}

/// When fetches happened (guarded by the single-flight lock).
#[derive(Default)]
struct FetchLog {
    /// The start of the last fetch an unknown key id triggered
    /// ([`JwksStore::refresh_if_due`]); the startup and scheduled fetches
    /// leave it alone.
    last_on_demand: Option<Instant>,
    /// The body last written to disk, to skip rewriting the same keys.
    persisted: Option<Vec<u8>>,
}

pub struct JwksStore {
    url: String,
    http: reqwest::Client,
    timeout: Duration,
    cache_path: Option<PathBuf>,
    min_refresh_interval: Duration,
    keys: RwLock<Arc<KeySet>>,
    /// Held for the whole of a fetch: concurrent triggers wait for it and
    /// then find the fetch already done (single flight).
    fetch: tokio::sync::Mutex<FetchLog>,
    /// Fetches started (bumped under the single-flight lock before the
    /// download), to tell a waiter that a fetch began after it arrived.
    fetch_starts: AtomicU64,
    /// Fetches failed (bumped under the single-flight lock), to tell a
    /// waiter that the fetch it waited for failed.
    fetch_failures: AtomicU64,
    last_refresh_at: RwLock<Option<u64>>,
    last_failure_at: RwLock<Option<u64>>,
}

impl JwksStore {
    pub fn new(
        url: String,
        http: reqwest::Client,
        timeout: Duration,
        cache_path: Option<PathBuf>,
        min_refresh_interval: Duration,
    ) -> Self {
        Self {
            url,
            http,
            timeout,
            cache_path,
            min_refresh_interval,
            keys: RwLock::new(Arc::new(KeySet {
                keys: HashMap::new(),
                source: KeySource::None,
            })),
            fetch: tokio::sync::Mutex::new(FetchLog::default()),
            fetch_starts: AtomicU64::new(0),
            fetch_failures: AtomicU64::new(0),
            last_refresh_at: RwLock::new(None),
            last_failure_at: RwLock::new(None),
        }
    }

    /// The key with this id, if the set in use has it.
    pub fn key(&self, kid: &str) -> Option<Arc<SigningKey>> {
        self.keys.read().keys.get(kid).cloned()
    }

    /// Whether any key is loaded.
    pub fn has_keys(&self) -> bool {
        !self.keys.read().keys.is_empty()
    }

    pub fn status(&self) -> JwksStatus {
        let set = self.keys.read().clone();
        let last_refresh_at = *self.last_refresh_at.read();
        let last_failure_at = (*self.last_failure_at.read())
            .filter(|failed| last_refresh_at.is_none_or(|refreshed| *failed >= refreshed));
        JwksStatus {
            keys: set.keys.len(),
            source: set.source,
            last_refresh_at,
            last_failure_at,
        }
    }

    /// Load the disk cache, when there is one. Returns whether keys were
    /// loaded; never fails (a missing or broken cache is only logged).
    pub async fn load_disk_cache(&self) -> bool {
        let Some(path) = &self.cache_path else {
            return false;
        };
        let body = match tokio::fs::read(path).await {
            Ok(body) => body,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(e) => {
                warn!("Hydra JWKS cache {} unreadable: {}", path.display(), e);
                return false;
            }
        };
        match parse_key_set(&body) {
            Ok(keys) => {
                info!(
                    "Hydra JWKS: {} key(s) loaded from the disk cache {}",
                    keys.len(),
                    path.display()
                );
                *self.keys.write() = Arc::new(KeySet {
                    keys,
                    source: KeySource::Disk,
                });
                self.fetch.lock().await.persisted = Some(body);
                true
            }
            Err(e) => {
                warn!("Hydra JWKS cache {} ignored: {}", path.display(), e);
                false
            }
        }
    }

    /// Fetch the key set now (waiting for a fetch already running).
    pub async fn refresh(&self) -> Result<usize, String> {
        let mut log = self.fetch.lock().await;
        self.fetch_locked(&mut log).await
    }

    /// Fetch the key set for a token with an unknown key id (a key
    /// rotation, or a forged id that must not make every request fetch),
    /// unless another such fetch started less than the minimum interval ago.
    /// The startup and scheduled fetches do not count against that
    /// interval. Returns whether a fetch ran, or one that started after
    /// this call arrived ran while it waited (single flight). A fetch that
    /// was already running when this call arrived and failed ends the call
    /// without another fetch.
    pub async fn refresh_if_due(&self) -> bool {
        let seen = self.fetch_starts.load(Ordering::Acquire);
        let failed = self.fetch_failures.load(Ordering::Acquire);
        let mut log = self.fetch.lock().await;
        // A fetch that started after this call arrived (and so may have
        // seen the new key) counts as this call's: the caller looks the key
        // up again. One already running when it arrived does not.
        if self.fetch_starts.load(Ordering::Acquire) != seen {
            return true;
        }
        // The fetch this call waited for failed: the issuer is not
        // answering now, and fetching again would only make the token wait
        // a second fetch timeout for the same refusal.
        if self.fetch_failures.load(Ordering::Acquire) != failed {
            return false;
        }
        if log
            .last_on_demand
            .is_some_and(|last| last.elapsed() < self.min_refresh_interval)
        {
            return false;
        }
        log.last_on_demand = Some(Instant::now());
        let _ = self.fetch_locked(&mut log).await;
        true
    }

    async fn fetch_locked(&self, log: &mut FetchLog) -> Result<usize, String> {
        self.fetch_starts.fetch_add(1, Ordering::AcqRel);
        self.fetch_and_apply(log).await
    }

    async fn fetch_and_apply(&self, log: &mut FetchLog) -> Result<usize, String> {
        match self.download().await.and_then(|body| {
            let keys = parse_key_set(&body)?;
            Ok((body, keys))
        }) {
            Ok((body, keys)) => {
                let count = keys.len();
                let previous = std::mem::replace(
                    &mut *self.keys.write(),
                    Arc::new(KeySet {
                        keys,
                        source: KeySource::Remote,
                    }),
                );
                *self.last_refresh_at.write() = Some(unix_ms());
                if previous.source != KeySource::Remote || previous.keys.len() != count {
                    info!("Hydra JWKS: {} key(s) loaded from {}", count, self.url);
                }
                if log.persisted.as_deref() != Some(body.as_slice()) {
                    if let Some(path) = &self.cache_path {
                        match persist(path, &body).await {
                            Ok(()) => log.persisted = Some(body),
                            Err(e) => warn!(
                                "Hydra JWKS: could not write the disk cache {}: {}",
                                path.display(),
                                e
                            ),
                        }
                    }
                }
                Ok(count)
            }
            Err(e) => {
                *self.last_failure_at.write() = Some(unix_ms());
                self.fetch_failures.fetch_add(1, Ordering::AcqRel);
                let kept = self.keys.read().keys.len();
                warn!(
                    "Hydra JWKS fetch from {} failed: {}; keeping the {} key(s) in use",
                    self.url, e, kept
                );
                Err(e)
            }
        }
    }

    async fn download(&self) -> Result<Vec<u8>, String> {
        let request = async {
            let response = self
                .http
                .get(&self.url)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| format!("request failed: {e}"))?;
            if !response.status().is_success() {
                return Err(format!("HTTP {}", response.status().as_u16()));
            }
            if response
                .content_length()
                .is_some_and(|length| length > MAX_JWKS_BYTES as u64)
            {
                return Err("key set larger than 1 MiB".to_string());
            }
            let body = response
                .bytes()
                .await
                .map_err(|e| format!("reading the body failed: {e}"))?;
            if body.len() > MAX_JWKS_BYTES {
                return Err("key set larger than 1 MiB".to_string());
            }
            Ok(body.to_vec())
        };
        tokio::time::timeout(self.timeout, request)
            .await
            .map_err(|_| format!("timed out after {} s", self.timeout.as_secs_f64()))?
    }

    /// Refresh every `interval`, or every minimum interval while no key is
    /// loaded, for as long as the store lives.
    pub fn spawn_refresh(self: &Arc<Self>, interval: Duration) {
        let store = Arc::downgrade(self);
        let min = self.min_refresh_interval;
        tokio::spawn(async move {
            loop {
                let wait = match store.upgrade() {
                    Some(store) if store.has_keys() => interval,
                    Some(_) => min,
                    None => return,
                };
                tokio::time::sleep(wait).await;
                let Some(store) = store.upgrade() else {
                    return;
                };
                let _ = store.refresh().await;
            }
        });
    }
}

async fn persist(path: &std::path::Path, body: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    sekai_core::fs::write_file_atomic(path, body).await
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct RawKeySet {
    keys: Vec<serde_json::Value>,
}

/// The usable signing keys of a JWKS document: RSA and EC keys with a key
/// id, not marked for encryption. Others (and keys that do not parse) are
/// skipped; a document with no usable key is an error, so it never
/// replaces a working set.
pub(crate) fn parse_key_set(body: &[u8]) -> Result<HashMap<String, Arc<SigningKey>>, String> {
    let raw: RawKeySet =
        serde_json::from_slice(body).map_err(|e| format!("not a JWKS document: {e}"))?;
    let mut keys = HashMap::new();
    for value in raw.keys {
        let Ok(jwk) = serde_json::from_value::<Jwk>(value) else {
            continue;
        };
        let Some(kid) = jwk.common.key_id.clone().filter(|kid| !kid.is_empty()) else {
            continue;
        };
        if matches!(
            jwk.common.public_key_use,
            Some(PublicKeyUse::Encryption | PublicKeyUse::Other(_))
        ) {
            continue;
        }
        let family = match &jwk.algorithm {
            AlgorithmParameters::RSA(_) => AlgorithmFamily::Rsa,
            AlgorithmParameters::EllipticCurve(_) => AlgorithmFamily::Ec,
            _ => continue,
        };
        let algorithm = match jwk.common.key_algorithm {
            None => None,
            Some(alg) => match Algorithm::try_from(alg) {
                Ok(algorithm) if algorithm.family() == family => Some(algorithm),
                _ => continue,
            },
        };
        let Ok(key) = DecodingKey::from_jwk(&jwk) else {
            continue;
        };
        keys.insert(
            kid,
            Arc::new(SigningKey {
                key,
                algorithm,
                family,
            }),
        );
    }
    if keys.is_empty() {
        return Err("no usable signing key (RSA or EC with a kid)".to_string());
    }
    Ok(keys)
}
