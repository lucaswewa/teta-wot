//! Which `Host` a request may name ([`HttpOptions::hosts`](crate::HttpOptions::hosts)).
//!
//! A web page whose hostname resolves first to its own server, then to
//! `127.0.0.1` (DNS rebinding), reaches a server on loopback as its own
//! origin, so CORS doesn't apply. Its requests still name its hostname in
//! `Host`. A server that accepts only its own names refuses them with
//! `421 Misdirected Request`, before CORS, credentials or routes.
//!
//! With [`Hosts::any`], the default, every `Host` is accepted.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use http::StatusCode;
use http::header::HOST;

use crate::problem::HttpError;
use crate::{RouteError, WireProfile};

/// Which `Host` a request may name: the server's own names.
///
/// ```
/// use teta_wot_http::Hosts;
///
/// // A server on loopback.
/// assert_eq!(Hosts::loopback(), Hosts::only(Hosts::LOOPBACK));
/// // On loopback, and on the lab's network on port 8000 only.
/// let lab = Hosts::only(Hosts::LOOPBACK.into_iter().chain(["lab-pc.local:8000"]));
/// assert_eq!(lab.accepted().map(<[_]>::len), Some(4));
/// assert_eq!(Hosts::default(), Hosts::any());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hosts {
    /// `None` for every host.
    names: Option<Vec<String>>,
}

impl Hosts {
    /// The names of loopback: `localhost`, `127.0.0.1` and `[::1]`.
    pub const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

    /// Every `Host`. The default.
    pub fn any() -> Self {
        Self { names: None }
    }

    /// Only the names of loopback, on any port: for a server bound to
    /// loopback.
    pub fn loopback() -> Self {
        Self::only(Self::LOOPBACK)
    }

    /// Only these names.
    ///
    /// - **Each is written `host` or `host:port`,** such as `localhost`,
    ///   `lab-pc.local:8000` or `[::1]`. Case doesn't matter.
    /// - **A name without a port** is accepted on any port.
    /// - **A name with one** is accepted on that port only.
    /// - **The router refuses anything else,** such as a scheme, a path or
    ///   `*` ([`RouteError::InvalidHost`]).
    ///
    /// A request without a `Host` is refused too.
    /// [`TestClient`](https://docs.rs/teta-wot/latest/teta_wot/testing/struct.TestClient.html)
    /// sends `testserver` unless told otherwise with its `with_host`.
    pub fn only<I, S>(names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            names: Some(names.into_iter().map(Into::into).collect()),
        }
    }

    /// The names accepted, or `None` when every `Host` is.
    pub fn accepted(&self) -> Option<&[String]> {
        self.names.as_deref()
    }

    /// Refuses a name that isn't written as a host.
    pub(crate) fn check(&self) -> Result<(), RouteError> {
        match self.names.iter().flatten().find(|n| authority(n).is_none()) {
            Some(name) => Err(RouteError::InvalidHost(name.clone())),
            None => Ok(()),
        }
    }

    /// Whether a request to `host` is accepted.
    fn accepts(&self, host: Option<&str>) -> bool {
        let Some(names) = &self.names else {
            return true;
        };
        let Some((host, port)) = host.and_then(authority) else {
            return false;
        };
        names
            .iter()
            .filter_map(|n| authority(n))
            .any(|(name, only)| {
                name.eq_ignore_ascii_case(host) && only.is_none_or(|only| port == Some(only))
            })
    }
}

/// Splits `host` or `host:port` into the host and the port, if it is one. A
/// host is a name or an IPv4 address, or an IPv6 address in brackets.
pub(crate) fn authority(text: &str) -> Option<(&str, Option<u16>)> {
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (address, port) = rest.split_once(']')?;
            let ok = !address.is_empty()
                && address
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || matches!(c, ':' | '.'));
            (ok.then_some(&text[..address.len() + 2])?, port)
        }
        None => {
            let (host, port) = text.split_at(text.find(':').unwrap_or(text.len()));
            let ok = !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.'));
            (ok.then_some(host)?, port)
        }
    };
    let port = match port.strip_prefix(':') {
        None if port.is_empty() => None,
        Some(digits)
            if (1..=5).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            Some(digits.parse().ok()?)
        }
        _ => return None,
    };
    Some((host, port))
}

/// The host and port a request was sent to: its `Host`, or its URI's
/// authority over HTTP/2.
pub(crate) fn request_host(request: &Request) -> Option<&str> {
    request
        .headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| request.uri().authority().map(|a| a.as_str()))
}

/// What the `Host` layer needs from the options.
#[derive(Debug)]
pub(crate) struct Policy {
    pub(crate) hosts: Hosts,
    pub(crate) profile: WireProfile,
}

pub(crate) async fn hosts(
    State(policy): State<Arc<Policy>>,
    request: Request,
    next: Next,
) -> Response {
    if policy.hosts.accepts(request_host(&request)) {
        next.run(request).await
    } else {
        HttpError::Status(
            StatusCode::MISDIRECTED_REQUEST,
            "Unexpected Host header".to_owned(),
        )
        .response(policy.profile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_is_a_name_or_an_address_and_an_optional_port() {
        for (text, host, port) in [
            ("localhost", "localhost", None),
            ("Lab-PC.local:8000", "Lab-PC.local", Some(8000)),
            ("127.0.0.1:65535", "127.0.0.1", Some(65535)),
            ("[::1]", "[::1]", None),
            ("[::1]:8000", "[::1]", Some(8000)),
        ] {
            assert_eq!(authority(text), Some((host, port)), "{text}");
        }
        for bad in [
            "",
            "*",
            ":8000",
            "localhost:",
            "localhost:+80",
            "localhost:65536",
            "localhost:8000:1",
            "localhost/",
            "http://localhost",
            "user@localhost",
            "local host",
            "[::1",
            "[]",
            "[::1]8000",
        ] {
            assert_eq!(authority(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn loopback_names_are_accepted_on_any_port_and_nothing_else() {
        let hosts = Hosts::loopback();
        for good in ["localhost:8000", "LOCALHOST", "127.0.0.1:1", "[::1]:8000"] {
            assert!(hosts.accepts(Some(good)), "{good}");
        }
        for bad in [
            None,
            Some("evil.example"),
            Some("evil.example:8000"),
            Some("localhost.evil.example"),
            Some("127.0.0.2:8000"),
            Some("localhost:8000/"),
        ] {
            assert!(!hosts.accepts(bad), "{bad:?}");
        }
        assert!(Hosts::any().accepts(None));
    }

    #[test]
    fn the_first_name_that_isnt_a_host_is_refused() {
        assert_eq!(Hosts::any().check(), Ok(()));
        assert_eq!(Hosts::loopback().check(), Ok(()));
        assert_eq!(
            Hosts::only(["localhost", "http://localhost", "*"]).check(),
            Err(RouteError::InvalidHost("http://localhost".to_owned()))
        );
    }
}
