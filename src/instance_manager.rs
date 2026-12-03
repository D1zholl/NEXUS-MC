use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::util;

pub const INSTANCE_CONFIG_FILE: &str = "instance.json";
pub const INSTALL_MARKER_FILE: &str = ".installed";
pub const DEFAULT_MEMORY_MB: u32 = 2048;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoaderKind {
    #[default]
    Vanilla,
    Fabric,
    Forge,
    #[serde(rename = "neoforge")]
    NeoForge,
    Quilt,
}

impl fmt::Display for LoaderKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vanilla => write!(formatter, "Vanilla"),
            Self::Fabric => write!(formatter, "Fabric"),
            Self::Forge => write!(formatter, "Forge"),
            Self::NeoForge => write!(formatter, "NeoForge"),
            Self::Quilt => write!(formatter, "Quilt"),
        }
    }
}

impl LoaderKind {
    pub fn parse(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "vanilla" => Ok(Self::Vanilla),
            "fabric" => Ok(Self::Fabric),
            "forge" => Ok(Self::Forge),
            "neoforge" | "neo-forge" | "neo_forge" => Ok(Self::NeoForge),
            "quilt" => Ok(Self::Quilt),
            other => bail!("Неизвестный загрузчик: {other}"),
        }
    }

    pub fn is_modded(self) -> bool {
        !matches!(self, Self::Vanilla)
    }

    /// Loaders that publish selectable builds. Fabric and Quilt resolve the
    /// newest compatible loader automatically, so only Forge/NeoForge expose
    /// a version picker in the manual instance dialog.
    pub fn has_selectable_builds(self) -> bool {
        matches!(self, Self::Forge | Self::NeoForge)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct InstanceConfig {
    pub schema: u32,
    pub name: String,
    pub mc_version: String,
    pub loader: LoaderKind,
    /// Pinned Forge/NeoForge build. For Fabric this stores the resolved loader
    /// version. Older instance files stored the same value as `fabric_loader`.
    #[serde(default, alias = "fabric_loader")]
    pub loader_version: Option<String>,
    pub profile_id: Option<String>,
    pub java_major: Option<u32>,
    pub java_component: Option<String>,
    pub memory_mb: u32,
    pub extra_jvm_args: String,
    pub installed: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_error: Option<String>,
    /// Set only for instances created from a NEXUS Workspace build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<WorkspaceLink>,
}

/// Persisted link between an instance and a published NEXUS Workspace build.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceLink {
    #[serde(rename = "build.id")]
    pub build_id: String,
    #[serde(rename = "build.slug")]
    pub slug: String,
    #[serde(rename = "build.release")]
    pub release: String,
    #[serde(default)]
    pub installed_at: String,
}

