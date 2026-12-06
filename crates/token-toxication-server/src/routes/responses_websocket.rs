use super::*;
use crate::relay_attempt::{QueuedPermit, WEBSOCKET_TRANSPORT};
use crate::websocket_transport::{self, ConnectError};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::time::{Instant, timeout};
use tokio_tungstenite::{WebSocketStream, tungstenite};
use uuid::Uuid;

type UpstreamSocket = WebSocketStream<aioduct::upgrade::UpgradedSend>;

const LITE_METADATA: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
const MAX_RESPONSES: usize = 1024;

pub async fn relay_responses_websocket(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Result<Response, AppError> {
    // Authenticate before accepting the upgrade. Query-string credentials are
    // deliberately not accepted for a long-lived connection.
    authenticate_relay_api_key(&state, &headers, None).await?;
    validate_responses_protocol(&headers, &json!({}))?;
    if uri.query().is_some() {
        return Err(AppError::BadRequest(
            "WebSocket query parameters are not supported".into(),
        ));
    }
    Ok(upgrade
        .max_message_size(crate::RELAY_BODY_LIMIT_BYTES)
        .max_frame_size(crate::RELAY_BODY_LIMIT_BYTES)
        .on_upgrade(move |socket| serve(socket, state, headers)))
}

struct ActiveResponse {
    attempt: RelayAttempt,
    log: RelayAttemptLog,
    usage: UsageUpdate,
    response_id: Option<String>,
    request: Value,
    overload_retries: u8,
    interruption_requested: bool,
    output_started: bool,
    first_output_at: Option<Instant>,
}

#[derive(Clone, Copy)]
enum Stop {
    Client,
    Shutdown,
    Timeout,
    Upstream,
    Protocol(ProtocolError),
    Routing(StatusCode),
    Http(StatusCode),
    Authorization(StatusCode),
}

#[derive(Clone, Copy, thiserror::Error, Debug)]
enum ProtocolError {
    #[error("invalid_json")]
    InvalidJson,
    #[error("binary_event")]
    BinaryEvent,
    #[error("unsupported_event")]
    UnsupportedEvent,
    #[error("invalid_model")]
    InvalidModel,
    #[error("missing_input")]
    MissingInput,
    #[error("invalid_previous_response_id")]
    InvalidPreviousResponseId,
    #[error("previous_response_not_found")]
    PreviousResponseNotFound,
    #[error("websocket_connection_limit_reached")]
    ConnectionLimit,
    #[error("invalid_responses_lite")]
    InvalidResponsesLite,
    #[error("invalid_codex_context")]
    InvalidCodexContext,
    #[error("overlapping_create")]
    OverlappingCreate,
    #[error("event_while_request_pending")]
    EventWhileRequestPending(&'static str),
    #[error("invalid_interrupt")]
    InvalidInterrupt,
}

impl ProtocolError {
    fn event_type(self) -> &'static str {
        match self {
            Self::InvalidJson => "unknown",
            Self::BinaryEvent => "binary",
            Self::UnsupportedEvent => "other",
            Self::EventWhileRequestPending(event_type) => event_type,
            Self::InvalidInterrupt => "response.interrupt",
            _ => "response.create",
        }
    }
}

impl From<ProtocolError> for Stop {
    fn from(error: ProtocolError) -> Self {
        Self::Protocol(error)
    }
}

impl Stop {
    fn message(self) -> &'static str {
        match self {
            Self::Client => "client disconnected",
            Self::Shutdown => "server shutting down",
            Self::Timeout => "WebSocket relay timeout",
            Self::Upstream => "upstream WebSocket failed",
            Self::Protocol(ProtocolError::PreviousResponseNotFound) => {
                "previous response not found"
            }
            Self::Protocol(ProtocolError::ConnectionLimit) => "WebSocket connection limit reached",
            Self::Protocol(_) => "invalid WebSocket continuation or event",
            Self::Routing(_) => "WebSocket provider route selection failed",
            Self::Http(_) => "upstream WebSocket handshake rejected",
            Self::Authorization(_) => "upstream authorization failed",
        }
    }

    fn status(self) -> StatusCode {
        match self {
            Self::Http(status) | Self::Authorization(status) | Self::Routing(status) => status,
            Self::Protocol(_) => StatusCode::BAD_REQUEST,
            Self::Shutdown => StatusCode::SERVICE_UNAVAILABLE,
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
            _ => StatusCode::BAD_GATEWAY,
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Http(_) => "upstream_handshake_failed",
            Self::Authorization(_) => "upstream_authorization_failed",
            Self::Protocol(ProtocolError::PreviousResponseNotFound) => {
                "previous_response_not_found"
            }
            Self::Protocol(ProtocolError::ConnectionLimit) => "websocket_connection_limit_reached",
            Self::Protocol(_) => "invalid_websocket_request",
            Self::Routing(_) => "relay_route_selection_failed",
            Self::Shutdown => "relay_shutting_down",
            Self::Timeout => "relay_timeout",
            _ => "upstream_websocket_failed",
        }
    }

    fn outcome(self) -> &'static str {
        match self {
            Self::Protocol(_) => "protocol_rejection",
            Self::Routing(_) => "routing_failure",
            Self::Authorization(_) => "authorization_failure",
            Self::Http(_) => "upstream_handshake_failure",
            Self::Client => "client_disconnect",
            Self::Shutdown => "server_shutdown",
            Self::Timeout => "timeout",
            Self::Upstream => "upstream_failure",
        }
    }
}

struct ConnectionContext<'a> {
    state: &'a AppState,
    headers: &'a HeaderMap,
    queued_ms: &'a AtomicU64,
    connection_id: &'a str,
}

