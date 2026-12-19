//! CORS, and which web pages may use the server, by their origin
//! ([`HttpOptions::cors`](crate::HttpOptions::cors)).
//!
//! With [`Cors::any_origin`], the default, every origin, method and header
//! is allowed, with credentials:
//!
//! - every response carries `vary: Origin`;
//! - a request with an `Origin` gets it mirrored in
//!   `access-control-allow-origin`, with `access-control-allow-credentials: true`;
//! - a preflight (`OPTIONS` with `Origin` and
//!   `Access-Control-Request-Method`) is answered directly, on any path, with
//!   200 `OK` (`text/plain; charset=utf-8`), the mirrored origin, every
//!   method, the requested headers, a max age of 600 s, and Starlette's
//!   `vary` list.
//!
//! With [`Cors::origins`], only the listed origins are, and the server's own
//! pages: an `Origin` whose host and port are the request's `Host`.
//!
//! - An allowed origin is answered as above.
//! - A preflight from any other is answered with Starlette's
//!   `400 Disallowed CORS origin`, and no CORS headers.
//! - Any other request from one is refused with `403`, before it reaches a
//!   route. CORS only stops a page reading an answer, and browsers send some
//!   requests without a preflight, such as a form's `POST`, which would
//!   invoke an action. They don't apply CORS to WebSockets at all.
//!
//! A request without an `Origin`, such as `curl`'s or another server's, is
//! never refused for it.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS,
    ACCESS_CONTROL_REQUEST_METHOD, CONTENT_TYPE, HOST, ORIGIN, VARY,
};
use http::{HeaderValue, Method, StatusCode};

use crate::problem::HttpError;
use crate::{RouteError, WireProfile};

const ALL_METHODS: &str = "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY";
const PREFLIGHT_VARY: &str = "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network";

/// Which web pages may use the server from a browser, by their origin.
///
/// ```
/// use teta_wot_http::Cors;
///
/// // A desktop app's page, and the server's own pages.
/// let cors = Cors::origins(["http://tauri.localhost"]);
/// assert_eq!(cors.allowed(), Some(&["http://tauri.localhost".to_owned()][..]));
/// assert_eq!(Cors::default(), Cors::any_origin());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cors {
    /// `None` for every origin.
    origins: Option<Vec<String>>,
}

impl Cors {
    /// Every origin, mirrored with credentials. The default.
    pub fn any_origin() -> Self {
        Self { origins: None }
    }

    /// Only these origins, and the server's own pages.
    ///
    /// - Each is written `scheme://host` or `scheme://host:port`, as a
    ///   browser sends it, such as `http://tauri.localhost` or
    ///   `http://127.0.0.1:8000`. Case doesn't matter.
    /// - The router refuses anything else, such as a path, a trailing slash,
    ///   `*` or `null` ([`RouteError::InvalidOrigin`]).
    /// - An empty list allows the server's own pages only.
    pub fn origins<I, S>(origins: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            origins: Some(origins.into_iter().map(Into::into).collect()),
        }
    }

    /// The origins listed, or `None` when every origin is allowed.
    pub fn allowed(&self) -> Option<&[String]> {
        self.origins.as_deref()
    }

    /// Refuses a listed origin that isn't written as an origin.
    pub(crate) fn check(&self) -> Result<(), RouteError> {
        match self.origins.iter().flatten().find(|o| !is_origin(o)) {
            Some(origin) => Err(RouteError::InvalidOrigin(origin.clone())),
            None => Ok(()),
        }
    }

    /// Whether a request from `origin`, sent to `host`, is allowed.
    fn allows(&self, origin: &HeaderValue, host: Option<&str>) -> bool {
        let Some(listed) = &self.origins else {
            return true;
        };
        let Ok(origin) = origin.to_str() else {
            return false;
        };
        let own = match (origin.split_once("://"), host) {
            (Some((_, authority)), Some(host)) => authority.eq_ignore_ascii_case(host),
            _ => false,
        };
        own || listed.iter().any(|l| l.eq_ignore_ascii_case(origin))
    }
}

/// Whether `text` is `scheme://host` or `scheme://host:port`, and nothing
/// more. A host is a name or an IPv4 address, or an IPv6 address in brackets.
fn is_origin(text: &str) -> bool {
    let Some((scheme, authority)) = text.split_once("://") else {
        return false;
    };
    let scheme_ok = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    let (host_ok, port) = match authority.strip_prefix('[') {
        Some(rest) => match rest.split_once(']') {
            Some((address, port)) => (
                !address.is_empty()
                    && address
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.')),
                port,
            ),
            None => (false, ""),
        },
        None => {
            let (host, port) = match authority.find(':') {
                Some(at) => authority.split_at(at),
                None => (authority, ""),
            };
            (
                !host.is_empty()
                    && host
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.')),
                port,
            )
        }
    };
    let port_ok = port.is_empty()
        || port
            .strip_prefix(':')
            .is_some_and(|p| !p.is_empty() && p.len() <= 5 && p.parse::<u16>().is_ok());
    scheme_ok && host_ok && port_ok
}

