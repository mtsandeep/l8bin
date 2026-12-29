//! HTTP layer shared by both wakers: the answer each client class gets, the container proxy, and the held-request
//! flow around a [`WakeGuard`]. [`crate::wake_wait`] holds the guard and the timing, [`crate::waker_pages`] the
//! page bodies.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::Response;
use dashmap::DashMap;
use serde_json::json;

use crate::proxy::{WakeClient, is_hop_by_hop};
use crate::wake_wait::{
    MAX_HELD_BODY, PROXY_ATTEMPT_CAP, PROXY_RETRY_TICK, WAKE_ASSET_HOLD_CAP, WAKE_GUARD_RETENTION, WAKE_WAIT_HEADER,
    WAKE_WAIT_POLL_CAP, WakeGuard, wake_silent_hold,
};
use crate::waker_pages;

/// A JSON body. Headers are set explicitly: a bare `String` would be answered as `text/plain`.
#[allow(clippy::unwrap_used)] // the status and headers are constants; the builder cannot fail
fn json_response(status: StatusCode, retry_after: Option<&str>, body: String) -> Response {
    let mut builder = Response::builder().status(status).header(header::CONTENT_TYPE, "application/json");
    if let Some(retry_after) = retry_after {
        builder = builder.header(header::RETRY_AFTER, retry_after);
    }
    builder.body(Body::from(body)).unwrap()
}

/// Transient pages answer 503 (+Retry-After) so fetchers never treat them as content; browsers render the body identically. Not-found: 404.
#[allow(clippy::unwrap_used)] // the status and headers are constants; the builder cannot fail
fn page(status: StatusCode, retry_after: Option<&str>, body: String) -> Response {
    let mut builder = Response::builder().status(status).header(header::CONTENT_TYPE, "text/html; charset=utf-8");
    if let Some(retry_after) = retry_after {
        builder = builder.header(header::RETRY_AFTER, retry_after);
    }
    builder.header("x-robots-tag", "noindex").body(Body::from(body)).unwrap()
}

/// 503 JSON response for API clients while a container is starting.
pub fn starting_json_response() -> Response {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        Some("5"),
        json!({"error": "starting", "retry_after": 5}).to_string(),
    )
}

/// 503 JSON response for a project that must not auto-start yet (pending, unconfigured).
pub fn not_ready_json_response(error: &str) -> Response {
    json_response(StatusCode::SERVICE_UNAVAILABLE, Some("5"), json!({"error": error, "retry_after": 5}).to_string())
}

/// 503 JSON response for offline/auto-start-disabled projects.
/// Deliberately no Retry-After: the app is down until a human re-enables it.
pub fn offline_json_response() -> Response {
    json_response(StatusCode::SERVICE_UNAVAILABLE, None, json!({"error": "offline"}).to_string())
}

/// A deploy, start or stop is in progress — show loading, do not spawn another wake.
pub fn loading_page(project_id: &str, action: &str) -> Response {
    page(StatusCode::SERVICE_UNAVAILABLE, Some("5"), waker_pages::loading_page_html(project_id, action))
}

pub fn waiting_page(project_id: &str) -> Response {
    page(StatusCode::SERVICE_UNAVAILABLE, Some("5"), waker_pages::waiting_page_html(project_id))
}

/// The wake failed; the page refreshes after 30s, once the failure window has closed.
pub fn error_page() -> Response {
    page(StatusCode::SERVICE_UNAVAILABLE, Some("30"), waker_pages::error_page_html())
}

pub fn offline_page() -> Response {
    page(StatusCode::SERVICE_UNAVAILABLE, None, waker_pages::offline_page_html())
}

pub fn not_found_page() -> Response {
    page(StatusCode::NOT_FOUND, None, waker_pages::not_found_page_html())
}

/// A project record exists, but no deploy artifacts have been staged yet.
pub fn not_ready_page() -> Response {
    page(StatusCode::SERVICE_UNAVAILABLE, Some("5"), waker_pages::not_ready_page_html())
}

/// A document request gets `page`; subresources and API clients get the 503 starting JSON.
pub fn page_or_starting(client: WakeClient, page: impl FnOnce() -> Response) -> Response {
    match client {
        WakeClient::Document => page(),
        _ => starting_json_response(),
    }
}

