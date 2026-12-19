//! CORS behavior tested through the public router.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use http::{Method, Request, StatusCode};
use teta_wot_core::Runtime;
use teta_wot_http::{Cors, HttpOptions, RouteError, router};
use tower::ServiceExt;

async fn request(method: Method, path: &str, headers: &[(&str, &str)]) -> axum::response::Response {
    request_with(Cors::default(), method, path, headers).await
}

async fn request_with(
    cors: Cors,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let app = router(
        Arc::new(Runtime::builder().build().unwrap()),
        HttpOptions {
            cors,
            ..HttpOptions::default()
        },
    )
    .unwrap();
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    app.oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn responses_without_origin_vary_by_origin_without_cors_credentials() {
    for (path, status) in [
        ("/things/", StatusCode::OK),
        ("/unknown", StatusCode::NOT_FOUND),
    ] {
        let response = request(Method::GET, path, &[]).await;
        assert_eq!(response.status(), status);
        assert_eq!(response.headers()["vary"], "Origin");
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-origin")
        );
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-credentials")
        );
    }
}

#[tokio::test]
async fn origin_and_credentials_are_mirrored_on_success_errors_and_redirects() {
    for (path, status) in [
        ("/things/", StatusCode::OK),
        ("/unknown", StatusCode::NOT_FOUND),
        ("/things", StatusCode::TEMPORARY_REDIRECT),
    ] {
        let response = request(Method::GET, path, &[("origin", "https://client.example")]).await;
        assert_eq!(response.status(), status);
        assert_eq!(
            response.headers()["access-control-allow-origin"],
            "https://client.example"
        );
        assert_eq!(
            response.headers()["access-control-allow-credentials"],
            "true"
        );
        assert_eq!(response.headers()["vary"], "Origin");
    }
}

#[tokio::test]
async fn preflight_on_unknown_paths_allows_methods_and_echoes_requested_headers() {
    let response = request(
        Method::OPTIONS,
        "/not-a-route",
        &[
            ("origin", "https://client.example"),
            ("access-control-request-method", "PUT"),
            ("access-control-request-headers", "X-Custom, Content-Type"),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(
        headers["access-control-allow-origin"],
        "https://client.example"
    );
    assert_eq!(headers["access-control-allow-credentials"], "true");
    assert_eq!(
        headers["access-control-allow-headers"],
        "X-Custom, Content-Type"
    );
    assert_eq!(
        headers["access-control-allow-methods"],
        "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY"
    );
    assert_eq!(headers["access-control-max-age"], "600");
    assert_eq!(
        headers["vary"],
        "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network"
    );
    assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), "OK");
}

#[tokio::test]
async fn preflight_without_requested_headers_omits_allow_headers() {
    let response = request(
        Method::OPTIONS,
        "/things/",
        &[("origin", "null"), ("access-control-request-method", "GET")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["access-control-allow-origin"], "null");
    assert!(
        !response
            .headers()
            .contains_key("access-control-allow-headers")
    );
}

#[tokio::test]
async fn options_without_both_preflight_headers_uses_normal_dispatch() {
    for headers in [
        vec![],
        vec![("origin", "https://client.example")],
        vec![("access-control-request-method", "GET")],
    ] {
        let response = request(Method::OPTIONS, "/things/", &headers).await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(response.headers()["allow"], "GET");
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-methods")
        );
    }
}

fn desktop_only() -> Cors {
    Cors::origins(["http://tauri.localhost"])
}

