use super::*;
use crate::ModelsManagerConfig;
use crate::cache::FileModelsCache;
use crate::cache::ModelsCache;
use crate::cache::ModelsCacheEntry;
use crate::cache::ModelsCacheError;
use crate::cache::ModelsCacheFuture;
use chrono::Utc;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use codex_login::AuthCredentialsStoreMode;
use codex_login::AuthKeyringBackendKind;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::ExternalAuth;
use codex_login::ExternalAuthRefreshContext;
use codex_login::TokenData;
use codex_protocol::auth::AuthMode;
use codex_protocol::error::CodexErr;
use codex_protocol::openai_models::DaybreakAvailability;
use codex_protocol::openai_models::ModelAccessPrograms;
use codex_protocol::openai_models::ModelOrigin;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::turn_input::CyberAccessProgram;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tempfile::tempdir;

#[path = "api_key_discovery_tests.rs"]
mod api_key_discovery_tests;

#[path = "cache_identity_tests.rs"]
mod cache_identity_tests;

#[path = "model_info_overrides_tests.rs"]
mod model_info_overrides_tests;

#[path = "catalog_origin_tests.rs"]
mod catalog_origin_tests;

const DEFAULT_HTTP_CLIENT_FACTORY: HttpClientFactory =
    HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault);

fn remote_model(slug: &str, display: &str, priority: i32) -> ModelInfo {
    remote_model_with_visibility(slug, display, priority, "list")
}

fn remote_model_with_visibility(
    slug: &str,
    display: &str,
    priority: i32,
    visibility: &str,
) -> ModelInfo {
    serde_json::from_value(json!({
            "slug": slug,
            "display_name": display,
            "description": format!("{display} desc"),
            "default_reasoning_level": "medium",
            "supported_reasoning_levels": [{"effort": "low", "description": "low"}, {"effort": "medium", "description": "medium"}],
            "shell_type": "shell_command",
            "visibility": visibility,
            "minimal_client_version": [0, 1, 0],
            "supported_in_api": true,
            "priority": priority,
            "upgrade": null,
            "model_messages": {
                "instructions_template": "base instructions",
                "approvals": null,
                "auto_review": null,
                "permissions": null
            },
            "support_verbosity": false,
            "default_verbosity": null,
            "apply_patch_tool_type": null,
            "truncation_policy": {"mode": "bytes", "limit": 10_000},
            "supports_image_detail_original": false,
            "context_window": 272_000,
            "max_context_window": 272_000,
            "experimental_supported_tools": [],
        }))
        .expect("valid model")
}

fn assert_models_contain(actual: &[ModelInfo], expected: &[ModelInfo]) {
    for model in expected {
        assert!(
            actual.iter().any(|candidate| candidate.slug == model.slug),
            "expected model {} in cached list",
            model.slug
        );
    }
}

#[derive(Debug, Default)]
struct TestModelsEndpoint {
    has_command_auth: bool,
    supports_gateway_catalog: bool,
    uses_codex_backend: bool,
    responses: Mutex<VecDeque<CoreResult<Vec<ModelInfo>>>>,
    etag: Option<String>,
    fetch_count: AtomicUsize,
    observed_proxy_policy: Mutex<Option<OutboundProxyPolicy>>,
}

#[derive(Debug, Default)]
struct TestModelsCache {
    entry: Mutex<Option<ModelsCacheEntry>>,
    load_error: bool,
    store_error: bool,
    stored_entries: Mutex<Vec<ModelsCacheEntry>>,
}

impl TestModelsCache {
    fn with_entry(entry: ModelsCacheEntry) -> Arc<Self> {
        Arc::new(Self {
            entry: Mutex::new(Some(entry)),
            load_error: false,
            store_error: false,
            stored_entries: Mutex::new(Vec::new()),
        })
    }

    fn failing(load_error: bool, store_error: bool) -> Arc<Self> {
        Arc::new(Self {
            entry: Mutex::new(None),
            load_error,
            store_error,
            stored_entries: Mutex::new(Vec::new()),
        })
    }

    fn stored_entries(&self) -> Vec<ModelsCacheEntry> {
        self.stored_entries
            .lock()
            .expect("stored entries lock should not be poisoned")
            .clone()
    }
}

impl ModelsCache for TestModelsCache {
    fn load<'a>(
        &'a self,
        _client_version: &'a str,
    ) -> ModelsCacheFuture<'a, Result<Option<ModelsCacheEntry>, ModelsCacheError>> {
        Box::pin(async move {
            if self.load_error {
                return Err(ModelsCacheError::new("test load failure"));
            }
            Ok(self
                .entry
                .lock()
                .expect("cache entry lock should not be poisoned")
                .clone())
        })
    }

    fn store<'a>(
        &'a self,
        entry: &'a ModelsCacheEntry,
    ) -> ModelsCacheFuture<'a, Result<(), ModelsCacheError>> {
        Box::pin(async move {
            if self.store_error {
                return Err(ModelsCacheError::new("test store failure"));
            }
            *self.entry.lock().unwrap() = Some(entry.clone());
            self.stored_entries
                .lock()
                .expect("stored entries lock should not be poisoned")
                .push(entry.clone());
            Ok(())
        })
    }

    fn refresh_ttl<'a>(
        &'a self,
        _client_version: &'a str,
        _identity: &'a str,
        _etag: &'a str,
    ) -> ModelsCacheFuture<'a, Result<(), ModelsCacheError>> {
        Box::pin(async move {
            let refreshed = {
                let mut entry = self
                    .entry
                    .lock()
                    .expect("cache entry lock should not be poisoned");
                let entry = entry
                    .as_mut()
                    .ok_or_else(|| ModelsCacheError::new("cache not found"))?;
                entry.fetched_at = Utc::now();
                entry.clone()
            };
            self.store(&refreshed).await
        })
    }
}

impl TestModelsEndpoint {
    fn new(responses: Vec<Vec<ModelInfo>>) -> Arc<Self> {
        Arc::new(Self {
            uses_codex_backend: true,
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
            ..Self::default()
        })
    }

    fn without_refresh(responses: Vec<Vec<ModelInfo>>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
            ..Self::default()
        })
    }

    fn with_command_auth(responses: Vec<CoreResult<Vec<ModelInfo>>>) -> Arc<Self> {
        Arc::new(Self {
            has_command_auth: true,
            responses: Mutex::new(responses.into()),
            ..Self::default()
        })
    }

    fn fetch_count(&self) -> usize {
        self.fetch_count.load(Ordering::SeqCst)
    }

    fn observed_proxy_policy(&self) -> Option<OutboundProxyPolicy> {
        *self
            .observed_proxy_policy
            .lock()
            .expect("observed proxy policy lock should not be poisoned")
    }

    async fn list_models(&self) -> CoreResult<ModelsEndpointResponse> {
        self.fetch_count.fetch_add(1, Ordering::SeqCst);
        let models = self
            .responses
            .lock()
            .expect("responses lock should not be poisoned")
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()))?;
        Ok(ModelsEndpointResponse {
            models,
            etag: self.etag.clone(),
            identity: self.identity().expect("test endpoint identity"),
        })
    }
}

#[derive(Debug)]
struct TestExternalApiKeyAuth;

impl ExternalAuth for TestExternalApiKeyAuth {
    fn resolve(&self) -> codex_login::ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Ok(CodexAuth::from_api_key("test-external-api-key")) })
    }

    fn refresh(
        &self,
        _context: ExternalAuthRefreshContext,
    ) -> codex_login::ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Ok(CodexAuth::from_api_key("test-external-api-key")) })
    }
}

#[derive(Debug)]
struct TestUnresolvedExternalApiKeyAuth;

impl ExternalAuth for TestUnresolvedExternalApiKeyAuth {
    fn resolve(&self) -> codex_login::ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Err(std::io::Error::other("unresolved test auth")) })
    }

    fn refresh(
        &self,
        _context: ExternalAuthRefreshContext,
    ) -> codex_login::ExternalAuthFuture<'_, CodexAuth> {
        Box::pin(async { Err(std::io::Error::other("unresolved test auth")) })
    }
}

impl ModelsEndpointClient for TestModelsEndpoint {
    fn supports_api_key_models(&self) -> bool {
        true
    }

    fn supports_gateway_catalog(&self) -> bool {
        self.supports_gateway_catalog
    }

    fn identity(&self) -> Option<String> {
        Some("test-provider".to_string())
    }

    fn has_command_auth(&self) -> bool {
        self.has_command_auth
    }

    fn uses_codex_backend(&self) -> ModelsEndpointFuture<'_, bool> {
        Box::pin(async { self.uses_codex_backend })
    }

    fn list_models<'a>(
        &'a self,
        _client_version: &'a str,
        http_client_factory: HttpClientFactory,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsEndpointResponse>> {
        Box::pin(async move {
            *self
                .observed_proxy_policy
                .lock()
                .expect("observed proxy policy lock should not be poisoned") =
                Some(http_client_factory.outbound_proxy_policy());
            TestModelsEndpoint::list_models(self).await
        })
    }
}