async fn serve(mut client: WebSocket, state: AppState, headers: HeaderMap) {
    let connection_id = Uuid::new_v4().to_string();
    tracing::debug!(
        transport = WEBSOCKET_TRANSPORT,
        connection_id = %connection_id,
        "responses WebSocket relay connection accepted"
    );
    let mut active = None;
    let mut shutdown = state.shutdown.subscribe();
    // Time spent queued for running-request slots extends the connection's
    // maximum duration instead of consuming it.
    let queued_ms = AtomicU64::new(0);
    let started = Instant::now();
    let stop = if *shutdown.borrow() {
        Stop::Shutdown
    } else {
        let context = ConnectionContext {
            state: &state,
            headers: &headers,
            queued_ms: &queued_ms,
            connection_id: &connection_id,
        };
        let relay = relay_connection(&mut client, &mut active, &context);
        tokio::pin!(relay);
        loop {
            let deadline = started
                + state.relay_stream_max_duration
                + Duration::from_millis(queued_ms.load(Ordering::Relaxed));
            tokio::select! {
                _ = shutdown.changed() => break Stop::Shutdown,
                stop = &mut relay => break stop.unwrap_err(),
                _ = tokio::time::sleep_until(deadline) => {
                    let extended = started
                        + state.relay_stream_max_duration
                        + Duration::from_millis(queued_ms.load(Ordering::Relaxed));
                    if extended <= Instant::now() {
                        break Stop::Timeout;
                    }
                }
            }
        }
    };
    let protocol_reason = match stop {
        Stop::Protocol(reason) => Some(reason),
        _ => None,
    };
    let request_id = active
        .as_ref()
        .map(|response| response.log.request_id.clone())
        .or_else(|| {
            matches!(stop, Stop::Protocol(_) | Stop::Routing(_)).then(|| Uuid::new_v4().to_string())
        });
    tracing::info!(
        transport = WEBSOCKET_TRANSPORT,
        connection_id = %connection_id,
        request_id = request_id.as_deref(),
        status_code = if matches!(stop, Stop::Client) { 499 } else { stop.status().as_u16() },
        outcome = stop.outcome(),
        protocol_reason = protocol_reason.as_ref().map(tracing::field::display),
        event_type = protocol_reason.map(ProtocolError::event_type),
        retry_count = active.as_ref().map_or(0, |response| response.overload_retries),
        connection_action = "close_client",
        termination = stop.message(),
        active_request = active.is_some(),
        "responses WebSocket relay connection terminated"
    );
    if let Some(active) = active {
        let usage = active.tokens();
        let result = match stop {
            Stop::Client => {
                active
                    .attempt
                    .record_client_disconnect(&active.log, usage)
                    .await
            }
            Stop::Shutdown => {
                active
                    .attempt
                    .record_server_shutdown(&active.log, usage)
                    .await
            }
            Stop::Protocol(_) => {
                active
                    .attempt
                    .record_application_failure(
                        &active.log,
                        StatusCode::BAD_REQUEST,
                        usage,
                        stop.message().into(),
                    )
                    .await
            }
            Stop::Http(status) | Stop::Authorization(status) | Stop::Routing(status) => {
                active
                    .attempt
                    .record_response(&active.log, status, &HeaderMap::new(), b"{}", usage)
                    .await
            }
            Stop::Timeout | Stop::Upstream => {
                active
                    .attempt
                    .record_failure_with_usage(
                        &active.log,
                        classify_transport_failure(stop.message().into(), Utc::now()),
                        usage,
                    )
                    .await
            }
        };
        if result.is_err() {
            tracing::warn!("failed to record WebSocket relay termination");
        }
    }
    if !matches!(stop, Stop::Client) {
        let error = json!({"type":"error", "status":stop.status().as_u16(), "error":{"type":"relay_error", "code":stop.code(), "message":stop.message()}});
        let _ = timeout(
            Duration::from_secs(1),
            client.send(Message::Text(error.to_string().into())),
        )
        .await;
    }
    let _ = timeout(Duration::from_secs(1), client.close()).await;
}

fn parse_event(text: &str) -> Result<Value, ProtocolError> {
    serde_json::from_str(text).map_err(|_| ProtocolError::InvalidJson)
}

fn event_kind(value: &Value) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

fn is_interrupt_acknowledgement(kind: &str) -> bool {
    matches!(
        kind,
        "response.interrupt.accepted" | "response.interrupt.failed"
    )
}

fn previous_response_id(value: &Value) -> Option<&Value> {
    value.get("previous_response_id").filter(|id| !id.is_null())
}

fn prepare_create(value: &mut Value, headers: &HeaderMap) -> Result<(), ProtocolError> {
    if event_kind(value) != Some("response.create") {
        return Err(ProtocolError::UnsupportedEvent);
    }
    if value
        .get("model")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(ProtocolError::InvalidModel);
    }
    validate_responses_request(value).map_err(|_| ProtocolError::MissingInput)?;
    if let Some(id) = previous_response_id(value)
        && !id
            .as_str()
            .is_some_and(|id| !id.is_empty() && id.len() <= 512)
    {
        return Err(ProtocolError::InvalidPreviousResponseId);
    }
    let mut protocol_headers = HeaderMap::new();
    if let Some(value) = headers.get(RESPONSES_LITE_HEADER) {
        protocol_headers.insert(RESPONSES_LITE_HEADER, value.clone());
    }
    if let Some(metadata) = value
        .get_mut("client_metadata")
        .and_then(Value::as_object_mut)
    {
        if let Some(lite) = metadata.get(LITE_METADATA) {
            if lite.as_str() != Some("true") {
                return Err(ProtocolError::InvalidResponsesLite);
            }
            protocol_headers.insert(RESPONSES_LITE_HEADER, HeaderValue::from_static("true"));
        }
        // Request-scoped protocol headers are encoded in WS metadata. Do not
        // allow the client to smuggle authentication or arbitrary internal headers.
        metadata.retain(|key, _| !key.starts_with("ws_request_header_") || key == LITE_METADATA);
    }
    validate_responses_protocol(&protocol_headers, value)
        .map_err(|_| ProtocolError::InvalidResponsesLite)
}

