use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
struct Captured {
    path: String,
    headers: axum::http::HeaderMap,
    body: Value,
}
struct MockServer {
    port: u16,
    requests: Arc<Mutex<Vec<Captured>>>,
    stop: CancellationToken,
}
impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn mock_server(
    status: StatusCode,
    content_type: &'static str,
    payload: Vec<u8>,
) -> MockServer {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    let app = Router::new().fallback(move |request: Request| {
        let captured = captured.clone();
        let payload = payload.clone();
        async move {
            let (parts, body) = request.into_parts();
            let bytes = to_bytes(body, MAX_BODY).await.unwrap();
            captured.lock().unwrap().push(Captured {
                path: parts.uri.to_string(),
                headers: parts.headers,
                body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            });
            let chunks: Vec<Result<Bytes, io::Error>> = payload
                .chunks(7)
                .map(|b| Ok(Bytes::copy_from_slice(b)))
                .collect();
            Response::builder()
                .status(status)
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from_stream(futures_util::stream::iter(chunks)))
                .unwrap()
        }
    });
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = CancellationToken::new();
    let shutdown = stop.clone();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .unwrap();
    });
    MockServer {
        port,
        requests,
        stop,
    }
}

fn option(name: &str, context_window: Option<u64>) -> AgentModelOption {
    AgentModelOption {
        name: name.to_owned(),
        alias: None,
        is_alias: false,
        context_window,
        reasoning_levels: Vec::new(),
    }
}
fn route(port: u16) -> RouteConfig {
    RouteConfig {
        port,
        key: "synthetic-cpa-key".to_owned(),
        model: "gemini-test-high".to_owned(),
        models: vec![option("gpt-test", None)],
    }
}
fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}
fn envelope() -> Value {
    json!({"model":"native-default","project":"synthetic-project","request":{
        "contents":[{"role":"model","parts":[{"functionCall":{"name":"read_fixture","args":{}},"thoughtSignature":"synthetic-signature"}]}],
        "tools":[{"functionDeclarations":[{"name":"read_fixture","parameters":{"type":"OBJECT","additionalProperties":false}}]}]
    }})
}
fn completion() -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Xin chào"}]},"finishReason":"STOP"}],"usageMetadata":{"totalTokenCount":7}})
}

#[tokio::test]
async fn antigravity_bridge_desktop_catalog_and_analytics_keep_native_auth() {
    let google = mock_server(StatusCode::OK, "application/json", b"{}".to_vec()).await;
    let cpa = mock_server(StatusCode::OK, "application/json", b"{}".to_vec()).await;
    let bridge =
        Bridge::start_with_google(route(cpa.port), format!("http://127.0.0.1:{}", google.port))
            .await
            .unwrap();
    for path in [
        "v1internal/agentPlugins?page_size=1000",
        "v1internal/buildWithGooglePlugins?page_size=1000&page_token=fixture",
    ] {
        let response = client()
            .get(format!("{}/{path}", bridge.endpoint))
            .bearer_auth("synthetic-google-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let rejected = client()
            .post(format!("{}/{path}", bridge.endpoint))
            .bearer_auth("synthetic-google-token")
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
    for method in [
        "writeTrajectoryAcls",
        "recordTrajectoryAnalytics",
        "recordClientEvent",
    ] {
        let response = client()
            .post(format!("{}/v1internal:{method}", bridge.endpoint))
            .bearer_auth("synthetic-google-token")
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    let requests = google.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    assert_eq!(requests[0].path, "/v1internal/agentPlugins?page_size=1000");
    assert_eq!(
        requests[1].path,
        "/v1internal/buildWithGooglePlugins?page_size=1000&page_token=fixture"
    );
    for request in requests.iter() {
        assert_eq!(
            request.headers["authorization"],
            "Bearer synthetic-google-token"
        );
        assert!(!request.headers.contains_key("x-goog-api-key"));
    }
    assert!(cpa.requests.lock().unwrap().is_empty());
    assert_eq!(bridge.stats().completed_responses, 0);
    assert!(bridge.stats().last_error.is_none());
}

#[tokio::test]
async fn antigravity_bridge_real_http_inference_uses_cpa_key_and_selected_model() {
    let mock = mock_server(
        StatusCode::OK,
        "application/json",
        completion().to_string().into_bytes(),
    )
    .await;
    let bridge = Bridge::start(route(mock.port)).await.unwrap();
    let input = envelope();
    let response = client()
        .post(format!("{}/v1internal:generateContent", bridge.endpoint))
        .bearer_auth("synthetic-google-token")
        .header("cookie", "synthetic-cookie")
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"response":completion()})
    );
    let requests = mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].path,
        "/v1beta/models/gemini-test-high:generateContent"
    );
    assert_eq!(requests[0].body, input["request"]);
    assert_eq!(requests[0].headers["x-goog-api-key"], "synthetic-cpa-key");
    assert!(!requests[0].headers.contains_key("authorization"));
    assert!(!requests[0].headers.contains_key("cookie"));
    assert_eq!(bridge.stats().completed_responses, 1);
}

