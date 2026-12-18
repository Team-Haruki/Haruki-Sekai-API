//! HTTP plumbing and startup shared by every Haruki Sekai binary that
//! listens (API node, master registry, master ingest, egress relay): the
//! accept loop and shutdown signal, logging, the Prometheus recorder and
//! `/metrics` route, config loading, request coalescing and the
//! stale-while-revalidate cache entry format.

pub mod bootstrap;
pub mod coalescer;
pub mod logging;
pub mod server;
pub mod swr;
pub mod telemetry;
