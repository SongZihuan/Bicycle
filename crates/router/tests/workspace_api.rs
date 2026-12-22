//! `/control/workspace`: pairing-token auth, recursive listing, text reads and
//! sandbox escape rejection.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use bicycle_router::{
    config::{AgentConfig, RepoConfig, RouterConfig},
    control::downloader::DownloadManager,
    control::pairing::PairingManager,
    control::registry::DeviceRegistry,
    control::repo::ModelRepository,
    control::scheduler::Scheduler,
    control::worker_link::WorkerLink,
    conversations::store::SessionStore,
    http::{AppState, build_router},
};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-workspace-api-{name}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn call(app: &Router, method: &str, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
    call_with_body(app, method, uri, token, None).await
}

async fn call_with_body(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match body {
        Some(value) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).unwrap())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, value)
}

async fn build_test_app(dir: &Path, workspace_roots: Vec<PathBuf>) -> (Router, String) {
    let config = RouterConfig {
        data_dir: dir.to_path_buf(),
        repo: RepoConfig {
            path: dir.join("repo"),
            max_size_gb: 1,
            local_dirs: Vec::new(),
        },
        agent: AgentConfig {
            workspace_roots,
            ..AgentConfig::default()
        },
        ..RouterConfig::default()
    };
    let pairing = Arc::new(PairingManager::load_or_create(dir, "Test-PC").unwrap());
    let token = pairing.identity().token.clone();
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let scheduler = Arc::new(AsyncMutex::new(Scheduler::default()));
    let link = WorkerLink::new(pairing.clone(), registry.clone(), scheduler.clone());
    let repo = Arc::new(ModelRepository::open(dir.join("repo")).unwrap());
    let downloads = DownloadManager::new(repo.clone(), 1).unwrap();
    let app = build_router(AppState {
        config: Arc::new(config),
        repo,
        registry,
        workers: link.connections,
        scheduler,
        pairing,
        api_keys: Arc::new(bicycle_router::control::api_keys::ApiKeyStore::in_memory()),
        sessions: Arc::new(SessionStore::open(dir.join("sessions.db")).await.unwrap()),
        mcp: Arc::new(bicycle_router::agent::mcp::McpManager::default()),
        audit: Arc::new(
            bicycle_router::agent::audit::AuditLog::open_in_memory()
                .await
                .unwrap(),
        ),
        runtimes: Default::default(),
        downloads,
        kb: Arc::new(bicycle_router::kb::KbStore::open_in_memory().await.unwrap()),
    });
    (app, token)
}

