use std::convert::Infallible;
use std::fs::File;
use std::io::BufReader;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use axum::body::Body;
use axum::http::Request;
use axum::Router;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder as AutoBuilder;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{watch, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_rustls::TlsAcceptor;
use tower::Service;

use crate::config::{Config, ConfigStore};
use crate::gateway::{build_http_client, http, UpstreamConnector};
use crate::management;
use crate::plugins::PluginHost;
use crate::security::{SecurityPolicy, SecurityStore};
use crate::traffic::{Traffic, TrafficCollector, TrafficStore};

pub struct RunningGateway {
    pub addr: SocketAddr,
    pub socket_path: PathBuf,
    pub state: Arc<crate::gateway::AppState>,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<Result<()>>,
}

impl RunningGateway {
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.shutdown.send(true);
        match self.task.await {
            Ok(result) => result,
            Err(error) => Err(anyhow::anyhow!("gateway task failed: {error}")),
        }
    }

    /// Wait for either an external signal or the server task finishing. On a
    /// signal the gateway is shut down gracefully first.
    pub async fn wait_until<F>(self, signal: F) -> Result<()>
    where
        F: std::future::Future<Output = ()>,
    {
        let Self {
            addr: _,
            socket_path: _,
            state: _,
            shutdown,
            mut task,
        } = self;
        tokio::select! {
            _ = signal => {
                let _ = shutdown.send(true);
                match task.await {
                    Ok(result) => result,
                    Err(error) => Err(anyhow::anyhow!("gateway task failed: {error}")),
                }
            }
            result = &mut task => {
                match result {
                    Ok(result) => result,
                    Err(error) => Err(anyhow::anyhow!("gateway task failed: {error}")),
                }
            }
        }
    }
}

pub async fn start(config_path: PathBuf, config: Config) -> Result<RunningGateway> {
    config.validate()?;

    let database_path = config.database_path(&config_path);
    let store = if config.traffic.enabled {
        Some(Arc::new(
            TrafficStore::open(&database_path).await.with_context(|| {
                format!(
                    "failed to initialize traffic database {}",
                    database_path.display()
                )
            })?,
        ))
    } else {
        None
    };
    let traffic = Arc::new(Traffic::new(
        TrafficCollector::new(),
        store,
        config.traffic.retention_days,
    ));

    let config_store = ConfigStore::new(config_path.clone(), config.clone());
    let security = SecurityStore::new(SecurityPolicy::from_config(&config)?);
    let plugins = PluginHost::new(&config.plugins)?;
    let connector = UpstreamConnector::new(config_store.clone(), security.clone())?;
    let effective_max_idle_per_host = config.effective_max_idle_per_host();
    if config.connection_pool.max_idle_per_host == crate::config::AUTO_IDLE_PER_HOST {
        tracing::info!(
            max_idle_per_host = effective_max_idle_per_host,
            max_connections = config.proxy.max_connections,
            "connection pool idle limit is automatic"
        );
    } else {
        tracing::debug!(
            max_idle_per_host = effective_max_idle_per_host,
            "connection pool idle limit is fixed"
        );
    }
    let http_client = build_http_client(connector.clone(), &config);
    let tls_acceptor = build_server_tls(&config, &config_path)?;

    let state = Arc::new(crate::gateway::AppState {
        config_path: config_path.clone(),
        config: config_store,
        security,
        traffic: traffic.clone(),
        plugins,
        connector,
        http_client,
        started_at: Instant::now(),
        started_wall: chrono::Utc::now(),
        config_write_lock: tokio::sync::Mutex::new(()),
    });

    let listener = TcpListener::bind((config.server.host.as_str(), config.server.port))
        .await
        .with_context(|| {
            format!(
                "failed to bind gateway listener on {}:{}",
                config.server.host, config.server.port
            )
        })?;
    let addr = listener
        .local_addr()
        .context("failed to read listener address")?;

    let socket_path = config.socket_path(&config_path);
    let admin_listener = bind_management_socket(&socket_path).await?;

    let gateway_router = http::router(state.clone());
    let admin_router = management::router(state.clone());

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let flush_task = traffic.spawn_flush_task(
        Duration::from_secs(config.traffic.flush_interval_secs),
        shutdown_rx.clone(),
    );

    let mut tasks = JoinSet::new();
    {
        let shutdown = shutdown_rx.clone();
        let max_connections = config.proxy.max_connections;
        tasks.spawn(async move {
            run_gateway(
                listener,
                gateway_router,
                max_connections,
                tls_acceptor,
                shutdown,
            )
            .await
        });
    }
    {
        let shutdown = shutdown_rx.clone();
        tasks.spawn(async move {
            management::server::run(admin_listener, admin_router, shutdown).await
        });
    }

    let orchestrator_tx = shutdown_tx.clone();
    let orchestrator_traffic = traffic.clone();
    let orchestrator_socket = socket_path.clone();
    let mut orchestrator_shutdown = shutdown_rx.clone();
    let task = tokio::spawn(async move {
        let exit_reason = tokio::select! {
            _ = shutdown_requested(&mut orchestrator_shutdown) => "shutdown requested".to_string(),
            result = tasks.join_next() => {
                match result {
                    Some(Ok(Ok(()))) => "a server task stopped".to_string(),
                    Some(Ok(Err(error))) => format!("server task failed: {error}"),
                    Some(Err(error)) => format!("server task panicked: {error}"),
                    None => "all server tasks stopped".to_string(),
                }
            }
        };
        tracing::info!(reason = %exit_reason, "gateway shutting down");

        let _ = orchestrator_tx.send(true);
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "server task error during shutdown"),
                Err(error) => tracing::warn!(%error, "server task join error during shutdown"),
            }
        }
        let _ = flush_task.await;
        if let Err(error) = orchestrator_traffic.flush_now().await {
            tracing::error!(%error, "final traffic flush failed");
        }
        match tokio::fs::remove_file(&orchestrator_socket).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(%error, "failed to remove management socket"),
        }
        Ok(())
    });

    tracing::info!(
        addr = %addr,
        socket = %socket_path.display(),
        "universal proxy gateway started"
    );
    if config.connection_pool.max_upstream_hosts != 1024 {
        tracing::debug!(
            "connection_pool.max_upstream_hosts is accepted but not enforced by hyper-util"
        );
    }

    Ok(RunningGateway {
        addr,
        socket_path,
        state,
        shutdown: shutdown_tx,
        task,
    })
}

