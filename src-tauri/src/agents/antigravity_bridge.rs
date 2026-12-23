//! Loopback adapter for the desktop's Cloud Code transport.
//! Account/login calls retain Google's authentication; inference uses CPA only.
//! CPA models are also added to the desktop's model picker as `gemini-api://`
//! entries, which the desktop calls through `GOOGLE_GEMINI_BASE_URL`.

use crate::AgentModelOption;
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{Request, State},
    http::{header, Method, Response, StatusCode},
    Router,
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const MAX_BODY: usize = 32 * 1024 * 1024;
const MAX_EVENT: usize = 4 * 1024 * 1024;
const GOOGLE_ENDPOINT: &str = "https://daily-cloudcode-pa.googleapis.com";
// base64("skip_thought_signature_validator"): Gemini's accepted bypass value.
// Non-Gemini CPA models return tool calls without a signature.
const SKIP_SIGNATURE: &str = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I=";
// ponytail: CPA reports no output limit; fixed values, per-model limits if CPA exposes them.
const DEFAULT_CONTEXT: u64 = 128_000;
const MAX_OUTPUT: u64 = 32_768;
/// All thinking/effort levels the Antigravity bridge recognizes:
/// `(cpa_level, display_label, desktop_thinking_level, supports_thinking)`.
const ALL_EFFORTS: [(&str, &str, u8, bool); 10] = [
    ("none", "None", 0, false),
    ("minimal", "Minimal", 1, true),
    ("low", "Low", 1, true),
    ("medium", "Medium", 2, true),
    ("high", "High", 3, true),
    ("xhigh", "XHigh", 4, true),
    ("max", "Max", 4, true),
    ("ultra", "Ultra", 4, true),
    ("persistent", "Persistent", 4, true),
    ("auto", "Auto", 2, true),
];
/// Fallback efforts when a model has no explicit or platform-specific levels.
const DEFAULT_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh"];
/// Compact effort subset used when Antigravity's 32 placeholder slots tighten.
const COMPACT_EFFORTS: &[&str] = &["low", "medium", "high"];
/// Picker URLs are `gemini-api://{model}__{level}`: only characters that
/// survive any URL handling. CPA receives `{model}({level})`.
const EFFORT_SEPARATOR: &str = "__";

fn effort_descriptor(effort: &str) -> Option<(&'static str, &'static str, u8, bool)> {
    let normalized = effort.trim().to_ascii_lowercase();
    ALL_EFFORTS
        .into_iter()
        .find(|(cpa, ..)| *cpa == normalized)
}

fn efforts_for_model(model: &AgentModelOption) -> Vec<(&'static str, &'static str, u8, bool)> {
    let levels = if !model.reasoning_levels.is_empty() {
        model.reasoning_levels.clone()
    } else {
        let inferred = crate::codex_catalog::resolve_platform_reasoning_levels(
            &model.name,
            model.alias.as_deref(),
            None,
            None,
        );
        if !inferred.is_empty() {
            inferred
        } else {
            DEFAULT_EFFORTS
                .iter()
                .map(|level| (*level).to_string())
                .collect()
        }
    };
    let mut resolved: Vec<(&'static str, &'static str, u8, bool)> = Vec::new();
    for level in levels {
        if let Some(descriptor) = effort_descriptor(&level) {
            if !resolved.iter().any(|(cpa, ..)| *cpa == descriptor.0) {
                resolved.push(descriptor);
            }
        }
    }
    if resolved.is_empty() {
        for level in DEFAULT_EFFORTS {
            if let Some(descriptor) = effort_descriptor(level) {
                resolved.push(descriptor);
            }
        }
    }
    resolved.sort_by_key(|(cpa, ..)| crate::codex_catalog::canonical_reasoning_level_order(cpa));
    resolved
}

fn fit_efforts_to_slots(
    efforts: &[(&'static str, &'static str, u8, bool)],
    available_slots: usize,
) -> Vec<(&'static str, &'static str, u8, bool)> {
    if available_slots == 0 || efforts.is_empty() {
        return Vec::new();
    }
    if efforts.len() <= available_slots {
        return efforts.to_vec();
    }
    if available_slots < COMPACT_EFFORTS.len() {
        return Vec::new();
    }
    // Prefer core levels first, then high-tier levels (`xhigh`, `max`, `ultra`, `minimal`, `none`).
    let priority_order = [
        "low", "medium", "high", "xhigh", "max", "minimal", "ultra", "none", "auto",
    ];
    let mut picked: Vec<(&'static str, &'static str, u8, bool)> = Vec::new();
    for level in priority_order {
        if picked.len() >= available_slots {
            break;
        }
        if let Some(descriptor) = efforts.iter().find(|(cpa, ..)| *cpa == level) {
            picked.push(*descriptor);
        }
    }
    for descriptor in efforts {
        if picked.len() >= available_slots {
            break;
        }
        if !picked.iter().any(|(cpa, ..)| *cpa == descriptor.0) {
            picked.push(*descriptor);
        }
    }
    picked.sort_by_key(|(cpa, ..)| crate::codex_catalog::canonical_reasoning_level_order(cpa));
    picked
}

