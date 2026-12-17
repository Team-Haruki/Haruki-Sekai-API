//! The `master-updated` webhook to the nodes that pull a region from this one.

use tracing::{info, warn};

use crate::config::ServerRegion;

/// Send `POST /internal/master-updated` to every `peers` entry (the region's
/// `master_sync.notify`), so pulling nodes and the registry re-check now
/// instead of at their next poll. Best-effort: failures are only logged.
pub(crate) async fn notify_sync_peers(
    http: &reqwest::Client,
    region: ServerRegion,
    peers: &[crate::config::MasterSyncPeer],
    data_version: &str,
) {
    if peers.is_empty() {
        return;
    }
    let notice = sekai_internal::MasterUpdatedNotice {
        server: region.as_str().to_string(),
        data_version: data_version.to_string(),
    };
    for peer in peers {
        let client = sekai_internal::InternalClient::new(http.clone(), &peer.url, &peer.token);
        match client.master_updated(&notice).await {
            Ok(()) => info!(
                "{} Notified sync peer {}",
                region.as_str().to_uppercase(),
                peer.url
            ),
            Err(sekai_internal::CallError::Status { status, .. }) => warn!(
                "{} Sync peer {} returned {}",
                region.as_str().to_uppercase(),
                peer.url,
                status
            ),
            Err(e) => warn!(
                "{} Failed to notify sync peer {}: {}",
                region.as_str().to_uppercase(),
                peer.url,
                e
            ),
        }
    }
}
