use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use anyhow::Result;
use anyhow::anyhow;
use codex_config::McpHttpHeadersHelper;
use codex_exec_server::ExecServerError;
use codex_exec_server::HttpClient;
use codex_exec_server::HttpHeader;
use codex_exec_server::HttpRedirectPolicy;
use codex_exec_server::HttpRequestParams;
use codex_exec_server::HttpRequestResponse;
use codex_exec_server::HttpResponseBodyStream;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use http::HeaderMap;
use tokio::time::Instant;
use url::Origin;
use url::Url;

use crate::utils::create_env_for_mcp_server;
use crate::www_authenticate::insufficient_scope_challenge;

type CachedHeaders = Shared<BoxFuture<'static, std::result::Result<Arc<HeaderMap>, Arc<str>>>>;

struct HttpHeadersProvider {
    server_origin: Origin,
    helper: McpHttpHeadersHelper,
    cwd: PathBuf,
    cache: Mutex<HeadersCache>,
}

struct HeadersCache {
    // Identifies a cohort of rejected requests, not a credential version. Advance even after
    // failed or unchanged refreshes so concurrent rejections share one helper invocation.
    refresh_epoch: u64,
    current: CachedHeaders,
    refresh: Option<CachedHeaders>,
}

struct RequestHeaders {
    refresh_epoch: u64,
    values: Arc<HeaderMap>,
}

struct HttpHeadersClient {
    inner: Arc<dyn HttpClient>,
    provider: HttpHeadersProvider,
}

impl HttpHeadersProvider {
    fn new(server_url: &str, helper: &McpHttpHeadersHelper, cwd: PathBuf) -> Result<Self> {
        if helper.env_vars.is_some() {
            anyhow::ensure!(
                is_absolute_helper_executable(&helper.command),
                "MCP HTTP headers helper with http_headers_helper_env_vars requires {}",
                if cfg!(windows) {
                    "an absolute .exe path on Windows"
                } else {
                    "an absolute executable path"
                }
            );
        }
        let cached = Self::helper_attempt(helper.clone(), cwd.clone());
        Ok(Self {
            server_origin: Url::parse(server_url)?.origin(),
            helper: helper.clone(),
            cwd,
            cache: Mutex::new(HeadersCache {
                refresh_epoch: 0,
                current: cached,
                refresh: None,
            }),
        })
    }

    fn helper_attempt(helper: McpHttpHeadersHelper, cwd: PathBuf) -> CachedHeaders {
        async move {
            // Keep helper cleanup running after caller cancellation; dropping the set aborts it.
            let mut tasks = tokio::task::JoinSet::new();
            tasks.spawn(async move {
                run_helper(&helper, &cwd)
                    .await
                    .map(Arc::new)
                    .map_err(|error| Arc::<str>::from(error.to_string()))
            });
            tasks
                .join_next()
                .await
                .ok_or_else(|| Arc::<str>::from("MCP HTTP headers helper task was unavailable"))?
                .map_err(|_| Arc::<str>::from("MCP HTTP headers helper task failed"))?
        }
        .boxed()
        .shared()
    }

    async fn headers(&self) -> Result<RequestHeaders, ExecServerError> {
        let (refresh_epoch, current) = {
            let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            (cache.refresh_epoch, cache.current.clone())
        };
        current
            .await
            .map(|values| RequestHeaders {
                refresh_epoch,
                values,
            })
            .map_err(|error| ExecServerError::HttpRequest(error.to_string()))
    }

    async fn refresh(&self, rejected_epoch: u64) -> Result<Arc<HeaderMap>, ExecServerError> {
        let attempt = {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if cache.refresh_epoch != rejected_epoch {
                cache.current.clone()
            } else {
                cache
                    .refresh
                    .get_or_insert_with(|| {
                        Self::helper_attempt(self.helper.clone(), self.cwd.clone())
                    })
                    .clone()
            }
        };
        let result = attempt.clone().await;
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if cache.refresh_epoch == rejected_epoch
            && cache
                .refresh
                .as_ref()
                .is_some_and(|refresh| refresh.ptr_eq(&attempt))
        {
            cache.refresh_epoch = rejected_epoch.saturating_add(/*rhs*/ 1);
            if result.is_ok() {
                cache.current = attempt;
            }
            cache.refresh = None;
        }
        result.map_err(|error| ExecServerError::HttpRequest(error.to_string()))
    }
}

