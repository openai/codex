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
async fn a_policy_socket_grants_only_a_complete_true_reply() {
    use codex_network_proxy::NetworkDecision;
    use codex_network_proxy::NetworkPolicyDecider as _;
    use codex_network_proxy::NetworkPolicyRequest;
    use codex_network_proxy::NetworkPolicyRequestArgs;
    use codex_network_proxy::NetworkProtocol;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let policy = super::SocketPolicy {
        path: dir.path().canonicalize().unwrap().join("policy"),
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
    for reply in ["true\n", "false", "true false", "true                 "] {
        let (decision, ()) = tokio::join!(policy.decide(req.clone()), async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut question = String::new();
            tokio::io::BufReader::new(&mut stream)
                .read_line(&mut question)
                .await
                .unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&question).unwrap(),
                json!({"host":"example.org","port":443})
            );
            stream.write_all(reply.as_bytes()).await.unwrap();
        });
        assert_eq!(decision == NetworkDecision::Allow, reply == "true\n");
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