fn default_thinking_suffix(
    model: &AgentModelOption,
    efforts: &[(&'static str, &'static str, u8, bool)],
) -> &'static str {
    let preferred: &[&str] = if crate::codex_catalog::is_claude_model(
        &model.name,
        model.alias.as_deref(),
        None,
    ) {
        &["high", "medium", "low", "xhigh", "max"]
    } else {
        &["medium", "high", "low", "xhigh", "max"]
    };
    for candidate in preferred {
        if let Some((cpa, ..)) = efforts.iter().find(|(cpa, ..)| cpa == candidate) {
            return cpa;
        }
    }
    efforts.first().map(|(cpa, ..)| *cpa).unwrap_or("medium")
}

#[derive(Clone)]
pub(super) struct RouteConfig {
    pub port: u16,
    pub key: String,
    pub model: String,
    /// CPA models offered in the desktop's model picker.
    pub models: Vec<AgentModelOption>,
}

pub(super) struct Bridge {
    pub endpoint: String,
    /// Value for the desktop's `GEMINI_API_KEY`; authorizes Gemini API calls.
    pub gemini_key: String,
    state: Arc<BridgeState>,
    stop: CancellationToken,
}

struct BridgeState {
    prefix: String,
    gemini_key: String,
    route: Mutex<RouteConfig>,
    local: reqwest::Client,
    google: reqwest::Client,
    google_endpoint: String,
    stop: CancellationToken,
    stats: Mutex<BridgeStats>,
}

#[derive(Default, Clone)]
pub(super) struct BridgeStats {
    pub inference_requests: u64,
    pub completed_responses: u64,
    pub last_error: Option<String>,
}

impl Bridge {
    pub async fn start(route: RouteConfig) -> Result<Self, String> {
        Self::start_with_google(route, GOOGLE_ENDPOINT.to_owned()).await
    }

    async fn start_with_google(
        route: RouteConfig,
        google_endpoint: String,
    ) -> Result<Self, String> {
        validate_route(&route)?;
        let mut secret = [0u8; 24];
        getrandom::fill(&mut secret).map_err(|_| "Unable to create desktop bridge session")?;
        let gemini_key: String = secret.iter().map(|b| format!("{b:02x}")).collect();
        let prefix = format!("/{gemini_key}/");
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| "Unable to bind Antigravity desktop bridge")?;
        let address = listener
            .local_addr()
            .map_err(|_| "Unable to read desktop bridge address")?;
        let stop = CancellationToken::new();
        let local = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| "Unable to initialize CPA transport")?;
        let google = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| "Unable to initialize desktop account transport")?;
        let state = Arc::new(BridgeState {
            prefix: prefix.clone(),
            gemini_key: gemini_key.clone(),
            route: Mutex::new(route),
            local,
            google,
            google_endpoint,
            stop: stop.clone(),
            stats: Mutex::new(BridgeStats::default()),
        });
        let router = Router::new().fallback(handle).with_state(state.clone());
        let shutdown = stop.clone();
        let server_state = state.clone();
        tokio::spawn(async move {
            if axum::serve(listener, router)
                .with_graceful_shutdown(shutdown.cancelled_owned())
                .await
                .is_err()
            {
                server_state.fail("Desktop bridge listener stopped");
            }
        });
        Ok(Self {
            endpoint: format!("http://{address}{}", prefix.trim_end_matches('/')),
            gemini_key,
            state,
            stop,
        })
    }

    pub fn update(&self, route: RouteConfig) -> Result<(), String> {
        validate_route(&route)?;
        *self
            .state
            .route
            .lock()
            .map_err(|_| "Desktop route lock is poisoned")? = route;
        Ok(())
    }

    pub fn stats(&self) -> BridgeStats {
        self.state
            .stats
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default()
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

fn validate_route(route: &RouteConfig) -> Result<(), String> {
    if route.port == 0 || route.key.trim().is_empty() || route.key.chars().any(char::is_control) {
        return Err("Invalid CPA connection settings".to_owned());
    }
    if !valid_model_id(&route.model) {
        return Err("Unsupported Antigravity model identifier".to_owned());
    }
    Ok(())
}

fn valid_model_id(model: &str) -> bool {
    !model.is_empty()
        && model.len() <= 200
        && model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        && model.as_bytes()[0].is_ascii_alphanumeric()
}

impl BridgeState {
    fn fail(&self, message: &str) {
        if let Ok(mut stats) = self.stats.lock() {
            stats.last_error = Some(message.to_owned());
        }
    }
    fn complete(&self) {
        if let Ok(mut stats) = self.stats.lock() {
            stats.completed_responses += 1;
            stats.last_error = None;
        }
    }
}

fn error(status: StatusCode, message: &str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"error":{"code":status.as_u16(),"message":message}}).to_string(),
        ))
        .unwrap()
}

