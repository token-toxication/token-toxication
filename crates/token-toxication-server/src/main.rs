use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use chrono::Utc;
use clap::{Parser, Subcommand};
use token_toxication_server::{AppState, app, config::Config, db::Db, error::MainError, server};
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};
use utoipa::OpenApi as _;

#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    config: Config,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Generate the OpenAPI JSON document and exit.
    GenerateOpenapi {
        #[arg(short, long, default_value = "openapi/token-toxication.openapi.json")]
        output: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<(), MainError> {
    let cli = Cli::parse();

    if let Some(Command::GenerateOpenapi { output }) = cli.command {
        return generate_openapi(output);
    }

    run_server(cli.config).await
}

async fn run_server(config: Config) -> Result<(), MainError> {
    tracing_subscriber::registry()
        .with(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "token_toxication_server=info,tower_http=info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let https_config = config.https_config()?;
    config.warn_if_default_admin_password();
    let relay_stream_idle_timeout = config.relay_stream_idle_timeout();
    let relay_stream_max_duration = config.relay_stream_max_duration();
    let upstream_connect_timeout = config.upstream_connect_timeout();
    let upstream_connection_max_lifetime = config.upstream_connection_max_lifetime();
    let config = Arc::new(config);
    let db = Db::open(&config.database_path)
        .await
        .map_err(|source| MainError::OpenDatabase {
            path: config.database_path.clone(),
            source,
        })?;
    let http = build_http_client(
        "token-toxication/0.1",
        Duration::from_secs(300),
        relay_stream_idle_timeout,
        upstream_connect_timeout,
        upstream_connection_max_lifetime,
        false,
    )
    .map_err(|source| MainError::BuildHttpClient { source })?;
    let gemini_http = build_http_client(
        "token-toxication/0.1",
        Duration::from_secs(300),
        relay_stream_idle_timeout,
        upstream_connect_timeout,
        upstream_connection_max_lifetime,
        true,
    )
    .map_err(|source| MainError::BuildHttpClient { source })?;
    let shutdown = server::ShutdownSignal::new();
    let websocket_http = token_toxication_server::websocket_transport::build_client(
        relay_stream_idle_timeout,
        upstream_connect_timeout,
        upstream_connection_max_lifetime,
    )
    .map_err(|source| MainError::BuildHttpClient { source })?;

    // Prime the latest Codex client version before serving traffic so the first
    // catalog request does not pay a registry round trip.
    let codex_client_version = std::sync::Arc::new(
        token_toxication_server::codex_catalog::remote::ClientVersionCache::startup(),
    );
    codex_client_version.current(&http).await;

    let state = AppState {
        config: config.clone(),
        db,
        http,
        gemini_http,
        websocket_http,
        antigravity_oauth: Default::default(),
        codex_device_oauth: Default::default(),
        codex_catalog_cache: Default::default(),
        codex_client_version,
        relay_metrics: Default::default(),
        account_concurrency: Default::default(),
        relay_stream_idle_timeout,
        relay_stream_max_duration,
        shutdown: shutdown.clone(),
        started_at: Utc::now(),
    };

    let quota_monitor = token_toxication_server::quota_monitor::spawn(
        state.db.clone(),
        state.http.clone(),
        state.codex_device_oauth.clone(),
        shutdown.clone(),
    );
    let managed_catalog_monitor =
        token_toxication_server::routes::spawn_managed_catalog_monitor(state.clone());
    let capacity_monitor = token_toxication_server::quota_capacity::spawn(state.clone());
    let app = app(state, config.static_dir.clone());
    let result = server::serve(config, https_config, app, shutdown.clone()).await;
    capacity_monitor.abort();
    let _ = capacity_monitor.await;
    quota_monitor.abort();
    let _ = quota_monitor.await;
    managed_catalog_monitor.abort();
    let _ = managed_catalog_monitor.await;
    result?;
    Ok(())
}

fn build_http_client(
    user_agent: &str,
    timeout: Duration,
    read_timeout: Duration,
    connect_timeout: Duration,
    connection_max_lifetime: Duration,
    http1_only: bool,
) -> Result<aioduct::TokioClient, aioduct::Error> {
    let mut tls = aioduct::tls::RustlsConnector::with_webpki_roots();
    if http1_only {
        tls.config_mut().alpn_protocols = vec![b"http/1.1".to_vec()];
    }
    aioduct::TokioClient::builder()
        .tls(tls)
        .user_agent(user_agent)
        .timeout(timeout)
        .read_timeout(read_timeout)
        .connect_timeout(connect_timeout)
        .pool_max_lifetime(connection_max_lifetime)
        .build()
}

fn generate_openapi(output: PathBuf) -> Result<(), MainError> {
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).map_err(|source| MainError::CreateOpenApiOutputDir {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let spec = token_toxication_server::openapi::ApiDoc::openapi();
    let json = serde_json::to_string_pretty(&spec)
        .map_err(|source| MainError::SerializeOpenApi { source })?;
    fs::write(&output, json).map_err(|source| MainError::WriteOpenApi {
        path: output.clone(),
        source,
    })?;
    println!("wrote {}", output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    #[tokio::test]
    async fn pooled_upstream_connection_is_replaced_after_its_maximum_lifetime() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let server_accepted = Arc::clone(&accepted);
        let server = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                server_accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    loop {
                        let mut request = Vec::new();
                        loop {
                            let mut chunk = [0_u8; 1024];
                            let read = socket.read(&mut chunk).await.unwrap();
                            if read == 0 {
                                return;
                            }
                            request.extend_from_slice(&chunk[..read]);
                            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        socket
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: keep-alive\r\n\r\nok",
                            )
                            .await
                            .unwrap();
                    }
                });
            }
        });
        let client = build_http_client(
            "token-toxication-test",
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_secs(1),
            Duration::from_millis(100),
            true,
        )
        .unwrap();
        let url = format!("http://{addr}/");

        let response = client.get(&url).unwrap().send().await.unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"ok");
        tokio::time::sleep(Duration::from_millis(250)).await;
        let response = client.get(&url).unwrap().send().await.unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(response.bytes().await.unwrap().as_ref(), b"ok");

        assert_eq!(accepted.load(Ordering::SeqCst), 2);
        server.abort();
    }
}
