//! Resolving the `auth` section ([`Config::auth_settings`]): which schemes
//! the public API runs, with what, or why the config cannot start. A file
//! without the section resolves to what the API always did (`docs/auth.md`).

use std::path::PathBuf;
use std::time::Duration;

use jsonwebtoken::Algorithm;

use super::{Config, ConfigProblem};

/// The placeholder `auth.hydra.region_scope_template` must contain.
pub const REGION_SCOPE_PLACEHOLDER: &str = "{region}";

/// The public API's authentication, resolved from the config. Both schemes
/// `None` is open mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthSettings {
    pub simple_jwt: Option<SimpleJwtSettings>,
    pub hydra: Option<HydraSettings>,
    /// `auth.simple_jwt.enabled` is absent: simple JWT was derived from
    /// `database.enabled` and the signing key, as before the setting.
    pub simple_jwt_derived: bool,
}

/// Simple JWT: the HS256 signing key (the users database is
/// `AppState::db`, required whenever this is on).
#[derive(Clone, PartialEq, Eq)]
pub struct SimpleJwtSettings {
    pub signing_key: String,
}

impl std::fmt::Debug for SimpleJwtSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SimpleJwtSettings")
            .field("signing_key", &"<redacted>")
            .finish()
    }
}

/// Hydra access-token validation, every value checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydraSettings {
    pub issuer: String,
    pub jwks_url: String,
    pub audience: Vec<String>,
    pub required_scopes: Vec<String>,
    /// Contains [`REGION_SCOPE_PLACEHOLDER`] when set.
    pub region_scope_template: Option<String>,
    /// The accepted `client_id`s; empty: any client.
    pub allowed_client_ids: Vec<String>,
    pub algorithms: Vec<Algorithm>,
    pub jwks_cache_path: Option<PathBuf>,
    pub jwks_refresh_interval: Duration,
    pub jwks_min_refresh_interval: Duration,
    pub jwks_timeout: Duration,
}

impl AuthSettings {
    /// Neither scheme is on: every authenticated route is public.
    pub fn is_open(&self) -> bool {
        self.simple_jwt.is_none() && self.hydra.is_none()
    }

    /// One line for the startup log.
    pub fn describe(&self) -> String {
        if self.is_open() {
            return "Public API auth: OPEN MODE (no scheme enabled): every /api route and \
                    /image/{server}/mysekai are reachable without a token"
                .to_string();
        }
        let simple = match (&self.simple_jwt, self.simple_jwt_derived) {
            (Some(_), true) => {
                "on (x-haruki-sekai-token, users database; derived from \
                                database.enabled and the signing key)"
            }
            (Some(_), false) => "on (x-haruki-sekai-token, users database)",
            (None, _) => "off",
        };
        let hydra = match &self.hydra {
            Some(hydra) => format!(
                "on (Authorization: Bearer; issuer {}, keys from {})",
                hydra.issuer, hydra.jwks_url
            ),
            None => "off".to_string(),
        };
        format!("Public API auth: simple JWT {simple}; Hydra {hydra}")
    }
}

impl Config {
    /// The public API's authentication (`auth`). An error lists every
    /// problem of a scheme that is enabled but cannot work; the API refuses
    /// to start on it, `strict_config` or not (a misconfigured scheme must
    /// never quietly fall back to open mode).
    pub fn auth_settings(&self) -> Result<AuthSettings, Vec<ConfigProblem>> {
        let mut problems = Vec::new();
        let mut problem = |path: &str, message: String| {
            problems.push(ConfigProblem {
                path: path.to_string(),
                message,
            })
        };
        let key = &self.backend.sekai_user_jwt_signing_key;
        let simple_jwt = match self.auth.simple_jwt.enabled {
            // As before the setting: both the users database and the key.
            None => (self.database.enabled && !key.is_empty()).then(|| SimpleJwtSettings {
                signing_key: key.clone(),
            }),
            Some(false) => None,
            Some(true) => {
                if key.is_empty() {
                    problem(
                        "backend.sekai_user_jwt_signing_key",
                        "is empty while auth.simple_jwt.enabled is true".to_string(),
                    );
                }
                if !self.database.enabled {
                    problem(
                        "database.enabled",
                        "is false while auth.simple_jwt.enabled is true: simple JWT grants \
                         come from the users database"
                            .to_string(),
                    );
                } else if self.database.dsn.trim().is_empty() {
                    problem(
                        "database.dsn",
                        "is empty while auth.simple_jwt.enabled is true".to_string(),
                    );
                }
                Some(SimpleJwtSettings {
                    signing_key: key.clone(),
                })
            }
        };
        let hydra = self
            .auth
            .hydra
            .enabled
            .then(|| self.hydra_settings(&mut problem));
        if !problems.is_empty() {
            return Err(problems);
        }
        Ok(AuthSettings {
            simple_jwt,
            hydra,
            simple_jwt_derived: self.auth.simple_jwt.enabled.is_none(),
        })
    }

