use clap::Parser;
use codex_network_proxy::NetworkMitmCaConfig;
use codex_network_proxy::StaticNetworkProxyConfig;
use pretty_assertions::assert_eq;
use serde_json::json;

#[test]
fn enables_mitm_for_limited_mode_and_hooks() {
    for (network, expected_mitm, expected_ca) in [
        (json!({"enabled": true, "mode": "full"}), false, None),
        (
            json!({"enabled": true, "mode": "full", "mitm": true}),
            true,
            None,
        ),
        (json!({"enabled": true, "mode": "limited"}), true, None),
        (
            json!({
                "enabled": true,
                "mitm_hooks": [{"host": "api.example.com"}]
            }),
            true,
            None,
        ),
        (
            json!({
                "enabled": true,
                "mode": "limited",
                "mitm_ca": {
                    "certificate_file": "/run/proxy/ca.pem",
                    "private_key_file": "/run/proxy/key.pem"
                }
            }),
            true,
            Some(NetworkMitmCaConfig {
                certificate_file: "/run/proxy/ca.pem".to_string(),
                private_key_file: "/run/proxy/key.pem".to_string(),
            }),
        ),
    ] {
        let bytes = serde_json::to_vec(&json!({"network": network, "constraints": {}})).unwrap();
        for parse in [
            StaticNetworkProxyConfig::from_slice,
            StaticNetworkProxyConfig::from_slice_strict,
        ] {
            let config = parse(&bytes).unwrap();
            assert_eq!(
                (config.network.mitm, config.network.mitm_ca),
                (expected_mitm, expected_ca.clone())
            );
        }
    }
}

#[test]
fn accepts_dynamic_domain_socket_and_hook_matcher_keys() {
    let bytes = serde_json::to_vec(&json!({
        "network": {
            "enabled": true,
            "domains": {"api.example.com": "allow"},
            "unix_sockets": {"/tmp/example.sock": "allow"},
            "mitm_hooks": [{
                "host": "api.example.com",
                "match": {
                    "query": {"scope": ["read"]},
                    "headers": {"authorization": ["Bearer token"]}
                }
            }]
        },
        "constraints": {}
    }))
    .unwrap();

    let config = StaticNetworkProxyConfig::from_slice_strict(&bytes).unwrap();

    assert_eq!(
        config.network.allowed_domains(),
        Some(vec!["api.example.com".to_string()])
    );
    assert_eq!(
        config.network.allow_unix_sockets(),
        vec!["/tmp/example.sock".to_string()]
    );
}

