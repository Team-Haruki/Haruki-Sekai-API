//! What a region is on this node, apart from its accounts: its settings,
//! the protocol its game server speaks, the cipher of its payloads, its
//! schema bundle, the node's default HTTP client, and its version identity.
//!
//! A [`SekaiClient`](super::SekaiClient) is built on one and adds the
//! accounts, logins and egress routes. Code that needs the region but no
//! game session (the master producer's decode, CDN download and version
//! writes) takes the context instead of the whole client, so a node that
//! produces a region's master data with a peer's accounts needs no client
//! for that region.

use std::sync::Arc;

use indexmap::IndexMap;
use reqwest::Client;
use sekai_crypto::SekaiCryptor;

use super::nuverse_schema::NuverseSchemaStore;
use super::protocol::{self, Protocol};
use super::schema_bundles::RegionSchema;
use super::version_state::VersionState;
use crate::config::{ServerConfig, ServerRegion};
use crate::error::AppError;

pub struct RegionContext {
    region: ServerRegion,
    config: ServerConfig,
    /// The API cipher (`aes_key_hex` / `aes_iv_hex`).
    cryptor: SekaiCryptor,
    /// The region's Nuverse schema bundle, when it has one (fixed, or chosen
    /// by version from a bundles directory).
    schema: Option<Arc<RegionSchema>>,
    /// The node's default HTTP client (top-level `proxy`), used for traffic
    /// that is not the game API: CDN master downloads, public thumbnails.
    http_client: Client,
    /// The region's version identity: version file, applied state and the
    /// identity headers. Every version write goes through it.
    version_state: Arc<VersionState>,
}

impl RegionContext {
    /// Fails when the configured API cipher is invalid, or when
    /// `version_state` is not the one `config` describes for `region` (another
    /// region, version file or patch pin): every version write of the region
    /// would go to the wrong file, or its headers to the wrong client.
    pub fn new(
        region: ServerRegion,
        config: ServerConfig,
        http_client: Client,
        schema: Option<Arc<RegionSchema>>,
        version_state: Arc<VersionState>,
    ) -> Result<Self, AppError> {
        if !version_state.describes(region, &config) {
            return Err(AppError::Internal(format!(
                "{} version state is for region {} and version file {:?} (pin {}), not this \
region's {:?} (pin {})",
                region.as_str(),
                version_state.region().as_str(),
                version_state.path(),
                version_state.pins_patch_to_zero(),
                config.version_path,
                config.pin_app_version_patch_to_zero
            )));
        }
        let cryptor = SekaiCryptor::from_hex(&config.aes_key_hex, &config.aes_iv_hex)?;
        Ok(Self {
            region,
            config,
            cryptor,
            schema,
            http_client,
            version_state,
        })
    }

    pub fn region(&self) -> ServerRegion {
        self.region
    }

