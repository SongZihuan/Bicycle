//! Router-side agent loop, decoupled from router state via [`AgentHost`].
//!
//! When a client asks the router to execute tools itself
//! (`auto_execute_tools: true`), the loop generates one envelope at a time,
//! checks [`ToolPolicy`], executes known tools through the host, feeds the
//! result back and repeats until the model answers (or the round budget is
//! spent). On the last allowed round a requested tool call is handed back to
//! the caller **unexecuted** so a side-effecting tool never runs twice.
//!
//! Every attempted execution (including refused and unknown tools) is passed
//! to [`AgentHost::audit`]; a failing audit sink never fails the run.

use std::{
    future::{Future, ready},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bicycle_protocol::{
    openai::{FinishReason, Stop, ToolCall, Usage},
    v1::{ChatMessage, GenerateRequest},
};
use serde_json::Value;

use crate::{
    agent::{
        policy::ToolPolicy,
        tools::{self, Envelope, ToolChoice, ToolSpec},
    },
    inference::{
        chat::{Aggregated, ChatError},
        grammar,
    },
};

/// Capability surface the agent loop needs from the surrounding router.
///
/// Implementations live outside this module (router adapter in
/// `crate::agent::host`, mocks in tests). `execute` assumes the loop has
/// already enforced [`ToolPolicy`] and tool-name membership.
pub trait AgentHost {
    /// Run one model turn for `request` and aggregate it.
    fn run_turn(
        &self,
        request: &GenerateRequest,
        stop: Option<&Stop>,
        preferred_device: Option<&str>,
    ) -> impl Future<Output = Result<Aggregated, ChatError>> + Send;

    /// Optional SLM pre-step suggesting the first tool of an `auto` turn.
    /// `None` (the default) disables the cascade.
    fn select_tool(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        specs: &[ToolSpec],
    ) -> impl Future<Output = Option<(String, Envelope)>> + Send {
        let _ = (session_id, messages, specs);
        ready(None)
    }

    /// Execute one already-authorized, known router-side tool.
    fn execute(
        &self,
        workspace: &Path,
        name: &str,
        arguments: &Value,
    ) -> impl Future<Output = Result<String, ToolError>> + Send;

    /// Observe one tool attempt. Called after `execute` (or after refusing
    /// without calling `execute`) and never allowed to fail the loop.
    fn audit(&self, record: ToolAudit<'_>) -> impl Future<Output = ()> + Send;
}

/// Borrowed view of one tool execution outcome for auditing.
#[derive(Debug)]
pub struct ToolAudit<'a> {
    pub session_id: &'a str,
    pub name: &'a str,
    pub arguments: &'a Value,
    pub result: &'a Result<String, ToolError>,
    pub elapsed: Duration,
}

/// Why a router-side tool execution failed.
///
/// Display text is fed back to the model and persisted in the audit log.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("tool {name:?} is not permitted by the [agent] configuration")]
    NotPermitted { name: String },
    #[error("unknown tool {name:?}")]
    UnknownTool { name: String },
    #[error("{field} is required")]
    MissingArgument { field: &'static str },
    #[error(transparent)]
    Workspace(#[from] crate::agent::workspace::WorkspaceError),
    #[error(transparent)]
    Kb(#[from] crate::kb::KbError),
    #[error(transparent)]
    KbQuery(#[from] crate::kb::service::KbServiceError),
    #[error(transparent)]
    Mcp(#[from] crate::agent::mcp::McpError),
}

/// Per-run parameters for [`run_agent_loop`].
#[derive(Debug, Clone)]
pub struct AgentOptions {
    /// Tool rounds per request before the last call is handed back.
    pub max_rounds: usize,
    /// Sandboxed workspace root resolved for this session.
    pub workspace: PathBuf,
    /// Client `tool_choice`; SLM pre-execution only runs for [`ToolChoice::Auto`].
    pub tool_choice: ToolChoice,
    /// Stop sequences applied to every model turn, same as non-tool turns.
    pub stop: Option<Stop>,
    /// Permission policy checked before every execution.
    pub policy: ToolPolicy,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            max_rounds: 4,
            workspace: PathBuf::new(),
            tool_choice: ToolChoice::Auto,
            stop: None,
            policy: ToolPolicy::default(),
        }
    }
}

/// What one agent run ended with.
#[derive(Debug)]
pub struct AgentOutcome {
    pub text: String,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub usage: Option<Usage>,
    pub finish: FinishReason,
}

/// Generate, execute tools, repeat until the model answers.
///
/// `request.messages` grows with each executed tool round, and when the
/// request carries a grammar it is relaxed to allow `final` once a tool has
/// run (so `tool_choice: required`/`function` does not force calls forever).
/// The caller owns `request`. On the last allowed round the model's tool call
/// is returned **without** being executed or appended to `request.messages`,
/// so handing it to a client cannot double-execute it.
pub async fn run_agent_loop<H: AgentHost>(
    host: &H,
    request: &mut GenerateRequest,
    specs: &[ToolSpec],
    options: &AgentOptions,
    preferred_device: Option<&str>,
) -> Result<AgentOutcome, ChatError> {
    let max_rounds = options.max_rounds.max(1);
    let mut prompt_tokens = 0u32;
    let mut completion_tokens = 0u32;
    let session_id = request.session_id.clone();
    let mut tool_satisfied = false;

    // Cascade: an SLM picks the first tool before the executor starts, so the
    // executor answers with the result already in context. Only runs for
    // `tool_choice: auto` and never overrides policy or tool membership; a
    // declined or failed selection falls through to the normal loop.
    if options.tool_choice == ToolChoice::Auto
        && let Some((text, Envelope::ToolCall { name, arguments })) = host
            .select_tool(&session_id, &request.messages, specs)
            .await
        && options.policy.permits(&name)
        && specs.iter().any(|spec| spec.name == name)
    {
        tracing::info!(
            target: "bicycle::routing",
            tool = %name,
            "SLM selected the first tool"
        );
        run_tool_step(
            host,
            &session_id,
            &mut request.messages,
            options,
            specs,
            EnvelopeCall {
                text: &text,
                name: &name,
                arguments: &arguments,
            },
        )
        .await;
        tool_satisfied = true;
    }

    for round in 0..max_rounds {
        if tool_satisfied && !request.grammar_gbnf.is_empty() {
            request.grammar_gbnf = grammar::tool_followup_grammar(specs, &options.tool_choice);
        }
        let turn = host
            .run_turn(request, options.stop.as_ref(), preferred_device)
            .await?;
        if let Some(usage) = turn.usage {
            prompt_tokens = prompt_tokens.saturating_add(usage.prompt_tokens);
            completion_tokens = completion_tokens.saturating_add(usage.completion_tokens);
        }
        let usage = || {
            (prompt_tokens + completion_tokens > 0)
                .then(|| Usage::new(prompt_tokens, completion_tokens))
        };

        match tools::parse_envelope(&turn.text) {
            Some(Envelope::Final(content)) => {
                return Ok(AgentOutcome {
                    text: content,
                    tool_calls: None,
                    usage: usage(),
                    finish: FinishReason::Stop,
                });
            }
            Some(Envelope::ToolCall { name, arguments }) => {
                if round + 1 == max_rounds {
                    return Ok(AgentOutcome {
                        text: String::new(),
                        tool_calls: Some(vec![tools::tool_call(&name, &arguments)]),
                        usage: usage(),
                        finish: FinishReason::ToolCalls,
                    });
                }
                run_tool_step(
                    host,
                    &session_id,
                    &mut request.messages,
                    options,
                    specs,
                    EnvelopeCall {
                        text: &turn.text,
                        name: &name,
                        arguments: &arguments,
                    },
                )
                .await;
                tool_satisfied = true;
            }
            None => {
                return Ok(AgentOutcome {
                    text: turn.text,
                    tool_calls: None,
                    usage: usage(),
                    finish: turn.finish,
                });
            }
        }
    }
    unreachable!("the loop returns on its last round")
}

/// One parsed tool envelope borrowed from a model reply.
struct EnvelopeCall<'a> {
    text: &'a str,
    name: &'a str,
    arguments: &'a Value,
}

/// Run (or refuse) one envelope tool call, audit it, and append the exchange
/// to `messages`. Shared by the agent loop and the SLM cascade.
async fn run_tool_step<H: AgentHost>(
    host: &H,
    session_id: &str,
    messages: &mut Vec<ChatMessage>,
    options: &AgentOptions,
    specs: &[ToolSpec],
    call: EnvelopeCall<'_>,
) {
    let started = Instant::now();
    let result = if !options.policy.permits(call.name) {
        Err(ToolError::NotPermitted {
            name: call.name.to_owned(),
        })
    } else if !specs.iter().any(|spec| spec.name == call.name) {
        Err(ToolError::UnknownTool {
            name: call.name.to_owned(),
        })
    } else {
        host.execute(&options.workspace, call.name, call.arguments)
            .await
    };
    let elapsed = started.elapsed();
    host.audit(ToolAudit {
        session_id,
        name: call.name,
        arguments: call.arguments,
        result: &result,
        elapsed,
    })
    .await;

    let output = match &result {
        Ok(output) => output.clone(),
        Err(error) => format!("工具执行失败：{error}"),
    };
    messages.push(ChatMessage {
        role: "assistant".to_owned(),
        content: call.text.to_owned(),
    });
    messages.push(ChatMessage {
        role: "user".to_owned(),
        content: format!("【工具结果：{}】\n{output}", call.name),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::workspace::WorkspaceError;
    use bicycle_protocol::openai::Usage;
    use serde_json::json;
    use std::{collections::VecDeque, path::Path, sync::Mutex};

    struct MockHost {
        replies: Mutex<VecDeque<Result<Aggregated, ChatError>>>,
        selection: Option<(String, Envelope)>,
        tool_result: Result<String, String>,
        calls: Mutex<Vec<(String, Value)>>,
        audits: Mutex<Vec<(String, bool)>>,
        stops_seen: Mutex<Vec<bool>>,
        grammars_seen: Mutex<Vec<String>>,
    }

    impl MockHost {
        fn with_replies(replies: &[&str]) -> Self {
            Self {
                replies: Mutex::new(
                    replies
                        .iter()
                        .copied()
                        .map(|text| {
                            Ok(Aggregated {
                                text: text.to_owned(),
                                usage: Some(Usage::new(10, 5)),
                                finish: FinishReason::Stop,
                            })
                        })
                        .collect(),
                ),
                selection: None,
                tool_result: Ok("文件内容".to_owned()),
                calls: Mutex::new(Vec::new()),
                audits: Mutex::new(Vec::new()),
                stops_seen: Mutex::new(Vec::new()),
                grammars_seen: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().unwrap().clone()
        }

        fn audit_summary(&self) -> Vec<(String, bool)> {
            self.audits.lock().unwrap().clone()
        }
    }

    impl AgentHost for MockHost {
        async fn run_turn(
            &self,
            request: &GenerateRequest,
            stop: Option<&Stop>,
            _preferred_device: Option<&str>,
        ) -> Result<Aggregated, ChatError> {
            self.stops_seen.lock().unwrap().push(stop.is_some());
            self.grammars_seen
                .lock()
                .unwrap()
                .push(request.grammar_gbnf.clone());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("a scripted reply for every round")
        }

        async fn select_tool(
            &self,
            _session_id: &str,
            _messages: &[ChatMessage],
            _specs: &[ToolSpec],
        ) -> Option<(String, Envelope)> {
            self.selection.clone()
        }

        async fn execute(
            &self,
            _workspace: &Path,
            name: &str,
            arguments: &Value,
        ) -> Result<String, ToolError> {
            self.calls
                .lock()
                .unwrap()
                .push((name.to_owned(), arguments.clone()));
            match &self.tool_result {
                Ok(text) => Ok(text.clone()),
                Err(message) => Err(ToolError::Workspace(WorkspaceError::NotAFile {
                    path: format!("{message}:{name}"),
                })),
            }
        }

        async fn audit(&self, record: ToolAudit<'_>) {
            assert_eq!(record.session_id, "sess-1");
            self.audits
                .lock()
                .unwrap()
                .push((record.name.to_owned(), record.result.is_ok()));
        }
    }

    fn specs() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "read_file".into(),
                description: String::new(),
                parameters: json!({ "type": "object" }),
            },
            ToolSpec {
                name: "kb_search".into(),
                description: String::new(),
                parameters: json!({ "type": "object" }),
            },
        ]
    }

    fn request() -> GenerateRequest {
        GenerateRequest {
            session_id: "sess-1".into(),
            model_id: "m".into(),
            messages: vec![ChatMessage {
                role: "user".into(),
                content: "hi".into(),
            }],
            sampling: None,
            grammar_gbnf: String::new(),
            chat_template_override: String::new(),
        }
    }

    fn options() -> AgentOptions {
        AgentOptions {
            workspace: PathBuf::from("/sandbox"),
            ..AgentOptions::default()
        }
    }

    #[tokio::test]
    async fn plain_text_reply_passes_through_finish_and_skips_zero_usage() {
        let mut host = MockHost::with_replies(&["just an answer"]);
        host.replies.get_mut().unwrap()[0].as_mut().unwrap().usage = None;
        host.replies.get_mut().unwrap()[0].as_mut().unwrap().finish = FinishReason::Length;

        let outcome = run_agent_loop(&host, &mut request(), &specs(), &options(), None)
            .await
            .unwrap();
        assert_eq!(outcome.text, "just an answer");
        assert_eq!(outcome.finish, FinishReason::Length);
        assert_eq!(outcome.usage, None);
        assert!(outcome.tool_calls.is_none());
        assert!(host.audit_summary().is_empty());
    }

    #[tokio::test]
    async fn tool_round_executes_feeds_back_and_accumulates_usage() {
        let host = MockHost::with_replies(&[
            r#"{"action":"tool","name":"read_file","arguments":{"path":"a.txt"}}"#,
            r#"{"action":"final","content":"读完了"}"#,
        ]);
        let mut req = request();
        let outcome = run_agent_loop(&host, &mut req, &specs(), &options(), None)
            .await
            .unwrap();

        assert_eq!(outcome.text, "读完了");
        assert_eq!(outcome.finish, FinishReason::Stop);
        let usage = outcome.usage.unwrap();
        assert_eq!((usage.prompt_tokens, usage.completion_tokens), (20, 10));
        assert_eq!(
            host.calls(),
            vec![("read_file".to_owned(), json!({ "path": "a.txt" }))]
        );
        assert_eq!(host.audit_summary(), vec![("read_file".to_owned(), true)]);
        assert_eq!(req.messages.len(), 3);
        assert_eq!(req.messages[1].role, "assistant");
        assert_eq!(req.messages[2].role, "user");
        assert!(req.messages[2].content.contains("文件内容"));
    }

    #[tokio::test]
    async fn max_rounds_clamps_to_one_and_last_call_is_not_executed() {
        let host = MockHost::with_replies(&[
            r#"{"action":"tool","name":"read_file","arguments":{"path":"a.txt"}}"#,
        ]);
        let mut opts = options();
        opts.max_rounds = 0;
        let mut req = request();
        let outcome = run_agent_loop(&host, &mut req, &specs(), &opts, None)
            .await
            .unwrap();

        assert_eq!(outcome.finish, FinishReason::ToolCalls);
        let calls = outcome.tool_calls.unwrap();
        assert_eq!(calls[0].function.name, "read_file");
        assert!(
            host.calls().is_empty(),
            "last call must not run on the host"
        );
        assert!(host.audit_summary().is_empty());
        assert_eq!(req.messages.len(), 1, "unexecuted call is not appended");
    }

    #[tokio::test]
    async fn unknown_and_denied_tools_skip_handler_but_continue_and_audit() {
        let host = MockHost::with_replies(&[
            r#"{"action":"tool","name":"missing","arguments":{}}"#,
            r#"{"action":"tool","name":"kb_search","arguments":{}}"#,
            r#"{"action":"final","content":"done"}"#,
        ]);
        let mut opts = options();
        opts.policy = ToolPolicy::new(Vec::new(), vec!["kb_search".into()]);
        let mut req = request();
        let outcome = run_agent_loop(&host, &mut req, &specs(), &opts, None)
            .await
            .unwrap();

        assert_eq!(outcome.text, "done");
        assert!(
            host.calls().is_empty(),
            "neither tool may reach the handler"
        );
        assert_eq!(
            host.audit_summary(),
            vec![
                ("missing".to_owned(), false),
                ("kb_search".to_owned(), false)
            ]
        );
        assert!(req.messages[2].content.contains("unknown tool"));
        assert!(req.messages[4].content.contains("not permitted"));
    }

    #[tokio::test]
    async fn handler_failure_is_formatted_for_the_model() {
        let mut host = MockHost::with_replies(&[
            r#"{"action":"tool","name":"read_file","arguments":{}}"#,
            r#"{"action":"final","content":"handled"}"#,
        ]);
        host.tool_result = Err("not-a-file".into());
        let mut req = request();
        let outcome = run_agent_loop(&host, &mut req, &specs(), &options(), None)
            .await
            .unwrap();

        assert_eq!(outcome.text, "handled");
        assert_eq!(host.audit_summary(), vec![("read_file".to_owned(), false)]);
        assert!(req.messages[2].content.contains("工具执行失败："));
    }

    #[tokio::test]
    async fn cascade_only_runs_for_auto_and_permitted_known_tools() {
        let mut host = MockHost::with_replies(&[r#"{"action":"final","content":"ok"}"#]);
        host.selection = Some((
            "env".into(),
            Envelope::ToolCall {
                name: "read_file".into(),
                arguments: json!({ "path": "a" }),
            },
        ));
        let mut req = request();
        run_agent_loop(&host, &mut req, &specs(), &options(), None)
            .await
            .unwrap();
        assert_eq!(host.calls().len(), 1);
        assert_eq!(req.messages.len(), 3);

        // Skipped for forced Function choice, unknown selection, and Final.
        for (choice, selection) in [
            (
                ToolChoice::Function("kb_search".into()),
                host.selection.clone(),
            ),
            (
                ToolChoice::Auto,
                Some((
                    "env".into(),
                    Envelope::ToolCall {
                        name: "nope".into(),
                        arguments: json!({}),
                    },
                )),
            ),
            (
                ToolChoice::Auto,
                Some(("env".into(), Envelope::Final("ignore me".into()))),
            ),
        ] {
            let mut host = MockHost::with_replies(&[r#"{"action":"final","content":"ok"}"#]);
            host.selection = selection;
            let mut opts = options();
            opts.tool_choice = choice;
            let mut req = request();
            run_agent_loop(&host, &mut req, &specs(), &opts, None)
                .await
                .unwrap();
            assert!(host.calls().is_empty());
            assert_eq!(req.messages.len(), 1);
        }

        // Denied by policy: never executes even when selector picks a known tool.
        let mut host = MockHost::with_replies(&[r#"{"action":"final","content":"ok"}"#]);
        host.selection = Some((
            "env".into(),
            Envelope::ToolCall {
                name: "read_file".into(),
                arguments: json!({}),
            },
        ));
        let mut opts = options();
        opts.policy = ToolPolicy::new(Vec::new(), vec!["read_file".into()]);
        let mut req = request();
        run_agent_loop(&host, &mut req, &specs(), &opts, None)
            .await
            .unwrap();
        assert!(host.calls().is_empty());
        assert_eq!(req.messages.len(), 1);
    }

    #[tokio::test]
    async fn stop_sequences_are_forwarded_and_chat_errors_propagate() {
        let host = MockHost::with_replies(&[r#"{"action":"final","content":"ok"}"#]);
        let mut opts = options();
        opts.stop = Some(Stop::Many(vec!["\n\n".into()]));
        let mut req = request();
        run_agent_loop(&host, &mut req, &specs(), &opts, None)
            .await
            .unwrap();
        assert_eq!(*host.stops_seen.lock().unwrap(), vec![true]);

        let failing = MockHost::with_replies(&[]);
        failing
            .replies
            .lock()
            .unwrap()
            .push_back(Err(ChatError::Timeout));
        let err = run_agent_loop(&failing, &mut request(), &specs(), &options(), None)
            .await
            .unwrap_err();
        assert!(matches!(err, ChatError::Timeout));
    }

    #[tokio::test]
    async fn required_tool_choice_grammar_relaxes_after_first_tool_round() {
        let specs = specs();
        for choice in [
            ToolChoice::Required,
            ToolChoice::Function("read_file".into()),
        ] {
            let host = MockHost::with_replies(&[
                r#"{"action":"tool","name":"read_file","arguments":{"path":"a"}}"#,
                r#"{"action":"final","content":"done"}"#,
            ]);
            let mut opts = options();
            opts.tool_choice = choice.clone();
            let mut req = request();
            req.grammar_gbnf = grammar::tool_envelope_grammar(&specs, &choice);

            let outcome = run_agent_loop(&host, &mut req, &specs, &opts, None)
                .await
                .unwrap();
            assert_eq!(outcome.text, "done");
            let grammars = host.grammars_seen.lock().unwrap();
            assert!(grammars[0].contains("root ::= tool-call"));
            assert!(grammars[1].contains("root ::= final | tool-call"));
            if let ToolChoice::Function(name) = &choice {
                assert!(
                    !grammars[1].contains("kb_search"),
                    "forced name stays restricted"
                );
                assert!(grammars[1].contains(name));
            }
        }
    }

    #[test]
    fn tool_error_preserves_domain_error_chain() {
        let io_err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let err = ToolError::Workspace(WorkspaceError::OpenPath {
            path: "secret.txt".to_owned(),
            source: io_err,
        });
        assert_eq!(err.to_string(), "cannot open \"secret.txt\": denied");
        // Transparent variants pass the chain through to the underlying `io::Error`.
        let root = std::error::Error::source(&err).expect("io error is exposed");
        assert_eq!(
            root.downcast_ref::<std::io::Error>().map(|err| err.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );

        let mcp: ToolError = crate::agent::mcp::McpError::Closed.into();
        assert_eq!(mcp.to_string(), "MCP server closed the connection");
    }
}