fn validate_continuation(
    value: &Value,
    model_changed: bool,
    previous: &HashSet<String>,
) -> Result<(), ProtocolError> {
    if previous.len() >= MAX_RESPONSES {
        return Err(ProtocolError::ConnectionLimit);
    }
    if let Some(id) = previous_response_id(value).and_then(Value::as_str)
        && (model_changed || !previous.contains(id))
    {
        return Err(ProtocolError::PreviousResponseNotFound);
    }
    Ok(())
}

async fn next_create(
    client: &mut WebSocket,
    headers: &HeaderMap,
    idle: Duration,
) -> Result<Value, Stop> {
    loop {
        match timeout(idle, client.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                let mut value = parse_event(&text)?;
                prepare_create(&mut value, headers)?;
                return Ok(value);
            }
            Ok(Some(Ok(Message::Ping(data)))) => {
                if !matches!(
                    timeout(idle, client.send(Message::Pong(data))).await,
                    Ok(Ok(()))
                ) {
                    return Err(Stop::Client);
                }
            }
            Ok(Some(Ok(Message::Pong(_)))) => {}
            Ok(Some(Ok(Message::Binary(_)))) => return Err(ProtocolError::BinaryEvent.into()),
            Err(_) => return Err(Stop::Timeout),
            _ => return Err(Stop::Client),
        }
    }
}

struct BoundModel {
    model: String,
    attempt: RelayAttempt,
    endpoint: String,
    upstream_headers: HeaderMap,
    upstream_response_headers: HeaderMap,
    upstream: Option<UpstreamSocket>,
    previous: HashSet<String>,
}