    /// The region's `servers.<region>` settings.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// The protocol the region's game server speaks (from its family).
    pub fn protocol(&self) -> &'static dyn Protocol {
        protocol::for_region(self.region)
    }

    /// The API cipher.
    pub fn cryptor(&self) -> &SekaiCryptor {
        &self.cryptor
    }

    /// The cipher of the master payloads: `master_aes_key_hex` /
    /// `master_aes_iv_hex` when either is set (both must be valid then),
    /// otherwise the API cipher.
    pub fn master_cryptor(&self) -> Result<SekaiCryptor, AppError> {
        let config = &self.config;
        if config.master_aes_key_hex.is_empty() && config.master_aes_iv_hex.is_empty() {
            return Ok(self.cryptor.clone());
        }
        Ok(SekaiCryptor::from_hex(
            &config.master_aes_key_hex,
            &config.master_aes_iv_hex,
        )?)
    }

    /// The region's Nuverse schema bundle as loaded now, when it has one
    /// (no reselection: see [`Self::schema_for_api`]).
    pub fn schema(&self) -> Option<Arc<NuverseSchemaStore>> {
        self.schema.as_ref().map(|schema| schema.store())
    }

    /// The region's schema bundle selection, when it has one.
    pub fn region_schema(&self) -> Option<&Arc<RegionSchema>> {
        self.schema.as_ref()
    }

    /// The bundle to restore a game-API response with: the one for `sent`,
    /// the data version its request went out with (the data the body is
    /// in). A directory-mode region reselects when the major.minor of the
    /// version it sends now ([`Self::identity_data_version`]) moved, and
    /// staleness is judged against that one
    /// ([`RegionSchema::store_for_response`]).
    pub async fn schema_for_api(&self, sent: Option<&str>) -> Option<Arc<NuverseSchemaStore>> {
        let schema = self.schema.as_ref()?;
        let sent = sent.filter(|version| !version.is_empty());
        let live = || self.identity_data_version();
        Some(schema.store_for_response(sent, &live).await)
    }

    /// The bundle to decode a master of data version `version` with (the
    /// version being produced); it leaves the region's selection alone
    /// ([`RegionSchema::store_for_master`]). Empty: the loaded bundle.
    pub async fn schema_for_master(&self, version: &str) -> Option<Arc<NuverseSchemaStore>> {
        let schema = self.schema.as_ref()?;
        let version = Some(version).filter(|version| !version.is_empty());
        Some(schema.store_for_master(version).await)
    }

    /// The data version the region's data is in, as its identity headers
    /// carry it now (`X-Data-Version`; a login moves it first). Not
    /// `X-App-Version`: regions number app versions their own way (TW 4.2.x)
    /// while data versions follow the bundle sets' (CN) numbering.
    pub fn identity_data_version(&self) -> Option<String> {
        self.version_state
            .data_version_header()
            .filter(|version| !version.is_empty())
    }

    /// The node's default HTTP client (not the game API's egress routes).
    pub fn http_client(&self) -> &Client {
        &self.http_client
    }

    /// The region's version identity (`VersionState`): every version write
    /// goes through its `apply`.
    pub fn version_state(&self) -> &Arc<VersionState> {
        &self.version_state
    }

    /// Decrypt a master payload and restore it through the schema bundle
    /// when the region has one.
    pub fn restore_nuverse_master(
        &self,
        body: &[u8],
    ) -> Result<IndexMap<String, serde_json::Value>, AppError> {
        if let Some(schema) = &self.schema {
            let msgpack = self.cryptor.decrypt_msgpack(body)?;
            schema.store().restore_master_msgpack(&msgpack)
        } else {
            Ok(self.cryptor.unpack_ordered(body)?)
        }
    }

    /// Restore a decoded API response through the schema bundle when the
    /// region has one.
    pub fn restore_nuverse_api_response(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, AppError> {
        if let Some(schema) = &self.schema {
            schema.store().restore_api_json(path, body)
        } else {
            Ok(body)
        }
    }

    /// The settings, for a test that changes them after construction. The
    /// context must not be shared yet.
    #[cfg(test)]
    pub(crate) fn config_mut(self: &mut Arc<Self>) -> &mut ServerConfig {
        &mut Arc::get_mut(self)
            .expect("the region context is not shared yet")
            .config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "00112233445566778899aabbccddeeff";
    const IV: &str = "ffeeddccbbaa99887766554433221100";

    fn context(master_key: &str, master_iv: &str) -> Result<RegionContext, AppError> {
        let mut config: ServerConfig = serde_yaml::from_str("{}").unwrap();
        config.aes_key_hex = KEY.to_string();
        config.aes_iv_hex = IV.to_string();
        config.master_aes_key_hex = master_key.to_string();
        config.master_aes_iv_hex = master_iv.to_string();
        let state = Arc::new(VersionState::for_server(ServerRegion::Tw, &config));
        RegionContext::new(ServerRegion::Tw, config, Client::new(), None, state)
    }

    /// A context (and so a client) refuses a version state of another
    /// region, version file or patch pin.
    #[test]
    fn the_version_state_must_be_the_regions() {
        let mut config: ServerConfig = serde_yaml::from_str("{}").unwrap();
        config.aes_key_hex = KEY.to_string();
        config.aes_iv_hex = IV.to_string();
        config.version_path = "versions/tw.json".to_string();
        let build = |state: VersionState| {
            RegionContext::new(
                ServerRegion::Tw,
                config.clone(),
                Client::new(),
                None,
                Arc::new(state),
            )
        };
        assert!(build(VersionState::for_server(ServerRegion::Tw, &config)).is_ok());
        for state in [
            VersionState::new(ServerRegion::Kr, "versions/tw.json", false),
            VersionState::new(ServerRegion::Tw, "versions/kr.json", false),
            VersionState::new(ServerRegion::Tw, "versions/tw.json", true),
        ] {
            let error = build(state).err().expect("refused");
            assert!(matches!(error, AppError::Internal(_)), "{error}");
            assert!(error.to_string().contains("version state"), "{error}");
        }
    }

    #[test]
    fn the_master_cipher_defaults_to_the_api_cipher() {
        let api = SekaiCryptor::from_hex(KEY, IV).unwrap();
        let swapped = SekaiCryptor::from_hex(IV, KEY).unwrap();
        let body = serde_json::json!({"cards": [{"id": 1}]});

        let ctx = context("", "").unwrap();
        let packed = api.pack(&body).unwrap();
        assert_eq!(
            ctx.master_cryptor()
                .unwrap()
                .unpack::<serde_json::Value>(&packed)
                .unwrap(),
            body
        );
        assert_eq!(
            ctx.restore_nuverse_master(&packed).unwrap()["cards"][0]["id"],
            1
        );

        let ctx = context(IV, KEY).unwrap();
        let packed = swapped.pack(&body).unwrap();
        assert!(ctx.cryptor().unpack::<serde_json::Value>(&packed).is_err());
        assert_eq!(
            ctx.master_cryptor()
                .unwrap()
                .unpack::<serde_json::Value>(&packed)
                .unwrap(),
            body
        );
        // Half an override is an invalid cipher, not the API one.
        assert!(context(IV, "").unwrap().master_cryptor().is_err());
        assert!(context("", "").unwrap().schema().is_none());
        assert_eq!(context("", "").unwrap().region(), ServerRegion::Tw);
    }

    #[test]
    fn an_invalid_api_cipher_fails_construction() {
        let mut config: ServerConfig = serde_yaml::from_str("{}").unwrap();
        config.aes_key_hex = "zz".to_string();
        let state = Arc::new(VersionState::for_server(ServerRegion::Jp, &config));
        assert!(RegionContext::new(ServerRegion::Jp, config, Client::new(), None, state).is_err());
    }
}
