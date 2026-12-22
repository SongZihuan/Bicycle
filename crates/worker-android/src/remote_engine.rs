//! `Engine` implementation that forwards to the `:llm` process.
//!
//! The runner lives in the app process. Every engine operation crosses JNI
//! into [`LlmBridge`] (Kotlin), which does the AIDL call. Generation is
//! driven as a queue of JSON events so the runner thread never blocks on
//! Binder: `startGenerate` returns immediately, `pollEvent` drains tokens.

use std::sync::atomic::{AtomicBool, Ordering};

use bicycle_protocol::{config::LoadConfig, v1::FinishReason};
use bicycle_worker_core::engine::{
    Engine, EngineError, EngineToken, GenStart, GenStats, GenerateInput,
};
use jni::{
    JNIEnv, JavaVM,
    objects::{GlobalRef, JObject, JString, JValue, JValueOwned},
};

use crate::wire::WireGenerate;

/// How long one `pollEvent` waits before the abort flag is checked again.
const POLL_TIMEOUT_MS: i32 = 1000;

pub struct RemoteEngine {
    jvm: JavaVM,
    bridge: GlobalRef,
    active: Option<String>,
}

// SAFETY: JavaVM and GlobalRef are thread-safe references; the engine is only
// used from the runner thread and attaches it to the JVM on demand.
unsafe impl Send for RemoteEngine {}

impl RemoteEngine {
    pub fn new(env: &mut JNIEnv, bridge: &JObject) -> Result<Self, jni::errors::Error> {
        let jvm = env.get_java_vm()?;
        let bridge = env.new_global_ref(bridge)?;
        Ok(Self {
            jvm,
            bridge,
            active: None,
        })
    }

    fn env(&self) -> Result<JNIEnv<'_>, EngineError> {
        self.jvm
            .attach_current_thread_permanently()
            .map_err(|err| EngineError::Other(format!("jni attach: {err}")))
    }
}

fn jni_err(err: jni::errors::Error) -> EngineError {
    EngineError::Other(format!("llm bridge: {err}"))
}

/// Call a bridge method, clearing a pending Java exception so later JNI calls
/// on this thread keep working.
fn call<'local>(
    env: &mut JNIEnv<'local>,
    object: &JObject<'local>,
    name: &str,
    signature: &str,
    args: &[JValue<'local, '_>],
) -> Result<JValueOwned<'local>, EngineError> {
    match env.call_method(object, name, signature, args) {
        Ok(value) => Ok(value),
        Err(err) => {
            // Extract the Java message, then clear the pending exception so
            // later JNI calls on this thread keep working.
            let throwable = env.exception_occurred().ok();
            let _ = env.exception_clear();
            let detail = throwable
                .and_then(|throwable| {
                    env.call_method(throwable, "toString", "()Ljava/lang/String;", &[])
                        .ok()
                })
                .and_then(|value| value.l().ok())
                .map(|value| {
                    let value: JString = value.into();
                    env.get_string(&value)
                        .map(|value| value.into())
                        .unwrap_or_default()
                });
            Err(EngineError::Other(format!(
                "llm bridge: {}",
                detail.unwrap_or_else(|| err.to_string())
            )))
        }
    }
}

impl Engine for RemoteEngine {
    fn load(&mut self, model_id: &str, config: &LoadConfig) -> Result<(), EngineError> {
        let mut env = self.env()?;
        let model = env.new_string(model_id).map_err(jni_err)?;
        let model: &JObject = &model;
        call(
            &mut env,
            &self.bridge,
            "load",
            "(Ljava/lang/String;I)V",
            &[JValue::Object(model), JValue::Int(config.n_ctx as i32)],
        )?
        .v()
        .map_err(jni_err)?;
        self.active = Some(model_id.to_owned());
        Ok(())
    }

    fn warmup(&mut self) -> Result<(), EngineError> {
        let mut env = self.env()?;
        call(&mut env, &self.bridge, "warmup", "()V", &[])?
            .v()
            .map_err(jni_err)
    }

    fn unload(&mut self) {
        if let Ok(mut env) = self.env() {
            let _ = call(&mut env, &self.bridge, "unload", "()V", &[]);
        }
        self.active = None;
    }

