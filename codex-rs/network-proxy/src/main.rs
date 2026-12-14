#![deny(clippy::print_stdout, clippy::print_stderr)]

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use clap::Parser;
use codex_network_proxy::ConfigReloader;
use codex_network_proxy::ConfigReloaderFuture;
use codex_network_proxy::ConfigState;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::NetworkProxyState;
use codex_network_proxy::Platform;
use codex_network_proxy::StaticNetworkProxyConfig;
use std::io::Read;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

const MAX_CONFIG_BYTES: usize = 1024 * 1024;

#[derive(Debug, Parser)]
#[command(name = "codex-network-proxy", about = "Codex network policy proxy")]
struct Args {
    /// Standalone JSON configuration containing a `network` object.
    #[arg(long, value_name = "PATH")]
    config: PathBuf,
    /// Reject unknown config fields and require explicit managed constraints.
    #[arg(long)]
    strict: bool,
    /// Ask a trusted Unix socket about destinations missing from an expandable allowlist.
    #[cfg(unix)]
    #[arg(long, value_name = "PATH", requires = "strict")]
    policy_socket: Option<PathBuf>,
}

impl Args {
    fn parse_config(&self, bytes: &[u8]) -> Result<StaticNetworkProxyConfig> {
        let config = if self.strict {
            StaticNetworkProxyConfig::from_slice_strict(bytes)?
        } else {
            StaticNetworkProxyConfig::from_slice(bytes)?
        };
        #[cfg(unix)]
        if let Some(path) = &self.policy_socket {
            ensure!(
                path.is_absolute(),
                "--policy-socket requires an absolute path"
            );
            ensure!(
                config.constraints.allowlist_expansion_enabled == Some(true),
                "--policy-socket requires constraints.allowlist_expansion_enabled = true"
            );
            // An allowed socket could alias the policy socket after startup.
            ensure!(
                config.network.dangerously_allow_all_unix_sockets != Some(true)
                    && config.network.allow_unix_sockets().is_empty(),
                "--policy-socket cannot be combined with workload Unix socket grants"
            );
        }
        Ok(config)
    }
}

#[cfg(unix)]
async fn connect_policy(path: &Path) -> Result<tokio::net::UnixStream> {
    use std::os::unix::fs::FileTypeExt as _;
    use std::os::unix::fs::MetadataExt as _;
    ensure!(
        path.is_absolute() && path.canonicalize()? == path,
        "callback path must be absolute without symlinks"
    );
    let metadata = std::fs::symlink_metadata(path)?;
    let parent = std::fs::metadata(
        path.parent()
            .ok_or_else(|| anyhow::anyhow!("callback parent missing"))?,
    )?;
    ensure!(
        metadata.file_type().is_socket()
            && metadata.mode() & 0o077 == 0
            && parent.is_dir()
            && parent.mode() & 0o077 == 0
            && parent.uid() == metadata.uid(),
        "callback socket and directory must be private and have the same owner"
    );
    let stream = tokio::net::UnixStream::connect(path).await?;
    ensure!(
        stream.peer_cred()?.uid() == metadata.uid(),
        "unexpected controller UID"
    );
    Ok(stream)
}

#[cfg(unix)]
struct SocketPolicy {
    path: PathBuf,
    slots: tokio::sync::Semaphore,
}

#[cfg(unix)]
impl codex_network_proxy::NetworkPolicyDecider for SocketPolicy {
    fn decide(
        &self,
        request: codex_network_proxy::NetworkPolicyRequest,
    ) -> codex_network_proxy::NetworkPolicyDeciderFuture<'_> {
        use codex_network_proxy::NetworkDecision;
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;

        #[derive(serde::Serialize)]
        struct Destination {
            host: String,
            port: u16,
        }

        Box::pin(async move {
            // The wire describes a TCP destination and carries no transport selector.
            if request.protocol == codex_network_proxy::NetworkProtocol::Socks5Udp {
                return NetworkDecision::deny("not_allowed");
            }
            let Ok(_slot) = self.slots.try_acquire() else {
                return NetworkDecision::deny("policy_busy");
            };
            // A fresh stream binds the answer to this request and closes on cancellation.
            let exchange = async {
                let mut stream = connect_policy(&self.path).await?;
                let mut question = serde_json::to_vec(&Destination {
                    host: request.host,
                    port: request.port,
                })?;
                question.push(b'\n');
                stream.write_all(&question).await?;

                // Require EOF after one answer, never accept a truncated "true" prefix.
                const MAX_REPLY: usize = 16;
                let mut reply = Vec::new();
                stream
                    .take((MAX_REPLY + 1) as u64)
                    .read_to_end(&mut reply)
                    .await?;
                ensure!(reply.len() <= MAX_REPLY, "oversized policy reply");
                Ok::<_, anyhow::Error>(serde_json::from_slice::<bool>(&reply)?)
            };
            match tokio::time::timeout(std::time::Duration::from_secs(30), exchange).await {
                Ok(Ok(true)) => NetworkDecision::Allow,
                Ok(Ok(false)) => NetworkDecision::deny("policy_denied"),
                Ok(Err(_)) => NetworkDecision::deny("policy_unavailable"),
                Err(_) => NetworkDecision::deny("policy_timeout"),
            }
        })
    }
}

struct StaticConfigReloader {
    state: ConfigState,
}

impl ConfigReloader for StaticConfigReloader {
    fn source_label(&self) -> String {
        "standalone network proxy config".to_string()
    }

    fn maybe_reload(&self) -> ConfigReloaderFuture<'_, Option<ConfigState>> {
        Box::pin(async { Ok(None) })
    }

    fn reload_now(&self) -> ConfigReloaderFuture<'_, ConfigState> {
        Box::pin(async { Ok(self.state.clone()) })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();
    let args = Args::parse();
    let mut bytes = Vec::new();
    std::fs::File::open(&args.config)
        .with_context(|| {
            format!(
                "failed to read network proxy config: {}",
                args.config.display()
            )
        })?
        .take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_CONFIG_BYTES,
        "network proxy config exceeds {MAX_CONFIG_BYTES} bytes"
    );
    let config = args
        .parse_config(&bytes)
        .with_context(|| format!("invalid network proxy config: {}", args.config.display()))?;
    let config_state = config
        .build_state(Platform::native())
        .context("failed to initialize network proxy policy")?;
    let reloader = Arc::new(StaticConfigReloader {
        state: config_state.clone(),
    });
    let state = Arc::new(NetworkProxyState::from_standalone_config(
        config_state,
        reloader,
    ));
    let builder = NetworkProxy::builder();
    #[cfg(unix)]
    let builder = if let Some(path) = args.policy_socket {
        builder.policy_decider(SocketPolicy {
            path,
            slots: tokio::sync::Semaphore::new(32),
        })
    } else {
        builder
    };
    builder
        .state(state)
        .build_standalone()
        .await?
        .run()
        .await?
        .wait()
        .await
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