#[tokio::test]
async fn antigravity_bridge_control_plane_keeps_google_auth_separate() {
    let google = mock_server(
        StatusCode::OK,
        "application/json",
        br#"{"currentTier":{"id":"fixture"}}"#.to_vec(),
    )
    .await;
    let cpa = mock_server(StatusCode::OK, "application/json", b"{}".to_vec()).await;
    let bridge =
        Bridge::start_with_google(route(cpa.port), format!("http://127.0.0.1:{}", google.port))
            .await
            .unwrap();
    let response = client()
        .post(format!("{}/v1internal:loadCodeAssist", bridge.endpoint))
        .bearer_auth("synthetic-google-token")
        .header("x-goog-api-key", "must-not-forward")
        .json(&json!({"metadata":{"ideType":"fixture"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap()["currentTier"]["id"],
        "fixture"
    );
    let requests = google.requests.lock().unwrap();
    assert_eq!(
        requests[0].headers["authorization"],
        "Bearer synthetic-google-token"
    );
    assert!(!requests[0].headers.contains_key("x-goog-api-key"));
    assert!(cpa.requests.lock().unwrap().is_empty());
    assert_eq!(bridge.stats().inference_requests, 0);
}

#[tokio::test]
async fn antigravity_bridge_requires_session_path_and_rejects_browser_and_unknown_routes() {
    let mock = mock_server(StatusCode::OK, "application/json", b"{}".to_vec()).await;
    let bridge = Bridge::start(route(mock.port)).await.unwrap();
    let root = bridge.endpoint.rsplit_once('/').unwrap().0;
    for (url, origin, expected) in [
        (
            format!("{root}/v1internal:generateContent"),
            false,
            StatusCode::NOT_FOUND,
        ),
        (
            format!("{}/v1internal:generateContent", bridge.endpoint),
            true,
            StatusCode::FORBIDDEN,
        ),
        (
            format!("{}/v1internal:unknownMethod", bridge.endpoint),
            false,
            StatusCode::NOT_IMPLEMENTED,
        ),
        (
            format!("{}/v1internal:loadCodeAssist", bridge.endpoint),
            false,
            StatusCode::UNAUTHORIZED,
        ),
        (
            format!(
                "{}/v1internal:generateContent?target=elsewhere",
                bridge.endpoint
            ),
            false,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let mut request = client().post(url).json(&envelope());
        if origin {
            request = request.header("origin", "https://example.invalid");
        }
        assert_eq!(request.send().await.unwrap().status(), expected);
    }
    assert!(mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn antigravity_bridge_cpa_http_errors_are_not_successes() {
    let payload = br#"{"error":{"code":429,"message":"Synthetic quota error"}}"#.to_vec();
    let mock = mock_server(
        StatusCode::TOO_MANY_REQUESTS,
        "application/json",
        payload.clone(),
    )
    .await;
    let bridge = Bridge::start(route(mock.port)).await.unwrap();
    let response = client()
        .post(format!("{}/v1internal:generateContent", bridge.endpoint))
        .json(&envelope())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.bytes().await.unwrap().as_ref(), payload);
    assert_eq!(bridge.stats().completed_responses, 0);
    assert_eq!(
        bridge.stats().last_error.as_deref(),
        Some("CPA returned HTTP 429")
    );
}

#[tokio::test]
async fn antigravity_bridge_streams_terminal_response_and_updates_model_without_rebinding() {
    let payload = format!(": keepalive\r\n\r\ndata: {}\r\n\r\n", completion());
    let mock = mock_server(StatusCode::OK, "text/event-stream", payload.into_bytes()).await;
    let bridge = Bridge::start(route(mock.port)).await.unwrap();
    let mut updated = route(mock.port);
    updated.model = "gemini-another".to_owned();
    bridge.update(updated).unwrap();
    let response = client()
        .post(format!(
            "{}/v1internal:streamGenerateContent?alt=sse",
            bridge.endpoint
        ))
        .json(&envelope())
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let text = response.text().await.unwrap();
    assert!(text.starts_with(": keepalive\n\n"));
    let wrapped: Value = serde_json::from_str(text.split_once("data: ").unwrap().1.trim()).unwrap();
    assert_eq!(wrapped, json!({"response":completion()}));
    assert_eq!(
        mock.requests.lock().unwrap()[0].path,
        "/v1beta/models/gemini-another:streamGenerateContent?alt=sse"
    );
    assert_eq!(bridge.stats().completed_responses, 1);
}

#[test]
fn antigravity_bridge_sse_survives_all_byte_boundaries_and_preserves_tool_signatures() {
    let response = json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"read_fixture","args":{"text":"Chào anh"}},"thoughtSignature":"synthetic-signature"}]},"finishReason":"STOP"}]});
    let wire = format!("id: fixture\r\ndata: {response}\r\n\r\n").into_bytes();
    for boundary in 0..=wire.len() {
        let mut decoder = SseDecoder::default();
        let mut events = decoder.push(&wire[..boundary]).unwrap();
        events.extend(decoder.push(&wire[boundary..]).unwrap());
        decoder.finish().unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].finished);
        let text = std::str::from_utf8(&events[0].bytes).unwrap();
        let actual: Value =
            serde_json::from_str(text.split_once("data: ").unwrap().1.trim()).unwrap();
        assert_eq!(actual, json!({"response":response}));
    }
}