fn control_method(method: &str) -> bool {
    matches!(
        method,
        "loadCodeAssist"
            | "onboardUser"
            | "fetchAvailableModels"
            | "fetchUserInfo"
            | "getUserStatus"
            | "fetchUserStatus"
            | "fetchUserTier"
            | "retrieveUserQuota"
            | "getUserTier"
            | "fetchModelConfigs"
            | "fetchMcpServerConfigs"
            | "fetchMcpServers"
            | "recordCodeAssistMetrics"
            | "logClientError"
            | "recordJesiMetrics"
            | "getCodeAssistSettings"
            | "fetchAdminControls"
            | "fetchCodeCustomizationState"
            | "getCodeAssistGlobalUserSetting"
            | "listModelConfigs"
            | "listExperiments"
            | "listCloudAICompanionProjects"
            | "retrieveUserQuotaSummary"
            | "checkUrlDenylist"
            | "checkUrlAntivirus"
            | "fetchFromTrawlerCache"
            | "searchSnippets"
            | "writeTrajectoryAcls"
            | "recordTrajectoryAnalytics"
            | "recordClientEvent"
            | "battleModeAutoTrigger"
            | "battleModeOverrides"
            | "getBundleWriteMint"
            | "listAgents"
            | "listRemoteRepositories"
            | "migrateDatabaseCode"
            | "onboardUserBackgroundTasks"
            | "provisionConversationBundleDir"
            | "recordSmartchoicesFeedback"
            | "registerInteraction"
            | "rewriteUri"
            | "setCodeAssistGlobalUserSetting"
            | "setUserSettings"
            | "uploadPerformanceProfile"
    )
}

