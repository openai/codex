#![cfg(test)]
//! Checks which callback headers can supply a parent for a live invocation.

use super::SpanLink;
use super::context_from_trace_headers;
use opentelemetry::trace::TraceContextExt;

#[test]
fn callback_ids_must_be_full_width_even_when_they_parse_to_the_same_number() {
    let valid = "00-00000000000000000000000000000001-0000000000000002-01";
    let context = context_from_trace_headers(Some(valid), /*tracestate*/ None).unwrap();
    let invocation = SpanLink(context.span().span_context().clone());

    assert!(invocation.verified_callback_parent(valid).is_some());
    for malformed in [
        "00-00000000000000000000000000000001-2-01",
        "00-1-0000000000000002-01",
        "00-00000000000000000000000000000001-+000000000000002-01",
        "00-00000000000000000000000000000001-0000000000000002-01-",
    ] {
        assert!(
            invocation.verified_callback_parent(malformed).is_none(),
            "{malformed}"
        );
    }
}
