//! Opaque Hydra access tokens (`auth.hydra.introspection`, off by default):
//! a Bearer token that is not a JWT is sent to the issuer's token
//! introspection endpoint (RFC 7662; Hydra's admin
//! `/admin/oauth2/introspect`), and [`super::hydra`] checks the answer like a
//! JWT's claims. Answers are cached for `cache_secs` under the token's
//! SHA-256 (never the token itself), an active one never past its `exp`.
//!
//! Any caller can present a Bearer token, so the endpoint is guarded
//! against being driven by garbage: at most `max_concurrent` calls run at
//! once (a request that finds them busy waits briefly, then gets a 503),
//! concurrent requests with the same uncached token share one call, a
//! `token_prefix` refuses foreign tokens unasked, and inactive answers are
//! cached apart from active ones, so unknown tokens never evict a valid
//! token's answer.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::sync::{OnceCell, Semaphore};

use crate::config::IntrospectionSettings;

/// The fields of an introspection answer the checks read (RFC 7662 §2.2,
/// plus Hydra's `token_use`).
#[derive(Debug, Default, Deserialize)]
pub struct Introspected {
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub sub: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    /// Space-separated.
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub exp: Option<u64>,
    #[serde(default)]
    pub nbf: Option<u64>,
    #[serde(default)]
    pub iss: Option<String>,
    #[serde(default)]
    pub aud: Option<Audience>,
    /// Hydra: `access_token` or `refresh_token` (a refresh token is active
    /// too, and must never be accepted as an access token).
    #[serde(default)]
    pub token_use: Option<String>,
}

/// `aud`: a list, or one string.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Audience {
    pub fn contains(&self, wanted: &str) -> bool {
        match self {
            Audience::One(aud) => aud == wanted,
            Audience::Many(auds) => auds.iter().any(|aud| aud == wanted),
        }
    }
}

/// Why no answer could be had: the endpoint failed or was busy (never
/// cached).
#[derive(Debug, Clone)]
pub struct IntrospectionError(pub String);

type Key = [u8; 32];
type Outcome = Result<Arc<Introspected>, IntrospectionError>;

struct Cached {
    stored: Instant,
    until: Instant,
    answer: Arc<Introspected>,
}

/// A bounded answer cache: expired entries go first, then the oldest.
struct AnswerCache {
    entries: HashMap<Key, Cached>,
    max_entries: usize,
}

impl AnswerCache {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries,
        }
    }

    fn get(&self, key: &Key, now: Instant) -> Option<Arc<Introspected>> {
        self.entries
            .get(key)
            .filter(|cached| now < cached.until)
            .map(|cached| cached.answer.clone())
    }

    fn insert(&mut self, key: Key, answer: Arc<Introspected>, now: Instant, ttl: Duration) {
        if self.max_entries == 0 {
            return;
        }
        if !self.entries.contains_key(&key) && self.entries.len() >= self.max_entries {
            self.entries.retain(|_, cached| now < cached.until);
            if self.entries.len() >= self.max_entries {
                let oldest = self
                    .entries
                    .iter()
                    .min_by_key(|(_, cached)| cached.stored)
                    .map(|(key, _)| *key);
                if let Some(oldest) = oldest {
                    self.entries.remove(&oldest);
                }
            }
        }
        self.entries.insert(
            key,
            Cached {
                stored: now,
                until: now + ttl,
                answer,
            },
        );
    }
}

pub struct Introspector {
    settings: IntrospectionSettings,
    http: reqwest::Client,
    /// Answers about active tokens (`cache_max_entries`).
    active: Mutex<AnswerCache>,
    /// Answers about inactive tokens, apart (a tenth of the bound): a flood
    /// of unknown tokens only churns this one.
    inactive: Mutex<AnswerCache>,
    /// The calls running now, one per token (single flight).
    in_flight: Mutex<HashMap<Key, Arc<OnceCell<Outcome>>>>,
    /// Bounds the calls running at once (`max_concurrent`).
    calls: Semaphore,
}

