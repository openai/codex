#![deny(clippy::print_stdout, clippy::print_stderr)]

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use clap::Parser;
use codex_network_proxy::ConfigReloader;
use codex_network_proxy::ConfigReloaderFuture;
use codex_network_proxy::ConfigState;
use codex_network_proxy::NetworkMitmCaConfig;
use codex_network_proxy::NetworkProxy;
use codex_network_proxy::NetworkProxyState;
use codex_network_proxy::Platform;
use codex_network_proxy::StaticNetworkProxyConfig;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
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
    #[cfg_attr(target_os = "linux", arg(required_unless_present = "policy_session"))]
    #[cfg_attr(not(target_os = "linux"), arg(required = true))]
    config: Option<PathBuf>,
    /// Obtain policy from the controller and exit when its lifetime stream closes.
    #[cfg(target_os = "linux")]
    #[arg(long, requires = "policy_socket", conflicts_with = "config")]
    policy_session: bool,
    /// Reject unknown config fields and require explicit managed constraints.
    #[arg(long)]
    strict: bool,
    /// Ask a trusted Unix socket about destinations missing from an expandable allowlist.
    #[cfg(unix)]
    #[arg(long, value_name = "PATH", requires = "strict")]
    policy_socket: Option<PathBuf>,
    /// Review individual HTTP requests on allowlist misses. Never grant an opaque tunnel.
    #[cfg(unix)]
    #[arg(long, requires = "policy_socket")]
    review_requests: bool,
    /// Host-local HTTP listener, independent of the exported policy endpoint.
    #[arg(long, value_parser = parse_loopback_addr)]
    http_addr: Option<SocketAddr>,
    /// Host-local SOCKS listener, independent of the exported policy endpoint.
    #[arg(long, value_parser = parse_loopback_addr)]
    socks_addr: Option<SocketAddr>,
    /// Publish listener addresses atomically at a fresh path protected from workload writes.
    #[arg(long, value_name = "PATH")]
    ready_file: Option<PathBuf>,
    /// Use direct upstream transport even if policy permits environment proxies.
    #[arg(long)]
    ignore_proxy_env: bool,
    /// Host-owned certificate material for the policy's TLS interception.
    #[arg(long, requires = "mitm_ca_key", value_name = "PATH")]
    mitm_ca_certificate: Option<String>,
    /// Host-owned private key; never expose this file to the workload.
    #[arg(long, requires = "mitm_ca_certificate", value_name = "PATH")]
    mitm_ca_key: Option<String>,
}

fn parse_loopback_addr(value: &str) -> Result<SocketAddr> {
    let addr: SocketAddr = value.parse()?;
    ensure!(
        addr.ip().is_loopback(),
        "listener override must be loopback-only"
    );
    Ok(addr)
}

// Neither the controller read nor runtime shutdown can wait for a stalled
// filesystem. Tokio joins started spawn_blocking tasks even after cancellation.
async fn readiness_io<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = send.send(operation());
    })?;
    receive.await?
}

async fn stage_readiness(
    path: &Path,
    proxy: &NetworkProxy,
    socks_enabled: bool,
) -> Result<tempfile::NamedTempFile> {
    let local = proxy.local_runtime().context("missing proxy listeners")?;
    let parent = path
        .parent()
        .context("missing readiness directory")?
        .to_owned();
    let status = serde_json::json!({
        "http_addr": local.http_addr(),
        "socks_addr": socks_enabled.then(|| local.socks_addr()),
    });
    readiness_io(move || {
        let mut staging =
            tempfile::NamedTempFile::new_in(parent).context("create readiness staging file")?;
        staging.write_all(&serde_json::to_vec(&status)?)?;
        staging.as_file().sync_all()?;
        Ok(staging)
    })
    .await
}

