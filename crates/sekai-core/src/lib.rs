//! Domain types and helpers shared by every role of Haruki Sekai API (API
//! node, master registry, master ingest, egress relay): pure data and file
//! helpers with no dependency on the game client, the HTTP surface or the
//! database layer.

pub mod error;
pub mod fs;
pub mod manifest;
pub mod region;
pub mod secret;
pub mod tables;
pub mod version;

pub use error::{CoreError, ErrorKind};
pub use region::{ProtocolFamily, ServerRegion};