fn openai_manager_for_tests(
    codex_home: std::path::PathBuf,
    endpoint_client: Arc<dyn ModelsEndpointClient>,
) -> OpenAiModelsManager {
    openai_manager_for_tests_with_auth(
        codex_home,
        endpoint_client,
        Some(AuthManager::from_auth_for_testing(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        )),
    )
}

fn openai_manager_for_tests_with_auth(
    codex_home: std::path::PathBuf,
    endpoint_client: Arc<dyn ModelsEndpointClient>,
    auth_manager: Option<Arc<AuthManager>>,
) -> OpenAiModelsManager {
    OpenAiModelsManager::new(codex_home, endpoint_client, auth_manager)
}

async fn mutate_file_cache_for_test<F>(codex_home: &Path, f: F)
where
    F: FnOnce(&mut ModelsCacheEntry),
{
    let client_version = crate::client_version_to_whole();
    let cache = FileModelsCache::new(codex_home.join(MODEL_CACHE_FILE), DEFAULT_MODEL_CACHE_TTL);
    let mut entry = cache
        .load(&client_version)
        .await
        .expect("cache load succeeds")
        .expect("cache entry exists");
    f(&mut entry);
    cache.store(&entry).await.expect("cache store succeeds");
}

fn static_manager_for_tests(model_catalog: ModelsResponse) -> StaticModelsManager {
    StaticModelsManager::new(
        /*auth_manager*/ None,
        model_catalog,
        ModelOrigin::ExplicitConfig,
    )
}

#[tokio::test]
async fn file_cache_implements_models_cache_contract() {
    let codex_home = tempdir().expect("temp dir");
    let cache = FileModelsCache::new(
        codex_home.path().join(MODEL_CACHE_FILE),
        DEFAULT_MODEL_CACHE_TTL,
    );
    let client_version = crate::client_version_to_whole();
    let entry = ModelsCacheEntry {
        identity: Some("test-provider".to_string()),
        fetched_at: Utc::now(),
        etag: Some("file-etag".to_string()),
        client_version: Some(client_version.clone()),
        models: vec![ModelInfo {
            available_access_programs: Some(ModelAccessPrograms {
                daybreak_availability: DaybreakAvailability::EnrollmentRequired,
                has_unknown_cyber_programs: false,
                cyber: vec![CyberAccessProgram::Standard],
            }),
            ..remote_model("file-cached", "File Cached", /*priority*/ 0)
        }],
    };

    cache.store(&entry).await.expect("cache store succeeds");

    assert_eq!(
        cache
            .load(&client_version)
            .await
            .expect("cache load succeeds"),
        Some(entry)
    );
}

#[tokio::test]
async fn file_cache_refresh_ttl_renews_expired_entry_without_serving_it_stale() {
    let codex_home = tempdir().expect("temp dir");
    let cache = FileModelsCache::new(
        codex_home.path().join(MODEL_CACHE_FILE),
        DEFAULT_MODEL_CACHE_TTL,
    );
    let client_version = crate::client_version_to_whole();
    let expired_at = Utc::now() - chrono::Duration::hours(1);
    let entry = ModelsCacheEntry {
        identity: Some("test-provider".to_string()),
        fetched_at: expired_at,
        etag: Some("expired-etag".to_string()),
        client_version: Some(client_version.clone()),
        models: vec![remote_model(
            "expired-file-cache",
            "Expired File Cache",
            /*priority*/ 0,
        )],
    };
    cache.store(&entry).await.expect("cache store succeeds");

    assert_eq!(
        cache
            .load(&client_version)
            .await
            .expect("cache load succeeds"),
        None,
        "an expired entry must not be returned before revalidation"
    );

    cache
        .refresh_ttl(
            &client_version,
            entry.identity.as_deref().unwrap(),
            entry.etag.as_deref().unwrap(),
        )
        .await
        .expect("TTL refresh succeeds");

    let refreshed = cache
        .load(&client_version)
        .await
        .expect("cache load succeeds")
        .expect("revalidated entry is fresh");
    assert!(refreshed.fetched_at > expired_at);
    let mut expected = entry;
    expected.fetched_at = refreshed.fetched_at;
    assert_eq!(refreshed, expected);
}

#[tokio::test]
async fn manager_without_cache_fetches_on_every_refresh() {
    let remote_models = vec![remote_model("remote", "Remote", /*priority*/ 0)];
    let endpoint = TestModelsEndpoint::new(vec![remote_models.clone(), remote_models.clone()]);
    let manager = OpenAiModelsManager::new_without_cache(
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        )),
    );

    let catalog = manager
        .raw_model_catalog(
            RefreshStrategy::OnlineIfUncached,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;
    let second_catalog = manager
        .raw_model_catalog(
            RefreshStrategy::OnlineIfUncached,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(catalog.models, remote_models);
    assert_eq!(second_catalog, catalog);
    assert_eq!(manager.get_remote_models().await, remote_models);
    assert_eq!(endpoint.fetch_count(), 2);
}

#[tokio::test]
async fn injected_cache_hit_avoids_remote_fetch() {
    let cached_models = vec![remote_model("cached", "Cached", /*priority*/ 0)];
    let cache = TestModelsCache::with_entry(ModelsCacheEntry {
        identity: Some("test-provider".to_string()),
        fetched_at: Utc::now(),
        etag: Some("cached-etag".to_string()),
        client_version: Some(crate::client_version_to_whole()),
        models: cached_models.clone(),
    });
    let endpoint = TestModelsEndpoint::new(vec![vec![remote_model(
        "remote", "Remote", /*priority*/ 0,
    )]]);
    let manager = OpenAiModelsManager::new_with_cache(
        cache,
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        )),
    );

    let catalog = manager
        .raw_model_catalog(
            RefreshStrategy::OnlineIfUncached,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(catalog.models, cached_models);
    assert_eq!(endpoint.fetch_count(), 0);
}

#[tokio::test]
async fn injected_cache_read_error_falls_back_and_persists_remote_models() {
    let remote_models = vec![remote_model("remote", "Remote", /*priority*/ 0)];
    let cache = TestModelsCache::failing(/*load_error*/ true, /*store_error*/ false);
    let endpoint = TestModelsEndpoint::new(vec![remote_models.clone()]);
    let manager = OpenAiModelsManager::new_with_cache(
        cache.clone(),
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        )),
    );

    let catalog = manager
        .raw_model_catalog(
            RefreshStrategy::OnlineIfUncached,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(catalog.models, remote_models);
    assert_eq!(endpoint.fetch_count(), 1);
    let stored_entries = cache.stored_entries();
    assert_eq!(
        stored_entries,
        vec![ModelsCacheEntry {
            identity: Some("test-provider".to_string()),
            fetched_at: stored_entries[0].fetched_at,
            etag: None,
            client_version: Some(crate::client_version_to_whole()),
            models: remote_models,
        }]
    );
}