async fn publish_readiness(
    path: &Path,
    staging: tempfile::NamedTempFile,
) -> Result<tempfile::TempPath> {
    let path = path.to_owned();
    readiness_io(move || {
        // Only take responsibility for cleanup after a successful, no-clobber link.
        // If the controller disconnected, the undelivered guard removes the marker.
        std::fs::hard_link(staging.path(), &path).context("publish readiness at a new path")?;
        Ok(tempfile::TempPath::try_from_path(path)?)
    })
    .await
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
    review_requests: bool,
    controller_pid: Option<i32>,
    path: PathBuf,
    slots: tokio::sync::Semaphore,
}

#[cfg(unix)]
impl codex_network_proxy::NetworkPolicyDecider for SocketPolicy {
    fn decide(
        &self,
        request: codex_network_proxy::NetworkPolicyRequest,
    ) -> codex_network_proxy::NetworkPolicyDeciderFuture<'_> {
        self.ask(request, /*transaction*/ None)
    }

    fn reviews_requests(&self) -> bool {
        self.review_requests
    }

    fn decide_transaction(
        &self,
        request: codex_network_proxy::NetworkPolicyRequest,
        transaction: codex_network_proxy::HttpTransaction,
    ) -> codex_network_proxy::NetworkPolicyDeciderFuture<'_> {
        self.ask(request, Some(transaction))
    }
}

#[cfg(unix)]
impl SocketPolicy {
    fn ask(
        &self,
        request: codex_network_proxy::NetworkPolicyRequest,
        transaction: Option<codex_network_proxy::HttpTransaction>,
    ) -> codex_network_proxy::NetworkPolicyDeciderFuture<'_> {
        use codex_network_proxy::NetworkDecision;
        use tokio::io::AsyncReadExt as _;
        use tokio::io::AsyncWriteExt as _;

        #[derive(serde::Serialize)]
        struct Destination {
            host: String,
            port: u16,
            #[serde(skip_serializing_if = "Option::is_none")]
            protocol: Option<codex_network_proxy::NetworkProtocol>,
            #[serde(skip_serializing_if = "Option::is_none")]
            transaction: Option<codex_network_proxy::HttpTransaction>,
        }

