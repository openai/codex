#![cfg(test)]
//! Exercises guest claim disclosure, refresh identity, and signed compact-source parsing.

use super::*;
use pretty_assertions::assert_eq;
use pretty_assertions::assert_ne;
use serde_json::Value;
use serde_json::json;

const HEADER: &str = r#"{"alg":"HS256","kid":"private-key-id"}"#;
const NOW: i64 = 100;

fn token(header: &str, payload: &str) -> String {
    let header = URL_SAFE_NO_PAD.encode(header);
    let payload = URL_SAFE_NO_PAD.encode(payload);
    let signature = URL_SAFE_NO_PAD.encode([7u8; 32]);
    format!("{header}.{payload}.{signature}")
}

#[test]
fn guest_alias_has_only_requested_claims_and_a_fresh_unusable_signature() {
    let source = token(
        HEADER,
        r#"{"exp":120,"sub":"private-subject","role":"reader","seats":2,"active":true}"#,
    );
    for (disclose, expected) in [
        (vec![], json!({})),
        (
            vec!["role".into(), "seats".into(), "active".into()],
            json!({"role":"reader","seats":2,"active":true}),
        ),
    ] {
        let (expiry, projection) = parse_source_jwt(&source, &disclose, NOW).expect("source JWT");
        assert_eq!(expiry, 120);
        let alias = projection.new_alias().expect("guest JWT");
        assert_ne!(alias, projection.new_alias().expect("second guest JWT"));
        let parts: Vec<_> = alias
            .split('.')
            .map(|part| URL_SAFE_NO_PAD.decode(part).unwrap())
            .collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            serde_json::from_slice::<Value>(&parts[0]).unwrap(),
            json!({"alg":"ES256","typ":"JWT"})
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&parts[1]).unwrap(),
            expected
        );
        assert_eq!(parts[2].len(), 32);
        assert!(!format!("{projection:?}").contains("reader"));
    }
}

