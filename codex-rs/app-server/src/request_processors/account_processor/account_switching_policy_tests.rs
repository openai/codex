use super::*;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;

fn assert_switching_for_membership(mut membership: Value, expected: bool) {
    let personal = json!({"id": "personal", "account_id": "personal", "plan_type": "free"});
    membership["id"] = json!("other");
    membership["account_id"] = json!("other");
    for payload in [
        json!({"accounts": [personal, membership]}),
        json!({"accounts": {"personal": {"account": personal}, "default": {"account": personal}, "other": {"account": membership}}, "account_ordering": ["personal", "other"]}),
    ] {
        let response: AccountsCheckResponse =
            serde_json::from_value(payload).expect("membership response");
        for selected in ["personal", "other"] {
            assert_eq!(
                check_account_switch_policy(&response, Some(selected)).is_ok(),
                expected,
                "membership {membership}, selected {selected}"
            );
        }
        assert!(check_account_switch_policy(&response, Some("absent")).is_err());
        assert_eq!(response.accounts.len(), 2);
    }
}

#[test]
fn account_switching_uses_membership_skus_in_both_wire_shapes() {
    for (sku, consent, expected) in [
        (json!("plus"), false, true),
        (json!("education"), false, true),
        (json!("rosalind_academic_prolite"), false, true),
        (json!("hc"), false, false),
        (json!("k12"), false, true),
        (json!("free_workspace"), false, true),
        (json!("deprecated_edu"), false, true),
        (json!("rosalind_academic"), false, true),
        (json!("quorum"), false, true),
        (json!("business"), false, false),
        (json!("hc26"), false, false),
        (json!("future_sku"), false, false),
        (json!("future_sku"), true, true),
        (json!("enterprise"), true, true),
        (json!(""), true, false),
        (Value::Null, true, false),
        (json!(7), true, false),
    ] {
        assert_switching_for_membership(
            json!({"plan_type": sku, "enable_account_switching": consent}),
            expected,
        );
    }
}

#[test]
fn self_serve_business_uses_its_own_default_on_setting() {
    // All three wire names default on, regardless of the enterprise setting.
    for sku in [
        "team",
        "self_serve_business_prolite",
        "self_serve_business_usage_based",
    ] {
        assert_switching_for_membership(
            json!({"plan_type": sku, "enable_account_switching": false}),
            /*expected*/ true,
        );
    }
    for (setting, expected) in [
        (Value::Null, true),
        (json!(true), true),
        (json!(false), false),
    ] {
        assert_switching_for_membership(
            json!({"plan_type": "team", "enable_account_switching": !expected, "self_serve_business_account_switching_enabled": setting}),
            expected,
        );
    }
    assert_switching_for_membership(
        json!({"plan_type":"free", "self_serve_business_account_switching_enabled":false}),
        /*expected*/ true,
    );
    assert_switching_for_membership(
        json!({"plan_type":"business", "enable_account_switching":false, "self_serve_business_account_switching_enabled":true}),
        /*expected*/ false,
    );
    assert_switching_for_membership(
        json!({"plan_type":"business", "enable_account_switching":true, "self_serve_business_account_switching_enabled":false}),
        /*expected*/ true,
    );
}

#[test]
fn invalid_selected_membership_or_incomplete_inventory_cannot_authorize_switching() {
    let missing = json!({"id": "a", "account_id": "a", "enableAccountSwitching": true});
    let personal = json!({"account_id": "a", "plan_type": "free"});
    let managed =
        json!({"account_id": "b", "plan_type": "business", "enable_account_switching": false});
    for payload in [
        json!({}),
        json!({"accounts": [missing]}),
        json!({"accounts": [{"id":"a", "plan_type":"plus", "workspace_backend_origin":"https://gov.chatgpt.com"}]}),
        json!({"accounts": [{"id":"a", "plan_type":"plus", "is_deactivated":true}]}),
        json!({"accounts": [{"id":"a", "plan_type":"plus"}, {"id":"a", "plan_type":"plus"}]}),
        json!({"accounts": {"a": {"account": missing}}, "account_ordering": ["a"]}),
        json!({"accounts": {"a": {"account": personal}, "b": {"account": managed}}, "account_ordering": ["a"]}),
        json!({"accounts": {"default": {"account": personal}}, "account_ordering": ["default"]}),
    ] {
        let response: AccountsCheckResponse =
            serde_json::from_value(payload).expect("membership response");
        assert!(check_account_switch_policy(&response, Some("a")).is_err());
    }
}