/// Refreshes helper headers once after a same-origin POST returns 401/403, retrying only
/// when helper-provided values change. OAuth challenges survive failed or unchanged refreshes.
/// Helper Authorization is used only when the request has no explicit bearer/OAuth credential.
/// The helper is a short-lived process; independently managed daemons remain caller-owned.
pub fn with_http_headers_helper(
    inner: Arc<dyn HttpClient>,
    server_url: &str,
    helper: &McpHttpHeadersHelper,
    cwd: PathBuf,
) -> Result<Arc<dyn HttpClient>> {
    let provider = HttpHeadersProvider::new(server_url, helper, cwd)?;
    Ok(Arc::new(HttpHeadersClient { inner, provider }))
}

impl HttpHeadersClient {
    async fn prepare_request(
        &self,
        params: HttpRequestParams,
    ) -> Result<(HttpRequestParams, Option<RequestHeaders>, Option<Instant>), ExecServerError> {
        let Ok(url) = Url::parse(&params.url) else {
            return Ok((params, None, None));
        };
        if self.provider.server_origin != url.origin() {
            return Ok((params, None, None));
        }

        let deadline = params
            .timeout_ms
            .map(|timeout_ms| Instant::now() + Duration::from_millis(timeout_ms));
        let headers = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, self.provider.headers())
                .await
                .map_err(|_| {
                    ExecServerError::HttpRequest("HTTP request timed out".to_string())
                })??,
            None => self.provider.headers().await?,
        };
        let params = self.apply_headers(params, &headers.values, deadline)?;
        Ok((params, Some(headers), deadline))
    }

    fn apply_headers(
        &self,
        mut params: HttpRequestParams,
        headers: &HeaderMap,
        deadline: Option<Instant>,
    ) -> Result<HttpRequestParams, ExecServerError> {
        // TODO: Follow same-origin redirects once later hops cannot leak helper headers.
        params.redirect_policy = HttpRedirectPolicy::Stop;
        for (name, value) in headers {
            // Explicit bearer tokens, MCP OAuth and token-endpoint client authentication win.
            if name == http::header::AUTHORIZATION
                && params
                    .headers
                    .iter()
                    .any(|header| header.name.eq_ignore_ascii_case("authorization"))
            {
                continue;
            }
            params
                .headers
                .retain(|header| !header.name.eq_ignore_ascii_case(name.as_str()));
            params.headers.push(HttpHeader {
                name: name.to_string(),
                value: std::str::from_utf8(value.as_bytes())
                    .map_err(|error| ExecServerError::HttpRequest(error.to_string()))?
                    .to_string(),
                value_env_var: None,
            });
        }
        if let Some(deadline) = deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            params.timeout_ms = Some(
                u64::try_from(remaining.as_millis())
                    .unwrap_or(u64::MAX)
                    .max(1),
            );
        }
        Ok(params)
    }

    fn reject_proxy_authorization_redirect(
        response: &HttpRequestResponse,
    ) -> Result<(), ExecServerError> {
        if (300..400).contains(&response.status)
            && response
                .headers
                .iter()
                .any(|header| header.name.eq_ignore_ascii_case("location"))
        {
            return Err(ExecServerError::HttpRequest(
                "MCP HTTP redirect cannot safely replay Proxy-Authorization credentials"
                    .to_string(),
            ));
        }
        Ok(())
    }

    async fn retry_request(
        &self,
        params: HttpRequestParams,
        rejected: RequestHeaders,
        deadline: Option<Instant>,
        response: &HttpRequestResponse,
    ) -> Option<HttpRequestParams> {
        if !matches!(response.status, 401 | 403)
            || response.status == 403 && insufficient_scope_challenge(&response.headers).is_some()
        {
            return None;
        }
        // A rejection may be an OAuth challenge, so preserve it if the helper cannot improve it.
        let refreshed = match deadline {
            Some(deadline) => {
                tokio::time::timeout_at(deadline, self.provider.refresh(rejected.refresh_epoch))
                    .await
                    .ok()?
                    .ok()?
            }
            None => self.provider.refresh(rejected.refresh_epoch).await.ok()?,
        };
        // Header names are user-defined. Compare effective helper values, excluding an
        // Authorization that would be overridden, without treating JSON key order as a change.
        let explicit_authorization = params
            .headers
            .iter()
            .any(|header| header.name.eq_ignore_ascii_case("authorization"));
        let differs = |left: &HeaderMap, right: &HeaderMap| {
            left.iter().any(|(name, value)| {
                (!explicit_authorization || name != http::header::AUTHORIZATION)
                    && right.get(name) != Some(value)
            })
        };
        if !differs(&rejected.values, &refreshed) && !differs(&refreshed, &rejected.values) {
            return None;
        }
        self.apply_headers(params, &refreshed, deadline).ok()
    }

    async fn request<'a, T>(
        &'a self,
        params: HttpRequestParams,
        send: impl Fn(HttpRequestParams) -> BoxFuture<'a, Result<T, ExecServerError>>,
        response_headers: impl Fn(&T) -> &HttpRequestResponse,
    ) -> Result<T, ExecServerError> {
        // OAuth validates redirect responses itself; only intercept MCP replay.
        let mcp_redirect_was_stopped = params.redirect_policy == HttpRedirectPolicy::Stop
            && !params.request_id.starts_with("oauth-request-");
        let original_headers = params
            .method
            .eq_ignore_ascii_case("POST")
            .then(|| params.headers.clone());
        let (params, headers, deadline) = self.prepare_request(params).await?;
        let original = original_headers
            .filter(|_| headers.is_some())
            .map(|headers| {
                let mut original = params.clone();
                original.headers = headers;
                original
            });
        let needs_redirect_check = |params: &HttpRequestParams| {
            mcp_redirect_was_stopped
                && Url::parse(&params.url).is_ok_and(|url| url.scheme() == "http")
                && params
                    .headers
                    .iter()
                    .any(|header| header.name.eq_ignore_ascii_case("proxy-authorization"))
        };
        let prevent_proxy_authorization_redirect = needs_redirect_check(&params);
        let response = send(params).await?;
        if prevent_proxy_authorization_redirect {
            Self::reject_proxy_authorization_redirect(response_headers(&response))?;
        }
        if let (Some(original), Some(headers)) = (original, headers)
            && let Some(retry) = self
                .retry_request(original, headers, deadline, response_headers(&response))
                .await
        {
            drop(response);
            let prevent_proxy_authorization_redirect = needs_redirect_check(&retry);
            let response = send(retry).await?;
            if prevent_proxy_authorization_redirect {
                Self::reject_proxy_authorization_redirect(response_headers(&response))?;
            }
            return Ok(response);
        }
        Ok(response)
    }
}

