//! Application requirements use managed precedence and deny unlisted destinations.

use super::*;
use crate::ConfigLayerStack;
use crate::ConfigRequirements;
use crate::ConfigRequirementsToml;
use crate::ConfigRequirementsWithSources;
use crate::RequirementSource;
use crate::RequirementsLayerEntry;
use crate::Sourced;
use crate::compose_requirements_for_hostname;
use crate::test_support::CloudConfigBundleFixture;
use crate::test_support::WORKLOAD_GRANT as ROUTES;
use pretty_assertions::assert_eq;
use std::sync::Arc;

const INSTALLATION: &str = r#"
[application.network.domains]
"shared.example.com" = "allow"
"installed.example.com" = "allow"
"blocked.example.com" = "deny"
"#;
const WORKSPACE: &str = r#"
[application.network.domains]
"shared.example.com" = "allow"
"workspace.example.com" = "allow"
"blocked.example.com" = "allow"
"#;
const MERGED: &str = r#"
[application.network.domains]
"shared.example.com" = "allow"
"installed.example.com" = "allow"
"workspace.example.com" = "allow"
"blocked.example.com" = "allow"
"#;

fn parse(contents: &str) -> ConfigRequirementsToml {
    toml::from_str(contents).expect("valid application requirements")
}

fn cloud_source() -> RequirementSource {
    RequirementSource::EnterpriseManaged {
        id: "workspace".to_string(),
        name: "Workspace policy".to_string(),
    }
}

fn system_source() -> RequirementSource {
    RequirementSource::SystemRequirementsToml {
        file: crate::AbsolutePathBuf::try_from(std::env::temp_dir().join("requirements.toml"))
            .expect("absolute requirements path"),
    }
}

fn managed_source() -> RequirementSource {
    RequirementSource::MdmManagedPreferences {
        domain: "com.openai.codex".to_string(),
        key: "requirements".to_string(),
    }
}

#[test]
fn application_network_defaults_to_enabled_and_denies_unlisted_domains() {
    assert!(parse("[application]").is_empty());
    let requirements = parse("[application.network]");
    assert!(!requirements.is_empty());
    assert_eq!(
        requirements.application,
        Some(ApplicationRequirementsToml {
            storage: None,
            network: Some(ApplicationNetworkRequirementsToml {
                enabled: true,
                domains: BTreeMap::new(),
            }),
        }),
    );
    assert_eq!(
        parse("[application.network.domains]\n\"EXAMPLE.com.\" = \"deny\""),
        parse("[application.network.domains]\n\"example.com\" = \"deny\""),
    );
}

#[test]
fn application_network_is_preserved_from_each_managed_source() {
    for source in [system_source(), managed_source(), cloud_source()] {
        let requirements = compose_requirements_for_hostname(
            [RequirementsLayerEntry::from_toml(
                source.clone(),
                INSTALLATION,
            )],
            /*hostname*/ None,
        )
        .expect("compose application requirements")
        .expect("application requirements are not empty");
        assert_eq!(
            requirements,
            ConfigRequirementsWithSources {
                application: Some(Sourced::new(
                    parse(INSTALLATION).application.expect("application"),
                    source,
                )),
                ..Default::default()
            },
        );
        let normalized: ConfigRequirements =
            requirements.clone().try_into().expect("runtime policy");
        assert_eq!(normalized.application, requirements.application);
    }
}