#[tokio::test]
async fn injected_cache_write_error_does_not_fail_remote_refresh() {
    let remote_models = vec![remote_model("remote", "Remote", /*priority*/ 0)];
    let cache = TestModelsCache::failing(/*load_error*/ false, /*store_error*/ true);
    *cache.entry.lock().unwrap() = Some(ModelsCacheEntry {
        identity: Some("test-provider".to_string()),
        fetched_at: Utc::now(),
        etag: None,
        client_version: Some(crate::client_version_to_whole()),
        models: vec![remote_model("cached", "Cached", /*priority*/ 0)],
    });
    let endpoint = TestModelsEndpoint::new(vec![remote_models.clone()]);
    let manager = OpenAiModelsManager::new_with_cache(
        cache,
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        )),
    );

    let catalog = manager
        .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
        .await;

    assert_eq!(catalog.models, remote_models);
    manager
        .ensure_initialized(DEFAULT_HTTP_CLIENT_FACTORY)
        .await;
    assert_eq!(
        manager
            .model_catalog_with_origins(RefreshStrategy::InMemory, DEFAULT_HTTP_CLIENT_FACTORY)
            .await,
        remote_models
            .into_iter()
            .map(|model| CatalogModel {
                model: model.into(),
                origin: ModelOrigin::Provider,
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(endpoint.fetch_count(), 1);
}

#[tokio::test]
async fn initialization_retains_loaded_catalogs_including_empty_responses() {
    for models in [
        Vec::new(),
        vec![remote_model("remote", "Remote", /*priority*/ 0)],
    ] {
        let endpoint = TestModelsEndpoint::new(vec![models.clone()]);
        let manager = OpenAiModelsManager::with_settings(
            ModelCatalogSettings {
                skip_bundled_seed: true,
                ..Default::default()
            },
            endpoint.clone(),
            /*auth_manager*/ None,
        );
        assert!(manager.remote_models.read().await.entry.models.is_empty());
        let manager = manager.with_provider_catalog();
        manager
            .ensure_initialized(DEFAULT_HTTP_CLIENT_FACTORY)
            .await;
        manager
            .ensure_initialized(DEFAULT_HTTP_CLIENT_FACTORY)
            .await;
        assert_eq!(manager.get_remote_models().await, models);
        assert_eq!(endpoint.fetch_count(), 1);
    }
}

#[tokio::test]
async fn etag_hint_counts_one_outcome_per_comparison() -> Result<(), Box<dyn std::error::Error>> {
    use opentelemetry_sdk::metrics::data::AggregatedMetrics;
    use opentelemetry_sdk::metrics::data::MetricData;
    use opentelemetry_sdk::metrics::data::ScopeMetrics;

    // The metrics installation is process-wide. Isolate it from other manager tests under libtest.
    if std::env::var_os("CODEX_ETAG_METRICS_TEST_CHILD").is_none() {
        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                std::thread::current().name().unwrap(),
                "--nocapture",
            ])
            .env("CODEX_ETAG_METRICS_TEST_CHILD", "1")
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let metrics = codex_otel::install_global_metrics(codex_otel::MetricsClient::new(
        codex_otel::MetricsConfig::in_memory("test", "test", "1", Default::default())
            .with_runtime_reader(),
    )?);
    let endpoint = Arc::new(TestModelsEndpoint {
        uses_codex_backend: true,
        etag: Some("current".into()),
        responses: Mutex::new(vec![Ok(vec![]), Err(CodexErr::RequestTimeout)].into()),
        ..TestModelsEndpoint::default()
    });
    let manager =
        OpenAiModelsManager::new_without_cache(endpoint.clone(), /*auth_manager*/ None);

    // The first hint has no cached ETag. The fetch supplies the baseline for subsequent hints.
    apply_hint(&manager, EtagHint::Catalog("current".into())).await;
    apply_hint(&manager, EtagHint::Catalog("current".into())).await;
    assert_eq!(endpoint.fetch_count(), 1);
    apply_hint(&manager, EtagHint::Catalog("different".into())).await;
    assert_eq!(endpoint.fetch_count(), 2);

    // The comparison counts even when auth prevents a fetch. An equal ETag from another
    // identity is not comparable.
    let disabled = TestModelsEndpoint::without_refresh(vec![]);
    let manager =
        OpenAiModelsManager::new_without_cache(disabled.clone(), /*auth_manager*/ None);
    manager.remote_models.write().await.entry.etag = Some("old".into());
    apply_hint(&manager, EtagHint::Catalog("new".into())).await;
    manager.remote_models.write().await.entry.identity = Some("other-provider".into());
    apply_hint(&manager, EtagHint::Catalog("old".into())).await;
    assert_eq!(disabled.fetch_count(), 0);

    let snapshot = metrics.snapshot()?;
    let mut counts = Vec::new();
    for metric in snapshot.scope_metrics().flat_map(ScopeMetrics::metrics) {
        if metric.name() == "codex.remote_models.etag_hint"
            && let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data()
        {
            for point in sum.data_points() {
                let mut tags = point.attributes();
                let tag = tags.next().unwrap();
                assert_eq!(tag.key.as_str(), "result");
                assert!(tags.next().is_none());
                counts.push((tag.value.to_string(), point.value()));
            }
        }
    }
    counts.sort();
    assert_eq!(
        counts,
        vec![
            ("match".into(), 1),
            ("mismatch".into(), 2),
            ("no_baseline".into(), 2),
        ],
    );
    Ok(())
}

fn model_hint(slug: &str, etag: &str) -> EtagHint {
    EtagHint::Model {
        slug: slug.into(),
        etag: etag.into(),
    }
}

async fn apply_hint(manager: &OpenAiModelsManager, hint: EtagHint) {
    manager
        .refresh_if_new_etag(hint, DEFAULT_HTTP_CLIENT_FACTORY)
        .await;
}

#[tokio::test]
async fn model_etag_refreshes_changed_and_untagged_provider_rows() {
    let mut selected = remote_model("selected", "Selected", /*priority*/ 0);
    selected.model_etag = Some("old".into());
    let legacy = remote_model("legacy", "Legacy", /*priority*/ 1);
    let mut updated = selected.clone();
    updated.model_etag = Some("new".into());
    let mut tagged = legacy.clone();
    tagged.model_etag = Some("first".into());
    let first_refresh = vec![selected.clone(), tagged];
    let endpoint = TestModelsEndpoint::new(vec![first_refresh.clone(), vec![updated.clone()]]);
    let cache = TestModelsCache::with_entry(ModelsCacheEntry {
        identity: Some("test-provider".into()),
        fetched_at: Utc::now(),
        etag: Some("catalog".into()),
        client_version: Some(crate::client_version_to_whole()),
        models: vec![selected, legacy],
    });
    let manager = OpenAiModelsManager::new_with_cache(
        cache.clone(),
        endpoint.clone(),
        /*auth_manager*/ None,
    );
    manager
        .raw_model_catalog(
            RefreshStrategy::OnlineIfUncached,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;
    let bundled = load_remote_models_from_file().expect("bundled models should parse");
    for (slug, hint) in [
        ("selected", "old"),
        (bundled[0].slug.as_str(), "new"),
        ("absent", "new"),
        ("selected-test", "different-slug"),
        ("custom/selected", "different-slug"),
    ] {
        apply_hint(&manager, model_hint(slug, hint)).await;
    }
    assert_eq!(endpoint.fetch_count(), 0);
    assert_eq!(cache.stored_entries(), vec![]);
    manager.remote_models.write().await.entry.identity = Some("other".into());
    apply_hint(&manager, model_hint("selected", "new")).await;
    apply_hint(&manager, model_hint("legacy", "first")).await;
    assert_eq!(endpoint.fetch_count(), 0);
    manager.remote_models.write().await.entry.identity = Some("test-provider".into());
    for _ in 0..2 {
        apply_hint(&manager, model_hint("legacy", "first")).await;
    }
    assert_eq!(endpoint.fetch_count(), 1);
    assert_eq!(cache.stored_entries()[0].models, first_refresh);
    for _ in 0..2 {
        apply_hint(&manager, model_hint("selected", "new")).await;
    }
    assert_eq!(endpoint.fetch_count(), 2);
    assert_eq!(cache.stored_entries().len(), 2);
    assert_eq!(cache.stored_entries()[1].models, vec![updated]);
}

#[tokio::test]
async fn injected_cache_ttl_refresh_preserves_cached_payload() {
    let cached_models = vec![remote_model("cached", "Cached", /*priority*/ 0)];
    let cached_at = Utc::now() - chrono::Duration::minutes(1);
    let cache = TestModelsCache::with_entry(ModelsCacheEntry {
        identity: Some("test-provider".to_string()),
        fetched_at: cached_at,
        etag: Some("cached-etag".to_string()),
        client_version: Some(crate::client_version_to_whole()),
        models: cached_models.clone(),
    });
    let manager = OpenAiModelsManager::new_with_cache(
        cache.clone(),
        TestModelsEndpoint::new(Vec::new()),
        Some(AuthManager::from_auth_for_testing(CodexAuth::from_api_key(
            "test-api-key",
        ))),
    );
    manager.set_api_key_model_discovery_enabled(/*enabled*/ true);

    manager
        .raw_model_catalog(
            RefreshStrategy::OnlineIfUncached,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;
    apply_hint(&manager, EtagHint::Catalog("cached-etag".into())).await;

    let stored_entries = cache.stored_entries();
    assert_eq!(stored_entries.len(), 1);
    assert!(stored_entries[0].fetched_at > cached_at);
    assert_eq!(stored_entries[0].etag.as_deref(), Some("cached-etag"));
    assert_eq!(
        stored_entries[0].client_version,
        Some(crate::client_version_to_whole())
    );
    assert_eq!(stored_entries[0].models, cached_models);
}

async fn chatgpt_auth_tokens_for_tests(codex_home: &Path) -> CodexAuth {
    let auth_dot_json = codex_login::AuthDotJson {
        auth_mode: Some(AuthMode::ChatgptAuthTokens),
        openai_api_key: None,
        tokens: Some(TokenData {
            id_token: codex_login::token_data::parse_chatgpt_jwt_claims(
                "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.\
eyJlbWFpbCI6InVzZXJAZXhhbXBsZS5jb20iLCJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9wbGFuX3R5cGUiOiJwcm8iLCJjaGF0Z3B0X3VzZXJfaWQiOiJ1c2VyLWlkIiwiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjb3VudC1pZCJ9fQ.\
c2ln",
            )
            .expect("fake id token should parse"),
            access_token: "Access Token".to_string(),
            refresh_token: "test".to_string(),
            oauth_provenance: None,
            login_owner_id: None,
            account_id: Some("account_id".to_string()),
        }),
        last_refresh: Some(Utc::now()),
        agent_identity: None,
        personal_access_token: None,
        bedrock_api_key: None,
        bedrock_access_keys: None,
    };
    std::fs::create_dir_all(codex_home).expect("codex home should be created");
    std::fs::write(
        codex_home.join("auth.json"),
        serde_json::to_string(&auth_dot_json).expect("auth should serialize"),
    )
    .expect("auth.json should be written");

    CodexAuth::from_auth_storage(
        codex_home,
        AuthCredentialsStoreMode::File,
        /*chatgpt_base_url*/ None,
        AuthKeyringBackendKind::default(),
        &codex_login::test_support::transport_default_auth_route_config(),
    )
    .await
    .expect("auth should load")
    .expect("auth should be present")
}

#[tokio::test]
async fn static_manager_preserves_supported_requested_model_when_fallback_is_allowed() {
    let manager = static_manager_for_tests(ModelsResponse {
        models: vec![
            remote_model("provider-default", "Default", /*priority*/ 0),
            remote_model("provider-supported", "Supported", /*priority*/ 1),
        ],
    });
    let requested_model = Some("provider-supported".to_string());

    let model = manager
        .get_default_model(
            &requested_model,
            /*allow_provider_model_fallback*/ true,
            RefreshStrategy::Offline,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(model, "provider-supported");
}

#[tokio::test]
async fn static_manager_falls_back_from_unsupported_requested_model_when_allowed() {
    let manager = static_manager_for_tests(ModelsResponse {
        models: vec![
            remote_model("provider-default", "Default", /*priority*/ 0),
            remote_model("provider-supported", "Supported", /*priority*/ 1),
        ],
    });
    let requested_model = Some("unsupported".to_string());

    let model = manager
        .get_default_model(
            &requested_model,
            /*allow_provider_model_fallback*/ true,
            RefreshStrategy::Offline,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(model, "provider-default");
}

#[tokio::test]
async fn static_manager_preserves_unsupported_requested_model_when_fallback_is_disabled() {
    let manager = static_manager_for_tests(ModelsResponse {
        models: vec![remote_model(
            "provider-default",
            "Default",
            /*priority*/ 0,
        )],
    });
    let requested_model = Some("unsupported".to_string());

    let model = manager
        .get_default_model(
            &requested_model,
            /*allow_provider_model_fallback*/ false,
            RefreshStrategy::Offline,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(model, "unsupported");
}

#[tokio::test]
async fn static_manager_uses_empty_default_when_fallback_is_allowed_and_catalog_is_empty() {
    let manager = static_manager_for_tests(ModelsResponse { models: Vec::new() });
    let requested_model = Some("unsupported".to_string());

    let model = manager
        .get_default_model(
            &requested_model,
            /*allow_provider_model_fallback*/ true,
            RefreshStrategy::Offline,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(model, "");
}

#[tokio::test]
async fn dynamic_manager_preserves_requested_model_when_fallback_is_allowed() {
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(Vec::new());
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint.clone());
    let requested_model = Some("unsupported".to_string());

    let model = manager
        .get_default_model(
            &requested_model,
            /*allow_provider_model_fallback*/ true,
            RefreshStrategy::Online,
            DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await;

    assert_eq!(model, "unsupported");
    assert_eq!(endpoint.fetch_count(), 0);
}

#[tokio::test]
async fn get_model_info_tracks_metadata_origin() {
    let codex_home = tempdir().expect("temp dir");
    let config = ModelsManagerConfig {
        base_instructions: Some("Custom instructions".to_string()),
        ..Default::default()
    };
    let manager = openai_manager_for_tests(
        codex_home.path().to_path_buf(),
        TestModelsEndpoint::new(Vec::new()),
    );
    let known_slug = manager
        .get_remote_models()
        .await
        .first()
        .expect("bundled models should include at least one model")
        .slug
        .clone();

    let known = manager.get_model_info(known_slug.as_str(), &config).await;
    assert_eq!(known.origin, ModelOrigin::Bundled);
    assert_eq!(known.slug, known_slug);

    let unknown = manager
        .get_model_info("model-that-does-not-exist", &config)
        .await;
    assert_eq!(unknown.origin, ModelOrigin::Synthetic);
    assert_eq!(unknown.slug, "model-that-does-not-exist");
    assert_eq!(
        unknown
            .model_messages
            .as_ref()
            .and_then(|messages| messages.instructions_template.as_deref()),
        config.base_instructions.as_deref()
    );
}

#[tokio::test]
async fn get_model_info_applies_long_context_override_to_bundled_gpt_5_6_models() {
    let codex_home = tempdir().expect("temp dir");
    let manager = openai_manager_for_tests(
        codex_home.path().to_path_buf(),
        TestModelsEndpoint::new(Vec::new()),
    );
    let config = ModelsManagerConfig {
        model_context_window: Some(1_000_000),
        ..Default::default()
    };

    for slug in ["gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna"] {
        let model_info = manager.get_model_info(slug, &config).await;
        let mut expected = manager
            .get_model_info(slug, &ModelsManagerConfig::default())
            .await;
        expected.context_window = Some(872_000);

        assert_eq!(model_info, expected);
    }
}

#[tokio::test]
async fn get_model_info_uses_custom_catalog() {
    let config = ModelsManagerConfig::default();
    let mut overlay = remote_model("gpt-overlay", "Overlay", /*priority*/ 0);
    overlay.supports_image_detail_original = true;

    let manager = static_manager_for_tests(ModelsResponse {
        models: vec![overlay],
    });

    let model_info = manager
        .get_model_info("gpt-overlay-experiment", &config)
        .await;

    assert_eq!(model_info.slug, "gpt-overlay-experiment");
    assert_eq!(model_info.display_name, "Overlay");
    assert_eq!(model_info.context_window, Some(272_000));
    assert!(model_info.supports_image_detail_original);
    assert_eq!(model_info.origin, ModelOrigin::ExplicitConfig);

    let config = ModelsManagerConfig {
        model_context_window: Some(128_000),
        ..Default::default()
    };
    let mut expected = model_info;
    expected.context_window = Some(128_000);
    assert_eq!(
        manager
            .get_model_info("gpt-overlay-experiment", &config)
            .await,
        expected
    );
}

#[tokio::test]
async fn get_model_info_matches_namespaced_suffix() {
    let config = ModelsManagerConfig::default();
    let mut remote = remote_model("gpt-image", "Image", /*priority*/ 0);
    remote.supports_image_detail_original = true;
    let manager = static_manager_for_tests(ModelsResponse {
        models: vec![remote],
    });
    let namespaced_model = "custom/gpt-image".to_string();

    let model_info = manager.get_model_info(&namespaced_model, &config).await;

    assert_eq!(model_info.slug, namespaced_model);
    assert!(model_info.supports_image_detail_original);
    assert_eq!(model_info.origin, ModelOrigin::ExplicitConfig);
}

#[tokio::test]
async fn get_model_info_matches_hyphenated_provider_namespace_suffix() {
    let config = ModelsManagerConfig::default();
    let remote = remote_model("gpt-image", "Image", /*priority*/ 0);
    let manager = static_manager_for_tests(ModelsResponse {
        models: vec![remote],
    });
    let namespaced_model = "openai-codex/gpt-image".to_string();

    let model_info = manager.get_model_info(&namespaced_model, &config).await;

    assert_eq!(model_info.slug, namespaced_model);
    assert_eq!(model_info.origin, ModelOrigin::ExplicitConfig);
}

#[tokio::test]
async fn get_model_info_rejects_multi_segment_namespace_suffix_matching() {
    let codex_home = tempdir().expect("temp dir");
    let config = ModelsManagerConfig::default();
    let manager = openai_manager_for_tests(
        codex_home.path().to_path_buf(),
        TestModelsEndpoint::new(Vec::new()),
    );
    let known_slug = manager
        .get_remote_models()
        .await
        .first()
        .expect("bundled models should include at least one model")
        .slug
        .clone();
    let namespaced_model = format!("ns1/ns2/{known_slug}");

    let model_info = manager.get_model_info(&namespaced_model, &config).await;

    assert_eq!(model_info.slug, namespaced_model);
    assert_eq!(model_info.origin, ModelOrigin::Synthetic);
}

#[tokio::test]
async fn fresh_provider_models_requires_a_current_unexpired_provider_snapshot() {
    let mut model = remote_model_with_visibility(
        "provider-only",
        "Provider only",
        /*priority*/ 1,
        "hide",
    );
    model.available_access_programs = Some(ModelAccessPrograms {
        cyber: vec![CyberAccessProgram::Standard],
        daybreak_availability: DaybreakAvailability::UnavailableForModel,
        has_unknown_cyber_programs: false,
    });
    let catalog = vec![model.clone()];
    let home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![catalog.clone()]);
    let manager = openai_manager_for_tests(home.path().to_path_buf(), endpoint.clone());
    assert_eq!(manager.fresh_provider_models(), None);

    manager
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("refresh");
    // The ordinary picker merges this hidden-only catalog with bundled models.
    assert_eq!(manager.fresh_provider_models(), Some(catalog));
    assert!(manager.confirms_access_programs(&model));
    manager.catalog_updates.send_modify(|catalog| {
        let update = Arc::get_mut(catalog.as_mut().unwrap()).unwrap();
        update.identity = "another-account".into();
    });
    assert_eq!(manager.fresh_provider_models(), None);
    assert!(!manager.confirms_access_programs(&model));
    manager.catalog_updates.send_modify(|catalog| {
        let update = Arc::get_mut(catalog.as_mut().unwrap()).unwrap();
        update.identity = endpoint.identity().unwrap();
        update.fetched_at = Utc::now() - chrono::Duration::hours(1);
    });
    assert_eq!(manager.fresh_provider_models(), None);
    assert!(!manager.confirms_access_programs(&model));
    assert_eq!(endpoint.fetch_count(), 1);
}

#[tokio::test]
async fn refresh_available_models_sorts_by_priority() {
    let remote_models = vec![
        remote_model("priority-low", "Low", /*priority*/ 1),
        remote_model("priority-high", "High", /*priority*/ 0),
    ];
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![remote_models.clone()]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint.clone());

    let available = manager
        .list_models(
            RefreshStrategy::Online,
            HttpClientFactory::new(OutboundProxyPolicy::RespectSystemProxy),
        )
        .await;
    assert_models_contain(&manager.get_remote_models().await, &remote_models);
    assert_eq!(
        endpoint.observed_proxy_policy(),
        Some(OutboundProxyPolicy::RespectSystemProxy)
    );
    let high_idx = available
        .iter()
        .position(|model| model.model == "priority-high")
        .expect("priority-high should be listed");
    let low_idx = available
        .iter()
        .position(|model| model.model == "priority-low")
        .expect("priority-low should be listed");
    assert!(
        high_idx < low_idx,
        "higher priority should be listed before lower priority"
    );
    assert_eq!(endpoint.fetch_count(), 1, "expected a single model fetch");
}

#[tokio::test]
async fn refresh_available_models_uses_remote_only_catalog_for_chatgpt_auth() {
    let remote_models = vec![remote_model(
        "chatgpt-visible-source-of-truth",
        "ChatGPT Visible",
        /*priority*/ 0,
    )];
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![remote_models.clone()]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint.clone());

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("refresh succeeds");

    assert_eq!(manager.get_remote_models().await, remote_models);
    assert_eq!(endpoint.fetch_count(), 1, "expected a single model fetch");
}

#[tokio::test]
async fn refresh_available_models_uses_cached_remote_only_catalog_for_chatgpt_auth() {
    let remote_models = vec![remote_model(
        "chatgpt-cached-source-of-truth",
        "ChatGPT Cached",
        /*priority*/ 0,
    )];
    let codex_home = tempdir().expect("temp dir");
    let fetch_endpoint = TestModelsEndpoint::new(vec![remote_models.clone()]);
    let fetch_manager =
        openai_manager_for_tests(codex_home.path().to_path_buf(), fetch_endpoint.clone());

    fetch_manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("initial refresh succeeds");

    let cache_endpoint = TestModelsEndpoint::new(Vec::new());
    let cache_manager =
        openai_manager_for_tests(codex_home.path().to_path_buf(), cache_endpoint.clone());

    cache_manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("cached refresh succeeds");

    assert_eq!(cache_manager.get_remote_models().await, remote_models);
    assert_eq!(
        cache_endpoint.fetch_count(),
        0,
        "fresh cache should avoid a model fetch"
    );
}

#[tokio::test]
async fn custom_endpoint_omitting_a_bundled_model_keeps_synthetic_metadata() {
    let remote_models = vec![remote_model(
        "chatgpt-authoritative-model-info",
        "ChatGPT Model Info",
        /*priority*/ 0,
    )];
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![remote_models]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint);
    let bundled_slug = load_remote_models_from_file()
        .expect("bundled models should parse")
        .first()
        .expect("bundled models should contain at least one model")
        .slug
        .clone();

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("refresh succeeds");

    let model_info = manager
        .get_model_info(&bundled_slug, &ModelsManagerConfig::default())
        .await;

    assert_eq!(model_info.slug, bundled_slug);
    assert_eq!(model_info.origin, ModelOrigin::Synthetic);
}

#[tokio::test]
async fn refresh_available_models_preserves_bundled_catalog_for_empty_chatgpt_remote() {
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![Vec::new()]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint);
    let expected = load_remote_models_from_file().expect("bundled models should parse");

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("refresh succeeds");

    assert_eq!(manager.get_remote_models().await, expected);
}

#[tokio::test]
async fn refresh_available_models_merges_hidden_only_chatgpt_remote_with_bundled_catalog() {
    let hidden_remote = remote_model_with_visibility(
        "chatgpt-hidden-only",
        "ChatGPT Hidden",
        /*priority*/ 0,
        "hide",
    );
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![vec![hidden_remote.clone()]]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint);
    let mut expected = load_remote_models_from_file().expect("bundled models should parse");
    expected.push(hidden_remote);

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("refresh succeeds");

    assert_eq!(manager.get_remote_models().await, expected);
}

#[tokio::test]
async fn refresh_available_models_keeps_merging_for_custom_api_auth() {
    let remote_models = vec![remote_model(
        "api-auth-visible-remote",
        "API Auth Visible",
        /*priority*/ 0,
    )];
    let codex_home = tempdir().expect("temp dir");
    let endpoint = Arc::new(TestModelsEndpoint {
        has_command_auth: true,
        responses: Mutex::new(vec![Ok(remote_models.clone())].into()),
        ..TestModelsEndpoint::default()
    });
    let manager = openai_manager_for_tests_with_auth(
        codex_home.path().to_path_buf(),
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(CodexAuth::from_api_key(
            "test-api-key",
        ))),
    );
    let mut expected = load_remote_models_from_file().expect("bundled models should parse");
    expected.extend(remote_models);

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("refresh succeeds");

    assert_eq!(manager.get_remote_models().await, expected);
    assert_eq!(endpoint.fetch_count(), 1, "expected a single model fetch");
}