/// Long-poll for the waiting page JS; no guard answers "ready" — the reload re-enters the waker flow.
pub async fn wake_wait_response(guards: &DashMap<String, Arc<WakeGuard>>, project_id: &str) -> Response {
    let status = match guards.get(project_id).map(|g| g.clone()) {
        Some(guard) => match guard.wait_for(WAKE_WAIT_POLL_CAP).await {
            Some(true) => "ready",
            Some(false) => "failed",
            None => "timeout",
        },
        None => "ready",
    };
    #[allow(clippy::unwrap_used)] // the status and headers are constants; the builder cannot fail
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .header(WAKE_WAIT_HEADER, "1")
        .body(Body::from(json!({"status": status}).to_string()))
        .unwrap()
}

/// Remove `guard` from `guards` unless a newer guard has replaced it under `project_id`.
fn remove_guard_if_same(guards: &DashMap<String, Arc<WakeGuard>>, project_id: &str, guard: &Arc<WakeGuard>) {
    guards.remove_if(project_id, |_, current| Arc::ptr_eq(current, guard));
}

/// Retire a finished guard after the retention window, so late waiters still see the outcome.
/// Identity-checked: a newer guard published meanwhile stays.
pub fn retire_guard(guards: Arc<DashMap<String, Arc<WakeGuard>>>, project_id: &str, guard: Arc<WakeGuard>) {
    let project_id = project_id.to_string();
    tokio::spawn(async move {
        tokio::time::sleep(WAKE_GUARD_RETENTION).await;
        remove_guard_if_same(&guards, &project_id, &guard);
    });
}

/// 502 for an upstream that did not answer.
#[allow(clippy::unwrap_used)] // the status is a constant; the builder cannot fail
fn bad_gateway() -> Response {
    Response::builder().status(StatusCode::BAD_GATEWAY).body(Body::from("Bad gateway")).unwrap()
}

/// Reverse-proxy a request to a container on the Docker network.
/// Streams the response back to the client.
pub async fn proxy_request(
    client: &reqwest::Client,
    method: Method,
    upstream: &str,
    path_and_query: Option<&str>,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let url = format!("http://{}{}", upstream, path_and_query.unwrap_or("/"));
    proxy_url(client, method, &url, headers, body).await
}

/// Reverse-proxy to a full URL (remote agent Caddy): the client pins the connection, the Host header routes.
async fn proxy_url(client: &reqwest::Client, method: Method, url: &str, headers: &HeaderMap, body: Bytes) -> Response {
    let mut req = client.request(method, url);
    for (name, value) in headers.iter() {
        if is_hop_by_hop(name.as_str()) || name.as_str().eq_ignore_ascii_case(crate::routing::PROXY_SECRET_HEADER) {
            continue;
        }
        req = req.header(name, value);
    }
    if !body.is_empty() {
        req = req.body(body);
    }

    match req.send().await {
        Ok(resp) => {
            let mut builder = Response::builder().status(resp.status());
            for (name, value) in resp.headers().iter() {
                if is_hop_by_hop(name.as_str()) {
                    continue;
                }
                builder = builder.header(name, value);
            }
            builder.body(Body::from_stream(resp.bytes_stream())).unwrap_or_else(|_| bad_gateway())
        }
        Err(e) => {
            tracing::error!(error = %e, url = %url, "proxy error");
            bad_gateway()
        }
    }
}

/// Proxy with bounded retries on 502/hung attempts; returns the last 502 once the budget elapses.
pub async fn proxy_with_retry(
    client: &reqwest::Client,
    method: Method,
    uri: &Uri,
    headers: &HeaderMap,
    body: Bytes,
    upstream: &str,
    budget: Duration,
) -> Response {
    let url = format!("http://{}{}", upstream, uri.path_and_query().map(|pq| pq.as_str()).unwrap_or("/"));
    proxy_url_with_retry(client, method, &url, headers, body, budget).await
}

/// URL-based variant for non-container upstreams (remote agent Caddy).
pub async fn proxy_url_with_retry(
    client: &reqwest::Client,
    method: Method,
    url: &str,
    headers: &HeaderMap,
    body: Bytes,
    budget: Duration,
) -> Response {
    let deadline = tokio::time::Instant::now() + budget;
    let mut last = proxy_attempt(client, method.clone(), url, headers, &body).await;
    while last.status() == StatusCode::BAD_GATEWAY && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(PROXY_RETRY_TICK).await;
        last = proxy_attempt(client, method.clone(), url, headers, &body).await;
    }
    last
}