#[test]
fn antigravity_bridge_sse_rejects_invalid_truncated_and_oversized_events() {
    for wire in [
        b"data: nope\n\n".as_slice(),
        b"data: [DONE]\n\n",
        b"data: \xff\n\n",
        b"data: {}\n\n",
    ] {
        assert!(SseDecoder::default().push(wire).is_err());
    }
    let mut decoder = SseDecoder::default();
    decoder.push(b"data: {\"candidates\":[]}").unwrap();
    assert!(decoder.finish().is_err());
    assert!(SseDecoder::default()
        .push(&vec![b'x'; MAX_EVENT + 1])
        .is_err());
}

#[tokio::test]
async fn antigravity_bridge_incomplete_stream_is_not_counted_as_completed() {
    let mock = mock_server(
        StatusCode::OK,
        "text/event-stream",
        b"data: {\"candidates\":[]}\n\n".to_vec(),
    )
    .await;
    let bridge = Bridge::start(route(mock.port)).await.unwrap();
    let result = client()
        .post(format!(
            "{}/v1internal:streamGenerateContent",
            bridge.endpoint
        ))
        .json(&envelope())
        .send()
        .await;
    if let Ok(response) = result {
        assert!(response.bytes().await.is_err());
    }
    assert_eq!(bridge.stats().completed_responses, 0);
    assert_eq!(
        bridge.stats().last_error.as_deref(),
        Some("CPA stream ended without a completion")
    );
}