#[tokio::test]
async fn a_listed_origin_is_mirrored_and_any_other_is_refused_before_routing() {
    let desktop = "http://tauri.localhost";
    let elsewhere = "https://client.example";
    for (method, path, origin, status) in [
        (Method::GET, "/things/", desktop, StatusCode::OK),
        (Method::GET, "/things/", elsewhere, StatusCode::FORBIDDEN),
        (Method::GET, "/things/", "null", StatusCode::FORBIDDEN),
        // Not a route: refused before it is looked up, as a form's `POST`
        // to an action would be.
        (Method::POST, "/lamp/toggle", desktop, StatusCode::NOT_FOUND),
        (
            Method::POST,
            "/lamp/toggle",
            elsewhere,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let allowed = status != StatusCode::FORBIDDEN;
        let response = request_with(desktop_only(), method, path, &[("origin", origin)]).await;
        assert_eq!(response.status(), status, "{origin} {path}");
        assert_eq!(response.headers()["vary"], "Origin");
        assert_eq!(
            response
                .headers()
                .get("access-control-allow-origin")
                .map(|v| v.to_str().unwrap()),
            allowed.then_some(origin),
            "{origin}"
        );
        assert_eq!(
            response
                .headers()
                .contains_key("access-control-allow-credentials"),
            allowed,
            "{origin}"
        );
    }
}

#[tokio::test]
async fn the_servers_own_pages_are_allowed() {
    let response = request_with(
        desktop_only(),
        Method::GET,
        "/things/",
        &[
            ("origin", "http://127.0.0.1:8000"),
            ("host", "127.0.0.1:8000"),
        ],
    )
    .await;
    assert_eq!(
        response.headers()["access-control-allow-origin"],
        "http://127.0.0.1:8000"
    );
    let elsewhere = request_with(
        desktop_only(),
        Method::GET,
        "/things/",
        &[
            ("origin", "http://127.0.0.1:8001"),
            ("host", "127.0.0.1:8000"),
        ],
    )
    .await;
    assert_eq!(elsewhere.status(), StatusCode::FORBIDDEN, "another port");
    assert!(
        !elsewhere
            .headers()
            .contains_key("access-control-allow-origin")
    );
}

#[tokio::test]
async fn a_preflight_from_an_origin_not_listed_gets_starlettes_400_and_no_cors_headers() {
    async fn preflight(origin: &str) -> axum::response::Response {
        request_with(
            desktop_only(),
            Method::OPTIONS,
            "/things/",
            &[
                ("origin", origin),
                ("access-control-request-method", "POST"),
            ],
        )
        .await
    }
    let allowed = preflight("http://tauri.localhost").await;
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(
        allowed.headers()["access-control-allow-origin"],
        "http://tauri.localhost"
    );

    let refused = preflight("https://client.example").await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let headers = refused.headers();
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert!(!headers.contains_key("access-control-allow-origin"));
    assert!(!headers.contains_key("access-control-allow-methods"));
    assert_eq!(
        headers["vary"],
        "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network"
    );
    assert_eq!(
        to_bytes(refused.into_body(), 1024).await.unwrap(),
        "Disallowed CORS origin"
    );
}

#[tokio::test]
async fn a_websocket_from_an_origin_not_listed_is_refused() {
    async fn upgrade(headers: &[(&str, &str)]) -> axum::response::Response {
        let mut all = vec![
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("host", "127.0.0.1:8000"),
        ];
        all.extend_from_slice(headers);
        request_with(desktop_only(), Method::GET, "/lamp/ws", &all).await
    }
    let refused = upgrade(&[("origin", "https://client.example")]).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(refused.headers()["vary"], "Origin");

    // Allowed, the upgrade reaches the Things' routes, which have no `lamp`.
    for headers in [
        &[("origin", "http://tauri.localhost")][..],
        &[("origin", "http://127.0.0.1:8000")][..],
        &[][..],
    ] {
        let response = upgrade(headers).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{headers:?}");
    }

    // Every origin may, by default.
    let response = request(
        Method::GET,
        "/lamp/ws",
        &[
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("origin", "https://client.example"),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[test]
fn an_origin_that_isnt_one_fails_the_router() {
    for bad in ["*", "null", "tauri.localhost", "http://tauri.localhost/"] {
        let error = router(
            Arc::new(Runtime::builder().build().unwrap()),
            HttpOptions {
                cors: Cors::origins(["http://tauri.localhost", bad]),
                ..HttpOptions::default()
            },
        )
        .unwrap_err();
        assert_eq!(error, RouteError::InvalidOrigin(bad.to_owned()));
    }
}
