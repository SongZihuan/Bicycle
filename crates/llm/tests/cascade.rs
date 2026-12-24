//! Integration tests for the SLM cascade:
//! `路由/入口 → SLM 执行 → 验证器 → 失败则升级 LLM`.

use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use bicycle_llm::{
    Agent, AgentEvent, AgentOptions, ChatProvider, Completion, CompletionRequest,
    CompletionStream, EscalationPolicy, FinishReason, Message, StreamEvent, Usage,
    VerifierPolicy,
};

#[derive(Default)]
struct ScriptState {
    replies: HashMap<String, VecDeque<String>>,
    requests: Vec<CompletionRequest>,
}

/// Provider whose reply depends on `request.model`, simulating an SLM and a
/// stronger LLM reachable through the same multi-model endpoint.
#[derive(Clone, Default)]
struct MultiModelMock {
    state: Arc<Mutex<ScriptState>>,
}

impl MultiModelMock {
    fn push(&self, model: &str, replies: &[&str]) {
        let mut state = self.state.lock().unwrap();
        let queue = state.replies.entry(model.to_owned()).or_default();
        for reply in replies {
            queue.push_back((*reply).to_owned());
        }
    }

    fn models_called(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .map(|req| req.model.clone())
            .collect()
    }

    fn requests_for(&self, model: &str) -> Vec<CompletionRequest> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|req| req.model == model)
            .cloned()
            .collect()
    }

    fn reply_for(&self, request: &CompletionRequest) -> String {
        let mut state = self.state.lock().unwrap();
        state.requests.push(request.clone());
        state
            .replies
            .get_mut(&request.model)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| "{\"action\":\"final\",\"content\":\"默认回答\"}".to_owned())
    }
}

impl ChatProvider for MultiModelMock {
    fn model(&self) -> &str {
        "slm"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<Completion, bicycle_llm::ProviderError> {
        let text = self.reply_for(&request);
        Ok(Completion {
            text,
            usage: Usage::new(20, 10),
            finish: FinishReason::Stop,
        })
    }

    async fn complete_stream(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionStream, bicycle_llm::ProviderError> {
        let text = self.reply_for(&request);
        // Chunk in small pieces to exercise incremental decoding + buffering.
        let mid = text.len().min(text.char_indices().nth(12).map(|(i, _)| i).unwrap_or(text.len()));
        let (a, b) = text.split_at(mid);
        let events = vec![
            Ok(StreamEvent::Text(a.to_owned())),
            Ok(StreamEvent::Text(b.to_owned())),
            Ok(StreamEvent::Finished {
                usage: Usage::new(20, 10),
                finish: FinishReason::Stop,
            }),
        ];
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        for event in events {
            tx.send(event).await.unwrap();
        }
        drop(tx);
        Ok(CompletionStream::from_receiver(rx))
    }
}

fn temp_workspace(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "bicycle-cascade-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn options(max_rounds: usize) -> AgentOptions {
    AgentOptions {
        max_rounds,
        max_repairs: 1,
        stream_tokens: true,
        plain_chat: false,
        escalation: EscalationPolicy {
            targets: vec!["llm-big".to_owned()],
            max_escalations: 1,
            extra_rounds: 3,
        },
        ..AgentOptions::default()
    }
}

fn collect_text_deltas(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) -> String {
    let mut text = String::new();
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::TokenDelta { text: delta } = event {
            text.push_str(&delta);
        }
    }
    text
}

#[tokio::test]
async fn slm_passing_verification_never_calls_the_llm() {
    let dir = temp_workspace("pass");
    let provider = MultiModelMock::default();
    provider.push("slm", &["{\"action\":\"final\",\"content\":\"SLM 直接答对\"}"]);

    let mut agent = Agent::new(provider.clone(), bicycle_llm::Workspace::open(&dir).unwrap(), options(4));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    agent.set_events(tx);

    let outcome = agent.run("1+1=?").await.unwrap();
    assert_eq!(outcome.text, "SLM 直接答对");
    assert_eq!(provider.models_called(), vec!["slm"]);
    assert_eq!(collect_text_deltas(&mut rx), "SLM 直接答对");
    fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn broken_envelope_escalates_and_never_streams_rejected_draft() {
    let dir = temp_workspace("broken");
    let provider = MultiModelMock::default();
    // Both initial attempt and repair produce unparseable envelopes; because
    // they contain a partial "content", EnvelopeStreamDecoder would otherwise
    // stream draft fragments to the UI before verification ran.
    provider.push("slm", &["{\"action\":\"final\",\"content\":\"未验证草稿", "{\"action\":\"final\",\"content\":\"还是坏的"]);
    provider.push("llm-big", &["{\"action\":\"final\",\"content\":\"LLM 修正后的可靠答案\"}"]);

    let mut opts = options(4);
    opts.session.auto_digest = false;
    let mut agent = Agent::new(provider.clone(), bicycle_llm::Workspace::open(&dir).unwrap(), opts);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    agent.set_events(tx);

    let outcome = agent.run("帮我查一下配置").await.unwrap();
    assert_eq!(outcome.text, "LLM 修正后的可靠答案");

    let models = provider.models_called();
    assert_eq!(models.first().map(String::as_str), Some("slm"));
    assert!(models.contains(&"llm-big".to_owned()));

    // UI only ever received the verified LLM answer — zero SLM draft leakage.
    let mut streamed = String::new();
    let mut escalations = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::TokenDelta { text } => streamed.push_str(&text),
            AgentEvent::Escalating { from_model, to_model, reason } => {
                escalations.push((from_model, to_model, reason));
            }
            _ => {}
        }
    }
    assert_eq!(streamed, "LLM 修正后的可靠答案");
    assert_eq!(escalations.len(), 1);
    assert_eq!(escalations[0].0, "slm");
    assert_eq!(escalations[0].1, "llm-big");
    assert!(escalations[0].2.contains("信封"));