impl Default for InstanceConfig {
    fn default() -> Self {
        let now = util::now_rfc3339();
        Self {
            schema: 1,
            name: String::new(),
            mc_version: String::new(),
            loader: LoaderKind::Vanilla,
            loader_version: None,
            profile_id: None,
            java_major: None,
            java_component: None,
            memory_mb: DEFAULT_MEMORY_MB,
            extra_jvm_args: String::new(),
            installed: false,
            created_at: now.clone(),
            updated_at: now,
            last_error: None,
            workspace: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Instance {
    pub config: InstanceConfig,
    pub dir: PathBuf,
}

impl Instance {
    pub fn game_dir(&self) -> PathBuf {
        self.dir.join("game")
    }

    pub fn data_dir(&self) -> PathBuf {
        self.dir.join("data")
    }

    pub fn libraries_dir(&self) -> PathBuf {
        self.data_dir().join("libraries")
    }

    pub fn versions_dir(&self) -> PathBuf {
        self.data_dir().join("versions")
    }

    pub fn assets_dir(&self) -> PathBuf {
        self.data_dir().join("assets")
    }

    pub fn natives_dir(&self) -> PathBuf {
        self.data_dir().join("natives")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }

    pub fn marker_path(&self) -> PathBuf {
        self.data_dir().join(INSTALL_MARKER_FILE)
    }

    pub fn is_installed(&self) -> bool {
        // The marker is written only after every file passed validation; it is
        // authoritative even if the app was closed before instance.json
        // received the final status update.
        self.marker_path().is_file()
    }

    pub fn marker(&self) -> Result<InstallMarker> {
        util::read_json(&self.marker_path())
    }

    pub fn write_marker(&self, marker: &InstallMarker) -> Result<()> {
        util::write_json_atomic(&self.marker_path(), marker)
    }

    /// Installation markers contain absolute paths. A folder rename must rewrite
    /// those paths or the next launch would point at the old directory.
    fn rewrite_marker_after_move(&self, old_dir: &Path) -> Result<()> {
        if !self.marker_path().is_file() {
            return Ok(());
        }
        let mut marker: InstallMarker = self.marker()?;
        let remap = |value: &str| -> String {
            let path = Path::new(value);
            match path.strip_prefix(old_dir) {
                Ok(relative) => self.dir.join(relative).to_string_lossy().into_owned(),
                Err(_) => value.to_string(),
            }
        };
        marker.classpath = marker.classpath.iter().map(|path| remap(path)).collect();
        marker.assets_root = remap(&marker.assets_root);
        marker.natives_dir = remap(&marker.natives_dir);
        marker.legacy_assets_dir = marker.legacy_assets_dir.as_deref().map(remap);
        marker.log_config = marker.log_config.as_deref().map(remap);
        self.write_marker(&marker)
    }

    pub fn validate_install(&self) -> Result<()> {
        if !self.is_installed() {
            bail!("Инстанс не установлен — нажмите «Установить»");
        }
        let marker = self.marker()?;
        if !Path::new(&marker.java_path).is_file() {
            bail!(
                "Файл Java не найден: {}. Переустановите инстанс.",
                marker.java_path
            );
        }
        for entry in &marker.classpath {
            if !Path::new(entry).is_file() {
                bail!("Отсутствует библиотека: {entry}. Переустановите инстанс.");
            }
        }
        Ok(())
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            self.game_dir(),
            self.data_dir(),
            self.libraries_dir(),
            self.versions_dir(),
            self.assets_dir(),
            self.natives_dir(),
            self.logs_dir(),
        ] {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("Не удалось создать каталог {}", dir.display()))?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstallMarker {
    pub schema: u32,
    pub mc_version: String,
    pub profile_id: String,
    pub loader: LoaderKind,
    #[serde(default, alias = "fabric_loader")]
    pub loader_version: Option<String>,
    pub java_path: String,
    pub java_major: u32,
    pub classpath: Vec<String>,
    pub main_class: String,
    pub assets_root: String,
    pub asset_index: String,
    #[serde(default)]
    pub legacy_assets_dir: Option<String>,
    pub natives_dir: String,
    #[serde(default)]
    pub log_config: Option<String>,
    pub installed_at: String,
}

#[derive(Clone, Debug)]
pub struct InstanceManager {
    root: PathBuf,
}

impl InstanceManager {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_root(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root).with_context(|| {
            format!(
                "Не удалось создать каталог инстансов {}",
                self.root.display()
            )
        })
    }

    pub fn list(&self) -> Result<Vec<Instance>> {
        self.ensure_root()?;
        let mut instances = Vec::new();
        for entry in std::fs::read_dir(&self.root)
            .with_context(|| format!("Не удалось прочитать {}", self.root.display()))?
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    log::warn!("Не удалось прочитать элемент каталога инстансов: {error}");
                    continue;
                }
            };
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let dir = entry.path();
            match self.load_at(&dir) {
                Ok(instance) => instances.push(instance),
                Err(error) => {
                    log::warn!("Пропущен некорректный инстанс {}: {error:#}", dir.display())
                }
            }
        }
        instances.sort_by_key(|instance| instance.config.name.to_lowercase());
        Ok(instances)
    }

    pub fn load(&self, name: &str) -> Result<Instance> {
        validate_instance_name(name).map_err(anyhow::Error::msg)?;
        let dir = self.root.join(name);
        self.load_at(&dir)
    }

