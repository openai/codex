#![cfg(test)]

use crate::NetworkProxyConfig;
use crate::ProcessOutputChunk::Stderr;
use crate::ProcessOutputChunk::Stdout;
use crate::UnmatchedCredential;
use crate::credential_broker::CredentialAuthMethod;
use crate::credential_broker::CredentialBroker;
use crate::credential_broker::CredentialProviderConfig;
use pretty_assertions::assert_eq;
use rama_http::HeaderMap;
use rama_http::HeaderValue;
use rama_http::header::AUTHORIZATION;
use std::collections::BTreeMap;
use std::collections::HashMap;

#[test]
fn context_reuses_the_issued_placeholder_and_its_existing_route() {
    let broker = CredentialBroker::new(/*enabled*/ true);
    broker.configure(&NetworkProxyConfig {
        credential_broker: true,
        credential_providers: BTreeMap::from([(
            "registry".to_owned(),
            CredentialProviderConfig {
                env: vec!["REGISTRY_TOKEN".to_owned()],
                patterns: vec![
                    r"^(pin_abcdefgh|\[redacted\])$".to_owned(),
                    "^[0-9]{8}$".to_owned(),
                ],
                url_prefixes: vec!["https://registry.example/read/".to_owned()],
                auth: vec![CredentialAuthMethod::Bearer],
                ..Default::default()
            },
        )]),
        ..Default::default()
    });
    let environment_id = "issuing-environment";
    let scope = Some(environment_id);
    let other = Some("other-environment");
    let real = "pin_abcdefgh";
    assert_eq!(
        broker
            .context_text_replacement(Some(real), scope)
            .as_deref(),
        Some("")
    );
    assert_eq!(broker.mask_context_text(real, scope), None);
    assert_eq!(
        broker.mask_context_text("registry code: 12345678", scope),
        None
    );
    let mut env = HashMap::from([("REGISTRY_TOKEN".to_owned(), real.to_owned())]);
    broker.virtualize_child_env_for_environment(&mut env, scope);
    let issued = env["REGISTRY_TOKEN"].as_str();
    assert_ne!(issued, real);
    assert_eq!(
        (
            issued,
            broker
                .context_text_replacement(Some(real), scope)
                .as_deref()
        ),
        ("[redacted]", Some(""))
    );

    // The token can cross pipes or be interrupted by a warning on the other pipe.
    let (left, right) = real.as_bytes().split_at(4);
    assert_eq!(
        broker
            .mask_process_output(
                [Stdout(left), Stderr(right)],
                environment_id,
                UnmatchedCredential::WithholdOutput
            )
            .as_deref(),
        Some(issued)
    );
    for split in 1..real.len() {
        let (left, right) = real.as_bytes().split_at(split);
        let (before, after) = issued.split_at(split.min(issued.len()));
        assert_eq!(
            broker.mask_process_output(
                [Stdout(left), Stderr(b"!"), Stdout(right)],
                environment_id,
                UnmatchedCredential::WithholdOutput,
            ),
            Some(format!("{before}!{after}")),
        );
    }
    assert_eq!(
        broker.mask_process_output(
            [
                Stdout(b"pin"),
                Stderr(b"!"),
                Stdout(b"_abc"),
                Stderr(b"?"),
                Stdout(b"defgh"),
            ],
            environment_id,
            UnmatchedCredential::WithholdOutput,
        ),
        Some("[re!dact?ed]".to_owned()),
    );
    assert_eq!(
        broker.mask_process_output(
            [
                Stdout(b"start\n"),
                Stderr(b"warning\n"),
                Stdout(real.as_bytes())
            ],
            environment_id,
            UnmatchedCredential::WithholdOutput,
        ),
        Some(format!("start\nwarning\n{issued}")),
    );
    let revision = broker.config_revision();
    assert!(broker.accepts_executor_output("build passed", revision));
    assert!(!broker.accepts_executor_output(issued, revision));

    let masked = broker.mask_context_text(real, scope).expect("known token");
    assert_eq!(masked.as_ref(), issued);
    let text = format!("λ {real}\n{real} ✓");
    let expected = format!("λ {issued}\n{issued} ✓");
    assert_eq!(
        broker.mask_context_text(&text, scope).as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(
        broker.mask_context_text(&expected, scope).as_deref(),
        Some(expected.as_str())
    );
    for value in [real, issued] {
        assert_eq!(broker.mask_context_text(value, other), None);
    }

    for (url, environment_id, expected) in [
        ("https://registry.example/read/item", scope, real),
        ("https://registry.example/write/item", scope, issued),
        ("https://other.example/read/item", scope, issued),
        ("https://registry.example/read/item", other, issued),
    ] {
        let mut headers = HeaderMap::from_iter([(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {masked}")).unwrap(),
        )]);
        broker.inject_request_headers_for_environment(url, &mut headers, environment_id);
        assert_eq!(
            headers,
            HeaderMap::from_iter([(
                AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {expected}")).unwrap(),
            )]),
            "{url} {environment_id:?}"
        );
    }
}

#[test]
fn unregistered_context_credentials_withhold_the_field_without_enrollment() {
    let broker = CredentialBroker::new(/*enabled*/ true);
    let scope = Some("context");
    let unknown = format!("ghp_{}", "z".repeat(36));
    let (prefix, suffix) = unknown.split_at(2);
    assert_eq!(
        broker
            .mask_process_output(
                [
                    Stdout(prefix.as_bytes()),
                    Stderr(b"!warning!"),
                    Stdout(suffix.as_bytes())
                ],
                "context",
                UnmatchedCredential::Redact,
            )
            .as_deref(),
        Some("[redacted]!warning!")
    );
    let ordinary = "command completed ✓";
    assert_eq!(
        broker.mask_context_text(ordinary, scope).as_deref(),
        Some(ordinary)
    );
    assert_eq!(broker.mask_context_text(&unknown, scope), None);
    let nested = format!("sk-ant-api03-{}-sk-{}", "a".repeat(40), "b".repeat(48));
    assert_eq!(broker.mask_context_text(&nested, scope), None);
    assert!(
        !broker
            .host_protocols_for_environment("api.github.com", /*port*/ 443, scope)
            .tls
    );

    let known = format!("ghp_{}", "a".repeat(36));
    let mut env = HashMap::from([("GH_TOKEN".to_owned(), known.clone())]);
    broker.virtualize_child_env_for_environment(&mut env, scope);
    assert_ne!(env["GH_TOKEN"], known);
    let mixed = format!("first {known}, second {unknown}");
    assert_eq!(broker.mask_context_text(&mixed, scope), None);
    let disabled = CredentialBroker::new(/*enabled*/ false);
    assert_eq!(
        disabled.mask_context_text(&mixed, scope).as_deref(),
        Some(mixed.as_str())
    );
}

#[test]
fn masking_withholds_a_field_that_would_reconstruct_another_credential() {
    let broker = CredentialBroker::new(/*enabled*/ true);
    let scope = Some("first");
    let first = format!("ghp_{}", "a".repeat(36));
    let mut env = HashMap::from([("GH_TOKEN".to_owned(), first.clone())]);
    broker.virtualize_child_env_for_environment(&mut env, scope);
    let issued = &env["GH_TOKEN"];
    assert_ne!(issued, &first);
    let unknown = format!("ghp_{}", "z".repeat(36));
    let mut trap = HashMap::from([("GH_TOKEN".to_owned(), "joined:[redacted]".to_owned())]);
    broker.virtualize_child_env_for_environment(&mut trap, Some("other"));
    assert_eq!(
        broker
            .context_text_replacement(Some(&format!("joined:{unknown}")), scope)
            .as_deref(),
        Some("[redacted]")
    );
    // Joining the ordinary prefix to the issued placeholder would reveal the other secret.
    let other_secret = format!("joined:{issued}");
    let mut other_env = HashMap::from([("GH_TOKEN".to_owned(), other_secret.clone())]);
    broker.virtualize_child_env_for_environment(&mut other_env, Some("other"));
    assert_ne!(other_env["GH_TOKEN"], other_secret);
    assert_eq!(
        broker.mask_context_text(&format!("joined:{first}"), scope),
        None
    );
}

#[test]
fn context_cannot_choose_between_placeholders_with_different_destinations() {
    let broker = CredentialBroker::new(/*enabled*/ true);
    let scope = Some("context");
    let real = format!("ghp_{}", "a".repeat(36));
    let mut env = HashMap::from([
        ("GH_TOKEN".to_owned(), real.clone()),
        ("GH_ENTERPRISE_TOKEN".to_owned(), real.clone()),
        ("GH_HOST".to_owned(), "github.enterprise.example".to_owned()),
    ]);
    broker.virtualize_child_env_for_environment(&mut env, scope);
    assert_ne!(env["GH_TOKEN"], real);
    assert_ne!(env["GH_ENTERPRISE_TOKEN"], real);
    assert_ne!(env["GH_TOKEN"], env["GH_ENTERPRISE_TOKEN"]);
    assert_eq!(broker.mask_context_text(&real, scope), None);
    assert_eq!(
        broker.context_text_replacement(Some(&format!("token={real}")), scope),
        Some("token=[redacted]".to_owned())
    );
}

#[test]
fn oversized_context_is_withheld_in_full() {
    let broker = CredentialBroker::new(/*enabled*/ true);
    let oversized = "λ".repeat(1 << 20);
    assert_eq!(
        broker.mask_context_text(&oversized, /*environment_id*/ None),
        None
    );
}

#[test]
fn an_issued_alias_cannot_hide_an_overlapping_unregistered_token() {
    let broker = CredentialBroker::new(/*enabled*/ true);
    broker.configure(&NetworkProxyConfig {
        credential_broker: true,
        credential_providers: BTreeMap::from([(
            "registry".to_owned(),
            CredentialProviderConfig {
                env: vec!["REGISTRY_TOKEN".to_owned()],
                patterns: vec!["^abcd[a-z]{8}abcd$".to_owned()],
                url_prefixes: vec!["https://registry.example/read/".to_owned()],
                ..Default::default()
            },
        )]),
        ..Default::default()
    });
    let scope = Some("context");
    let real = "abcdxxxxxxxxabcd";
    let mut env = HashMap::from([("REGISTRY_TOKEN".to_owned(), real.to_owned())]);
    broker.virtualize_child_env_for_environment(&mut env, scope);
    let issued = env["REGISTRY_TOKEN"].as_str();
    assert_ne!(issued, real);
    assert_eq!(
        broker.mask_context_text(issued, scope).as_deref(),
        Some(issued)
    );

    assert_eq!(
        broker
            .context_text_replacement(Some(&format!("use {real} here")), scope)
            .as_deref(),
        Some(format!("use {issued} here").as_str())
    );
    // The last four bytes of the alias also start the second, unregistered credential.
    let tail = if issued == "abcdyyyyyyyyabcd" {
        "zzzzzzzzabcd"
    } else {
        "yyyyyyyyabcd"
    };
    assert_eq!(
        broker
            .context_text_replacement(Some(&format!("use {issued}{tail} here")), scope)
            .as_deref(),
        Some("[redacted]")
    );
    assert_eq!(
        broker.mask_context_text(&format!("{issued}{tail}"), scope),
        None
    );
}