#[test]
fn refresh_may_change_time_and_token_id_but_preserves_hidden_authority() {
    let original = token(
        HEADER,
        r#"{"exp":90,"nbf":1,"iat":2,"jti":"old","role":"reader","identity":{"sub":"one","scope":["read","write"]}}"#,
    );
    let renewed = r#"{"identity":{"scope":["read","write"],"sub":"one"},"role":"reader","jti":"new","iat":95,"nbf":95,"exp":190}"#;
    let disclose = ["role".to_string()];
    let (expires, projection) =
        parse_source_jwt(&original, &disclose, NOW).expect("expired initial grant");
    assert_eq!(expires, 90);
    assert_eq!(
        parse_source_jwt(&token(HEADER, renewed), &disclose, NOW),
        Some((190, projection.clone()))
    );
    for changed in [
        renewed.replace("one", "two"),
        renewed.replace("write", "admin"),
        renewed.replace(r#"["read","write"]"#, r#"["write","read"]"#),
        renewed.replace("reader", "owner"),
    ] {
        let (_, other) = parse_source_jwt(&token(HEADER, &changed), &disclose, NOW).unwrap();
        assert_ne!(other, projection);
    }
}

#[test]
fn malformed_compact_tokens_and_invalid_validity_windows_are_rejected() {
    let claims = r#"{"exp":120}"#;
    let good = token(HEADER, claims);
    let (prefix, _) = good.rsplit_once('.').unwrap();
    let (head, payload) = prefix.split_once('.').unwrap();
    for bad in [
        format!("{good}.extra"),
        format!("{head}=.{payload}.YQ"),
        format!("{head}.{payload}=.YQ"),
        format!("{prefix}.YR"), // nonzero base64url trailing bits
        format!("{}.=", good.rsplit_once('.').unwrap().0),
        format!("{}.", good.rsplit_once('.').unwrap().0),
        format!("{}{}", "a".repeat(MAX_SOURCE_JWT_BYTES), good),
        token("[]", claims),
        token(r#"{"alg":"none"}"#, claims),
        token(r#"{"alg":"none","alg":"HS256"}"#, claims),
        token(r#"{"alg":"HS256","b64":false}"#, claims),
        token(r#"{"alg":"HS256","crit":["extension"]}"#, claims),
        token(
            r#"{"$serde_json::private::RawValue":"{\"alg\":\"HS256\"}"}"#,
            claims,
        ),
        token(HEADER, r#"{"exp":120,"exp":130}"#),
        token(HEADER, r#"{"exp":120,"s\u0075b":"admin","sub":"viewer"}"#),
        token(HEADER, r#"{"exp":"120"}"#),
        token(HEADER, r#"{"exp":120.75}"#),
        token(HEADER, r#"{"exp":120,"nbf":100.5}"#),
        token(HEADER, r#"{"exp":120,"nbf":null}"#),
        token(HEADER, r#"{"exp":120,"iat":{}}"#),
        token(HEADER, r#"{"exp":120,"jti":[]}"#),
        token(HEADER, r#"{"tenant":"a"}"#),
        token(HEADER, r#"{"exp":120}{}"#),
    ] {
        assert!(parse_source_jwt(&bad, &[], NOW).is_none());
    }
    // The source authenticates provider-defined signing algorithms too.
    let private_alg = token(r#"{"alg":"provider-signature-v1"}"#, claims);
    assert!(parse_source_jwt(&private_alg, &[], NOW).is_some());
    let escaped = token(
        HEADER,
        r#"{"exp":120,"note":"literal \":\" and \\ and \u003a"}"#,
    );
    assert!(parse_source_jwt(&escaped, &[], NOW).is_some());
}

#[test]
fn private_wire_keys_cannot_manufacture_claims_or_hide_duplicates() {
    for claims in [
        r#"{"$serde_json::private::RawValue":"{\"exp\":120}"}"#,
        r#"{"\u0024serde_json::private::Ra\u0077Value":"{\"exp\":120}"}"#,
        r#"{"exp":{"$serde_json::private::Number":"120"}}"#,
        r#"{"exp":120,"\u0024serde_json::private::Number":"2"}"#,
        r#"{"exp":120,"sub":"a","sub":"b","hidden":{"$serde_json::private::RawValue":"{\"x\":1,\"y\":2}"}}"#,
    ] {
        assert!(parse_source_jwt(&token(HEADER, claims), &[], NOW).is_none());
    }
    // Ordinary string content never introduces a member, and sibling objects have separate keys.
    let claims = r#"{"exp":120,"rows":[{"v":"$serde_json::private::Number"},{"v":"{\"$serde_json::private::RawValue\":123}"}]}"#;
    assert!(parse_source_jwt(&token(HEADER, claims), &[], NOW).is_some());
}

#[test]
fn stable_claims_reject_ambiguous_numbers_and_keys_at_any_depth() {
    for claims in [
        r#"{"exp":120,"quota":0.5}"#,
        r#"{"exp":120,"quota":-0}"#,
        r#"{"exp":120,"rows":[{"quota":1e0}]}"#,
        r#"{"exp":120,"quota":18446744073709551616}"#,
        r#"{"exp":120,"rows":[{"role":"reader","r\u006fle":"admin"}]}"#,
        r#"{"exp":120,"hidden":{"$serde_json::private::Number":"42"}}"#,
    ] {
        assert!(parse_source_jwt(&token(HEADER, claims), &[], NOW).is_none());
    }

    let original = r#"{"exp":120,"role":"reader","rows":[{"a":9007199254740992,"b":0}]}"#;
    let reordered = r#"{"exp":120,"role":"r\u0065ader","rows":[{"b": 0, "a":9007199254740992}]}"#;
    let disclose = ["role".to_string()];
    let project = |claims: &str| parse_source_jwt(&token(HEADER, claims), &disclose, NOW).unwrap();
    assert_eq!(project(original), project(reordered));
    assert_eq!(
        project(&original.replace("reader", &"a".repeat(48))),
        project(&original.replace("reader", &r"\u0061".repeat(48)))
    );
    assert_ne!(
        project(original),
        project(&original.replace("9007199254740992", "9007199254740993"))
    );
}

#[test]
fn unusable_or_temporal_disclosures_cannot_produce_an_alias() {
    let claims = json!({"exp":120,"iat":2,"nbf":1,"jti":"per-token","role":"reader","refresh_token":"sensitive","a":["a"],"o":{},"n":null,"line":"bad\nvalue","big":"a".repeat(MAX_CLAIM_TEXT_BYTES + 1)});
    let source = token(HEADER, &claims.to_string());
    for name in [
        "missing",
        "exp",
        "iat",
        "nbf",
        "jti",
        "refresh_token",
        "a",
        "o",
        "n",
        "line",
        "big",
    ] {
        assert!(parse_source_jwt(&source, &[name.to_owned()], NOW).is_none());
    }
    assert!(parse_source_jwt(&source, &["role".into(), "role".into()], NOW).is_none());
    assert!(
        parse_source_jwt(&source, &vec!["role".into(); MAX_DISCLOSED_CLAIMS + 1], NOW).is_none()
    );
}
