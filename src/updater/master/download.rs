//! Download and decode of one master version's payloads (CP: one per master
//! split; Nuverse: the CDN blob) into the region's master directory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use super::MasterUpdater;
use crate::client::helper::stream_response_to_file;
use crate::client::nuverse_schema::NuverseSchemaStore;
use crate::client::protocol::MasterPayload;
use crate::client::LoginResponse;
use crate::config::ServerRegion;
use crate::error::AppError;
use crate::updater::master_source::PayloadSource;
use crate::updater::master_stream::{walk_master_payload, MasterTableWriter};

pub(crate) const CP_MASTER_SPLIT_MAX_RETRIES: u8 = 3;
pub(crate) const CP_MASTER_SPLIT_RETRY_DELAY_SECS: u64 = 2;
/// One payload is decoded at a time across all regions. Every region's check
/// fires on the same cron second, and a Nuverse compact table costs over a
/// hundred megabytes while it is decoded, so concurrent decodes would stack
/// their peaks on a node with little memory to spare. A decode takes seconds.
pub(super) static DECODE_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Bounds of one master payload download. A split can be tens of megabytes
/// and the route to the game slow, so the body is bounded by lack of progress
/// rather than by a total time: a total of 120 s used to fail a 58 MB split
/// at 120 s again and again, each attempt starting over.
pub(crate) const MASTER_HEADER_TIMEOUT_SECS: u64 = 120;
pub(crate) const MASTER_STALL_TIMEOUT_SECS: u64 = 60;
pub(crate) const MASTER_TOTAL_TIMEOUT_SECS: u64 = 30 * 60;

/// Per-update scratch directory for encrypted payloads and their decrypted
/// msgpack twins; removed on drop so an aborted update leaves nothing behind.
struct StagingDir(PathBuf);

