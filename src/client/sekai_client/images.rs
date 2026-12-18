//! Images: CP images and blobs on the API host, Nuverse MySekai photos, and
//! the public Nuverse housing thumbnails.

use std::collections::HashMap;

use serde_json::Value as JsonValue;

use crate::error::AppError;

use super::calls::{SendTimeouts, Target};
use super::SekaiClient;

impl SekaiClient {
    /// GET an image or blob on the CP API host with an account's session,
    /// like a game call: under the account's api lock, with the token as it
    /// is now (rotated by the response), through the active egress route (an
    /// answer clears its call-failure streak, no answer counts toward it).
    /// Any status but 200 is an error; there is no session recovery.
    ///
    /// The public image routes take no auth, so images must not be able to
    /// crowd out the game calls sharing the account: a fetch first takes the
    /// account's image slot (`AccountSession::lock_image`), so at most one
    /// image waits for or holds the api lock, and it is tried once with its
    /// headers due within [`IMAGE_HEADER_TIMEOUT`]. A game call queued on the
    /// account waits behind at most one image, for at most that long.
    pub(super) async fn get_cp_image(&self, relative_path: &str) -> Result<Vec<u8>, AppError> {
        let session = self.get_session().ok_or(AppError::NoClientAvailable)?;
        let path_clean = relative_path.trim_start_matches('/');
        let (resp, _sent) = {
            let _image_slot = crate::telemetry::timed_lock(
                self.region,
                crate::telemetry::AccountLock::Image,
                crate::telemetry::LockPurpose::Image,
                session.lock_image(),
            )
            .await;
            self.send_api::<()>(
                &session,
                reqwest::Method::GET,
                Target::Image(path_clean),
                None,
                None,
                SendTimeouts {
                    total: None,
                    headers: Some(self.image_header_timeout),
                },
            )
            .await?
        };
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(AppError::Unknown {
                status,
                body: format!(
                    "Failed to fetch image from {}",
                    self.transport().url(&format!("/{path_clean}"))
                ),
            });
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| AppError::NetworkError(e.to_string()))?;
        Ok(bytes.to_vec())
    }

    pub async fn get_cp_mysekai_image(&self, path: &str) -> Result<Vec<u8>, AppError> {
        self.get_cp_image(&format!(
            "image/mysekai-photo/{}",
            path.trim_start_matches('/')
        ))
        .await
    }

    pub async fn get_cp_custom_profile_card_thumbnail(
        &self,
        path: &str,
    ) -> Result<Vec<u8>, AppError> {
        self.get_cp_image(&format!(
            "image/custom-profile-card/thumbnail/{}",
            path.trim_start_matches('/')
        ))
        .await
    }

    pub async fn get_cp_custom_music_score(&self, path: &str) -> Result<Vec<u8>, AppError> {
        self.get_cp_image(&format!(
            "blob/custom-music-score/full/{}",
            path.trim_start_matches('/')
        ))
        .await
    }

    pub async fn get_cp_mysekai_housing_competition_thumbnail(
        &self,
        path: &str,
    ) -> Result<Vec<u8>, AppError> {
        self.get_cp_image(&format!(
            "image/mysekai-housing-competition/thumbnail/{}",
            path.trim_start_matches('/')
        ))
        .await
    }

    pub async fn get_nuverse_housing_thumbnail(&self, path: &str) -> Result<Vec<u8>, AppError> {
        use crate::client::housing::{thumbnail_origin, valid_thumbnail_path, THUMBNAIL_PREFIX};
        let origin = thumbnail_origin(self.region)
            .ok_or_else(|| AppError::ParseError("Expected a Nuverse region".to_string()))?;
        if !valid_thumbnail_path(path) {
            return Err(AppError::ParseError(
                "Invalid housing thumbnail path".to_string(),
            ));
        }
        // Public objects need no game session headers or internal API credentials.
        let url = format!("{origin}{THUMBNAIL_PREFIX}{path}");
        self.fetch_public_housing_thumbnail(&url).await
    }

    pub(super) async fn fetch_public_housing_thumbnail(
        &self,
        url: &str,
    ) -> Result<Vec<u8>, AppError> {
        let response = self
            .ctx
            .http_client()
            .get(url)
            .send()
            .await
            .map_err(|e| AppError::NetworkError(e.to_string()))?;
        if response.status().as_u16() != 200 {
            return Err(AppError::Unknown {
                status: response.status().as_u16(),
                body: "Failed to fetch housing thumbnail".to_string(),
            });
        }
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| AppError::NetworkError(e.to_string()))
    }

    pub async fn get_nuverse_mysekai_image(
        &self,
        user_id: &str,
        index: &str,
    ) -> Result<Vec<u8>, AppError> {
        let session = self.get_session().ok_or(AppError::NoClientAvailable)?;
        let path = format!("/user/{}/mysekai/photo/{}", user_id, index);
        let data: HashMap<String, JsonValue> = if self.credentials.recovers_photo_reads() {
            // Recovered like any game call (relogin on 403, version refresh
            // on 426).
            let (value, _) = self
                .drive_game_api::<()>(&session, reqwest::Method::GET, &path, None, None, false)
                .await?;
            serde_json::from_value(value)
                .map_err(|_| AppError::UpstreamData("Invalid MySekai image response".into()))?
        } else {
            // One call, no recovery: on a standby, a relogin to read a photo
            // would displace the master's session of the account.
            let resp = self.get(&session, &path, None).await?;
            self.handle_response(resp).await?
        };
        let thumbnail = data
            .get("thumbnail")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AppError::ParseError("missing thumbnail in response".to_string()))?;
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(thumbnail)
            .map_err(|e| AppError::ParseError(format!("failed to decode base64: {}", e)))?;
        Ok(bytes)
    }
}
