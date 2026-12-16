//! Issue #10 — live log stream: the request card appears while the request is
//! in flight, spins with a locally ticking duration, and shows real progress
//! (serving provider from the `streaming` attempt row, live output characters
//! from the in-memory snapshot) without polluting terminal accounting.

use axum::{Router, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    address
}

/// One OpenAI SSE frame with a text delta.
fn delta_frame(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"id":"chatcmpl-live","object":"chat.completion.chunk","model":"upstream-model","choices":[{"index":0,"delta":{"content":text}}]})
    )
}

fn usage_frame() -> String {
    format!(
        "data: {}\n\n",
        json!({"id":"chatcmpl-live","object":"chat.completion.chunk","model":"upstream-model","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4}})
    )
}

fn stop_frame() -> String {
    format!(
        "data: {}\n\n",
        json!({"id":"chatcmpl-live","object":"chat.completion.chunk","model":"upstream-model","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]})
    )
}

/// SSE upstream that sends the first delta immediately and then waits for
/// per-step signals before each following frame, so tests observe the
/// in-flight state deterministically instead of racing a fixed delay.
async fn gated_sse_upstream(steps: mpsc::Receiver<String>) -> SocketAddr {
    let steps = std::sync::Arc::new(tokio::sync::Mutex::new(steps));
    serve(Router::new().fallback(post(move || {
        let steps = steps.clone();
        async move {
            let first = delta_frame("你好");
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(first);
                // The guard lives INSIDE the stream so it survives the handler
                // return; the body drains the channel until it closes.
                let mut steps = steps.lock().await;
                while let Some(frame) = steps.recv().await {
                    yield Ok::<_, std::io::Error>(frame);
                }
            };
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from_stream(stream))
                .unwrap()
        }
    })))
    .await
}

/// Store with one OpenAI provider pointed at `upstream`, one default route
/// `chat` → `upstream-model`, and one wildcard client key. Returns the key.
async fn gateway_fixture(db: &str, upstream: SocketAddr) -> (Store, String) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join(db)).await.unwrap();
    // Keep the directory alive for the test's lifetime.
    std::mem::forget(directory);
    let provider_id = store
        .create_provider(
            NewProvider {
                name: "live-upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap()
        .id;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider_id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "test".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap()
        .plaintext;
    (store, key)
}

/// Polls `check` until it returns Some, failing after ~10 s. State-based, so a
/// loaded runner stretches the wait instead of breaking the assertion.
async fn eventually<T, F, Fut>(mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    for _ in 0..400 {
        if let Some(value) = check().await {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition never became true within 10 s");
}

async fn login(client: &reqwest::Client, base: &str) -> String {
    let bootstrap = client
        .post(format!("{base}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"live-test-password","token":"test"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let login = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"live-test-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

/// Reads whole SSE frames until one carries a `data:` line, then parses it.
async fn next_event(response: &mut reqwest::Response) -> Value {
    let mut buffer = String::new();
    loop {
        if let Some(end) = buffer.find("\n\n") {
            let frame: String = buffer.drain(..end + 2).collect();
            let payload = frame
                .lines()
                .find_map(|line| line.strip_prefix("data:").map(str::trim_start));
            if let Some(payload) = payload {
                return serde_json::from_str(payload).unwrap();
            }
        }
        let chunk = response.chunk().await.unwrap().unwrap();
        buffer.push_str(std::str::from_utf8(&chunk).unwrap());
    }
}

/// Drains SSE chunks until one carries `needle`. The relay emits a synthesized
/// start frame before the first upstream delta, so the first chunk is not it.
async fn read_until(response: &mut reqwest::Response, needle: &str) {
    let mut seen = String::new();
    while let Some(chunk) = response.chunk().await.unwrap() {
        seen.push_str(std::str::from_utf8(&chunk).unwrap());
        if seen.contains(needle) {
            return;
        }
    }
    panic!("stream ended without {needle}: {seen}");
}

#[tokio::test]
async fn inflight_stream_announces_resolves_provider_and_reports_live_progress() {
    let (steps_tx, steps_rx) = mpsc::channel::<String>(8);
    let upstream = gated_sse_upstream(steps_rx).await;
    let (store, key) = gateway_fixture("live-inflight.db", upstream).await;
    let state = AppState::for_testing(store.clone()).await;
    let base = format!("http://{}", serve(app(state.clone())).await);
    let client = reqwest::Client::new();
    let cookie = login(&client, &base).await;

    // Subscribe BEFORE the inference request so the start hint cannot be missed.
    let mut events = client
        .get(format!("{base}/api/v1/events"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(events.status(), 200);

    let mut response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    // The start hint carries requests only — starting a request changes no aggregate.
    let event = tokio::time::timeout(Duration::from_secs(5), next_event(&mut events))
        .await
        .expect("request start event");
    assert_eq!(event["domains"], json!(["requests"]));

    // First frame consumed: the row is in flight, the streaming attempt
    // resolves the serving provider/model, and the live snapshot counts the
    // delta TEXT (2 code points), not invented tokens.
    read_until(&mut response, "你好").await;
    let requests = store.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let request_id = requests[0].id.clone();
    assert!(
        requests[0].status == "routing" || requests[0].status == "pending",
        "{}",
        requests[0].status
    );
    assert_eq!(requests[0].requested_model, "chat");
    assert_eq!(requests[0].model, "upstream-model");
    assert_eq!(requests[0].provider.as_deref(), Some("live-upstream"));
    // The measured first-byte time is already persisted while the body streams,
    // so the live card can show TTFT and a generation-window speed.
    assert!(requests[0].first_byte_ms.is_some());
    let attempts = store.attempts(&request_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "streaming");

    let live = state.live.snapshot();
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].request_id, request_id);
    assert_eq!(live[0].output_chars, 2);
    assert_eq!(live[0].output_tokens, 0);
    let wire: Value = client
        .get(format!("{base}/api/v1/requests/live"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(wire["requests"][0]["request_id"], json!(request_id));
    assert_eq!(wire["requests"][0]["output_chars"], json!(2));

    // Aggregates must not see the in-flight request at all.
    let analytics: Value = client
        .get(format!("{base}/api/v1/analytics?period=all"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(analytics["by_provider"].as_array().unwrap().len(), 0);
    // The in-flight request is an arrival, but not a success, failure or
    // cancellation while it is still pending/routing.
    assert_eq!(analytics["requests"], json!(1));
    assert_eq!(analytics["successful"], json!(0));
    assert_eq!(analytics["failed"], json!(0));
    assert_eq!(analytics["cancelled"], json!(0));
    assert_eq!(analytics["in_flight"], json!(1));
    let usage: Value = client
        .get(format!("{base}/api/v1/usage?period=all&group_by=key"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage["groups"].as_array().unwrap().len(), 0);
    let routing: Value = client
        .get(format!("{base}/api/v1/usage/routing?window=60"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(routing["records"].as_array().unwrap().len(), 0);
    let pulse: Value = client
        .get(format!("{base}/api/v1/usage/live?window=60"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pulse["groups"].as_array().unwrap().len(), 0);

    // Drive the stream to its end; the terminal hint carries analytics too.
    steps_tx.send(usage_frame()).await.unwrap();
    steps_tx.send(stop_frame()).await.unwrap();
    steps_tx.send("data: [DONE]\n\n".into()).await.unwrap();
    drop(steps_tx);
    let mut body = String::new();
    while let Some(chunk) = response.chunk().await.unwrap() {
        body.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    assert!(body.contains("[DONE]"), "{body}");
    // The serving-attempt hint (requests only) precedes the terminal hint;
    // skip past it to the one carrying analytics.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = next_event(&mut events).await;
            if event["domains"] == json!(["requests", "analytics"]) {
                return event;
            }
            assert_eq!(event["domains"], json!(["requests"]), "{event}");
        }
    })
    .await
    .expect("terminal event");

    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    assert_eq!(requests[0].input_tokens, 10);
    assert_eq!(requests[0].output_tokens, 4);
    // The streaming placeholder was concluded IN PLACE: still exactly one attempt.
    let attempts = store.attempts(&request_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "success");
    assert_eq!(attempts[0].input_tokens, 10);
    assert_eq!(attempts[0].output_tokens, 4);
    assert!(state.live.snapshot().is_empty());
    let analytics: Value = client
        .get(format!("{base}/api/v1/analytics?period=all"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(analytics["by_provider"][0]["attempts"], json!(1));
    assert_eq!(analytics["by_provider"][0]["successful_attempts"], json!(1));
    assert_eq!(analytics["by_provider"][0]["successful_requests"], json!(1));
    assert_eq!(analytics["requests"], json!(1));
    assert_eq!(analytics["successful"], json!(1));
    assert_eq!(analytics["failed"], json!(0));
    assert_eq!(analytics["cancelled"], json!(0));
    assert_eq!(analytics["in_flight"], json!(0));
}

#[tokio::test]
async fn client_disconnect_cancels_the_streaming_placeholder_and_clears_live() {
    let (_steps_tx, steps_rx) = mpsc::channel::<String>(8);
    // Keep the sender alive so the upstream stays open after the first frame.
    let upstream = gated_sse_upstream(steps_rx).await;
    let (store, key) = gateway_fixture("live-disconnect.db", upstream).await;
    let state = AppState::for_testing(store.clone()).await;
    let base = format!("http://{}", serve(app(state.clone())).await);
    let client = reqwest::Client::new();
    let cookie = login(&client, &base).await;

    let mut response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    read_until(&mut response, "你好").await;
    assert_eq!(state.live.snapshot().len(), 1);
    // Client goes away mid-stream.
    drop(response);

    let requests = eventually(|| async {
        let requests = store.requests().await.ok()?;
        (requests.len() == 1 && requests[0].status == "cancelled").then_some(requests)
    })
    .await;
    assert_eq!(requests[0].status, "cancelled");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "cancelled");
    assert!(state.live.snapshot().is_empty());
    // A client cancellation is its own category: neither a failure nor an
    // in-flight request, and its cancelled attempt carries no provider health.
    let analytics: Value = client
        .get(format!("{base}/api/v1/analytics?period=all"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(analytics["requests"], json!(1));
    assert_eq!(analytics["successful"], json!(0));
    assert_eq!(analytics["failed"], json!(0));
    assert_eq!(analytics["cancelled"], json!(1));
    assert_eq!(analytics["in_flight"], json!(0));
    assert_eq!(analytics["by_provider"].as_array().unwrap().len(), 0);
}

/// One active stream plus one completed request: terminal aggregates must see
/// ONLY the completed request — the streaming placeholder must not add an
/// attempt, drag the provider's mean latency, or count as priced coverage.
#[tokio::test]
async fn active_stream_does_not_pollute_aggregates_beside_a_completed_request() {
    let (steps_tx, steps_rx) = mpsc::channel::<String>(8);
    let upstream = gated_sse_upstream(steps_rx).await;
    let (store, key) = gateway_fixture("live-mixed.db", upstream).await;
    // Configure prices so PRICED_EXISTS has something to (mis)classify.
    let provider_id = store.providers().await.unwrap()[0].id;
    store
        .set_model_price(provider_id, "upstream-model", 1_000_000, 2_000_000, 0, 0)
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let base = format!("http://{}", serve(app(state.clone())).await);
    let client = reqwest::Client::new();
    let cookie = login(&client, &base).await;

    // Completed request first (non-streaming JSON path).
    let json_upstream = serve(Router::new().fallback(post(|| async {
        axum::Json(json!({"id":"msg_done","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}))
    })))
    .await;
    // Point the provider at the JSON upstream for the completed request, then
    // back at the gated SSE upstream for the active stream.
    store
        .sync_provider_endpoints(provider_id, &[format!("http://{json_upstream}")])
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let completed = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(completed.status(), 200);
    store
        .sync_provider_endpoints(provider_id, &[format!("http://{upstream}")])
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();

    // Active stream: first delta consumed, body still open.
    let mut response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    read_until(&mut response, "你好").await;
    assert_eq!(state.live.snapshot().len(), 1);

    let analytics: Value = client
        .get(format!("{base}/api/v1/analytics?period=all"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Provider health sees exactly the completed request's one attempt.
    assert_eq!(analytics["by_provider"].as_array().unwrap().len(), 1);
    assert_eq!(analytics["by_provider"][0]["attempts"], json!(1));
    assert_eq!(analytics["by_provider"][0]["requests"], json!(1));
    assert_eq!(analytics["by_provider"][0]["successful_attempts"], json!(1));
    assert_eq!(analytics["by_provider"][0]["successful_requests"], json!(1));
    // The active stream is counted as an arrival and in flight, never as a
    // failure: the completed request is the only success.
    assert_eq!(analytics["requests"], json!(2));
    assert_eq!(analytics["successful"], json!(1));
    assert_eq!(analytics["failed"], json!(0));
    assert_eq!(analytics["cancelled"], json!(0));
    assert_eq!(analytics["in_flight"], json!(1));
    // Coverage: only the completed request is priced; the active one is not
    // classified until its terminal outcome bills it.
    assert_eq!(analytics["priced_requests"], json!(1));
    assert_eq!(analytics["unpriced_requests"], json!(1));
    let usage: Value = client
        .get(format!("{base}/api/v1/usage?period=all&group_by=key"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(usage["groups"][0]["requests"], json!(1));
    let routing: Value = client
        .get(format!("{base}/api/v1/usage/routing?window=60"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(routing["records"].as_array().unwrap().len(), 1);

    // Finish the stream; the completed request's aggregates stay intact and
    // the former placeholder joins them as a real attempt.
    steps_tx.send(usage_frame()).await.unwrap();
    steps_tx.send(stop_frame()).await.unwrap();
    steps_tx.send("data: [DONE]\n\n".into()).await.unwrap();
    drop(steps_tx);
    while response.chunk().await.unwrap().is_some() {}
    let analytics: Value = client
        .get(format!("{base}/api/v1/analytics?period=all"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(analytics["by_provider"][0]["attempts"], json!(2));
    assert_eq!(analytics["by_provider"][0]["requests"], json!(2));
    assert_eq!(analytics["by_provider"][0]["successful_attempts"], json!(2));
    assert_eq!(analytics["by_provider"][0]["successful_requests"], json!(2));
    assert_eq!(analytics["requests"], json!(2));
    assert_eq!(analytics["successful"], json!(2));
    assert_eq!(analytics["failed"], json!(0));
    assert_eq!(analytics["cancelled"], json!(0));
    assert_eq!(analytics["in_flight"], json!(0));
    assert_eq!(analytics["priced_requests"], json!(2));
    assert_eq!(analytics["unpriced_requests"], json!(0));
}

/// The console's ONLY re-read trigger while a stream is open is a requests
/// event: the start hint fires before route selection, so a read it triggers
/// lands before the serving provider/TTFT exist. A second requests-only hint
/// must follow the streaming attempt + first-byte writes, or the in-flight
/// card shows no provider/model/TTFT until the terminal row.
#[tokio::test]
async fn serving_attempt_and_first_byte_publish_a_requests_hint() {
    let (steps_tx, steps_rx) = mpsc::channel::<String>(8);
    let upstream = gated_sse_upstream(steps_rx).await;
    let (store, key) = gateway_fixture("live-hint.db", upstream).await;
    let state = AppState::for_testing(store.clone()).await;
    let base = format!("http://{}", serve(app(state.clone())).await);
    let client = reqwest::Client::new();
    let cookie = login(&client, &base).await;
    let mut events = client
        .get(format!("{base}/api/v1/events"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(events.status(), 200);
    let mut response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // First hint: the new row exists (provider still unresolved).
    let event = tokio::time::timeout(Duration::from_secs(5), next_event(&mut events))
        .await
        .expect("request start event");
    assert_eq!(event["domains"], json!(["requests"]));
    // Second hint: the streaming attempt + TTFT are persisted; a requests
    // read triggered NOW resolves the serving channel on the in-flight card.
    let event = tokio::time::timeout(Duration::from_secs(5), next_event(&mut events))
        .await
        .expect("serving-attempt event");
    assert_eq!(event["domains"], json!(["requests"]));
    // The hint is published after both writes completed, so the console's
    // read resolves the serving channel immediately (the list is a bare array).
    let wire: Value = client
        .get(format!("{base}/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = &wire[0];
    assert_eq!(row["provider"], json!("live-upstream"));
    assert_eq!(row["model"], json!("upstream-model"));
    assert!(row["first_byte_ms"].is_number(), "{row:?}");
    // Finish the stream so no task outlives the test.
    steps_tx.send(stop_frame()).await.unwrap();
    steps_tx.send("data: [DONE]\n\n".into()).await.unwrap();
    drop(steps_tx);
    while response.chunk().await.unwrap().is_some() {}
}
