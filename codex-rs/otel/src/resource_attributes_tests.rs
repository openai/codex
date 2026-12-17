#![cfg(test)]

use super::merge_resource_attributes;
use opentelemetry::KeyValue;
use opentelemetry_sdk::Resource;
use pretty_assertions::assert_eq;
use std::collections::BTreeMap;
use std::collections::HashMap;

#[test]
fn configured_attributes_preserve_identity_and_signal_specific_builtins() {
    let builtins = vec![
        KeyValue::new("service.version", "1"),
        KeyValue::new("env", "test"),
        KeyValue::new("os", "detected-os"),
        KeyValue::new("os_version", "detected-version"),
    ];
    let configured = HashMap::from([
        ("service.name".to_string(), "spoofed".to_string()),
        ("service.version".to_string(), "spoofed".to_string()),
        ("env".to_string(), "spoofed".to_string()),
        ("host.name".to_string(), "spoofed".to_string()),
        ("os".to_string(), "spoofed".to_string()),
        ("os_version".to_string(), "spoofed".to_string()),
        ("deployment.team.name".to_string(), "platform".to_string()),
    ]);
    let attributes = merge_resource_attributes(builtins, &configured)
        .into_iter()
        .map(|kv| (kv.key.as_str().to_string(), kv.value.as_str().to_string()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        attributes,
        BTreeMap::from([
            ("service.version".to_string(), "1".to_string()),
            ("env".to_string(), "test".to_string()),
            ("os".to_string(), "detected-os".to_string()),
            ("os_version".to_string(), "detected-version".to_string()),
            ("deployment.team.name".to_string(), "platform".to_string()),
        ])
    );
}

#[test]
fn absent_configuration_preserves_sdk_detected_resources() {
    let builtins = vec![
        KeyValue::new("service.version", "1"),
        KeyValue::new("env", "test"),
    ];
    let baseline = Resource::builder()
        .with_service_name("test-service")
        .with_attributes(builtins.clone())
        .build();
    let merged = Resource::builder()
        .with_service_name("test-service")
        .with_attributes(merge_resource_attributes(builtins, &HashMap::new()))
        .build();
    assert_eq!(merged, baseline);
}
