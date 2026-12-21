//! One completed attachment read per environment. Only policy readers coordinate refreshes.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::Duration;

use codex_utils_path_uri::PathUri;
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::Environment;
use crate::EnvironmentConfigReadResponse;
use crate::EnvironmentInfo;
use crate::environment_config::ExecutorConfigRead;
use crate::environment_config::log_config_cache_miss;

/// Raw executor inputs. Each attachment resolves its own permissions and cloud policy.
pub struct ExecutorPolicyInputs {
    pub config: Arc<EnvironmentConfigReadResponse>,
    pub info: EnvironmentInfo,
    read: Arc<ExecutorConfigRead>,
}

impl ExecutorPolicyInputs {
    pub fn started_at(&self) -> Instant {
        self.read.started_at
    }
}

pub(super) struct ExecutorConfigCache {
    state: Mutex<SlotState>,
    // Like DiscoveryV2, hold one permit across the RPC to serialize refreshes
    // without locking the cached data. MCP readers never wait for this permit.
    refresh: Arc<Semaphore>,
}

impl Default for ExecutorConfigCache {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            refresh: Arc::new(Semaphore::new(/*permits*/ 1)),
        }
    }
}

#[derive(Default)]
struct SlotState {
    // Both handles share one raw read. Attachment resolution applies Ready roots separately.
    policy: Option<Arc<ExecutorPolicyInputs>>,
    mcp: Option<Arc<ExecutorPolicyInputs>>,
    mcp_invalidated_at: Option<Instant>,
}

impl ExecutorConfigCache {
    fn state(&self) -> MutexGuard<'_, SlotState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get_policy(
        &self,
        environment: &Environment,
        cwd: &PathUri,
        ttl: Duration,
        max_age: Duration,
    ) -> Result<Arc<ExecutorPolicyInputs>, &'static str> {
        let inputs = self.state().policy.clone().ok_or("empty")?;
        let age = inputs.started_at().elapsed();
        if age >= ttl {
            return Err("ttl_expired");
        }
        if age >= max_age {
            return Err("max_age_exceeded");
        }
        inputs.read.check_executor(environment, cwd)?;
        Ok(inputs)
    }
}

impl Environment {
    /// An explicit reload retires cached and in-flight MCP inputs only.
    pub fn invalidate_mcp_inputs(&self, reloaded_at: Instant) {
        let mut state = self.executor_config.state();
        // Concurrent reloads from different chats can reach this executor out of order.
        state.mcp_invalidated_at = state.mcp_invalidated_at.max(Some(reloaded_at));
    }

    pub(crate) fn cached_mcp_inputs(
        &self,
        cwd: &PathUri,
    ) -> Result<Arc<ExecutorPolicyInputs>, &'static str> {
        let inputs = {
            let state = self.executor_config.state();
            let inputs = state.mcp.as_ref().ok_or("empty")?;
            // A read started before reload can finish after it. Treat ties as stale.
            if state
                .mcp_invalidated_at
                .is_some_and(|at| inputs.read.started_at <= at)
            {
                return Err("mcp_config_reloaded");
            }
            Arc::clone(inputs)
        };
        inputs.read.check_executor(self, cwd)?;
        Ok(inputs)
    }

    /// Reuse raw inputs for this attachment. The caller provides a lazy combined read so it
    /// can enforce its own capability deadline and retry policy without running on a hit.
    pub async fn read_policy_inputs<E>(
        self: &Arc<Self>,
        cwd: &PathUri,
        ttl: impl Fn() -> Duration,
        max_age: Option<Duration>,
        fetch: impl Future<Output = Result<(EnvironmentConfigReadResponse, EnvironmentInfo), E>>,
    ) -> Result<Arc<ExecutorPolicyInputs>, E> {
        let max_age = max_age.unwrap_or(Duration::MAX);
        let initial_ttl = ttl();
        if initial_ttl.is_zero() || max_age.is_zero() {
            return self
                .load_policy_inputs(cwd, /*cacheable*/ false, ttl, fetch)
                .await;
        }
        if let Ok(inputs) = self
            .executor_config
            .get_policy(self, cwd, initial_ttl, max_age)
        {
            return Ok(inputs);
        }
        let _refresh = self
            .executor_config
            .refresh
            .acquire()
            .await
            .unwrap_or_else(|_| unreachable!("the private refresh semaphore is never closed"));
        // A concurrent refresh may have filled the slot while we waited.
        match self.executor_config.get_policy(self, cwd, ttl(), max_age) {
            Ok(inputs) => return Ok(inputs),
            Err(reason) => log_config_cache_miss("policy", reason),
        }
        self.load_policy_inputs(cwd, /*cacheable*/ true, ttl, fetch)
            .await
    }

    /// Reserve before scheduling. A prewarm never queues behind an active refresh.
    pub fn try_prewarm_policy_inputs<E, T, F>(
        self: Arc<Self>,
        cwd: PathUri,
        ttl: T,
        fetch: F,
    ) -> Option<impl Future<Output = ()> + use<E, T, F>>
    where
        T: Fn() -> Duration,
        F: Future<Output = Result<(EnvironmentConfigReadResponse, EnvironmentInfo), E>>,
    {
        if ttl().is_zero() {
            return None;
        }
        let refresh = Arc::clone(&self.executor_config.refresh)
            .try_acquire_owned()
            .ok()?;
        Some(async move {
            let _refresh = refresh;
            if !ttl().is_zero() {
                let _ = self
                    .load_policy_inputs(&cwd, /*cacheable*/ true, ttl, fetch)
                    .await;
            }
        })
    }

    async fn load_policy_inputs<E>(
        self: &Arc<Self>,
        cwd: &PathUri,
        cacheable: bool,
        ttl: impl Fn() -> Duration,
        fetch: impl Future<Output = Result<(EnvironmentConfigReadResponse, EnvironmentInfo), E>>,
    ) -> Result<Arc<ExecutorPolicyInputs>, E> {
        let read = self.begin_config_read(cwd);
        let (config, info) = fetch.await?;
        let inputs = Arc::new(ExecutorPolicyInputs {
            config: Arc::new(config),
            info,
            read,
        });
        if cacheable && inputs.read.check_executor(self, cwd).is_ok() {
            let ttl = ttl();
            let policy = (inputs.started_at().elapsed() < ttl).then(|| Arc::clone(&inputs));
            let mut state = self.executor_config.state();
            state.policy = policy;
            state.mcp = Some(Arc::clone(&inputs));
        }
        Ok(inputs)
    }
}
