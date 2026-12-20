//! Account reports are scoped to the connected app server's account and user.
//! Every report uses the view's captured end date until refresh replaces the session.

use super::models::AccountAnalyticsGrouping as Grouping;
use super::models::AccountAnalyticsReport as Report;
use super::models::AccountKind;
use super::report_data::AnalyticsData;
use crate::app_server_session::account;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::Account;
use codex_app_server_protocol::AccountRoutingOverride;
use codex_app_server_protocol::AuthMode;
use codex_app_server_protocol::GetAccountRateLimitsParams;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::WorkspaceRouting;
use codex_backend_client::AnalyticsReport;
use codex_backend_client::Client;
use codex_backend_client::RequestError;
use codex_http_client::HttpClientFactory;
use codex_protocol::account::PlanType;
use std::collections::HashMap;
#[cfg(test)]
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::OnceCell;

const UNAVAILABLE: &str = "Analytics is unavailable for this connection.";
const PLAN_ERROR: &str = "Couldn't load account plan. Press R to retry Analytics.";
const CHANGED: &str = "Account changed. Press R to refresh Analytics.";

pub(super) struct Live {
    pub(super) identity_invalidated: std::sync::atomic::AtomicBool,
    server: AppServerRequestHandle,
    http: HttpClientFactory,
    end_date: chrono::NaiveDate,
    session: OnceCell<Session>,
    token_models: std::sync::RwLock<Vec<String>>,
    attributed_usage: std::sync::atomic::AtomicBool,
}

pub(super) struct Session {
    pub(super) kind: AccountKind,
    server: AppServerRequestHandle,
    client: Client,
    user_id: String,
    routing: WorkspaceRouting,
    email: Option<String>,
    pub(super) plan: PlanType,
    credit_groups: Vec<usize>,
    cache: Mutex<HashMap<(AnalyticsReport, String, String), AnalyticsData>>,
}

fn request_id() -> RequestId {
    RequestId::String(uuid::Uuid::new_v4().to_string())
}

// The server owns sign-in and refresh. Never store a bearer in the report cache.
async fn token(server: &AppServerRequestHandle, refresh: bool) -> Option<String> {
    let status = account::read_auth_status_with_token(server, refresh)
        .await
        .ok()?;
    let (AuthMode::Chatgpt | AuthMode::ChatgptAuthTokens) = status.auth_method? else {
        return None;
    };
    status.auth_token.filter(|t| !t.trim().is_empty())
}

impl Session {
    async fn is_current(&self) -> bool {
        account::read_account(&self.server, request_id())
            .await
            .is_ok_and(|account| {
                account.user_id.as_ref() == Some(&self.user_id)
                    && account.workspace_routing.as_ref() == Some(&self.routing)
                    && matches!(account.account, Some(Account::Chatgpt { .. }))
            })
    }

    pub(super) async fn request<T, F>(&self, send: impl Fn(Client) -> F) -> Result<T, RequestError>
    where
        F: std::future::Future<Output = Result<T, RequestError>>,
    {
        if !self.is_current().await {
            return Err(anyhow::anyhow!(CHANGED).into());
        }
        let bearer = token(&self.server, /*refresh*/ false)
            .await
            .ok_or_else(|| anyhow::anyhow!(UNAVAILABLE))?;
        let client = self.client.clone().with_bearer_token(bearer.clone())?;
        let result = send(client).await;
        if result.as_ref().is_err_and(RequestError::is_unauthorized)
            && let Some(fresh) = token(&self.server, /*refresh*/ true).await
            && fresh != bearer
            && let Ok(client) = self.client.clone().with_bearer_token(fresh)
        {
            return send(client).await;
        }
        result
    }
}

impl Live {
    pub(super) fn new(
        server: AppServerRequestHandle,
        http: HttpClientFactory,
        end_date: chrono::NaiveDate,
    ) -> Self {
        Self {
            identity_invalidated: std::sync::atomic::AtomicBool::new(/*v*/ false),
            server,
            http,
            end_date,
            session: OnceCell::new(),
            token_models: std::sync::RwLock::new(Vec::new()),
            attributed_usage: std::sync::atomic::AtomicBool::new(/*v*/ true),
        }
    }

    pub(super) fn account_label(&self) -> Option<String> {
        self.session.get()?.email.clone()
    }

    pub(super) fn credit_groups(&self) -> &[usize] {
        self.session
            .get()
            .map_or(&[0], |session| &session.credit_groups)
    }

