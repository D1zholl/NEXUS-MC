//! NEXUS MC - a compact Minecraft Java Edition launcher.
//!
//! The crate is intentionally split into independent layers:
//! - [`minecraft_core`] - Mojang metadata, resolution and game installation
//! - [`fabric_installer`] - Fabric Meta API integration
//! - [`loader_catalog`] - Forge and NeoForge build discovery and installation
//! - [`java_manager`] - Mojang Java runtime management
//! - [`modrinth`] - native Modrinth catalogue, compatibility and content manager
//! - [`workspace`] - NEXUS Workspace catalogue, manifests and managed pack files
//! - [`instance_manager`] - isolated instance folders
//! - [`downloader`] - resumable, integrity-checked HTTP downloads
//! - [`launcher`] - Java command-line construction and process launch
//! - [`ui`] - WebView2 HTML/CSS/JavaScript interface and IPC bridge
//! - [`headless`] - command-line install path used for diagnostics/tests

pub mod config;
pub mod downloader;
pub mod fabric_installer;
pub mod headless;
pub mod instance_manager;
pub mod java_manager;
pub mod launcher;
pub mod loader_catalog;
pub mod logging;
pub mod metadata;
pub mod minecraft_core;
pub mod modrinth;
pub mod quilt_installer;
pub mod server;
pub mod ui;
pub mod util;
pub mod workspace;

use std::path::PathBuf;

use anyhow::{Context, Result};

pub const LAUNCHER_NAME: &str = "NexusMC";
pub const LAUNCHER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// All launcher-owned directories. Instances live in a user-configurable
/// directory, but caches, logs and Java runtimes are shared application data.
#[derive(Clone, Debug)]
pub struct AppPaths {
    pub root: PathBuf,
    pub cache: PathBuf,
    pub runtimes: PathBuf,
    pub logs: PathBuf,
    pub default_instances: PathBuf,
}

impl AppPaths {
    pub fn discover(override_root: Option<PathBuf>) -> Result<Self> {
        let root =
            match override_root.or_else(|| std::env::var_os("NEXUSMC_HOME").map(PathBuf::from)) {
                Some(path) => path,
                None => dirs::data_dir()
                    .context("Windows не вернул каталог AppData")?
                    .join("NexusMC"),
            };
        Self::at(root)
    }

    pub fn at(root: PathBuf) -> Result<Self> {
        let paths = Self {
            cache: root.join("cache"),
            runtimes: root.join("runtimes"),
            logs: root.join("logs"),
            default_instances: root.join("instances"),
            root,
        };
        for dir in [&paths.root, &paths.cache, &paths.runtimes, &paths.logs] {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Не удалось создать каталог {}", dir.display()))?;
        }
        Ok(paths)
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }

    /// User-provided Classic backdrop media, copied out of its original
    /// location so the background keeps working if the source is moved.
    pub fn classic_background_dir(&self) -> PathBuf {
        self.root.join("classic-background")
    }
}