        Box::pin(async move {
            // Neither protocol permits UDP escalation.
            if request.protocol == codex_network_proxy::NetworkProtocol::Socks5Udp
                || self.review_requests != transaction.is_some()
            {
                return NetworkDecision::deny("not_allowed");
            }
            let Ok(_slot) = self.slots.try_acquire() else {
                return NetworkDecision::deny("policy_busy");
            };
            // A fresh stream binds the answer to this request and closes on cancellation.
            let exchange = async {
                let mut stream = connect_policy(&self.path).await?;
                if let Some(pid) = self.controller_pid {
                    ensure!(stream.peer_cred()?.pid() == Some(pid), "controller changed");
                }
                let mut question = serde_json::to_vec(&Destination {
                    host: request.host,
                    port: request.port,
                    protocol: (self.controller_pid.is_some() || self.review_requests)
                        .then_some(request.protocol),
                    transaction,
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
                // An older destination-only engine cannot accidentally approve a transaction.
                Ok::<_, anyhow::Error>(if self.review_requests {
                    serde_json::from_slice::<&str>(&reply).is_ok_and(|s| s == "allow_once")
                } else {
                    serde_json::from_slice::<bool>(&reply)?
                })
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

impl Args {
    async fn build_proxy(
        &self,
        mut config: StaticNetworkProxyConfig,
        controller_pid: Option<i32>,
    ) -> Result<NetworkProxy> {
        if let (Some(certificate_file), Some(private_key_file)) =
            (&self.mitm_ca_certificate, &self.mitm_ca_key)
        {
            config.network.mitm_ca = Some(NetworkMitmCaConfig {
                certificate_file: certificate_file.clone(),
                private_key_file: private_key_file.clone(),
            });
        }
        ensure!(
            config.network.mitm || config.network.mitm_ca.is_none(),
            "CA override requires TLS interception in a policy"
        );
        if self.ignore_proxy_env {
            config.network.allow_upstream_proxy = false;
        }
        ensure!(
            self.ready_file.is_none() || config.network.enabled,
            "disabled proxy cannot publish readiness"
        );
        #[cfg(unix)]
        if self.review_requests {
            ensure!(
                !config.network.allow_upstream_proxy,
                "request review requires direct transport"
            );
            ensure!(
                !config.network.mitm || config.network.mitm_ca.is_some(),
                "reviewed TLS requires host-owned CA material"
            );
        }
        let config_state = config
            .build_state(Platform::native())
            .context("failed to initialize network proxy policy")?;
        let reloader = Arc::new(StaticConfigReloader {
            state: config_state.clone(),
        });
        #[cfg(not(unix))]
        let _ = controller_pid;
        let state = NetworkProxyState::from_standalone_config(config_state, reloader);
        let mut builder = NetworkProxy::builder().state(Arc::new(state));
        if self.ready_file.is_some() || self.http_addr.is_some() || self.socks_addr.is_some() {
            builder = builder.reserve_listeners();
        }
        #[cfg(unix)]
        if let Some(path) = &self.policy_socket {
            builder = builder.policy_decider(SocketPolicy {
                review_requests: self.review_requests,
                path: path.clone(),
                controller_pid,
                slots: tokio::sync::Semaphore::new(32),
            });
        }
        if let Some(addr) = self.http_addr {
            builder = builder.http_addr(addr);
        }
        if let Some(addr) = self.socks_addr {
            builder = builder.socks_addr(addr);
        }
        builder.build_standalone().await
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
    run(Args::parse()).await
}

async fn run(args: Args) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut lease = None;
    let (config, controller_pid) = if let Some(path) = &args.config {
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .with_context(|| format!("failed to read network proxy config: {}", path.display()))?
            .take((MAX_CONFIG_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= MAX_CONFIG_BYTES,
            "network proxy config exceeds {MAX_CONFIG_BYTES} bytes"
        );
        let config = args
            .parse_config(&bytes)
            .with_context(|| format!("invalid network proxy config: {}", path.display()))?;
        (config, None)
    } else {
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("missing --config");
        #[cfg(target_os = "linux")]
        {
            use tokio::io::AsyncReadExt as _;
            let path = args
                .policy_socket
                .as_ref()
                .context("missing policy socket")?;
            ensure!(
                args.policy_session && args.strict,
                "expected a strict policy session"
            );
            let handshake = async {
                let mut stream = connect_policy(path).await?;
                let pid = stream
                    .peer_cred()?
                    .pid()
                    .filter(|pid| *pid > 0)
                    .context("missing controller PID")?;
                let size = stream.read_u32().await? as usize;
                ensure!(size <= MAX_CONFIG_BYTES, "oversized session config");
                let mut bytes = vec![0; size];
                stream.read_exact(&mut bytes).await?;
                let (document, reviews): (String, Vec<String>) = serde_json::from_slice(&bytes)?;
                let mut config = args.parse_config(document.as_bytes())?;
                config.network.review_domains = reviews;
                lease = Some(stream);
                Ok::<_, anyhow::Error>((config, Some(pid)))
            };
            tokio::time::timeout(std::time::Duration::from_secs(10), handshake).await??
        }
    };
    let serve = async {
        let socks_enabled = config.network.enable_socks5;
        let proxy = args.build_proxy(config, controller_pid).await?;
        let ready = if let Some(path) = &args.ready_file {
            Some((path, stage_readiness(path, &proxy, socks_enabled).await?))
        } else {
            None
        };
        let handle = proxy.run().await?;
        let _marker = if let Some((path, staging)) = ready {
            Some(publish_readiness(path, staging).await?)
        } else {
            None
        };
        handle.wait().await
    };
    #[cfg(target_os = "linux")]
    if let Some(mut stream) = lease {
        use tokio::io::AsyncReadExt as _;
        return tokio::select! {
            biased;
            _ = stream.read_u8() => Err(anyhow::anyhow!("policy session ended")),
            result = serve => result,
        };
    }
    serve.await
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
