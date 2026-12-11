#![cfg(test)]

//! Exercise file credential redemption from attributed proxy ingress to a TLS origin.

use super::*;
use crate::CredentialFileExtraction::WholeFile;
use crate::NetworkProxy;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use pretty_assertions::assert_eq;
use rama_core::ServiceInput;
use rama_tls_rustls::dep::pki_types::CertificateDer;
use rama_tls_rustls::dep::pki_types::ServerName;
use rama_tls_rustls::dep::tokio_rustls::TlsConnector;
use rama_tls_rustls::dep::tokio_rustls::client::TlsStream;
use std::net::SocketAddr;
use tokio::net::TcpStream;

const PASSWORD: &str = "synthetic-password";

fn basic(password: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("alice:{password}")))
}

async fn prepare_file(proxy: &NetworkProxy, route: &str) -> Result<Option<Vec<u8>>> {
    proxy
        .prepare_credential_file(PASSWORD.as_bytes(), WholeFile, &[route.to_owned()])
        .await
}

async fn file_proxy(
    ca: Arc<ManagedMitmCa>,
    config: NetworkProxyConfig,
    upstream_roots: rustls::RootCertStore,
) -> Result<(NetworkProxy, Arc<NetworkProxyState>)> {
    crate::certs::TEST_MITM_CA
        .scope(ca, async {
            let mut compiled = crate::ConfigState::new(
                config,
                crate::NetworkProxyConstraints::default(),
                crate::Platform::native(),
            )?;
            Arc::get_mut(compiled.mitm.as_mut().expect("MITM enabled"))
                .expect("new MITM configuration")
                .upstream_tls_root_store = Arc::new(upstream_roots);
            let state = Arc::new(network_proxy_state_for_policy(NetworkProxyConfig::default()));
            state.replace_config_state(compiled).await?;
            let proxy = NetworkProxy::builder()
                .state(Arc::clone(&state))
                .managed_proxy_routing(crate::ManagedProxyRouting::DedicatedListeners)
                .build()
                .await?;
            Ok((proxy, state))
        })
        .await
}

async fn attributed_tunnel(
    addr: SocketAddr,
    token: &str,
    authority: &str,
    connector: &TlsConnector,
) -> Result<TlsStream<TcpStream>> {
    let mut client = TcpStream::connect(addr).await?;
    let mut frame = Vec::new();
    crate::write_attribution_frame(&mut frame, token)?;
    client.write_all(&frame).await?;
    client
        .write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes())
        .await?;
    assert!(
        read_http_head(&mut client)
            .await
            .starts_with("HTTP/1.1 200")
    );
    Ok(connector
        .connect(ServerName::try_from("localhost")?, client)
        .await?)
}

