use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::models::RequestOutcomeMetric;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::response::IntoResponse;
use futures_util::SinkExt;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{self, client::IntoClientRequest},
};

#[tokio::test]
async fn websocket_failures_preserve_status_health_and_privacy() {
    for (mode, status) in [
        ("handshake", 401),
        ("handshake", 403),
        ("handshake", 429),
        ("handshake", 503),
        ("refresh", 401),
        ("refresh", 403),
        ("refresh", 500),
        ("application", 429),
        ("application", 502),
        ("wrapped", 429),
        ("wrapped_alias", 403),
        ("wrapped_code", 429),
        ("wrapped_replay", 400),
        ("wrapped_turn_state", 400),
    ] {
        let upstream = Router::new()
            .route("/oauth/token", post(move || async move {
                (StatusCode::from_u16(status).unwrap(), "synthetic-private-auth-error")
            }))
            .route("/v1/responses", get(move |ws: WebSocketUpgrade| async move {
                if mode == "handshake" {
                    return (StatusCode::from_u16(status).unwrap(), "synthetic-private-handshake").into_response();
                }
                ws.on_upgrade(move |mut socket| async move {
                    let _ = socket.next().await;
                     let code = match mode {
                         "wrapped_replay" => "previous_response_not_found",
                         "wrapped_turn_state" => "invalid_request_error",
                         _ if status == 429 => "rate_limit_exceeded",
                         _ => "server_error",
                     };
                     let message = match mode {
                         "wrapped_turn_state" => "invalid x-codex-turn-state continuation",
                         _ => "synthetic-private-error",
                     };
                     let event = if mode.starts_with("wrapped") {
                         let mut event = json!({"type":"error","error":{"code":code,"message":message}});
                        if mode != "wrapped_code" {
                            event[if mode == "wrapped_alias" { "status_code" } else { "status" }] = json!(status);
                        }
                        event
                    } else {
                        json!({"type":"response.failed","response":{"id":"resp_failure","error":{"code":code,"message":"synthetic-private-error"},"usage":{"input_tokens":7,"output_tokens":2}}})
                    };
                    socket.send(Message::Text(event.to_string().into())).await.unwrap();
                    while let Some(Ok(message)) = socket.next().await {
                        if matches!(message, Message::Close(_)) { break; }
                    }
                })
            }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });
        let database_path = test_database_path();
        let db = Db::open(&database_path).await.unwrap();
        let secret = if mode == "refresh" {
            json!({"type":"token-toxication-codex-oauth-v1","refresh":"synthetic-refresh","issuer":base_url}).to_string()
        } else {
            "synthetic-provider-key".into()
        };
        let seed = seed_relay_route(
            &db,
            RelayRouteSeed {
                base_url,
                provider: "openai-compatible",
                auth_mode: if mode == "refresh" {
                    "codex-oauth"
                } else {
                    "bearer"
                },
                provider_secret: secret,
                wire_api: "openai-responses",
                public_model: "public-coding",
                upstream_model: "mock",
            },
        )
        .await;
        let state = test_state(db, database_path.clone());
        let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut request = format!(
            "ws://{}/openai/v1/responses",
            listener.local_addr().unwrap()
        )
        .into_client_request()
        .unwrap();
        let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
        );
        let (mut client, _) = connect_async(request).await.unwrap();
        client
            .send(tungstenite::Message::Text(
                json!({"type":"response.create","model":"public-coding","input":"synthetic"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let events = tokio::time::timeout(Duration::from_secs(3), async {
            let mut events = Vec::<Value>::new();
            while let Some(Ok(message)) = client.next().await {
                if let tungstenite::Message::Text(text) = message {
                    events.push(serde_json::from_str(&text).unwrap());
                    if events.len() == 1 {
                        break;
                    }
                } else if matches!(message, tungstenite::Message::Close(_)) {
                    break;
                }
            }
            events
        })
        .await
        .unwrap();
        let expected = if mode == "refresh" && status == 403 {
            401
        } else {
            status
        };
        let logs = state.db.list_request_logs(20).await.unwrap();
        assert_eq!(logs.len(), 1, "{mode}/{status}");
        assert_eq!(logs[0].status_code, expected, "{mode}/{status}");
        assert_eq!(
            logs[0].input_tokens,
            if mode == "application" { 7 } else { 0 }
        );
        let route = state
            .db
            .get_provider_model_route(&seed.route_id)
            .await
            .unwrap()
            .unwrap();
        let account = state
            .db
            .get_provider_account(&seed.account_id)
            .await
            .unwrap()
            .unwrap();
        if matches!(expected, 401 | 403) {
            assert_eq!(account.status, "blocked", "{mode}/{status}");
            assert_eq!(route.status, "degraded");
        } else if expected == 400 {
            assert_ne!(account.status, "blocked", "{mode}/{status}");
            assert_eq!(route.status, "degraded", "{mode}/{status}");
        } else {
            assert_eq!(route.status, "cooling_down", "{mode}/{status}");
            assert!(route.cooldown_until.is_some());
        }
        assert_eq!(route.last_status_code, Some(expected));
        if mode == "wrapped_replay" || mode == "wrapped_turn_state" {
            let expected_class = if mode == "wrapped_replay" {
                "replay_missing_item"
            } else {
                "turn_state"
            };
            let expected_error = format!("upstream stream failed ({expected_class})");
            assert_eq!(logs[0].error.as_deref(), Some(expected_error.as_str()));
            let (_, _, outcomes, _) = state.relay_metrics.snapshot();
            assert!(outcomes.iter().any(|metric| {
                metric.transport == "websocket"
                    && metric.status_code == 400
                    && metric.outcome == expected_class
                    && metric.retry_count == 0
            }));
        }
        assert_eq!(events.len(), 1, "one terminal error: {mode}/{status}");
        if matches!(mode, "handshake" | "refresh") {
            assert_eq!(events[0]["status"], expected);
            assert!(events[0]["error"]["code"].as_str().is_some());
            assert!(!events[0].to_string().contains("synthetic-private"));
        }
        assert!(
            !serde_json::to_string(&logs)
                .unwrap()
                .contains("synthetic-private")
        );
        assert!(
            !serde_json::to_string(&account)
                .unwrap()
                .contains("synthetic-private")
        );
        let _ = client.close(None).await;
        relay_task.abort();
        upstream_task.abort();
        drop(client);
        drop(state);
        remove_test_database(&database_path);
    }
}

#[tokio::test]
async fn websocket_terminations_record_once_and_close_upstream() {
    for mode in [
        "disconnect",
        "shutdown",
        "timeout",
        "failed",
        "incomplete",
        "overlap",
    ] {
        let closed = Arc::new(tokio::sync::Notify::new());
        let server_closed = closed.clone();
        let upstream = Router::new().route("/v1/responses", get(move |ws: WebSocketUpgrade| {
            let closed = server_closed.clone();
            async move { ws.on_upgrade(move |mut socket| async move {
                let _ = socket.next().await;
                let created = json!({"type":"response.created","response":{"id":"resp_test"}});
                let _ = socket.send(Message::Text(created.to_string().into())).await;
                if matches!(mode, "failed" | "incomplete") {
                    let event = json!({"type":format!("response.{mode}"),"response":{"id":"resp_test","error":{"code":"server_error","message":"synthetic-private-error"},"usage":{"input_tokens":7,"output_tokens":2}}});
                    let _ = socket.send(Message::Text(event.to_string().into())).await;
                }
                while let Some(Ok(message)) = socket.next().await {
                    if matches!(message, Message::Close(_)) { break; }
                }
                closed.notify_one();
            }) }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = listener.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });
        let database_path = test_database_path();
        let db = Db::open(&database_path).await.unwrap();
        let seed = seed_relay_route(
            &db,
            RelayRouteSeed {
                base_url: format!("http://{upstream_address}"),
                provider: "openai-compatible",
                auth_mode: "bearer",
                provider_secret: "synthetic-provider-key".into(),
                wire_api: "openai-responses",
                public_model: "public-coding",
                upstream_model: "private-coding",
            },
        )
        .await;
        let mut state = test_state(db, database_path.clone());
        if mode == "timeout" {
            state.relay_stream_idle_timeout = Duration::from_millis(100);
        }
        let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });
        let mut request = format!("ws://{address}/openai/v1/responses")
            .into_client_request()
            .unwrap();
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
        );
        let (mut client, _) = connect_async(request).await.unwrap();
        let event = json!({"type":"response.create","model":"public-coding","input":"synthetic-private-input"}).to_string();
        client
            .send(tungstenite::Message::Text(event.clone().into()))
            .await
            .unwrap();
        let created = tokio::time::timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(created.to_text().unwrap().contains("response.created"));
        match mode {
            "disconnect" => {
                client.close(None).await.unwrap();
            }
            "shutdown" => state.shutdown.cancel(),
            "failed" | "incomplete" => {
                let terminal = tokio::time::timeout(Duration::from_secs(3), client.next())
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert!(
                    terminal
                        .to_text()
                        .unwrap()
                        .contains(&format!("response.{mode}"))
                );
                client.close(None).await.unwrap();
            }
            "overlap" => {
                client
                    .send(tungstenite::Message::Text(event.into()))
                    .await
                    .unwrap();
            }
            _ => {}
        }
        tokio::time::timeout(Duration::from_secs(3), closed.notified())
            .await
            .expect("upstream socket released");
        let logs = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let logs = state.db.list_request_logs(10).await.unwrap();
                if !logs.is_empty() {
                    break logs;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(logs.len(), 1, "{mode}");
        let expected = match mode {
            "disconnect" | "shutdown" => 499,
            "overlap" => 400,
            _ => 502,
        };
        assert_eq!(logs[0].status_code, expected, "{mode}");
        assert_eq!(
            logs[0].input_tokens,
            if matches!(mode, "failed" | "incomplete") {
                7
            } else {
                0
            }
        );
        assert!(
            !serde_json::to_string(&logs)
                .unwrap()
                .contains("synthetic-private")
        );
        relay_task.abort();
        upstream_task.abort();
        drop(client);
        drop(state);
        remove_test_database(&database_path);
    }
}

#[tokio::test]
async fn websocket_rate_limit_does_not_close_reusable_client_connection() {
    let connections = Arc::new(Mutex::new(0usize));
    let connection_counter = connections.clone();
    let upstream = Router::new().route(
        "/v1/responses",
        get(move |ws: WebSocketUpgrade| {
            let connection_counter = connection_counter.clone();
            async move {
                let connection_number = {
                    let mut connections = connection_counter.lock().await;
                    let number = *connections;
                    *connections += 1;
                    number
                };
                ws.on_upgrade(move |mut socket| async move {
                    let first_connection = connection_number == 0;
                    while let Some(Ok(Message::Text(_))) = socket.next().await {
                        if first_connection {
                            socket
                                .send(Message::Text(
                                    json!({
                                        "type": "response.failed",
                                        "response": {
                                            "id": "resp_limited",
                                            "error": {
                                                "code": "rate_limit_exceeded",
                                                "message": "synthetic rate limit"
                                            }
                                        }
                                    })
                                    .to_string()
                                    .into(),
                                ))
                                .await
                                .unwrap();
                            break;
                        }
                        socket
                            .send(Message::Text(
                                json!({
                                    "type": "response.created",
                                    "response": {"id": "resp_ok"}
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                        socket
                            .send(Message::Text(
                                json!({
                                    "type": "response.completed",
                                    "response": {"id": "resp_ok"}
                                })
                                .to_string()
                                .into(),
                            ))
                            .await
                            .unwrap();
                    }
                })
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_address = listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });

    let database_path = test_database_path();
    let db = Db::open(&database_path).await.unwrap();
    let seed = seed_relay_route(
        &db,
        RelayRouteSeed {
            base_url: format!("http://{upstream_address}"),
            provider: "openai-compatible",
            auth_mode: "bearer",
            provider_secret: "synthetic-provider-key".into(),
            wire_api: "openai-responses",
            public_model: "public-coding",
            upstream_model: "private-coding",
        },
    )
    .await;
    let state = test_state(db, database_path.clone());
    let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });

    let mut request = format!("ws://{address}/openai/v1/responses")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
    );
    let (mut client, _) = connect_async(request).await.unwrap();
    client
        .send(tungstenite::Message::Text(
            json!({"type":"response.create","model":"public-coding","input":"limited"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(3), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(first.to_text().unwrap().contains("rate_limit_exceeded"));

    client
        .send(tungstenite::Message::Text(
            json!({"type":"response.create","model":"public-coding","input":"retry"})
                .to_string()
                .into(),
        ))
        .await
        .expect("rate limit must not close the reusable client connection");
    let second = tokio::time::timeout(Duration::from_secs(3), async {
        let mut events = Vec::new();
        while let Some(Ok(message)) = client.next().await {
            if let tungstenite::Message::Text(text) = message {
                events.push(text.to_string());
                if events
                    .iter()
                    .any(|event| event.contains("response.completed"))
                {
                    break;
                }
            }
        }
        events
    })
    .await
    .unwrap();
    assert!(
        second
            .iter()
            .any(|event| event.contains("response.completed"))
    );
    let logs = state.db.list_request_logs(10).await.unwrap();
    assert_eq!(logs.len(), 2);
    assert!(logs.iter().any(|log| log.status_code == 429));
    assert!(logs.iter().any(|log| log.status_code == 200));
    let (_, _, outcomes, _) = state.relay_metrics.snapshot();
    assert!(outcomes.iter().any(|metric| {
        metric.transport == "websocket"
            && metric.status_code == 429
            && metric.outcome == "rate_limited"
            && metric.count == 1
    }));
    assert!(outcomes.iter().any(|metric| {
        metric.transport == "websocket"
            && metric.status_code == 200
            && metric.outcome == "success"
            && metric.count == 1
    }));

    relay_task.abort();
    upstream_task.abort();
    drop(client);
    drop(state);
    remove_test_database(&database_path);
}

#[tokio::test]
async fn websocket_binds_account_and_preserves_tool_and_steering_continuations() {
    for auth_mode in ["bearer", "codex-oauth", "codex-device-oauth"] {
        let captures = Arc::new(Mutex::new(Vec::<Value>::new()));
        let handshakes = Arc::new(Mutex::new(Vec::<HeaderMap>::new()));
        let capture = captures.clone();
        let handshake = handshakes.clone();
        let path = if auth_mode == "bearer" {
            "/v1/responses"
        } else {
            "/codex/responses"
        };
        let upstream = Router::new().route(path, get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
            let capture = capture.clone();
            let handshake = handshake.clone();
            async move {
                handshake.lock().await.push(headers);
                ws.on_upgrade(move |mut socket| async move {
                    let mut index = 0;
                    while let Some(Ok(Message::Text(text))) = socket.next().await {
                        capture.lock().await.push(serde_json::from_str(&text).unwrap());
                        index += 1;
                        let value = json!({"type":"response.completed","response":{"id":format!("resp_{index}"),"usage":{"input_tokens":13,"output_tokens":2,"input_tokens_details":{"cached_tokens":3}}}});
                        socket.send(Message::Text(value.to_string().into())).await.unwrap();
                    }
                })
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_address = listener.local_addr().unwrap();
        let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });
        let database_path = test_database_path();
        let db = Db::open(&database_path).await.unwrap();
        let secret = if auth_mode == "bearer" {
            "synthetic-provider-key".to_owned()
        } else if auth_mode == "codex-device-oauth" {
            json!({"type":"token-toxication-codex-device-oauth-v1","refresh":"synthetic-refresh","access":"synthetic-provider-key","expiresAt":Utc::now().timestamp()+3_600,"accountId":"synthetic-account"}).to_string()
        } else {
            json!({"type":"token-toxication-codex-oauth-v1","refresh":"synthetic-refresh","access":"synthetic-provider-key","expires":Utc::now().timestamp_millis()+3_600_000,"accountId":"synthetic-account"}).to_string()
        };
        let seed = seed_relay_route(
            &db,
            RelayRouteSeed {
                base_url: format!("http://{upstream_address}"),
                provider: "openai-compatible",
                auth_mode,
                provider_secret: secret,
                wire_api: "openai-responses",
                public_model: "public-coding",
                upstream_model: "private-coding",
            },
        )
        .await;
        let state = test_state(db, database_path.clone());
        let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });
        let url = format!("ws://{address}/openai/v1/responses");
        assert!(
            matches!(connect_async(&url).await, Err(tungstenite::Error::Http(response)) if response.status() == StatusCode::UNAUTHORIZED)
        );
        let mut request = url.as_str().into_client_request().unwrap();
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
        );
        request.headers_mut().insert(
            "chatgpt-account-id",
            HeaderValue::from_static("untrusted-account"),
        );
        request.headers_mut().insert(
            "x-openai-internal-untrusted",
            HeaderValue::from_static("do-not-forward"),
        );
        request
            .headers_mut()
            .insert("session-id", HeaderValue::from_static("stable-session"));
        if auth_mode == "codex-device-oauth" {
            request.headers_mut().insert(
                "x-codex-beta-features",
                HeaderValue::from_static("remote_compaction_v2"),
            );
            request.headers_mut().insert(
                "x-codex-turn-state",
                HeaderValue::from_static("synthetic-turn-state-in"),
            );
        }
        let (mut client, _) = connect_async(request).await.unwrap();
        let base = json!({"type":"response.create","model":"public-coding","input":[{"type":"additional_tools","role":"developer","tools":[]}],"client_metadata":{"session_id":"metadata-session","thread_id":"metadata-thread","x-codex-turn-state":"metadata-turn-state","ws_request_header_x_openai_internal_codex_responses_lite":"true","ws_request_header_authorization":"synthetic-private-identity"},"max_output_tokens":100});
        client
            .send(tungstenite::Message::Text(base.to_string().into()))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(first.to_text().unwrap().contains("resp_1"));
        let mut next = base.clone();
        next["previous_response_id"] = json!("resp_1");
        next["input"] = json!([
            {"type":"function_call_output","call_id":"call_pending","output":"synthetic-private-output"},
            {"role":"user","content":[{"type":"input_text","text":"synthetic-private-steering"}]}
        ]);
        client
            .send(tungstenite::Message::Text(next.to_string().into()))
            .await
            .unwrap();
        let second = tokio::time::timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(second.to_text().unwrap().contains("resp_2"));

        let mut reconnect_request = url.as_str().into_client_request().unwrap();
        reconnect_request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
        );
        reconnect_request
            .headers_mut()
            .insert("session-id", HeaderValue::from_static("stable-session"));
        let (mut reconnected, _) = connect_async(reconnect_request).await.unwrap();
        let mut reconnected_event = base.clone();
        reconnected_event["previous_response_id"] = json!("resp_2");
        reconnected
            .send(tungstenite::Message::Text(
                reconnected_event.to_string().into(),
            ))
            .await
            .unwrap();
        let reconnected_response = tokio::time::timeout(Duration::from_secs(3), reconnected.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            reconnected_response
                .to_text()
                .unwrap()
                .contains("response.completed")
        );
        reconnected.close(None).await.unwrap();

        next["previous_response_id"] = json!("another-connection-response");
        client
            .send(tungstenite::Message::Text(next.to_string().into()))
            .await
            .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let error: Value = serde_json::from_str(error.to_text().unwrap()).unwrap();
        assert_eq!(error["status"], 400);
        assert_eq!(error["error"]["code"], "previous_response_not_found");
        let captures = captures.lock().await;
        assert_eq!(captures.len(), 3);
        assert_eq!(captures[0]["model"], "private-coding");
        assert_eq!(
            captures[0].get("max_output_tokens").is_some(),
            auth_mode == "bearer"
        );
        assert!(
            captures[0]["client_metadata"]
                .get("ws_request_header_authorization")
                .is_none()
        );
        assert_eq!(captures[1]["input"][0]["call_id"], "call_pending");
        assert_eq!(
            captures[1]["input"][1]["content"][0]["text"],
            "synthetic-private-steering"
        );
        assert_eq!(captures[2]["previous_response_id"], "resp_2");
        let handshakes = handshakes.lock().await;
        assert_eq!(handshakes.len(), 2);
        assert_eq!(
            handshakes[0][header::AUTHORIZATION],
            "Bearer synthetic-provider-key"
        );
        assert_eq!(handshakes[0]["openai-model"], "private-coding");
        assert!(!handshakes[0].contains_key("x-openai-internal-untrusted"));
        assert_eq!(
            handshakes[0]
                .get("chatgpt-account-id")
                .map(|v| v.to_str().unwrap()),
            (auth_mode != "bearer").then_some("synthetic-account")
        );
        assert_eq!(
            handshakes[0].get("originator").map(|v| v.to_str().unwrap()),
            (auth_mode != "bearer").then_some("opencode")
        );
        if auth_mode == "codex-device-oauth" {
            assert_eq!(handshakes[0]["session-id"], "stable-session");
            assert_eq!(handshakes[0]["thread-id"], "metadata-thread");
            assert_eq!(handshakes[0]["x-client-request-id"], "metadata-thread");
            assert_eq!(
                handshakes[0]["x-codex-beta-features"],
                "remote_compaction_v2"
            );
            assert_eq!(
                handshakes[0]["x-codex-turn-state"],
                "synthetic-turn-state-in"
            );
        } else {
            for name in [
                "session-id",
                "thread-id",
                "x-client-request-id",
                "x-codex-beta-features",
                "x-codex-turn-state",
            ] {
                assert!(
                    !handshakes[0].contains_key(name),
                    "unexpected {name} header"
                );
            }
        }
        let logs = state.db.list_request_logs(10).await.unwrap();
        assert_eq!(logs.len(), 3);
        for log in &logs {
            assert_eq!(
                (log.input_tokens, log.output_tokens, log.cached_input_tokens),
                (13, 2, 3)
            );
        }
        let (_, _, request_outcomes, _) = state.relay_metrics.snapshot();
        assert_eq!(
            request_outcomes,
            vec![RequestOutcomeMetric {
                transport: "websocket".into(),
                status_code: 200,
                outcome: "success".into(),
                retry_count: 0,
                count: 3,
            }]
        );
        assert!(
            !serde_json::to_string(&logs)
                .unwrap()
                .contains("synthetic-private")
        );
        relay_task.abort();
        upstream_task.abort();
        drop(client);
        drop(state);
        remove_test_database(&database_path);
    }
}

#[tokio::test]
async fn websocket_queued_response_keeps_upstream_alive_and_respects_limit() {
    // The upstream answers each response.create, and pings the relay after the
    // first response so the relay must answer while the second one is queued.
    let (pong_tx, mut pong_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (second_tx, mut second_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    let upstream = Router::new().route(
        "/v1/responses",
        get(move |ws: WebSocketUpgrade| {
            let pong_tx = pong_tx.clone();
            let second_tx = second_tx.clone();
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    let mut responses = 0;
                    while let Some(Ok(message)) = socket.next().await {
                        match message {
                            Message::Text(_) => {
                                responses += 1;
                                if responses == 2 {
                                    second_tx.send(()).ok();
                                }
                                let id = format!("resp_{responses}");
                                let done = json!({"type":"response.completed","response":{"id":id,"usage":{"input_tokens":1,"output_tokens":1}}});
                                socket.send(Message::Text(done.to_string().into())).await.unwrap();
                                if responses == 1 {
                                    socket.send(Message::Ping(Bytes::from_static(b"keepalive"))).await.unwrap();
                                }
                            }
                            Message::Pong(data) if data.as_ref() == b"keepalive" => {
                                pong_tx.send(()).ok();
                            }
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                })
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_address = listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });
    let database_path = test_database_path();
    let db = Db::open(&database_path).await.unwrap();
    let seed = seed_relay_route(
        &db,
        RelayRouteSeed {
            base_url: format!("http://{upstream_address}"),
            provider: "openai-compatible",
            auth_mode: "bearer",
            provider_secret: "synthetic-provider-key".into(),
            wire_api: "openai-responses",
            public_model: "gpt-6.2-astra",
            upstream_model: "gpt-6.2-astra",
        },
    )
    .await;
    db.update_provider_account(
        &seed.account_id,
        crate::models::UpdateProviderAccountRequest {
            name: None,
            provider: None,
            base_url: None,
            auth_mode: None,
            wire_api: None,
            api_key: None,
            is_active: None,
            max_running_requests: Some(1),
            allow_credits: None,
        },
    )
    .await
    .unwrap();
    let state = test_state(db, database_path.clone());
    let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });
    let mut request = format!("ws://{address}/openai/v1/responses")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
    );
    let (mut client, _) = connect_async(request).await.unwrap();
    let first = json!({"type":"response.create","model":"gpt-6.2-astra","input":"synthetic-first"});
    client
        .send(tungstenite::Message::Text(first.to_string().into()))
        .await
        .unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(3), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(completed.to_text().unwrap().contains("response.completed"));

    // Saturate the account from outside so the next response must queue.
    let held = state
        .account_concurrency
        .try_acquire(&seed.account_id, 1)
        .expect("slot is free after the first response");
    let second = json!({"type":"response.create","model":"gpt-6.2-astra","input":"synthetic-second","previous_response_id":"resp_1"});
    client
        .send(tungstenite::Message::Text(second.to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while state.account_concurrency.load(&seed.account_id).queued == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("second response queues");
    tokio::time::timeout(Duration::from_secs(3), pong_rx.recv())
        .await
        .expect("relay answers upstream ping while queued");
    assert!(
        second_rx.try_recv().is_err(),
        "queued response must not be sent"
    );

    let stale_interrupt = json!({
        "type":"response.interrupt", "response_id":"resp_1", "mode":"discard_partial_items",
    });
    client
        .send(tungstenite::Message::Text(
            stale_interrupt.to_string().into(),
        ))
        .await
        .unwrap();
    let rejection = tokio::time::timeout(Duration::from_secs(3), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let rejection: Value = serde_json::from_str(rejection.to_text().unwrap()).unwrap();
    assert_eq!(rejection["type"], "response.interrupt.failed");
    assert_eq!(rejection["response_id"], "resp_1");
    assert_eq!(state.account_concurrency.load(&seed.account_id).queued, 1);

    drop(held);
    tokio::time::timeout(Duration::from_secs(3), second_rx.recv())
        .await
        .expect("second response reaches upstream after release");
    let completed = tokio::time::timeout(Duration::from_secs(3), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(completed.to_text().unwrap().contains("resp_2"));

    let logs = state.db.list_request_logs(10).await.unwrap();
    assert_eq!(logs.len(), 2);
    assert!(logs.iter().any(|log| log.queue_wait_ms > 0));

    relay_task.abort();
    upstream_task.abort();
    drop(client);
    remove_test_database(&database_path);
}

#[tokio::test]
async fn codex_overload_reconnects_with_bounded_random_delay() {
    for recover in [true, false] {
        let captures = Arc::new(Mutex::new(Vec::<(std::time::Instant, Value)>::new()));
        let capture = captures.clone();
        let upstream = Router::new().route("/codex/responses", get(move |ws: WebSocketUpgrade| {
            let capture = capture.clone();
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    if let Some(Ok(Message::Text(text))) = socket.next().await {
                        let mut requests = capture.lock().await;
                        requests.push((std::time::Instant::now(), serde_json::from_str(&text).unwrap()));
                        let mut event = if recover && requests.len() == 6 {
                            json!({"type":"response.completed","response":{"id":"resp_ok"}})
                        } else {
                            json!({"type":"error","status":502,"error":{"code":"server_is_overloaded"}})
                        };
                        if requests.len() == 1 {
                            event["service_tier"] = json!("priority");
                        }
                        drop(requests);
                        socket.send(Message::Text(event.to_string().into())).await.unwrap();
                        while let Some(Ok(message)) = socket.next().await {
                            if matches!(message, Message::Close(_)) { break; }
                        }
                    }
                })
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });
        let database_path = test_database_path();
        let db = Db::open(&database_path).await.unwrap();
        let seed = seed_relay_route(&db, RelayRouteSeed {
            base_url,
            provider: "codex-subscription",
            auth_mode: "codex-oauth",
            provider_secret: json!({"type":"token-toxication-codex-oauth-v1","refresh":"synthetic-refresh","access":"synthetic-access","expires":Utc::now().timestamp_millis()+3_600_000}).to_string(),
            wire_api: "openai-responses",
            public_model: "public-coding",
            upstream_model: "mock",
        }).await;
        let state = test_state(db, database_path.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut request = format!(
            "ws://{}/openai/v1/responses",
            listener.local_addr().unwrap()
        )
        .into_client_request()
        .unwrap();
        request.headers_mut().insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
        );
        let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
        let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });
        let (mut client, _) = connect_async(request).await.unwrap();
        client
            .send(tungstenite::Message::Text(
                json!({"type":"response.create","model":"public-coding","input":"synthetic"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(180), async {
            loop {
                if let Some(Ok(tungstenite::Message::Text(text))) = client.next().await {
                    break serde_json::from_str::<Value>(&text).unwrap();
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(
            event["type"],
            if recover {
                "response.completed"
            } else {
                "error"
            }
        );
        let requests = captures.lock().await;
        assert_eq!(requests.len(), if recover { 6 } else { 11 });
        for (retry, pair) in requests.windows(2).enumerate() {
            assert_eq!(pair[0].1, pair[1].1);
            let delay = pair[1].0.duration_since(pair[0].0);
            let base = match retry {
                0 => 2,
                1 => 4,
                2 => 8,
                _ => 10,
            };
            assert!(
                delay >= Duration::from_secs(base) && delay < Duration::from_secs(base * 2 + 1),
                "{delay:?}"
            );
        }
        let logs = state.db.list_request_logs(20).await.unwrap();
        assert_eq!(logs.len(), if recover { 6 } else { 11 });
        assert_eq!(logs[0].status_code, if recover { 200 } else { 502 });
        for log in &logs {
            assert_eq!(
                log.request_summary.as_ref().unwrap().upstream_service_tier,
                (log.attempt_index == 0)
                    .then_some(crate::service_tier::ReportedServiceTier::Priority),
                "a retry must not inherit an earlier attempt's reported tier"
            );
        }
        assert_eq!(logs[0].overload_retry_count, if recover { 5 } else { 10 });
        assert!(logs[0].overload_retry_started);
        assert_eq!(logs[0].overload_retry_exhausted, !recover);
        let history = state
            .db
            .analytics
            .history(Default::default())
            .await
            .unwrap();
        assert_eq!(
            history.summary.overload_retries,
            if recover { 5 } else { 10 }
        );
        assert_eq!(
            state.relay_metrics.overload_retries(),
            if recover { 5 } else { 10 }
        );
        let route = state
            .db
            .get_provider_model_route(&seed.route_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(route.cooldown_until.is_some(), !recover);
        drop(requests);
        relay_task.abort();
        upstream_task.abort();
        remove_test_database(&database_path);
    }
}

/// The Codex catalog advertises `-fast` variants, and a client may select one
/// over the WebSocket transport. Route selection resolves the alias to its base
/// model, so the upstream never sees a suffix it does not serve.
#[tokio::test]
async fn websocket_resolves_fast_model_aliases_to_their_base_route() {
    let captures = Arc::new(Mutex::new(Vec::<Value>::new()));
    let capture = captures.clone();
    let upstream = Router::new().route(
        "/codex/responses",
        get(move |ws: WebSocketUpgrade| {
            let capture = capture.clone();
            async move {
                ws.on_upgrade(move |mut socket| async move {
                    while let Some(Ok(Message::Text(text))) = socket.next().await {
                        capture.lock().await.push(serde_json::from_str(&text).unwrap());
                        let value = json!({"type":"response.completed","response":{"id":"resp_1","usage":{"input_tokens":3,"output_tokens":1}}});
                        socket.send(Message::Text(value.to_string().into())).await.unwrap();
                    }
                })
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_address = listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });

    let database_path = test_database_path();
    let db = Db::open(&database_path).await.unwrap();
    let seed = seed_relay_route(
        &db,
        RelayRouteSeed {
            base_url: format!("http://{upstream_address}"),
            provider: "openai-compatible",
            auth_mode: "codex-oauth",
            provider_secret: json!({"type":"token-toxication-codex-oauth-v1","refresh":"synthetic-refresh","access":"synthetic-provider-key","expires":Utc::now().timestamp_millis()+3_600_000,"accountId":"synthetic-account"}).to_string(),
            wire_api: "openai-responses",
            public_model: "gpt-6.1-sol",
            upstream_model: "gpt-6.1-sol",
        },
    )
    .await;
    let state = test_state(db, database_path.clone());
    let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });

    let url = format!("ws://{address}/openai/v1/responses");
    let mut request = url.as_str().into_client_request().unwrap();
    request.headers_mut().insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", seed.relay_secret)).unwrap(),
    );
    let (mut client, _) = connect_async(request).await.unwrap();
    client
        .send(tungstenite::Message::Text(
            json!({"type":"response.create","model":"gpt-6.1-sol-fast","input":"synthetic"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();

    let first = tokio::time::timeout(Duration::from_secs(3), client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(first.to_text().unwrap().contains("resp_1"));

    let captured = captures.lock().await;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0]["model"], "gpt-6.1-sol");

    drop(captured);
    client.close(None).await.unwrap();
    upstream_task.abort();
    relay_task.abort();
    let _ = relay_task.await;
    remove_test_database(&database_path);
}

#[tokio::test]
async fn websocket_rebinds_gpt_6_models_and_scopes_interrupts_to_the_target_response() {
    const FIRST_MODEL: &str = "gpt-6.1-sol";
    const SECOND_MODEL: &str = "gpt-6.2-astra";

    let handshakes = Arc::new(Mutex::new(Vec::new()));
    let reject_next_upgrade = Arc::new(AtomicBool::new(false));
    let upstream = Router::new().route(
        "/v1/responses",
        get({
            let handshakes = handshakes.clone();
            let reject_next_upgrade = reject_next_upgrade.clone();
            move |headers: HeaderMap, upgrade: WebSocketUpgrade| {
                let handshakes = handshakes.clone();
                let reject_next_upgrade = reject_next_upgrade.clone();
                async move {
                    let model = headers["openai-model"].to_str().unwrap().to_owned();
                    handshakes.lock().await.push(model.clone());
                    if model == SECOND_MODEL && reject_next_upgrade.swap(false, Ordering::SeqCst) {
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            [(header::RETRY_AFTER, "13")],
                            "synthetic-private-upgrade-error",
                        )
                            .into_response();
                    }
                    upgrade.on_upgrade(move |mut upstream| async move {
                        let mut response_number = 0;
                        while let Some(Ok(Message::Text(text))) = upstream.next().await {
                            let request: Value = serde_json::from_str(&text).unwrap();
                            assert_eq!(request["type"], "response.create");
                            assert_eq!(request["model"], model);
                            response_number += 1;
                            let id = format!("resp_{model}_{response_number}");
                            let created = json!({"type":"response.created","response":{"id":id}});
                            upstream
                                .send(Message::Text(created.to_string().into()))
                                .await
                                .unwrap();

                            let terminal = if model == SECOND_MODEL && response_number == 1 {
                                let interrupt = upstream.next().await.unwrap().unwrap();
                                let interrupt: Value =
                                    serde_json::from_str(interrupt.to_text().unwrap()).unwrap();
                                assert_eq!(
                                    interrupt,
                                    json!({
                                        "type":"response.interrupt",
                                        "response_id":id,
                                        "mode":"discard_partial_items",
                                    })
                                );
                                let accepted =
                                    json!({"type":"response.interrupt.accepted","response_id":id});
                                upstream
                                    .send(Message::Text(accepted.to_string().into()))
                                    .await
                                    .unwrap();
                                json!({
                                    "type":"response.incomplete",
                                    "response":{
                                        "id":id,
                                        "incomplete_details":{"reason":"interrupted"},
                                        "usage":{"input_tokens":7,"output_tokens":3}
                                    },
                                })
                            } else {
                                json!({"type":"response.completed","response":{"id":id}})
                            };
                            upstream
                                .send(Message::Text(terminal.to_string().into()))
                                .await
                                .unwrap();
                        }
                    }).into_response()
                }
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_address = listener.local_addr().unwrap();
    let upstream_task = tokio::spawn(async move { axum::serve(listener, upstream).await });

    let database_path = test_database_path();
    let db = Db::open(&database_path).await.unwrap();
    let seed = seed_relay_route(
        &db,
        RelayRouteSeed {
            base_url: format!("http://{upstream_address}"),
            provider: "openai-compatible",
            auth_mode: "bearer",
            provider_secret: "synthetic-provider-key".into(),
            wire_api: "openai-responses",
            public_model: FIRST_MODEL,
            upstream_model: FIRST_MODEL,
        },
    )
    .await;
    db.create_model_catalog_entry(CreateModelCatalogEntryRequest {
        id: SECOND_MODEL.into(),
        display_name: String::new(),
        family: "test".into(),
        enabled: true,
        declared: Default::default(),
    })
    .await
    .unwrap();
    let second_route = db
        .create_provider_model_route(CreateProviderModelRouteRequest {
            public_model_id: SECOND_MODEL.into(),
            provider_account_id: seed.account_id.clone(),
            upstream_model_id: SECOND_MODEL.into(),
            wire_api: "openai-responses".into(),
            role: "primary".into(),
            enabled: true,
            weight: 100,
            strip_params: Vec::new(),
        })
        .await
        .unwrap();
    let state = test_state(db, database_path.clone());
    let relay = crate::app(state.clone(), PathBuf::from("nonexistent-static-test-dir"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let relay_task = tokio::spawn(async move { axum::serve(listener, relay).await });

    let mut request = format!("ws://{address}/openai/v1/responses")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .extend(relay_headers(&seed.relay_secret));
    let (mut client, _) = connect_async(request).await.unwrap();
    type Client = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;
    async fn send(client: &mut Client, value: Value) {
        client
            .send(tungstenite::Message::Text(value.to_string().into()))
            .await
            .unwrap();
    }
    async fn receive(client: &mut Client, kind: &str) -> Value {
        let message = tokio::time::timeout(Duration::from_secs(3), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        assert_eq!(value["type"], kind, "{value}");
        value
    }

    send(
        &mut client,
        json!({"type":"response.create","model":FIRST_MODEL,"input":[]}),
    )
    .await;
    receive(&mut client, "response.created").await;
    let first = receive(&mut client, "response.completed").await;
    let switch = json!({"type":"response.create","model":SECOND_MODEL,"input":[]});
    let resume = |id: &Value| {
        json!({
            "type":"response.create","model":FIRST_MODEL,"input":[],"previous_response_id":id,
        })
    };

    state
        .db
        .record_provider_limit(
            &seed.account_id,
            Some(SECOND_MODEL),
            "rate_limited",
            "synthetic-limit",
            None,
        )
        .await
        .unwrap();
    send(&mut client, switch.clone()).await;
    assert_eq!(receive(&mut client, "error").await["status"], 429);
    send(&mut client, resume(&first["response"]["id"])).await;
    receive(&mut client, "response.created").await;
    let after_selection_limit = receive(&mut client, "response.completed").await;
    assert_eq!(*handshakes.lock().await, [FIRST_MODEL]);

    state
        .db
        .clear_provider_limits(&seed.account_id)
        .await
        .unwrap();
    reject_next_upgrade.store(true, Ordering::SeqCst);
    send(&mut client, switch.clone()).await;
    let limited = receive(&mut client, "error").await;
    assert_eq!(limited["status"], 429);
    assert_eq!(limited["headers"]["retry-after"], "13");
    assert!(!limited.to_string().contains("synthetic-private"));
    send(
        &mut client,
        resume(&after_selection_limit["response"]["id"]),
    )
    .await;
    receive(&mut client, "response.created").await;
    receive(&mut client, "response.completed").await;
    assert_eq!(*handshakes.lock().await, [FIRST_MODEL, SECOND_MODEL]);

    state
        .db
        .clear_provider_limits(&seed.account_id)
        .await
        .unwrap();
    state
        .db
        .mark_route_success(&second_route.id, 200)
        .await
        .unwrap();
    send(&mut client, switch).await;
    let second = receive(&mut client, "response.created").await;
    let second_id = &second["response"]["id"];
    let interrupt = |id: &Value| json!({"type":"response.interrupt", "response_id":id, "mode":"discard_partial_items"});

    let old_id = &first["response"]["id"];
    send(&mut client, interrupt(old_id)).await;
    assert_eq!(
        receive(&mut client, "response.interrupt.failed").await["response_id"],
        *old_id
    );
    send(&mut client, interrupt(second_id)).await;
    assert_eq!(
        receive(&mut client, "response.interrupt.accepted").await["response_id"],
        *second_id
    );
    receive(&mut client, "response.incomplete").await;

    send(&mut client, interrupt(second_id)).await;
    assert_eq!(
        receive(&mut client, "response.interrupt.failed").await["response_id"],
        *second_id
    );
    send(&mut client, json!({"type":"response.create","model":SECOND_MODEL,"input":[],"previous_response_id":second_id})).await;
    receive(&mut client, "response.created").await;
    let continued = receive(&mut client, "response.completed").await;

    send(&mut client, json!({"type":"response.create","model":FIRST_MODEL,"input":[],"previous_response_id":continued["response"]["id"]})).await;
    let rejected = receive(&mut client, "error").await;
    assert_eq!(rejected["status"], 400);
    assert_eq!(rejected["error"]["code"], "previous_response_not_found");
    assert_eq!(
        *handshakes.lock().await,
        [FIRST_MODEL, SECOND_MODEL, SECOND_MODEL]
    );

    let logs = state.db.list_request_logs(10).await.unwrap();
    assert_eq!(logs.len(), 6);
    let mut rejected_upgrades = logs.iter().filter(|log| log.status_code == 429);
    let rejected_upgrade = rejected_upgrades
        .next()
        .expect("record handshake rejection");
    assert_eq!(rejected_upgrade.model.as_deref(), Some(SECOND_MODEL));
    assert_eq!(rejected_upgrade.retry_after_ms, Some(13_000));
    assert!(rejected_upgrades.next().is_none());
    assert_eq!(logs.iter().filter(|log| log.status_code == 200).count(), 5);
    assert!(
        logs.iter()
            .any(|log| log.input_tokens == 7 && log.output_tokens == 3)
    );

    relay_task.abort();
    upstream_task.abort();
    drop(client);
    drop(state);
    remove_test_database(&database_path);
}