// A rate-limited candidate leaves the existing binding available to the caller.
async fn bind_model(
    client: &mut WebSocket,
    active: &mut Option<ActiveResponse>,
    context: &ConnectionContext<'_>,
    mut first: Value,
    mut retained_upstream: Option<&mut Option<UpstreamSocket>>,
) -> Result<Option<BoundModel>, Stop> {
    let ConnectionContext {
        state,
        headers,
        queued_ms,
        connection_id,
    } = *context;
    let idle = state.relay_stream_idle_timeout;
    let model = first["model"].as_str().expect("validated model").to_owned();
    let affinity = relay_session_affinity(state, "openai-responses", headers, &first);
    let authenticated = RelayAttempt::authenticate(state, headers, None)
        .await
        .map_err(|_| Stop::Client)?;
    let selection = authenticated.select("openai-responses", &model, affinity.as_ref());
    let mut binding = match while_queued(
        client,
        retained_upstream.as_deref_mut(),
        idle,
        connection_id,
        selection,
    )
    .await?
    {
        Ok(binding) => binding,
        Err(AppError::TooManyRequestsWithRetryAfter(_, retry_after)) => {
            reject_credit_request(
                client,
                idle,
                connection_id,
                &Uuid::new_v4().to_string(),
                retry_after,
                0,
            )
            .await?;
            return Ok(None);
        }
        Err(AppError::ServiceUnavailable(_)) => return Err(Stop::Shutdown),
        Err(error) => return Err(Stop::Routing(error.status())),
    };
    let first_permit = binding
        .take_queued_permit()
        .expect("selected attempt holds a running-request slot");
    queued_ms.fetch_add(binding.queue_wait().as_millis() as u64, Ordering::Relaxed);
    let account = &binding.selection().account;
    let context_headers = if is_codex_device_oauth_auth(&account.account.auth_mode) {
        match codex_context::request_headers_from_event(headers, &first) {
            Ok(headers) => headers,
            Err(_) => return Err(ProtocolError::InvalidCodexContext.into()),
        }
    } else {
        HeaderMap::new()
    };
    let base_endpoint = upstream_url(&account.account.base_url, "/v1/responses");
    *active = Some(start_response(
        &binding,
        first_permit,
        &mut first,
        &base_endpoint,
        headers.contains_key("x-codex-turn-state"),
    ));
    let auth = if is_codex_subscription_auth(&account.account.auth_mode) {
        match resolve_codex_authorization(state, account).await {
            Ok(auth) => Some(auth),
            Err(error) => return Err(Stop::Authorization(error.status())),
        }
    } else {
        None
    };
    let endpoint = auth
        .as_ref()
        .map(|auth| auth.endpoint.clone())
        .unwrap_or_else(|| upstream_url(&account.account.base_url, "/v1/responses"));
    let url = match url::Url::parse(&endpoint) {
        Ok(url) => url,
        Err(_) => return Err(Stop::Upstream),
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Stop::Upstream);
    }
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Stop::Upstream);
    }
    let mut upstream_headers = context_headers.clone();
    let secret = auth
        .as_ref()
        .map(|auth| auth.access_token.as_str())
        .unwrap_or(&account.api_key);
    let auth_header = if auth.is_some() || account.account.auth_mode == "bearer" {
        (header::AUTHORIZATION, format!("Bearer {secret}"))
    } else {
        (
            HeaderName::from_static(if account.account.auth_mode == "x-goog-api-key" {
                "x-goog-api-key"
            } else {
                "x-api-key"
            }),
            secret.to_owned(),
        )
    };
    let Ok(value) = HeaderValue::from_str(&auth_header.1) else {
        return Err(Stop::Upstream);
    };
    upstream_headers.insert(auth_header.0, value);
    if let Some(auth) = &auth {
        if let Some(account_id) = &auth.account_id {
            let Ok(value) = HeaderValue::from_str(account_id) else {
                return Err(Stop::Upstream);
            };
            upstream_headers.insert("chatgpt-account-id", value);
        }
        upstream_headers.insert("originator", HeaderValue::from_static(auth.originator));
    }
    upstream_headers.insert(
        "openai-beta",
        HeaderValue::from_static("responses_websockets=2026-02-06"),
    );
    if let Some(lite) = headers.get(RESPONSES_LITE_HEADER) {
        upstream_headers.insert(RESPONSES_LITE_HEADER, lite.clone());
    }
    // The model header must agree with routing, never the client's public alias.
    if let Ok(model) = HeaderValue::from_str(&binding.selection().upstream_model_id) {
        upstream_headers.insert("openai-model", model);
    }
    if let Some(current) = active.as_mut() {
        current.log.upstream_url = Some(endpoint.clone());
    }
    let connection = timeout(
        idle,
        websocket_transport::connect_with_headers(
            &state.websocket_http,
            &endpoint,
            upstream_headers.clone(),
        ),
    );
    let (mut upstream_socket, upstream_response_headers) =
        match while_queued(client, retained_upstream, idle, connection_id, connection).await? {
            Ok(Ok(connection)) => (connection.socket, connection.headers),
            Err(_) => return Err(Stop::Timeout),
            Ok(Err(ConnectError::Http { status, headers })) => {
                let mut current = active
                    .take()
                    .expect("handshake belongs to the starting request");
                let retry_after = crate::relay_retry::retry_after(&headers, Utc::now());
                current.log.retry_after_ms = retry_after.map(|delay| delay.as_millis() as u64);
                if current
                    .attempt
                    .record_response(&current.log, status, &headers, b"{}", TokenUsage::default())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        transport = WEBSOCKET_TRANSPORT,
                        connection_id,
                        request_id = %current.log.request_id,
                        status_code = status.as_u16(),
                        "failed to record upstream WebSocket handshake rejection"
                    );
                }
                if status == StatusCode::TOO_MANY_REQUESTS {
                    reject_upstream_upgrade(
                        client,
                        idle,
                        connection_id,
                        &current.log.request_id,
                        retry_after,
                    )
                    .await?;
                    return Ok(None);
                }
                return Err(Stop::Http(status));
            }
            _ => return Err(Stop::Upstream),
        };
    if !matches!(
        timeout(
            idle,
            upstream_socket.send(tungstenite::Message::Text(first.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    ) {
        return Err(Stop::Upstream);
    }
    Ok(Some(BoundModel {
        model,
        attempt: binding,
        endpoint,
        upstream_headers,
        upstream_response_headers,
        upstream: Some(upstream_socket),
        previous: HashSet::new(),
    }))
}

async fn relay_connection(
    client: &mut WebSocket,
    active: &mut Option<ActiveResponse>,
    context: &ConnectionContext<'_>,
) -> Result<(), Stop> {
    let ConnectionContext {
        state,
        headers,
        queued_ms,
        connection_id,
    } = *context;
    let idle = state.relay_stream_idle_timeout;
    let mut bound = loop {
        let first = next_create(client, headers, idle).await?;
        if let Some(binding) = bind_model(client, active, context, first, None).await? {
            break binding;
        }
    };
    let mut idle_deadline = Instant::now() + idle;
    loop {
        let BoundModel {
            model,
            attempt: binding,
            endpoint,
            upstream_headers,
            upstream_response_headers,
            upstream,
            previous,
        } = &mut bound;
        tokio::select! {
            _ = tokio::time::sleep_until(idle_deadline) => return Err(Stop::Timeout),
            message = client.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if authenticate_relay_api_key(state, headers, None).await.is_err() { return Err(Stop::Client); }
                        let mut value = parse_event(&text)?;
                        match event_kind(&value) {
                            Some("response.interrupt") => {
                                relay_interrupt(client, upstream.as_mut(), active.as_mut(), previous, &value, idle, connection_id).await?;
                                idle_deadline = Instant::now() + idle;
                                continue;
                            }
                            Some("response.create") => {}
                            _ => return Err(ProtocolError::UnsupportedEvent.into()),
                        }
                        if active.is_some() { return Err(ProtocolError::OverlappingCreate.into()); }
                        prepare_create(&mut value, headers)?;
                        let model_changed = value["model"].as_str() != Some(model.as_str());
                        validate_continuation(&value, model_changed, previous)?;
                        if model_changed {
                            if let Some(replacement) = bind_model(client, active, context, value, Some(upstream)).await? {
                                tracing::info!(
                                    transport = WEBSOCKET_TRANSPORT,
                                    connection_id,
                                    event_type = "response.create",
                                    connection_action = "replace_upstream",
                                    "responses WebSocket client changed model"
                                );
                                bound = replacement;
                            }
                            idle_deadline = Instant::now() + idle;
                            continue;
                        }
                        let queued_at = Instant::now();
                        let permit = match while_queued(client, Some(upstream), idle, connection_id, binding.acquire_permit()).await {
                            Ok(Ok(permit)) => permit,
                            Ok(Err(AppError::TooManyRequestsWithRetryAfter(_, retry_after))) => {
                                reject_credit_request(client, idle, connection_id, &Uuid::new_v4().to_string(), retry_after, 0).await?;
                                queued_ms.fetch_add(queued_at.elapsed().as_millis() as u64, Ordering::Relaxed);
                                idle_deadline = Instant::now() + idle;
                                continue;
                            }
                            Ok(Err(_)) => return Err(Stop::Shutdown),
                            Err(stop) => return Err(stop),
                        };
                        queued_ms.fetch_add(queued_at.elapsed().as_millis() as u64, Ordering::Relaxed);
                        if upstream.is_none() {
                            let connection = match while_queued(client, None, idle, connection_id, connect_upstream(state, endpoint, upstream_headers, idle)).await {
                                Ok(Ok(connection)) => connection,
                                Ok(Err(stop)) | Err(stop) => return Err(stop),
                            };
                            *upstream_response_headers = connection.headers;
                            *upstream = Some(connection.socket);
                        }
                        *active = Some(start_response(
                            binding,
                            permit,
                            &mut value,
                            endpoint,
                            headers.contains_key("x-codex-turn-state"),
                        ));
                        let Some(upstream_socket) = upstream.as_mut().map(|socket| &mut *socket) else {
                            return Err(Stop::Upstream);
                        };
                        if !matches!(timeout(idle, upstream_socket.send(tungstenite::Message::Text(value.to_string().into()))).await, Ok(Ok(()))) { return Err(Stop::Upstream); }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if !matches!(timeout(idle, client.send(Message::Pong(data))).await, Ok(Ok(()))) { return Err(Stop::Client); }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Binary(_))) => return Err(ProtocolError::BinaryEvent.into()),
                    _ => return Err(Stop::Client),
                }
                idle_deadline = Instant::now() + idle;
            }
            message = async {
                match upstream.as_mut().map(|socket| &mut *socket) {
                    Some(upstream) => upstream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match message {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        let mut value: Value = match serde_json::from_str(&text) { Ok(value) => value, Err(_) => return Err(Stop::Upstream) };
                        let kind = value
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if kind == "codex.response.metadata" {
                            add_websocket_metadata_headers(&mut value, upstream_response_headers);
                        }
                        if value.pointer("/response/id").and_then(Value::as_str).is_some_and(|id| previous.contains(id)) {
                            continue;
                        }
                        if is_interrupt_acknowledgement(&kind) && active.is_some()
                            && value.get("response_id").and_then(Value::as_str).is_some_and(|id| previous.contains(id))
                        {
                            continue;
                        }
                        let stream_failure = openai_responses_stream_failure(&value);
                        let retryable_failure = stream_failure
                            .as_ref()
                            .is_some_and(|failure| failure.retryable);
                        let overload_retry = active.as_ref().is_some_and(|current| {
                            !current.output_started
                                && !current.interruption_requested
                                && is_codex_subscription_auth(
                                    &binding.selection().account.account.auth_mode,
                                )
                                && request_is_replay_safe(WireApi::OpenAiResponses, &current.request)
                                && retryable_failure
                        });
                        if let Some(current) = active.as_mut() {
                            current.output_started |= is_output_started(&value);
                            if current.first_output_at.is_none() && is_output_delta(&value) {
                                current.first_output_at = Some(Instant::now());
                                current.log.ttft_ms = Some(current.attempt.elapsed_ms());
                            }
                            current.usage.merge(usage_update(&value));
                            if let Some(id) = value.pointer("/response/id").and_then(Value::as_str) {
                                if id.is_empty() || id.len() > 512 { return Err(Stop::Upstream); }
                                if current.response_id.as_deref().is_some_and(|expected| expected != id) { return Err(Stop::Upstream); }
                                current.response_id = Some(id.to_owned());
                            }
                        }
                        if matches!(kind.as_str(), "response.completed" | "response.failed" | "response.incomplete" | "error")
                            && let Some(mut current) = active.take() {
                                current.log.output_started = current.output_started;
                                let closes_upstream = matches!(kind.as_str(), "response.failed" | "error");
                                let interrupted = kind == "response.incomplete"
                                    && value.pointer("/response/incomplete_details/reason").and_then(Value::as_str) == Some("interrupted");
                                let wrapped_status = (kind == "error").then(|| value.get("status").or_else(|| value.get("status_code")))
                                    .flatten().and_then(Value::as_u64).and_then(|status| u16::try_from(status).ok())
                                    .and_then(|status| StatusCode::from_u16(status).ok())
                                    .filter(|status| status.is_client_error() || status.is_server_error());
                                let route_failure = stream_failure.as_ref().and_then(|failure| {
                                    classify_upstream_application_failure(
                                        failure.code.as_deref(), failure.log_error(), Utc::now(),
                                    )
                                });
                                let failure_status = route_failure.as_ref().and_then(|failure| failure.status_code)
                                    .and_then(|status| StatusCode::from_u16(status).ok());
                                let retrying = overload_retry && current.overload_retries < MAX_OVERLOAD_RETRIES;
                                let status = if retrying {
                                    failure_status.unwrap_or(StatusCode::BAD_GATEWAY)
                                } else {
                                    wrapped_status.or(failure_status).unwrap_or(
                                        if kind == "response.completed" || interrupted { StatusCode::OK } else { StatusCode::BAD_GATEWAY }
                                    )
                                };
                                tracing::info!(
                                    transport = WEBSOCKET_TRANSPORT,
                                    connection_id,
                                    request_id = %current.log.request_id,
                                    event_type = %kind,
                                    connection_action = if retrying { "replace_upstream_and_retry" } else if closes_upstream { "close_upstream_keep_client" } else { "keep_open" },
                                    status_code = status.as_u16(),
                                    outcome = if retrying { "retrying" } else if interrupted { "interrupted" } else if status.is_success() { "success" } else { "upstream_error" },
                                    retry_count = current.overload_retries,
                                    "responses WebSocket upstream terminal event"
                                );
                                if retrying {
                                    let mut current = current;
                                    if let Some(failure) = stream_failure.as_ref() {
                                        current.log.retry_after_ms = failure
                                            .retry_after
                                            .map(|delay| delay.as_millis() as u64);
                                        if current
                                            .attempt
                                            .record_application_failure(
                                                &current.log,
                                                status,
                                                current.tokens(),
                                                failure.log_error(),
                                            )
                                            .await
                                            .is_err()
                                        {
                                            return Err(Stop::Upstream);
                                        }
                                    }
                                    current.overload_retries += 1;
                                    current.log.overload_retry_count = current.overload_retries;
                                    current.log.is_overload_retry = true;
                                    current.log.overload_retry_started = true;
                                    current.log.attempt_index = current.overload_retries;
                                    let delay = crate::relay_retry::delay(
                                        current.overload_retries,
                                        stream_failure
                                            .as_ref()
                                            .and_then(|failure| failure.retry_after),
                                        &mut rand::rng(),
                                    );
                                    tracing::info!(
                                        transport = WEBSOCKET_TRANSPORT,
                                        connection_id,
                                        request_id = %current.log.request_id,
                                        retry_count = current.overload_retries,
                                        delay_seconds = delay.as_secs(),
                                        "retrying Codex subscription transient failure"
                                    );
                                    current.usage = UsageUpdate::default();
                                    current.first_output_at = None;
                                    current.response_id = None;
                                    current.output_started = false;
                                    let _ = current.attempt.take_queued_permit();
                                    let _ = upstream.take();
                                    while_queued(client, None, idle, connection_id, tokio::time::sleep(delay)).await?;
                                    let permit = match while_queued(client, None, idle, connection_id, binding.acquire_permit()).await {
                                        Ok(Ok(permit)) => permit,
                                        Ok(Err(AppError::TooManyRequestsWithRetryAfter(_, retry_after))) => {
                                            reject_credit_request(client, idle, connection_id, &current.log.request_id, retry_after, current.overload_retries).await?;
                                            idle_deadline = Instant::now() + idle;
                                            continue;
                                        }
                                        Ok(Err(_)) => return Err(Stop::Shutdown),
                                        Err(stop) => return Err(stop),
                                    };
                                    current.attempt = binding.continuation(permit);
                                    *active = Some(current);
                                    *upstream = match while_queued(client, None, idle, connection_id, connect_upstream(state, endpoint, upstream_headers, idle)).await {
                                        Ok(Ok(connection)) => {
                                            *upstream_response_headers = connection.headers;
                                            Some(connection.socket)
                                        },
                                        Ok(Err(stop)) | Err(stop) => return Err(stop),
                                    };
                                    let request = active.as_ref().expect("retry is active").request.to_string();
                                    let Some(upstream_socket) = upstream.as_mut().map(|socket| &mut *socket) else {
                                        return Err(Stop::Upstream);
                                    };
                                    if !matches!(timeout(idle, upstream_socket.send(tungstenite::Message::Text(request.into()))).await, Ok(Ok(()))) {
                                        return Err(Stop::Upstream);
                                    }
                                    idle_deadline = Instant::now() + idle;
                                    continue;
                                }
                                let terminal_transient = is_codex_subscription_auth(
                                    &binding.selection().account.account.auth_mode,
                                ) && stream_failure
                                    .as_ref()
                                    .is_some_and(|failure| failure.retryable);
                                if terminal_transient {
                                    current.log.overload_retry_exhausted =
                                        current.overload_retries >= MAX_OVERLOAD_RETRIES;
                                    current.log.overload_retry_skip_reason = Some(
                                        if current.log.overload_retry_exhausted {
                                            "retry_budget_exhausted"
                                        } else if current.interruption_requested {
                                            "interruption_requested"
                                        } else if current.output_started {
                                            "response_already_started"
                                        } else if !request_is_replay_safe(
                                            WireApi::OpenAiResponses,
                                            &current.request,
                                        ) {
                                            "request_not_replay_safe"
                                        } else {
                                            "transient_not_replayable"
                                        }
                                        .to_string(),
                                    );
                                }
                                let result = if let Some(status) = wrapped_status {
                                    let error_body = json!({"error":{"code":stream_failure.as_ref().and_then(|failure| failure.code.as_deref())}}).to_string();
                                    let error = stream_failure
                                        .as_ref()
                                        .and_then(|failure| failure.class)
                                        .map(|class| format!("upstream stream failed ({class})"));
                                    current
                                        .attempt
                                        .record_response_with_error(
                                            &current.log,
                                            status,
                                            &HeaderMap::new(),
                                            error_body.as_bytes(),
                                            current.tokens(),
                                            error,
                                        )
                                        .await
                                } else if let Some(failure) = route_failure {
                                    current.attempt.record_failure_with_usage(&current.log, failure, current.tokens()).await
                                } else if let Some(failure) = stream_failure {
                                    current.attempt.record_application_failure(&current.log, status, current.tokens(), failure.log_error()).await
                                } else if kind == "response.incomplete" && !interrupted {
                                    current.attempt.record_application_failure(&current.log, StatusCode::BAD_GATEWAY, current.tokens(), "upstream response incomplete".into()).await
                                } else {
                                    current.attempt.record_response(&current.log, StatusCode::OK, &HeaderMap::new(), b"{}", current.tokens()).await
                                };
                                if result.is_err() { return Err(Stop::Upstream); }
                                if let Some(id) = value.pointer("/response/id").and_then(Value::as_str) { previous.insert(id.to_owned()); }
                                if closes_upstream {
                                    *upstream = None;
                                }
                            }
                        if !matches!(timeout(idle, client.send(Message::Text(value.to_string().into()))).await, Ok(Ok(()))) { return Err(Stop::Client); }
                    }
                    Some(Ok(tungstenite::Message::Ping(data))) => {
                        let Some(upstream_socket) = upstream.as_mut().map(|socket| &mut *socket) else {
                            return Err(Stop::Upstream);
                        };
                        if !matches!(timeout(idle, upstream_socket.send(tungstenite::Message::Pong(data))).await, Ok(Ok(()))) { return Err(Stop::Upstream); }
                    }
                    Some(Ok(tungstenite::Message::Pong(_))) => {}
                    _ => {
                        *upstream = None;
                        if active.is_some() {
                            return Err(Stop::Upstream);
                        }
                    }
                }
                idle_deadline = Instant::now() + idle;
            }
        }
    }
}

