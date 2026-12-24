//! End-to-end KB flow on the PC with the real local llama.cpp engine and BGE-M3.
//!
//! Covers: dedicated embedding-only PC worker (never serves chat models),
//! `"auto"` / omitted `embedding_model` binding the pinned `bge-m3-q4_k_m`,
//! long Chinese chunks (>512 tokens) embedding without `ContextOverflow`,
//! vector persistence in SQLite, and semantic retrieval ranking.
//!
//! Skips cleanly when `bge-m3-q4_k_m` is not downloaded in `~/.bicycle/repo`.

#![cfg(feature = "local-embeddings")]

mod common;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use bicycle_kb::service::KbHost;
use bicycle_protocol::manifest::{DEFAULT_EMBEDDING_MODEL_ID, ModelManifest};
use bicycle_router::{
    config::{KbConfig, RepoConfig, RouterConfig},
    control::access::pairing::PairingManager,
    control::models::{downloader::DownloadManager, repo::ModelRepository},
    control::nodes::{
        local_worker, registry::DeviceRegistry, scheduler::Scheduler, worker_link::WorkerLink,
    },
    conversations::store::SessionStore,
    state::AppState,
};
use common::{install_repo_model, temp_dir};
use tokio::sync::Mutex as AsyncMutex;

#[tokio::test]
async fn local_bge_m3_embedding_node_builds_and_searches_vector_db() {
    let home = std::env::var("HOME").expect("HOME");
    let src_dir = PathBuf::from(home)
        .join(".bicycle/repo/models")
        .join(DEFAULT_EMBEDDING_MODEL_ID);
    let manifest_path = src_dir.join("manifest.json");
    if !manifest_path.exists() {
        eprintln!("skip: {manifest_path:?} not found");
        return;
    }
    let manifest: ModelManifest =
        serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let src_gguf = src_dir.join(&manifest.file);
    if !src_gguf.exists() {
        eprintln!("skip: {src_gguf:?} not found");
        return;
    }

    let dir = temp_dir("kb-bge-m3");
    let repo_root = dir.join("repo");
    // Symlink (or copy on non-unix) the real GGUF so `is_downloaded` passes
    // without duplicating 437 MB.
    let dst_dir = repo_root.join("models").join(DEFAULT_EMBEDDING_MODEL_ID);
    std::fs::create_dir_all(&dst_dir).unwrap();
    std::fs::write(
        dst_dir.join("manifest.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src_gguf, dst_dir.join(&manifest.file)).unwrap();
    #[cfg(not(unix))]
    std::fs::copy(&src_gguf, dst_dir.join(&manifest.file)).unwrap();

    // A chat model in the repo that the embedding worker must NOT advertise.
    install_repo_model(&repo_root, "local-chat-model");

    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Embed-PC").unwrap());
    let registry = Arc::new(Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let connections = link.connections.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let device_id = "pc-embed-e2e";
    let config = RouterConfig {
        data_dir: dir.clone(),
        bind: "127.0.0.1".into(),
        worker_port: addr.port(),
        tls: false,
        mdns: false,
        udp_discovery: false,
        local_worker: bicycle_router::config::LocalWorkerConfig {
            enabled: true,
            device_id: device_id.into(),
            n_gpu_layers: -1,
            ..Default::default()
        },
        repo: RepoConfig {
            path: repo_root.clone(),
            max_size_gb: 10,
            local_dirs: Vec::new(),
        },
        kb: KbConfig {
            embedding_model: DEFAULT_EMBEDDING_MODEL_ID.into(),
            auto_download_embedding_model: false,
            local_embedding: true,
        },
        ..RouterConfig::default()
    };

    let repo = Arc::new(ModelRepository::open(repo_root.clone()).unwrap());
    assert!(
        repo.is_downloaded(&manifest),
        "symlinked GGUF should count as downloaded"
    );
    assert_eq!(
        repo.preferred_embedding_model(Some("auto")).unwrap().id,
        DEFAULT_EMBEDDING_MODEL_ID
    );

    let downloads = DownloadManager::new(repo.clone(), 10).unwrap();
    let supervisor = local_worker::spawn_embedding_node(
        &config,
        &registry,
        repo.clone(),
        downloads.clone(),
        None,
    );

    // Wait for the loopback embedding worker to connect and advertise BGE-M3.
    let mut ready = false;
    for _ in 0..400 {
        if connections.is_online(device_id).await {
            let can_embed = {
                let s = scheduler.lock().await;
                s.worker(device_id).is_some_and(|w| {
                    w.can_serve(DEFAULT_EMBEDDING_MODEL_ID)
                        && !w.can_serve("local-chat-model")
                        && !w.can_serve("all-minilm-l6-v2-q4_k_m")
                })
            };
            if can_embed {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        ready,
        "local embedding node should come online advertising only downloaded embedding models"
    );
    let metal_expected = cfg!(target_os = "macos")
        && bicycle_worker_llama::LlamaEngine::gpu_offload_supported()
        && config.local_worker.n_gpu_layers != 0;
    if metal_expected {
        let backend = scheduler.lock().await.worker(device_id).map(|w| w.backend);
        assert_eq!(
            backend,
            Some(bicycle_protocol::state::Backend::Metal),
            "Mac local embedding worker should advertise Metal backend"
        );
    }

    let db_path = dir.join(bicycle_kb::DB_FILE);
    let kb_store = Arc::new(bicycle_kb::KbStore::open(db_path.clone()).await.unwrap());
    let state = AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: connections,
        scheduler,
        pairing,
        api_keys: Arc::new(bicycle_router::control::access::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open_in_memory().await.unwrap()),
        runtimes: Default::default(),
        downloads,
        kb: kb_store,
    };

    let ctx = bicycle_router::inference::kb::context_from_state(&state);

    // 1. Auto-select on empty / "auto" binds the pinned model; persists in SQLite.
    let collection = bicycle_kb::service::create_collection(&ctx, "员工知识库", "auto")
        .await
        .expect("auto create collection");
    assert_eq!(collection.embedding_model, DEFAULT_EMBEDDING_MODEL_ID);
    assert_eq!(
        ctx.host.default_embedding_model().as_deref(),
        Some(DEFAULT_EMBEDDING_MODEL_ID)
    );

    // 2. Long Chinese document (>1500 CJK chars → >512 tokens per 800-char chunk):
    // exercises n_ubatch sizing for non-causal pooling in LlamaEngine.
    let leave_rules = "公司员工每年依法享有带薪年休假十天，工作满十年后每年享有十五天。\
                       年假申请需提前三个工作日在人事系统提交，由直属主管审批后生效。\
                       未休完的年假可以结转到次年三月三十一日前使用，逾期自动作废。\
                       员工离职时未休年假按照国家规定折算为工资补偿发放给员工本人。\
                       国家法定节假日和周末不计入年休假天数，病假超过两个月不享受当年年假。";
    let expense_rules = "差旅报销必须在行程结束之日起三十天内提交发票和行程单。\
                         住宿费一线城市每晚标准不超过五百元，二线城市不超过四百元。\
                         高铁二等座凭票实报实销，飞机经济舱需要部门总监事前审批。\
                         餐饮补贴按照自然日计算，每人每天标准为一百元，无需发票。\
                         逾期发票原则上不予受理，特殊情况须财务总监签字特批。";
    let doc_text = format!("{}\n\n{}", leave_rules.repeat(4), expense_rules.repeat(4));
    let document =
        bicycle_kb::service::add_document(&ctx, &collection.id, "员工手册.md", &doc_text)
            .await
            .expect("long CJK document should embed without ContextOverflow");
    assert!(
        document.chunk_count >= 2,
        "expected multiple chunks, got {}",
        document.chunk_count
    );

    // 3. Semantic retrieval returns the relevant rule at the top.
    let hits = bicycle_kb::service::retrieve(&ctx, &collection, "年假有几天？怎么申请？", 2)
        .await
        .expect("retrieve annual leave");
    assert!(!hits.is_empty());
    assert!(
        hits[0].text.contains("年假") && !hits[0].text.contains("住宿"),
        "top hit should be about annual leave, got: {}",
        &hits[0].text[..hits[0].text.len().min(120)]
    );

    // 4. Vector DB persisted on disk: reopen a fresh connection and list.
    if metal_expected {
        let gpu_layers = state
            .workers
            .status(device_id)
            .await
            .and_then(|s| s.engine_params)
            .map(|p| p.n_gpu_layers)
            .unwrap_or(0);
        assert!(
            gpu_layers > 0,
            "expected Metal GPU layers > 0, got {gpu_layers}"
        );
    }
    drop(ctx);
    drop(state);
    let reopened = bicycle_kb::KbStore::open(db_path).await.unwrap();
    let stored = reopened.list_collections().await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].embedding_model, DEFAULT_EMBEDDING_MODEL_ID);
    assert_eq!(stored[0].chunk_count, document.chunk_count);
    if metal_expected {
        // Confirm GPU layer offload actually engaged, not just the label.
    }

    supervisor.abort();
    // Let the runner OS thread finish unloading the model/context so llama.cpp
    // Metal buffers are released before the test process runs static dtors.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    std::fs::remove_dir_all(&dir).ok();
}
