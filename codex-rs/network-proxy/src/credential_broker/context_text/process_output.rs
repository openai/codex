//! Match each pipe and the displayed transcript before applying any edits.
//! A warning between two fragments stays at its original position.

use super::CredentialBrokerState;
use super::MAX_FIELD_BYTES;
use super::MAX_IDENTITIES;
use super::MAX_MATCHES;
use super::SCAN_BUDGET_BYTES;
use super::Substitution;
use super::identities;
use super::scan;
use std::collections::BTreeMap;
use std::ops::Range;

/// Captured bytes in read order. A collector's omission notice belongs to neither pipe.
pub enum ProcessOutputChunk<'a> {
    Stdout(&'a [u8]),
    Stderr(&'a [u8]),
    Omission(&'a [u8]),
}

/// What the caller permits when the broker cannot supply a scoped placeholder.
#[derive(Clone, Copy)]
pub enum UnmatchedCredential {
    Redact,
    WithholdOutput,
}

#[derive(Default)]
pub(crate) struct CapturedOutput {
    display: Vec<u8>,
    pipes: [Vec<Range<usize>>; 2],
}

impl<'a> FromIterator<ProcessOutputChunk<'a>> for CapturedOutput {
    fn from_iter<T: IntoIterator<Item = ProcessOutputChunk<'a>>>(chunks: T) -> Self {
        let mut output = Self::default();
        for chunk in chunks {
            let (pipe, bytes) = match chunk {
                ProcessOutputChunk::Stdout(bytes) => (&mut output.pipes[0], bytes),
                ProcessOutputChunk::Stderr(bytes) => (&mut output.pipes[1], bytes),
                ProcessOutputChunk::Omission(bytes) => {
                    output.display.extend_from_slice(bytes);
                    continue;
                }
            };
            let start = output.display.len();
            output.display.extend_from_slice(bytes);
            if let Some(last) = pipe.last_mut()
                && last.end == start
            {
                last.end = output.display.len();
            } else if !bytes.is_empty() {
                pipe.push(start..output.display.len());
            }
        }
        output
    }
}

impl CapturedOutput {
    pub(crate) fn mask(
        self,
        state: &CredentialBrokerState,
        environment_id: &str,
        unmatched: UnmatchedCredential,
    ) -> Option<String> {
        // Allow room for the harness's omission notice above the 1 MiB capture cap.
        const LIMIT: usize = MAX_FIELD_BYTES + 128;
        if !state.enabled
            || self.display.len() > LIMIT
            || self.display.contains(&0)
            || state.credentials.len() + state.credential_owners.len() > MAX_IDENTITIES
        {
            return None;
        }
        let policy = match unmatched {
            UnmatchedCredential::Redact => Substitution::RedactUnmatched,
            UnmatchedCredential::WithholdOutput => Substitution::RegisteredValues,
        };
        let mut budget = SCAN_BUDGET_BYTES;
        let identities = identities(state, Some(environment_id), policy, &mut budget)?;
        let display = String::from_utf8(self.display).ok()?;
        let mut edits = BTreeMap::new();
        let mut marker = None;
        let mut changed = false;
        let pipes = self.pipes.each_ref().map(|runs| {
            let mut bytes = Vec::new();
            if !matches!(runs.as_slice(), [range] if range.len() == display.len()) {
                for range in runs {
                    bytes.extend_from_slice(&display.as_bytes()[range.clone()]);
                }
            }
            bytes
        });
        let whole = 0..display.len();
        let views = std::iter::once((display.as_bytes(), std::slice::from_ref(&whole))).chain(
            pipes
                .iter()
                .zip(&self.pipes)
                .filter(|(bytes, _)| !bytes.is_empty())
                .map(|(bytes, runs)| (bytes.as_slice(), runs.as_slice())),
        );
        for (bytes, runs) in views {
            let text = std::str::from_utf8(bytes).ok()?;
            let spans = scan(state, &identities, text, &[], policy, &mut budget)?;
            let mut runs = runs.iter().peekable();
            let mut offset = 0;
            for (start, (value, alias)) in spans {
                changed |= alias != Some(value);
                let mut remaining = match alias {
                    Some(alias) => alias.as_bytes(),
                    None => {
                        let marker = *marker.get_or_insert_with(|| state.safe_redaction_marker());
                        if marker.is_empty() {
                            return None;
                        }
                        marker.as_bytes()
                    }
                };
                let end = start + value.len();
                while let Some(run) = runs.peek() {
                    let stop = offset + run.len();
                    if start < stop {
                        let lo = start.max(offset);
                        let hi = end.min(stop);
                        let at = run.start + lo - offset;
                        // Split aliases across runs, but emit a redaction marker only once.
                        let take = if hi == end || alias.is_none() {
                            remaining.len()
                        } else {
                            (hi - lo).min(remaining.len())
                        };
                        let part = remaining.split_off(..take)?;
                        let intact = alias.filter(|alias| part == alias.as_bytes());
                        let edit = (at + hi - lo, part, intact);
                        if edits.insert(at, edit).is_some_and(|old| old != edit)
                            || edits.len() > MAX_MATCHES
                        {
                            return None;
                        }
                    }
                    if end <= stop {
                        break;
                    }
                    offset = stop;
                    runs.next();
                }
            }
        }
        if !changed {
            return Some(display);
        }
        let mut expected = BTreeMap::new();
        let mut output = Vec::with_capacity(display.len());
        let mut cursor = 0;
        for (start, (end, replacement, alias)) in edits {
            output.extend_from_slice(display.as_bytes().get(cursor..start)?);
            if let Some(alias) = alias {
                expected.insert(output.len(), (alias, Some(alias)));
            }
            if output.len().checked_add(replacement.len())? > LIMIT {
                return None;
            }
            output.extend_from_slice(replacement);
            cursor = end;
        }
        output.extend_from_slice(&display.as_bytes()[cursor..]);
        let output = String::from_utf8(output).ok()?;
        // Interleaving substitutions must not create another credential or usable alias.
        if output.len() > LIMIT
            || scan(state, &identities, &output, &[], policy, &mut budget)? != expected
        {
            return None;
        }
        Some(output)
    }
}
