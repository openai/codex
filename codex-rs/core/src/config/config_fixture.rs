//! Files for tests that load real config layers through `ConfigBuilder`.
//! Keep the fixture alive while the loaded config needs its paths.

#![cfg(test)]

use super::Config;
use super::ConfigBuilder;
use codex_config::CONFIG_TOML_FILE;
use codex_config::LoaderOverrides;
use std::fs;
use std::io;
use std::path::PathBuf;
use tempfile::TempDir;

pub(super) struct ConfigFixture {
    pub(super) cwd: TempDir,
    pub(super) codex_home: PathBuf,
    requirements_path: PathBuf,
}

impl ConfigFixture {
    pub(super) fn new() -> io::Result<Self> {
        let cwd = tempfile::tempdir()?;
        let codex_home = cwd.path().join("home");
        fs::create_dir(&codex_home)?;
        let requirements_path = cwd.path().join("requirements.toml");
        Ok(Self {
            cwd,
            codex_home,
            requirements_path,
        })
    }

    pub(super) fn write_user_config(&self, contents: &str) -> io::Result<()> {
        fs::write(self.codex_home.join(CONFIG_TOML_FILE), contents)
    }

    pub(super) fn write_requirements(&self, contents: &str) -> io::Result<()> {
        fs::write(&self.requirements_path, contents)
    }

    pub(super) async fn load(&self) -> io::Result<Config> {
        self.builder().build().await
    }

    pub(super) fn builder(&self) -> ConfigBuilder {
        let cwd = self.cwd.path();
        ConfigBuilder::default()
            .codex_home(self.codex_home.clone())
            .fallback_cwd(Some(cwd.to_path_buf()))
            .loader_overrides(LoaderOverrides {
                system_config_path: Some(cwd.join("system.toml")),
                managed_config_path: Some(cwd.join("managed_config.toml")),
                system_requirements_path: Some(self.requirements_path.clone()),
                ..LoaderOverrides::without_managed_config_for_tests()
            })
    }
}
