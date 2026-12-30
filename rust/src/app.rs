//! OpenAI-compatible HTTP surface.

use crate::catalog::{Catalog, Model, Readiness};
use crate::config::Settings;
use crate::fake;
use crate::health::{Health, WINDOW_SECONDS};
use crate::router::{Attempt, ByteStream, CompleteError, Router, SuccessBody};
use crate::scores::ScoreBook;
use crate::storage::{self, Event, Identity, Store, StreamAccounting, UsageParser, UsageWriter};
use crate::systemone;
use crate::util::{now, truncate, truthy};
use axum::Extension;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::time::{Instant, sleep_until};

const TIMEOUT_MESSAGE: &str = "the request exceeded its time limit";
const TIMEOUT_TYPE: &str = "request_timeout";
const MAX_GENERATION_BODY_BYTES: usize = 8 * 1024 * 1024;
const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct AppState {
    settings: Arc<Settings>,
    catalog: Arc<Catalog>,
    health: Arc<Health>,
    router: Arc<Router>,
    tokens: Arc<Vec<String>>,
    names: Arc<BTreeMap<String, String>>,
    generation_requests: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
    store: Arc<Store>,
    writer: Arc<UsageWriter>,
}

#[derive(Default)]
pub struct AccessTokens {
    tokens: Vec<String>,
    names: BTreeMap<String, String>,
}

/// A snapshot of named tokens, ROUTER_TOKENS and the older ROUTER_TOKEN.
pub fn load_tokens() -> Result<AccessTokens, &'static str> {
    let raw = ["ROUTER_TOKENS", "ROUTER_TOKEN"]
        .iter()
        .map(|v| std::env::var(v).unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",");
    let mut tokens = parse_tokens(&raw);
    let names = storage::named_tokens()?;
    for token in names.values() {
        if !tokens.contains(token) {
            tokens.push(token.clone());
        }
    }
    Ok(AccessTokens { tokens, names })
}

/// Comma separated list: trimmed, empties dropped, duplicates removed, order kept.
pub fn parse_tokens(raw: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for t in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if !tokens.iter().any(|x| x == t) {
            tokens.push(t.to_string());
        }
    }
    tokens
}

/// Builds the app and loads the catalog once before returning.
pub async fn build_app(settings: Arc<Settings>, tokens: Vec<String>, client: reqwest::Client) -> (axum::Router, Arc<Catalog>) {
    let (app, catalog, _, _) = build_app_with_shutdown(
        settings,
        AccessTokens {
            tokens,
            ..Default::default()
        },
        client,
    );
    catalog.refresh().await;
    (app, catalog)
}

/// Builds the app before discovery and returns health and accounting for graceful shutdown.
pub fn build_app_with_shutdown(
    settings: Arc<Settings>,
    access: AccessTokens,
    client: reqwest::Client,
) -> (axum::Router, Arc<Catalog>, Arc<Health>, Arc<UsageWriter>) {
    let AccessTokens { tokens, names } = access;
    let store = Arc::new(Store::open(&settings.database_file).expect("cannot open SQLite database"));
    let writer = Arc::new(UsageWriter::new(store.clone()));
    let names = Arc::new(names);
    store
        .register(&tokens.iter().map(|token| storage::identity(token, &names)).collect::<Vec<_>>())
        .expect("cannot register access key names");
    let scores = settings
        .scores
        .clone()
        .map(|cfg| Arc::new(ScoreBook::with_store(cfg, client.clone(), store.clone())));
    let catalog = Arc::new(Catalog::new(settings.clone(), client.clone(), scores));
    let health = Arc::new(settings.health_file.as_deref().map_or_else(Health::new, Health::with_file));
    let router = Arc::new(Router::new(settings.clone(), catalog.clone(), health.clone(), client));
    if tokens.is_empty() {
        tracing::warn!("ROUTER_TOKENS is not set: the server is open to anyone who can reach it");
    } else {
        tracing::info!("{} access token(s) configured", tokens.len());
    }
    let state = AppState {
        settings,
        catalog: catalog.clone(),
        health: health.clone(),
        router,
        tokens: Arc::new(tokens),
        names,
        store,
        writer: writer.clone(),
        generation_requests: Arc::default(),
    };
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(chat))
        // Decision API (typed questions -> probabilities). The second path is OpenRouter's name for it.
        .route("/v1/systemone", post(systemone))
        .route("/api/alpha/decisions", post(systemone))
        .layer(DefaultBodyLimit::max(MAX_GENERATION_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(state.clone(), request_deadline))
        .route_layer(middleware::from_fn_with_state(state.clone(), limit_generation_requests))
        .route("/v1/models", get(list_models))
        .route("/v1/models/{*id}", get(get_model))
        .route("/admin/status", get(status))
        .route("/admin/info", get(info))
        .route("/admin/usage", get(usage))
        .route("/admin/refresh", post(refresh))
        .layer(middleware::from_fn_with_state(state.clone(), auth))
        .route("/health", get(health_check))
        .with_state(state);
    (app, catalog, health, writer)
}

