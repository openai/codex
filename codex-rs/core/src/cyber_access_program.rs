//! Resolve request programs without granting access or persisting per-model defaults.

use codex_api::AccessPrograms;
use codex_extension_api::SessionIsolation;
use codex_features::Feature;
use codex_login::CodexAuth;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::openai_models::DaybreakAvailability;
use codex_protocol::openai_models::MODEL_SPECIALTY_CYBER;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::turn_input::CyberAccessProgram;
use std::sync::Arc;

pub(crate) use crate::session::turn_context::record_prediction_source;

/// Host requirement for every model request issued by this thread.
///
/// Install in thread extension data before startup and reapply on cold resume.
/// Core snapshots it before extension callbacks; it is not inherited or persisted.
/// Every request must resolve to one listed program; backend authorization remains authoritative.
#[derive(Clone, Debug)]
pub struct RequiredCyberAccessPrograms {
    pub allowed: Vec<CyberAccessProgram>,
}

pub(crate) struct RequiredCyberAccessProgramsSnapshot(pub Arc<RequiredCyberAccessPrograms>);

impl RequiredCyberAccessPrograms {
    /// Read Core's startup snapshot, independent of later edits to the public attachment.
    pub fn for_thread(data: &codex_extension_api::ExtensionData) -> Option<Arc<Self>> {
        data.get::<RequiredCyberAccessProgramsSnapshot>()
            .map(|snapshot| Arc::clone(&snapshot.0))
    }
}

/// Configured support for explicit Cyber programs on API-key requests.
#[derive(Clone, Copy, Debug)]
pub enum ApiKeyCyberAccessPrograms {
    UnsupportedProvider,
    Disabled,
    Enabled,
}

impl ApiKeyCyberAccessPrograms {
    /// Captures the same provider and feature policy used by ordinary model requests.
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self::for_provider(
            &config.model_provider,
            &config.model_provider_id,
            &config.features,
        )
    }

    /// Resolves API-key policy for the provider that will receive the request.
    pub fn for_provider(
        provider: &codex_model_provider_info::ModelProviderInfo,
        provider_id: &str,
        features: &codex_features::Features,
    ) -> Self {
        if !provider.supports_cyber_access_programs(provider_id) {
            Self::UnsupportedProvider
        } else if features.enabled(Feature::ApiKeyCyberAccessPrograms) {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// Capture provider and host policy once. Resolve the model and auth on each attempt.
#[derive(Clone, Debug)]
pub(crate) struct SessionPolicy {
    api_key: ApiKeyCyberAccessPrograms,
    catalog: Option<SharedModelsManager>,
    memory: bool,
}

impl SessionPolicy {
    pub(crate) const DETACHED: Self = Self {
        api_key: ApiKeyCyberAccessPrograms::UnsupportedProvider,
        catalog: None,
        memory: false,
    };

    pub(crate) fn for_session(
        config: &crate::config::Config,
        source: &SessionSource,
        isolation: SessionIsolation,
        models_manager: &SharedModelsManager,
    ) -> Self {
        let api_key = ApiKeyCyberAccessPrograms::from_config(config);
        let use_catalog_default = isolation == SessionIsolation::Inherit
            && !crate::guardian::is_basic_session_source(source)
            && config.model_provider_id == codex_model_provider_info::OPENAI_PROVIDER_ID
            && !matches!(api_key, ApiKeyCyberAccessPrograms::UnsupportedProvider)
            && codex_model_provider::provider_uses_first_party_auth_path(&config.model_provider)
            && (config.features.enabled(Feature::CliDaybreak)
                || config.features.enabled(Feature::DaybreakProgramPropagation));
        Self {
            api_key,
            catalog: use_catalog_default.then(|| Arc::clone(models_manager)),
            memory: matches!(
                source,
                SessionSource::Internal(InternalSessionSource::MemoryConsolidation)
            ),
        }
    }

    pub(crate) fn resolve(
        &self,
        auth: Option<&CodexAuth>,
        program: Option<CyberAccessProgram>,
        default_model: Option<&ModelInfo>,
    ) -> Result<Option<AccessPrograms>> {
        let program = program.or_else(|| {
            let model = default_model?;
            let auth = auth?;
            if model.model_specialty.as_deref() == Some(MODEL_SPECIALTY_CYBER)
                || !(auth.is_chatgpt_auth()
                    || (auth.is_api_key_auth()
                        && matches!(self.api_key, ApiKeyCyberAccessPrograms::Enabled)))
            {
                return None;
            }
            let programs = model.available_access_programs.as_ref()?;
            if !self.catalog.as_ref()?.confirms_access_programs(model) {
                return None;
            }
            // Background memory work has no user selection and uses Standard when offered.
            if self.memory {
                return programs.standard();
            }
            // Missing or unrecognized availability maps to Default. Require
            // confirmation that the caller cannot use Daybreak on this model.
            (programs.cyber == [CyberAccessProgram::Standard]
                && matches!(
                    programs.daybreak_availability,
                    DaybreakAvailability::UnavailableForModel
                        | DaybreakAvailability::EnrollmentRequired
                ))
            .then_some(CyberAccessProgram::Standard)
        });
        for_auth(auth, program, self.api_key)
    }
}

pub(crate) fn for_provider(
    config: &crate::config::Config,
    program: Option<CyberAccessProgram>,
) -> Option<CyberAccessProgram> {
    program.filter(|_| {
        config
            .model_provider
            .supports_cyber_access_programs(&config.model_provider_id)
    })
}

/// Resolves an explicit program using the request's current authentication.
pub fn for_auth(
    auth: Option<&CodexAuth>,
    program: Option<CyberAccessProgram>,
    policy: ApiKeyCyberAccessPrograms,
) -> Result<Option<AccessPrograms>> {
    let Some(program) = program else {
        return Ok(None);
    };
    let Some(auth) = auth else {
        return Ok(None);
    };
    if auth.is_chatgpt_auth() || matches!(auth, CodexAuth::Headers(_)) {
        return Ok(Some(program.into()));
    }
    if !auth.is_api_key_auth() {
        return Ok(None);
    }
    match policy {
        ApiKeyCyberAccessPrograms::UnsupportedProvider => Ok(None),
        ApiKeyCyberAccessPrograms::Disabled => Err(CodexErr::InvalidRequest(
            "Cyber access programs are disabled for this API-key session.".to_owned(),
        )),
        ApiKeyCyberAccessPrograms::Enabled => Ok(Some(program.into())),
    }
}