impl Introspector {
    pub fn new(settings: IntrospectionSettings) -> Result<Self, reqwest::Error> {
        // The endpoint is an admin API addressed directly: no proxy from
        // the environment, and a redirect is not followed (the token would
        // be replayed to wherever it points).
        let http = reqwest::Client::builder()
            .timeout(settings.timeout)
            .connect_timeout(settings.timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let inactive_entries = if settings.cache_max_entries == 0 {
            0
        } else {
            (settings.cache_max_entries / 10).max(1)
        };
        Ok(Self {
            active: Mutex::new(AnswerCache::new(settings.cache_max_entries)),
            inactive: Mutex::new(AnswerCache::new(inactive_entries)),
            in_flight: Mutex::new(HashMap::new()),
            calls: Semaphore::new(settings.max_concurrent.max(1)),
            http,
            settings,
        })
    }

    /// Whether `token` may be one of the issuer's opaque tokens
    /// (`token_prefix`); one that is not is refused without a call.
    pub fn may_be_issued(&self, token: &str) -> bool {
        token.starts_with(&self.settings.token_prefix)
    }

    /// The endpoint's answer about `token`, from the cache while it is
    /// fresh. An unreachable or busy endpoint, a non-200 status or an
    /// undecodable body is an error and is not cached.
    pub async fn introspect(&self, token: &str) -> Outcome {
        let key: Key = Sha256::digest(token.as_bytes()).into();
        if let Some(answer) = self.cached(&key) {
            return Ok(answer);
        }
        let flight = self
            .in_flight
            .lock()
            .entry(key)
            .or_insert_with(|| Arc::new(OnceCell::new()))
            .clone();
        // The first caller asks; the others wait for its outcome (if it is
        // dropped mid-call, the next waiter asks instead).
        let outcome = flight
            .get_or_init(|| async {
                let outcome = self.ask_bounded(token).await.map(Arc::new);
                if let Ok(answer) = &outcome {
                    self.remember(key, answer.clone());
                }
                outcome
            })
            .await
            .clone();
        let mut in_flight = self.in_flight.lock();
        if in_flight
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &flight))
        {
            in_flight.remove(&key);
        }
        outcome
    }

    fn cached(&self, key: &Key) -> Option<Arc<Introspected>> {
        let now = Instant::now();
        let active = self.active.lock().get(key, now);
        active.or_else(|| self.inactive.lock().get(key, now))
    }

    fn remember(&self, key: Key, answer: Arc<Introspected>) {
        let mut ttl = self.settings.cache_ttl;
        if answer.active {
            // Never past the token's own expiry.
            let left = answer
                .exp
                .map(|exp| exp.saturating_sub(jsonwebtoken::get_current_timestamp()))
                .unwrap_or(0);
            ttl = ttl.min(Duration::from_secs(left));
        }
        if ttl.is_zero() {
            return;
        }
        let cache = if answer.active {
            &self.active
        } else {
            &self.inactive
        };
        cache.lock().insert(key, answer, Instant::now(), ttl);
    }

    /// [`Self::ask`] within the bound on concurrent calls: waits at most
    /// `queue_wait` for a free one.
    async fn ask_bounded(&self, token: &str) -> Result<Introspected, IntrospectionError> {
        let _permit = tokio::time::timeout(self.settings.queue_wait, self.calls.acquire())
            .await
            .map_err(|_| {
                IntrospectionError(format!(
                    "{} introspection calls already running",
                    self.settings.max_concurrent
                ))
            })?
            .map_err(|_| IntrospectionError("introspection closed".to_string()))?;
        self.ask(token).await
    }

    async fn ask(&self, token: &str) -> Result<Introspected, IntrospectionError> {
        let mut form = reqwest::Url::parse("form:").expect("a static URL");
        form.query_pairs_mut().append_pair("token", token);
        let mut request = self
            .http
            .post(&self.settings.url)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(form.query().unwrap_or_default().to_string());
        if !self.settings.token.is_empty() {
            request = request.bearer_auth(&self.settings.token);
        }
        let failed = |reason: String| IntrospectionError(reason);
        let response = request.send().await.map_err(|e| {
            failed(format!(
                "introspection request failed (timeout={}): {}",
                e.is_timeout(),
                e.without_url()
            ))
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(failed(format!("introspection answered HTTP {status}")));
        }
        let body = response.bytes().await.map_err(|e| {
            failed(format!(
                "introspection body unreadable: {}",
                e.without_url()
            ))
        })?;
        serde_json::from_slice(&body)
            .map_err(|e| failed(format!("introspection answer undecodable: {e}")))
    }

    /// Cached answers: (active, inactive).
    #[cfg(test)]
    pub(super) fn cached_answers(&self) -> (usize, usize) {
        (
            self.active.lock().entries.len(),
            self.inactive.lock().entries.len(),
        )
    }
}