    fn hydra_settings(&self, problem: &mut impl FnMut(&str, String)) -> HydraSettings {
        let hydra = &self.auth.hydra;
        let issuer = hydra.issuer.trim().to_string();
        if issuer.is_empty() {
            problem(
                "auth.hydra.issuer",
                "is empty while auth.hydra.enabled is true".to_string(),
            );
        } else if !is_http_url(&issuer) {
            problem(
                "auth.hydra.issuer",
                format!("'{issuer}' is not an http(s) URL"),
            );
        }
        let jwks_url = match hydra.jwks_url.trim() {
            "" if issuer.is_empty() => String::new(),
            "" => format!("{}/.well-known/jwks.json", issuer.trim_end_matches('/')),
            url => url.to_string(),
        };
        if !jwks_url.is_empty() && !is_http_url(&jwks_url) {
            problem(
                "auth.hydra.jwks_url",
                format!("'{jwks_url}' is not an http(s) URL"),
            );
        }
        let audience = trimmed(&hydra.audience);
        let required_scopes = trimmed(&hydra.required_scopes);
        let template = hydra.region_scope_template.trim();
        let region_scope_template = if template.is_empty() {
            None
        } else {
            if !template.contains(REGION_SCOPE_PLACEHOLDER) {
                problem(
                    "auth.hydra.region_scope_template",
                    format!(
                        "'{template}' has no {REGION_SCOPE_PLACEHOLDER}: every region would need \
                         the same scope (use required_scopes for that)"
                    ),
                );
            }
            Some(template.to_string())
        };
        let allowed_client_ids = trimmed(&hydra.allowed_client_ids);
        if audience.is_empty()
            && required_scopes.is_empty()
            && region_scope_template.is_none()
            && allowed_client_ids.is_empty()
        {
            problem(
                "auth.hydra",
                "sets none of audience, required_scopes, region_scope_template and \
                 allowed_client_ids: every token the issuer signs, for any client, would be \
                 accepted"
                    .to_string(),
            );
        }
        let mut algorithms = Vec::new();
        for name in &hydra.algorithms {
            match parse_algorithm(name) {
                Some(algorithm) if !algorithms.contains(&algorithm) => algorithms.push(algorithm),
                Some(_) => {}
                None => problem(
                    "auth.hydra.algorithms",
                    format!(
                        "'{name}' is not an accepted signature algorithm (RS256, RS384, RS512, \
                         PS256, PS384, PS512, ES256, ES384)"
                    ),
                ),
            }
        }
        if hydra.algorithms.is_empty() {
            problem(
                "auth.hydra.algorithms",
                "is empty: no token could be accepted".to_string(),
            );
        }
        for (path, value) in [
            ("auth.hydra.jwks_refresh_secs", hydra.jwks_refresh_secs),
            (
                "auth.hydra.jwks_min_refresh_secs",
                hydra.jwks_min_refresh_secs,
            ),
            ("auth.hydra.jwks_timeout_secs", hydra.jwks_timeout_secs),
        ] {
            if value == 0 {
                problem(path, "must be at least 1".to_string());
            }
        }
        let cache = hydra.jwks_cache_path.trim();
        HydraSettings {
            issuer,
            jwks_url,
            audience,
            required_scopes,
            region_scope_template,
            allowed_client_ids,
            algorithms,
            jwks_cache_path: (!cache.is_empty()).then(|| PathBuf::from(cache)),
            jwks_refresh_interval: Duration::from_secs(hydra.jwks_refresh_secs),
            jwks_min_refresh_interval: Duration::from_secs(hydra.jwks_min_refresh_secs),
            jwks_timeout: Duration::from_secs(hydra.jwks_timeout_secs),
        }
    }
}

fn trimmed(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .collect()
}

fn is_http_url(value: &str) -> bool {
    reqwest::Url::parse(value)
        .map(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some())
        .unwrap_or(false)
}