    fn load_at(&self, dir: &Path) -> Result<Instance> {
        let config_path = dir.join(INSTANCE_CONFIG_FILE);
        let mut config: InstanceConfig = util::read_json(&config_path)
            .with_context(|| format!("Не удалось прочитать {}", config_path.display()))?;
        let folder_name = dir
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| anyhow::anyhow!("Некорректное имя каталога инстанса"))?
            .to_string();
        config.name = folder_name;
        if config.memory_mb < 512 {
            config.memory_mb = DEFAULT_MEMORY_MB;
        }
        Ok(Instance {
            config,
            dir: dir.to_path_buf(),
        })
    }

    pub fn create(&self, name: &str, mc_version: &str, loader: LoaderKind) -> Result<Instance> {
        self.create_with_loader(name, mc_version, loader, None)
    }

    pub fn create_with_loader(
        &self,
        name: &str,
        mc_version: &str,
        loader: LoaderKind,
        loader_version: Option<&str>,
    ) -> Result<Instance> {
        let name = validate_instance_name(name).map_err(anyhow::Error::msg)?;
        if mc_version.trim().is_empty() {
            bail!("Не выбрана версия Minecraft");
        }
        if let Some(version) = loader_version {
            if !version.trim().is_empty() {
                crate::loader_catalog::validate_artifact_version(version)?;
            }
        }
        self.ensure_root()?;
        if util::unique_case_insensitive_path(&self.root, name).is_some() {
            bail!("Инстанс с названием «{name}» уже существует");
        }
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Не удалось создать каталог {}", dir.display()))?;
        let config = InstanceConfig {
            name: name.to_string(),
            mc_version: mc_version.to_string(),
            loader,
            loader_version: loader_version
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            ..Default::default()
        };
        let instance = Instance {
            config,
            dir: dir.clone(),
        };
        instance.ensure_dirs()?;
        self.save(&instance)?;
        log::info!(
            "Создан инстанс «{}» (Minecraft {}, {})",
            name,
            mc_version,
            loader
        );
        Ok(instance)
    }

    pub fn save(&self, instance: &Instance) -> Result<()> {
        let mut config = instance.config.clone();
        config.updated_at = util::now_rfc3339();
        util::write_json_atomic(&instance.dir.join(INSTANCE_CONFIG_FILE), &config)
            .with_context(|| format!("Не удалось сохранить настройки инстанса «{}»", config.name))
    }

    pub fn update<F>(&self, name: &str, update: F) -> Result<Instance>
    where
        F: FnOnce(&mut InstanceConfig) -> Result<()>,
    {
        let mut instance = self.load(name)?;
        update(&mut instance.config)?;
        self.save(&instance)?;
        Ok(instance)
    }

    pub fn rename(&self, old_name: &str, new_name: &str) -> Result<Instance> {
        let old_name = validate_instance_name(old_name).map_err(anyhow::Error::msg)?;
        let new_name = validate_instance_name(new_name).map_err(anyhow::Error::msg)?;
        if old_name == new_name {
            return self.load(old_name);
        }
        let old_dir = self.root.join(old_name);
        let mut instance = self.load_at(&old_dir)?;
        if util::unique_case_insensitive_path(&self.root, new_name).is_some() {
            bail!("Инстанс с названием «{new_name}» уже существует");
        }
        let new_dir = self.root.join(new_name);
        std::fs::rename(&old_dir, &new_dir)
            .with_context(|| format!("Не удалось переименовать «{old_name}» в «{new_name}»"))?;
        instance.dir = new_dir.clone();
        instance.config.name = new_name.to_string();
        if let Err(error) = instance.rewrite_marker_after_move(&old_dir) {
            let _ = std::fs::rename(&new_dir, &old_dir);
            return Err(error).context("Не удалось обновить пути установленного инстанса");
        }
        if let Err(error) = self.save(&instance) {
            // Best effort rollback keeps the folder, marker and JSON consistent.
            let moved_back = Instance {
                config: instance.config.clone(),
                dir: old_dir.clone(),
            };
            let _ = std::fs::rename(&new_dir, &old_dir);
            let _ = moved_back.rewrite_marker_after_move(&new_dir);
            return Err(error);
        }
        log::info!("Инстанс «{old_name}» переименован в «{new_name}»");
        Ok(instance)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let name = validate_instance_name(name).map_err(anyhow::Error::msg)?;
        let dir = self.root.join(name);
        if !dir.exists() {
            bail!("Инстанс «{name}» не найден");
        }
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("Не удалось удалить инстанс «{name}» ({})", dir.display()))?;
        log::info!("Инстанс «{name}» удалён");
        Ok(())
    }
}