#[tokio::test]
async fn authoritative_catalog_preserves_hidden_models_and_matches_exact_ids() {
    let model =
        remote_model_with_visibility("gpt-6-sol", "Provider Model", /*priority*/ 0, "hide");
    let endpoint = TestModelsEndpoint::with_command_auth(vec![Ok(vec![model.clone()])]);
    let manager = OpenAiModelsManager::new_without_cache(endpoint, /*auth_manager*/ None)
        .with_provider_catalog();
    assert_eq!(
        manager
            .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
            .await
            .models,
        vec![model]
    );
    for unknown in ["gpt-6-sol-other", "namespace/gpt-6-sol"] {
        assert_eq!(
            manager
                .get_model_info(unknown, &ModelsManagerConfig::default())
                .await,
            CatalogModel {
                model: model_info::model_info_from_slug(unknown).into(),
                origin: ModelOrigin::Synthetic
            }
        );
    }
}

#[tokio::test]
async fn authoritative_catalog_access_rejection_invalidates_cache_until_refresh_succeeds() {
    for error in [
        catalog_http_error(/*status*/ 401),
        catalog_http_error(/*status*/ 403),
        CodexErr::RefreshTokenFailed(codex_protocol::error::RefreshTokenFailedError::new(
            codex_protocol::error::RefreshTokenFailedReason::Revoked,
            "credentials revoked",
        )),
        CodexErrorDetails::GatewayLoginRequired(
            codex_login::GatewayAuthError::LoginRequired.to_string(),
        )
        .into(),
    ] {
        // Like a native TTL backend, this cache may return an invalidated stored entry.
        let cache = Arc::new(TestModelsCache::default());
        let models = vec![remote_model(
            "provider-model",
            "Provider Model",
            /*priority*/ 0,
        )];
        let endpoint = TestModelsEndpoint::with_command_auth(vec![
            Ok(models.clone()),
            Err(error),
            Ok(models.clone()),
        ]);
        let manager = OpenAiModelsManager::new_with_cache(
            cache.clone(),
            endpoint.clone(),
            /*auth_manager*/ None,
        )
        .with_provider_catalog();
        assert_eq!(
            manager
                .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
                .await
                .models,
            models
        );
        for strategy in [RefreshStrategy::Online, RefreshStrategy::Offline] {
            assert_eq!(
                manager
                    .raw_model_catalog(strategy, DEFAULT_HTTP_CLIENT_FACTORY)
                    .await,
                ModelsResponse::default()
            );
            assert!(manager.refreshed_model_catalog().is_none());
        }
        let restarted =
            OpenAiModelsManager::new_with_cache(cache, endpoint, /*auth_manager*/ None)
                .with_provider_catalog();
        assert_eq!(
            restarted
                .raw_model_catalog(RefreshStrategy::Offline, DEFAULT_HTTP_CLIENT_FACTORY)
                .await,
            ModelsResponse::default()
        );
        assert_eq!(
            restarted
                .raw_model_catalog(
                    RefreshStrategy::OnlineIfUncached,
                    DEFAULT_HTTP_CLIENT_FACTORY,
                )
                .await
                .models,
            models
        );
    }
}

