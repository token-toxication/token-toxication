//! Manual relay diagnostics. Only issue anonymous HEAD requests to known origins.
//! Never follow redirects, dispatch model requests, or update routing health.
use std::{collections::BTreeSet, time::Duration};

use aioduct::{RedirectPolicy, TokioClient};
use axum::{Json, extract::State};
use futures_util::{StreamExt, stream};
use tokio::time::{Instant, timeout};
use url::Url;

use crate::{
    AppState,
    error::AppError,
    models::{ConnectivityCheck, ConnectivityOutcome, ConnectivityResponse},
};

const REFERENCES: [&str; 2] = ["https://www.cloudflare.com", "https://www.google.com"];
const DEFAULTS: [&str; 2] = ["https://api.openai.com", "https://chatgpt.com"];

fn provider_origins<'a>(urls: impl Iterator<Item = &'a str>) -> BTreeSet<String> {
    DEFAULTS
        .into_iter()
        .chain(urls)
        .filter_map(|value| Url::parse(value).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .map(|url| url.origin().ascii_serialization())
        .filter(|origin| !REFERENCES.contains(&origin.as_str()))
        .collect()
}

pub(super) async fn check(
    State(state): State<AppState>,
) -> Result<Json<ConnectivityResponse>, AppError> {
    let accounts = state.db.list_provider_accounts().await?;
    let origins = provider_origins(
        accounts
            .iter()
            .filter(|a| a.is_active)
            .map(|a| a.base_url.as_str()),
    );
    let budget = state
        .config
        .upstream_connect_timeout()
        .min(Duration::from_secs(5));
    // Use fresh connections and the relay's TLS roots so cached sockets cannot mask an outage.
    let client = TokioClient::builder()
        .tls(aioduct::tls::RustlsConnector::with_webpki_roots())
        .redirect_policy(RedirectPolicy::none())
        .connect_timeout(budget)
        .build()?;
    let mut results = stream::iter(REFERENCES.map(String::from).into_iter().chain(origins))
        .map(|origin| probe(&client, origin, budget))
        .buffered(8)
        .collect::<Vec<_>>()
        .await;
    let providers = results.split_off(REFERENCES.len());
    Ok(Json(ConnectivityResponse {
        references: results,
        providers,
    }))
}

async fn probe(client: &TokioClient, origin: String, budget: Duration) -> ConnectivityCheck {
    let start = Instant::now();
    let send = async {
        client
            .head(&origin)?
            .send()
            .await
            .map_err(aioduct::SendError::into_error)
    };
    let (outcome, status) = match timeout(budget, send).await {
        Ok(Ok(response)) => (
            ConnectivityOutcome::Responded,
            Some(response.status().as_u16()),
        ),
        Err(_) => (ConnectivityOutcome::Timeout, None),
        Ok(Err(error)) if error.is_timeout() => (ConnectivityOutcome::Timeout, None),
        Ok(Err(error)) if error.is_dns() => (ConnectivityOutcome::Dns, None),
        Ok(Err(aioduct::Error::Tls(_))) => (ConnectivityOutcome::Tls, None),
        Ok(Err(_)) => (ConnectivityOutcome::ConnectionFailed, None),
    };
    ConnectivityCheck {
        origin,
        outcome,
        status,
        elapsed_ms: start.elapsed().as_millis() as u64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Router,
        http::{HeaderMap, StatusCode, header},
        routing::head,
    };
    use tokio::net::TcpListener;

    #[test]
    fn configured_origins_are_deduplicated_without_exposing_secrets() {
        let origins = provider_origins(
            [
                "https://user:pass@api.example.test:443/private?token=secret",
                "https://api.example.test/v1",
                "https://chatgpt.com/backend-api",
                "file:///tmp",
            ]
            .into_iter(),
        );
        assert_eq!(origins.len(), 3);
        assert!(origins.contains("https://api.example.test"));
        assert_eq!(provider_origins(std::iter::empty()).len(), 2);
    }

    #[tokio::test]
    async fn anonymous_checks_stop_at_redirects_and_preserve_http_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new()
            .route(
                "/",
                head(|headers: HeaderMap| async move {
                    assert!(!headers.contains_key(header::AUTHORIZATION));
                    (StatusCode::FOUND, [(header::LOCATION, "/restricted")])
                }),
            )
            .route("/restricted", head(|| async { StatusCode::UNAUTHORIZED }))
            .route(
                "/stall",
                head(|| async { std::future::pending::<()>().await }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = TokioClient::builder()
            .redirect_policy(RedirectPolicy::none())
            .build()
            .unwrap();
        let budget = Duration::from_secs(2);
        assert_eq!(
            probe(&client, origin.clone(), budget).await.status,
            Some(302)
        );
        let denied = probe(&client, format!("{origin}/restricted"), budget).await;
        assert_eq!(denied.status, Some(401));
        assert_eq!(denied.outcome, ConnectivityOutcome::Responded);
        assert_eq!(
            probe(
                &client,
                format!("{origin}/stall"),
                Duration::from_millis(100)
            )
            .await
            .outcome,
            ConnectivityOutcome::Timeout
        );
        server.abort();
    }
}
