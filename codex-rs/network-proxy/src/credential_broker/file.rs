//! Bounded preparation of credential-file contents for a sandboxed command.

use anyhow::Context as _;
use anyhow::Result;
use anyhow::ensure;
use rand::distr::Alphanumeric;
use rand::distr::SampleString as _;
use std::collections::HashMap;

const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_MATCHES: usize = 1024;
const MAX_PATTERN_BYTES: usize = 2048;
const MAX_CREDENTIALS: usize = 128;
// 22 random base62 characters provide over 128 bits of entropy.
const MIN_PLACEHOLDER_BYTES: usize = 22;
const MAX_OUTPUT_BYTES: usize = MAX_FILE_BYTES + MAX_MATCHES * MIN_PLACEHOLDER_BYTES;

/// Selects the credential spans to replace in a UTF-8 file.
pub enum CredentialFileExtraction<'a> {
    /// Replace a single credential, preserving all trailing CR and LF bytes in the file.
    WholeFile,
    /// Replace each nonempty group 1 capture in all matches of the pattern.
    /// Capture the exact bytes the client uses as the credential, without quoting or escaping.
    CaptureGroup1(&'a str),
}

/// Produces masked bytes and reports each distinct real value and placeholder once.
///
/// The callback is invoked only after the complete file, pattern, captures, and
/// size limits have been validated. If a valid extraction selects no bytes, the
/// function returns `None`. A match missing group 1 is an error. Errors omit
/// both file contents and pattern text.
/// Placeholders preserve the credential's byte length above the minimum. Shorter values
/// expand to the minimum, so later offsets can shift.
/// Text outside the captured spans is copied unchanged, including duplicate values
/// outside the pattern. Callers must separately protect the original file.
pub(super) fn mask_credential_file(
    contents: &[u8],
    extraction: CredentialFileExtraction<'_>,
    mut on_credential: impl FnMut(&str, &str),
) -> Result<Option<Vec<u8>>> {
    ensure!(
        contents.len() <= MAX_FILE_BYTES,
        "credential file exceeds size limit"
    );
    let text = std::str::from_utf8(contents)
        .map_err(|_| anyhow::anyhow!("credential file is not UTF-8"))?;
    let ranges = match extraction {
        CredentialFileExtraction::WholeFile => {
            // Keep line terminators in the original buffer for line-oriented readers.
            let end = text.trim_end_matches(['\r', '\n']).len();
            if end == 0 {
                return Ok(None);
            }
            std::iter::once(0..end).collect()
        }
        CredentialFileExtraction::CaptureGroup1(pattern) => {
            ensure!(
                pattern.len() <= MAX_PATTERN_BYTES,
                "credential file extraction pattern exceeds size limit"
            );
            let regex = regex::Regex::new(pattern)
                .map_err(|_| anyhow::anyhow!("invalid credential file extraction pattern"))?;
            ensure!(
                regex.captures_len() > 1,
                "credential file pattern requires capture group 1"
            );
            let mut ranges = Vec::new();
            for (index, captures) in regex.captures_iter(text).enumerate() {
                ensure!(index < MAX_MATCHES, "credential file has too many matches");
                let matched = captures
                    .get(1)
                    .context("credential file capture group 1 was absent")?;
                if !matched.is_empty() {
                    ranges.push(matched.range());
                }
            }
            ranges
        }
    };
    if ranges.is_empty() {
        return Ok(None);
    }

    let mut indexes = HashMap::<&str, usize>::new();
    let mut credentials = Vec::<(&str, String)>::new();
    let mut output = Vec::with_capacity(contents.len());
    let mut previous_end = 0;
    for range in ranges {
        ensure!(
            range.start >= previous_end,
            "credential file captures overlap"
        );
        output.extend_from_slice(&contents[previous_end..range.start]);
        let real = &text[range.clone()];
        let index = match indexes.get(real) {
            Some(index) => *index,
            None => {
                ensure!(
                    credentials.len() < MAX_CREDENTIALS,
                    "credential file has too many distinct captures"
                );
                let placeholder = (0..16)
                    .find_map(|_| {
                        let candidate = Alphanumeric
                            .sample_string(&mut rand::rng(), real.len().max(MIN_PLACEHOLDER_BYTES));
                        (!text.contains(&candidate)
                            && !credentials
                                .iter()
                                .any(|(_, existing)| existing == &candidate))
                        .then_some(candidate)
                    })
                    .context("could not generate a unique credential placeholder")?;
                let index = credentials.len();
                indexes.insert(real, index);
                credentials.push((real, placeholder));
                index
            }
        };
        output.extend_from_slice(credentials[index].1.as_bytes());
        previous_end = range.end;
    }
    output.extend_from_slice(&contents[previous_end..]);
    ensure!(
        output.len() <= MAX_OUTPUT_BYTES,
        "masked credential file exceeds size limit"
    );
    for (real, placeholder) in &credentials {
        on_credential(real, placeholder);
    }
    Ok(Some(output))
}

#[cfg(test)]
#[path = "file_tests.rs"]
mod tests;