    fn generate(
        &mut self,
        input: GenerateInput<'_>,
        abort: &AtomicBool,
        on_start: &mut dyn FnMut(GenStart),
        on_token: &mut dyn FnMut(EngineToken) -> bool,
    ) -> Result<GenStats, EngineError> {
        let mut env = self.env()?;
        let request = serde_json::to_string(&WireGenerate::from_input(&input))
            .map_err(|err| EngineError::Other(err.to_string()))?;
        let request = env.new_string(request).map_err(jni_err)?;
        let request: &JObject = &request;
        let handle = call(
            &mut env,
            &self.bridge,
            "startGenerate",
            "(Ljava/lang/String;)J",
            &[JValue::Object(request)],
        )?
        .j()
        .map_err(jni_err)?;

        let result = loop {
            if abort.load(Ordering::Relaxed) {
                let _ = call(
                    &mut env,
                    &self.bridge,
                    "stop",
                    "(J)V",
                    &[JValue::Long(handle)],
                );
                break Err(EngineError::Cancelled);
            }

            let event = call(
                &mut env,
                &self.bridge,
                "pollEvent",
                "(JI)Ljava/lang/String;",
                &[JValue::Long(handle), JValue::Int(POLL_TIMEOUT_MS)],
            )?
            .l()
            .map_err(jni_err)?;
            if event.is_null() {
                continue;
            }
            let event: JString = event.into();
            let event: String = env.get_string(&event).map_err(jni_err)?.into();
            let event: serde_json::Value = serde_json::from_str(&event)
                .map_err(|err| EngineError::Other(format!("llm event: {err}")))?;

            match event["type"].as_str().unwrap_or_default() {
                "started" => {
                    on_start(GenStart {
                        prompt_tokens: event["prompt_tokens"].as_u64().unwrap_or(0) as u32,
                        reused_tokens: event["reused_tokens"].as_u64().unwrap_or(0) as u32,
                    });
                }
                "token" => {
                    let text = event["text"].as_str().unwrap_or_default().to_owned();
                    let token_id = event["token_id"].as_u64().unwrap_or(0) as u32;
                    if !text.is_empty() && !on_token(EngineToken { token_id, text }) {
                        let _ = call(
                            &mut env,
                            &self.bridge,
                            "stop",
                            "(J)V",
                            &[JValue::Long(handle)],
                        );
                        break Err(EngineError::Cancelled);
                    }
                }
                "done" => {
                    break Ok(GenStats {
                        prompt_tokens: event["prompt_tokens"].as_u64().unwrap_or(0) as u32,
                        completion_tokens: event["completion_tokens"].as_u64().unwrap_or(0) as u32,
                        ttft_ms: event["ttft_ms"].as_f64().unwrap_or(0.0),
                        decode_ms: event["decode_ms"].as_f64().unwrap_or(0.0),
                        finish_reason: FinishReason::try_from(
                            event["finish_reason"].as_i64().unwrap_or(0) as i32,
                        )
                        .unwrap_or(FinishReason::Error),
                    });
                }
                "error" => {
                    let code = event["code"].as_str().unwrap_or("internal");
                    let message = event["message"]
                        .as_str()
                        .unwrap_or("llm engine error")
                        .to_owned();
                    break Err(match code {
                        "cancelled" => EngineError::Cancelled,
                        "context_overflow" => EngineError::ContextOverflow {
                            prompt_tokens: event["prompt_tokens"].as_u64().unwrap_or(0) as u32,
                            n_ctx: event["n_ctx"].as_u64().unwrap_or(0) as u32,
                        },
                        "model_not_present" => EngineError::ModelMissing(input.model_id.to_owned()),
                        "invalid_grammar" => EngineError::InvalidGrammar,
                        _ => EngineError::Other(message),
                    });
                }
                other => {
                    break Err(EngineError::Other(format!("unknown llm event {other:?}")));
                }
            }
        };

        let _ = call(
            &mut env,
            &self.bridge,
            "release",
            "(J)V",
            &[JValue::Long(handle)],
        );
        result
    }

    fn active_model(&self) -> Option<&str> {
        self.active.as_deref()
    }

    fn sync_external_model(&mut self, active_model: Option<String>) {
        self.active = active_model;
    }
}