/// Names become directory names, therefore Windows-invalid characters and
/// reserved device names are rejected instead of silently mangled.
pub fn validate_instance_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Введите название инстанса".to_string());
    }
    if name.chars().count() > 48 {
        return Err("Название инстанса не должно быть длиннее 48 символов".to_string());
    }
    if name == "." || name == ".." {
        return Err("Это название зарезервировано Windows".to_string());
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err("Название не может заканчиваться пробелом или точкой".to_string());
    }
    if name
        .chars()
        .any(|character| character.is_control() || "<>:\"/\\|?*".contains(character))
    {
        return Err(
            "Название содержит запрещённые Windows символы: < > : \" / \\ | ? *".to_string(),
        );
    }
    let base = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let reserved = matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        return Err("Это имя зарезервировано Windows".to_string());
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_instance_names() {
        assert!(validate_instance_name("My World").is_ok());
        assert!(validate_instance_name("Мир 1").is_ok());
        assert!(validate_instance_name("").is_err());
        assert!(validate_instance_name("bad/name").is_err());
        assert!(validate_instance_name("CON").is_err());
        assert!(validate_instance_name("ends.").is_err());
        assert!(validate_instance_name("..").is_err());
    }

    #[test]
    fn parses_and_serializes_new_loader_kinds() {
        assert_eq!(LoaderKind::parse("forge").unwrap(), LoaderKind::Forge);
        assert_eq!(
            LoaderKind::parse("neo-forge").unwrap(),
            LoaderKind::NeoForge
        );
        assert_eq!(LoaderKind::parse("quilt").unwrap(), LoaderKind::Quilt);
        assert_eq!(
            serde_json::to_string(&LoaderKind::NeoForge).unwrap(),
            "\"neoforge\""
        );
        assert_eq!(
            serde_json::to_string(&LoaderKind::Quilt).unwrap(),
            "\"quilt\""
        );
        let restored: LoaderKind = serde_json::from_str("\"neoforge\"").unwrap();
        assert_eq!(restored, LoaderKind::NeoForge);
        let restored: LoaderKind = serde_json::from_str("\"quilt\"").unwrap();
        assert_eq!(restored, LoaderKind::Quilt);
    }

    #[test]
    fn old_fabric_loader_field_is_still_accepted() {
        let json = r#"{
            "name": "Old",
            "mc_version": "1.21.1",
            "loader": "fabric",
            "fabric_loader": "0.16.9"
        }"#;
        let config: InstanceConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.loader_version.as_deref(), Some("0.16.9"));
        let serialized = serde_json::to_string(&config).unwrap();
        assert!(serialized.contains("\"loader_version\":\"0.16.9\""));
        assert!(!serialized.contains("fabric_loader"));
    }

    #[test]
    fn rename_rewrites_install_marker_paths() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().to_path_buf());
        let instance = manager
            .create("Old", "1.20.1", LoaderKind::Vanilla)
            .unwrap();
        let old_dir = instance.dir.clone();
        let marker = InstallMarker {
            schema: 1,
            mc_version: "1.20.1".into(),
            profile_id: "1.20.1".into(),
            loader: LoaderKind::Vanilla,
            loader_version: None,
            java_path: "C:/runtimes/java.exe".into(),
            java_major: 17,
            classpath: vec![old_dir
                .join("data/libraries/a.jar")
                .to_string_lossy()
                .into_owned()],
            main_class: "net.minecraft.client.main.Main".into(),
            assets_root: old_dir.join("data/assets").to_string_lossy().into_owned(),
            asset_index: "5".into(),
            legacy_assets_dir: None,
            natives_dir: old_dir.join("data/natives").to_string_lossy().into_owned(),
            log_config: Some(
                old_dir
                    .join("data/logging/client.xml")
                    .to_string_lossy()
                    .into_owned(),
            ),
            installed_at: util::now_rfc3339(),
        };
        instance.write_marker(&marker).unwrap();
        manager
            .update("Old", |config| {
                config.installed = true;
                Ok(())
            })
            .unwrap();

        let renamed = manager.rename("Old", "New").unwrap();
        let marker = renamed.marker().unwrap();
        assert!(marker.classpath[0].contains("\\New\\"));
        assert!(marker.assets_root.contains("\\New\\"));
        assert!(marker.natives_dir.contains("\\New\\"));
        assert!(marker.log_config.unwrap().contains("\\New\\"));
        assert!(!old_dir.exists());
    }

    #[test]
    fn creates_renames_and_deletes_isolated_instances() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().to_path_buf());
        let first = manager
            .create("Alpha", "1.20.1", LoaderKind::Vanilla)
            .unwrap();
        let second = manager
            .create("Beta", "1.21.4", LoaderKind::Fabric)
            .unwrap();
        assert!(first.game_dir().starts_with(temp.path()));
        assert!(second.data_dir().starts_with(temp.path()));
        assert_ne!(first.game_dir(), second.game_dir());
        assert_eq!(manager.list().unwrap().len(), 2);

        let renamed = manager.rename("Alpha", "Gamma").unwrap();
        assert!(renamed.game_dir().exists());
        assert!(!first.dir.exists());
        assert_eq!(manager.list().unwrap().len(), 2);

        manager.delete("Gamma").unwrap();
        assert_eq!(manager.list().unwrap().len(), 1);
    }
}