async fn handle(State(state): State<Arc<BridgeState>>, request: Request) -> Response<Body> {
    // A random per-process path authenticates this loopback listener. Browser
    // origins are never accepted; the native language server is the caller.
    if request.headers().contains_key(header::ORIGIN) {
        return error(StatusCode::FORBIDDEN, "Browser requests are not accepted");
    }
    let raw_path = request.uri().path();
    let (path, via_key) = match raw_path.strip_prefix(&state.prefix) {
        Some(path) => (path, false),
        // A Gemini API client may drop the base URL's path; its API key, the
        // same session secret, then authenticates the request.
        None if gemini_key_matches(&request, &state.gemini_key) => {
            (raw_path.trim_start_matches('/'), true)
        }
        None => return error(StatusCode::NOT_FOUND, "Unknown desktop bridge session"),
    };
    if let Some((model, action)) = gemini_route(path) {
        return handle_gemini(state, request, model, action).await;
    }
    if via_key {
        return error(StatusCode::NOT_FOUND, "Unknown desktop bridge session");
    }
    // The desktop also fetches its plugin catalog using REST collection routes.
    // Keep these read-only requests on Google's authenticated control plane.
    let collection = matches!(
        path,
        "v1internal/agentPlugins"
            | "v1internal/buildWithGooglePlugins"
            | "v1internal/cascadeNuxes"
            | "v1internal/webDocsOptions"
    );
    let Some(method) = path
        .strip_prefix("v1internal:")
        .or_else(|| collection.then_some(path))
    else {
        return error(StatusCode::NOT_FOUND, "Unknown Cloud Code route");
    };
    let method = method.to_owned();
    let expected_method = if collection {
        Method::GET
    } else {
        Method::POST
    };
    if request.method() != expected_method {
        return error(
            StatusCode::METHOD_NOT_ALLOWED,
            "Unexpected Cloud Code HTTP method",
        );
    }
    let inference = matches!(
        method.as_str(),
        "generateContent" | "streamGenerateContent" | "countTokens"
    );
    if !inference && !collection && !control_method(&method) {
        if method.len() <= 64 && method.bytes().all(|b| b.is_ascii_alphabetic()) {
            state.fail(&format!("Unsupported desktop Cloud Code method: {method}"));
        } else {
            state.fail("Unsupported desktop Cloud Code method");
        }
        return error(
            StatusCode::NOT_IMPLEMENTED,
            "Unsupported desktop Cloud Code method",
        );
    }
    let query = request.uri().query().unwrap_or("").to_owned();
    if (collection && query.len() > 4096)
        || (!collection && !query.is_empty() && query != "alt=sse" && query != "alt=json")
    {
        return error(StatusCode::BAD_REQUEST, "Unsupported Cloud Code query");
    }
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    if !inference {
        let Some(auth) = parts.headers.get(header::AUTHORIZATION) else {
            return error(StatusCode::UNAUTHORIZED, "Sign in to Antigravity first");
        };
        if !auth
            .to_str()
            .is_ok_and(|v| v.starts_with("Bearer ") && v.len() > 7)
        {
            return error(
                StatusCode::UNAUTHORIZED,
                "Expected desktop account authentication",
            );
        }
        let url = if collection {
            format!(
                "{}/{method}{}",
                state.google_endpoint,
                if query.is_empty() {
                    String::new()
                } else {
                    format!("?{query}")
                }
            )
        } else {
            format!("{}/v1internal:{method}", state.google_endpoint)
        };
        let mut upstream = state
            .google
            .request(expected_method, url)
            .body(bytes)
            .header(header::CONTENT_TYPE, "application/json");
        for name in [
            "authorization",
            "user-agent",
            "x-goog-api-client",
            "x-goog-user-project",
            "accept",
        ] {
            if let Some(value) = parts.headers.get(name) {
                upstream = upstream.header(name, value);
            }
        }
        let response = forward_control(state.clone(), upstream).await;
        if method != "fetchAvailableModels" || !response.status().is_success() {
            return response;
        }
        let models = match state.route.lock() {
            Ok(route) => route.models.clone(),
            Err(_) => return response,
        };
        let (parts, body) = response.into_parts();
        let Ok(bytes) = to_bytes(body, MAX_BODY).await else {
            return error(StatusCode::BAD_GATEWAY, "Upstream response is incomplete");
        };
        // Unrecognized catalogs pass through unchanged.
        let body = match serde_json::from_slice::<Value>(&bytes) {
            Ok(mut doc) => {
                inject_catalog(&mut doc, &models);
                Body::from(doc.to_string())
            }
            Err(_) => Body::from(bytes),
        };
        return Response::from_parts(parts, body);
    }
    let route = match state.route.lock() {
        Ok(route) => route.clone(),
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Desktop route is unavailable",
            )
        }
    };
    let body = match prepare_request(&bytes, &method) {
        Ok(body) => body,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    let model = route.model.clone();
    infer(state, route, model, method, body, true).await
}

/// Direct Gemini API calls for the CPA models added to the desktop's picker.
async fn handle_gemini(
    state: Arc<BridgeState>,
    request: Request,
    model: String,
    action: String,
) -> Response<Body> {
    if request.method() != Method::POST {
        return error(
            StatusCode::METHOD_NOT_ALLOWED,
            "Unexpected Gemini API HTTP method",
        );
    }
    let route = match state.route.lock() {
        Ok(route) => route.clone(),
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Desktop route is unavailable",
            )
        }
    };
    let (id, effort) = match model.rsplit_once(EFFORT_SEPARATOR) {
        Some((id, effort)) => match effort_descriptor(effort) {
            Some((canonical, ..)) => (id, Some(canonical)),
            None => (model.as_str(), None),
        },
        None => (model.as_str(), None),
    };
    if !valid_model_id(id) || !route.models.iter().any(|m| m.name == id) {
        state.fail("Desktop requested a model EvelProxyTool does not offer");
        return error(StatusCode::NOT_FOUND, "Model is not offered by EvelProxyTool");
    }
    let model = match effort {
        Some(effort) => format!("{id}({effort})"),
        None => id.to_owned(),
    };
    let bytes = match read_body(request.into_body()).await {
        Ok(bytes) => bytes,
        Err(response) => return response,
    };
    let body = match serde_json::from_slice::<Value>(&bytes) {
        Ok(body) if body.is_object() => body,
        _ => return error(StatusCode::BAD_REQUEST, "Invalid Gemini API JSON"),
    };
    infer(state, route, model, action, body, false).await
}

