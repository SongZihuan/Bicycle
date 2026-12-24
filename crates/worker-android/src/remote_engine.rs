//! `Engine` implementation that forwards to the `:llm` process.
//!
//! The runner lives in the app process. Every engine operation crosses JNI
//! into [`LlmBridge`] (Kotlin), which does the AIDL call. Generation is
//! driven as a queue of JSON events so the runner thread never blocks on
//! Binder: `startGenerate` returns immediately, `pollEvent` drains tokens.

use std::sync::atomic::{AtomicBool, Ordering};

use bicycle_protocol::{
    config::{KvType, LoadConfig},
    v1::{FinishReason, InferenceParams},
};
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

/// Router `LoadConfig` overrides forwarded to `LlmBridge.load`, using the same
/// keys as `EnginePrefs.optionsJson` (`Engine::load` passes only non-zero or
/// explicitly set options; app tuning fills the rest).
fn override_options_json(config: &LoadConfig) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    if config.n_threads > 0 {
        map.insert("n_threads".into(), config.n_threads.into());
    }
    if config.n_gpu_layers > 0 {
        map.insert("n_gpu_layers".into(), config.n_gpu_layers.into());
    }
    let kv_type = match config.kv_type {
        KvType::Unspecified => None,
        KvType::F16 => Some("f16"),
        KvType::Q8_0 => Some("q8_0"),
        KvType::Q4_0 => Some("q4_0"),
    };
    if let Some(kv_type) = kv_type {
        map.insert("kv_type".into(), kv_type.into());
    }
    let load_mode = if config.use_mlock && config.use_mmap {
        Some("mmap_mlock")
    } else if config.use_mlock {
        Some("mlock")
    } else if config.use_mmap {
        Some("mmap")
    } else {
        None
    };
    if let Some(load_mode) = load_mode {
        map.insert("load_mode".into(), load_mode.into());
    }
    serde_json::Value::Object(map)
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
        let overrides = override_options_json(config).to_string();
        let overrides = env.new_string(overrides).map_err(jni_err)?;
        let overrides: &JObject = &overrides;
        call(
            &mut env,
            &self.bridge,
            "load",
            "(Ljava/lang/String;ILjava/lang/String;)V",
            &[
                JValue::Object(model),
                JValue::Int(config.n_ctx as i32),
                JValue::Object(overrides),
            ],
        )?
        .v()
        .map_err(jni_err)?;
        self.active = Some(model_id.to_owned());
        Ok(())
    }

    fn resolved_params(&self) -> Option<InferenceParams> {
        let mut env = self.env().ok()?;
        let value = call(
            &mut env,
            &self.bridge,
            "currentEngineConfig",
            "()Ljava/lang/String;",
            &[],
        )
        .ok()?;
        let obj = value.l().ok()?;
        let text: JString = obj.into();
        let json: String = env.get_string(&text).ok()?.into();
        crate::parse_inference_params(&json)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn override_json_only_sets_explicit_router_options() {
        let empty = override_options_json(&LoadConfig::no_overrides());
        assert_eq!(empty, serde_json::json!({}));

        let custom = override_options_json(&LoadConfig {
            n_ctx: 4096,
            n_threads: 4,
            n_gpu_layers: 0,
            kv_type: KvType::Q4_0,
            use_mmap: true,
            use_mlock: true,
        });
        assert_eq!(custom["n_threads"], 4);
        assert_eq!(custom["kv_type"], "q4_0");
        assert_eq!(custom["load_mode"], "mmap_mlock");
        assert!(custom.get("n_gpu_layers").is_none());
        // n_ctx travels as its own positional argument to LlmBridge.load.
        assert!(custom.get("n_ctx").is_none());
    }
}
