mod apis;
mod image;
pub mod internal;
mod middleware;
mod routes;

pub use routes::create_router;
#[cfg(test)]
mod wire_tests;
