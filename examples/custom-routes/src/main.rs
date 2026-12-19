//! Router composition: the application's own axum routes and layers, in
//! the same server as its Things, under the same credentials, CORS and
//! graceful shutdown.
//!
//! Beside a lamp Thing, the application serves a health check, and a
//! WebSocket of ticks that ends as soon as the server starts shutting down.
//! A layer stamps every answer, the Things' included. The server needs a
//! bearer token, and only a desktop app's page, besides the server's own,
//! may use it from a browser. On loopback, it accepts only loopback's names
//! in `Host`, so a page whose hostname was rebound to `127.0.0.1` can't use
//! it either.
//!
//! `cargo run -p custom-routes` shows the answers and exits; `--serve`
//! serves on port 8000 (or `--port`) until Ctrl-C, for `curl`.

use std::net::Ipv4Addr;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Context;
use futures_util::StreamExt;
use teta_wot::http::ShutdownToken;
use teta_wot::http::axum::Router;
use teta_wot::http::axum::extract::Request;
use teta_wot::http::axum::extract::ws::{Message, WebSocketUpgrade};
use teta_wot::http::axum::middleware::{self, Next};
use teta_wot::http::axum::response::Response;
use teta_wot::http::axum::routing::get;
use teta_wot::prelude::*;
use teta_wot::server::{Cors, Hosts, Security, shutdown_signal};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const TOKEN: &str = "let-me-in";

/// The page that may use the server from a browser, besides its own.
const DESKTOP: &str = "http://tauri.localhost";

/// A page that may not.
const ELSEWHERE: &str = "https://elsewhere.example";

/// A lamp.
#[derive(Thing)]
pub struct Lamp {
    /// Whether it is on.
    #[property(default = true)]
    on: Prop<bool>,
}

/// Stamps every answer, to show that the layer wraps every route.
async fn stamp(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let stamp = "custom-routes".parse().expect("a valid header value");
    response.headers_mut().insert("x-served-by", stamp);
    response
}

/// A WebSocket that ticks every 100 ms until the server shuts down.
async fn ticks(upgrade: WebSocketUpgrade, shutdown: ShutdownToken) -> Response {
    upgrade.on_upgrade(|mut socket| async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        for tick in 1.. {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = interval.tick() => {
                    if socket.send(Message::text(format!("tick {tick}"))).await.is_err() {
                        return;
                    }
                }
            }
        }
        let _ = socket.send(Message::Close(None)).await;
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> anyhow::Result<()> {
    let server = ThingServer::builder()
        .thing("lamp", Lamp::default())
        .security(Security::bearer(TOKEN))
        .cors(Cors::origins([DESKTOP]))
        .hosts(Hosts::loopback())
        .merge(
            Router::new()
                .route("/health", get(|| async { "ok" }))
                .route("/ticks", get(ticks)),
        )
        .layer(middleware::from_fn(stamp))
        .build()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--serve") {
        let port: u16 = match args.iter().position(|a| a == "--port") {
            Some(i) => args.get(i + 1).context("--port needs a number")?.parse()?,
            None => 8000,
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let at = listener.local_addr()?;
        println!("serving on http://{at}/ until Ctrl-C");
        println!("  curl -i -H \"Authorization: Bearer {TOKEN}\" http://{at}/health");
        println!("  curl -i -H \"Host: evil.example\" http://{at}/health");
        return Ok(server.serve_with(listener, shutdown_signal()).await?);
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(server.serve_with(listener, async move {
        let _ = stopped.await;
    }));

    for (path, token) in [
        ("/health", None),
        ("/health", Some(TOKEN)),
        ("/lamp/on", Some(TOKEN)),
    ] {
        let answer = http_get(&address, path, token).await?;
        let status = answer.lines().next().unwrap_or_default();
        let stamped = answer.contains("x-served-by: custom-routes");
        let body = answer.split("\r\n\r\n").nth(1).unwrap_or_default();
        println!(
            "GET {path} (token: {}) → {status}, stamped: {stamped}, {body}",
            token.is_some()
        );
    }

    // A browser asks first. CORS wraps the merged routes too, and answers
    // before the credentials are checked, as browsers send preflights
    // without them.
    for origin in [DESKTOP, ELSEWHERE] {
        let headers = [("origin", origin), ("access-control-request-method", "GET")];
        let answer = http(&address, "OPTIONS", "/health", &headers).await?;
        let status = answer.lines().next().unwrap_or_default();
        let allowed = answer.contains(&format!("access-control-allow-origin: {origin}"));
        println!("OPTIONS /health from {origin} → {status}, allowed: {allowed}");
        anyhow::ensure!(
            allowed == (origin == DESKTOP),
            "the preflight from {origin}"
        );
    }

    // A page whose hostname was rebound to 127.0.0.1 is its own origin, so
    // CORS lets it in. It still names its hostname in `Host`.
    let answer = http(&address, "GET", "/health", &[("host", "evil.example")]).await?;
    let status = answer.lines().next().unwrap_or_default();
    println!("GET /health, Host: evil.example → {status}");
    anyhow::ensure!(status.contains(" 421 "), "a rebound hostname was accepted");

    // Any other request from elsewhere is refused, WebSockets included:
    // browsers don't apply CORS to them.
    let mut elsewhere = format!("ws://{address}/ticks").into_client_request()?;
    elsewhere
        .headers_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse()?);
    elsewhere.headers_mut().insert("origin", ELSEWHERE.parse()?);
    match tokio_tungstenite::connect_async(elsewhere).await {
        Err(WsError::Http(response)) if response.status() == 403 => {
            println!("WebSocket from {ELSEWHERE} → {}", response.status());
        }
        other => anyhow::bail!("a WebSocket from {ELSEWHERE}: {:?}", other.map(|_| ())),
    }

    let mut request = format!("ws://{address}/ticks").into_client_request()?;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse()?);
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await?;
    for _ in 0..3 {
        if let Some(message) = socket.next().await {
            println!("WebSocket: {}", message?.to_text()?);
        }
    }
    let shutting_down = Instant::now();
    let _ = stop.send(());
    while let Some(Ok(_)) = socket.next().await {}
    println!(
        "WebSocket closed {:?} after the shutdown started",
        shutting_down.elapsed()
    );
    serving.await??;
    println!("server stopped after {:?}", shutting_down.elapsed());
    anyhow::ensure!(
        shutting_down.elapsed() < Duration::from_secs(2),
        "the server waited for the WebSocket"
    );
    Ok(())
}

/// A plain HTTP/1.1 GET, returning the whole answer as text.
async fn http_get(address: &str, path: &str, token: Option<&str>) -> anyhow::Result<String> {
    match token {
        Some(token) => {
            let bearer = format!("Bearer {token}");
            http(address, "GET", path, &[("authorization", &bearer)]).await
        }
        None => http(address, "GET", path, &[]).await,
    }
}

/// A plain HTTP/1.1 request, returning the whole answer as text.
async fn http(
    address: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> anyhow::Result<String> {
    let mut stream = TcpStream::connect(address).await?;
    let host = match headers.iter().any(|(name, _)| *name == "host") {
        true => String::new(),
        false => format!("host: {address}\r\n"),
    };
    let headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    let request = format!("{method} {path} HTTP/1.1\r\n{host}{headers}connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await?;
    Ok(answer)
}
