#![cfg(test)]

use super::CurrentUserSpend;
use super::decode_usage;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

fn usage(used: &str, limit: Option<&str>, reached: bool) -> Value {
    json!({
        "reached": reached,
        "usage_periods": [{
            "period": "month",
            "period_start": 1793491200,
            "period_end": 1796083200,
            "current_usage_amount": {"amount": used, "unit": "usd"},
            "effective_usage_limit": limit.map(|amount| json!({"amount": amount, "unit": "usd"})),
        }],
    })
}

#[test]
fn monthly_usage_preserves_dollars_and_handles_capped_and_uncapped_spend() {
    for (used, limit, reached, percent) in [
        ("78.42", Some("100.00"), false, Some(78)),
        ("74.60", Some("100.00"), false, Some(75)),
        ("8.95", Some("10.00"), false, Some(90)),
        ("8.85", Some("10.00"), false, Some(88)),
        ("8.949999999", Some("10.00"), false, Some(89)),
        ("1.00", Some("8.00"), false, Some(12)),
        ("3.00", Some("8.00"), false, Some(38)),
        ("0.000000099", Some("0.000000100"), false, Some(99)),
        ("99.999999999", Some("100.00"), false, Some(100)),
        (
            "18446744073709551615.999999998",
            Some("18446744073709551615.999999999"),
            false,
            Some(100),
        ),
        ("0.00", Some("0.00"), true, Some(100)),
        ("101.99", Some("100.00"), true, Some(100)),
        ("70.00", None, false, None),
    ] {
        let body = usage(used, limit, reached);
        assert_eq!(
            decode_usage(&serde_json::to_vec(&body).unwrap()),
            Some(CurrentUserSpend {
                used_usd: used.into(),
                limit_usd: limit.map(str::to_owned),
                used_percent: percent,
                reached,
                period_start: 1793491200,
                resets_at: 1796083200,
            })
        );
    }
}

#[test]
fn malformed_periods_units_and_amounts_do_not_become_uncapped_usage() {
    let sample = usage("1.00", Some("20.00"), /*reached*/ false);
    for (pointer, bad) in [
        ("/usage_periods", json!([])),
        ("/usage_periods/0/period", json!("day")),
        ("/usage_periods/0/period_end", json!(0)),
        (
            "/usage_periods/0/current_usage_amount/unit",
            json!("credits"),
        ),
        (
            "/usage_periods/0/current_usage_amount/amount",
            json!("-1.00"),
        ),
        ("/usage_periods/0/current_usage_amount/amount", json!("1.0")),
        (
            "/usage_periods/0/current_usage_amount/amount",
            json!("1.0000000000"),
        ),
        (
            "/usage_periods/0/effective_usage_limit/amount",
            json!("1.00e2"),
        ),
        (
            "/usage_periods/0/effective_usage_limit/amount",
            json!("18446744073709551616.00"),
        ),
        (
            "/usage_periods/0/effective_usage_limit/amount",
            json!("NaN"),
        ),
    ] {
        let mut value = sample.clone();
        *value.pointer_mut(pointer).unwrap() = bad;
        assert_eq!(decode_usage(&serde_json::to_vec(&value).unwrap()), None);
    }
    let mut missing = sample;
    missing["usage_periods"][0]
        .as_object_mut()
        .unwrap()
        .remove("effective_usage_limit");
    assert_eq!(decode_usage(&serde_json::to_vec(&missing).unwrap()), None);
}