fn catalog_http_error(status: u16) -> CodexErr {
    CodexErr::UnexpectedStatus(codex_protocol::error::UnexpectedResponseError {
        status: status.try_into().expect("valid status"),
        body: String::new(),
        user_message: None,
        url: None,
        cf_ray: None,
        request_id: None,
        identity_authorization_error: None,
        identity_error_code: None,
    })
}

#[tokio::test]
async fn authoritative_catalog_refresh_failure_preserves_snapshot_and_freshness() {
    for error in [
        CodexErr::RequestTimeout,
        CodexErr::Stream("network unavailable".to_string()),
        catalog_http_error(/*status*/ 429),
        catalog_http_error(/*status*/ 503),
        catalog_http_error(/*status*/ 404),
        CodexErr::InvalidRequest("malformed catalog".to_string()),
        CodexErr::InvalidRequest(codex_login::GatewayAuthError::LoginInProgress.to_string()),
    ] {
        let cache = Arc::new(TestModelsCache::default());
        let mut model = remote_model("provider-model", "Provider Model", /*priority*/ 0);
        model.supports_search_tool = true;
        model.context_window = Some(1_000_000);
        let models = vec![model];
        let endpoint = Arc::new(TestModelsEndpoint {
            has_command_auth: true,
            etag: Some("last-successful-etag".into()),
            responses: Mutex::new(vec![Ok(models.clone()), Err(error), Ok(Vec::new())].into()),
            ..TestModelsEndpoint::default()
        });
        let manager = OpenAiModelsManager::new_with_cache(
            cache.clone(),
            endpoint.clone(),
            /*auth_manager*/ None,
        )
        .with_provider_catalog();
        let initial = manager
            .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
            .await;
        let updates = manager.model_catalog_updates().unwrap();
        let refreshed = manager.refreshed_model_catalog();
        let initial_info = manager
            .get_model_info("provider-model", &ModelsManagerConfig::default())
            .await;
        let stored = cache.stored_entries();
        assert_eq!(initial.models, models);

        apply_hint(&manager, EtagHint::Catalog("new-etag".into())).await;
        assert_eq!(manager.get_remote_models().await, models);
        assert_eq!(
            manager
                .get_model_info("provider-model", &ModelsManagerConfig::default())
                .await,
            initial_info
        );
        assert_eq!(manager.remote_models.read().await.entry, stored[0]);
        assert_eq!(cache.stored_entries(), stored);
        assert!(
            !updates.has_changed().unwrap(),
            "failed fetch must not publish a refreshed catalog"
        );
        assert_eq!(manager.refreshed_model_catalog(), refreshed);

        let restarted = OpenAiModelsManager::new_with_cache(
            cache.clone(),
            endpoint.clone(),
            /*auth_manager*/ None,
        )
        .with_provider_catalog();
        assert_eq!(
            restarted
                .raw_model_catalog(
                    RefreshStrategy::OnlineIfUncached,
                    DEFAULT_HTTP_CLIENT_FACTORY,
                )
                .await,
            initial
        );
        assert_eq!(endpoint.fetch_count(), 2);

        // A successful empty response remains authoritative and is persisted.
        assert_eq!(
            manager
                .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
                .await,
            ModelsResponse::default()
        );
        assert_eq!(
            cache.stored_entries().last().unwrap().models,
            Vec::<ModelInfo>::new()
        );
    }
}