/// Loads the catalog now and refreshes it every `minutes` minutes.
pub fn spawn_refresh_loop(catalog: Arc<Catalog>, minutes: f64) {
    tokio::spawn(async move {
        loop {
            catalog.refresh().await;
            tokio::time::sleep(Duration::from_secs_f64(minutes * 60.0)).await;
        }
    });
}

fn error_response(status: StatusCode, message: impl Into<String>, kind: &str) -> Response {
    (status, Json(json!({ "error": { "message": message.into(), "type": kind } }))).into_response()
}

fn parse_body(raw: Result<Bytes, BytesRejection>) -> Result<Value, (StatusCode, &'static str, &'static str)> {
    let raw = raw.map_err(|err| match err.status() {
        StatusCode::PAYLOAD_TOO_LARGE => (StatusCode::PAYLOAD_TOO_LARGE, "request body exceeds 8 MiB", "request_too_large"),
        status => (status, "could not read request body", "invalid_request_error"),
    })?;
    let body: Value =
        serde_json::from_slice(&raw).map_err(|_| (StatusCode::BAD_REQUEST, "body is not valid JSON", "invalid_request_error"))?;
    for (field, message) in [
        ("preferred_provider", "preferred_provider must be a non-empty string"),
        ("fixed_provider", "fixed_provider must be a non-empty string"),
    ] {
        if body.get(field).is_some_and(|p| p.as_str().is_none_or(|s| s.trim().is_empty())) {
            return Err((StatusCode::BAD_REQUEST, message, "invalid_request_error"));
        }
    }
    Ok(body)
}

fn deadline_response() -> Response {
    tracing::info!("{TIMEOUT_MESSAGE}");
    error_response(StatusCode::SERVICE_UNAVAILABLE, TIMEOUT_MESSAGE, TIMEOUT_TYPE)
}

async fn limit_generation_requests(State(st): State<AppState>, Extension(key): Extension<Identity>, req: Request, next: Next) -> Response {
    let limit = st.settings.requests_per_minute_per_token as usize;
    if limit == 0 {
        return next.run(req).await;
    }
    let retry_after = {
        let mut requests = st.generation_requests.lock().unwrap();
        let now = Instant::now();
        let window = requests.entry(key.0).or_default();
        while window
            .front()
            .is_some_and(|&oldest| now.duration_since(oldest) >= RATE_LIMIT_WINDOW)
        {
            window.pop_front();
        }
        if window.len() < limit {
            window.push_back(now);
            None
        } else {
            Some((RATE_LIMIT_WINDOW - now.duration_since(window[0])).as_secs_f64().ceil() as u64)
        }
    };
    if let Some(seconds) = retry_after {
        let mut resp = error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "too many generation requests for this access token",
            "rate_limit_exceeded",
        );
        resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        return resp;
    }
    next.run(req).await
}