struct DropSignal(Arc<AtomicBool>);
impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn antigravity_bridge_client_disconnect_cancels_upstream_stream() {
    let dropped = Arc::new(AtomicBool::new(false));
    let tracked = dropped.clone();
    let app = Router::new().fallback(move || {
        let tracked = tracked.clone();
        async move {
            let stream = async_stream::stream! {
                let _guard = DropSignal(tracked);
                yield Ok::<_, io::Error>(Bytes::from_static(b"data: {\"candidates\":[]}\n\n"));
                std::future::pending::<()>().await;
            };
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap()
        }
    });
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let bridge = Bridge::start(route(port)).await.unwrap();
    let response = client()
        .post(format!(
            "{}/v1internal:streamGenerateContent",
            bridge.endpoint
        ))
        .json(&envelope())
        .send()
        .await
        .unwrap();
    let mut stream = response.bytes_stream();
    stream.next().await.unwrap().unwrap();
    drop(stream);
    let result = tokio::time::timeout(Duration::from_secs(3), async {
        while !dropped.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    server.abort();
    assert!(
        result.is_ok(),
        "upstream body survived a disconnected desktop"
    );
    assert_eq!(bridge.stats().completed_responses, 0);
}

#[test]
fn antigravity_bridge_rejects_invalid_route_and_does_not_mutate_request() {
    for model in [
        "",
        "../private",
        "model?key=private",
        "model\r\nheader",
        " model",
    ] {
        let mut config = route(8317);
        config.model = model.to_owned();
        assert!(validate_route(&config).is_err());
    }
    let input = envelope();
    let bytes = serde_json::to_vec(&input).unwrap();
    assert_eq!(
        prepare_request(&bytes, "generateContent").unwrap(),
        input["request"]
    );
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), input);
}

#[tokio::test]
async fn antigravity_bridge_count_tokens_preserves_its_distinct_response_contract() {
    let mock = mock_server(
        StatusCode::OK,
        "application/json",
        br#"{"totalTokens":17}"#.to_vec(),
    )
    .await;
    let bridge = Bridge::start(route(mock.port)).await.unwrap();
    let response = client()
        .post(format!("{}/v1internal:countTokens", bridge.endpoint))
        .json(&envelope())
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.json::<Value>().await.unwrap(),
        json!({"totalTokens":17})
    );
    assert_eq!(bridge.stats().completed_responses, 0);
}

#[tokio::test]
async fn antigravity_bridge_drop_closes_its_listener() {
    let mock = mock_server(
        StatusCode::OK,
        "application/json",
        completion().to_string().into_bytes(),
    )
    .await;
    let bridge = Bridge::start(route(mock.port)).await.unwrap();
    let endpoint = bridge.endpoint.clone();
    drop(bridge);
    let stopped = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if client()
                .post(format!("{endpoint}/v1internal:generateContent"))
                .json(&envelope())
                .send()
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(stopped.is_ok());
}