impl HttpClient for HttpHeadersClient {
    fn http_request(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        self.request(
            params,
            |params| self.inner.http_request(params),
            |response| response,
        )
        .boxed()
    }

    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        self.request(
            params,
            |params| self.inner.http_request_stream(params),
            |response| &response.0,
        )
        .boxed()
    }
}

fn is_absolute_helper_executable(command: &str) -> bool {
    // Match the literal suffix checked by Rust's Windows process launcher.
    Path::new(command).is_absolute()
        && (!cfg!(windows)
            || command
                .rsplit_once('.')
                .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("exe")))
}

async fn run_helper(helper: &McpHttpHeadersHelper, cwd: &Path) -> Result<HeaderMap> {
    let command = helper.command.as_str();
    let mut process = if helper.env_vars.is_some() {
        codex_http_headers_helper::executable_command(command)
    } else {
        codex_http_headers_helper::shell_command(command)
    };
    process
        .current_dir(cwd)
        .env_clear()
        .envs(create_env_for_mcp_server(
            /*extra_env*/ None,
            helper.env_vars.as_deref().unwrap_or_default(),
        )?);
    let headers = codex_http_headers_helper::run(process)
        .await
        .map_err(|err| anyhow!("MCP HTTP {err}"))?;
    for name in headers.keys() {
        // Helper values replace same-name configured headers, except explicit Authorization.
        // Google IAP uses Proxy-Authorization alongside application Authorization. For HTTPS MCP
        // URLs it is sent through the forward-proxy tunnel to IAP, not used as CONNECT auth.
        if matches!(
            name.as_str(),
            "accept"
                | "connection"
                | "content-encoding"
                | "content-length"
                | "content-type"
                | "host"
                | "keep-alive"
                | "last-event-id"
                | "mcp-protocol-version"
                | "mcp-session-id"
                | "origin"
                | "proxy-connection"
                | "referer"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
        ) {
            return Err(anyhow!(
                "MCP HTTP headers helper returned a reserved header"
            ));
        }
    }
    Ok(headers)
}

#[cfg(test)]
#[path = "http_headers_tests.rs"]
mod tests;