/// Sends a Gemini request to CPA. `wrap` restores the Cloud Code `response`
/// envelope; direct Gemini API callers get CPA's bare responses.
async fn infer(
    state: Arc<BridgeState>,
    route: RouteConfig,
    model: String,
    method: String,
    body: Value,
    wrap: bool,
) -> Response<Body> {
    let stream = method == "streamGenerateContent";
    let url = format!(
        "http://127.0.0.1:{}/v1beta/models/{model}:{method}{}",
        route.port,
        if stream { "?alt=sse" } else { "" }
    );
    // Never copy the incoming Google OAuth token, project, cookies or headers
    // to CPA. CPA owns upstream credentials and account selection.
    let upstream = state
        .local
        .post(url)
        .header("x-goog-api-key", &route.key)
        .json(&body);
    if let Ok(mut stats) = state.stats.lock() {
        stats.inference_requests += 1;
    }
    let response = tokio::select! {
        _ = state.stop.cancelled() => return error(StatusCode::SERVICE_UNAVAILABLE, "Desktop bridge stopped"),
        result = tokio::time::timeout(Duration::from_secs(120), upstream.send()) => match result {
            Ok(Ok(response)) => response,
            _ => { state.fail("CPA did not respond"); return error(StatusCode::BAD_GATEWAY, "CPA did not respond"); }
        }
    };
    let status = response.status();
    if !status.is_success() {
        state.fail(&format!("CPA returned HTTP {}", status.as_u16()));
        return bounded_response(response).await;
    }
    if stream {
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");
        if !content_type.starts_with("text/event-stream") {
            state.fail("CPA returned an unexpected streaming content type");
            return error(
                StatusCode::BAD_GATEWAY,
                "CPA did not return an event stream",
            );
        }
        let mut upstream = response.bytes_stream();
        let output = async_stream::try_stream! {
            let mut decoder = SseDecoder { bare: !wrap, ..SseDecoder::default() };
            let mut finished = false;
            loop {
                let next = tokio::select! {
                    _ = state.stop.cancelled() => Err(io::Error::other("Desktop bridge stopped")),
                    result = tokio::time::timeout(Duration::from_secs(120), upstream.next()) =>
                        result.map_err(|_| io::Error::other("CPA stream timed out")),
                };
                let next = next?;
                match next {
                    Some(Ok(chunk)) => {
                        for event in decoder.push(&chunk)? {
                            finished |= event.finished;
                            yield Bytes::from(event.bytes);
                        }
                    }
                    Some(Err(_)) => { state.fail("CPA stream disconnected"); Err(io::Error::other("CPA stream disconnected"))?; }
                    None => break,
                }
            }
            decoder.finish()?;
            if finished { state.complete(); }
            else { state.fail("CPA stream ended without a completion"); Err(io::Error::other("Incomplete CPA stream"))?; }
        };
        // Body owns the generator/reqwest response: disconnecting the desktop
        // drops them and cancels further upstream reads without a detached task.
        let body = Body::from_stream::<
            std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Bytes, io::Error>> + Send>>,
        >(Box::pin(output));
        return Response::builder()
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(body)
            .unwrap();
    }
    let bytes = match read_bounded(response).await {
        Ok(bytes) => bytes,
        Err(()) => return error(StatusCode::BAD_GATEWAY, "Invalid CPA response"),
    };
    let response = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| {
        if method == "countTokens" {
            v.get("totalTokens")
                .and_then(Value::as_u64)
                .map(|_| v.clone())
        } else {
            adapt_response(v, wrap).ok()
        }
    });
    match response {
        Some(value) => {
            if method != "countTokens" && terminal_response(&value) {
                state.complete();
            }
            Response::builder()
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(value.to_string()))
                .unwrap()
        }
        None => {
            state.fail("Invalid CPA response");
            error(StatusCode::BAD_GATEWAY, "Invalid CPA response")
        }
    }
}

fn prepare_request(bytes: &[u8], method: &str) -> Result<Value, &'static str> {
    let mut envelope: Value =
        serde_json::from_slice(bytes).map_err(|_| "Invalid Cloud Code JSON")?;
    let body = envelope
        .get_mut("request")
        .filter(|v| v.is_object())
        .ok_or("Missing Cloud Code request")?
        .take();
    if method == "countTokens" {
        // The countTokens contract is passed through as a Gemini request body;
        // callers already supply contents/generateContentRequest in request.
        return Ok(body);
    }
    if !envelope
        .get("model")
        .is_some_and(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        return Err("Missing Cloud Code model");
    }
    if body.get("model").is_some() {
        return Err("Unexpected nested model");
    }
    Ok(body)
}

