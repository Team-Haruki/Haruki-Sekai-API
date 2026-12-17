//! What differs between the publisher protocol families: CP (JP, EN) and
//! Nuverse (TW, KR, CN). A region's family is a fact of the region
//! ([`ServerRegion::family`]); [`for_region`] gives its [`Protocol`].
//!
//! Every family-specific decision of the service (login request and
//! response, version metadata, master data source, API path variants, image
//! access, response restoration, account file format, version file merge)
//! is a method here. Code elsewhere asks the region's protocol and never
//! branches on the family itself, so a new family or a protocol revision is
//! one implementation, not an audit of every call site.
//!
//! The methods describe requests and decisions; sending stays with the
//! client and its `GameTransport`, so the bytes on the wire are built in one
//! place (`sekai_client/tests/protocol_wire.rs` pins them per family).

use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::config::{ProtocolFamily, ServerRegion};
use crate::error::AppError;
use sekai_internal::ImageKind;

use super::account::AccountType;
use super::nuverse_schema::NuverseSchemaStore;
use super::sekai_client::LoginResponse;

/// The login request of a family: method and path below the API URL (the
/// body is the account's login payload, sent the same way by both).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginRequest {
    pub method: reqwest::Method,
    pub path: String,
}

/// Where a family's master data comes from and what announces a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MasterSource {
    /// The login lists the master splits (`suiteMasterSplitPath`), read from
    /// the game API with a session; a newer `dataVersion` announces an update.
    ApiSplits,
    /// One encrypted blob per `cdnVersion` on the region's master data CDN
    /// (`nuverse_master_data_url`); a higher `cdnVersion` announces an update.
    Cdn,
}

/// One payload of a master update: a split on the game API or the CDN blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MasterPayload {
    /// A game API path (below `/api`, with its leading `/`).
    ApiPath(String),
    /// The CDN URL of the blob.
    CdnUrl(String),
}

/// Everything that differs between the protocol families. Implemented by
/// [`Cp`] and [`Nuverse`]; get a region's with [`for_region`].
pub trait Protocol: Send + Sync {
    fn family(&self) -> ProtocolFamily;

    // Accounts ---------------------------------------------------------------

    /// Parse one account object of an account file (`log_prefix` names the
    /// file and index in the warnings). `None` for an unusable object.
    fn parse_account(&self, value: JsonValue, log_prefix: &str) -> Option<AccountType>;

    /// Whether an account needs its user id before its first login: the CP
    /// login path names the user, a Nuverse login reports it.
    fn login_needs_user_id(&self) -> bool;

    /// Whether the external account provider serves this family.
    fn supports_account_provider(&self) -> bool;

    // Login ------------------------------------------------------------------

    /// The login request for the account `user_id`.
    fn login_request(&self, user_id: &str) -> LoginRequest;

    /// The user id a session login (not a Provider credential login) reports
    /// for its account, when the session must take it.
    fn login_user_id<'a>(&self, login: &'a LoginResponse) -> Option<&'a str>;

    /// Whether a login reports the data/asset versions itself, so a 426
    /// recovery can adopt them without reading the login metadata.
    fn login_carries_versions(&self, login: &LoginResponse) -> bool;

    /// Whether a version-check login carries all the version metadata the
    /// master updater needs; otherwise it is read from [`Self::metadata_path`].
    fn login_carries_version_metadata(&self, login: &LoginResponse) -> bool;

    /// The login metadata endpoint of the account `user_id` (Nuverse 6.4+
    /// moved the data/asset/CDN versions out of the login into it). `None`
    /// when the family has none.
    fn metadata_path(&self, user_id: &str) -> Option<String>;

    // Responses and master data ---------------------------------------------

    /// Whether API responses and master tables arrive as flat arrays to
    /// restore with the region's Nuverse schema bundle (and so whether the
    /// region loads one).
    fn uses_schema_bundle(&self) -> bool;

    /// A decoded game GET response as callers get it: restored through the
    /// schema `store` when the family uses one and the region has one,
    /// unchanged otherwise.
    fn restore_api(
        &self,
        store: Option<&NuverseSchemaStore>,
        path: &str,
        body: JsonValue,
    ) -> Result<JsonValue, AppError> {
        match store {
            Some(store) if self.uses_schema_bundle() => store.restore_api_json(path, body),
            _ => Ok(body),
        }
    }

    /// The schema store master tables are restored with: the region's, when
    /// the family uses one.
    fn master_schema(
        &self,
        store: Option<&Arc<NuverseSchemaStore>>,
    ) -> Option<Arc<NuverseSchemaStore>> {
        if self.uses_schema_bundle() {
            store.cloned()
        } else {
            None
        }
    }

    fn master_source(&self) -> MasterSource;

    /// The payloads of the master update `login` announces, in download
    /// order. `cdn_base` is the region's `nuverse_master_data_url`.
    fn master_payloads(&self, login: &LoginResponse, cdn_base: &str) -> Vec<MasterPayload>;

    /// Whether an empty `assetHash` from the game is a real value: Nuverse
    /// legitimately reports none, so it replaces the stored one; a CP's empty
    /// one is missing and keeps the stored hash.
    fn empty_asset_hash_is_valid(&self) -> bool;

    // API paths and images ---------------------------------------------------

    /// The game API path of an event's ranking border. Nuverse moved it under
    /// `/user/{userId}` with the 6.4.0 client; the old path is a 404 there.
    fn ranking_border_path(&self, event_id: &str) -> String;

    /// How a MySekai photo is read: a CP image on the API host (two content
    /// hashes), a Nuverse game call (user id and index).
    fn mysekai_photo(&self) -> ImageKind;

    /// How a MySekai housing competition thumbnail is read: a CP image on
    /// the API host with a session, a Nuverse public object.
    fn housing_thumbnail(&self) -> ImageKind;

    /// The custom profile card thumbnail image, when the family has one.
    fn profile_card_thumbnail(&self) -> Option<ImageKind>;

    /// The custom music score blob, when the family has one.
    fn music_score(&self) -> Option<ImageKind>;
}

