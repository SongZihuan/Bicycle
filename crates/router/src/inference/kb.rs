//! Bridge between the standalone `bicycle-kb` crate and router inference.

use std::{sync::Arc, time::Duration};

use bicycle_kb::service::{
    KbContext, KbGeneration, KbHost, KbPumpEvent, KbRouteDecision, KbRouteError, KbServiceConfig,
    KbUpstreamError,
};
use bicycle_protocol::v1::{ChatMessage, EmbedRequest, GenerateRequest, SamplingParams};
use tokio::sync::OwnedMutexGuard;

use crate::{
    api::errors::chat_error_parts,
    control::nodes::worker_link::Generation,
    conversations::service::SessionRuntimes,
    inference::{
        InferenceContext,
        chat::{self, ChatError, PumpEvent},
        embeddings::{EmbedError, dispatch_embed},
        routing,
    },
    state::AppState,
};

/// Running worker generation adapted to [`KbGeneration`].
pub struct RouterKbGeneration {
    generation: Generation,
}

impl KbGeneration for RouterKbGeneration {
    async fn next_event(&mut self, timeout: Duration) -> KbPumpEvent {
        match chat::next_event(&mut self.generation, timeout).await {
            PumpEvent::Started { prompt_tokens } => KbPumpEvent::Started { prompt_tokens },
            PumpEvent::Token(token) => KbPumpEvent::Token(token),
            PumpEvent::Finished { usage, .. } => KbPumpEvent::Finished { usage },
            PumpEvent::Failed { code, message } => KbPumpEvent::Failed { code, message },
            PumpEvent::Timeout => KbPumpEvent::Timeout,
            PumpEvent::Disconnected => KbPumpEvent::Disconnected,
        }
    }
}

/// [`KbHost`] implementation backed by the router's worker pool and model repo.
pub struct RouterKbHost {
    inference: InferenceContext,
    runtimes: SessionRuntimes,
}

impl KbHost for RouterKbHost {
    type Generation = RouterKbGeneration;
    type SessionGuard = OwnedMutexGuard<()>;

    fn has_model(&self, model: &str) -> bool {
        self.inference.repo.get(model).is_some()
    }

    fn has_embedding_model(&self, model: &str) -> bool {
        self.inference
            .repo
            .get(model)
            .is_some_and(|manifest| manifest.is_embedding())
    }

    async fn resolve_auto(&self, query: &str) -> Result<Option<KbRouteDecision>, KbRouteError> {
        match routing::resolve(&self.inference, query, routing::AUTO_MODEL).await {
            Ok(Some(decision)) => {
                tracing::info!(
                    target: "bicycle::routing",
                    intent = %decision.intent,
                    model = %decision.model,
                    classifier = decision.classifier,
                    classifier_ms = decision.classifier_ms,
                    "routed KB query"
                );
                Ok(Some(KbRouteDecision {
                    model: decision.model,
                    device: decision.device,
                }))
            }
            Ok(None) => Ok(None),
            Err(err) => Err(KbRouteError(err.to_string())),
        }
    }

    async fn try_lock_session(&self, session_id: &str) -> Option<Self::SessionGuard> {
        self.runtimes.try_lock(session_id).await
    }

    async fn embed(
        &self,
        model: &str,
        inputs: Vec<String>,
    ) -> Result<Vec<Vec<f32>>, KbUpstreamError> {
        let request = EmbedRequest {
            model_id: model.to_owned(),
            inputs,
        };
        let response = dispatch_embed(&self.inference, &request)
            .await
            .map_err(|err: EmbedError| chat_error_to_upstream(ChatError::from(err)))?;
        let mut frames = response.embeddings;
        frames.sort_by_key(|frame| frame.index);
        Ok(frames.into_iter().map(|frame| frame.vector).collect())
    }

    async fn start_chat(
        &self,
        session_id: &str,
        model: &str,
        messages: Vec<ChatMessage>,
        sampling: SamplingParams,
        preferred_device: Option<String>,
    ) -> Result<Self::Generation, KbUpstreamError> {
        let worker_request = GenerateRequest {
            session_id: session_id.to_owned(),
            model_id: model.to_owned(),
            messages,
            sampling: Some(sampling),
            grammar_gbnf: String::new(),
            chat_template_override: String::new(),
        };
        let dispatched = chat::dispatch_chat_with(
            &self.inference,
            session_id,
            &worker_request,
            preferred_device.as_deref(),
        )
        .await
        .map_err(chat_error_to_upstream)?;
        Ok(RouterKbGeneration {
            generation: dispatched.generation,
        })
    }
}

fn chat_error_to_upstream(err: ChatError) -> KbUpstreamError {
    let (status, kind, message, param, code) = chat_error_parts(err);
    KbUpstreamError {
        status: status.as_u16(),
        kind: kind.to_owned(),
        message,
        param: param.map(str::to_owned),
        code: code.map(str::to_owned),
    }
}

/// Assemble a [`KbContext`] for one KB operation.
pub fn context_from_state(state: &AppState) -> KbContext<RouterKbHost> {
    let api = &state.config.api;
    KbContext {
        config: KbServiceConfig {
            default_max_tokens: api.default_max_tokens,
            top_p: api.sampling.top_p,
            top_k: api.sampling.top_k,
            repeat_penalty: api.sampling.repeat_penalty,
            ttft_timeout: Duration::from_secs(api.ttft_timeout_secs),
            token_timeout: Duration::from_secs(api.token_timeout_secs),
            auto_model: routing::AUTO_MODEL.to_owned(),
        },
        kb: state.kb.clone(),
        host: Arc::new(RouterKbHost {
            inference: state.inference(),
            runtimes: state.runtimes.clone(),
        }),
    }
}