#[tokio::test]
async fn failed_discovery_does_not_reuse_a_catalog_from_another_identity() {
    let stored = ModelsCacheEntry {
        fetched_at: Utc::now(),
        etag: Some("previous-etag".into()),
        client_version: Some(crate::client_version_to_whole()),
        identity: Some("previous-provider-or-account".into()),
        models: vec![remote_model(
            "private-model",
            "Private Model",
            /*priority*/ 0,
        )],
    };
    let cache = TestModelsCache::with_entry(stored.clone());
    let endpoint = TestModelsEndpoint::with_command_auth(vec![Err(CodexErr::RequestTimeout)]);
    let manager =
        OpenAiModelsManager::new_with_cache(cache.clone(), endpoint, /*auth_manager*/ None)
            .with_provider_catalog();
    assert_eq!(
        manager
            .raw_model_catalog(
                RefreshStrategy::OnlineIfUncached,
                DEFAULT_HTTP_CLIENT_FACTORY
            )
            .await,
        ModelsResponse::default()
    );
    assert_eq!(cache.entry.lock().unwrap().as_ref(), Some(&stored));
    assert_eq!(manager.get_remote_models().await, Vec::<ModelInfo>::new());
}

#[tokio::test]
async fn refresh_available_models_uses_cache_when_fresh() {
    let remote_models = vec![remote_model("cached", "Cached", /*priority*/ 5)];
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![remote_models.clone()]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint.clone());

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("first refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &remote_models);

    // Second call should read from cache and avoid the network.
    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("cached refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &remote_models);
    assert_eq!(
        endpoint.fetch_count(),
        1,
        "cache hit should avoid a second model fetch"
    );
}

#[tokio::test]
async fn online_refresh_updates_access_programs_with_unchanged_etag() {
    let codex_home = tempdir().expect("temp dir");
    let granted_model = ModelInfo {
        available_access_programs: Some(ModelAccessPrograms {
            daybreak_availability: Default::default(),
            has_unknown_cyber_programs: false,
            cyber: vec![
                CyberAccessProgram::Standard,
                CyberAccessProgram::DaybreakBlue,
            ],
        }),
        ..remote_model("access-programs", "Access Programs", /*priority*/ 0)
    };
    let revoked_model = ModelInfo {
        available_access_programs: Some(ModelAccessPrograms {
            cyber: Vec::new(),
            daybreak_availability: Default::default(),
            has_unknown_cyber_programs: false,
        }),
        ..granted_model.clone()
    };
    let responses = vec![vec![granted_model.clone()], vec![revoked_model.clone()]];
    let endpoint = Arc::new(TestModelsEndpoint {
        uses_codex_backend: true,
        responses: Mutex::new(responses.into_iter().map(Ok).collect()),
        etag: Some("stable-catalog-etag".to_string()),
        ..TestModelsEndpoint::default()
    });
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint.clone());

    // Caller-specific access can change without changing the catalog ETag.
    for model in [granted_model.clone(), revoked_model] {
        let mut expected = ModelPreset::from(model.clone());
        expected.is_default = true;
        assert_eq!(
            manager
                .list_models(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
                .await,
            vec![expected.clone()]
        );
        assert_eq!(manager.fresh_provider_models(), Some(vec![model.clone()]));
        assert_eq!(
            manager.confirms_access_programs(&granted_model),
            model == granted_model
        );
        assert_eq!(manager.get_remote_models().await, vec![model]);
        assert_eq!(
            manager.remote_models.read().await.entry.etag.as_deref(),
            Some("stable-catalog-etag")
        );

        // An ETag can renew the picker cache, but cannot establish fresh access
        // for an automatic retry in a new process.
        mutate_file_cache_for_test(codex_home.path(), |entry| {
            entry.fetched_at = Utc::now() - chrono::Duration::hours(1);
        })
        .await;
        apply_hint(&manager, EtagHint::Catalog("stable-catalog-etag".into())).await;
        let cache_endpoint = TestModelsEndpoint::new(Vec::new());
        let cache_manager =
            openai_manager_for_tests(codex_home.path().to_path_buf(), cache_endpoint.clone());
        assert_eq!(
            cache_manager
                .list_models(
                    RefreshStrategy::OnlineIfUncached,
                    DEFAULT_HTTP_CLIENT_FACTORY
                )
                .await,
            vec![expected]
        );
        assert_eq!(cache_endpoint.fetch_count(), 0);
        assert_eq!(cache_manager.fresh_provider_models(), None);
        assert!(!cache_manager.confirms_access_programs(&granted_model));
        assert_eq!(
            cache_manager
                .remote_models
                .read()
                .await
                .entry
                .etag
                .as_deref(),
            Some("stable-catalog-etag")
        );
    }
    assert_eq!(endpoint.fetch_count(), 2);
}

#[tokio::test]
async fn refresh_available_models_refetches_when_cache_stale() {
    let initial_models = vec![remote_model("stale", "Stale", /*priority*/ 1)];
    let codex_home = tempdir().expect("temp dir");
    let updated_models = vec![remote_model("fresh", "Fresh", /*priority*/ 9)];
    let endpoint = TestModelsEndpoint::new(vec![initial_models.clone(), updated_models.clone()]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint.clone());

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("initial refresh succeeds");

    // Rewrite cache with an old timestamp so it is treated as stale.
    mutate_file_cache_for_test(codex_home.path(), |cache| {
        cache.fetched_at = Utc::now() - chrono::Duration::hours(1);
    })
    .await;

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("second refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &updated_models);
    assert_eq!(
        endpoint.fetch_count(),
        2,
        "stale cache refresh should fetch models again"
    );
}

#[tokio::test]
async fn refresh_available_models_refetches_when_version_mismatch() {
    let initial_models = vec![remote_model("old", "Old", /*priority*/ 1)];
    let codex_home = tempdir().expect("temp dir");
    let updated_models = vec![remote_model("new", "New", /*priority*/ 2)];
    let endpoint = TestModelsEndpoint::new(vec![initial_models.clone(), updated_models.clone()]);
    let manager = openai_manager_for_tests(codex_home.path().to_path_buf(), endpoint.clone());

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("initial refresh succeeds");

    mutate_file_cache_for_test(codex_home.path(), |cache| {
        let client_version = crate::client_version_to_whole();
        cache.client_version = Some(format!("{client_version}-mismatch"));
    })
    .await;

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("second refresh succeeds");
    assert_models_contain(&manager.get_remote_models().await, &updated_models);
    assert_eq!(
        endpoint.fetch_count(),
        2,
        "version mismatch should fetch models again"
    );
}

#[tokio::test]
async fn refresh_available_models_drops_removed_remote_models() {
    let initial_models = vec![remote_model(
        "remote-old",
        "Remote Old",
        /*priority*/ 1,
    )];
    let codex_home = tempdir().expect("temp dir");
    let refreshed_models = vec![remote_model(
        "remote-new",
        "Remote New",
        /*priority*/ 1,
    )];
    let endpoint = TestModelsEndpoint::new(vec![initial_models, refreshed_models]);
    let manager = OpenAiModelsManager::new_with_cache(
        Arc::new(FileModelsCache::new(
            codex_home.path().join(MODEL_CACHE_FILE),
            Duration::ZERO,
        )),
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(
            CodexAuth::create_dummy_chatgpt_auth_for_testing(),
        )),
    );

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("initial refresh succeeds");

    manager
        .refresh_available_models(
            RefreshStrategy::OnlineIfUncached,
            &DEFAULT_HTTP_CLIENT_FACTORY,
        )
        .await
        .expect("second refresh succeeds");

    let available = manager
        .try_list_models()
        .expect("models should be available");
    assert!(
        available.iter().any(|preset| preset.model == "remote-new"),
        "new remote model should be listed"
    );
    assert!(
        !available.iter().any(|preset| preset.model == "remote-old"),
        "removed remote model should not be listed"
    );
    assert_eq!(
        endpoint.fetch_count(),
        2,
        "second refresh should fetch models again"
    );
}

#[tokio::test]
async fn refresh_available_models_skips_network_without_auth() {
    let dynamic_slug = "dynamic-model-only-for-test-noauth";
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::without_refresh(vec![vec![remote_model(
        dynamic_slug,
        "No Auth",
        /*priority*/ 1,
    )]]);
    let manager = openai_manager_for_tests_with_auth(
        codex_home.path().to_path_buf(),
        endpoint.clone(),
        /*auth_manager*/ None,
    );

    manager
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("refresh should no-op without auth");
    let cached_remote = manager.get_remote_models().await;
    assert!(
        !cached_remote
            .iter()
            .any(|candidate| candidate.slug == dynamic_slug),
        "remote refresh should be skipped without auth"
    );
    assert_eq!(
        endpoint.fetch_count(),
        0,
        "endpoint that cannot refresh should avoid model fetches"
    );
}

#[derive(Debug)]
struct TestAuthAwareModelsEndpoint {
    auth_manager: Option<Arc<AuthManager>>,
    responses: Mutex<VecDeque<Vec<ModelInfo>>>,
    fetch_count: AtomicUsize,
}

impl TestAuthAwareModelsEndpoint {
    fn new(auth_manager: Option<Arc<AuthManager>>, responses: Vec<Vec<ModelInfo>>) -> Arc<Self> {
        Arc::new(Self {
            auth_manager,
            responses: Mutex::new(responses.into()),
            fetch_count: AtomicUsize::new(0),
        })
    }

    fn fetch_count(&self) -> usize {
        self.fetch_count.load(Ordering::SeqCst)
    }

    async fn uses_codex_backend(&self) -> bool {
        match self.auth_manager.as_ref() {
            Some(auth_manager) => auth_manager
                .auth()
                .await
                .as_ref()
                .is_some_and(CodexAuth::uses_codex_backend),
            None => false,
        }
    }

    async fn list_models(&self) -> CoreResult<ModelsEndpointResponse> {
        self.fetch_count.fetch_add(1, Ordering::SeqCst);
        let models = self
            .responses
            .lock()
            .expect("responses lock should not be poisoned")
            .pop_front()
            .unwrap_or_default();
        Ok(ModelsEndpointResponse {
            models,
            etag: None,
            identity: self.identity().expect("test endpoint identity"),
        })
    }
}

impl ModelsEndpointClient for TestAuthAwareModelsEndpoint {
    fn supports_api_key_models(&self) -> bool {
        true
    }

    fn identity(&self) -> Option<String> {
        self.auth_manager
            .as_ref()
            .and_then(|manager| manager.auth_mode())
            .map(|mode| format!("{mode:?}"))
    }

    fn has_command_auth(&self) -> bool {
        false
    }

    fn uses_codex_backend(&self) -> ModelsEndpointFuture<'_, bool> {
        Box::pin(TestAuthAwareModelsEndpoint::uses_codex_backend(self))
    }

    fn list_models<'a>(
        &'a self,
        _client_version: &'a str,
        _http_client_factory: HttpClientFactory,
    ) -> ModelsEndpointFuture<'a, CoreResult<ModelsEndpointResponse>> {
        Box::pin(TestAuthAwareModelsEndpoint::list_models(self))
    }
}