fn wrap_response(value: Value) -> Result<Value, &'static str> {
    if !value.is_object() || value.get("response").is_some() {
        return Err("Invalid Gemini response");
    }
    if value.get("error").is_some() {
        return Ok(value);
    }
    if [
        "candidates",
        "usageMetadata",
        "cpaUsageMetadata",
        "promptFeedback",
        "totalTokens",
    ]
    .iter()
    .any(|key| value.get(*key).is_some())
    {
        Ok(json!({"response":value}))
    } else {
        Err("Unknown Gemini response")
    }
}

fn terminal_response(value: &Value) -> bool {
    let response = value.get("response").unwrap_or(value);
    response
        .get("promptFeedback")
        .and_then(|v| v.get("blockReason"))
        .is_some()
        || response
            .get("candidates")
            .and_then(Value::as_array)
            .is_some_and(|values| {
                values.iter().any(|v| {
                    v.get("finishReason")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                })
            })
}

/// Validates a CPA Gemini response, signs its tool calls, and restores the
/// Cloud Code `response` envelope when `wrap` is set.
fn adapt_response(value: Value, wrap: bool) -> Result<Value, &'static str> {
    let mut value = wrap_response(value)?;
    if value.get("error").is_some() {
        return Ok(value);
    }
    if let Some(candidates) = value["response"]
        .get_mut("candidates")
        .and_then(Value::as_array_mut)
    {
        let parts = candidates
            .iter_mut()
            .filter_map(|c| c.pointer_mut("/content/parts").and_then(Value::as_array_mut))
            .flatten();
        for part in parts {
            if part.get("functionCall").is_some() && part.get("thoughtSignature").is_none() {
                part["thoughtSignature"] = json!(SKIP_SIGNATURE);
            }
        }
    }
    Ok(if wrap { value } else { value["response"].take() })
}

/// `[v1beta/]models/{model}:{action}` from the desktop's Gemini API client.
fn gemini_route(path: &str) -> Option<(String, String)> {
    let path = path
        .strip_prefix("v1beta/")
        .or_else(|| path.strip_prefix("v1/"))
        .unwrap_or(path);
    let (model, action) = path.strip_prefix("models/")?.rsplit_once(':')?;
    matches!(
        action,
        "generateContent" | "streamGenerateContent" | "countTokens"
    )
    .then(|| (model.to_owned(), action.to_owned()))
}

fn gemini_key_matches(request: &Request, key: &str) -> bool {
    request
        .headers()
        .get("x-goog-api-key")
        .is_some_and(|value| value.as_bytes() == key.as_bytes())
        || request.uri().query().is_some_and(|query| {
            query
                .split('&')
                .any(|pair| pair.strip_prefix("key=") == Some(key))
        })
}

async fn read_body(body: Body) -> Result<Bytes, Response<Body>> {
    match tokio::time::timeout(Duration::from_secs(30), to_bytes(body, MAX_BODY)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        _ => Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Request body is too large or incomplete",
        )),
    }
}