#[test]
fn antigravity_bridge_adds_cpa_models_to_desktop_catalog() {
    let models = [
        option("gpt-test", Some(200_000)),
        option("bad/id", None),
        option("gpt-image-test", None),
        option("claude-test", None),
    ];
    let mut doc = json!({
        "models": {
            "native": {"model": "MODEL_PLACEHOLDER_M334"},
            "MODEL_PLACEHOLDER_M335": {"model": "NATIVE"},
        },
        "groupedModels": {"native": {"displayName": "Native"}},
        "agentModelSorts": [{"displayName": "Agent", "groups": [
            {"displayName": "Other", "modelIds": ["other"]},
            {"displayName": "Recommended", "modelIds": ["native"]},
        ]}],
    });
    inject_catalog(&mut doc, &models);
    // `gpt-test` uses default 4 efforts (low, medium, high, xhigh);
    // `claude-test` gets full Claude 7 efforts (none, minimal, low, medium, high, xhigh, max).
    let gpt = &doc["models"]["byom/gpt-test-high"];
    assert_eq!(gpt["model"], "MODEL_PLACEHOLDER_M338");
    assert_eq!(gpt["modelUrl"], "gemini-api://gpt-test__high");
    assert_eq!(gpt["displayName"], "gpt-test (Evel) (High)");
    assert_eq!(gpt["thinkingLevel"], 3);
    assert_eq!(doc["models"]["byom/gpt-test-low"]["model"], "MODEL_PLACEHOLDER_M336");
    assert_eq!(doc["models"]["byom/gpt-test-xhigh"]["thinkingLevel"], 4);
    assert_eq!(gpt["maxTokens"], 240_000);

    let claude_none = &doc["models"]["byom/claude-test-none"];
    assert_eq!(claude_none["model"], "MODEL_PLACEHOLDER_M340");
    assert_eq!(claude_none["supportsThinking"], false);
    assert!(claude_none.get("thinkingLevel").is_none());
    let claude_max = &doc["models"]["byom/claude-test-max"];
    assert_eq!(claude_max["modelUrl"], "gemini-api://claude-test__max");
    assert_eq!(claude_max["displayName"], "claude-test (Evel) (Max)");
    assert_eq!(claude_max["thinkingLevel"], 4);
    assert_eq!(doc["models"].as_object().unwrap().len(), 13);
    assert_eq!(doc["groupedModels"]["byom/gpt-test"]["defaultThinkingSuffix"], "medium");
    assert_eq!(doc["groupedModels"]["byom/claude-test"]["defaultThinkingSuffix"], "high");
    assert_eq!(doc["groupedModels"]["byom/gpt-test"]["supportedThinkingLevels"][0],
        json!({"thinkingSuffix": "low", "thinkingDisplayName": "Low"}));
    assert_eq!(doc["groupedModels"]["byom/claude-test"]["supportedThinkingLevels"].as_array().unwrap().len(), 7);
    assert_eq!(
        doc["agentModelSorts"][0]["groups"][1]["modelIds"],
        json!([
            "native",
            "byom/gpt-test-low", "byom/gpt-test-medium", "byom/gpt-test-high", "byom/gpt-test-xhigh",
            "byom/claude-test-none", "byom/claude-test-minimal", "byom/claude-test-low",
            "byom/claude-test-medium", "byom/claude-test-high", "byom/claude-test-xhigh", "byom/claude-test-max"
        ])
    );
    assert_eq!(doc["agentModelSorts"][0]["groups"][0]["modelIds"], json!(["other"]));
    let once = doc.clone();
    inject_catalog(&mut doc, &models);
    assert_eq!(doc, once);

    // Desktop 2.38: the Recommended sort holds one unnamed group.
    let mut doc = json!({"models": {}, "agentModelSorts": [
        {"displayName": "Recommended", "groups": [{"modelIds": ["native-high"]}]}]});
    inject_catalog(&mut doc, &models);
    assert_eq!(
        doc["agentModelSorts"],
        json!([{"displayName": "Recommended", "groups": [{"modelIds": [
            "native-high",
            "byom/gpt-test-low", "byom/gpt-test-medium", "byom/gpt-test-high", "byom/gpt-test-xhigh",
            "byom/claude-test-none", "byom/claude-test-minimal", "byom/claude-test-low",
            "byom/claude-test-medium", "byom/claude-test-high", "byom/claude-test-xhigh", "byom/claude-test-max"
        ]}]}])
    );

    let mut doc = json!({"models": {}});
    inject_catalog(&mut doc, &models);
    assert!(doc.get("groupedModels").is_none());
    assert_eq!(
        doc["agentModelSorts"],
        json!([{"displayName": "Recommended", "groups": [{"displayName": "Recommended",
            "modelIds": [
                "byom/gpt-test-low", "byom/gpt-test-medium", "byom/gpt-test-high", "byom/gpt-test-xhigh",
                "byom/claude-test-none", "byom/claude-test-minimal", "byom/claude-test-low",
                "byom/claude-test-medium", "byom/claude-test-high", "byom/claude-test-xhigh", "byom/claude-test-max"
            ]}]}])
    );

    let full: serde_json::Map<String, Value> = (334..366)
        .map(|n| (format!("n{n}"), json!({"model": format!("MODEL_PLACEHOLDER_M{n}")})))
        .collect();
    for mut doc in [json!({"models": full}), json!({"models": []}), json!([])] {
        let before = doc.clone();
        inject_catalog(&mut doc, &models);
        assert_eq!(doc, before);
    }
}

