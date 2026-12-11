#![cfg(test)]

use super::*;
use crate::credential_broker::file_routes::ExecutionFileCredentials;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use pretty_assertions::assert_eq;
use rama_http::HeaderMap;
use rama_http::header::AUTHORIZATION;

#[test]
fn file_routes_reject_ambiguous_destinations_before_registration() {
    let files = ExecutionFileCredentials::default();
    let prepare = |routes: &[String]| {
        files.prepare(
            b"token",
            CredentialFileExtraction::WholeFile,
            routes,
            /*allow_local_binding*/ true,
        )
    };
    for rejected in [
        "registry.example",
        "http://registry.example",
        "https://*.example",
        "https://localhost",
        "https://127.0.0.1",
        "https://user@registry.example",
        "https://%72egistry.example",
        "https://registry.example/private/../public",
        "https://registry.example/private/%2e%2e/public",
        "https://registry.example/private%2fadmin",
        "https://registry.example/private?query",
        "https://registry.example/private#fragment",
    ] {
        let routes = ["https://valid.example".to_string(), rejected.to_string()];
        assert!(prepare(&routes).is_err(), "{rejected}");
        assert!(!files.requires_tls("valid.example", /*port*/ 443));
    }
    let origin = "https://registry.example/";
    let max_route = format!("{origin}{}", "x".repeat(2048 - origin.len()));
    // Each of the eight routes consumes 2 KiB of the combined 16 KiB budget.
    let max_routes = vec![max_route.clone(); 8];
    let mut too_many_bytes = max_routes.clone();
    too_many_bytes.push(origin.to_owned());
    for rejected in [vec![format!("{max_route}x")], too_many_bytes] {
        assert!(prepare(&rejected).is_err());
        assert!(!files.requires_tls("registry.example", /*port*/ 443));
    }
    assert!(
        prepare(&max_routes)
            .expect("maximum allowed routes")
            .is_some()
    );
}

#[test]
fn redeems_exact_authorization_fields_on_a_live_file_registration() -> Result<()> {
    let files = ExecutionFileCredentials::default();
    let route = "https://registry.example:8443/private";
    let prepare = |routes: &[String]| {
        files.prepare(
            b"synth-user\nsynth:password",
            CredentialFileExtraction::CaptureGroup1(r"(?m)^(.+)$"),
            routes,
            /*allow_local_binding*/ false,
        )
    };
    let masked = prepare(&[route.to_string()])?.expect("masked credential");
    let (user, password) = std::str::from_utf8(&masked)?
        .split_once('\n')
        .expect("two masked fields");
    let basic = |fields: &str| format!("Basic {}", STANDARD.encode(fields));
    let valid = basic(&format!("{user}:{password}"));
    let mut headers = HeaderMap::new();
    for (sent, expected) in [
        (
            valid.replacen(' ', "  ", 1),
            basic("synth-user:synth:password"),
        ),
        (
            basic(&format!("alice:{password}")),
            basic("alice:synth:password"),
        ),
        (
            basic(&format!("{user}:literal")),
            basic("synth-user:literal"),
        ),
        (format!("Bearer   {user}"), "Bearer synth-user".to_owned()),
        (
            format!(
                "Basic {}",
                STANDARD.encode([user.as_bytes(), b":\xff"].concat())
            ),
            format!("Basic {}", STANDARD.encode(b"synth-user:\xff")),
        ),
    ] {
        headers.insert(AUTHORIZATION, sent.parse()?);
        let translated = files
            .selected_authorization(route, &headers)
            .expect("registered credentials");
        assert_eq!(translated, expected);
        assert!(translated.is_sensitive());
    }
    for rejected in [
        format!("Bearer {password}"),
        format!("Bearer extra-{user}"),
        format!("Bearer \t{user}"),
        format!("Bearer {user} "),
        format!("Token {user}"),
        basic(user),
        basic(&format!("{password}:irrelevant")),
        basic(&format!("alice:extra-{password}")),
        basic(&format!("bad\ruser:{password}")),
        basic(&format!("{user}:bad\x7f")),
        "Basic !!!".to_owned(),
    ] {
        headers.insert(AUTHORIZATION, rejected.parse()?);
        assert!(files.selected_authorization(route, &headers).is_none());
    }
    for (token, accepted) in [
        ("aZ09-._~+/==", true),
        ("==", false),
        ("in=fix", false),
        ("token\nextra", false),
    ] {
        let masked = files
            .prepare(
                token.as_bytes(),
                CredentialFileExtraction::WholeFile,
                &[route.to_owned()],
                /*allow_local_binding*/ false,
            )?
            .expect("masked token");
        headers.insert(
            AUTHORIZATION,
            format!("Bearer {}", std::str::from_utf8(&masked)?).parse()?,
        );
        let selected = files.selected_authorization(route, &headers);
        assert_eq!(
            selected.as_ref().map(|v| v.to_str().expect("ASCII Bearer")),
            accepted.then(|| format!("Bearer {token}")).as_deref()
        );
    }
    headers.insert(AUTHORIZATION, valid.parse()?);
    headers.append(AUTHORIZATION, valid.parse()?);
    assert!(files.selected_authorization(route, &headers).is_none());
    headers.insert(AUTHORIZATION, valid.parse()?);
    files.revoke();
    assert!(files.selected_authorization(route, &headers).is_none());
    assert!(!files.requires_tls("registry.example", /*port*/ 8443));
    assert!(prepare(&[]).is_err());
    assert!(prepare(&[route.to_string()]).is_err());
    Ok(())
}