/// One proxy attempt, capped so an unresponsive upstream can't pin the handler.
async fn proxy_attempt(
    client: &reqwest::Client,
    method: Method,
    url: &str,
    headers: &HeaderMap,
    body: &Bytes,
) -> Response {
    match tokio::time::timeout(PROXY_ATTEMPT_CAP, proxy_url(client, method, url, headers, body.clone())).await {
        Ok(resp) => resp,
        Err(_) => bad_gateway(),
    }
}

/// Buffer a request body so it can be held and replayed; `Err` is the 413 to
/// answer with. A body over the limit must never be forwarded as an empty one.
#[allow(clippy::result_large_err)] // the error is the ready-made response
pub async fn buffer_body(body: Body) -> Result<Bytes, Response> {
    axum::body::to_bytes(body, MAX_HELD_BODY).await.map_err(|error| {
        tracing::warn!(error = %error, limit = MAX_HELD_BODY, "waker: request body rejected");
        let mib = MAX_HELD_BODY / (1024 * 1024);
        let message = format!("request body is unreadable or larger than the {mib} MiB allowed while the app wakes up");
        json_response(StatusCode::PAYLOAD_TOO_LARGE, None, json!({ "error": message }).to_string())
    })
}

/// The buffered original request a held request proxies once its wake finishes.
pub struct HeldRequest<'a> {
    pub method: Method,
    pub uri: &'a Uri,
    pub headers: &'a HeaderMap,
    pub body: Bytes,
}

/// Held-request outcome by client class — Document gets the waiting page, Asset holds to its cap, Api gets 503;
/// success proxies the original request. `proxy` serves it once the wake succeeds; `None` means nothing answered.
pub async fn held_wake_response<F, Fut>(
    project_id: &str,
    client: WakeClient,
    guard: Arc<WakeGuard>,
    proxy: F,
) -> Response
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Option<Response>>,
{
    let budget = match client {
        WakeClient::Asset => WAKE_ASSET_HOLD_CAP,
        _ => wake_silent_hold(),
    };
    let waited = guard.wait_for(budget).await;
    let proxied = if waited == Some(true) { proxy().await } else { None };
    held_outcome_response(project_id, client, waited, proxied)
}