#[tokio::test]
async fn workspace_files_are_listed_and_read_inside_the_sandbox() {
    let dir = temp_dir("api");
    let external = temp_dir("external");
    let (app, token) = build_test_app(&dir, vec![external.clone()]).await;

    std::fs::create_dir_all(dir.join("workspace/docs")).unwrap();
    std::fs::write(dir.join("workspace/notes.txt"), "年假 10 天").unwrap();
    std::fs::write(dir.join("workspace/docs/policy.md"), "# 制度").unwrap();

    // `/control/*` requires the pairing token.
    let (status, _) = call(&app, "GET", "/control/workspace", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, listing) = call(&app, "GET", "/control/workspace", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    let paths: Vec<&str> = listing["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec!["docs/policy.md", "notes.txt"]);
    assert_eq!(listing["truncated"], false);

    let (status, filtered) = call(&app, "GET", "/control/workspace?q=notes", Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(filtered["files"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["files"][0]["path"], "notes.txt");

    let (status, file) = call(
        &app,
        "GET",
        "/control/workspace/file?path=notes.txt",
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{file}");
    assert_eq!(file["content"], "年假 10 天");
    assert_eq!(file["truncated"], false);

    // Session-scoped subdirectories: list, create, then browse one.
    let (status, dirs) = call(&app, "GET", "/control/workspace/dirs", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{dirs}");
    let values: Vec<&str> = dirs["directories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|dir| dir["value"].as_str().unwrap())
        .collect();
    let external_path = external.canonicalize().unwrap();
    assert_eq!(values, vec!["", "docs", external_path.to_str().unwrap()]);

    // A configured external root is browsable…
    std::fs::write(external.join("outside.txt"), "outside").unwrap();
    let (status, outside) = call(
        &app,
        "GET",
        &format!("/control/workspace?root={}", external_path.display()),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{outside}");
    assert_eq!(outside["files"][0]["path"], "outside.txt");
    // …but an arbitrary absolute path is not.
    let (status, _) = call(
        &app,
        "GET",
        &format!("/control/workspace?root={}", dir.display()),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, created) = call_with_body(
        &app,
        "POST",
        "/control/workspace/dirs",
        Some(&token),
        Some(serde_json::json!({ "path": "project/src" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["created"], "project/src");
    assert!(dir.join("workspace/project/src").is_dir());

    let (status, docs) = call(&app, "GET", "/control/workspace?root=docs", Some(&token)).await;
    assert_eq!(status, StatusCode::OK, "{docs}");
    assert_eq!(docs["files"][0]["path"], "policy.md");

    let (status, file) = call(
        &app,
        "GET",
        "/control/workspace/file?root=docs&path=policy.md",
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{file}");
    assert_eq!(file["content"], "# 制度");

    let (status, _) = call(&app, "GET", "/control/workspace?root=..%2F..", Some(&token)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Escapes and missing files are rejected without touching the disk.
    for path in ["..%2Fpairing.json", "%2Fetc%2Fhosts", "missing.txt"] {
        let (status, body) = call(
            &app,
            "GET",
            &format!("/control/workspace/file?path={path}"),
            Some(&token),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
    }

    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(external).ok();
}

#[tokio::test]
async fn workspace_roots_can_be_added_at_runtime_for_sessions() {
    let dir = temp_dir("add-root");
    let picked = temp_dir("picked");
    let outside = temp_dir("outside");
    std::fs::create_dir_all(picked.join("src")).unwrap();
    std::fs::write(picked.join("main.rs"), "fn main() {}").unwrap();

    let (app, token) = build_test_app(&dir, Vec::new()).await;

    let (status, _) = call_with_body(
        &app,
        "POST",
        "/control/workspace/roots",
        None,
        Some(serde_json::json!({ "path": picked })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    for bad in ["relative/dir", dir.join("missing").to_str().unwrap(), "/"] {
        let (status, _) = call_with_body(
            &app,
            "POST",
            "/control/workspace/roots",
            Some(&token),
            Some(serde_json::json!({ "path": bad })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }

    let canonical = picked
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for _ in 0..2 {
        let (status, added) = call_with_body(
            &app,
            "POST",
            "/control/workspace/roots",
            Some(&token),
            Some(serde_json::json!({ "path": picked })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{added}");
        assert_eq!(added["root"], canonical);
        let entries: Vec<&Value> = added["directories"].as_array().unwrap().iter().collect();
        assert_eq!(
            entries
                .iter()
                .filter(|dir| dir["value"] == canonical)
                .count(),
            1,
            "repeated adds are idempotent"
        );
    }

    let (status, dirs) = call(&app, "GET", "/control/workspace/dirs", Some(&token)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        dirs["directories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|dir| { dir["value"] == canonical && dir["group"] == "外部目录" })
    );

    // Browsing and session selection work for the added root and its subdirectories.
    let (status, listing) = call(
        &app,
        "GET",
        &format!("/control/workspace?root={canonical}"),
        Some(&token),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    assert_eq!(listing["files"][0]["path"], "main.rs");

    let (status, session) = call_with_body(
        &app,
        "POST",
        "/control/sessions",
        Some(&token),
        Some(serde_json::json!({ "model_id": "m1", "workspace": canonical })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    assert_eq!(session["workspace"], canonical);
    let id = session["id"].as_str().unwrap();

    let sub = format!("{canonical}/src");
    let (status, updated) = call_with_body(
        &app,
        "PATCH",
        &format!("/control/sessions/{id}"),
        Some(&token),
        Some(serde_json::json!({ "workspace": sub })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["workspace"], sub);

    let (status, _) = call_with_body(
        &app,
        "PATCH",
        &format!("/control/sessions/{id}"),
        Some(&token),
        Some(serde_json::json!({ "workspace": outside })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Added roots survive reopening the database (app restart).
    let reopened = SessionStore::open(dir.join("sessions.db")).await.unwrap();
    assert_eq!(
        reopened.list_workspace_roots().await.unwrap(),
        vec![picked.canonicalize().unwrap()]
    );

    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(picked).ok();
    std::fs::remove_dir_all(outside).ok();
}