#[tokio::test]
async fn only_the_issuing_command_can_redeem_a_file_placeholder() -> Result<()> {
    let dir = tempdir()?;
    let (listener, acceptor, origin_roots) = tls_listener(b"http/1.1").await;
    let port = listener.local_addr()?.port();
    let authority = format!("localhost:{port}");
    let route = format!("https://{authority}/private");
    let ca = ManagedMitmCa::for_test(dir.path())?;
    let mut config = NetworkProxyConfig {
        enabled: true,
        allow_local_binding: Some(false),
        allow_upstream_proxy: false,
        mode: NetworkMode::Full,
        ..Default::default()
    };
    config.set_credential_broker_enabled(/*enabled*/ true);
    config.set_allowed_domains(vec!["localhost".to_owned()]);
    let (proxy, state) = file_proxy(Arc::clone(&ca), config, origin_roots.clone()).await?;
    let proxy_addr = proxy.local_runtime().unwrap().http_addr();
    let handle = proxy.run().await?;
    // The two trusted bridge tokens are the only distinction between these commands.
    let command = |token: &str| {
        proxy.for_execution(
            "same-environment",
            "same-registration-id",
            token.to_owned(),
            /*environment_policy*/ None,
            /*fallback_policy_decider*/ None,
        )
    };
    let issuer = command("issuer-token")?;
    assert!(command("issuer-token").is_err());
    let sibling = command("sibling-token")?;
    let file = issuer
        .prepare_credential_file(
            format!("{PASSWORD}\r\n").as_bytes(),
            WholeFile,
            std::slice::from_ref(&route),
        )
        .await?
        .expect("masked file");
    let placeholder = std::str::from_utf8(&file)?
        .strip_suffix("\r\n")
        .expect("the masked file retains its line ending");
    assert_ne!(placeholder, PASSWORD);
    let masked = basic(placeholder);
    let real = basic(PASSWORD);

    // Either the MITM proxy or the passthrough origin may terminate a client's TLS connection.
    let mut roots = origin_roots;
    roots.add(CertificateDer::from_pem_file(ca.certificate_path())?)?;
    let client = TlsConnector::from(Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ));
    let (observed, mut received) = mpsc::unbounded_channel();
    let handler = service_fn(move |request: Request| {
        let auth = request.headers()["authorization"]
            .to_str()
            .expect("ASCII authorization");
        observed
            .send((request.uri().path().to_owned(), auth.to_owned()))
            .expect("record request");
        let response = Response::builder()
            .header("content-length", "0")
            .body(Body::empty())
            .expect("empty response");
        std::future::ready(Ok::<_, std::convert::Infallible>(response))
    });
    let requests = async {
        let mut owner_tunnel =
            attributed_tunnel(proxy_addr, "issuer-token", &authority, &client).await?;
        let mut check = async |stream: &mut TlsStream<TcpStream>,
                               path: &str,
                               sent: &str,
                               expected: &str|
               -> Result<()> {
            let request = format!(
                "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAuthorization: {sent}\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await?;
            assert!(read_http_head(stream).await.starts_with("HTTP/1.1 200"));
            assert_eq!(
                received.recv().await,
                Some((path.to_owned(), expected.to_owned()))
            );
            Ok(())
        };
        let mut sibling_tunnel =
            attributed_tunnel(proxy_addr, "sibling-token", &authority, &client).await?;
        let basic_user =
            |user: &str| format!("Basic {}", STANDARD.encode(format!("{user}:literal")));
        for (sent, expected) in [
            (masked.clone(), real.clone()),
            (basic_user(placeholder), basic_user(PASSWORD)),
            (
                format!("Bearer {placeholder}"),
                format!("Bearer {PASSWORD}"),
            ),
        ] {
            check(&mut owner_tunnel, "/private/download", &sent, &expected).await?;
            check(&mut sibling_tunnel, "/private/download", &sent, &sent).await?;
        }
        check(&mut owner_tunnel, "/private-sibling", &masked, &masked).await?;
        drop(issuer);
        // This TLS connection was authenticated before the issuing command exited.
        check(&mut owner_tunnel, "/private/download", &masked, &masked).await?;

        let file = prepare_file(&sibling, &route).await?.expect("masked file");
        let previous = basic(std::str::from_utf8(&file)?);
        let mut before_reload =
            attributed_tunnel(proxy_addr, "sibling-token", &authority, &client).await?;
        check(&mut before_reload, "/private", &previous, &real).await?;
        state.set_network_mode(NetworkMode::Limited).await?;
        assert!(prepare_file(&sibling, &route).await.is_err());
        check(&mut before_reload, "/private", &previous, &previous).await?;

        let fresh = command("fresh-token")?;
        let file = prepare_file(&fresh, &route).await?.expect("masked file");
        let current = basic(std::str::from_utf8(&file)?);
        assert_ne!(current, previous);
        let mut after_reload =
            attributed_tunnel(proxy_addr, "fresh-token", &authority, &client).await?;
        check(&mut after_reload, "/private", &current, &real).await?;
        check(&mut before_reload, "/private", &current, &current).await?;
        let peer = command("peer-token")?;
        fresh.revoke_credential_files();
        assert!(prepare_file(&fresh, &route).await.is_err());
        assert!(prepare_file(&peer, &route).await?.is_some());
        check(&mut after_reload, "/private", &current, &current).await?;
        anyhow::Ok(())
    };
    tokio::pin!(requests);
    let mut sessions = JoinSet::new();
    timeout(FORWARD_TIMEOUT, async {
        loop {
            tokio::select! {
                result = &mut requests => return result,
                Some(result) = sessions.join_next() => result??,
                accepted = listener.accept() => {
                    let (socket, _) = accepted?;
                    let acceptor = acceptor.clone();
                    let handler = handler.clone();
                    sessions.spawn(async move {
                        let stream = acceptor.accept(socket).await?;
                        HttpServer::http1().service(handler).serve(ServiceInput::new(stream)).await
                            .map_err(|error| anyhow::anyhow!("serve TLS origin: {error}"))
                    });
                }
            }
        }
    })
    .await??;
    sessions.shutdown().await;
    handle.shutdown().await
}