/// The CP protocol (JP, EN).
#[derive(Debug, Clone, Copy, Default)]
pub struct Cp;

/// The Nuverse protocol (TW, KR, CN).
#[derive(Debug, Clone, Copy, Default)]
pub struct Nuverse;

/// The protocol of a family.
pub fn for_family(family: ProtocolFamily) -> &'static dyn Protocol {
    match family {
        ProtocolFamily::Cp => &Cp,
        ProtocolFamily::Nuverse => &Nuverse,
    }
}

/// The protocol a region's game server speaks.
pub fn for_region(region: ServerRegion) -> &'static dyn Protocol {
    for_family(region.family())
}

impl Protocol for Cp {
    fn family(&self) -> ProtocolFamily {
        ProtocolFamily::Cp
    }

    fn parse_account(&self, value: JsonValue, log_prefix: &str) -> Option<AccountType> {
        super::credentials::parse_cp_account(value, log_prefix)
    }

    fn login_needs_user_id(&self) -> bool {
        true
    }

    fn supports_account_provider(&self) -> bool {
        false
    }

    fn login_request(&self, user_id: &str) -> LoginRequest {
        LoginRequest {
            method: reqwest::Method::PUT,
            path: format!("/api/user/{user_id}/auth?refreshUpdatedResources=False"),
        }
    }

    fn login_user_id<'a>(&self, _login: &'a LoginResponse) -> Option<&'a str> {
        None
    }

    fn login_carries_versions(&self, _login: &LoginResponse) -> bool {
        true
    }

    fn login_carries_version_metadata(&self, _login: &LoginResponse) -> bool {
        true
    }

    fn metadata_path(&self, _user_id: &str) -> Option<String> {
        None
    }

    fn uses_schema_bundle(&self) -> bool {
        false
    }

    fn master_source(&self) -> MasterSource {
        MasterSource::ApiSplits
    }

    fn master_payloads(&self, login: &LoginResponse, _cdn_base: &str) -> Vec<MasterPayload> {
        login
            .suite_master_split_path
            .iter()
            .map(|path| {
                MasterPayload::ApiPath(if path.starts_with('/') {
                    path.clone()
                } else {
                    format!("/{path}")
                })
            })
            .collect()
    }

    fn empty_asset_hash_is_valid(&self) -> bool {
        false
    }

    fn ranking_border_path(&self, event_id: &str) -> String {
        format!("/event/{event_id}/ranking-border")
    }

    fn mysekai_photo(&self) -> ImageKind {
        ImageKind::CpMysekai
    }

    fn housing_thumbnail(&self) -> ImageKind {
        ImageKind::CpHousingThumbnail
    }

    fn profile_card_thumbnail(&self) -> Option<ImageKind> {
        Some(ImageKind::CpProfileCardThumbnail)
    }

    fn music_score(&self) -> Option<ImageKind> {
        Some(ImageKind::CpMusicScore)
    }
}