/// Adds CPA models to the desktop catalog in unused placeholder slots. Their
/// `gemini-api://` URL makes the desktop call them through
/// `GOOGLE_GEMINI_BASE_URL`, which is this bridge.
fn inject_catalog(doc: &mut Value, models: &[AgentModelOption]) {
    let Some(catalog) = doc.get("models").and_then(Value::as_object) else {
        return;
    };
    let used: HashSet<String> = catalog
        .iter()
        .flat_map(|(key, entry)| {
            [Some(key.as_str()), entry.get("model").and_then(Value::as_str)]
        })
        .flatten()
        .map(str::to_owned)
        .collect();
    let mut slots = (334..366)
        .map(|n| format!("MODEL_PLACEHOLDER_M{n}"))
        .filter(|slot| !used.contains(slot))
        .collect::<Vec<_>>()
        .into_iter();
    let grouped = doc
        .get("groupedModels")
        .and_then(Value::as_object)
        .is_some_and(|groups| !groups.is_empty());
    let mut added = Vec::new();
    // ponytail: name-based filter for image-only models; use CPA capabilities if it reports them.
    let mut pending = Vec::new();
    for model in models
        .iter()
        .filter(|m| valid_model_id(&m.name) && !m.name.contains("image"))
    {
        // Grouped catalogs list families of `{base}-{thinking suffix}` keys;
        // each thinking level takes its own placeholder slot.
        let base = format!("byom/{}", model.name);
        let desired_efforts = efforts_for_model(model);
        let already_injected = (grouped && doc["groupedModels"].get(&base).is_some())
            || desired_efforts
                .iter()
                .any(|(effort, ..)| doc["models"].get(format!("{base}-{effort}")).is_some());
        if already_injected {
            continue;
        }
        pending.push((model, base, desired_efforts));
    }
    let mut remaining_desired: usize = pending
        .iter()
        .map(|(_, _, efforts)| efforts.len())
        .sum();
    for (index, (model, base, desired_efforts)) in pending.iter().enumerate() {
        let remaining_slots = slots.len();
        if remaining_slots == 0 {
            break;
        }
        let remaining_models = pending.len() - index;
        let slot_budget = if remaining_desired <= remaining_slots {
            desired_efforts.len()
        } else {
            desired_efforts
                .len()
                .min(remaining_slots.div_ceil(remaining_models))
        };
        remaining_desired = remaining_desired.saturating_sub(desired_efforts.len());
        let chosen_efforts = fit_efforts_to_slots(desired_efforts, slot_budget);
        if chosen_efforts.is_empty() {
            continue;
        }
        let name = format!("{} (Evel)", model.name);
        let context = model.context_window.unwrap_or(DEFAULT_CONTEXT);
        for (effort, label, level, supports_thinking) in &chosen_efforts {
            let key = format!("{base}-{effort}");
            let mut entry = json!({
                "model": slots.next(),
                "displayName": format!("{name} ({label})"),
                "modelUrl": format!("gemini-api://{}{EFFORT_SEPARATOR}{effort}", model.name),
                "maxTokens": context + MAX_OUTPUT.max(40_000),
                "maxOutputTokens": MAX_OUTPUT,
                "recommended": true,
                "supportsThinking": supports_thinking,
                "supportsThoughtCirculation": supports_thinking,
                "supportsImages": true,
                "supportsVideo": false,
                "supportsPdf": false,
                "supportedMimeTypes": {"text/plain": true, "image/png": true, "image/jpeg": true, "image/webp": true},
                "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
                "modelProvider": "MODEL_PROVIDER_GOOGLE",
                "toolFormatterType": "TOOL_FORMATTER_TYPE_NONE",
                "quotaInfo": {"remainingFraction": 1.0},
            });
            if *supports_thinking && *level > 0 {
                entry["thinkingLevel"] = json!(level);
            }
            doc["models"][key.as_str()] = entry;
            added.push(Value::String(key));
        }
        if grouped {
            let levels: Vec<Value> = chosen_efforts
                .iter()
                .map(|(effort, label, ..)| json!({"thinkingSuffix": effort, "thinkingDisplayName": label}))
                .collect();
            doc["groupedModels"][base.as_str()] = json!({
                "displayName": name,
                "defaultThinkingSuffix": default_thinking_suffix(model, &chosen_efforts),
                "supportedThinkingLevels": levels,
            });
        }
    }
    if added.is_empty() {
        return;
    }
    if !doc.get("agentModelSorts").is_some_and(Value::is_array) {
        doc["agentModelSorts"] = json!([]);
    }
    let sorts = doc["agentModelSorts"].as_array_mut().unwrap();
    let recommended = |entry: &Value| {
        entry
            .get("name")
            .or_else(|| entry.get("displayName"))
            .and_then(Value::as_str)
            == Some("Recommended")
    };
    // A group named "Recommended", else the first model list of the
    // "Recommended" sort: the desktop (2.38) leaves that group unnamed.
    let found = sorts.iter().enumerate().find_map(|(i, sort)| {
        let groups = sort.get("groups")?.as_array()?;
        groups
            .iter()
            .position(|group| recommended(group))
            .or_else(|| {
                recommended(sort)
                    .then(|| groups.iter().position(|g| g.get("modelIds").is_some_and(Value::is_array)))
                    .flatten()
            })
            .map(|j| (i, j))
    });
    if let Some((i, j)) = found {
        let group = &mut sorts[i]["groups"][j];
        if !group.get("modelIds").is_some_and(Value::is_array) {
            group["modelIds"] = json!([]);
        }
        let ids = group["modelIds"].as_array_mut().unwrap();
        for key in added {
            if !ids.contains(&key) {
                ids.push(key);
            }
        }
        return;
    }
    sorts.push(json!({"displayName": "Recommended", "groups": [{"displayName": "Recommended", "modelIds": added}]}));
}