#[tokio::test]
async fn antigravity_bridge_catalog_response_offers_cpa_models() {
    let google = mock_server(StatusCode::OK, "application/json", br#"{"models":{}}"#.to_vec()).await;
    let bridge =
        Bridge::start_with_google(route(8317), format!("http://127.0.0.1:{}", google.port))
            .await
            .unwrap();
    let catalog: Value = client()
        .post(format!("{}/v1internal:fetchAvailableModels", bridge.endpoint))
        .bearer_auth("synthetic-google-token")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(catalog["models"]["byom/gpt-test-high"]["modelUrl"], "gemini-api://gpt-test__high");
}

#[tokio::test]
async fn antigravity_bridge_gemini_api_route_uses_the_picked_cpa_model() {
    let call = json!({"candidates":[{"content":{"role":"model","parts":[
        {"functionCall":{"name":"read_fixture","args":{}}}]},"finishReason":"STOP"}]});
    let sse = mock_server(
        StatusCode::OK,
        "text/event-stream",
        format!("data: {call}\n\n").into_bytes(),
    )
    .await;
    let bridge = Bridge::start(route(sse.port)).await.unwrap();
    let input = json!({"contents":[{"role":"user","parts":[{"text":"Chào"}]}]});
    let response = client()
        .post(format!(
            "{}/v1beta/models/gpt-test__high:streamGenerateContent?alt=sse",
            bridge.endpoint
        ))
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    let event: Value = serde_json::from_str(text.split_once("data: ").unwrap().1.trim()).unwrap();
    let mut expected = call.clone();
    expected["candidates"][0]["content"]["parts"][0]["thoughtSignature"] = json!(SKIP_SIGNATURE);
    assert_eq!(event, expected);
    {
        let requests = sse.requests.lock().unwrap();
        assert_eq!(
            requests[0].path,
            "/v1beta/models/gpt-test(high):streamGenerateContent?alt=sse"
        );
        assert_eq!(requests[0].body, input);
        assert_eq!(requests[0].headers["x-goog-api-key"], "synthetic-cpa-key");
    }
    assert_eq!(bridge.stats().completed_responses, 1);

    // A client that drops the base path authenticates with the session key.
    let json_mock = mock_server(
        StatusCode::OK,
        "application/json",
        completion().to_string().into_bytes(),
    )
    .await;
    bridge.update(route(json_mock.port)).unwrap();
    let root = bridge.endpoint.rsplit_once('/').unwrap().0;
    let response = client()
        .post(format!("{root}/v1beta/models/gpt-test:generateContent"))
        .header("x-goog-api-key", &bridge.gemini_key)
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(response.json::<Value>().await.unwrap(), completion());

    for (url, key, expected) in [
        (format!("{root}/v1beta/models/gpt-test:generateContent"), "", StatusCode::NOT_FOUND),
        (format!("{root}/v1beta/models/gpt-test:generateContent"), "wrong", StatusCode::NOT_FOUND),
        (format!("{}/v1beta/models/gpt-test__extreme:generateContent", bridge.endpoint), "", StatusCode::NOT_FOUND),
        (format!("{root}/v1internal:generateContent"), bridge.gemini_key.as_str(), StatusCode::NOT_FOUND),
        (format!("{}/v1beta/models/gemini-test-high:generateContent", bridge.endpoint), "", StatusCode::NOT_FOUND),
        (format!("{}/v1beta/models/..%2Fx:generateContent", bridge.endpoint), "", StatusCode::NOT_FOUND),
    ] {
        let response = client()
            .post(url)
            .header("x-goog-api-key", key)
            .json(&input)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert_eq!(json_mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn antigravity_bridge_injects_full_claude_efforts_and_routes_extended_levels() {
    let mut claude = option("claude-opus-4-7", Some(1_000_000));
    claude.reasoning_levels = vec![
        "none".to_owned(),
        "minimal".to_owned(),
        "low".to_owned(),
        "medium".to_owned(),
        "high".to_owned(),
        "xhigh".to_owned(),
        "max".to_owned(),
    ];
    let mut doc = json!({
        "models": {},
        "groupedModels": {"native": {"displayName": "Native"}},
        "agentModelSorts": [{"displayName": "Recommended", "groups": [{"displayName": "Recommended", "modelIds": []}]}],
    });
    inject_catalog(&mut doc, &[claude.clone()]);
    let models_map = doc["models"].as_object().unwrap();
    assert_eq!(models_map.len(), 7);
    let suffixes: Vec<&str> = doc["groupedModels"]["byom/claude-opus-4-7"]
        ["supportedThinkingLevels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["thinkingSuffix"].as_str())
        .collect();
    assert_eq!(
        suffixes,
        vec!["none", "minimal", "low", "medium", "high", "xhigh", "max"]
    );
    assert_eq!(
        doc["groupedModels"]["byom/claude-opus-4-7"]["defaultThinkingSuffix"],
        "high"
    );
    // Off effort disables thinking and omits thinkingLevel.
    let none_entry = &doc["models"]["byom/claude-opus-4-7-none"];
    assert_eq!(none_entry["supportsThinking"], json!(false));
    assert!(none_entry.get("thinkingLevel").is_none());
    let max_entry = &doc["models"]["byom/claude-opus-4-7-max"];
    assert_eq!(max_entry["supportsThinking"], json!(true));
    assert_eq!(max_entry["thinkingLevel"], json!(4));
    assert_eq!(max_entry["modelUrl"], json!("gemini-api://claude-opus-4-7__max"));

    // Live bridge routes extended effort suffixes to CPA inline syntax.
    let json_mock = mock_server(
        StatusCode::OK,
        "application/json",
        completion().to_string().into_bytes(),
    )
    .await;
    let bridge = Bridge::start(RouteConfig {
        port: json_mock.port,
        key: "synthetic-cpa-key".to_owned(),
        model: "claude-opus-4-7".to_owned(),
        models: vec![claude],
    })
    .await
    .unwrap();
    let input = json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]});
    for level in ["none", "minimal", "xhigh", "max", "ultra"] {
        let response = client()
            .post(format!(
                "{}/v1beta/models/claude-opus-4-7__{level}:generateContent",
                bridge.endpoint
            ))
            .json(&input)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "level {level}");
    }
    let paths: Vec<String> = json_mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|req| req.path.clone())
        .collect();
    assert_eq!(
        paths,
        vec![
            "/v1beta/models/claude-opus-4-7(none):generateContent",
            "/v1beta/models/claude-opus-4-7(minimal):generateContent",
            "/v1beta/models/claude-opus-4-7(xhigh):generateContent",
            "/v1beta/models/claude-opus-4-7(max):generateContent",
            "/v1beta/models/claude-opus-4-7(ultra):generateContent",
        ]
    );
}