impl StagingDir {
    fn new(region: ServerRegion) -> Result<Self, AppError> {
        let path = std::env::temp_dir().join(format!(
            "haruki-master-{}-{}",
            region.as_str(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl MasterUpdater {
    /// Download and decode every payload of `login`'s version into the
    /// region's master directory. Returns the names of every file written:
    /// the complete dump the publish pipeline prunes against.
    pub(super) async fn download_master_data(
        &self,
        payloads: &dyn PayloadSource,
        login: &LoginResponse,
    ) -> Result<HashSet<String>, AppError> {
        info!(
            "{} Downloading master data...",
            self.region.as_str().to_uppercase()
        );
        let master_dir = &self.ctx.config().master_dir;
        tokio::fs::create_dir_all(master_dir).await?;
        self.download_master_files(payloads, login, master_dir)
            .await
    }

    /// Download every payload of this update (CP: one per master split;
    /// Nuverse: the single CDN blob) into a staging directory and decode each
    /// one table by table into `master_dir`. Only one payload is staged at a
    /// time and the in-memory footprint is bounded by the largest table.
    /// Returns the names of every file the update wrote (union over splits).
    pub(super) async fn download_master_files(
        &self,
        payloads: &dyn PayloadSource,
        login: &LoginResponse,
        master_dir: &str,
    ) -> Result<HashSet<String>, AppError> {
        let staging = StagingDir::new(self.region)?;
        let mut produced = HashSet::new();
        let master_payloads = self
            .ctx
            .protocol()
            .master_payloads(login, &self.ctx.config().nuverse_master_data_url);
        // The bundle of the version being produced, not of the one the
        // region is on (a directory-mode region loads its set; the region's
        // own selection follows the version it sends).
        let schema = match self.ctx.protocol().uses_schema_bundle() {
            true => self.ctx.schema_for_master(&login.data_version).await,
            false => None,
        };
        for (index, payload) in master_payloads.iter().enumerate() {
            match payload {
                MasterPayload::ApiPath(api_path) => {
                    let cipher = staging.file(&format!("split-{}.bin", index));
                    let bytes = payloads.fetch_split(api_path, &cipher).await?;
                    crate::telemetry::master_download_bytes(self.region, bytes);
                    produced.extend(
                        self.decode_master_payload_with(&cipher, master_dir, schema.as_ref())
                            .await?,
                    );
                    let _ = tokio::fs::remove_file(&cipher).await;
                }
                MasterPayload::CdnUrl(url) => {
                    let cipher = staging.file("nuverse.bin");
                    let bytes = self.download_nuverse_master(url, &cipher).await?;
                    crate::telemetry::master_download_bytes(self.region, bytes);
                    produced.extend(
                        self.decode_master_payload_with(&cipher, master_dir, schema.as_ref())
                            .await?,
                    );
                }
            }
        }
        Ok(produced)
    }

    /// Decrypt a staged payload through a streaming reader and walk it
    /// table by table (rows streamed for array tables) into `master_dir`,
    /// with Nuverse schema restoration through `schema` (the bundle of the
    /// version being produced) when the region's family uses one.
    /// Runs on the blocking pool; the in-memory footprint is one row of the
    /// largest table plus fixed buffers. Returns the names of the files written.
    pub(super) async fn decode_master_payload_with(
        &self,
        cipher_path: &Path,
        master_dir: &str,
        schema: Option<&Arc<NuverseSchemaStore>>,
    ) -> Result<HashSet<String>, AppError> {
        let cryptor = self.ctx.master_cryptor()?;
        let schema = self.ctx.protocol().master_schema(schema);
        let cipher_path = cipher_path.to_path_buf();
        let master_dir = PathBuf::from(master_dir);
        let region_upper = self.region.as_str().to_uppercase();
        let permit = DECODE_GATE
            .acquire()
            .await
            .map_err(|e| AppError::Internal(format!("master decode gate: {}", e)))?;
        tokio::task::spawn_blocking(move || -> Result<HashSet<String>, AppError> {
            let _permit = permit;
            let cipher_len = std::fs::metadata(&cipher_path)?.len();
            let reader = cryptor.decrypt_reader(std::io::BufReader::with_capacity(
                1 << 20,
                std::fs::File::open(&cipher_path)?,
            ));
            let mut writer = MasterTableWriter::new(&master_dir, &region_upper, schema.as_deref());
            let tables = walk_master_payload(reader, &mut writer)?;
            info!(
                "{} Decoded {} master tables from {} encrypted bytes ({} files written, {} unchanged, {} skipped)",
                region_upper,
                tables,
                cipher_len,
                writer.written(),
                writer.unchanged(),
                writer.skipped()
            );
            Ok(writer.take_produced())
        })
        .await
        .map_err(|e| AppError::Internal(format!("master decode task: {}", e)))?
    }

    /// [`Self::decode_master_payload_with`] the bundle loaded now.
    #[cfg(test)]
    pub(super) async fn decode_master_payload(
        &self,
        cipher_path: &Path,
        master_dir: &str,
    ) -> Result<HashSet<String>, AppError> {
        let schema = self.ctx.schema();
        self.decode_master_payload_with(cipher_path, master_dir, schema.as_ref())
            .await
    }

    /// Download the Nuverse master blob into `dest` with a bounded retry. The
    /// body streams to disk; decoding happens in `decode_master_payload_with`.
    pub(super) async fn download_nuverse_master(
        &self,
        url: &str,
        dest: &Path,
    ) -> Result<u64, AppError> {
        let region = self.region.as_str().to_uppercase();
        let http_client = self.ctx.http_client();
        let mut last_err = AppError::NetworkError("Nuverse master download failed".to_string());
        for attempt in 1..=CP_MASTER_SPLIT_MAX_RETRIES {
            // The client's own total timeout suits API calls, not a blob of
            // tens of megabytes: bound the headers and the progress instead.
            let request = http_client
                .get(url)
                .timeout(Duration::from_secs(MASTER_TOTAL_TIMEOUT_SECS));
            let sent = tokio::time::timeout(
                Duration::from_secs(MASTER_HEADER_TIMEOUT_SECS),
                request.send(),
            )
            .await;
            match sent {
                Ok(Ok(resp)) if resp.status().is_success() => {
                    let stall = Duration::from_secs(MASTER_STALL_TIMEOUT_SECS);
                    match stream_response_to_file(resp, dest, Some(stall)).await {
                        Ok(len) => return Ok(len),
                        Err(e) => last_err = e,
                    }
                }
                Ok(Ok(resp)) => {
                    last_err = AppError::NetworkError(format!(
                        "Nuverse master download returned HTTP {} for {}",
                        resp.status(),
                        url
                    ));
                }
                Ok(Err(e)) => last_err = AppError::NetworkError(e.to_string()),
                Err(_) => {
                    last_err = AppError::NetworkError(
                        "timed out waiting for response headers".to_string(),
                    );
                }
            }
            if attempt < CP_MASTER_SPLIT_MAX_RETRIES {
                warn!(
                    "{} Nuverse master download attempt {}/{} failed: {}; retrying...",
                    region, attempt, CP_MASTER_SPLIT_MAX_RETRIES, last_err
                );
                tokio::time::sleep(Duration::from_secs(CP_MASTER_SPLIT_RETRY_DELAY_SECS)).await;
            }
        }
        Err(last_err)
    }
}