impl Protocol for Nuverse {
    fn family(&self) -> ProtocolFamily {
        ProtocolFamily::Nuverse
    }

    fn parse_account(&self, value: JsonValue, log_prefix: &str) -> Option<AccountType> {
        super::credentials::parse_nuverse_account(value, log_prefix)
    }

    fn login_needs_user_id(&self) -> bool {
        false
    }

    fn supports_account_provider(&self) -> bool {
        true
    }

    fn login_request(&self, _user_id: &str) -> LoginRequest {
        LoginRequest {
            method: reqwest::Method::POST,
            path: "/api/user/auth".to_string(),
        }
    }

    fn login_user_id<'a>(&self, login: &'a LoginResponse) -> Option<&'a str> {
        login
            .user_registration
            .as_ref()
            .map(|registration| registration.user_id.as_str())
            .filter(|user_id| !user_id.is_empty() && *user_id != "0")
    }

    /// Only before 6.4: a 6.4+ login carries no versions.
    fn login_carries_versions(&self, login: &LoginResponse) -> bool {
        !login.data_version.is_empty() && !login.asset_version.is_empty()
    }

    fn login_carries_version_metadata(&self, login: &LoginResponse) -> bool {
        !login.data_version.is_empty() && !login.asset_version.is_empty() && login.cdn_version > 0
    }

    fn metadata_path(&self, user_id: &str) -> Option<String> {
        Some(format!("/api/user/{user_id}/login"))
    }

    fn uses_schema_bundle(&self) -> bool {
        true
    }

    fn master_source(&self) -> MasterSource {
        MasterSource::Cdn
    }

    fn master_payloads(&self, login: &LoginResponse, cdn_base: &str) -> Vec<MasterPayload> {
        vec![MasterPayload::CdnUrl(format!(
            "{}/master-data-{}.info",
            cdn_base, login.cdn_version
        ))]
    }

    fn empty_asset_hash_is_valid(&self) -> bool {
        true
    }

    fn ranking_border_path(&self, event_id: &str) -> String {
        format!("/user/{{userId}}/event/{event_id}/ranking-border")
    }

    fn mysekai_photo(&self) -> ImageKind {
        ImageKind::NuverseMysekai
    }

    fn housing_thumbnail(&self) -> ImageKind {
        ImageKind::NuverseHousingThumbnail
    }

    fn profile_card_thumbnail(&self) -> Option<ImageKind> {
        None
    }

    fn music_score(&self) -> Option<ImageKind> {
        None
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn login(value: JsonValue) -> LoginResponse {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn every_region_gets_its_family_protocol() {
        for region in ServerRegion::ALL {
            let protocol = for_region(region);
            assert_eq!(protocol.family(), region.family());
            assert_eq!(
                protocol.family() == ProtocolFamily::Cp,
                matches!(region, ServerRegion::Jp | ServerRegion::En)
            );
        }
    }

    #[test]
    fn login_requests_and_metadata_paths() {
        assert_eq!(
            Cp.login_request("10"),
            LoginRequest {
                method: reqwest::Method::PUT,
                path: "/api/user/10/auth?refreshUpdatedResources=False".to_string(),
            }
        );
        assert_eq!(
            Nuverse.login_request("10"),
            LoginRequest {
                method: reqwest::Method::POST,
                path: "/api/user/auth".to_string(),
            }
        );
        assert_eq!(Cp.metadata_path("10"), None);
        assert_eq!(
            Nuverse.metadata_path("10").as_deref(),
            Some("/api/user/10/login")
        );
        assert!(Cp.login_needs_user_id() && !Nuverse.login_needs_user_id());
        assert!(!Cp.supports_account_provider() && Nuverse.supports_account_provider());
    }

    #[test]
    fn a_nuverse_login_reports_a_real_user_id_only() {
        for (registration, expected) in [
            (json!({"userRegistration": {"userId": "99"}}), Some("99")),
            (json!({"userRegistration": {"userId": 99}}), Some("99")),
            (json!({"userRegistration": {"userId": "0"}}), None),
            (json!({"userRegistration": {"userId": ""}}), None),
            (json!({"userRegistration": {}}), None),
            (json!({}), None),
        ] {
            let login = login(registration);
            assert_eq!(Nuverse.login_user_id(&login), expected);
            assert_eq!(Cp.login_user_id(&login), None);
        }
    }

    #[test]
    fn which_logins_carry_their_versions() {
        let full = login(json!({"dataVersion": "d", "assetVersion": "a", "cdnVersion": 3}));
        let no_cdn = login(json!({"dataVersion": "d", "assetVersion": "a"}));
        let no_asset = login(json!({"dataVersion": "d", "cdnVersion": 3}));
        let empty = login(json!({}));
        for login in [&full, &no_cdn, &no_asset, &empty] {
            assert!(Cp.login_carries_versions(login));
            assert!(Cp.login_carries_version_metadata(login));
        }
        assert!(Nuverse.login_carries_versions(&full));
        assert!(Nuverse.login_carries_versions(&no_cdn));
        assert!(!Nuverse.login_carries_versions(&no_asset));
        assert!(!Nuverse.login_carries_versions(&empty));
        assert!(Nuverse.login_carries_version_metadata(&full));
        assert!(!Nuverse.login_carries_version_metadata(&no_cdn));
        assert!(!Nuverse.login_carries_version_metadata(&no_asset));
        assert!(!Nuverse.login_carries_version_metadata(&empty));
    }

    #[test]
    fn master_payloads_per_family() {
        let login = login(json!({
            "suiteMasterSplitPath": ["split-a", "/split-b"],
            "cdnVersion": 42
        }));
        assert_eq!(Cp.master_source(), MasterSource::ApiSplits);
        assert_eq!(
            Cp.master_payloads(&login, "https://cdn.example"),
            [
                MasterPayload::ApiPath("/split-a".to_string()),
                MasterPayload::ApiPath("/split-b".to_string()),
            ]
        );
        assert_eq!(Nuverse.master_source(), MasterSource::Cdn);
        assert_eq!(
            Nuverse.master_payloads(&login, "https://cdn.example"),
            [MasterPayload::CdnUrl(
                "https://cdn.example/master-data-42.info".to_string()
            )]
        );
        assert!(!Cp.empty_asset_hash_is_valid() && Nuverse.empty_asset_hash_is_valid());
    }

    #[test]
    fn api_paths_and_images_per_family() {
        assert_eq!(Cp.ranking_border_path("218"), "/event/218/ranking-border");
        assert_eq!(
            Nuverse.ranking_border_path("180"),
            "/user/{userId}/event/180/ranking-border"
        );
        assert_eq!(Cp.mysekai_photo(), ImageKind::CpMysekai);
        assert_eq!(Nuverse.mysekai_photo(), ImageKind::NuverseMysekai);
        assert_eq!(Cp.housing_thumbnail(), ImageKind::CpHousingThumbnail);
        assert_eq!(
            Nuverse.housing_thumbnail(),
            ImageKind::NuverseHousingThumbnail
        );
        assert_eq!(
            Cp.profile_card_thumbnail(),
            Some(ImageKind::CpProfileCardThumbnail)
        );
        assert_eq!(Cp.music_score(), Some(ImageKind::CpMusicScore));
        assert_eq!(Nuverse.profile_card_thumbnail(), None);
        assert_eq!(Nuverse.music_score(), None);
    }

    #[test]
    fn only_nuverse_restores_through_the_schema_bundle() {
        let bundle = json!({
            "schemas": [{
                "type": "record",
                "name": "UserCard",
                "fields": [
                    {"name": "cardId", "type": "int", "msgpack_key": 0},
                    {"name": "level", "type": "int", "msgpack_key": 1}
                ]
            }],
            "api": [{
                "path": "/user/{userId}/profile",
                "fields": [{"selector": "userCard", "schema": "UserCard"}]
            }]
        });
        let store = Arc::new(
            NuverseSchemaStore::from_slice(&serde_json::to_vec(&bundle).unwrap()).unwrap(),
        );
        let body = json!({"userCard": [100, 30]});
        let path = "/user/{userId}/profile";
        assert_eq!(
            Nuverse
                .restore_api(Some(&store), path, body.clone())
                .unwrap(),
            json!({"userCard": {"cardId": 100, "level": 30}})
        );
        assert_eq!(Nuverse.restore_api(None, path, body.clone()).unwrap(), body);
        assert_eq!(
            Cp.restore_api(Some(&store), path, body.clone()).unwrap(),
            body
        );
        assert!(Cp.master_schema(Some(&store)).is_none());
        assert!(Nuverse.master_schema(None).is_none());
        assert!(Arc::ptr_eq(
            &Nuverse.master_schema(Some(&store)).unwrap(),
            &store
        ));
        assert!(!Cp.uses_schema_bundle() && Nuverse.uses_schema_bundle());
    }
}
