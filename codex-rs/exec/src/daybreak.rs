//! Resolve the cyber treatment for an exec turn from the connected server's catalog.

use crate::RequestIdSequencer;
use codex_app_server_client::AppServerClient;
use codex_app_server_protocol::Account;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::CyberAccessProgram;
use codex_app_server_protocol::ExperimentalFeatureListParams;
use codex_app_server_protocol::ExperimentalFeatureListResponse;
use codex_app_server_protocol::GetAccountParams;
use codex_app_server_protocol::GetAccountResponse;
use codex_app_server_protocol::ModelListParams;
use codex_app_server_protocol::ModelListResponse;
use codex_core::config::Config;
use codex_features::Feature;
use codex_model_provider_info::ModelProviderInfo;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::protocol::SessionConfiguredEvent;

pub(crate) async fn program_for_turn(
    config: &Config,
    client: &AppServerClient,
    request_ids: &mut RequestIdSequencer,
    session: &SessionConfiguredEvent,
    enabled: bool,
) -> anyhow::Result<Option<CyberAccessProgram>> {
    let model = session.model.as_str();
    let provider_id = &session.model_provider_id;
    let provider = config.model_providers.get(provider_id);
    if !provider.is_some_and(|provider| provider.supports_cyber_access_programs(provider_id)) {
        anyhow::ensure!(
            !enabled,
            "Daybreak requires a model provider with Cyber access program support"
        );
        return Ok(None);
    }

    // Command-backed providers authenticate model requests without an OpenAI account/read identity.
    let command_auth = provider.is_some_and(ModelProviderInfo::has_command_auth);
    if enabled && !command_auth {
        anyhow::ensure!(
            matches!(
                read_account(client, request_ids).await?,
                Some(Account::Chatgpt { .. } | Account::ApiKey { .. })
            ),
            "Daybreak requires a signed-in ChatGPT account or an OpenAI API key"
        );
    }

    let mut cursor = None;
    loop {
        let result = client
            .request_typed::<ModelListResponse>(ClientRequest::ModelList {
                request_id: request_ids.next(),
                params: ModelListParams {
                    cursor,
                    limit: None,
                    include_hidden: Some(true),
                    model_provider: None,
                },
            })
            .await;
        let Ok(result) = result else {
            return Ok(None);
        };
        if let Some(selected) = result.data.into_iter().find(|entry| entry.model == model) {
            let programs = selected
                .available_access_programs
                .map(ModelAccessPrograms::from)
                .filter(|programs| !programs.cyber.is_empty());
            let Some(programs) = programs else {
                return Ok(None);
            };
            if enabled {
                return programs
                    .daybreak()
                    .map(|program| Some(program.into()))
                    .ok_or_else(|| anyhow::anyhow!("Daybreak is unavailable for model {model}; turn it off or choose a compatible model"));
            }
            let Some(standard) = programs.standard() else {
                return Ok(None);
            };
            // Resume can restore a project with a different API-key forwarding policy.
            if command_auth && session.cwd != config.cwd {
                let forwarding = client
                    .request_typed::<ExperimentalFeatureListResponse>(
                        ClientRequest::ExperimentalFeatureList {
                            request_id: request_ids.next(),
                            params: ExperimentalFeatureListParams {
                                thread_id: Some(session.thread_id.to_string()),
                                ..Default::default()
                            },
                        },
                    )
                    .await
                    .is_ok_and(|response| {
                        response.data.iter().any(|feature| {
                            feature.name == Feature::ApiKeyCyberAccessPrograms.key()
                                && feature.enabled
                        })
                    });
                return Ok(forwarding.then_some(standard.into()));
            }
            let eligible = match read_account(client, request_ids).await.unwrap_or(None) {
                Some(Account::Chatgpt { .. }) => true,
                Some(Account::ApiKey { .. }) => {
                    config.features.enabled(Feature::ApiKeyCyberAccessPrograms)
                }
                Some(Account::AmazonBedrock { .. } | Account::Gcp {}) | None => {
                    command_auth && config.features.enabled(Feature::ApiKeyCyberAccessPrograms)
                }
            };
            return Ok(eligible.then_some(standard.into()));
        }
        match result.next_cursor {
            Some(next) => cursor = Some(next),
            None => {
                // Preserve automatic treatment for explicit model IDs absent from the catalog.
                return Ok(None);
            }
        }
    }
}

async fn read_account(
    client: &AppServerClient,
    request_ids: &mut RequestIdSequencer,
) -> anyhow::Result<Option<Account>> {
    let account = client
        .request_typed::<GetAccountResponse>(ClientRequest::GetAccount {
            request_id: request_ids.next(),
            params: GetAccountParams {
                refresh_token: false,
            },
        })
        .await
        .map_err(|error| {
            anyhow::anyhow!("Daybreak account availability could not be determined: {error}")
        })?;
    Ok(account.account)
}
