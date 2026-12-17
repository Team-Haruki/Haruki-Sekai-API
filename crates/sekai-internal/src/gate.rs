//! Why a node's login gate for a region is closed, as it tells its callers.
//!
//! A node answering a relayed game call (`POST /internal/sekai-api`,
//! `/internal/sekai-image`) with an error envelope while its login gate for
//! the region is closed adds [`GATE_HEADER`] to that answer. The caller's
//! router uses it to decide whether its next target can do better:
//!
//! - [`GateReason::Identity`]: the node's egress failover logged the same
//!   account in through another route (another IP) and the game refused it
//!   there with 426. The cause is what every node shares (the app
//!   identity), not the node's IP: a next target with the same accounts
//!   would be refused the same way, and its logins would displace the
//!   node's sessions. Not a target fault.
//! - [`GateReason::Route`]: anything else (no other route to compare with,
//!   no other route reached the game, a 403 through another route, which
//!   an IP ban shared by the relays explains too, repeated futile
//!   relogins). The node's IP may be the problem, so the answer stays a target fault and the
//!   caller fails over as it does without the header.
//!
//! The node sends it only on a login-class error (`session_error`,
//! `upgrade_required`, the class a closed gate refuses with), and a router
//! honours `identity` only on those: any other error fails over as before.
//! The header is additive: a caller that does not know it (or a value it
//! does not know) fails over as before.

/// Response header naming the answering node's login gate verdict
/// ([`GateReason::as_str`]) on a relayed call's error envelope.
pub const GATE_HEADER: &str = "x-haruki-gate";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateReason {
    /// Refused with 426 through another route as well: the app identity
    /// every node shares is stale.
    Identity,
    /// No evidence beyond the node's own route.
    Route,
}

impl GateReason {
    /// The header value.
    pub fn as_str(self) -> &'static str {
        match self {
            GateReason::Identity => "identity",
            GateReason::Route => "route",
        }
    }

    /// The reason a header value names; `None` for a value this build does
    /// not know (treated like no header).
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "identity" => Some(GateReason::Identity),
            "route" => Some(GateReason::Route),
            _ => None,
        }
    }

    /// The reason in a response's [`GATE_HEADER`], if any.
    pub fn from_headers(headers: &reqwest::header::HeaderMap) -> Option<Self> {
        headers
            .get(GATE_HEADER)
            .and_then(|value| value.to_str().ok())
            .and_then(Self::parse)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_values_round_trip_and_unknown_ones_are_ignored() {
        for reason in [GateReason::Identity, GateReason::Route] {
            assert_eq!(GateReason::parse(reason.as_str()), Some(reason));
        }
        assert_eq!(GateReason::parse(" identity "), Some(GateReason::Identity));
        for unknown in ["", "Identity", "ip", "futile"] {
            assert_eq!(GateReason::parse(unknown), None, "{unknown}");
        }
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(GateReason::from_headers(&headers), None);
        headers.insert(GATE_HEADER, "identity".parse().unwrap());
        assert_eq!(
            GateReason::from_headers(&headers),
            Some(GateReason::Identity)
        );
    }
}
