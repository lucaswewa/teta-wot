//! The `Host` check, tested through the public router.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use http::{Method, Request, StatusCode};
use teta_wot_core::Runtime;
use teta_wot_http::{Cors, Hosts, HttpOptions, RouteError, router};
use tower::ServiceExt;

async fn request(
    hosts: Hosts,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let app = router(
        Arc::new(Runtime::builder().build().unwrap()),
        HttpOptions {
            hosts,
            cors: Cors::origins(["http://tauri.localhost"]),
            ..HttpOptions::default()
        },
    )
    .unwrap();
    let mut request = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    app.oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn get(hosts: Hosts, host: &str) -> axum::response::Response {
    request(hosts, Method::GET, "/things/", &[("host", host)]).await
}

#[tokio::test]
async fn every_host_is_accepted_by_default() {
    for host in ["evil.example", "localhost:8000", "testserver"] {
        assert_eq!(get(Hosts::default(), host).await.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn on_loopback_a_rebound_hostname_is_misdirected() {
    for host in [
        "127.0.0.1:8000",
        "localhost:8000",
        "[::1]:8000",
        "LocalHost",
    ] {
        assert_eq!(
            get(Hosts::loopback(), host).await.status(),
            StatusCode::OK,
            "{host}"
        );
    }
    for host in [
        "evil.example",
        "evil.example:8000",
        "127.0.0.2:8000",
        "testserver",
    ] {
        let response = get(Hosts::loopback(), host).await;
        assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST, "{host}");
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            r#"{"detail":"Unexpected Host header"}"#
        );
    }
}

#[tokio::test]
async fn without_a_host_header_the_uris_authority_counts() {
    // As over HTTP/2, which names the host in the URI.
    let accepted = request(
        Hosts::loopback(),
        Method::GET,
        "http://localhost:8000/things/",
        &[],
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::OK);
    let refused = request(
        Hosts::loopback(),
        Method::GET,
        "http://evil.example/things/",
        &[],
    )
    .await;
    assert_eq!(refused.status(), StatusCode::MISDIRECTED_REQUEST);
    // Neither: refused.
    let neither = request(Hosts::loopback(), Method::GET, "/things/", &[]).await;
    assert_eq!(neither.status(), StatusCode::MISDIRECTED_REQUEST);
}

#[tokio::test]
async fn a_listed_name_with_a_port_is_accepted_on_that_port_only() {
    let hosts = || Hosts::only(["lab-pc.local:8000"]);
    assert_eq!(
        get(hosts(), "lab-pc.local:8000").await.status(),
        StatusCode::OK
    );
    for host in ["lab-pc.local:8001", "lab-pc.local", "localhost:8000"] {
        assert_eq!(
            get(hosts(), host).await.status(),
            StatusCode::MISDIRECTED_REQUEST,
            "{host}"
        );
    }
}

#[tokio::test]
async fn the_check_comes_before_cors_and_routes() {
    // A rebound page is its own origin, and its own pages are allowed by
    // CORS: only the host check stops its preflight.
    let preflight = request(
        Hosts::loopback(),
        Method::OPTIONS,
        "/lamp/toggle",
        &[
            ("host", "evil.example:8000"),
            ("origin", "http://evil.example:8000"),
            ("access-control-request-method", "POST"),
        ],
    )
    .await;
    assert_eq!(preflight.status(), StatusCode::MISDIRECTED_REQUEST);
    assert!(
        !preflight
            .headers()
            .contains_key("access-control-allow-origin")
    );
    // Without the check, CORS would let it through.
    let unchecked = request(
        Hosts::any(),
        Method::OPTIONS,
        "/lamp/toggle",
        &[
            ("host", "evil.example:8000"),
            ("origin", "http://evil.example:8000"),
            ("access-control-request-method", "POST"),
        ],
    )
    .await;
    assert_eq!(unchecked.status(), StatusCode::OK);

    // A WebSocket, and a path that isn't a route, are refused before routing.
    for (path, headers) in [
        (
            "/lamp/ws",
            &[("connection", "Upgrade"), ("upgrade", "websocket")][..],
        ),
        ("/no/such/route", &[][..]),
    ] {
        let mut all = vec![("host", "evil.example")];
        all.extend_from_slice(headers);
        let response = request(Hosts::loopback(), Method::GET, path, &all).await;
        assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST, "{path}");
    }
}

#[test]
fn a_name_that_isnt_a_host_fails_the_router() {
    for bad in ["*", "http://localhost", "localhost/", "localhost:99999"] {
        let error = router(
            Arc::new(Runtime::builder().build().unwrap()),
            HttpOptions {
                hosts: Hosts::only(["localhost", bad]),
                ..HttpOptions::default()
            },
        )
        .unwrap_err();
        assert_eq!(error, RouteError::InvalidHost(bad.to_owned()));
    }
}