async fn request_deadline(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let deadline = Instant::now() + Duration::from_secs(u64::from(st.settings.total_request_timeout));
    req.extensions_mut().insert(deadline);
    tokio::select! {
        biased;
        _ = sleep_until(deadline) => deadline_response(),
        response = next.run(req) => response,
    }
}

fn stream_with_deadline(mut stream: ByteStream, deadline: Instant) -> ByteStream {
    Box::pin(async_stream::stream! {
        let timer = sleep_until(deadline);
        tokio::pin!(timer);
        loop {
            tokio::select! {
                biased;
                _ = &mut timer => {
                    drop(stream);
                    tracing::info!("{TIMEOUT_MESSAGE} during streaming");
                    let error = json!({ "error": { "message": TIMEOUT_MESSAGE, "type": TIMEOUT_TYPE } });
                    // Finish any partially forwarded SSE frame before sending the error.
                    yield Ok(Bytes::from(format!("\n\ndata: {error}\n\n")));
                    break;
                }
                chunk = stream.next() => match chunk {
                    Some(chunk) => yield chunk,
                    None => break,
                }
            }
        }
    })
}

fn bearer_or_key(headers: &HeaderMap) -> String {
    let auth = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    if auth.get(..7).is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer ")) {
        return auth[7..].to_string();
    }
    headers.get("x-api-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

async fn auth(State(st): State<AppState>, mut req: Request, next: Next) -> Response {
    let mut given = String::new();
    if !st.tokens.is_empty() {
        given = bearer_or_key(req.headers());
        // Compare against every token (no early exit) so timing does not reveal which one was close.
        let ok = st
            .tokens
            .iter()
            .fold(false, |acc, t| acc | bool::from(given.as_bytes().ct_eq(t.as_bytes())));
        if !ok {
            return error_response(StatusCode::UNAUTHORIZED, "invalid or missing token", "authentication_error");
        }
    }
    req.extensions_mut().insert(storage::identity(&given, &st.names));
    next.run(req).await
}

async fn usage(State(st): State<AppState>) -> Response {
    st.writer.flush().await;
    match tokio::task::spawn_blocking(move || st.store.summary()).await {
        Ok(Ok(data)) => Json(data).into_response(),
        _ => error_response(StatusCode::INTERNAL_SERVER_ERROR, "cannot read usage", "storage_error"),
    }
}

async fn health_check(State(st): State<AppState>) -> Response {
    let (readiness, models) = st.catalog.readiness();
    let (code, status) = match readiness {
        Readiness::Starting => (StatusCode::SERVICE_UNAVAILABLE, "starting"),
        Readiness::Ready => (StatusCode::OK, "ok"),
        Readiness::Unavailable => (StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    };
    (
        code,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({ "status": status, "models": models })),
    )
        .into_response()
}

fn tier_object(name: &str, created: i64) -> Value {
    json!({ "id": name, "object": "model", "created": created, "owned_by": "router-tier" })
}

fn fake_object(created: i64) -> Value {
    json!({ "id": fake::MODEL, "object": "model", "created": created, "owned_by": "router-fake" })
}

fn model_object(m: &Model, id: &str, created: i64) -> Value {
    json!({
        "id": id,
        "object": "model",
        "created": created,
        "owned_by": "router",
        "tier": m.tier,
        "score": m.score,
        "providers": m.endpoints.iter().map(|e| e.reference()).collect::<Vec<_>>(),
    })
}

async fn list_models(State(st): State<AppState>) -> Json<Value> {
    let created = now() as i64;
    let mut data: Vec<Value> = st.settings.tiers.iter().map(|t| tier_object(&t.name, created)).collect();
    data.extend(st.settings.variants.iter().map(|v| tier_object(&v.name, created)));
    data.extend(st.catalog.all_models().iter().map(|m| model_object(m, &m.name, created)));
    data.push(fake_object(created));
    Json(json!({ "object": "list", "data": data }))
}

/// `GET /v1/models/{id}`: a tier, a model (any spelling the catalog knows) or `<provider>/<provider model id>`.
/// The id may contain slashes, as OpenRouter ids do.
async fn get_model(State(st): State<AppState>, Path(id): Path<String>) -> Response {
    let created = now() as i64;
    if st.settings.tier(&id).is_some() || st.settings.variant(&id).is_some() {
        return Json(tier_object(&id, created)).into_response();
    }
    if id == fake::MODEL {
        return Json(fake_object(created)).into_response();
    }
    if let Some((m, _)) = st.catalog.find_endpoint(&id) {
        return Json(model_object(&m, &id, created)).into_response();
    }
    if let Some(m) = st.catalog.find_model(&id) {
        return Json(model_object(&m, &m.name, created)).into_response();
    }
    let tiers: Vec<&str> = st.settings.tiers.iter().map(|t| t.name.as_str()).collect();
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": {
            "message": format!("The model {id:?} does not exist. Tiers: {}. See GET /v1/models.", tiers.join(", ")),
            "type": "invalid_request_error",
            "param": "model",
            "code": "model_not_found",
        }})),
    )
        .into_response()
}