    // The LLM request carried an explicit handoff note and the original input
    // was ingested exactly once (not re-appended on model switch).
    let llm_requests = provider.requests_for("llm-big");
    assert!(!llm_requests.is_empty());
    let last_messages: Vec<Message> = llm_requests.last().unwrap().messages.clone();
    assert!(last_messages.iter().any(|m| m.content.contains("【模型升级交接】")));
    let user_occurrences = last_messages
        .iter()
        .filter(|m| {
            !m.content.contains("【模型升级交接】") && m.content.contains("帮我查一下配置")
        })
        .count();
    assert_eq!(user_occurrences, 1, "user input must not be duplicated: {last_messages:?}");
    fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn repeated_tool_loop_and_exhausted_rounds_escalate() {
    let dir = temp_workspace("tool-loop");
    let provider = MultiModelMock::default();
    let bad_call = "{\"action\":\"tool\",\"name\":\"missing_tool\",\"arguments\":{}}";
    provider.push("slm", &[bad_call, bad_call, bad_call]);
    provider.push("llm-big", &["{\"action\":\"final\",\"content\":\"直接回答\"}"]);

    let mut opts = options(3);
    opts.finalize_after_tools = true;
    opts.session.auto_digest = false;
    opts.verifier = VerifierPolicy {
        max_identical_calls: 2,
        ..VerifierPolicy::default()
    };
    let mut agent = Agent::new(provider.clone(), bicycle_llm::Workspace::open(&dir).unwrap(), opts);

    let outcome = agent.run("查文件").await.unwrap();
    assert_eq!(outcome.text, "直接回答");
    let slm_requests = provider.requests_for("slm");
    assert_eq!(slm_requests.len(), 4, "3 tool rounds + 1 summary pass on SLM");
    assert!(!provider.requests_for("llm-big").is_empty());
    fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn default_options_without_targets_preserve_legacy_behavior() {
    let dir = temp_workspace("legacy");
    let provider = MultiModelMock::default();
    provider.push("slm", &["{\"action\":\"final\",\"content\":\"正常回答\"}"]);

    let opts = AgentOptions {
        stream_tokens: true,
        session: bicycle_llm::SessionPolicy {
            auto_digest: false,
            ..Default::default()
        },
        ..AgentOptions::default()
    };
    let mut agent = Agent::new(provider.clone(), bicycle_llm::Workspace::open(&dir).unwrap(), opts);
    let outcome = agent.run("你好").await.unwrap();
    assert_eq!(outcome.text, "正常回答");
    assert_eq!(provider.models_called(), vec!["slm"]);
    fs::remove_dir_all(&dir).ok();
}
