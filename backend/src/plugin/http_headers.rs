use http::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

// Connection itself is managed, so no request with nominated fields is sent.
const EXTRA_HOP_HEADERS: &[&str] = &[
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
    "proxy-authenticate",
];

pub(super) fn validated_http_headers(input: Option<&Value>) -> Result<HeaderMap, &'static str> {
    let mut headers = HeaderMap::new();
    let Some(input) = input else {
        return Ok(headers);
    };
    for (name, value) in input.as_object().ok_or("http_invalid_headers")? {
        let name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|_| "http_invalid_header_name")?;
        if crate::rewrite::is_sensitive_header(name.as_str())
            || EXTRA_HOP_HEADERS.contains(&name.as_str())
        {
            return Err("http_managed_header");
        }
        let value = value.as_str().ok_or("http_invalid_header_value")?;
        let value = HeaderValue::from_str(value).map_err(|_| "http_invalid_header_value")?;
        if headers
            .try_insert(name, value)
            .map_err(|_| "http_invalid_headers")?
            .is_some()
        {
            return Err("http_duplicate_header");
        }
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{Manifest, host_http};
    use serde_json::json;

    #[test]
    fn validates_the_whole_header_object() {
        assert!(validated_http_headers(None).unwrap().is_empty());
        assert!(validated_http_headers(Some(&json!({}))).unwrap().is_empty());
        for (input, error) in [
            (Value::Null, "http_invalid_headers"),
            (json!([]), "http_invalid_headers"),
            (json!({"bad name": ""}), "http_invalid_header_name"),
            (json!({"Accept": 1}), "http_invalid_header_value"),
            (
                json!({"Accept": "text/plain\r\n"}),
                "http_invalid_header_value",
            ),
            (
                json!({"X-Mode": "a", "x-mode": "b"}),
                "http_duplicate_header",
            ),
        ] {
            assert_eq!(validated_http_headers(Some(&input)).err(), Some(error));
        }
    }

    #[tokio::test]
    async fn managed_headers_never_reach_transport_or_affect_proxy_health() {
        use axum::{Router, http::StatusCode, routing::get};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/",
            get(move |headers: HeaderMap| async move {
                counter.fetch_add(1, Ordering::SeqCst);
                if headers.get("accept").is_some_and(|v| v == "text/plain")
                    && headers.get("x-mode").is_some_and(|v| v == "compact")
                {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::BAD_REQUEST
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let manifest: Manifest = serde_json::from_value(json!({
            "id": "demo", "name": "Demo", "version": "1.0.0",
            "permissions": ["http"], "http_origins": [base],
        }))
        .unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let fault = AtomicBool::new(false);
        let health = Mutex::new(Vec::new());
        let meter = crate::traffic::TrafficMeter::new();
        let send = |payload| {
            host_http(
                &client,
                &manifest,
                payload,
                Some(&fault),
                Some(&health),
                &meter,
            )
        };
        let allowed = json!({"Accept": "text/plain", "X-Mode": "compact"});
        for name in [
            "Authorization",
            "Proxy-Authorization",
            "Cookie",
            "Set-Cookie",
            "hOsT",
            "X-Api-Key",
            "X-Goog-Api-Key",
            "Anthropic-Version",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Keep-Alive",
            "Proxy-Connection",
            "TE",
            "Trailer",
            "Upgrade",
            "Proxy-Authenticate",
        ] {
            let mut headers = allowed.clone();
            headers[name] = if name == "Connection" {
                json!("X-Mode")
            } else {
                json!("")
            };
            let result = send(json!({"url": base, "headers": headers})).await;
            assert_eq!(result.err().as_deref(), Some("http_managed_header"));
        }
        let blocked = send(json!({"url": "https://other.example", "headers": null})).await;
        assert!(blocked.is_err_and(|e| e.contains("http_origins")));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        assert!(!fault.load(Ordering::SeqCst));
        assert!(health.lock().unwrap().is_empty());

        let ok = send(json!({"url": base, "headers": allowed}))
            .await
            .unwrap();
        assert_eq!(ok["status"], 204);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(*health.lock().unwrap(), [true]);
        server.abort();
    }
}