async fn status(State(st): State<AppState>) -> Json<Value> {
    let providers = st.catalog.provider_status();
    let book = st.catalog.scores();
    let mut tiers = Map::new();
    for t in &st.settings.tiers {
        let models: Vec<Value> = st
            .catalog
            .in_tier(&t.name)
            .iter()
            .map(|m| {
                let endpoints: Vec<Value> = m
                    .endpoints
                    .iter()
                    .map(|e| {
                        let mut o = Map::new();
                        o.insert("ref".into(), json!(e.reference()));
                        o.insert(
                            "cooldown_seconds".into(),
                            json!(st.health.cooldown(&e.provider, &e.raw_id).round() as i64),
                        );
                        if let Some(s) = st.health.stat(&e.provider, &e.raw_id) {
                            o.insert("ok".into(), json!(s.ok));
                            o.insert("failed".into(), json!(s.failed));
                            o.insert("last_error".into(), json!(s.last_error));
                            o.insert("last_latency".into(), json!(s.last_latency));
                        }
                        Value::Object(o)
                    })
                    .collect();
                json!({ "model": m.name, "score": m.score, "endpoints": endpoints })
            })
            .collect();
        tiers.insert(t.name.clone(), Value::Array(models));
    }
    Json(json!({
        "providers": { "active": providers.active, "skipped": providers.skipped, "discovery_errors": providers.errors },
        "scores": {
            "source": "artificial_analysis",
            "entries": book.map_or(0, |b| b.entries()),
            "fetched_at": book.and_then(|b| b.fetched_at()),
            "error": match book { Some(b) => b.error(), None => Some("scores disabled in config".to_string()) },
        },
        // Callable by name only: no benchmark score and no manual rating.
        "unrated": st.catalog.unrated().iter().map(|m| m.name.clone()).collect::<Vec<_>>(),
        "tiers": tiers,
    }))
}

/// `GET /admin/info`: active pauses and recent counts per endpoint and provider.
async fn info(State(st): State<AppState>) -> Json<Value> {
    let rate = |ok: u64, failed: u64| (ok + failed > 0).then(|| ((ok as f64 / (ok + failed) as f64) * 1000.0).round() / 1000.0);
    let mut models: Vec<Value> = Vec::new();
    let mut providers: std::collections::BTreeMap<String, (u64, u64)> = Default::default();
    for m in st.catalog.all_models() {
        for e in &m.endpoints {
            let s = st.health.stat(&e.provider, &e.raw_id).unwrap_or_default();
            let p = providers.entry(e.provider.clone()).or_default();
            p.0 += s.ok;
            p.1 += s.failed;
            models.push(json!({
                "model": m.name,
                "tier": m.tier,
                "score": m.score,
                "endpoint": e.reference(),
                "ok": s.ok,
                "failed": s.failed,
                "success_rate": rate(s.ok, s.failed),
                "failures_by_kind": s.by_kind,
                "last_ok_at": s.last_ok_at,
                "last_failed_at": s.last_failed_at,
                "last_failure_kind": s.last_failure_kind,
                "last_error": s.last_error,
                "last_latency": s.last_latency,
                "cooldown_seconds": st.health.cooldown(&e.provider, &e.raw_id).round() as i64,
                "reasoning_effort": st.router.capabilities().get(&e.provider, &e.raw_id),
            }));
        }
    }
    // Most used first, then by name.
    models.sort_by_key(|r| {
        (
            std::cmp::Reverse(r["ok"].as_u64().unwrap_or(0) + r["failed"].as_u64().unwrap_or(0)),
            r["endpoint"].as_str().unwrap_or("").to_string(),
        )
    });
    let providers: Map<String, Value> = providers
        .into_iter()
        .map(|(k, (ok, failed))| (k, json!({ "ok": ok, "failed": failed, "success_rate": rate(ok, failed) })))
        .collect();
    Json(json!({ "now": now(), "window_seconds": WINDOW_SECONDS, "paused": st.health.pauses(), "providers": providers, "models": models }))
}

