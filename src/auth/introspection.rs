//! Opaque Hydra access tokens (`auth.hydra.introspection`, off by default):
//! a Bearer token that is not a JWT is sent to the issuer's token
//! introspection endpoint (RFC 7662; Hydra's admin
//! `/admin/oauth2/introspect`), and [`super::hydra`] checks the answer like a
//! JWT's claims. Answers are cached for `cache_secs` under the token's
//! SHA-256 (never the token itself), an active one never past its `exp`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::Deserialize;
use sha2::{Digest, Sha256};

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

/// Why no answer could be had: the endpoint failed (never cached).
#[derive(Debug)]
pub struct IntrospectionError(pub String);

struct Cached {
    until: Instant,
    answer: Arc<Introspected>,
}

pub struct Introspector {
    settings: IntrospectionSettings,
    http: reqwest::Client,
    cache: Mutex<HashMap<[u8; 32], Cached>>,
}

impl Introspector {
    pub fn new(settings: IntrospectionSettings) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(settings.timeout)
            .connect_timeout(settings.timeout)
            .build()?;
        Ok(Self {
            settings,
            http,
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// The endpoint's answer about `token`, from the cache while it is
    /// fresh. An unreachable endpoint, a non-200 status or an undecodable
    /// body is an error and is not cached.
    pub async fn introspect(&self, token: &str) -> Result<Arc<Introspected>, IntrospectionError> {
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if let Some(answer) = self.cached(&key) {
            return Ok(answer);
        }
        let answer = Arc::new(self.ask(token).await?);
        self.remember(key, answer.clone());
        Ok(answer)
    }

    fn cached(&self, key: &[u8; 32]) -> Option<Arc<Introspected>> {
        let cache = self.cache.lock();
        cache
            .get(key)
            .filter(|cached| Instant::now() < cached.until)
            .map(|cached| cached.answer.clone())
    }

    fn remember(&self, key: [u8; 32], answer: Arc<Introspected>) {
        let mut ttl = self.settings.cache_ttl;
        if answer.active {
            // Never past the token's own expiry.
            let left = answer
                .exp
                .map(|exp| exp.saturating_sub(jsonwebtoken::get_current_timestamp()))
                .unwrap_or(0);
            ttl = ttl.min(Duration::from_secs(left));
        }
        if ttl.is_zero() || self.settings.cache_max_entries == 0 {
            return;
        }
        let now = Instant::now();
        let mut cache = self.cache.lock();
        if cache.len() >= self.settings.cache_max_entries {
            cache.retain(|_, cached| now < cached.until);
            if cache.len() >= self.settings.cache_max_entries {
                // Still full of live answers (a flood of distinct tokens):
                // start over rather than grow.
                cache.clear();
            }
        }
        cache.insert(
            key,
            Cached {
                until: now + ttl,
                answer,
            },
        );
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

    #[cfg(test)]
    pub(super) fn cached_answers(&self) -> usize {
        self.cache.lock().len()
    }
}
