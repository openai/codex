use super::*;
use pretty_assertions::assert_eq;
use std::time::Duration;
use tokio::time::Instant;
use tokio::time::sleep;

/// Legacy file and MDM values must still win after a CLI preference is projected.
#[test]
fn startup_preference_stays_below_both_managed_layers() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let cwd = AbsolutePathBuf::from_absolute_path(temp.path())?;
    let project = ConfigLayerSource::Project {
        dot_codex_folder: cwd.join(".codex"),
    };
    let file = ConfigLayerSource::LegacyManagedConfigTomlFromFile {
        file: cwd.join("managed_config.toml"),
    };
    for managed in [file, ConfigLayerSource::LegacyManagedConfigTomlFromMdm] {
        let mut layers = LocalConfigLayers {
            config: LocalTomlLayerStack {
                layers: vec![project.clone(), managed.clone()]
                    .into_iter()
                    .map(|source| LocalTomlLayer {
                        source,
                        base_dir: cwd.clone(),
                        toml: toml::Value::Table(toml::toml! { [features] prefer_mxc = false }),
                    })
                    .collect(),
                cloud_insertion_index: 0,
            },
            requirements: LocalTomlLayerStack {
                layers: Vec::new(),
                cloud_insertion_index: 0,
            },
        };
        include_startup_preference(&mut layers, &cwd, Some(true));
        let projected = layers.project(&[vec!["features".into(), "prefer_mxc".into()]], &[]);
        assert_eq!(
            projected
                .config
                .layers
                .iter()
                .map(|l| &l.source)
                .collect::<Vec<_>>(),
            [&project, &ConfigLayerSource::SessionFlags, &managed],
        );
        let mut effective = toml::Value::Table(toml::map::Map::new());
        for layer in projected.config.layers {
            codex_config::merge_toml_values(&mut effective, &layer.toml);
        }
        assert_eq!(effective["features"]["prefer_mxc"].as_bool(), Some(false));
        assert_eq!(projected.config.cloud_insertion_index, 0);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn config_queued_behind_discovery_keeps_its_original_timeout() {
    // The executor handles discovery first, then finishes the pending config request.
    let queued_config = async {
        sleep(Duration::from_secs(14)).await;
        Ok(())
    };
    let discovery = sleep(Duration::from_secs(12));
    mcp_discovery_with_timeout(queued_config, discovery)
        .await
        .expect("a 2-second config read after discovery should finish");

    let start = Instant::now();
    let hung_config = std::future::pending::<Result<(), crate::ExecServerError>>();
    let discovery = sleep(Duration::from_secs(12));
    let error = mcp_discovery_with_timeout(hung_config, discovery)
        .await
        .expect_err("a stalled config read must time out");
    assert!(
        error
            .to_string()
            .contains("executor MCP discovery timed out")
    );
    assert_eq!(start.elapsed(), Duration::from_secs(22));
}
