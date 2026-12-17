//! Every `/internal` path, and the [`Capability`] each endpoint requires.
//! Route templates (`{server}`) are axum's syntax.

use crate::Capability;

pub const SEKAI_API: &str = "/internal/sekai-api";
pub const SEKAI_IMAGE: &str = "/internal/sekai-image";
pub const LOGIN_PROBE: &str = "/internal/login-probe";
pub const GAME_STREAM: &str = "/internal/game-stream";
pub const APP_IDENTITY: &str = "/internal/app-identity";
pub const ACCOUNTS: &str = "/internal/accounts";
pub const EGRESS: &str = "/internal/egress";
pub const MASTER_VERSION: &str = "/internal/master/{server}/version";
pub const MASTER_BUNDLE: &str = "/internal/master/{server}/bundle";
pub const MASTER_MANIFEST: &str = "/internal/master/{server}/manifest";
pub const MASTER_UPDATED: &str = "/internal/master-updated";
/// Prometheus scrape route; gated by the same tokens (capability `metrics`).
pub const METRICS: &str = "/metrics";

/// `GET /internal/master/{server}/version` for one region.
pub fn master_version(server: &str) -> String {
    MASTER_VERSION.replace("{server}", server)
}

/// `GET /internal/master/{server}/bundle` for one region.
pub fn master_bundle(server: &str) -> String {
    MASTER_BUNDLE.replace("{server}", server)
}

/// `GET /internal/master/{server}/manifest` for one region.
pub fn master_manifest(server: &str) -> String {
    MASTER_MANIFEST.replace("{server}", server)
}

/// Every endpoint of an API node gated by [`crate::InternalAuth`]: method,
/// route template and the capability whose token (or the legacy
/// `internal_token`) it accepts. The API router builds its `/internal`
/// routes and their capability groups from this list (`/metrics` is served
/// separately but gated the same way); the table in
/// `docs/internal-protocol.md` mirrors it.
pub const ENDPOINTS: &[(&str, &str, Capability)] = &[
    ("POST", SEKAI_API, Capability::GameRelay),
    ("POST", SEKAI_IMAGE, Capability::GameRelay),
    ("POST", LOGIN_PROBE, Capability::GameRelay),
    ("POST", GAME_STREAM, Capability::GameRelay),
    ("POST", ACCOUNTS, Capability::AccountPush),
    ("POST", APP_IDENTITY, Capability::AppIdentity),
    ("GET", MASTER_VERSION, Capability::MasterRead),
    ("GET", MASTER_BUNDLE, Capability::MasterRead),
    ("GET", MASTER_MANIFEST, Capability::MasterRead),
    ("POST", MASTER_UPDATED, Capability::MasterNotify),
    ("GET", EGRESS, Capability::EgressAdmin),
    ("PUT", EGRESS, Capability::EgressAdmin),
    ("GET", METRICS, Capability::Metrics),
];

/// The capability an endpoint requires (`None` for a path that is not one).
pub fn capability_of(method: &str, route: &str) -> Option<Capability> {
    ENDPOINTS
        .iter()
        .find(|(m, r, _)| *m == method && *r == route)
        .map(|(_, _, capability)| *capability)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_paths_fill_the_template() {
        assert_eq!(master_version("jp"), "/internal/master/jp/version");
        assert_eq!(master_bundle("cn"), "/internal/master/cn/bundle");
        assert_eq!(master_manifest("kr"), "/internal/master/kr/manifest");
    }

    #[test]
    fn every_capability_gates_at_least_one_endpoint() {
        for capability in Capability::ALL {
            assert!(
                ENDPOINTS.iter().any(|(_, _, c)| *c == capability),
                "{capability:?}"
            );
        }
        assert_eq!(capability_of("PUT", EGRESS), Some(Capability::EgressAdmin));
        assert_eq!(capability_of("DELETE", EGRESS), None);
    }
}