async fn refresh(State(st): State<AppState>) -> Json<Value> {
    st.catalog.refresh().await;
    Json(json!({ "models": st.catalog.all_models().len() }))
}

fn with_headers(mut resp: Response, extra: Vec<(&'static str, String)>) -> Response {
    for (k, v) in extra {
        if let Ok(val) = HeaderValue::from_str(&v) {
            resp.headers_mut().insert(HeaderName::from_static(k), val);
        }
    }
    resp
}

/// `x-router-fallback` and `x-router-session`, validated.
fn routing_headers(headers: &HeaderMap) -> Result<(String, Option<String>), &'static str> {
    let header_str = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
    let fallback = header_str("x-router-fallback").unwrap_or_else(|| "auto".into()).to_lowercase();
    if !["auto", "none", "tier"].contains(&fallback.as_str()) {
        return Err("x-router-fallback must be auto, none or tier");
    }
    Ok((fallback, header_str("x-router-session")))
}

async fn chat(
    State(st): State<AppState>,
    Extension(key): Extension<Identity>,
    Extension(deadline): Extension<Instant>,
    headers: HeaderMap,
    raw: Result<Bytes, BytesRejection>,
) -> Response {
    let invalid = |msg: &str| error_response(StatusCode::BAD_REQUEST, msg, "invalid_request_error");
    let mut body = match parse_body(raw) {
        Ok(body) => body,
        Err((status, message, kind)) => return error_response(status, message, kind),
    };
    if !body.is_object() || !truthy(body.get("model")) || !body["messages"].is_array() {
        return invalid("`model` and `messages` are required");
    }
    let (fallback, session) = match routing_headers(&headers) {
        Ok(v) => v,
        Err(msg) => return invalid(msg),
    };
    if truthy(body.get("stream")) && body.get("stream_options").is_none() {
        // Needed so streamed answers still carry token counts when providers support it.
        body["stream_options"] = json!({ "include_usage": true });
    }
    if body["model"] == fake::MODEL {
        return fake_chat(&body, deadline);
    }

    let ticket = st.writer.reserve().await;
    match st.router.complete(body, &fallback, session.as_deref(), deadline).await {
        Ok(success) => {
            let extra = success.headers();
            let event = Event {
                key,
                provider: success.candidate.endpoint.provider.clone(),
                model: success.candidate.endpoint.raw_id.clone(),
                usage: Value::Null,
                completed: true,
            };
            match success.body {
                SuccessBody::Json(data) => {
                    let usage = data["usage"].clone();
                    let response = with_headers(Json(data).into_response(), extra);
                    if Instant::now() >= deadline {
                        return deadline_response();
                    }
                    ticket.record(Event { usage, ..event });
                    response
                }
                SuccessBody::Stream(stream) => {
                    let mut stream = stream_with_deadline(stream, deadline);
                    let mut accounting = StreamAccounting {
                        parser: UsageParser::default(),
                        event: Some(event),
                        ticket: Some(ticket),
                    };
                    let tracked = async_stream::stream! {
                        while let Some(chunk) = stream.next().await {
                            if let Ok(bytes) = &chunk { accounting.parser.feed(bytes); }
                            yield chunk;
                        }
                        // Queue before EOF; Drop also queues on cancellation.
                        if let Some(mut event) = accounting.event.take() {
                            event.usage = accounting.parser.usage.take();
                            event.completed = accounting.parser.done && !accounting.parser.failed;
                            if let Some(ticket) = accounting.ticket.take() { ticket.record(event); }
                        }
                    };
                    let resp = Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .header(header::CACHE_CONTROL, "no-cache")
                        .body(Body::from_stream(tracked))
                        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
                    with_headers(resp, extra)
                }
            }
        }
        Err(e) => complete_error(&st, e),
    }
}

