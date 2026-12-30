//! Keeps web pages from other sites away from the local HTTP APIs.
//!
//! The APIs listen on a loopback address and have no login. A web page in the
//! user's browser can still reach them: its site can point its own name at
//! 127.0.0.1, or send a form to a local port. Both show in the headers.

use std::net::{IpAddr, SocketAddr};

use axum::{
    extract::Request,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

/// Middleware that refuses requests that did not come from this machine's own
/// pages and programs.
pub async fn require_local(request: Request, next: Next) -> Response {
    match verdict(request.method(), request.headers()) {
        Ok(()) => next.run(request).await,
        Err(reason) => (StatusCode::FORBIDDEN, reason).into_response(),
    }
}

fn verdict(method: &Method, headers: &HeaderMap) -> Result<(), &'static str> {
    let header = |name| {
        let value = headers.get(name)?;
        Some(value.to_str().unwrap_or("invalid"))
    };
    let reads = matches!(*method, Method::GET | Method::HEAD);
    check(header(header::HOST), header(header::ORIGIN), reads)
}

fn check(host: Option<&str>, origin: Option<&str>, reads: bool) -> Result<(), &'static str> {
    let host = host.filter(|host| is_local(host));
    let Some(host) = host else {
        return Err("open this server as localhost or 127.0.0.1\n");
    };
    let own_page = |origin: &str| origin.strip_prefix("http://") == Some(host);
    if reads || origin.is_none_or(own_page) {
        Ok(())
    } else {
        Err("requests from other sites are not allowed\n")
    }
}

/// Whether a `Host` header names this machine by `localhost` or a loopback
/// address. Any other name could belong to anyone.
fn is_local(host: &str) -> bool {
    let is_loopback = |ip: IpAddr| ip.is_loopback();
    if let Ok(address) = host.parse::<SocketAddr>() {
        return is_loopback(address.ip());
    }
    let Ok(uri) = host.parse::<Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority().filter(|authority| *authority == host) else {
        return false;
    };
    let name = authority.host();
    let bare = name.trim_start_matches('[').trim_end_matches(']');
    !host.contains('@')
        && (name.eq_ignore_ascii_case("localhost") || bare.parse().is_ok_and(is_loopback))
}

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, middleware::from_fn, routing::any};
    use tower::ServiceExt;

    use super::*;

    #[test]
    fn only_names_of_this_machine_are_local() {
        for host in [
            "localhost",
            "localhost:8080",
            "LOCALHOST:8080",
            "127.0.0.1",
            "127.0.0.1:8080",
            "[::1]",
            "[::1]:8080",
        ] {
            assert!(is_local(host), "{host}");
        }
        for host in [
            "",
            "rebind.example",
            "rebind.example:8080",
            "localhost.rebind.example",
            "127.0.0.1.rebind.example:8080",
            "192.168.1.20:8080",
            "0.0.0.0:8080",
            "user@localhost",
            "localhost/path",
            "http://localhost",
        ] {
            assert!(!is_local(host), "{host}");
        }
    }

    #[test]
    fn only_own_pages_may_change_something() {
        let host = Some("localhost:8080");
        assert!(check(host, None, false).is_ok());
        assert!(check(host, Some("http://localhost:8080"), false).is_ok());
        for origin in [
            "http://rebind.example",
            "http://localhost:9999",
            "https://localhost:8080",
            "null",
        ] {
            assert!(check(host, Some(origin), false).is_err(), "{origin}");
            assert!(check(host, Some(origin), true).is_ok(), "{origin}");
        }
        assert!(check(None, None, true).is_err());
    }

    #[tokio::test]
    async fn refused_requests_do_not_reach_the_server() {
        let app = Router::new()
            .fallback(any(|| async { "reached" }))
            .layer(from_fn(require_local));
        for (host, method, status) in [
            ("localhost:8080", Method::POST, StatusCode::OK),
            ("rebind.example:8080", Method::GET, StatusCode::FORBIDDEN),
            ("rebind.example:8080", Method::POST, StatusCode::FORBIDDEN),
        ] {
            let request = Request::builder()
                .method(method)
                .uri("/config")
                .header(header::HOST, host)
                .body(Body::empty())
                .expect("valid request");
            let response = app.clone().oneshot(request).await.expect("infallible");
            assert_eq!(response.status(), status, "{host}");
        }
    }
}