/// What the CORS layer needs from the options.
#[derive(Debug)]
pub(crate) struct Policy {
    pub(crate) cors: Cors,
    pub(crate) profile: WireProfile,
}

impl Policy {
    /// Every origin, in the default profile: the fallback server's.
    pub(crate) fn any_origin() -> Arc<Self> {
        Arc::new(Self {
            cors: Cors::any_origin(),
            profile: WireProfile::default(),
        })
    }
}

pub(crate) async fn cors(
    State(policy): State<Arc<Policy>>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request.headers().get(ORIGIN).cloned();
    let allowed = origin
        .as_ref()
        .is_none_or(|o| policy.cors.allows(o, host(&request)));
    if let Some(origin) = &origin
        && request.method() == Method::OPTIONS
        && request
            .headers()
            .contains_key(ACCESS_CONTROL_REQUEST_METHOD)
    {
        return if allowed {
            preflight(
                origin,
                request.headers().get(ACCESS_CONTROL_REQUEST_HEADERS),
            )
        } else {
            disallowed_preflight()
        };
    }

    let mut response = if allowed {
        next.run(request).await
    } else {
        HttpError::Status(StatusCode::FORBIDDEN, "Disallowed CORS origin".to_owned())
            .response(policy.profile)
    };
    let headers = response.headers_mut();
    match headers.get(VARY).and_then(|v| v.to_str().ok()) {
        Some(existing) => {
            if let Ok(vary) = HeaderValue::from_str(&format!("{existing}, Origin")) {
                headers.insert(VARY, vary);
            }
        }
        None => {
            headers.insert(VARY, HeaderValue::from_static("Origin"));
        }
    }
    if let Some(origin) = origin
        && allowed
    {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }
    response
}

/// The host and port the request was sent to: its `Host`, or its URI's
/// authority over HTTP/2.
fn host(request: &Request) -> Option<&str> {
    request
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| request.uri().authority().map(|a| a.as_str()))
}

fn preflight(origin: &HeaderValue, requested_headers: Option<&HeaderValue>) -> Response {
    let mut response = Response::new(Body::from("OK"));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    headers.insert(
        ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(ALL_METHODS),
    );
    if let Some(requested) = requested_headers {
        headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
    }
    headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
    headers.insert(VARY, HeaderValue::from_static(PREFLIGHT_VARY));
    response
}

/// Starlette's answer to a preflight from an origin it doesn't allow.
fn disallowed_preflight() -> Response {
    let mut response = Response::new(Body::from("Disallowed CORS origin"));
    *response.status_mut() = StatusCode::BAD_REQUEST;
    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(VARY, HeaderValue::from_static(PREFLIGHT_VARY));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_scheme_host_and_port_only() {
        for good in [
            "http://tauri.localhost",
            "https://client.example",
            "http://127.0.0.1:8000",
            "http://[::1]:5000",
            "http://[::1]",
            "tauri://localhost",
            "HTTP://Client.Example:65535",
        ] {
            assert!(is_origin(good), "{good}");
        }
        for bad in [
            "",
            "*",
            "null",
            "client.example",
            "http://",
            "http://client.example/",
            "http://client.example/path",
            "http://client.example?query",
            "http://user@client.example",
            "http://client.example:",
            "http://client.example:65536",
            "http://client.example:8000:1",
            "http://[::1",
            "http://[]",
            "1http://client.example",
            " http://client.example",
        ] {
            assert!(!is_origin(bad), "{bad:?}");
        }
    }

    #[test]
    fn listed_origins_and_the_servers_own_are_allowed() {
        let cors = Cors::origins(["http://Tauri.localhost"]);
        let allows =
            |origin: &str, host| cors.allows(&HeaderValue::from_str(origin).unwrap(), host);
        assert!(allows("http://tauri.localhost", None));
        assert!(allows("http://127.0.0.1:8000", Some("127.0.0.1:8000")));
        assert!(allows("http://LOCALHOST:8000", Some("localhost:8000")));
        assert!(!allows("http://127.0.0.1:8001", Some("127.0.0.1:8000")));
        assert!(!allows("https://client.example", Some("127.0.0.1:8000")));
        assert!(!allows("null", Some("127.0.0.1:8000")));
        assert!(Cors::any_origin().allows(&HeaderValue::from_static("null"), None));
    }

    #[test]
    fn the_first_origin_that_isnt_one_is_refused() {
        assert_eq!(Cors::any_origin().check(), Ok(()));
        assert_eq!(Cors::origins(Vec::<String>::new()).check(), Ok(()));
        assert_eq!(
            Cors::origins(["http://a.example", "*", "null"]).check(),
            Err(RouteError::InvalidOrigin("*".to_owned()))
        );
    }
}
