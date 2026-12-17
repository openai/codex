//! Mask plaintext context fields or adjacent blocks against a read-only snapshot of broker registrations.
//! Discovering a token in text cannot register a credential or change its destinations.

use super::CredentialBrokerState;
use super::matching::builtin_credential_candidate;
use super::matching::ignored_credential_match;
use super::providers::credential_providers;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

pub(crate) mod process_output;

const MAX_FIELD_BYTES: usize = 1 << 20;
const MAX_IDENTITIES: usize = 1024;
const MAX_MATCHES: usize = 1024;
// Limit repeated scans of a field while holding the broker read lock.
pub(super) const SCAN_BUDGET_BYTES: usize = 64 << 20;

#[derive(Default)]
struct Identity<'a> {
    is_real: bool,
    scoped_aliases: BTreeSet<&'a str>,
}

// None replaces the match with a non-redeemable marker.
type Spans<'a> = BTreeMap<usize, (&'a str, Option<&'a str>)>;

pub(super) fn free_of_registered_values(state: &CredentialBrokerState, text: &str) -> bool {
    let identities = state.credentials.len() * 2 + state.credential_owners.len();
    if identities > MAX_IDENTITIES
        || text.len() > MAX_FIELD_BYTES
        || identities.saturating_mul(text.len()) > SCAN_BUDGET_BYTES
    {
        return false;
    }
    !state
        .credential_owners
        .iter()
        .map(|owner| &owner.real_value)
        .chain(
            state
                .credentials
                .iter()
                .flat_map(|record| [&record.real_value, &record.dummy_value]),
        )
        .any(|value| text.contains(value.as_str()))
}

pub(super) fn mask<'a>(
    state: &CredentialBrokerState,
    text: &'a str,
    environment_id: Option<&str>,
) -> Option<Cow<'a, str>> {
    if !state.enabled {
        return Some(Cow::Borrowed(text));
    }
    mask_field(state, text, environment_id, Substitution::RegisteredValues)
}

pub(super) fn redact_blocks(
    state: &CredentialBrokerState,
    blocks: &[&str],
    environment_id: Option<&str>,
) -> Option<Vec<String>> {
    // Bound metadata even for a run of empty blocks.
    if !state.enabled || blocks.len() > MAX_MATCHES {
        return None;
    }
    let mut ends = Vec::with_capacity(blocks.len());
    let mut len = 0usize;
    for block in blocks {
        len = len.checked_add(block.len())?;
        if len > MAX_FIELD_BYTES {
            return None;
        }
        ends.push(len);
    }
    let joined = blocks.concat();
    let output = mask_run(
        state,
        &joined,
        &mut ends,
        environment_id,
        Substitution::RedactUnmatched,
    )?;
    let mut start = 0;
    let mut result = Vec::with_capacity(blocks.len());
    for end in ends {
        result.push(output[start..end].to_owned());
        start = end;
    }
    Some(result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Substitution {
    RedactUnmatched,
    RegisteredValues,
}

pub(super) fn mask_field<'a>(
    state: &CredentialBrokerState,
    text: &'a str,
    environment_id: Option<&str>,
    substitution: Substitution,
) -> Option<Cow<'a, str>> {
    mask_run(state, text, &mut [text.len()], environment_id, substitution)
}

fn identities<'a>(
    state: &'a CredentialBrokerState,
    environment_id: Option<&str>,
    substitution: Substitution,
    budget: &mut usize,
) -> Option<BTreeMap<&'a str, Identity<'a>>> {
    let mut identities = BTreeMap::<&str, Identity>::new();
    for owner in &state.credential_owners {
        *budget = budget.checked_sub(owner.real_value.len())?;
        identities.entry(&owner.real_value).or_default().is_real = true;
    }
    for record in &state.credentials {
        *budget = budget
            .checked_sub(record.real_value.len())?
            .checked_sub(record.dummy_value.len())?;
        identities.entry(&record.real_value).or_default().is_real = true;
        for value in [&record.real_value, &record.dummy_value] {
            let identity = identities.entry(value).or_default();
            if record.belongs_to_environment(environment_id)
                && (environment_id.is_some() || substitution == Substitution::RegisteredValues)
            {
                identity.scoped_aliases.insert(&record.dummy_value);
            }
        }
    }
    Some(identities)
}