#[tokio::test]
async fn refresh_available_models_fetches_when_external_api_key_overrides_chatgpt_auth() {
    let dynamic_slug = "dynamic-model-only-for-test-external-api-key";
    let codex_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    auth_manager
        .set_external_auth(Arc::new(TestExternalApiKeyAuth))
        .await
        .expect("external API key auth should resolve");
    let endpoint = TestAuthAwareModelsEndpoint::new(
        Some(Arc::clone(&auth_manager)),
        vec![vec![remote_model(
            dynamic_slug,
            "External API Key",
            /*priority*/ 1,
        )]],
    );
    let manager = openai_manager_for_tests_with_auth(
        codex_home.path().to_path_buf(),
        endpoint.clone(),
        Some(auth_manager),
    );
    manager.set_api_key_model_discovery_enabled(/*enabled*/ true);

    manager
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("refresh should fetch with API key auth");
    let cached_remote = manager.get_remote_models().await;

    assert_eq!(
        cached_remote,
        vec![remote_model(
            dynamic_slug,
            "External API Key",
            /*priority*/ 1
        )]
    );
    assert_eq!(endpoint.fetch_count(), 1);
}

#[tokio::test]
async fn refresh_available_models_uses_cached_chatgpt_when_external_api_key_is_unresolved() {
    let dynamic_slug = "dynamic-model-only-for-test-unresolved-external-api-key";
    let codex_home = tempdir().expect("temp dir");
    let auth_manager =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    auth_manager
        .set_external_auth(Arc::new(TestUnresolvedExternalApiKeyAuth))
        .await
        .expect_err("unresolved external auth should be rejected");
    let endpoint = TestAuthAwareModelsEndpoint::new(
        Some(Arc::clone(&auth_manager)),
        vec![vec![remote_model(
            dynamic_slug,
            "Unresolved External API Key",
            /*priority*/ 1,
        )]],
    );
    let manager = openai_manager_for_tests_with_auth(
        codex_home.path().to_path_buf(),
        endpoint.clone(),
        Some(auth_manager),
    );
    manager.set_api_key_model_discovery_enabled(/*enabled*/ true);

    manager
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("refresh should fall back to cached ChatGPT auth");

    assert!(
        manager
            .get_remote_models()
            .await
            .iter()
            .any(|candidate| candidate.slug == dynamic_slug),
        "remote refresh should include models fetched with cached ChatGPT auth"
    );
    assert_eq!(
        endpoint.fetch_count(),
        1,
        "endpoint should fetch models when unresolved external API key falls back to ChatGPT auth"
    );
}