async fn forward_control(
    state: Arc<BridgeState>,
    request: reqwest::RequestBuilder,
) -> Response<Body> {
    tokio::select! {
        _ = state.stop.cancelled() => error(StatusCode::SERVICE_UNAVAILABLE, "Desktop bridge stopped"),
        result = request.timeout(Duration::from_secs(45)).send() => match result {
            Ok(response) => bounded_response(response).await,
            Err(_) => { state.fail("Desktop account service is unavailable"); error(StatusCode::BAD_GATEWAY, "Desktop account service is unavailable") }
        }
    }
}

async fn read_bounded(response: reqwest::Response) -> Result<Vec<u8>, ()> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(45), stream.next())
        .await
        .map_err(|_| ())?
    {
        let chunk = chunk.map_err(|_| ())?;
        if bytes.len() + chunk.len() > MAX_BODY {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn bounded_response(response: reqwest::Response) -> Response<Body> {
    let status = response.status();
    let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
    let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
    match read_bounded(response).await {
        Ok(bytes) => {
            let mut output = Response::builder().status(status);
            if let Some(value) = content_type {
                output = output.header(header::CONTENT_TYPE, value);
            }
            if let Some(value) = retry_after {
                output = output.header(header::RETRY_AFTER, value);
            }
            output.body(Body::from(bytes)).unwrap()
        }
        Err(()) => error(
            StatusCode::BAD_GATEWAY,
            "Upstream response is incomplete or too large",
        ),
    }
}

#[derive(Default)]
struct SseDecoder {
    pending: Vec<u8>,
    event: Vec<String>,
    event_bytes: usize,
    /// Emit bare Gemini events instead of Cloud Code `response` envelopes.
    bare: bool,
}
struct SseEvent {
    bytes: Vec<u8>,
    finished: bool,
}

impl SseDecoder {
    fn push(&mut self, bytes: &[u8]) -> io::Result<Vec<SseEvent>> {
        let mut result = Vec::new();
        // Process per byte to bound the current event even when one HTTP chunk
        // contains many events. UTF-8 is decoded only after a full line arrives.
        for byte in bytes {
            self.event_bytes += 1;
            if self.event_bytes > MAX_EVENT {
                return Err(io::Error::other("SSE event is too large"));
            }
            if *byte != b'\n' {
                self.pending.push(*byte);
                continue;
            }
            let mut line = std::mem::take(&mut self.pending);
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let line = String::from_utf8(line)
                .map_err(|_| io::Error::other("Invalid UTF-8 in CPA stream"))?;
            if line.is_empty() {
                if !self.event.is_empty() {
                    result.push(self.translate()?);
                }
                self.event.clear();
                self.event_bytes = 0;
            } else {
                self.event.push(line);
            }
        }
        Ok(result)
    }

    fn translate(&self) -> io::Result<SseEvent> {
        let data: Vec<&str> = self
            .event
            .iter()
            .filter_map(|line| {
                if line == "data" {
                    Some("")
                } else {
                    line.strip_prefix("data:")
                        .map(|s| s.strip_prefix(' ').unwrap_or(s))
                }
            })
            .collect();
        if data.is_empty() {
            return Ok(SseEvent {
                bytes: format!("{}\n\n", self.event.join("\n")).into_bytes(),
                finished: false,
            });
        }
        let raw: Value = serde_json::from_str(&data.join("\n"))
            .map_err(|_| io::Error::other("Invalid CPA stream event"))?;
        let wrapped = adapt_response(raw, !self.bare).map_err(io::Error::other)?;
        if wrapped.get("error").is_some() {
            return Err(io::Error::other("CPA returned a streaming error"));
        }
        let finished = terminal_response(&wrapped);
        let mut inserted = false;
        let mut lines = Vec::new();
        for line in &self.event {
            if line == "data" || line.starts_with("data:") {
                if !inserted {
                    lines.push(format!("data: {wrapped}"));
                    inserted = true;
                }
            } else {
                lines.push(line.clone());
            }
        }
        Ok(SseEvent {
            bytes: format!("{}\n\n", lines.join("\n")).into_bytes(),
            finished,
        })
    }

    fn finish(&self) -> io::Result<()> {
        if self.pending.is_empty() && self.event.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other("Truncated CPA stream event"))
        }
    }
}

#[cfg(test)]
#[path = "antigravity_bridge_tests.rs"]
mod tests;