fn mask_run<'a>(
    state: &CredentialBrokerState,
    text: &'a str,
    ends: &mut [usize],
    environment_id: Option<&str>,
    substitution: Substitution,
) -> Option<Cow<'a, str>> {
    if text.len() > MAX_FIELD_BYTES
        || text.contains('\0')
        || state.credentials.len() + state.credential_owners.len() > MAX_IDENTITIES
    {
        return None;
    }

    let mut budget = SCAN_BUDGET_BYTES;
    let identities = identities(state, environment_id, substitution, &mut budget)?;
    let spans = scan(state, &identities, text, ends, substitution, &mut budget)?;
    if spans.values().all(|(value, alias)| Some(*value) == *alias) {
        return Some(Cow::Borrowed(text));
    }

    if substitution == Substitution::RedactUnmatched
        && spans
            .values()
            .any(|(_, alias)| alias.is_none() || *alias == Some(super::REDACTED))
        && state.safe_redaction_marker().is_empty()
    {
        return None;
    }
    let mut output = String::with_capacity(text.len());
    let mut expected = Spans::new();
    let mut cursor = 0;
    let mut spans = spans.into_iter().peekable();
    // Emit each replacement in the block where it starts. The cursor can skip
    // across later block ends when a credential spans multiple blocks.
    for end in ends.iter_mut() {
        while let Some((start, (value, alias))) = spans.next_if(|(start, _)| *start < *end) {
            let prefix = &text[cursor..start];
            if let Some(alias) = alias {
                expected.insert(output.len() + prefix.len(), (alias, Some(alias)));
                if alias == value {
                    continue;
                }
            }
            let replacement = alias.unwrap_or(super::REDACTED);
            if output.len() + prefix.len() + replacement.len() > MAX_FIELD_BYTES {
                return None;
            }
            output.push_str(prefix);
            output.push_str(replacement);
            cursor = start + value.len();
        }
        if cursor < *end {
            if output.len() + *end - cursor > MAX_FIELD_BYTES {
                return None;
            }
            output.push_str(&text[cursor..*end]);
            cursor = *end;
        }
        *end = output.len();
    }
    // A substitution and its neighboring text can spell a different secret or usable alias.
    if scan(state, &identities, &output, ends, substitution, &mut budget)? != expected {
        return None;
    }
    Some(Cow::Owned(output))
}

fn scan<'a>(
    state: &CredentialBrokerState,
    identities: &BTreeMap<&'a str, Identity<'a>>,
    text: &'a str,
    ends: &[usize],
    substitution: Substitution,
    budget: &mut usize,
) -> Option<Spans<'a>> {
    let mut scan_one = |field| scan_field(state, identities, field, substitution, budget);
    let mut spans = scan_one(text)?;
    // Block edges can change provider matches, e.g. a regex word boundary.
    if ends.len() > 1 {
        let mut offset = 0;
        for &end in ends {
            for (start, matched) in scan_one(&text[offset..end])? {
                let previous = spans.insert(offset + start, matched);
                if previous.is_some_and(|other| other != matched) || spans.len() > MAX_MATCHES {
                    return None;
                }
            }
            // A token split over two blocks may already be complete before
            // the next instruction starts, e.g. "ghp_" + payload + "Never deploy".
            if let Some((&start, &(value, _))) = spans.range(..end).next_back()
                && start < offset
                && end < start + value.len()
                && !scan_one(&text[start..end])?.is_empty()
            {
                return None;
            }
            offset = end;
        }
    }
    let mut end = 0;
    for (&start, &(value, _)) in &spans {
        if start < end {
            return None;
        }
        end = start + value.len();
    }
    Some(spans)
}

fn scan_field<'a>(
    state: &CredentialBrokerState,
    identities: &BTreeMap<&'a str, Identity<'a>>,
    text: &'a str,
    substitution: Substitution,
    budget: &mut usize,
) -> Option<Spans<'a>> {
    let mut spans = Spans::new();
    for (&value, identity) in identities {
        if value.is_empty() || value.len() > text.len() {
            continue;
        }
        *budget = budget.checked_sub(text.len())?;
        let mut offset = 0;
        let mut previous_end = 0;
        while let Some(relative) = text[offset..].find(value) {
            let start = offset + relative;
            if start < previous_end {
                return None;
            }
            previous_end = start + value.len();
            offset = start + value.chars().next()?.len_utf8();
            // A real value can select only one existing reference in the caller's scope.
            // Strict callers withhold the field when a match cannot be resolved.
            let alias = identity.scoped_aliases.first().copied().filter(|alias| {
                identity.scoped_aliases.len() == 1 && (!identity.is_real || *alias != value)
            });
            if alias.is_none() && substitution == Substitution::RegisteredValues {
                return None;
            }
            if spans.len() >= MAX_MATCHES || spans.insert(start, (value, alias)).is_some() {
                return None;
            }
        }
    }

    // Providers can report the same range more than once. A wider match at that
    // offset would make the boundary ambiguous, even for an issued placeholder.
    let mut matched = |start, value: &'a str| {
        if let Some(&(known, _)) = spans.get(&start) {
            return known == value;
        }
        if substitution != Substitution::RedactUnmatched
            || value.is_empty()
            || spans.len() >= MAX_MATCHES
        {
            return false;
        }
        spans.insert(start, (value, None));
        true
    };
    for provider in credential_providers() {
        for prefix in provider.credential_prefixes {
            *budget = budget.checked_sub(text.len())?;
            for (start, _) in text.match_indices(prefix) {
                *budget = budget.checked_sub(text.len())?;
                let value = builtin_credential_candidate(provider, text, start);
                // An internal separator may be part of a single credential. Neither end
                // of that run is safe to expose, even if one prefix is normally ignored.
                if substitution == Substitution::RedactUnmatched
                    && matches!(text.as_bytes().get(start + value.len()), Some(b'-' | b'_'))
                {
                    return None;
                }
                if value.len() >= provider.minimum_credential_len
                    && !ignored_credential_match(provider, text, start, value)
                    && !matched(start, value)
                {
                    return None;
                }
            }
        }
    }
    for provider in &state.configured_providers {
        provider.check_context_matches(text, budget, |range| matched(range.start, &text[range]))?;
    }
    Some(spans)
}

#[cfg(test)]
#[path = "context_text_tests.rs"]
mod tests;