#[tokio::test]
async fn refresh_available_models_fetches_with_chatgpt_auth_tokens() {
    let dynamic_slug = "dynamic-model-only-for-test-chatgpt-auth-tokens";
    let codex_home = tempdir().expect("temp dir");
    let endpoint = TestModelsEndpoint::new(vec![vec![remote_model(
        dynamic_slug,
        "ChatGPT Auth Tokens",
        /*priority*/ 1,
    )]]);
    let auth = chatgpt_auth_tokens_for_tests(codex_home.path()).await;
    let manager = openai_manager_for_tests_with_auth(
        codex_home.path().to_path_buf(),
        endpoint.clone(),
        Some(AuthManager::from_auth_for_testing(auth)),
    );

    manager
        .refresh_available_models(RefreshStrategy::Online, &DEFAULT_HTTP_CLIENT_FACTORY)
        .await
        .expect("refresh should fetch with ChatGPT auth tokens");

    assert!(
        manager
            .get_remote_models()
            .await
            .iter()
            .any(|candidate| candidate.slug == dynamic_slug),
        "remote refresh should include models fetched with ChatGPT auth tokens"
    );
    assert_eq!(
        endpoint.fetch_count(),
        1,
        "endpoint should fetch models with ChatGPT auth tokens"
    );
}

#[test]
fn build_available_models_picks_default_after_hiding_hidden_models() {
    let manager = static_manager_for_tests(ModelsResponse { models: Vec::new() });

    let hidden_model =
        remote_model_with_visibility("hidden", "Hidden", /*priority*/ 0, "hide");
    let visible_model =
        remote_model_with_visibility("visible", "Visible", /*priority*/ 1, "list");

    let expected_hidden = ModelPreset::from(hidden_model.clone());
    let mut expected_visible = ModelPreset::from(visible_model.clone());
    expected_visible.is_default = true;

    let available = manager.build_available_models(vec![hidden_model, visible_model]);

    assert_eq!(available, vec![expected_hidden, expected_visible]);
}

#[tokio::test]
async fn static_manager_reads_latest_auth_mode() {
    let auth_manager =
        AuthManager::from_auth_for_testing(CodexAuth::create_dummy_chatgpt_auth_for_testing());
    let chatgpt_only_model = {
        let mut model = remote_model("chatgpt-only", "ChatGPT Only", /*priority*/ 0);
        model.supported_in_api = false;
        model
    };
    let api_model = remote_model("api-model", "API Model", /*priority*/ 1);
    let manager = StaticModelsManager::new(
        Some(Arc::clone(&auth_manager)),
        ModelsResponse {
            models: vec![chatgpt_only_model, api_model],
        },
        ModelOrigin::ExplicitConfig,
    );

    let chatgpt_models = manager
        .list_models(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
        .await;
    assert_eq!(
        chatgpt_models
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["chatgpt-only", "api-model"]
    );

    auth_manager
        .set_external_auth(Arc::new(TestExternalApiKeyAuth))
        .await
        .expect("external API key auth should resolve");
    let api_models = manager
        .list_models(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
        .await;

    assert_eq!(
        api_models
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        vec!["api-model"]
    );
}

#[test]
fn bundled_models_json_roundtrips() {
    let response = crate::bundled_models_response()
        .unwrap_or_else(|err| panic!("bundled models.json should parse: {err}"));

    let serialized =
        serde_json::to_string(&response).expect("bundled models.json should serialize");
    let roundtripped: ModelsResponse =
        serde_json::from_str(&serialized).expect("serialized models.json should deserialize");

    assert_eq!(
        response, roundtripped,
        "bundled models.json should round trip through serde"
    );
    assert!(
        !response.models.is_empty(),
        "bundled models.json should contain at least one model"
    );
}

#[tokio::test]
async fn catalog_lookup_records_one_final_outcome_per_caller() {
    let endpoint =
        TestModelsEndpoint::with_command_auth(vec![Ok(Vec::new()), Err(CodexErr::RequestTimeout)]);
    let manager = OpenAiModelsManager::new_with_cache(
        Arc::new(TestModelsCache::default()),
        endpoint.clone(),
        /*auth_manager*/ None,
    )
    .with_provider_catalog();
    let http = DEFAULT_HTTP_CLIENT_FACTORY;
    let outcomes = crate::lookup::observe(async {
        manager
            .list_models(RefreshStrategy::Offline, http.clone())
            .await;
        CatalogLookupPurpose::ColdResume
            .scope(async {
                manager
                    .list_models(RefreshStrategy::OnlineIfUncached, http.clone())
                    .await;
                manager.ensure_initialized(http.clone()).await;
            })
            .await;
        CatalogLookupPurpose::Warmup
            .scope(manager.raw_model_catalog(RefreshStrategy::OnlineIfUncached, http.clone()))
            .await;
        manager
            .list_models(RefreshStrategy::Online, http.clone())
            .await;
        manager.get_remote_models().await;
        manager.try_list_models().unwrap();
        let _lock = manager.remote_models.write().await;
        manager.try_list_models().unwrap_err();
    })
    .await;
    assert_eq!(
        outcomes,
        vec![
            ("fallback", "fallback", "foreground"),
            ("miss", "endpoint", "cold_resume"),
            ("hit", "core_memory", "cold_resume"),
            ("hit", "other_cache", "warmup"),
            ("error", "core_memory", "foreground"),
            ("hit", "core_memory", "foreground"),
            ("hit", "core_memory", "foreground"),
            ("error", "none", "foreground"),
        ]
    );
    assert_eq!(endpoint.fetch_count(), 2);
}

fn gateway_revoking_access() -> TestModelsEndpoint {
    TestModelsEndpoint {
        supports_gateway_catalog: true,
        responses: Mutex::new(
            [
                Ok(vec![remote_model(
                    "private", "Private", /*priority*/ 0,
                )]),
                Err(catalog_http_error(/*status*/ 403)),
                Err(CodexErr::RequestTimeout),
            ]
            .into(),
        ),
        ..TestModelsEndpoint::default()
    }
}

#[tokio::test]
async fn gateway_denial_wins_over_a_concurrent_cache_read() {
    let manager = OpenAiModelsManager::new_with_cache(
        Arc::new(TestModelsCache::default()),
        Arc::new(gateway_revoking_access()),
        /*auth_manager*/ None,
    );
    manager
        .raw_model_catalog(RefreshStrategy::Online, DEFAULT_HTTP_CLIENT_FACTORY)
        .await;

    // Queue the picker's initial read first. Releasing the lock lets the
    // turn queue its denial before the picker can publish the old disk entry.
    let guard = manager.remote_models.write().await;
    let (picker, ()) = tokio::join!(
        biased;
        manager.raw_model_catalog(RefreshStrategy::OnlineIfUncached, DEFAULT_HTTP_CLIENT_FACTORY),
        async {
            drop(guard);
            apply_hint(&manager, EtagHint::Catalog("changed".into())).await;
        }
    );

    let bundled = load_remote_models_from_file().unwrap();
    assert_eq!(picker.models, bundled);
    assert_eq!(manager.get_remote_models().await, bundled);
}

#[tokio::test]
async fn unavailable_gateway_catalog_records_error_with_bundled_fallback() {
    let endpoint = Arc::new(TestModelsEndpoint {
        supports_gateway_catalog: true,
        responses: Mutex::new([Err(CodexErr::RequestTimeout)].into()),
        ..TestModelsEndpoint::default()
    });
    let manager = OpenAiModelsManager::new_without_cache(endpoint, /*auth_manager*/ None);
    let outcomes = crate::lookup::observe(async {
        let catalog = manager
            .raw_model_catalog(
                RefreshStrategy::OnlineIfUncached,
                DEFAULT_HTTP_CLIENT_FACTORY,
            )
            .await;
        assert_eq!(catalog.models, load_remote_models_from_file().unwrap());
    })
    .await;
    assert_eq!(outcomes, vec![("error", "fallback", "foreground")]);
}

/// Interleave a second publication between loading a cache entry and selecting
/// the snapshot for a caller. The first caller used the newer in-memory value.
#[tokio::test]
async fn catalog_lookup_attributes_a_replaced_snapshot_to_core_memory() {
    let home = tempdir().unwrap();
    let endpoint = TestModelsEndpoint::new(vec![Vec::new(), Vec::new()]);
    let cache = FileModelsCache::new(home.path().join(MODEL_CACHE_FILE), DEFAULT_MODEL_CACHE_TTL);
    let manager =
        OpenAiModelsManager::new_with_cache(Arc::new(cache), endpoint, /*auth_manager*/ None);
    let http = DEFAULT_HTTP_CLIENT_FACTORY;
    let mode = CatalogLoadMode::Refresh(RefreshStrategy::OnlineIfUncached);
    let fetched = manager.load_catalog(mode, &http).await.unwrap();
    let cached = manager.load_catalog(mode, &http).await.unwrap();
    let rows = crate::lookup::observe(async {
        manager
            .list_models(RefreshStrategy::Offline, http.clone())
            .await;
        let state = manager.remote_models.read().await;
        let selected = manager.models_for_entry(&state.entry);
        cached.selected(&state, selected.selection).record();
        fetched.selected(&state, selected.selection).record();
    })
    .await;
    assert_eq!(
        rows,
        vec![
            ("hit", "disk", "foreground"),
            ("hit", "core_memory", "foreground"),
            ("miss", "core_memory", "foreground")
        ]
    );
}
