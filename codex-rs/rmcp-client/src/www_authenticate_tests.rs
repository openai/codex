use codex_exec_server::HttpHeader;
use pretty_assertions::assert_eq;
use rmcp::transport::auth::WWWAuthenticateParams;
use tracing_test::traced_test;
use url::Url;

use super::BearerInsufficientScope;
use super::InsufficientScopeChallenge;
use super::discovery_challenges;
use super::insufficient_scope_challenge;
use super::parse_bearer_insufficient_scope;

#[test]
#[traced_test]
fn discovery_keeps_scope_and_the_local_pointer_without_logging_rejected_urls() {
    let resource = Url::parse("https://mcp.example/mcp?test-resource-canary").unwrap();
    let header = r#"Bearer resource_metadata=http://other.example/info?test-pointer-canary, scope="read resource_metadata=value", resource_metadata="/info?v=1""#;
    let projected = discovery_challenges(header, &resource);
    let fields = WWWAuthenticateParams::parse(&projected[0], &resource);
    assert_eq!(
        fields.scope.as_deref(),
        Some("read resource_metadata=value")
    );
    assert_eq!(
        fields.resource_metadata_url,
        Some(resource.join("/info?v=1").unwrap())
    );
    assert!(!logs_contain("test-resource-canary"));
    assert!(!logs_contain("test-pointer-canary"));
}

#[test]
fn discovery_only_accepts_the_configured_scheme_host_and_port() {
    let resource = Url::parse("https://mcp.example/mcp").unwrap();
    for pointer in [
        "http://mcp.example/info",
        "https://other.example/info",
        "https://mcp.example:8443/info",
        "//other.example/info",
    ] {
        let header = format!(r#"Bearer resource_metadata="{pointer}", scope="read""#);
        assert_eq!(
            discovery_challenges(&header, &resource),
            [r#"Bearer scope="read""#],
        );
    }
    assert_eq!(
        discovery_challenges(
            r#"Bearer resource_metadata="https://mcp.example:443/info""#,
            &resource
        ),
        [r#"Bearer resource_metadata="https://mcp.example/info""#],
    );
}

#[test]
fn discovery_keeps_a_complete_local_pointer_before_an_unterminated_parameter() {
    let resource = Url::parse("https://mcp.example/mcp").unwrap();
    let header = r#"Bearer resource_metadata="/metadata", scope="read", realm="unfinished"#;
    assert_eq!(
        discovery_challenges(header, &resource),
        [r#"Bearer resource_metadata="https://mcp.example/metadata", scope="read""#],
    );
}

#[test]
fn discovery_keeps_scopes_with_their_bearer_challenge() {
    let resource = Url::parse("https://mcp.example").unwrap();
    let header = r#"Basic scope="basic", bEaReR scope="read", Bearer realm="tools", scope="list", Digest scope="digest""#;
    assert_eq!(
        discovery_challenges(header, &resource),
        [r#"Bearer scope="read""#, r#"Bearer scope="list""#],
    );
}

#[test]
fn extracts_scope_from_bearer_insufficient_scope_challenges() {
    let cases = [
        (
            r#"Bearer error="insufficient_scope", scope="files:read files:write""#,
            "files:read files:write",
        ),
        (
            r#"Bearer error="insufficient_scope", ScOpE = "files:read""#,
            "files:read",
        ),
        (
            r#"Bearer scope="read:data", error="insufficient_scope""#,
            "read:data",
        ),
        (r#"Bearer error="insufficient_scope", scope=read"#, "read"),
        (
            r#"Bearer error="insufficient_scope", scope="files:read\ files:write""#,
            "files:read files:write",
        ),
        (
            r#"Bearer error="insufficient_scope", error_description="request scope=admin, not \"root\"", scope="files:read""#,
            "files:read",
        ),
        (
            r#"Basic realm="example", Bearer error="insufficient_scope", scope="files:read""#,
            "files:read",
        ),
        (
            r#"Newauth scope="wrong", Bearer error="insufficient_scope", scope="files:read""#,
            "files:read",
        ),
    ];

    for (header, expected_scope) in cases {
        assert_eq!(
            parse_bearer_insufficient_scope(header),
            Some(BearerInsufficientScope {
                required_scope: Some(expected_scope.to_string()),
            }),
            "header: {header}"
        );
    }
}

#[test]
fn does_not_treat_other_bearer_errors_as_insufficient_scope() {
    assert_eq!(
        parse_bearer_insufficient_scope(r#"Bearer error="invalid_token", scope="files:read""#),
        None
    );
}

#[test]
fn rejects_invalid_or_ambiguous_scope_parameters() {
    let cases = [
        r#"Bearer error="insufficient_scope", scope="#,
        r#"Bearer error="insufficient_scope", scope="read\"write""#,
        r#"Bearer error="insufficient_scope", scope="read\\write""#,
        r#"Bearer error="insufficient_scope", scope="read  write""#,
        r#"Bearer error="insufficient_scope", scope=read:data"#,
        r#"Bearer error="insufficient_scope", scope=files:read files:write"#,
        r#"Bearer error="insufficient_scope", scope=read=value"#,
        r#"Bearer error="insufficient_scope", scope="read", scope="write""#,
    ];

    for header in cases {
        assert_eq!(
            parse_bearer_insufficient_scope(header),
            Some(BearerInsufficientScope {
                required_scope: None,
            }),
            "header: {header}"
        );
    }
}

#[test]
fn ignores_scope_text_outside_a_scope_parameter() {
    let cases = [
        r#"Bearer error_description="request scope=admin""#,
        r#"Bearer resource_scope="admin""#,
        r#"Bearer "scope=admin""#,
        r#"Bearer error_description="unterminated scope=admin"#,
    ];

    for header in cases {
        assert_eq!(
            parse_bearer_insufficient_scope(header),
            None,
            "header: {header}"
        );
    }
}

#[test]
fn selects_bearer_challenge_from_a_later_www_authenticate_field_value() {
    let headers = vec![
        HttpHeader {
            name: "www-authenticate".to_string(),
            value: r#"Basic realm="example""#.to_string(),
            value_env_var: None,
        },
        HttpHeader {
            name: "WWW-Authenticate".to_string(),
            value: r#"Bearer error="insufficient_scope", scope="files:read""#.to_string(),
            value_env_var: None,
        },
    ];

    assert_eq!(
        insufficient_scope_challenge(&headers),
        Some(InsufficientScopeChallenge {
            www_authenticate_header: headers[1].value.clone(),
            required_scope: Some("files:read".to_string()),
        })
    );
}
