//! Hydra OAuth2: `Authorization: Bearer <JWT access token>` validated
//! locally against the issuer's signing keys ([`JwksStore`]): signature
//! (RS/PS/ES, as configured), `iss`, `exp` (required), `nbf`, `aud` (when
//! configured), that it is an access token and not an ID token
//! ([`HydraClaims::id_token_reason`]), the allowed clients, the required
//! scopes and the per-region scope. With `introspection` on, a token that is
//! not a JWT is asked about at the introspection endpoint
//! ([`Introspector`]) and its answer goes through the same checks.

use std::sync::Arc;

use axum::http::StatusCode;
use futures::future::BoxFuture;
use jsonwebtoken::{decode, decode_header, Validation};
use serde::Deserialize;

use super::introspection::{Introspected, Introspector};
use super::jwks::{JwksStatus, JwksStore};
use super::{auth_failure, AuthFailure, AuthScheme, AuthUser, Authenticator};
use crate::config::HydraSettings;
use crate::config::REGION_SCOPE_PLACEHOLDER;

/// The claims a Hydra access token is checked on (the registered ones are
/// checked by the decoder).
#[derive(Debug, Deserialize)]
struct HydraClaims {
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    client_id: Option<String>,
    /// Hydra's scope claim: a list (or, from other servers, a string).
    #[serde(default)]
    scp: Option<ScopeClaim>,
    /// RFC 9068 `scope`: space-separated.
    #[serde(default)]
    scope: Option<ScopeClaim>,
    /// OpenID Connect ID-token claims: an access token never has them.
    #[serde(default)]
    nonce: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    at_hash: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    c_hash: Option<serde::de::IgnoredAny>,
}

/// The header `typ` values of a JWT access token: Hydra's `JWT` and RFC
/// 9068's `at+jwt` (compared case-insensitively, with or without the
/// `application/` prefix). Absent is accepted too.
const ACCESS_TOKEN_TYPES: [&str; 2] = ["jwt", "at+jwt"];

/// How much of a refused `typ` the refusal (and its log line) quotes: the
/// header is unverified, so its length is the caller's choice.
const MAX_QUOTED_TYPE_CHARS: usize = 32;

/// Why a token header's `typ` is not an access token's, if it is not.
fn token_type_reason(typ: Option<&str>) -> Option<String> {
    let typ = typ?;
    let lower = typ.to_ascii_lowercase();
    let bare = lower.strip_prefix("application/").unwrap_or(&lower);
    (!ACCESS_TOKEN_TYPES.contains(&bare)).then(|| {
        let quoted: String = typ.chars().take(MAX_QUOTED_TYPE_CHARS).collect();
        let cut = if quoted.len() < typ.len() { "..." } else { "" };
        format!("token type {quoted:?}{cut} is not an access token")
    })
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ScopeClaim {
    List(Vec<String>),
    Text(String),
}

impl ScopeClaim {
    fn contains(&self, wanted: &str) -> bool {
        match self {
            ScopeClaim::List(scopes) => scopes.iter().any(|scope| scope == wanted),
            ScopeClaim::Text(scopes) => scopes.split_ascii_whitespace().any(|s| s == wanted),
        }
    }
}

impl HydraClaims {
    /// Why this is not an access token, if it is not. An OpenID Connect ID
    /// token is signed with the same keys and, when the audience equals a
    /// client id, would pass every other check: it never carries
    /// `client_id` (Hydra puts the client in `aud`) and may carry `nonce`,
    /// `at_hash` or `c_hash`, which an access token never has.
    fn id_token_reason(&self) -> Option<&'static str> {
        if self.nonce.is_some() || self.at_hash.is_some() || self.c_hash.is_some() {
            return Some("an ID token is not an access token");
        }
        if self.client_id.as_deref().is_none_or(str::is_empty) {
            return Some("no client_id (not an access token)");
        }
        None
    }

    fn has_scope(&self, wanted: &str) -> bool {
        [&self.scp, &self.scope]
            .into_iter()
            .flatten()
            .any(|claim| claim.contains(wanted))
    }
}

pub struct HydraAuthenticator {
    settings: HydraSettings,
    jwks: Arc<JwksStore>,
    /// `Some` with `introspection` on.
    introspector: Option<Introspector>,
}