#[tokio::test]
async fn file_registration_checks_the_live_proxy_policy() -> Result<()> {
    let dir = tempdir()?;
    let ca = ManagedMitmCa::for_test(dir.path())?;
    let mut config = NetworkProxyConfig {
        enabled: true,
        allow_local_binding: Some(true),
        ..Default::default()
    };
    let route = "https://service.example:8443/private";
    config.credential_providers.insert(
        "side".to_owned(),
        crate::CredentialProviderConfig {
            env: vec!["SIDE_KEY".to_owned()],
            patterns: vec!["provider_[a-z]{24}".to_owned()],
            url_prefixes: vec![route.to_owned()],
            auth: vec![crate::CredentialAuthMethod::Header],
            header: Some("x-api-key".to_owned()),
            ..Default::default()
        },
    );
    config.set_credential_broker_enabled(/*enabled*/ true);
    let (proxy, state) =
        file_proxy(Arc::clone(&ca), config, rustls::RootCertStore::empty()).await?;
    let command = proxy.for_execution(
        "environment",
        "command",
        "token".to_owned(),
        /*environment_policy*/ None,
        /*fallback_policy_decider*/ None,
    )?;
    assert!(prepare_file(&proxy, route).await.is_err());
    assert!(
        prepare_file(&command, "https://localhost/private")
            .await
            .is_err()
    );
    let file = prepare_file(&command, route).await?.expect("masked file");
    let masked = basic(std::str::from_utf8(&file)?);
    let api_key = "provider_abcdefghijklmnopqrstuvwx";
    let mut env = HashMap::from([("SIDE_KEY".to_owned(), api_key.to_owned())]);
    command.apply_to_env(&mut env)?;
    assert_ne!(env["SIDE_KEY"], api_key);
    let attributed = state
        .for_execution_token("token")
        .expect("registered command");
    let forwarded = |destination: &str| -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", masked.parse()?);
        headers.insert("x-api-key", env["SIDE_KEY"].parse()?);
        attributed.inject_mitm_request_credentials(destination, &mut headers);
        Ok(headers)
    };
    let authorized = forwarded(route)?;
    assert_eq!(authorized["authorization"], basic(PASSWORD));
    assert_eq!(authorized["x-api-key"], api_key);
    for ineligible in [
        "https://other.example:8443/private",
        "https://service.example/private",
        "http://service.example:8443/private",
        "https://service.example:8443/private/../public",
        "https://service.example:8443/private/%2fsibling",
    ] {
        assert_eq!(
            forwarded(ineligible)?["authorization"],
            masked,
            "{ineligible}"
        );
    }

    let mut config = proxy.current_cfg().await?;
    config.mitm_hooks.push(MitmHookConfig {
        host: "service.example".to_owned(),
        matcher: MitmHookMatchConfig {
            methods: vec!["GET".to_owned()],
            path_prefixes: vec!["/".to_owned()],
            ..Default::default()
        },
        actions: MitmHookActionsConfig {
            strip_request_headers: vec!["x-test-header".to_owned()],
            ..Default::default()
        },
    });
    crate::certs::TEST_MITM_CA
        .scope(ca, async {
            let reloaded =
                crate::ConfigState::new(config, Default::default(), crate::Platform::native())?;
            proxy.replace_config_state(reloaded).await
        })
        .await?;
    assert_eq!(forwarded(route)?["authorization"], masked);
    assert!(prepare_file(&command, route).await.is_err());
    Ok(())
}
