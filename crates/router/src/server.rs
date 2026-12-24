//! Router bootstrap shared by the `bicycle-router` binary and the desktop UI.
//!
//! Starts the HTTP API (OpenAI compatibility, model files, `/control/*`) and the
//! gRPC worker link on their configured ports, then serves until the HTTP
//! server stops.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context;
use bicycle_protocol::tls::{TlsIdentity, install_crypto_provider};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as HttpBuilder,
    service::TowerToHyperService,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsAcceptor;

use crate::{
    api::build_router,
    config::RouterConfig,
    control::access::api_keys::ApiKeyStore,
    control::access::pairing::PairingManager,
    control::models::downloader::DownloadManager,
    control::models::repo::ModelRepository,
    control::nodes::discovery::{MdnsBroadcast, SERVICE_TYPE, UDP_DISCOVERY_PORT, UdpResponder},
    control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler,
    control::nodes::worker_link::WorkerLink,
    conversations::{
        service::SessionRuntimes,
        store::{DB_FILE, SessionStore},
    },
    state::AppState,
};

/// Start every router service. Runs until the HTTP listener fails.
pub async fn run(config: RouterConfig) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(&config.data_dir)
        .await
        .context("create data dir")?;
    let api_keys = ApiKeyStore::load_or_create(&config.data_dir).context("load api keys")?;
    if config.api.key.is_none() && config.auth_token.is_none() && api_keys.allows_anonymous() {
        tracing::warn!("no API key configured: /v1 is reachable by anyone who can reach this port");
    }
    let api_keys = Arc::new(api_keys);
    tokio::fs::create_dir_all(config.repo.path.join("models"))
        .await
        .context("create model repo dir")?;

    let repo = ModelRepository::open(config.repo.path.clone()).context("open model repository")?;
    match repo.load_catalog() {
        Ok(models) => tracing::info!(models, "model catalog loaded"),
        Err(err) => tracing::warn!(%err, "model catalog skipped"),
    }
    tracing::info!(
        models = repo.len(),
        path = %config.repo.path.display(),
        "model repository loaded"
    );
    let repo = Arc::new(repo);
    let downloads = DownloadManager::new(repo.clone(), config.repo.max_size_gb)
        .context("start model downloader")?
        .with_local_dirs(config.repo.local_dirs.clone());

    let registry = DeviceRegistry::load(config.data_dir.join("devices.json"))
        .context("load device registry")?;
    tracing::info!(devices = registry.len(), "device registry loaded");
    let registry = Arc::new(Mutex::new(registry));

    let pairing = Arc::new(
        PairingManager::load_or_create(&config.data_dir, &config.router_name)
            .context("load pairing identity")?,
    );
    tracing::info!(router_id = %pairing.identity().router_id, "pairing identity ready");

    // TLS identity: generated on first run, pinned by workers via the QR code.
    install_crypto_provider();
    let tls_identity =
        TlsIdentity::load_or_create(&config.data_dir).context("load TLS identity")?;
    let tls_fingerprint = config.tls.then(|| tls_identity.fingerprint.clone());
    // The HTTP API reuses the same identity when it serves TLS itself.
    let http_tls_identity = config.http_tls.then(|| tls_identity.clone());
    pairing
        .set_cert_fingerprint(tls_fingerprint.clone())
        .context("save certificate fingerprint")?;
    tracing::info!(fingerprint = %tls_identity.fingerprint, tls = config.tls, "TLS identity ready");

    // Clone the identity out of the lock: a MutexGuard held across an await
    // makes the whole future non-Send, which breaks the Tauri runtime spawn.
    let identity = pairing.identity().clone();

    // Address phones dial for this PC. mDNS publishes it as an A record only:
    // an IPv6 address resolved by the phone cannot reach the IPv4 worker port.
    let advertise_host = crate::control::nodes::discovery::advertise_host(&config);
    let advertise_ip = advertise_host
        .parse::<std::net::Ipv4Addr>()
        .ok()
        .or_else(crate::control::nodes::discovery::default_route_ip);

    // mDNS: advertise the worker endpoint so phones can find this PC. Kept
    // alive for the whole run; failure only loses automatic discovery.
    let _mdns = if config.mdns {
        match MdnsBroadcast::start(&identity, config.worker_port, advertise_ip) {
            Ok(mdns) => {
                tracing::info!(
                    service = SERVICE_TYPE,
                    fullname = mdns.fullname(),
                    port = config.worker_port,
                    "mDNS broadcast started"
                );
                Some(mdns)
            }
            Err(err) => {
                tracing::warn!(%err, "mDNS broadcast unavailable; falling back to cached address or QR pairing");
                None
            }
        }
    } else {
        None
    };

    // UDP fallback: phones broadcast when the network filters mDNS. Kept
    // alive for the whole run; failure only loses one discovery path.
    let _udp = if config.udp_discovery {
        match UdpResponder::start(&identity, config.worker_port).await {
            Ok(udp) => {
                tracing::info!(port = UDP_DISCOVERY_PORT, "UDP discovery responder started");
                Some(udp)
            }
            Err(err) => {
                tracing::warn!(%err, "UDP discovery unavailable");
                None
            }
        }
    } else {
        None
    };

    // Worker link: phones dial this gRPC endpoint and stay connected.
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let model_pull = crate::control::nodes::model_pull::ModelPull {
        repo: repo.clone(),
        downloads: downloads.clone(),
        advertise_host,
        port: config.port,
        queue: Default::default(),
    };
    let worker_link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone())
        .with_model_pull(model_pull)
        .with_pairing_approval(
            config.pairing.approval,
            Duration::from_secs(config.pairing.approval_timeout_secs.max(5)),
        );
    let workers = worker_link.connections.clone();
    let worker_addr: SocketAddr = format!("{}:{}", config.bind, config.worker_port)
        .parse()
        .context("invalid worker address")?;
    let worker_server = worker_link.into_server();
    let tls_identity = config.tls.then_some(tls_identity);
    tokio::spawn(async move {
        tracing::info!(%worker_addr, tls = tls_identity.is_some(), "worker link listening (grpc)");
        let mut builder = tonic::transport::Server::builder();
        if let Some(identity) = &tls_identity {
            let tls = tonic::transport::ServerTlsConfig::new().identity(
                tonic::transport::Identity::from_pem(&identity.cert_pem, &identity.key_pem),
            );
            builder = match builder.tls_config(tls) {
                Ok(builder) => builder,
                Err(err) => {
                    tracing::error!(%err, "invalid worker TLS config");
                    return;
                }
            };
        }
        if let Err(err) = builder.add_service(worker_server).serve(worker_addr).await {
            tracing::error!(%err, "worker link stopped");
        }
    });

    // Dedicated local embedding worker for the knowledge base. Unlike chat,
    // embeddings run locally by default so building a knowledge base never
    // depends on a phone being online.
    #[cfg(feature = "local-embeddings")]
    if config.local_worker.enabled && config.kb.local_embedding {
        crate::control::nodes::local_worker::spawn_embedding_node(
            &config,
            &registry,
            repo.clone(),
            downloads.clone(),
            tls_fingerprint.clone(),
        );
        tracing::info!(
            device = %config.local_worker.device_id,
            model = %config.kb.embedding_model,
            "local PC embedding node started"
        );
    }

    let addr: SocketAddr = format!("{}:{}", config.bind, config.port)
        .parse()
        .context("invalid bind address")?;
    let sessions = Arc::new(
        SessionStore::open(config.data_dir.join(DB_FILE))
            .await
            .context("open session history")?,
    );
    let kb = Arc::new(
        bicycle_kb::KbStore::open(config.data_dir.join(bicycle_kb::DB_FILE))
            .await
            .context("open knowledge base")?,
    );
    workers.load_sampling_patches(config.data_dir.join("device-sampling.json"));
    let state = AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers,
        scheduler,
        pairing,
        api_keys,
        sessions,
        kb,
        runtimes: SessionRuntimes::default(),
        downloads,
    };
    // Pre-warm the pinned default embedding model on the local embedding node
    // once it is online and the GGUF is present, so the first document upload
    // does not pay cold model-load latency. Best-effort: never blocks startup.
    #[cfg(feature = "local-embeddings")]
    if state.config.local_worker.enabled && state.config.kb.local_embedding {
        let warm_state = state.clone();
        tokio::spawn(async move {
            let model_id = warm_state
                .repo
                .preferred_embedding_model(Some(&warm_state.config.kb.embedding_model))
                .map(|m| m.id)
                .unwrap_or_default();
            if model_id.is_empty() {
                return;
            }
            let device_id = warm_state.config.local_worker.device_id.clone();
            // Wait for model file on disk (up to 15 minutes to cover background download).
            for _ in 0..1800 {
                if warm_state
                    .repo
                    .get(&model_id)
                    .is_some_and(|m| warm_state.repo.is_downloaded(&m))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if !warm_state
                .repo
                .get(&model_id)
                .is_some_and(|m| warm_state.repo.is_downloaded(&m))
            {
                tracing::info!(model = %model_id, "default embedding model not downloaded yet; warm-up deferred");
                return;
            }
            for _ in 0..120 {
                if warm_state.workers.is_online(&device_id).await {
                    let request = bicycle_protocol::v1::EmbedRequest {
                        model_id: model_id.clone(),
                        inputs: vec!["warmup".to_owned()],
                    };
                    let result = tokio::time::timeout(
                        Duration::from_secs(120),
                        crate::inference::embeddings::dispatch_embed_on(
                            &warm_state.inference(),
                            &request,
                            Some(device_id.clone()),
                        ),
                    )
                    .await;
                    match result {
                        Ok(Ok(_)) => tracing::info!(
                            model = %model_id,
                            device = %device_id,
                            "local embedding model loaded and warm"
                        ),
                        Ok(Err(err)) => tracing::warn!(
                            model = %model_id,
                            %err,
                            "local embedding model warm-up failed (will load on first request)"
                        ),
                        Err(_) => tracing::warn!(
                            model = %model_id,
                            "local embedding model warm-up timed out"
                        ),
                    }
                    return;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
    }

    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .context("bind listener")?;
    tracing::info!(
        %addr,
        tls = http_tls_identity.is_some(),
        "router listening (http)"
    );
    serve_http(app, listener, http_tls_identity).await
}

/// Serve the HTTP API on `listener`, over TLS when an identity is given.
///
/// The TLS identity is the router's self-signed certificate, shared with the
/// worker link; clients pin its fingerprint (see `bicycle_protocol::tls`).
pub async fn serve_http(
    app: axum::Router,
    listener: tokio::net::TcpListener,
    tls: Option<TlsIdentity>,
) -> anyhow::Result<()> {
    let Some(identity) = tls else {
        axum::serve(listener, app).await.context("serve")?;
        return Ok(());
    };
    let acceptor = TlsAcceptor::from(std::sync::Arc::new(
        identity.http_server_config().context("HTTP TLS config")?,
    ));
    loop {
        let (stream, peer) = listener.accept().await.context("accept")?;
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let Ok(stream) = acceptor.accept(stream).await else {
                return;
            };
            let service = TowerToHyperService::new(app);
            if let Err(err) = HttpBuilder::new(TokioExecutor::new())
                .serve_connection_with_upgrades(TokioIo::new(stream), service)
                .await
            {
                tracing::debug!(%peer, %err, "HTTP TLS connection ended");
            }
        });
    }
}
