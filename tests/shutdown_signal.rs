//! `server::shutdown_signal` ends `server::serve` gracefully on SIGTERM, the
//! signal `docker stop` sends. Its own test binary: the signal goes to the
//! whole process.

#![cfg(unix)]

use std::time::Duration;

use axum::routing::get;
use axum::Router;
use haruki_sekai_api::server;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn sigterm_shuts_the_server_down_gracefully() -> anyhow::Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = Router::new().route("/hello", get(|| async { "hello" }));
    // Installed here, before the signal is raised below.
    let shutdown = server::shutdown_signal();
    let task = tokio::spawn(server::serve(listener, app, shutdown));

    let mut stream = TcpStream::connect(addr).await?;
    stream
        .write_all(b"GET /hello HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    assert!(response.ends_with("hello"), "{response}");

    // SAFETY: raise(3) only sends a signal to this process; the handler
    // installed by `shutdown_signal` receives it.
    assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
    tokio::time::timeout(Duration::from_secs(10), task).await??;
    assert!(
        TcpStream::connect(addr).await.is_err(),
        "the listener is closed after shutdown"
    );
    Ok(())
}