#[test]
fn masks_capture_groups_and_preserves_surrounding_text() -> Result<()> {
    let long = "é".repeat(32);
    let input = format!(
        "server=example\nsecret={long}\nsecret=short\nsecret={long}\n# {long} stays here\n"
    );
    let mut reported = Vec::new();
    let masked = mask_credential_file(
        input.as_bytes(),
        CredentialFileExtraction::CaptureGroup1(r"(?m)^secret=([^\n]+)$"),
        |real, dummy| reported.push((real.to_owned(), dummy.to_owned())),
    )?
    .expect("matched secrets");
    assert_eq!(reported.len(), 2);
    assert_eq!(reported[0].0, long);
    assert_eq!(reported[1].0, "short");
    assert_ne!(reported[0].1, reported[1].1);
    assert_eq!(reported[0].1.len(), long.len());
    assert_eq!(reported[1].1.len(), MIN_PLACEHOLDER_BYTES);
    assert_eq!(
        String::from_utf8(masked)?,
        format!(
            "server=example\nsecret={}\nsecret={}\nsecret={}\n# {long} stays here\n",
            reported[0].1, reported[1].1, reported[0].1
        )
    );
    Ok(())
}

#[test]
fn masks_whole_file_and_skips_empty_or_unmatched_input() -> Result<()> {
    let token = " synthetic-token ";
    for ending in ["", "\n", "\n\n", "\r", "\r\n", "\r\n\r\n"] {
        let mut reported = Vec::new();
        let masked = mask_credential_file(
            format!("{token}{ending}").as_bytes(),
            CredentialFileExtraction::WholeFile,
            |real, dummy| reported.push((real.to_owned(), dummy.to_owned())),
        )?
        .expect("whole file");
        assert_eq!(reported.len(), 1);
        let (real, placeholder) = &reported[0];
        assert_eq!(real, token);
        assert_ne!(placeholder, token);
        assert_eq!(String::from_utf8(masked)?, format!("{placeholder}{ending}"));
    }

    let mut count = 0;
    for (contents, extraction) in [
        (b"".as_slice(), CredentialFileExtraction::WholeFile),
        (b"\r\n\n".as_slice(), CredentialFileExtraction::WholeFile),
        (
            b"no match".as_slice(),
            CredentialFileExtraction::CaptureGroup1(r"secret=(\S+)"),
        ),
        (
            b"secret=".as_slice(),
            CredentialFileExtraction::CaptureGroup1(r"secret=(\S*)"),
        ),
    ] {
        assert!(mask_credential_file(contents, extraction, |_, _| count += 1)?.is_none());
    }
    assert_eq!(count, 0);
    Ok(())
}

#[test]
fn validates_every_capture_before_reporting_credentials() -> Result<()> {
    let mut reported = 0;
    for (contents, pattern) in [
        (b"".as_slice(), r"(x)?"),
        (b"default".as_slice(), r"(?:default|password (\S+))"),
        (
            b"password synthetic-secret\ndefault".as_slice(),
            r"(?m)^(?:password (\S+)|default)$",
        ),
        (b"password one".as_slice(), r"password \S+"),
        (b"password one".as_slice(), "(synthetic-pattern"),
        (b"\xff".as_slice(), r"(.*)"),
    ] {
        let error = mask_credential_file(
            contents,
            CredentialFileExtraction::CaptureGroup1(pattern),
            |_, _| reported += 1,
        )
        .expect_err("invalid file or pattern");
        let message = format!("{error:#}");
        assert!(!message.contains("synthetic-pattern"));
        assert!(!message.contains("synthetic-secret"));
    }
    assert_eq!(reported, 0);
    Ok(())
}

#[test]
fn bounds_file_size_pattern_and_matches_before_reporting() -> Result<()> {
    let mut count = 0;
    let largest = vec![b'x'; MAX_FILE_BYTES];
    let masked = mask_credential_file(&largest, CredentialFileExtraction::WholeFile, |_, _| {
        count += 1
    })?;
    assert!(masked.is_some());
    assert_eq!(count, 1);

    let captures = "secret=x\n".repeat(MAX_MATCHES);
    count = 0;
    assert!(
        mask_credential_file(
            captures.as_bytes(),
            CredentialFileExtraction::CaptureGroup1(r"(?m)^secret=(\S+)$"),
            |_, _| count += 1
        )?
        .is_some()
    );
    assert_eq!(count, 1);
    let too_many = "secret=x\n".repeat(MAX_MATCHES + 1);
    let empty_captures = "x".repeat(MAX_MATCHES + 1);
    let oversized_pattern = format!("({})", "x".repeat(MAX_PATTERN_BYTES));
    let too_many_distinct = (0..=MAX_CREDENTIALS)
        .map(|index| format!("secret={index}\n"))
        .collect::<String>();
    let mut too_large = largest;
    too_large.push(b'\n');
    for (contents, extraction) in [
        (too_large.as_slice(), CredentialFileExtraction::WholeFile),
        (
            empty_captures.as_bytes(),
            CredentialFileExtraction::CaptureGroup1(r"x()"),
        ),
        (
            b"x".as_slice(),
            CredentialFileExtraction::CaptureGroup1(&oversized_pattern),
        ),
        (
            too_many.as_bytes(),
            CredentialFileExtraction::CaptureGroup1(r"(?m)^secret=(\S+)$"),
        ),
        (
            too_many_distinct.as_bytes(),
            CredentialFileExtraction::CaptureGroup1(r"(?m)^secret=(\S+)$"),
        ),
    ] {
        count = 0;
        assert!(mask_credential_file(contents, extraction, |_, _| count += 1).is_err());
        assert_eq!(count, 0);
    }
    Ok(())
}
