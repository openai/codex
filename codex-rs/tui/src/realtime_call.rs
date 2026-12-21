//! Negotiate media with the local user's credentials, sharing their runtime across TUI calls.

use crate::app_command::RealtimeSdp;
use crate::legacy_core::config::Config;
use codex_api::RealtimeCallClient;
use codex_api::RealtimeEventParser;
use codex_api::RealtimeSessionConfig;
use codex_api::RealtimeSessionMode;
use codex_api::build_realtime_thread_headers;
use codex_app_server_client::CloudRequestHandle;
use codex_app_server_protocol::Thread;
use codex_config::config_toml::RealtimeWsMode;
use codex_features::Feature;
use codex_login::default_client::ClientRedirectPolicy;
use codex_login::default_client::add_originator_header;
use codex_login::default_client::originator;
use codex_model_provider::LocalProviderAuth;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::resolve_request;
use codex_model_provider_info::ModelProviderInfo;
use codex_prompts::prepare_realtime_backend_prompt;
use codex_protocol::protocol::RealtimeOutputModality;
use color_eyre::eyre::Result;
use color_eyre::eyre::ensure;
use color_eyre::eyre::eyre;
use http::HeaderValue;
use uuid::Uuid;

#[path = "live_call.rs"]
mod live_call;
pub(crate) use live_call::LiveCall;

/// Keep the local credential owner and its runtime across voice calls.
#[derive(Default)]
pub(crate) struct Client {
    auth: LocalProviderAuth,
}

/// Bind Cloud calls to the account and destination of their owning connection.
pub(crate) enum CallBackend<'a> {
    Local,
    LocalLive(LiveCall),
    Cloud(&'a CloudRequestHandle),
}

pub(crate) struct CreatedCall {
    pub(crate) live_call: Option<LiveCall>,
    pub(crate) call_id: String,
    pub(crate) voice_session_id: Uuid,
    pub(crate) answer_sdp: RealtimeSdp,
}

impl std::fmt::Debug for CreatedCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedCall").finish_non_exhaustive()
    }
}

impl Client {
    pub(crate) async fn voice_provider(&self, config: &Config) -> Result<SharedModelProvider> {
        let root = config
            .chatgpt_base_url
            .trim_end_matches('/')
            .trim_end_matches("/backend-api");
        self.provider_at(config, format!("{root}/backend-api/codex"))
            .await
    }

    async fn provider_at(&self, config: &Config, base_url: String) -> Result<SharedModelProvider> {
        let info = ModelProviderInfo {
            env_http_headers: None,
            ..ModelProviderInfo::create_openai_provider(Some(base_url))
        };
        let runtime_auth_mode = config
            .features
            .enabled(Feature::RuntimeAgentInstances)
            .then_some(config.runtime_auth_mode);
        let provider = self
            .auth
            .model_provider(info, config.auth_config(), runtime_auth_mode)
            .await?;
        ensure!(
            provider
                .auth()
                .await
                .is_some_and(|auth| auth.is_chatgpt_auth()),
            "Sign in with ChatGPT to use voice chat."
        );
        Ok(provider)
    }

    pub(crate) async fn create(
        &self,
        config: &Config,
        backend: CallBackend<'_>,
        thread: &Thread,
        offer: String,
    ) -> Result<CreatedCall> {
        ensure!(
            config.realtime.session_type == RealtimeWsMode::Conversational,
            "AVAS realtime calls require conversational realtime"
        );
        let mut cloud_config;
        let config = if matches!(backend, CallBackend::Cloud(_)) {
            // Cloud thread identifiers and SDP must stay on the first-party destination.
            cloud_config = config.clone();
            cloud_config.chatgpt_base_url =
                codex_model_provider::DEFAULT_CHATGPT_BASE_URL.to_string();
            &cloud_config
        } else {
            config
        };
        let provider = if let CallBackend::LocalLive(live_call) = &backend {
            self.provider_at(config, live_call.gateway.clone()).await?
        } else {
            self.voice_provider(config).await?
        };
        let mut factory = config.http_client_factory();
        if matches!(backend, CallBackend::Cloud(_)) {
            let policy = factory.network_policy().clone().for_current_account();
            factory = factory.with_network_policy(policy);
        }
        let mut request = resolve_request(
            provider.as_ref(),
            /*scope*/ None,
            /*routing*/ None,
            factory,
        )
        .await?;
        if let CallBackend::Cloud(cloud) = backend {
            // Bind the actual request credential to the connection that owns the thread.
            let auth = request
                .auth
                .as_ref()
                .filter(|auth| auth.is_chatgpt_auth() && !auth.is_fedramp_account())
                .ok_or_else(|| eyre!("Sign in with ChatGPT to use voice with Cloud."))?;
            let account_id = auth
                .get_account_id()
                .ok_or_else(|| eyre!("Sign in with ChatGPT to use voice with Cloud."))?;
            ensure!(
                cloud
                    .matches_voice_login(&account_id, &auth.get_token()?)
                    .await,
                "The Cloud account changed. Reopen Codex to use voice."
            );
        }
        request.redirect_policy = ClientRedirectPolicy::Reject;
        let voice_session_id = Uuid::new_v4();
        let mut headers = build_realtime_thread_headers(
            thread.session_id.clone(),
            thread.id.clone(),
            thread.thread_source.clone().map(Into::into),
        );
        headers.insert("x-session-id", HeaderValue::from_str(&thread.id)?);
        headers.insert(
            "voice-session-id",
            HeaderValue::from_str(&voice_session_id.to_string())?,
        );
        add_originator_header(&mut headers, &originator().value);
        if let CallBackend::LocalLive(live_call) = backend {
            // Core needs the account ID to attach the observer after this one-shot offer.
            ensure!(
                request.auth.as_ref().is_some_and(|auth| {
                    auth.is_chatgpt_auth() && auth.get_account_id().is_some()
                }),
                "Sign in with ChatGPT to use voice chat."
            );
            // A lost answer may still have allocated a call. Never replay this offer.
            request.api_provider.retry.max_attempts = 0;
            let transport = request.http_transport("voice/connections")?;
            let call = RealtimeCallClient::new(transport, request.api_provider, request.api_auth)
                .create_local_voice(offer, &thread.id, live_call::MODEL, headers)
                .await?;
            return Ok(CreatedCall {
                call_id: call.call_id,
                voice_session_id,
                answer_sdp: call.sdp.into(),
                live_call: Some(live_call),
            });
        }
        let transport = request.http_transport("realtime/calls")?;
        headers.insert("openai-alpha", HeaderValue::from_static("quicksilver=v2"));
        let session = RealtimeSessionConfig {
            instructions: prepare_realtime_backend_prompt(
                /*prompt*/ None,
                config.experimental_realtime_ws_backend_prompt.clone(),
            ),
            initial_items: Vec::new(),
            delegation_ack_filler: None,
            model: None,
            session_id: None,
            event_parser: RealtimeEventParser::FramelessBidi,
            session_mode: RealtimeSessionMode::Conversational,
            output_modality: RealtimeOutputModality::Audio,
        };
        let call = RealtimeCallClient::new(transport, request.api_provider, request.api_auth)
            .create_with_session_and_headers(offer, session, headers)
            .await?;
        Ok(CreatedCall {
            live_call: None,
            call_id: call.call_id,
            voice_session_id,
            answer_sdp: call.sdp.into(),
        })
    }
}

#[cfg(test)]
#[path = "realtime_call_tests.rs"]
mod tests;