#[test]
fn application_network_uses_regular_toml_precedence() {
    let installed_wins = MERGED.replace(
        "\"blocked.example.com\" = \"allow\"",
        "\"blocked.example.com\" = \"deny\"",
    );
    let disabled_installation = format!("[application.network]\nenabled = false\n{INSTALLATION}");
    for (low, high, expected) in [
        (INSTALLATION, WORKSPACE, MERGED),
        (WORKSPACE, INSTALLATION, installed_wins.as_str()),
        (
            INSTALLATION,
            "[application.network]\nenabled = false",
            disabled_installation.as_str(),
        ),
        (
            disabled_installation.as_str(),
            "[application.network]\nenabled = true",
            INSTALLATION,
        ),
        (
            "[application.network]\nenabled = false",
            INSTALLATION,
            disabled_installation.as_str(),
        ),
        (INSTALLATION, "[application.network]", INSTALLATION),
        (INSTALLATION, "", INSTALLATION),
        ("[application]", INSTALLATION, INSTALLATION),
        ("[application.network]", WORKSPACE, WORKSPACE),
        (
            "[application.network.domains]\n'example.com' = 'allow'",
            "[application.network.domains]\n'EXAMPLE.COM.' = 'deny'",
            "[application.network.domains]\n'example.com' = 'deny'",
        ),
        (
            "[application.network.domains]\n'EXAMPLE.COM.' = 'deny'",
            "[application.network.domains]\n'example.com' = 'allow'",
            "[application.network.domains]\n'example.com' = 'allow'",
        ),
    ] {
        let composed = compose_requirements_for_hostname(
            [
                RequirementsLayerEntry::from_toml(managed_source(), low),
                RequirementsLayerEntry::from_toml(cloud_source(), high),
            ],
            /*hostname*/ None,
        )
        .expect("compose application requirements")
        .expect("configured requirements");
        assert_eq!(
            composed.into_toml(),
            parse(expected),
            "low: {low}, high: {high}"
        );
    }
}

#[test]
fn legacy_application_merge_uses_whole_table_precedence() {
    for (high, low) in [
        (INSTALLATION, WORKSPACE),
        (WORKSPACE, INSTALLATION),
        ("[application.network]\nenabled = false", INSTALLATION),
        ("[application]", INSTALLATION),
    ] {
        let mut composed = ConfigRequirementsWithSources::default();
        composed.merge_unset_fields(managed_source(), parse(high));
        composed.merge_unset_fields(cloud_source(), parse(low));
        assert_eq!(
            composed,
            ConfigRequirementsWithSources {
                application: Some(Sourced::new(
                    parse(high).application.expect("application"),
                    managed_source(),
                )),
                ..Default::default()
            },
        );
    }
    let mut composed = ConfigRequirementsWithSources::default();
    composed.merge_unset_fields(managed_source(), parse(""));
    composed.merge_unset_fields(cloud_source(), parse(INSTALLATION));
    assert_eq!(composed.into_toml(), parse(INSTALLATION));
}

#[test]
fn invalid_application_policy_is_rejected_before_layer_overrides() {
    for invalid in [
        "[application.network]\nenabled = 'true'",
        "[application.network]\nallowed_domains = ['example.com']",
        "[application.network.domains]\n'example.com' = 'prompt'",
        "[application.network.domains]\n'*.example.com' = 'allow'",
        "[application.network.domains]\n'https://example.com' = 'allow'",
        "[application.network.domains]\n'example.com:443' = 'allow'",
        "[application.network.domains]\n'example..com' = 'allow'",
        "[application.network.domains]\n' example.com' = 'allow'",
        "[application.network.domains]\n'EXAMPLE.com' = 'allow'\n'example.com.' = 'deny'",
    ] {
        assert!(
            toml::from_str::<ConfigRequirementsToml>(invalid).is_err(),
            "{invalid}"
        );
        assert!(
            compose_requirements_for_hostname(
                [
                    RequirementsLayerEntry::from_toml(cloud_source(), invalid),
                    RequirementsLayerEntry::from_toml(managed_source(), INSTALLATION),
                ],
                /*hostname*/ None,
            )
            .is_err(),
            "{invalid}"
        );
    }
}

#[test]
fn cloud_bundle_application_network_uses_managed_precedence() {
    let base_dir =
        crate::AbsolutePathBuf::try_from(std::env::temp_dir()).expect("absolute base directory");
    let bundle = crate::CloudConfigBundle {
        requirements_toml: crate::CloudRequirementsTomlBundle {
            enterprise_managed: vec![crate::CloudRequirementsFragment {
                id: "workspace".to_string(),
                name: "Workspace".to_string(),
                contents: WORKSPACE.to_string(),
            }],
        },
        ..Default::default()
    };
    let mut layers = crate::CloudConfigBundleLayers::from_bundle(bundle, &base_dir)
        .expect("load cloud bundle")
        .enterprise_managed_requirements;
    layers.push(RequirementsLayerEntry::from_toml(
        managed_source(),
        INSTALLATION,
    ));
    let composed = compose_requirements_for_hostname(layers, /*hostname*/ None)
        .expect("compose cloud and installation requirements")
        .expect("requirements");
    let expected = MERGED.replace(
        "\"blocked.example.com\" = \"allow\"",
        "\"blocked.example.com\" = \"deny\"",
    );
    assert_eq!(composed.into_toml(), parse(&expected));
}