#[test]
fn antigravity_bridge_compacts_efforts_within_32_placeholder_slots() {
    let models: Vec<AgentModelOption> = (0..10)
        .map(|i| {
            let mut m = option(&format!("claude-opus-4-7-v{i}"), Some(1_000_000));
            m.reasoning_levels = vec![
                "none".to_owned(),
                "minimal".to_owned(),
                "low".to_owned(),
                "medium".to_owned(),
                "high".to_owned(),
                "xhigh".to_owned(),
                "max".to_owned(),
            ];
            m
        })
        .collect();
    let mut doc = json!({
        "models": {},
        "groupedModels": {"native": {"displayName": "Native"}},
        "agentModelSorts": [{"displayName": "Recommended", "groups": [{"displayName": "Recommended", "modelIds": []}]}],
    });
    inject_catalog(&mut doc, &models);
    let models_map = doc["models"].as_object().unwrap();
    assert!(models_map.len() <= 32, "got {} entries", models_map.len());
    // Every model must receive at least one slot (none dropped).
    for i in 0..10 {
        let prefix = format!("byom/claude-opus-4-7-v{i}");
        assert!(
            models_map.keys().any(|k| k == &prefix || k.starts_with(&format!("{prefix}-"))),
            "missing model v{i}"
        );
    }
    // Every placeholder stays inside MODEL_PLACEHOLDER_M334..M365.
    for entry in models_map.values() {
        let enum_name = entry["model"].as_str().unwrap();
        let num: u32 = enum_name
            .strip_prefix("MODEL_PLACEHOLDER_M")
            .unwrap()
            .parse()
            .unwrap();
        assert!((334..=365).contains(&num), "out of range enum {enum_name}");
    }
}
