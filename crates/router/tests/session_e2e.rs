//! End-to-end loopback test: a mock worker session connects to the router's
//! gRPC link, loads a model and streams one generation back.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bicycle_protocol::v1::{
    ChatMessage, GenerateRequest, LoadOptions, LoadRequest, RuntimeState, WorkerMessage, gen_event,
    router_message, worker_message,
};
use bicycle_router::{
    control::access::pairing::PairingManager,
    control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler,
    control::nodes::worker_link::{ConnectionManager, RequestKind, WorkerLink},
};
use bicycle_worker_core::{
    engine::MockEngine,
    session::{Session, SessionConfig},
};
use tokio::sync::Mutex;
use tokio_stream::wrappers::TcpListenerStream;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("bicycle-e2e-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn wait_for(mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..300 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met within 3s");
}

async fn recv(
    generation: &mut bicycle_router::control::nodes::worker_link::Generation,
) -> WorkerMessage {
    tokio::time::timeout(Duration::from_secs(3), generation.next())
        .await
        .expect("worker frame timeout")
        .expect("worker stream closed")
}

#[tokio::test]
async fn worker_session_loads_and_generates() {
    let dir = temp_dir("session");
    let pairing = Arc::new(PairingManager::load_or_create(&dir, "Test-PC").unwrap());
    let pairing_secret = pairing.pairing_secret().0;
    let registry = Arc::new(std::sync::Mutex::new(
        DeviceRegistry::load(dir.join("devices.json")).unwrap(),
    ));
    let link = WorkerLink::new(
        pairing,
        registry,
        Arc::new(Mutex::new(Scheduler::default())),
    );
    let connections: ConnectionManager = link.connections.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(link.into_server())
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });

    let mut session_config = SessionConfig::new(format!("http://{addr}"), "phone-1", "", "Pixel");
    session_config.pairing_secret = pairing_secret;
    let session = Session::new(session_config, Box::new(MockEngine::default()));
    let worker = tokio::spawn(session.run());

    wait_for(|| async { connections.is_online("phone-1").await }).await;

    // Load the mock model.
    let mut load = connections
        .dispatch(
            "phone-1",
            RequestKind::Load,
            router_message::Body::Load(LoadRequest {
                model_id: "mock-model".into(),
                options: Some(LoadOptions {
                    n_ctx: 4096,
                    ..LoadOptions::default()
                }),
            }),
        )
        .await
        .unwrap();
    loop {
        let frame = recv(&mut load).await;
        if let Some(worker_message::Body::ModelState(state)) = frame.body
            && state.state == RuntimeState::Ready as i32
        {
            break;
        }
    }

    // Generate and collect the streamed tokens.
    let mut generation = connections
        .dispatch(
            "phone-1",
            RequestKind::Generate,
            router_message::Body::Generate(GenerateRequest {
                session_id: "s1".into(),
                model_id: "mock-model".into(),
                messages: vec![ChatMessage {
                    role: "user".into(),
                    content: "hi".into(),
                }],
                ..GenerateRequest::default()
            }),
        )
        .await
        .unwrap();

    let mut text = String::new();
    let mut finished = false;
    while !finished {
        let frame = recv(&mut generation).await;
        match frame.body {
            Some(worker_message::Body::GenEvent(event)) => match event.event {
                Some(gen_event::Event::Started(_)) => {}
                Some(gen_event::Event::Token(token)) => text.push_str(&token.text),
                Some(gen_event::Event::Finished(stats)) => {
                    assert_eq!(stats.completion_tokens, 4);
                    finished = true;
                }
                Some(gen_event::Event::Error(err)) => panic!("worker error: {err:?}"),
                None => {}
            },
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    assert_eq!(text, "Hello from mock!");

    worker.abort();
    std::fs::remove_dir_all(dir).unwrap();
}