/// The built-in `fake` model: made-up text, no provider contacted.
fn fake_chat(body: &Value, deadline: Instant) -> Response {
    let resp = if truthy(body.get("stream")) {
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/event-stream")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(stream_with_deadline(fake::stream(body), deadline)))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
    } else {
        Json(fake::completion(body)).into_response()
    };
    with_headers(resp, fake::headers())
}

/// How many different models are asked before giving up on getting a usable decision.
const DECISION_TRIES: usize = 3;

/// `POST /v1/systemone` (alias `/api/alpha/decisions`): answer typed questions about a state.
async fn systemone(
    State(st): State<AppState>,
    Extension(key): Extension<Identity>,
    Extension(deadline): Extension<Instant>,
    headers: HeaderMap,
    raw: Result<Bytes, BytesRejection>,
) -> Response {
    let invalid = |msg: &str| error_response(StatusCode::BAD_REQUEST, msg, "invalid_request_error");
    let body = match parse_body(raw) {
        Ok(body) => body,
        Err((status, message, kind)) => return error_response(status, message, kind),
    };
    let request = match systemone::parse_request(&body) {
        Ok(r) => r,
        Err(msg) => return invalid(&msg),
    };
    let (fallback, session) = match routing_headers(&headers) {
        Ok(v) => v,
        Err(msg) => return invalid(msg),
    };

    let messages = systemone::build_messages(&request);
    let mut last_problem = String::new();
    for _ in 0..DECISION_TRIES {
        let chat_body = json!({
            "fixed_provider": body["fixed_provider"],
            "preferred_provider": body["preferred_provider"],
            "model": request.model, "messages": messages, "temperature": 0, "stream": false });
        let ticket = st.writer.reserve().await;
        let success = match st.router.complete(chat_body, &fallback, session.as_deref(), deadline).await {
            Ok(s) => s,
            Err(e) => return complete_error(&st, e),
        };
        let extra = success.headers();
        let SuccessBody::Json(data) = &success.body else { continue };
        let answers = systemone::completion_text(data)
            .ok_or_else(|| "empty answer".to_string())
            .and_then(|text| systemone::read_answers(&request.questions, &text));
        if Instant::now() >= deadline {
            return deadline_response();
        }
        ticket.record(Event {
            key: key.clone(),
            provider: success.candidate.endpoint.provider.clone(),
            model: success.candidate.endpoint.raw_id.clone(),
            usage: data["usage"].clone(),
            completed: true,
        });
        match answers {
            Ok(answers) => {
                let tokens = |k: &str| data["usage"][k].as_u64().unwrap_or(0);
                let out = json!({
                    "model": success.candidate.model.name,
                    "answers": answers,
                    "usage": { "input_tokens": tokens("prompt_tokens"), "output_tokens": tokens("completion_tokens") },
                });
                return with_headers(Json(out).into_response(), extra);
            }
            Err(problem) => {
                // The next try goes to another endpoint: this one is paused for a moment.
                tracing::info!("decision from {} unusable: {problem}", success.candidate.endpoint.reference());
                st.router.reject(&success.candidate, &format!("unusable decision: {problem}"));
                last_problem = problem;
            }
        }
    }
    error_response(
        StatusCode::SERVICE_UNAVAILABLE, // not 502: Cloudflare would replace the JSON with an HTML page
        format!("no model returned a usable decision after {DECISION_TRIES} tries: {last_problem}"),
        "all_providers_failed",
    )
}