/// The asymmetric algorithms a Hydra token may be signed with. HMAC (a
/// shared secret) and `none` are never accepted.
fn parse_algorithm(name: &str) -> Option<Algorithm> {
    Some(match name.trim().to_ascii_uppercase().as_str() {
        "RS256" => Algorithm::RS256,
        "RS384" => Algorithm::RS384,
        "RS512" => Algorithm::RS512,
        "PS256" => Algorithm::PS256,
        "PS384" => Algorithm::PS384,
        "PS512" => Algorithm::PS512,
        "ES256" => Algorithm::ES256,
        "ES384" => Algorithm::ES384,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(yaml: &str) -> Config {
        serde_yaml::from_str(yaml).unwrap()
    }

    const USERS_DB: &str = "database: {enabled: true, dsn: 'sqlite::memory:'}\n";
    const KEY: &str = "backend: {sekai_user_jwt_signing_key: s3cret-value}\n";
    const HYDRA: &str = "auth:\n  hydra:\n    enabled: true\n    issuer: https://portal.example/\n    audience: sekai-api\n";

    fn paths(problems: Vec<ConfigProblem>) -> Vec<String> {
        problems.into_iter().map(|p| p.path).collect()
    }

    // Without an `auth` section the API runs as it always did: simple JWT
    // exactly when both the users database and the signing key are set.
    #[test]
    fn legacy_configs_derive_todays_behaviour() {
        for (yaml, simple) in [
            (format!("{KEY}{USERS_DB}"), true),
            (KEY.to_string(), false),
            (format!("backend: {{}}\n{USERS_DB}"), false),
            ("backend: {}\n".to_string(), false),
            // An empty key is no key.
            (
                format!("backend: {{sekai_user_jwt_signing_key: ''}}\n{USERS_DB}"),
                false,
            ),
        ] {
            let settings = config(&yaml).auth_settings().unwrap();
            assert_eq!(settings.simple_jwt.is_some(), simple, "{yaml}");
            assert!(settings.hydra.is_none());
            assert!(settings.simple_jwt_derived);
            assert_eq!(settings.is_open(), !simple);
            if simple {
                assert_eq!(settings.simple_jwt.unwrap().signing_key, "s3cret-value");
            }
        }
        // An `auth` section that only configures Hydra leaves simple JWT
        // derived, so adding Hydra never switches simple JWT off.
        let settings = config(&format!("{KEY}{USERS_DB}{HYDRA}"))
            .auth_settings()
            .unwrap();
        assert!(settings.simple_jwt.is_some() && settings.hydra.is_some());
        assert!(settings.simple_jwt_derived);
    }

    #[test]
    fn simple_jwt_switch_overrides_the_derivation() {
        let off = config(&format!(
            "{KEY}{USERS_DB}auth: {{simple_jwt: {{enabled: false}}}}\n"
        ))
        .auth_settings()
        .unwrap();
        assert!(off.is_open());
        assert!(!off.simple_jwt_derived);

        let on = config(&format!(
            "{KEY}{USERS_DB}auth: {{simple_jwt: {{enabled: true}}}}\n"
        ))
        .auth_settings()
        .unwrap();
        assert!(on.simple_jwt.is_some());
        assert!(!on.simple_jwt_derived);
    }

    // Enabled but unusable is a startup error, never open mode.
    #[test]
    fn enabled_simple_jwt_without_key_or_database_is_an_error() {
        let on = "auth: {simple_jwt: {enabled: true}}\n";
        assert_eq!(
            paths(
                config(&format!("backend: {{}}\n{on}"))
                    .auth_settings()
                    .unwrap_err()
            ),
            ["backend.sekai_user_jwt_signing_key", "database.enabled"]
        );
        assert_eq!(
            paths(
                config(&format!("{KEY}database: {{enabled: true}}\n{on}"))
                    .auth_settings()
                    .unwrap_err()
            ),
            ["database.dsn"]
        );
    }

    #[test]
    fn hydra_defaults_and_derived_jwks_url() {
        let settings = config(&format!("backend: {{}}\n{HYDRA}"))
            .auth_settings()
            .unwrap();
        assert!(settings.simple_jwt.is_none());
        let hydra = settings.hydra.unwrap();
        assert_eq!(hydra.issuer, "https://portal.example/");
        assert_eq!(
            hydra.jwks_url,
            "https://portal.example/.well-known/jwks.json"
        );
        assert_eq!(hydra.audience, ["sekai-api"]);
        assert!(hydra.required_scopes.is_empty());
        assert_eq!(hydra.region_scope_template, None);
        assert!(hydra.allowed_client_ids.is_empty());
        assert_eq!(hydra.algorithms, [Algorithm::RS256, Algorithm::ES256]);
        assert_eq!(
            hydra.jwks_cache_path,
            Some(PathBuf::from("Data/auth/hydra_jwks.json"))
        );
        assert_eq!(hydra.jwks_refresh_interval, Duration::from_secs(300));
        assert_eq!(hydra.jwks_min_refresh_interval, Duration::from_secs(30));
        assert_eq!(hydra.jwks_timeout, Duration::from_secs(5));
    }

    #[test]
    fn hydra_takes_every_setting() {
        let settings = config(
            "backend: {}\nauth:\n  hydra:\n    enabled: true\n    issuer: https://portal.example\n    \
             jwks_url: http://10.0.0.1:4444/.well-known/jwks.json\n    audience: [a, b]\n    \
             required_scopes: sekai\n    region_scope_template: 'sekai:{region}'\n    \
             allowed_client_ids: [' bot ', '', cloud]\n    algorithms: [es256]\n    jwks_cache_path: ''\n    jwks_refresh_secs: 60\n    \
             jwks_min_refresh_secs: 5\n    jwks_timeout_secs: 2\n",
        )
        .auth_settings()
        .unwrap();
        let hydra = settings.hydra.unwrap();
        assert_eq!(hydra.jwks_url, "http://10.0.0.1:4444/.well-known/jwks.json");
        assert_eq!(hydra.audience, ["a", "b"]);
        assert_eq!(hydra.required_scopes, ["sekai"]);
        assert_eq!(
            hydra.region_scope_template.as_deref(),
            Some("sekai:{region}")
        );
        assert_eq!(hydra.allowed_client_ids, ["bot", "cloud"]);
        assert_eq!(hydra.algorithms, [Algorithm::ES256]);
        assert_eq!(hydra.jwks_cache_path, None);
        assert_eq!(hydra.jwks_refresh_interval, Duration::from_secs(60));
        assert_eq!(hydra.jwks_min_refresh_interval, Duration::from_secs(5));
        assert_eq!(hydra.jwks_timeout, Duration::from_secs(2));
    }

    #[test]
    fn misconfigured_hydra_is_an_error() {
        let problems = config(
            "backend: {}\nauth:\n  hydra:\n    enabled: true\n    jwks_url: not-a-url\n    \
             region_scope_template: sekai\n    algorithms: [HS256, RS256]\n    \
             jwks_timeout_secs: 0\n",
        )
        .auth_settings()
        .unwrap_err();
        assert_eq!(
            paths(problems),
            [
                "auth.hydra.issuer",
                "auth.hydra.jwks_url",
                "auth.hydra.region_scope_template",
                "auth.hydra.algorithms",
                "auth.hydra.jwks_timeout_secs",
            ]
        );
        // Nothing restricts the tokens: any client of the issuer would pass.
        let problems = config(
            "backend: {}\nauth:\n  hydra:\n    enabled: true\n    issuer: https://portal.example/\n",
        )
        .auth_settings()
        .unwrap_err();
        assert_eq!(paths(problems), ["auth.hydra"]);
        // Restricting the clients is a restriction too (a single string
        // works as for the other lists).
        let settings = config(
            "backend: {}\nauth:\n  hydra:\n    enabled: true\n    issuer: https://portal.example/\n    \
             allowed_client_ids: bot-client\n",
        )
        .auth_settings()
        .unwrap();
        assert_eq!(settings.hydra.unwrap().allowed_client_ids, ["bot-client"]);
        let problems = config(
            "backend: {}\nauth:\n  hydra:\n    enabled: true\n    issuer: https://portal.example/\n    \
             audience: a\n    algorithms: []\n",
        )
        .auth_settings()
        .unwrap_err();
        assert_eq!(paths(problems), ["auth.hydra.algorithms"]);
        // A disabled Hydra section is not checked.
        assert!(
            config("backend: {}\nauth: {hydra: {enabled: false, issuer: x}}\n")
                .auth_settings()
                .unwrap()
                .is_open()
        );
    }

    #[test]
    fn describe_names_open_mode_and_each_scheme() {
        let open = config("backend: {}\n").auth_settings().unwrap();
        assert!(open.describe().contains("OPEN MODE"));
        let both = config(&format!("{KEY}{USERS_DB}{HYDRA}"))
            .auth_settings()
            .unwrap();
        let line = both.describe();
        assert!(line.contains("simple JWT on"), "{line}");
        assert!(line.contains("Hydra on"), "{line}");
        assert!(
            !line.contains("s3cret-value"),
            "never the signing key: {line}"
        );
        assert!(!format!("{both:?}").contains("s3cret-value"));
    }
}
