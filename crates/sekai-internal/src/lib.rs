//! The node-to-node `/internal` protocol of Haruki Sekai API, in one place:
//!
//! - [`dto`]: every request and response body (the wire bytes are pinned by
//!   the golden tests in the app's `src/testdata/wire/`)
//! - [`paths`]: every path, and which [`Capability`] each endpoint needs
//! - [`auth`]: per-capability bearer tokens ([`InternalAuth`]) and the tower
//!   layer that enforces them before a handler extracts its body
//! - [`client`]: [`InternalClient`], the only way a node calls another
//!   node's `/internal` endpoints
//! - [`gate`]: the login gate verdict a node adds to a relayed call's error
//!   ([`GATE_HEADER`])
//!
//! Transport conventions every endpoint keeps: a non-2xx status means the
//! node itself failed (or refused the caller); a request or game failure is
//! a 200 carrying an error envelope `{ok: false, kind, message}`; byte
//! endpoints (images, game stream, bundle) answer a non-JSON content type on
//! success, so `application/json` on a 200 is always an envelope.

pub mod auth;
pub mod client;
pub mod dto;
pub mod gate;
pub mod paths;

pub use auth::{Capability, CapabilityTokens, InternalAuth, RequireCapability};
pub use client::{CallError, GameStream, InternalClient, RemoteError};
pub use dto::*;
pub use gate::{GateReason, GATE_HEADER};

/// Request header naming the protocol revision the caller speaks. Sent on
/// every [`InternalClient`] request; receivers accept requests without it
/// (older nodes do not send it).
pub const PROTO_HEADER: &str = "x-haruki-internal-proto";
/// The revision this build speaks.
pub const PROTO_VERSION: &str = "1";

/// Response header of `POST /internal/game-stream` carrying the game
/// server's HTTP status (the relay itself answers 200).
pub const GAME_STATUS_HEADER: &str = "x-haruki-game-status";
