//! Single-stream OpenSSH ProxyCommand. Only the verified gateway receives credentials.
//! OpenSSH owns SSH authentication, host-key verification, and all stdio bytes.
use std::future::Future;
use std::io::Read;
use std::num::NonZeroU16;

use anyhow::Context;
use anyhow::Result;
use anyhow::ensure;
use http::HeaderMap;
use http::HeaderValue;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;

use super::Args;
use super::ProxyTarget;
use super::SetupError;
use super::transport::Config as TransportConfig;

// Only gateways shipped with the CLI may receive the signed-in account's credential.
pub(super) const PUBLIC_GATEWAY: &str = "https://codex-portals.api.openai.com";
pub(super) const GATEWAY_ORIGINS: &[&str] = &[PUBLIC_GATEWAY];

impl Args {
    fn ssh_destination(&self) -> Result<(ProxyTarget, HeaderMap)> {
        if let Some(target) = self.target {
            ensure!(
                target.is_ipv4() && target.port() != 0 && self.token_file.is_some(),
                "invalid legacy CONNECT target"
            );
            return Ok((
                ProxyTarget::parse(&self.proxy_url, GATEWAY_ORIGINS, &target.to_string())?,
                HeaderMap::new(),
            ));
        }
        let environment_id = self
            .environment_id
            .as_deref()
            .context("missing environment ID")?;
        ensure!(
            (1..=256).contains(&environment_id.len())
                && environment_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
            "invalid environment ID"
        );
        let host = self.proxy_url.host_str().context("missing gateway host")?;
        let authority = format!("{host}:{}", self.proxy_url.port().unwrap_or(443));
        let target = ProxyTarget::parse(&self.proxy_url, GATEWAY_ORIGINS, &authority)?;
        let mut headers = HeaderMap::new();
        headers.insert("x-portals-auth-mode", HeaderValue::from_static("oauth"));
        headers.insert(
            "x-portals-environment-id",
            HeaderValue::from_str(environment_id)?,
        );
        headers.insert(
            "x-portals-port",
            self.port.map_or(/*default*/ 22, NonZeroU16::get).into(),
        );
        Ok((target, headers))
    }
}

fn oauth_bearer(token: &str) -> Result<HeaderValue> {
    let unpadded = token.trim_end_matches('=');
    ensure!(
        !unpadded.is_empty()
            && token.len() < super::MAX_TOKEN_BYTES
            && unpadded
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b)),
        "invalid access token"
    );
    let mut bearer =
        HeaderValue::from_str(&format!("Bearer {token}")).context("invalid access token")?;
    bearer.set_sensitive(true);
    Ok(bearer)
}

pub async fn run_ssh_proxy_from_file(args: Args, stdout: impl AsyncWrite + Unpin) -> Result<()> {
    let path = args.token_file.clone().context("missing token file")?;
    run_ssh_proxy(
        args,
        async move {
            let mut file = std::fs::File::open(&path).context("opening private token file")?;
            let metadata = file.metadata()?;
            ensure!(
                metadata.is_file() && metadata.len() < super::MAX_TOKEN_BYTES as u64,
                "invalid private token file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    metadata.permissions().mode() & 0o077 == 0,
                    "token file must be private"
                );
            }
            std::fs::remove_file(&path).context("removing one-use token file")?;
            let mut token = String::new();
            file.read_to_string(&mut token)?;
            Ok(token)
        },
        stdout,
    )
    .await
}

/// Relay one SSH session. Poll the active account's token only after verifying the gateway.
pub async fn run_ssh_proxy(
    args: Args,
    access_token: impl Future<Output = Result<String>>,
    stdout: impl AsyncWrite + Unpin,
) -> Result<()> {
    let (target, headers) = args.ssh_destination()?;
    let mode = match (args.target, args.transport) {
        (Some(_), super::transport::Mode::Websocket) => {
            anyhow::bail!("WebSocket requires native OAuth")
        }
        (Some(_), _) => super::transport::Mode::Connect,
        (None, mode) => mode,
    };
    let tunnel = TransportConfig::new(super::tls_config()?)?
        .open(
            &target,
            async { target.request(headers, oauth_bearer(&access_token.await?)?) },
            mode,
        )
        .await
        .map_err(safe_tunnel_error)?;

    // OpenSSH needs EOF when the peer finishes, even if it still holds stdin open.
    // A detached blocking reader lets the Tokio runtime exit in that case.
    let (mut input, reader) = tokio::io::duplex(64 * 1024);
    let runtime = tokio::runtime::Handle::current();
    let (outcome, input_done) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("ssh-stdin".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0; 16 * 1024];
            let result = loop {
                match stdin.read(&mut buf) {
                    Ok(0) => break Ok(()),
                    Ok(n) => {
                        if let Err(err) = runtime.block_on(input.write_all(&buf[..n])) {
                            break Err(err);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(err) => break Err(err),
                }
            };
            let _ = outcome.send(result);
        })?;
    let relay = tunnel.relay(reader, stdout);
    let forward = async {
        tokio::pin!(relay);
        tokio::select! {
            result = &mut relay => result,
            result = input_done => { result??; relay.await }
        }
    };
    let result = forward.await;
    // A peer's close reason can contain arbitrary text. Only surface the HTTP status.
    result.map_err(safe_tunnel_error)
}

fn safe_tunnel_error(err: anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<SetupError>() {
        Some(SetupError::Rejected(status) | SetupError::ConnectBlocked(status)) => {
            SetupError::Rejected(*status).into()
        }
        Some(SetupError::Timeout) => SetupError::Timeout.into(),
        Some(SetupError::UpgradeRejected(status)) => SetupError::UpgradeRejected(*status).into(),
        _ => anyhow::anyhow!("SSH tunnel stream failed"),
    }
}

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod tests;