impl HydraAuthenticator {
    /// An authenticator with no key loaded yet: call [`Self::start`].
    pub fn new(settings: HydraSettings) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(settings.jwks_timeout)
            .connect_timeout(settings.jwks_timeout)
            .build()?;
        let jwks = Arc::new(JwksStore::new(
            settings.jwks_url.clone(),
            http,
            settings.jwks_timeout,
            settings.jwks_cache_path.clone(),
            settings.jwks_min_refresh_interval,
        ));
        let introspector = settings
            .introspection
            .clone()
            .map(Introspector::new)
            .transpose()?;
        Ok(Self {
            settings,
            jwks,
            introspector,
        })
    }

    /// Load the disk cache, fetch the keys once (bounded by the fetch
    /// timeout; a failure is logged, never fatal: the issuer may be down
    /// while this node starts) and schedule the refreshes.
    pub async fn start(&self) {
        self.jwks.load_disk_cache().await;
        if self.jwks.refresh().await.is_err() && !self.jwks.has_keys() {
            tracing::error!(
                "Hydra JWKS: no signing key available (fetch from {} failed, no disk cache): \
                 Bearer tokens are refused with 503 until a fetch works (retried every {} s)",
                self.settings.jwks_url,
                self.settings.jwks_min_refresh_interval.as_secs()
            );
        }
        self.jwks.spawn_refresh(self.settings.jwks_refresh_interval);
    }

    #[cfg(test)]
    pub(super) fn introspector(&self) -> Option<&Introspector> {
        self.introspector.as_ref()
    }

    pub fn jwks(&self) -> &Arc<JwksStore> {
        &self.jwks
    }

    pub fn status(&self) -> JwksStatus {
        self.jwks.status()
    }

    async fn authorize(&self, token: &str, server: &str) -> Result<AuthUser, AuthFailure> {
        let invalid = |reason: String| {
            tracing::warn!("Hydra token refused: {}", reason);
            auth_failure(StatusCode::UNAUTHORIZED, format!("Invalid token: {reason}"))
        };
        let header = match decode_header(token) {
            Ok(header) => header,
            // Not a JWT: an opaque token, when the issuer can be asked.
            Err(_) if self.introspector.is_some() => {
                return self.authorize_opaque(token, server).await;
            }
            Err(e) => return Err(invalid(e.to_string())),
        };
        if let Some(reason) = token_type_reason(header.typ.as_deref()) {
            return Err(invalid(reason));
        }
        if !self.settings.algorithms.contains(&header.alg) {
            return Err(invalid(format!("algorithm {:?} not accepted", header.alg)));
        }
        let kid = header
            .kid
            .filter(|kid| !kid.is_empty())
            .ok_or_else(|| invalid("no key id (kid)".to_string()))?;
        let key = match self.jwks.key(&kid) {
            Some(key) => key,
            None => {
                // A rotated key: fetch the set again (rate-limited).
                self.jwks.refresh_if_due().await;
                match self.jwks.key(&kid) {
                    Some(key) => key,
                    None if !self.jwks.has_keys() => {
                        return Err(auth_failure(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Token signing keys unavailable",
                        ))
                    }
                    None => return Err(invalid("unknown signing key".to_string())),
                }
            }
        };
        if key.algorithm.is_some_and(|alg| alg != header.alg) || key.family != header.alg.family() {
            return Err(invalid(
                "algorithm does not match the signing key".to_string(),
            ));
        }
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.settings.issuer]);
        validation.validate_nbf = true;
        validation.leeway = self.settings.leeway.as_secs();
        if self.settings.audience.is_empty() {
            validation.validate_aud = false;
            validation.set_required_spec_claims(&["exp", "iss"]);
        } else {
            validation.set_audience(&self.settings.audience);
            validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        }
        let claims = decode::<HydraClaims>(token, &key.key, &validation)
            .map_err(|e| invalid(e.to_string()))?
            .claims;
        self.check_access(claims, server)
    }

    /// An opaque token: the introspection endpoint's answer, checked for
    /// what a JWT's decoder checks (active, an access token, `iss`, `exp`,
    /// `nbf`, `aud`, with the same leeway and refusal texts), then like a
    /// JWT's claims ([`Self::check_access`]).
    async fn authorize_opaque(&self, token: &str, server: &str) -> Result<AuthUser, AuthFailure> {
        let invalid = |reason: &str| {
            tracing::warn!("Hydra token refused: {}", reason);
            auth_failure(StatusCode::UNAUTHORIZED, format!("Invalid token: {reason}"))
        };
        let Some(introspector) = &self.introspector else {
            return Err(invalid("not a JWT"));
        };
        if !introspector.may_be_issued(token) {
            // Not the issuer's token format: refused unasked.
            return Err(invalid("not a JWT nor an opaque token of the issuer"));
        }
        let answer = introspector.introspect(token).await.map_err(|e| {
            tracing::error!("Hydra token introspection failed: {}", e.0);
            auth_failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "Token introspection unavailable",
            )
        })?;
        if let Some(reason) = self.introspection_reason(&answer) {
            return Err(invalid(reason));
        }
        self.check_access(
            HydraClaims {
                sub: answer.sub.clone(),
                client_id: answer.client_id.clone(),
                scp: None,
                scope: answer.scope.clone().map(ScopeClaim::Text),
                nonce: None,
                at_hash: None,
                c_hash: None,
            },
            server,
        )
    }

    /// Why an introspection answer is refused before its claims are
    /// looked at, if it is.
    fn introspection_reason(&self, answer: &Introspected) -> Option<&'static str> {
        if !answer.active {
            return Some("token is not active");
        }
        if answer
            .token_use
            .as_deref()
            .is_some_and(|token_use| token_use != "access_token")
        {
            return Some("not an access token");
        }
        if answer
            .iss
            .as_deref()
            .is_some_and(|iss| iss != self.settings.issuer)
        {
            return Some("InvalidIssuer");
        }
        let now = jsonwebtoken::get_current_timestamp();
        let leeway = self.settings.leeway.as_secs();
        match answer.exp {
            None => return Some("Missing required claim: exp"),
            Some(exp) if exp < now.saturating_sub(leeway) => return Some("ExpiredSignature"),
            Some(_) => {}
        }
        if answer
            .nbf
            .is_some_and(|nbf| nbf > now.saturating_add(leeway))
        {
            return Some("ImmatureSignature");
        }
        if !self.settings.audience.is_empty() {
            match &answer.aud {
                None => return Some("Missing required claim: aud"),
                Some(aud) if !self.settings.audience.iter().any(|a| aud.contains(a)) => {
                    return Some("InvalidAudience")
                }
                Some(_) => {}
            }
        }
        None
    }

    /// The checks after the issuer vouched for the token (its signature, or
    /// its introspection answer): an access token, an allowed client, the
    /// required scopes and the region's scope.
    fn check_access(&self, claims: HydraClaims, server: &str) -> Result<AuthUser, AuthFailure> {
        let invalid = |reason: String| {
            tracing::warn!("Hydra token refused: {}", reason);
            auth_failure(StatusCode::UNAUTHORIZED, format!("Invalid token: {reason}"))
        };
        if let Some(reason) = claims.id_token_reason() {
            return Err(invalid(reason.to_string()));
        }
        let client_id = claims.client_id.as_deref().unwrap_or_default();
        if !self.settings.allowed_client_ids.is_empty()
            && !self
                .settings
                .allowed_client_ids
                .iter()
                .any(|allowed| allowed == client_id)
        {
            tracing::warn!(
                "Hydra token of the client {} refused: not allowed",
                client_id
            );
            return Err(auth_failure(StatusCode::FORBIDDEN, "Client not allowed"));
        }
        if let Some(missing) = self
            .settings
            .required_scopes
            .iter()
            .find(|scope| !claims.has_scope(scope))
        {
            tracing::warn!("Hydra token without the required scope {}", missing);
            return Err(auth_failure(StatusCode::FORBIDDEN, "Insufficient scope"));
        }
        if let Some(template) = &self.settings.region_scope_template {
            let scope = template.replace(REGION_SCOPE_PLACEHOLDER, server);
            if server.is_empty() || !claims.has_scope(&scope) {
                return Err(auth_failure(
                    StatusCode::FORBIDDEN,
                    "Not authorized for this server",
                ));
            }
        }
        let id = claims
            .sub
            .filter(|sub| !sub.is_empty())
            .or(claims.client_id)
            .unwrap_or_default();
        tracing::debug!("Hydra token of {} authorized for server {}", id, server);
        Ok(AuthUser {
            id,
            credential: String::new(),
        })
    }
}

impl Authenticator for HydraAuthenticator {
    fn scheme(&self) -> AuthScheme {
        AuthScheme::Hydra
    }

    fn authenticate<'a>(
        &'a self,
        token: &'a str,
        server: &'a str,
    ) -> BoxFuture<'a, Result<AuthUser, AuthFailure>> {
        Box::pin(self.authorize(token, server))
    }
}
