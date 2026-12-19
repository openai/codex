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
async fn mcp_metadata_times_out_while_host_discovery_is_pending() -> anyhow::Result<()> {
    // Leave the WebSocket handshake unanswered so both discovery paths wait on the connection.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let manager = crate::EnvironmentManager::default_for_tests();
    manager.upsert_environment(
        "offline".to_string(),
        format!("ws://{}", listener.local_addr()?),
        Some(Duration::from_secs(300)),
    )?;
    let environment = manager
        .get_environment("offline")
        .expect("registered executor");
    // The normal metadata path must keep its longer connection budget.
    let normal = environment.info();
    tokio::pin!(normal);
    assert!(futures::poll!(normal.as_mut()).is_pending());
    let start = Instant::now();
    let (info, config) = tokio::join!(
        environment.info_for_discovery(),
        environment.discover_http_mcp_servers(
            PathUri::parse("file:///workspace")?,
            /*reuse_cached_inputs*/ false,
            std::future::pending(),
        ),
    );
    for error in [info.unwrap_err(), config.unwrap_err()] {
        assert!(matches!(
            error,
            ExecServerError::EnvironmentInfoTimedOut { timeout } if timeout == DISCOVERY_TIMEOUT
        ));
    }
    assert!(futures::poll!(normal.as_mut()).is_pending());
    assert_eq!(start.elapsed(), Duration::from_secs(10));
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