#[test]
fn workload_grant_routes_are_atomic_managed_requirements() {
    assert!(!parse(ROUTES).is_empty());
    let higher = ROUTES.replace("broker.example", "new.example");
    let compose = |high: &str| {
        compose_requirements_for_hostname(
            [
                RequirementsLayerEntry::from_toml(system_source(), ROUTES),
                RequirementsLayerEntry::from_toml(cloud_source(), high),
            ],
            /*hostname*/ None,
        )
    };
    let malformed = ROUTES.split("partner_issuer").next().unwrap();
    let clear = "workload_grants = []";
    for (policy, expected, source) in [
        ("", ROUTES, system_source()),
        (higher.as_str(), higher.as_str(), cloud_source()),
        // Malformed policy must still shadow a valid lower-priority route.
        (malformed, malformed, cloud_source()),
        (
            "workload_grants = 42",
            "workload_grants = 42",
            cloud_source(),
        ),
        (clear, clear, cloud_source()),
    ] {
        let merged = compose(policy).unwrap().unwrap();
        assert_eq!(merged.clone().into_toml(), parse(expected));
        let effective = ConfigRequirements::try_from(merged).unwrap();
        assert_eq!(effective.application, None);
        let routes = parse(expected).workload_grants.unwrap();
        assert_eq!(
            effective.workload_grants,
            Some(Sourced::new(routes, source))
        );
    }
}

#[test]
fn workload_grants_keep_their_source_and_share_storage_across_snapshots() {
    let system = RequirementSource::SystemRequirementsToml {
        file: crate::AbsolutePathBuf::try_from(std::env::temp_dir().join("requirements.toml"))
            .expect("absolute requirements path"),
    };
    let merged = compose_requirements_for_hostname(
        [
            RequirementsLayerEntry::from_toml(system.clone(), INSTALLATION),
            RequirementsLayerEntry::from_toml(cloud_source(), ROUTES),
        ],
        /*hostname*/ None,
    )
    .unwrap()
    .unwrap();
    let effective = ConfigRequirements::try_from(merged.clone()).unwrap();
    let app = effective.application.as_ref().unwrap();
    assert_eq!(app.source, system);
    assert_eq!(app.value, parse(INSTALLATION).application.unwrap());
    let grants = effective.workload_grants.as_ref().unwrap();
    assert_eq!(grants.source, cloud_source());
    assert_eq!(grants.value, parse(ROUTES).workload_grants.unwrap());
    let stack = ConfigLayerStack::new(Vec::new(), effective, merged.into_toml()).unwrap();
    let copy = stack.clone();
    let routes = stack.requirements_toml().workload_grants.as_ref().unwrap();
    let raw = copy.requirements_toml().workload_grants.as_ref().unwrap();
    let loaded = copy.requirements().workload_grants.as_ref().unwrap();
    assert!(Arc::ptr_eq(routes, raw));
    assert!(Arc::ptr_eq(routes, &loaded.value));
}

#[test]
fn workload_grants_keep_the_strict_application_table_unchanged() {
    let app = parse(INSTALLATION).application.unwrap();
    let shared = format!("{INSTALLATION}\n{ROUTES}");
    let bundle = CloudConfigBundleFixture::enterprise_requirement(shared)
        .into_bundle()
        .requirements_toml;
    let local = crate::loader::LocalApplicationRequirements::default()
        .compose(bundle.clone())
        .unwrap();
    let merged = compose_requirements_for_hostname(bundle.into_layers(), /*hostname*/ None)
        .unwrap()
        .unwrap();
    let effective = ConfigRequirements::try_from(merged).unwrap();
    assert_eq!(local, Some(app));
    assert_eq!(effective.application.map(|sourced| sourced.value), local);
    assert!(effective.workload_grants.is_some());
    let nested = ROUTES.replace("[[workload_grants]]", "[[application.workload_grants]]");
    assert!(toml::from_str::<ConfigRequirementsToml>(&nested).is_err());
}