fn interrupt_target(value: &Value) -> Result<&str, ProtocolError> {
    let Some(id) = value
        .get("response_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 512)
    else {
        return Err(ProtocolError::InvalidInterrupt);
    };
    if value.get("mode").and_then(Value::as_str) != Some("discard_partial_items") {
        return Err(ProtocolError::InvalidInterrupt);
    }
    Ok(id)
}

async fn relay_interrupt(
    client: &mut WebSocket,
    upstream: Option<&mut UpstreamSocket>,
    active: Option<&mut ActiveResponse>,
    previous: &HashSet<String>,
    value: &Value,
    idle: Duration,
    connection_id: &str,
) -> Result<(), Stop> {
    let id = interrupt_target(value)?;
    if active
        .as_ref()
        .is_some_and(|current| current.response_id.as_deref() == Some(id))
    {
        let current = active.expect("interrupt targets the active response");
        let upstream = upstream.ok_or(Stop::Upstream)?;
        let event =
            json!({"type":"response.interrupt", "response_id":id, "mode":"discard_partial_items"});
        if !matches!(
            timeout(
                idle,
                upstream.send(tungstenite::Message::Text(event.to_string().into()))
            )
            .await,
            Ok(Ok(()))
        ) {
            return Err(Stop::Upstream);
        }
        current.interruption_requested = true;
        tracing::info!(
            transport = WEBSOCKET_TRANSPORT,
            connection_id,
            request_id = %current.log.request_id,
            event_type = "response.interrupt",
            retry_count = current.overload_retries,
            connection_action = "forward_upstream",
            "responses WebSocket interrupt forwarded"
        );
    } else {
        let outcome = if previous.contains(id) {
            "already_finished"
        } else {
            "response_not_found"
        };
        reject_interrupt(client, idle, connection_id, id, outcome).await?;
    }
    Ok(())
}

async fn reject_interrupt(
    client: &mut WebSocket,
    idle: Duration,
    connection_id: &str,
    response_id: &str,
    outcome: &'static str,
) -> Result<(), Stop> {
    tracing::info!(
        transport = WEBSOCKET_TRANSPORT,
        connection_id,
        control_event_id = %Uuid::new_v4(),
        event_type = "response.interrupt",
        status_code = 400,
        outcome,
        connection_action = "keep_open",
        "responses WebSocket interrupt rejected"
    );
    let event = json!({"type":"response.interrupt.failed", "response_id":response_id});
    send_client_event(client, idle, event).await
}

async fn reject_upstream_upgrade(
    client: &mut WebSocket,
    idle: Duration,
    connection_id: &str,
    request_id: &str,
    retry_after: Option<Duration>,
) -> Result<(), Stop> {
    tracing::info!(
        transport = WEBSOCKET_TRANSPORT,
        connection_id,
        request_id,
        status_code = 429,
        outcome = "rate_limited",
        retry_count = 0,
        connection_action = "keep_open",
        "responses WebSocket upstream handshake rate limited"
    );
    let mut event = json!({"type":"error", "status":429,
        "error":{"type":"rate_limit_error", "code":"upstream_handshake_failed",
            "message":"upstream WebSocket handshake rejected"}});
    if let Some(delay) = retry_after {
        // Wrapped WebSocket errors carry HTTP retry advice in their headers.
        event["headers"] = json!({"retry-after":delay.as_millis().div_ceil(1000).to_string()});
    }
    send_client_event(client, idle, event).await
}

async fn reject_credit_request(
    client: &mut WebSocket,
    idle: Duration,
    connection_id: &str,
    request_id: &str,
    retry_after: u64,
    retry_count: u8,
) -> Result<(), Stop> {
    tracing::info!(
        transport = WEBSOCKET_TRANSPORT,
        connection_id,
        request_id,
        status_code = 429,
        outcome = "rate_limited",
        retry_count,
        connection_action = "keep_open",
        "responses WebSocket credits policy rejected request"
    );
    let event = json!({"type":"error", "status":429,
        "error":{"type":"rate_limit_error", "code":"credits_policy_unavailable",
            "message":"The provider account is unavailable for this request.", "retry_after":retry_after}});
    send_client_event(client, idle, event).await
}

async fn send_client_event(
    client: &mut WebSocket,
    idle: Duration,
    event: Value,
) -> Result<(), Stop> {
    match timeout(idle, client.send(Message::Text(event.to_string().into()))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(Stop::Client),
    }
}

/// Drives `wait` (which may be queued for a running-request slot) while
/// servicing both sockets. A closed idle upstream is retired so a rejected
/// replacement can still leave the client connection and its binding intact.
async fn while_queued<T>(
    client: &mut WebSocket,
    mut upstream: Option<&mut Option<UpstreamSocket>>,
    idle: Duration,
    connection_id: &str,
    wait: impl std::future::Future<Output = T>,
) -> Result<T, Stop> {
    tokio::pin!(wait);
    loop {
        let upstream_next = async {
            match upstream.as_deref_mut().and_then(Option::as_mut) {
                Some(upstream) => upstream.next().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            value = &mut wait => return Ok(value),
            message = client.next() => match message {
                Some(Ok(Message::Ping(data))) => {
                    if !matches!(timeout(idle, client.send(Message::Pong(data))).await, Ok(Ok(()))) {
                        return Err(Stop::Client);
                    }
                }
                Some(Ok(Message::Pong(_))) => {}
                // Only one response may be in flight per connection.
                Some(Ok(Message::Text(text))) => {
                    let value = parse_event(&text)?;
                    let event_type = match event_kind(&value) {
                        Some("response.interrupt") => {
                            let id = interrupt_target(&value)?;
                            reject_interrupt(client, idle, connection_id, id, "no_active_response").await?;
                            continue;
                        }
                        Some("response.create") => "response.create",
                        _ => "other",
                    };
                    return Err(ProtocolError::EventWhileRequestPending(event_type).into());
                }
                Some(Ok(Message::Binary(_))) => return Err(ProtocolError::BinaryEvent.into()),
                _ => return Err(Stop::Client),
            },
            message = upstream_next => match message {
                Some(Ok(tungstenite::Message::Ping(data))) => {
                    let slot = upstream.as_deref_mut().expect("ping came from the idle upstream");
                    let socket = slot.as_mut().expect("upstream is present");
                    if !matches!(timeout(idle, socket.send(tungstenite::Message::Pong(data))).await, Ok(Ok(()))) {
                        *slot = None;
                    }
                }
                Some(Ok(tungstenite::Message::Pong(_))) => {}
                // An acknowledgement can follow the terminal event of the last response.
                Some(Ok(tungstenite::Message::Text(text)))
                    if parse_event(&text).ok().as_ref().and_then(event_kind).is_some_and(is_interrupt_acknowledgement) => {}
                Some(Ok(tungstenite::Message::Close(_)) | Err(_)) | None => {
                    *upstream.as_deref_mut().expect("event came from the idle upstream") = None;
                }
                // No response is in flight, so other data frames are unexpected.
                _ => return Err(Stop::Upstream),
            },
        }
    }
}

fn start_response(
    binding: &RelayAttempt,
    permit: QueuedPermit,
    value: &mut Value,
    endpoint: &str,
    turn_state_header_present: bool,
) -> ActiveResponse {
    let client_request = value.clone();
    value["model"] = json!(binding.selection().upstream_model_id);
    let stripped = strip_upstream_params(
        value,
        &binding.selection().strip_params,
        WireApi::OpenAiResponses,
        &binding.selection().account.account.auth_mode,
    );
    let mut request_summary =
        build_request_summary(value, value.to_string().len() as u64, stripped);
    request_summary.responses = Some(responses_request_metadata(
        &client_request,
        value,
        turn_state_header_present,
    ));
    ActiveResponse {
        attempt: binding.continuation(permit),
        log: RelayAttemptLog {
            request_id: Uuid::new_v4().to_string(),
            path: "/openai/v1/responses".into(),
            transport: WEBSOCKET_TRANSPORT,
            upstream_url: Some(endpoint.into()),
            request_summary: Some(request_summary),
            overload_retry_count: 0,
            is_overload_retry: false,
            overload_retry_started: false,
            overload_retry_exhausted: false,
            overload_retry_skip_reason: None,
            client_retry_advice_injected: false,
            attempt_index: 0,
            output_started: false,
            retry_after_ms: None,
            ttft_ms: None,
        },
        usage: UsageUpdate::default(),
        response_id: None,
        request: value.clone(),
        overload_retries: 0,
        interruption_requested: false,
        output_started: false,
        first_output_at: None,
    }
}

impl ActiveResponse {
    fn tokens(&self) -> TokenUsage {
        self.usage.tokens_with_generation(self.first_output_at)
    }
}

async fn connect_upstream(
    state: &AppState,
    endpoint: &str,
    headers: &HeaderMap,
    idle: Duration,
) -> Result<websocket_transport::ConnectedSocket, Stop> {
    match timeout(
        idle,
        websocket_transport::connect_with_headers(&state.websocket_http, endpoint, headers.clone()),
    )
    .await
    {
        Ok(Ok(socket)) => Ok(socket),
        Ok(Err(ConnectError::Http { status, .. })) => Err(Stop::Http(status)),
        Err(_) => Err(Stop::Timeout),
        _ => Err(Stop::Upstream),
    }
}

fn add_websocket_metadata_headers(value: &mut Value, handshake_headers: &HeaderMap) {
    let mut allowed = HeaderMap::new();
    codex_context::copy_response_headers(handshake_headers, &mut allowed);
    if allowed.is_empty() {
        return;
    }
    let Some(event) = value.as_object_mut() else {
        return;
    };
    let headers = event
        .entry("headers")
        .or_insert_with(|| Value::Object(serde_json::Map::new()));
    let Some(headers) = headers.as_object_mut() else {
        return;
    };
    for (name, header_value) in &allowed {
        if let Ok(value) = header_value.to_str() {
            headers
                .entry(name.as_str().to_string())
                .or_insert_with(|| Value::String(value.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_response_limit_uses_codex_retry_code() {
        let request = json!({"type":"response.create", "model":"gpt-6.2-astra", "input":[]});
        let mut previous: HashSet<_> = (1..MAX_RESPONSES).map(|i| format!("resp_{i}")).collect();
        assert!(validate_continuation(&request, false, &previous).is_ok());
        previous.insert("resp_last".into());
        let stop = Stop::from(validate_continuation(&request, false, &previous).unwrap_err());
        assert_eq!(stop.status(), StatusCode::BAD_REQUEST);
        assert_eq!(stop.code(), "websocket_connection_limit_reached");
    }
}