async fn bind_management_socket(path: &Path) -> Result<UnixListener> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| {
                    format!(
                        "failed to create management socket directory {} (run as a user with permission, or change management.socket)",
                        parent.display()
                    )
                })?;
        }
    }

    if path.exists() {
        match UnixStream::connect(path).await {
            Ok(_) => bail!(
                "management socket {} is already in use by another gateway",
                path.display()
            ),
            Err(_) => {
                tokio::fs::remove_file(path).await.with_context(|| {
                    format!(
                        "failed to remove stale management socket {}",
                        path.display()
                    )
                })?;
            }
        }
    }

    let listener = match UnixListener::bind(path) {
        Ok(listener) => listener,
        Err(error) => {
            let hint = if error.kind() == std::io::ErrorKind::InvalidInput {
                " (Unix socket paths are limited to roughly 100 bytes; move the data directory \
                 or set a shorter management.socket)"
            } else {
                ""
            };
            return Err(error).with_context(|| {
                format!("failed to bind management socket {}{hint}", path.display())
            });
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod management socket {}", path.display()))?;
    }
    Ok(listener)
}

async fn shutdown_requested(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.changed().await;
}

async fn run_gateway(
    listener: TcpListener,
    router: Router,
    max_connections: usize,
    tls_acceptor: Option<TlsAcceptor>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let semaphore = Arc::new(Semaphore::new(max_connections));

    loop {
        if *shutdown.borrow() {
            break;
        }
        let accepted = tokio::select! {
            _ = shutdown_requested(&mut shutdown) => break,
            accepted = listener.accept() => accepted,
        };
        let (stream, _peer) = match accepted {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "gateway accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };

        let permit = match semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                tracing::warn!("maximum connection limit reached; rejecting connection");
                drop(stream);
                continue;
            }
        };

        let router = router.clone();
        let shutdown = shutdown.clone();
        let tls_acceptor = tls_acceptor.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Some(acceptor) = tls_acceptor {
                match tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream)).await {
                    Ok(Ok(tls_stream)) => {
                        serve_gateway_connection(tls_stream, router, shutdown).await;
                    }
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "gateway TLS handshake failed");
                    }
                    Err(_) => {
                        tracing::debug!("gateway TLS handshake timed out");
                    }
                }
            } else {
                serve_gateway_connection(stream, router, shutdown).await;
            }
        });
    }

    tracing::debug!("gateway accept loop stopped");
    Ok(())
}

async fn serve_gateway_connection<I>(io: I, router: Router, mut shutdown: watch::Receiver<bool>)
where
    I: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let service = service_fn(move |req: Request<Incoming>| {
        let mut app = router.clone();
        async move {
            let (parts, body) = req.into_parts();
            let req = Request::from_parts(parts, Body::new(body));
            let result: std::result::Result<_, Infallible> = app.call(req).await;
            result
        }
    });

    let builder = AutoBuilder::new(TokioExecutor::new());
    let connection = builder.serve_connection_with_upgrades(TokioIo::new(io), service);
    tokio::pin!(connection);
    tokio::select! {
        result = connection.as_mut() => {
            if let Err(error) = result {
                tracing::debug!(%error, "gateway connection ended with an error");
            }
        }
        _ = shutdown_requested(&mut shutdown) => {
            connection.as_mut().graceful_shutdown();
            let _ = tokio::time::timeout(Duration::from_secs(15), connection).await;
        }
    }
}

fn build_server_tls(config: &Config, config_path: &Path) -> Result<Option<TlsAcceptor>> {
    let Some((cert_path, key_path)) = config.tls_paths(config_path) else {
        return Ok(None);
    };

    let mut cert_reader = BufReader::new(
        File::open(&cert_path)
            .with_context(|| format!("failed to open TLS certificate {}", cert_path.display()))?,
    );
    let certs = rustls_pemfile::certs(&mut cert_reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse TLS certificate {}", cert_path.display()))?;
    if certs.is_empty() {
        bail!(
            "TLS certificate file {} contains no certificates",
            cert_path.display()
        );
    }

    let mut key_reader = BufReader::new(
        File::open(&key_path)
            .with_context(|| format!("failed to open TLS private key {}", key_path.display()))?,
    );
    let key = rustls_pemfile::private_key(&mut key_reader)
        .with_context(|| format!("failed to parse TLS private key {}", key_path.display()))?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "TLS private key file {} contains no private key",
                key_path.display()
            )
        })?;

    let mut tls_config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("TLS certificate and private key do not match")?;
    tls_config.alpn_protocols = if config.proxy.http2 {
        vec![b"h2".to_vec(), b"http/1.1".to_vec()]
    } else {
        vec![b"http/1.1".to_vec()]
    };
    Ok(Some(TlsAcceptor::from(Arc::new(tls_config))))
}