/// The HTTP answer for a request the router could not serve.
fn complete_error(st: &AppState, err: CompleteError) -> Response {
    match err {
        CompleteError::Deadline => deadline_response(),
        CompleteError::ContextTooLong {
            estimated_tokens,
            largest_context,
        } => error_response(
            StatusCode::BAD_REQUEST,
            format!(
                "estimated context is {estimated_tokens} tokens, but the largest matching context window is {largest_context}. Shorten the input or reduce the requested output tokens."
            ),
            "context_length_exceeded",
        ),
        CompleteError::UnknownModel(name) => {
            let tiers: Vec<&str> = st.settings.tiers.iter().map(|t| t.name.as_str()).collect();
            error_response(
                StatusCode::NOT_FOUND,
                format!("unknown model or tier {name:?}. Tiers: {}. See GET /v1/models.", tiers.join(", ")),
                "invalid_request_error",
            )
        }
        CompleteError::Exhausted(e) => {
            if let (Some(body), Some(status)) = (&e.last_body, e.last_status) {
                // Every endpoint rejected the request itself: pass the explanation through.
                let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                return (code, Json(body.clone())).into_response();
            }
            if e.last_status == Some(StatusCode::PAYLOAD_TOO_LARGE.as_u16()) {
                return error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "the provider rejected the request body size",
                    "request_too_large",
                );
            }
            // Keep the answer readable: the provider's error text is cut (the full text is in the server log).
            let short: Vec<Attempt> = e
                .attempts
                .iter()
                .map(|a| Attempt {
                    error: truncate(&a.error, 120),
                    ..a.clone()
                })
                .collect();
            let tried = serde_json::to_value(&short).unwrap_or(Value::Null);
            if e.candidates == 0 && e.skipped > 0 {
                let retry = e.retry_in.unwrap_or(1.0).ceil().max(1.0) as u64;
                let mut resp = (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({ "error": {
                        "message": "every matching endpoint is cooling down",
                        "type": "all_providers_busy",
                        "retry_in_seconds": retry,
                        "tried": tried,
                    }})),
                )
                    .into_response();
                resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(retry));
                return resp;
            }
            if e.candidates == 0 {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "no endpoint can serve this request (no providers loaded, or none supports the tools/images it needs)",
                    "no_endpoint",
                );
            }
            // 503, never 502/504: Cloudflare replaces an origin's 502 and 504 with its own HTML page,
            // so the caller would never see this JSON. The first line of the message is the whole story.
            let mut resp = (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": { "message": exhausted_message(&e.attempts), "type": "all_providers_failed", "tried": tried } })),
            )
                .into_response();
            // Come back when the first paused endpoint is free again.
            if let Some(wait) = e.attempts.iter().map(|a| a.cooldown_seconds).filter(|s| *s > 0).min() {
                resp.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(wait as u64));
            }
            resp
        }
    }
}

/// "all 8 endpoints tried failed (5 rate_limit, 2 server, 1 unavailable)".
fn exhausted_message(attempts: &[Attempt]) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for a in attempts {
        match counts.iter_mut().find(|(k, _)| *k == a.kind) {
            Some((_, n)) => *n += 1,
            None => counts.push((a.kind, 1)),
        }
    }
    let detail: Vec<String> = counts.iter().map(|(k, n)| format!("{n} {k}")).collect();
    format!(
        "all {} endpoints tried failed ({}). Details in error.tried; GET /admin/status shows the pauses.",
        attempts.len(),
        detail.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::parse_tokens;

    #[test]
    fn token_list_parsing() {
        assert_eq!(parse_tokens("a, b ,,a,c"), ["a", "b", "c"]);
        assert!(parse_tokens(" , ").is_empty());
        assert!(parse_tokens("").is_empty());
    }
}
