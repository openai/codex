#![cfg(test)]

use super::*;
use pretty_assertions::assert_eq;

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
    let mut reported = Vec::new();
    let masked = mask_credential_file(
        b"synthetic-token\n",
        CredentialFileExtraction::WholeFile,
        |real, dummy| reported.push((real.to_owned(), dummy.to_owned())),
    )?
    .expect("whole file");
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].0, "synthetic-token\n");
    assert_eq!(masked.as_slice(), reported[0].1.as_bytes());
    assert_ne!(masked.as_slice(), b"synthetic-token\n");

    let mut count = 0;
    for (contents, extraction) in [
        (b"".as_slice(), CredentialFileExtraction::WholeFile),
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
    let too_large = vec![b'x'; MAX_FILE_BYTES + 1];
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