    pub(super) fn attributed_usage(&self) -> bool {
        self.attributed_usage
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn token_models(&self) -> Vec<String> {
        self.token_models
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    // Only open a view if the connected server permits direct bearer requests.
    async fn report_client(&self, routing: &WorkspaceRouting) -> Option<Client> {
        let origin = &routing.backend_origin;
        let url = url::Url::parse(origin).ok()?;
        let host = url.host_str()?;
        let trusted = (url.scheme() == "https"
            && url.port().is_none()
            && codex_http_client::is_allowed_chatgpt_host(host))
            || (cfg!(test) && url.scheme() == "http" && host == "127.0.0.1");
        let workspace = &routing.chatgpt_account_id;
        if !trusted
            || url.origin().ascii_serialization() != *origin
            || routing.account_routing_override != AccountRoutingOverride::NoConstraint
            || workspace.trim().is_empty()
            || http::HeaderValue::from_str(workspace).is_err()
        {
            return None;
        }
        token(&self.server, /*refresh*/ false).await?;
        Some(
            Client::new_without_redirects(format!("{origin}/backend-api"), self.http.clone())
                .with_chatgpt_account_id(workspace),
        )
    }

    pub(super) async fn session(&self) -> Result<&Session, String> {
        self.session
            .get_or_try_init(|| async {
                let response = account::read_account(&self.server, request_id())
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                let Some(Account::Chatgpt { email, .. }) = response.account else {
                    return Err(UNAVAILABLE.into());
                };
                let user_id = response
                    .user_id
                    .filter(|id| !id.trim().is_empty())
                    .ok_or(UNAVAILABLE)?;
                let routing = response.workspace_routing.ok_or(UNAVAILABLE)?;
                let client = self.report_client(&routing).await.ok_or(UNAVAILABLE)?;
                let usage = account::read_rate_limits(
                    &self.server,
                    request_id(),
                    Some(GetAccountRateLimitsParams {
                        exclude_reset_credit_details: true,
                        ..Default::default()
                    }),
                )
                .await
                .map_err(|_| PLAN_ERROR)?;
                if usage
                    .account_id
                    .is_some_and(|id| id != routing.chatgpt_account_id)
                {
                    return Err(PLAN_ERROR.into());
                }
                let plan = usage.rate_limits.plan_type.ok_or(PLAN_ERROR)?;
                let credit_groups = Grouping::credit_groupings(Some(plan))
                    .iter()
                    .filter_map(|group| {
                        super::data::GROUPINGS
                            .iter()
                            .position(|candidate| candidate == group)
                    })
                    .collect();
                Ok(Session {
                    kind: AccountKind::from(Some(plan)),
                    credit_groups,
                    server: self.server.clone(),
                    client,
                    routing,
                    user_id,
                    email,
                    plan,
                    cache: Mutex::new(HashMap::new()),
                })
            })
            .await
    }

    /// Every report shares the same privacy boundary, including cached report loads.
    pub(super) async fn ensure_identity(&self) -> Result<(), String> {
        let identity = match self.session().await {
            Ok(session) if session.is_current().await => Ok(()),
            Ok(_) => Err(CHANGED.into()),
            Err(error) => Err(error),
        };
        if identity.is_err() {
            self.identity_invalidated
                .store(/*val*/ true, std::sync::atomic::Ordering::Relaxed);
        }
        identity
    }

    pub(super) async fn plan_history(&self) -> Result<Option<super::plan::Report>, String> {
        let session = self.session().await?;
        if session.kind != AccountKind::Consumer {
            return Ok(None);
        }
        let history = session
            .request(|client| async move { client.get_plan_limit_history().await })
            .await;
        self.ensure_identity().await?;
        history
            .map_err(request_error)?
            .map(super::plan::Report::parse)
            .transpose()
            .map(Option::flatten)
    }

    pub(super) async fn history(
        &self,
        report: Report,
        days: u32,
        grouping: Grouping,
    ) -> Result<Option<super::models::AccountAnalyticsHistory>, String> {
        self.filtered_history(report, days, grouping, /*model_filter*/ None)
            .await
    }

    pub(super) async fn filtered_history(
        &self,
        report: Report,
        days: u32,
        grouping: Grouping,
        model_filter: Option<&str>,
    ) -> Result<Option<super::models::AccountAnalyticsHistory>, String> {
        let end = self.end_date;
        let start = days
            .checked_sub(/*rhs*/ 1)
            .and_then(|offset| end.checked_sub_days(chrono::Days::new(u64::from(offset))))
            .ok_or("Invalid analytics date range.")?;
        let session = self.session().await?;
        let enterprise_tokens = report == Report::Usage
            && matches!(
                session.kind,
                AccountKind::Enterprise | AccountKind::Business
            );
        let grouping =
            if enterprise_tokens && !matches!(grouping, Grouping::Model | Grouping::TokenType) {
                Grouping::TokenType
            } else {
                grouping
            };
        let route = route(report, grouping, Some(session.plan)).ok_or_else(|| {
            "This credit breakdown is not supported for this account type.".to_string()
        })?;
        // Credit events have no range parameters. Other grouping changes reuse the same payload.
        let key = if route == AnalyticsReport::Credits {
            (route, String::new(), String::new())
        } else {
            (route, start.to_string(), end.to_string())
        };
        let cached = session.cache.lock().await.get(&key).cloned();
        let response = if let Some(response) = cached {
            Ok(response)
        } else {
            session
                .request(|client| {
                    let (_, start, end) = key.clone();
                    async move { client.get_account_analytics(route, &start, &end).await }
                })
                .await
                .map(AnalyticsData::from)
        };
        self.ensure_identity().await?;
        let response = response.map_err(request_error)?;
        let history = (|| {
            if enterprise_tokens {
                let models = super::tokens::history(response.clone(), Grouping::Model, start, end)?;
                *self
                    .token_models
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    super::render::categories(&models)
                        .into_iter()
                        .map(|model| model.key)
                        .collect();
                super::tokens::filtered_history(
                    response.clone(),
                    grouping,
                    start,
                    end,
                    model_filter,
                )
                .map(Some)
            } else {
                let grouping = if report == Report::Usage {
                    let attributed =
                        super::normalize::has_complete_attribution(&response, start, end)?;
                    self.attributed_usage
                        .store(attributed, std::sync::atomic::Ordering::Relaxed);
                    if !attributed && matches!(grouping, Grouping::Feature | Grouping::TaskStart) {
                        Grouping::Surface
                    } else {
                        grouping
                    }
                } else {
                    grouping
                };
                super::normalize::history(response.clone(), report, grouping, start, end)
            }
        })();
        let mut cache = session.cache.lock().await;
        if history.is_ok() {
            cache.insert(key, response);
        } else {
            cache.remove(&key);
        }
        history
    }
}

// Account type selects billing semantics, never activity-report eligibility.
fn route(report: Report, grouping: Grouping, plan: Option<PlanType>) -> Option<AnalyticsReport> {
    let kind = AccountKind::from(plan);
    let enterprise = kind == AccountKind::Enterprise;
    Some(match report {
        Report::Usage if enterprise => AnalyticsReport::EnterpriseTokens,
        Report::Usage if kind == AccountKind::Business => AnalyticsReport::WorkspaceCredits,
        Report::Usage => AnalyticsReport::Usage,
        Report::Messages => AnalyticsReport::Messages,
        Report::Credits if !Grouping::credit_groupings(plan).contains(&grouping) => return None,
        Report::Credits if enterprise => AnalyticsReport::EnterpriseCredits {
            breakdown: match grouping {
                Grouping::Surface => "product",
                Grouping::Model => "model",
                Grouping::Speed => "speed",
                Grouping::Reasoning => "reasoning_effort",
                Grouping::Feature | Grouping::TaskStart | Grouping::TokenType => return None,
            },
        },
        Report::Credits if kind == AccountKind::Business => AnalyticsReport::WorkspaceCredits,
        Report::Credits => AnalyticsReport::Credits,
        Report::Plugins => AnalyticsReport::Plugins {
            limit: if enterprise { 8 } else { 10 },
        },
        Report::Skills => AnalyticsReport::Skills {
            limit: if enterprise { 6 } else { 10 },
        },
    })
}

pub(super) fn request_error(error: RequestError) -> String {
    match error.status().map(|status| status.as_u16()) {
        Some(401) => "Sign in again to load this report.",
        Some(403) => "Access denied for this report.",
        Some(404) => "This report endpoint is unavailable. Press R to retry.",
        _ => "Report request failed. Press R to retry.",
    }
    .into()
}

#[cfg(test)]
#[path = "client_tests.rs"]
pub(super) mod tests;

#[cfg(test)]
#[path = "connection_tests.rs"]
pub(super) mod connection_tests;

#[cfg(test)]
#[path = "account_plan_tests.rs"]
mod account_plan_tests;