/// The answer for a held request, from how its wait ended (`waited`, as [`WakeGuard::wait_for`] reports it) and
/// what the proxy returned once the wake succeeded.
fn held_outcome_response(
    project_id: &str,
    client: WakeClient,
    waited: Option<bool>,
    proxied: Option<Response>,
) -> Response {
    match (waited, proxied) {
        // A 502 for a document is the app not answering yet: the waiting page, never a bare gateway error.
        (Some(true), Some(resp)) if resp.status() == StatusCode::BAD_GATEWAY && client == WakeClient::Document => {
            waiting_page(project_id)
        }
        (Some(true), Some(resp)) => resp,
        (Some(true), None) => page_or_starting(client, || waiting_page(project_id)),
        (Some(false), _) => page_or_starting(client, error_page),
        _ => page_or_starting(client, || waiting_page(project_id)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A header of `resp` as text.
    fn header_value<'a>(resp: &'a Response, name: &str) -> Option<&'a str> {
        resp.headers().get(name).and_then(|value| value.to_str().ok())
    }

    async fn body_string(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// A response with nothing but `status`.
    fn status_response(status: StatusCode) -> Response {
        Response::builder().status(status).body(Body::empty()).unwrap()
    }

    /// The answer a proxy returns for `status`.
    fn proxied(status: StatusCode) -> Option<Response> {
        Some(status_response(status))
    }

    #[tokio::test]
    async fn an_oversized_body_is_refused_not_emptied() {
        let at_limit = buffer_body(Body::from(vec![1u8; MAX_HELD_BODY])).await.unwrap();
        assert_eq!(at_limit.len(), MAX_HELD_BODY);

        let refused = buffer_body(Body::from(vec![1u8; MAX_HELD_BODY + 1])).await.unwrap_err();
        assert_eq!(refused.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(body_string(refused).await.contains("10 MiB"));
    }

    async fn assert_starting_json(resp: Response) {
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(header_value(&resp, "content-type"), Some("application/json"));
        assert_eq!(header_value(&resp, "retry-after"), Some("5"));
        assert_eq!(body_string(resp).await, r#"{"error":"starting","retry_after":5}"#);
    }

    async fn assert_waiting_page(resp: Response) {
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(header_value(&resp, "content-type"), Some("text/html; charset=utf-8"));
        assert_eq!(header_value(&resp, "retry-after"), Some("5"));
        assert!(body_string(resp).await.contains("Getting the website ready"));
    }

    /// Answer each request on a loopback port with the next status in `statuses` (the last one repeats). The
    /// response echoes the request as its body. Returns the address and a counter of requests served.
    async fn stub_upstream(statuses: &'static [u16]) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let served = Arc::new(AtomicUsize::new(0));
        let counter = served.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(sock) => sock,
                    Err(_) => break,
                };
                let status = statuses[counter.fetch_add(1, Ordering::Relaxed).min(statuses.len() - 1)];
                tokio::spawn(async move {
                    // Read the whole request first: closing with data still arriving cuts the client off.
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 1024];
                    let _ = tokio::time::timeout(Duration::from_secs(2), async {
                        loop {
                            let head_end = request.windows(4).position(|window| window == b"\r\n\r\n").map(|at| at + 4);
                            let body_len = match head_end {
                                Some(end) => {
                                    let head = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                                    head.lines()
                                        .find_map(|line| line.strip_prefix("content-length:"))
                                        .and_then(|value| value.trim().parse::<usize>().ok())
                                        .unwrap_or(0)
                                }
                                None => 0,
                            };
                            if head_end.is_some_and(|end| request.len() >= end + body_len) {
                                return;
                            }
                            match sock.read(&mut chunk).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => request.extend_from_slice(&chunk[..n]),
                            }
                        }
                    })
                    .await;
                    let echo = String::from_utf8_lossy(&request);
                    let answer = format!(
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\nkeep-alive: timeout=5\r\n\r\n{echo}",
                        echo.len()
                    );
                    let _ = sock.write_all(answer.as_bytes()).await;
                });
            }
        });
        (addr, served)
    }

    /// Status, retry hint, content type and noindex of every page and JSON body — the contract both wakers answer with.
    #[test]
    fn responses_carry_their_status_retry_and_content_type() {
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        let cases: Vec<(&str, Response, StatusCode, Option<&str>, &str)> = vec![
            ("starting", starting_json_response(), unavailable, Some("5"), "application/json"),
            ("not ready", not_ready_json_response("pending"), unavailable, Some("5"), "application/json"),
            ("offline", offline_json_response(), unavailable, None, "application/json"),
            ("loading", loading_page("myapp", "Deploying"), unavailable, Some("5"), "text/html; charset=utf-8"),
            ("waiting", waiting_page("myapp"), unavailable, Some("5"), "text/html; charset=utf-8"),
            ("error", error_page(), unavailable, Some("30"), "text/html; charset=utf-8"),
            ("offline page", offline_page(), unavailable, None, "text/html; charset=utf-8"),
            ("not found", not_found_page(), StatusCode::NOT_FOUND, None, "text/html; charset=utf-8"),
            ("not ready page", not_ready_page(), unavailable, Some("5"), "text/html; charset=utf-8"),
        ];
        for (name, resp, status, retry_after, content_type) in cases {
            assert_eq!(resp.status(), status, "{name}");
            assert_eq!(header_value(&resp, "retry-after"), retry_after, "{name}");
            assert_eq!(header_value(&resp, "content-type"), Some(content_type), "{name}");
            let is_page = content_type.starts_with("text/html");
            assert_eq!(header_value(&resp, "x-robots-tag"), is_page.then_some("noindex"), "{name}");
        }
    }

    /// The JSON bodies SDKs branch on.
    #[tokio::test]
    async fn json_bodies_name_their_error() {
        assert_eq!(
            body_string(not_ready_json_response("unconfigured")).await,
            r#"{"error":"unconfigured","retry_after":5}"#
        );
        assert_eq!(body_string(offline_json_response()).await, r#"{"error":"offline"}"#);
    }

    /// The project id reaches the waiting page's script.
    #[tokio::test]
    async fn waiting_page_names_the_project() {
        assert!(body_string(waiting_page("myapp")).await.contains(r#"data-p="myapp""#));
    }

    /// Only a document request gets the page; subresources and API clients get the 503 contract.
    #[tokio::test]
    async fn only_documents_get_the_page() {
        for client in [WakeClient::Asset, WakeClient::Api] {
            let resp = page_or_starting(client, || status_response(StatusCode::IM_A_TEAPOT));
            assert_starting_json(resp).await;
        }
        assert_eq!(page_or_starting(WakeClient::Document, not_found_page).status(), StatusCode::NOT_FOUND);
    }

    /// Once the wake succeeds the original request is served in the same response, for every client class.
    #[tokio::test]
    async fn a_finished_wake_serves_the_proxied_request() {
        for client in [WakeClient::Document, WakeClient::Asset, WakeClient::Api] {
            let guard = Arc::new(WakeGuard::new());
            guard.finish(true);
            let resp = held_wake_response("myapp", client, guard, || async { proxied(StatusCode::CREATED) }).await;
            assert_eq!(resp.status(), StatusCode::CREATED, "{client:?}");
        }
    }

    /// A failed wake never reaches the proxy: documents get the error page, the rest the 503 contract.
    #[tokio::test]
    async fn a_failed_wake_answers_without_proxying() {
        for (client, content_type, retry_after) in
            [(WakeClient::Document, "text/html; charset=utf-8", "30"), (WakeClient::Api, "application/json", "5")]
        {
            let guard = Arc::new(WakeGuard::new());
            guard.finish(false);
            let calls = AtomicUsize::new(0);
            let resp = held_wake_response("myapp", client, guard, || {
                calls.fetch_add(1, Ordering::Relaxed);
                async { proxied(StatusCode::OK) }
            })
            .await;
            assert_eq!(calls.load(Ordering::Relaxed), 0, "{client:?}");
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(header_value(&resp, "content-type"), Some(content_type));
            assert_eq!(header_value(&resp, "retry-after"), Some(retry_after));
        }
    }

    /// How a held request can end, per client class. (The timed-out branch is covered here rather than through
    /// `held_wake_response`, whose budget is process-wide.)
    #[tokio::test]
    async fn held_requests_answer_by_outcome_and_client_class() {
        let answer = |client: WakeClient, waited: Option<bool>, status: Option<StatusCode>| {
            held_outcome_response("myapp", client, waited, status.map(status_response))
        };
        // The app's own answer goes back as is, whatever it is — for every client class.
        for client in [WakeClient::Document, WakeClient::Asset, WakeClient::Api] {
            for status in [StatusCode::CREATED, StatusCode::NOT_FOUND] {
                assert_eq!(answer(client, Some(true), Some(status)).status(), status, "{client:?} {status}");
            }
        }
        // A 502 for a document is the app not answering yet: the waiting page. Assets and API clients get the 502.
        assert_waiting_page(answer(WakeClient::Document, Some(true), Some(StatusCode::BAD_GATEWAY))).await;
        for client in [WakeClient::Asset, WakeClient::Api] {
            assert_eq!(answer(client, Some(true), Some(StatusCode::BAD_GATEWAY)).status(), StatusCode::BAD_GATEWAY);
        }
        // Awake, but nothing answered.
        assert_waiting_page(answer(WakeClient::Document, Some(true), None)).await;
        // The wake failed: the error page, which retries after 30s.
        let failed = answer(WakeClient::Document, Some(false), None);
        assert_eq!(header_value(&failed, "retry-after"), Some("30"));
        assert!(body_string(failed).await.contains("Failed to start the website"));
        // The budget ran out with the wake still going.
        assert_waiting_page(answer(WakeClient::Document, None, None)).await;
        for client in [WakeClient::Asset, WakeClient::Api] {
            for waited in [Some(true), Some(false), None] {
                assert_starting_json(answer(client, waited, None)).await;
            }
        }
    }

    /// No guard means nothing is waking: "ready", so the page reloads into the app.
    #[tokio::test]
    async fn wait_endpoint_answers_ready_without_a_guard() {
        let resp = wake_wait_response(&DashMap::new(), "myapp").await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(header_value(&resp, "content-type"), Some("application/json"));
        assert_eq!(header_value(&resp, "x-l8b-wake"), Some("1"));
        assert_eq!(body_string(resp).await, r#"{"status":"ready"}"#);
    }

    /// A finished guard reports its outcome, behind the same marker header.
    #[tokio::test]
    async fn wait_endpoint_reports_a_finished_guard() {
        for (success, status) in [(true, "ready"), (false, "failed")] {
            let guards = DashMap::new();
            let guard = Arc::new(WakeGuard::new());
            guard.finish(success);
            guards.insert("myapp".to_string(), guard);
            let resp = wake_wait_response(&guards, "myapp").await;
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(header_value(&resp, "x-l8b-wake"), Some("1"));
            assert_eq!(body_string(resp).await, format!(r#"{{"status":"{status}"}}"#));
        }
    }

    /// Cleanup is identity-checked: a newer guard published under the same key outlives the old one's retirement.
    #[test]
    fn retiring_a_guard_spares_its_replacement() {
        fn published(guards: &DashMap<String, Arc<WakeGuard>>) -> Option<Arc<WakeGuard>> {
            guards.get("myapp").map(|guard| guard.value().clone())
        }
        let guards = DashMap::new();
        let old = Arc::new(WakeGuard::new());
        let new = Arc::new(WakeGuard::new());

        // The published guard stays while a finished one somewhere else is retired.
        guards.insert("myapp".to_string(), old.clone());
        remove_guard_if_same(&guards, "myapp", &Arc::new(WakeGuard::new()));
        assert!(Arc::ptr_eq(&published(&guards).unwrap(), &old));

        guards.insert("myapp".to_string(), new.clone());
        remove_guard_if_same(&guards, "myapp", &old);
        assert!(Arc::ptr_eq(&published(&guards).unwrap(), &new));

        remove_guard_if_same(&guards, "myapp", &new);
        assert!(published(&guards).is_none());
    }

    /// The request reaches the upstream as sent — method, path, query, body, end-to-end headers — minus the
    /// hop-by-hop ones; its answer comes back the same way.
    #[tokio::test]
    async fn proxy_forwards_the_request_and_strips_hop_by_hop_headers() {
        let (addr, served) = stub_upstream(&[200]).await;
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "203.0.113.7".parse().unwrap());
        headers.insert(crate::routing::PROXY_SECRET_HEADER, "secret-value".parse().unwrap());
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());

        let resp = proxy_request(
            &reqwest::Client::new(),
            Method::POST,
            &addr,
            Some("/api/items?page=2"),
            &headers,
            Bytes::from_static(b"payload"),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert!(resp.headers().get("keep-alive").is_none(), "hop-by-hop response headers are dropped");
        let echoed = body_string(resp).await.to_ascii_lowercase();
        assert!(echoed.starts_with("post /api/items?page=2 http/1.1"), "{echoed}");
        assert!(echoed.contains("x-forwarded-for: 203.0.113.7"), "{echoed}");
        assert!(!echoed.contains("upgrade:"), "{echoed}");
        assert!(!echoed.contains("x-litebin-proxy"), "{echoed}");
        assert!(!echoed.contains("secret-value"), "{echoed}");
        assert!(echoed.ends_with("payload"), "{echoed}");
        assert_eq!(served.load(Ordering::Relaxed), 1);
    }

    /// Nothing listening: the 502 the wakers branch on.
    #[tokio::test]
    async fn an_unreachable_upstream_answers_502() {
        // A port that was listening a moment ago now refuses connections.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        drop(listener);

        let resp =
            proxy_request(&reqwest::Client::new(), Method::GET, &addr, None, &HeaderMap::new(), Bytes::new()).await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(body_string(resp).await, "Bad gateway");
    }

    /// A 502 is retried within the budget until the upstream answers.
    #[tokio::test]
    async fn proxy_retries_a_502_until_the_upstream_answers() {
        let (addr, served) = stub_upstream(&[502, 200]).await;
        let resp = proxy_with_retry(
            &reqwest::Client::new(),
            Method::GET,
            &Uri::from_static("/"),
            &HeaderMap::new(),
            Bytes::new(),
            &addr,
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(served.load(Ordering::Relaxed), 2);
    }

    /// Past the budget the last 502 is returned as is.
    #[tokio::test]
    async fn proxy_gives_up_at_the_budget() {
        let (addr, _) = stub_upstream(&[502]).await;
        let resp = proxy_with_retry(
            &reqwest::Client::new(),
            Method::GET,
            &Uri::from_static("/"),
            &HeaderMap::new(),
            Bytes::new(),
            &addr,
            Duration::ZERO,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }
}