#[test]
fn strict_flag_controls_config_parsing() {
    let base = ["codex-network-proxy", "--config", "policy.json"];
    let lenient = super::Args::try_parse_from(base).unwrap();
    let strict = super::Args::try_parse_from(base.into_iter().chain(["--strict"])).unwrap();
    for bytes in [
        br#"{"network":{"enabled":true}}"#.as_slice(),
        br#"{"network":{"enabled":true},"metadata":{"future_setting":true},"constraints":{}}"#,
    ] {
        assert!(lenient.parse_config(bytes).is_ok());
        assert!(strict.parse_config(bytes).is_err());
    }
    assert!(
        strict
            .parse_config(br#"{"network":{"enabled":true},"constraints":{}}"#)
            .is_ok()
    );
    #[cfg(unix)]
    {
        let args = base
            .into_iter()
            .chain(["--policy-socket", "/run/policy.sock"]);
        assert!(super::Args::try_parse_from(args.clone()).is_err());
        let args = super::Args::try_parse_from(args.chain(["--strict"])).unwrap();
        for expandable in [None, Some(false), Some(true)] {
            let bytes = serde_json::to_vec(&json!({
                "network": {"enabled": true},
                "constraints": {"allowlist_expansion_enabled": expandable}
            }))
            .unwrap();
            assert_eq!(args.parse_config(&bytes).is_ok(), expandable == Some(true));
        }
        for network in [
            json!({"enabled": true, "unix_sockets": {"/run/alias": "allow"}}),
            json!({"enabled": true, "dangerously_allow_all_unix_sockets": true}),
        ] {
            let bytes = serde_json::to_vec(&json!({
                "network": network, "constraints": {"allowlist_expansion_enabled": true}
            }))
            .unwrap();
            assert!(args.parse_config(&bytes).is_err());
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_policy_socket_requires_a_complete_grant_for_the_selected_mode() {
    use codex_network_proxy::NetworkDecision;
    use codex_network_proxy::NetworkPolicyDecider as _;
    use codex_network_proxy::NetworkPolicyRequest;
    use codex_network_proxy::NetworkPolicyRequestArgs;
    use codex_network_proxy::NetworkProtocol;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut policy = super::SocketPolicy {
        review_requests: false,
        path: dir.path().canonicalize().unwrap().join("policy"),
        controller_pid: None,
        slots: tokio::sync::Semaphore::new(1),
    };
    let listener = tokio::net::UnixListener::bind(&policy.path).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&policy.path, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(super::connect_policy(&policy.path).await.is_err());
    std::fs::set_permissions(&policy.path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let req = NetworkPolicyRequest::new(NetworkPolicyRequestArgs {
        host: "example.org".into(),
        port: 443,
        protocol: NetworkProtocol::HttpsConnect,
        method: Some("CONNECT".into()),
        command: Some("private command".into()),
        client_addr: None,
        environment_id: None,
        exec_policy_hint: None,
    });
    for (requests, reply, allow) in [
        (true, "true", false),
        (true, r#""allow_once""#, true),
        (true, r#""allow_once" 0"#, false),
        (false, "true\n", true),
        (false, "false", false),
        (false, "true false", false),
        (false, "true                 ", false),
    ] {
        policy.review_requests = requests;
        let mut expected = json!({"host":"example.org","port":443});
        let decision = if requests {
            let transaction = codex_network_proxy::HttpTransaction {
                method: "GET".into(),
                target_sha256: "1".repeat(64),
                headers_sha256: "2".repeat(64),
                body_sha256: "3".repeat(64),
                body_bytes: 0,
            };
            expected["protocol"] = json!("https_connect");
            expected["transaction"] = json!(transaction);
            policy.decide_transaction(req.clone(), transaction)
        } else {
            policy.decide(req.clone())
        };
        let (decision, ()) = tokio::join!(decision, async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut question = String::new();
            tokio::io::BufReader::new(&mut stream)
                .read_line(&mut question)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&question).unwrap(),
                expected
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });
        assert_eq!(decision == NetworkDecision::Allow, allow);
    }
    drop(listener);
    let mut udp = req.clone();
    udp.protocol = NetworkProtocol::Socks5Udp;
    assert_eq!(
        policy.decide(udp).await,
        NetworkDecision::deny("not_allowed")
    );
    assert_eq!(
        policy.decide(req).await,
        NetworkDecision::deny("policy_unavailable")
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn controller_eof_after_policy_precedes_listener_startup() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    use tokio::io::AsyncWriteExt as _;

    let dir = tempfile::tempdir_in("/tmp")?;
    let path = dir.path().canonicalize()?.join("controller");
    let listener = tokio::net::UnixListener::bind(&path)?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    // If startup wins the race, binding this port will fail first.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0")?;
    let args = super::Args::try_parse_from([
        "codex-network-proxy",
        "--strict",
        "--policy-session",
        "--policy-socket",
        path.to_str().unwrap(),
        "--http-addr",
        &occupied.local_addr()?.to_string(),
    ])?;
    let policy = json!({
        "network": {"enabled": true},
        "constraints": {"allowlist_expansion_enabled": true}
    });
    let frame = serde_json::to_vec(&json!([policy.to_string(), []]))?;
    let (result, sent) = tokio::join!(super::run(args), async {
        let (mut stream, _) = listener.accept().await?;
        stream.write_u32(frame.len() as u32).await?;
        stream.write_all(&frame).await
    });
    sent?;
    assert_eq!(result.unwrap_err().to_string(), "policy session ended");
    Ok(())
}

#[test]
fn listener_overrides_reject_non_loopback_and_require_both_ca_paths() {
    for extra in [
        vec!["--http-addr", "0.0.0.0:8080"],
        vec!["--socks-addr", "[::]:8081"],
        vec!["--mitm-ca-certificate", "/host/ca.pem"],
        vec!["--mitm-ca-key", "/host/key.pem"],
    ] {
        let mut args = vec!["codex-network-proxy", "--config", "policy.json"];
        args.extend(extra);
        assert!(super::Args::try_parse_from(args).is_err());
    }
}

#[tokio::test]
async fn readiness_reports_reserved_ports_and_requests_are_enforced() -> anyhow::Result<()> {
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    for enable_socks5 in [false, true] {
        let config =
            StaticNetworkProxyConfig::from_slice(&serde_json::to_vec(&json!({"network": {
                "enabled": true, "enable_socks5": enable_socks5,
                "proxy_url": "http://127.0.0.1:9876",
                "socks_url": "socks5://127.0.0.1:9877",
            }}))?)?;
        let args = super::Args::try_parse_from([
            "codex-network-proxy",
            "--config",
            "policy.json",
            "--http-addr",
            "127.0.0.1:0",
            "--socks-addr",
            "127.0.0.1:0",
            "--ignore-proxy-env",
        ])?;
        let proxy = args
            .build_proxy(config.clone(), /*controller_pid*/ None)
            .await?;
        let handle = proxy.run().await?;
        let local = proxy.local_runtime().expect("standalone listeners");
        let dir = tempfile::tempdir()?;
        let ready = dir.path().join("ready.json");
        let staging = super::stage_readiness(&ready, &proxy, enable_socks5).await?;
        let marker = super::publish_readiness(&ready, staging).await?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&ready)?.permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(&ready)?)?,
            json!({
                "http_addr": local.http_addr(),
                "socks_addr": enable_socks5.then(|| local.socks_addr()),
            })
        );
        assert_ne!(local.http_addr().port(), 0);
        let staging = super::stage_readiness(&ready, &proxy, enable_socks5).await?;
        assert!(super::publish_readiness(&ready, staging).await.is_err());
        assert!(ready.exists());
        let mut client = tokio::net::TcpStream::connect(local.http_addr()).await?;
        client.write_all(b"GET http://exfiltrated.invalid/ HTTP/1.1\r\nHost: exfiltrated.invalid\r\nConnection: close\r\n\r\n").await?;
        let mut response = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_to_end(&mut response),
        )
        .await??;
        assert!(String::from_utf8(response)?.starts_with("HTTP/1.1 403"));
        if enable_socks5 {
            assert_ne!(local.socks_addr().port(), 0);
            let mut socks = tokio::net::TcpStream::connect(local.socks_addr()).await?;
            socks.write_all(&[5, 1, 0]).await?;
            let mut response = [0; 2];
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                socks.read_exact(&mut response),
            )
            .await??;
            assert_eq!(response, [5, 0]);
        }
        let occupied = super::Args {
            http_addr: Some(local.http_addr()),
            ..args
        };
        assert!(
            occupied
                .build_proxy(config, /*controller_pid*/ None)
                .await
                .is_err()
        );
        handle.shutdown().await?;
        drop(marker);
        assert!(!ready.exists());
    }
    Ok(())
}
