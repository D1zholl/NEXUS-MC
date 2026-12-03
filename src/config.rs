use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::util;
use crate::AppPaths;

/// Custom Classic-mode backdrop. The media file itself is copied into the
/// launcher data directory (never referenced by its original path) and is
/// served back to the WebView through the private UI protocol.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ClassicBackground {
    /// `image` or `video`.
    pub kind: String,
    /// Original file name, shown in the settings panel.
    pub name: String,
    /// File name inside the launcher's `classic-background` directory.
    pub media: String,
    /// Cache-busting timestamp of the last upload.
    pub updated_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub nickname: String,
    pub instances_dir: PathBuf,
    /// Root directory for local Minecraft servers. Every server is a folder
    /// inside it, independent from client instances.
    pub servers_dir: PathBuf,
    pub version_manifest_url: String,
    pub java_manifest_url: String,
    pub fabric_api_base: String,
    pub quilt_api_base: String,
    pub paper_api_base: String,
    pub purpur_api_base: String,
    pub adoptium_api_base: String,
    pub forge_maven_base: String,
    pub forge_metadata_url: String,
    pub forge_promotions_url: String,
    pub neoforge_maven_base: String,
    pub neoforge_metadata_url: String,
    pub neoforge_legacy_metadata_url: String,
    /// Modrinth API v2 root. Search, projects, versions and tags all use it.
    pub modrinth_api_base: String,
    /// NEXUS Workspace server root. The launcher token itself is stored
    /// separately with Windows DPAPI, never in this plain JSON file.
    pub workspace_base_url: String,
    pub workspace_username: String,
    /// Close the launcher window as soon as Minecraft has been spawned.
    pub close_after_launch: bool,
    /// Visual style of the interface: `classic` (default) or `neon`.
    pub ui_theme: String,
    /// Optional user photo/video shown behind the Classic theme.
    pub classic_background: Option<ClassicBackground>,
    /// Whether the first-run welcome wizard has already been completed.
    /// The wizard is shown only while this is `false`.
    pub welcome_completed: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            nickname: "Player".to_string(),
            instances_dir: PathBuf::new(),
            servers_dir: PathBuf::new(),
            version_manifest_url: "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json"
                .to_string(),
            java_manifest_url: "https://piston-meta.mojang.com/v1/products/java-runtime/2ec0cc96c44e5a76b9c8b7c39df7210883d12871/all.json".to_string(),
            fabric_api_base: "https://meta.fabricmc.net/v2".to_string(),
            quilt_api_base: "https://meta.quiltmc.org/v3".to_string(),
            paper_api_base: "https://fill.papermc.io/v3".to_string(),
            purpur_api_base: "https://api.purpurmc.org/v2".to_string(),
            adoptium_api_base: "https://api.adoptium.net/v3".to_string(),
            forge_maven_base: "https://maven.minecraftforge.net/".to_string(),
            forge_metadata_url:
                "https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml"
                    .to_string(),
            forge_promotions_url:
                "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json"
                    .to_string(),
            neoforge_maven_base: "https://maven.neoforged.net/releases/".to_string(),
            neoforge_metadata_url:
                "https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml"
                    .to_string(),
            neoforge_legacy_metadata_url:
                "https://maven.neoforged.net/releases/net/neoforged/forge/maven-metadata.xml"
                    .to_string(),
            modrinth_api_base: "https://api.modrinth.com/v2".to_string(),
            workspace_base_url: "https://maxwebadress.site".to_string(),
            workspace_username: String::new(),
            close_after_launch: false,
            ui_theme: "classic".to_string(),
            classic_background: None,
            welcome_completed: false,
        }
    }
}

impl AppConfig {
    pub fn load(paths: &AppPaths) -> Result<Self> {
        let path = paths.config_file();
        if !path.exists() {
            let config = Self {
                instances_dir: paths.default_instances.clone(),
                ..Default::default()
            };
            config.save(paths)?;
            log::info!("Создан файл настроек {}", path.display());
            return Ok(config);
        }
        let mut config: Self = match util::read_json(&path) {
            Ok(config) => config,
            Err(error) => {
                let backup = path.with_extension(format!(
                    "broken-{}.json",
                    chrono::Utc::now().format("%Y%m%d-%H%M%S")
                ));
                let _ = std::fs::copy(&path, &backup);
                log::error!(
                    "Настройки {} повреждены ({error:#}); используется конфигурация по умолчанию, копия: {}",
                    path.display(),
                    backup.display()
                );
                let config = Self {
                    instances_dir: paths.default_instances.clone(),
                    ..Default::default()
                };
                config.save(paths)?;
                return Ok(config);
            }
        };
        // `welcome_completed` did not exist in configs written before the
        // welcome wizard was added. Treat those installs as already set up so
        // an update never replays the first-run flow.
        let had_welcome_flag = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|raw| {
                raw.as_object()
                    .map(|object| object.contains_key("welcome_completed"))
            })
            .unwrap_or(false);
        if !had_welcome_flag {
            config.welcome_completed = true;
        }
        if config.instances_dir.as_os_str().is_empty() {
            config.instances_dir = paths.default_instances.clone();
        }
        if config.servers_dir.as_os_str().is_empty() {
            config.servers_dir = paths.root.join("servers");
        }
        if config.version_manifest_url.trim().is_empty() {
            config.version_manifest_url = Self::default().version_manifest_url;
        }
        if config.java_manifest_url.trim().is_empty() {
            config.java_manifest_url = Self::default().java_manifest_url;
        }
        if config.fabric_api_base.trim().is_empty() {
            config.fabric_api_base = Self::default().fabric_api_base;
        }
        let defaults = Self::default();
        if config.quilt_api_base.trim().is_empty() {
            config.quilt_api_base = defaults.quilt_api_base;
        }
        if config.paper_api_base.trim().is_empty() {
            config.paper_api_base = defaults.paper_api_base;
        }
        if config.purpur_api_base.trim().is_empty() {
            config.purpur_api_base = defaults.purpur_api_base;
        }
        if config.adoptium_api_base.trim().is_empty() {
            config.adoptium_api_base = defaults.adoptium_api_base;
        }
        if config.forge_maven_base.trim().is_empty() {
            config.forge_maven_base = defaults.forge_maven_base;
        }
        if config.forge_metadata_url.trim().is_empty() {
            config.forge_metadata_url = defaults.forge_metadata_url;
        }
        if config.forge_promotions_url.trim().is_empty() {
            config.forge_promotions_url = defaults.forge_promotions_url;
        }
        if config.neoforge_maven_base.trim().is_empty() {
            config.neoforge_maven_base = defaults.neoforge_maven_base;
        }
        if config.neoforge_metadata_url.trim().is_empty() {
            config.neoforge_metadata_url = defaults.neoforge_metadata_url;
        }
        if config.neoforge_legacy_metadata_url.trim().is_empty() {
            config.neoforge_legacy_metadata_url = defaults.neoforge_legacy_metadata_url;
        }
        if config.modrinth_api_base.trim().is_empty() {
            config.modrinth_api_base = defaults.modrinth_api_base;
        }
        if config.workspace_base_url.trim().is_empty() {
            config.workspace_base_url = defaults.workspace_base_url;
        }
        config.ui_theme = normalize_ui_theme(&config.ui_theme);
        config.classic_background = config.classic_background.filter(|background| {
            matches!(background.kind.as_str(), "image" | "video")
                && !background.name.trim().is_empty()
                && is_safe_media_name(&background.media)
        });
        Ok(config)
    }

    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        util::write_json_atomic(&paths.config_file(), self)
            .context("Не удалось сохранить настройки лаунчера")
    }

    /// Validate a nickname without silently changing it.
    pub fn validate_nickname(&self) -> Result<(), String> {
        validate_nickname(&self.nickname).map(|_| ())
    }

    pub fn resolved_instances_dir(&self, paths: &AppPaths) -> PathBuf {
        if self.instances_dir.as_os_str().is_empty() {
            paths.default_instances.clone()
        } else if self.instances_dir.is_absolute() {
            self.instances_dir.clone()
        } else {
            paths.root.join(&self.instances_dir)
        }
    }

    pub fn resolved_servers_dir(&self, paths: &AppPaths) -> PathBuf {
        if self.servers_dir.as_os_str().is_empty() {
            paths.root.join("servers")
        } else if self.servers_dir.is_absolute() {
            self.servers_dir.clone()
        } else {
            paths.root.join(&self.servers_dir)
        }
    }
}

/// Only the two shipped visual styles are valid. Unknown, empty or malformed
/// values fall back to `classic` so old config files keep working.
pub fn normalize_ui_theme(value: &str) -> String {
    if value.trim().eq_ignore_ascii_case("neon") {
        "neon".to_string()
    } else {
        "classic".to_string()
    }
}

/// Background media names written by the launcher are always a single plain
/// file name. Refuse separators, drive letters and alternate data streams when
/// a hand-edited config points somewhere unexpected.
fn is_safe_media_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && !name.contains(['/', '\\', ':'])
        && std::path::Path::new(name)
            .file_name()
            .and_then(|value| value.to_str())
            == Some(name)
}

/// Minecraft's offline UUID is the MD5 of `OfflinePlayer:<name>` with the
/// RFC 4122 version/variant bits set. This is a local identity only, not an
/// authentication token for Mojang or Microsoft services.
pub fn offline_uuid(name: &str) -> String {
    use md5::{Digest, Md5};
    let mut hasher = Md5::new();
    hasher.update(format!("OfflinePlayer:{name}").as_bytes());
    let mut bytes = hasher.finalize();
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let simple = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &simple[0..8],
        &simple[8..12],
        &simple[12..16],
        &simple[16..20],
        &simple[20..32]
    )
}

pub fn validate_nickname(name: &str) -> Result<&str, String> {
    let trimmed = name.trim();
    if !(3..=16).contains(&trimmed.len()) {
        return Err("Никнейм должен содержать от 3 до 16 символов".to_string());
    }
    if !trimmed
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err("Никнейм может содержать только латинские буквы, цифры и _".to_string());
    }
    Ok(trimmed)
}

pub fn ensure_directory(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .with_context(|| format!("Не удалось создать каталог {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_is_deterministic_and_rfc4122() {
        let first = offline_uuid("Notch");
        let second = offline_uuid("Notch");
        assert_eq!(first, second);
        assert_eq!(first.len(), 36);
        assert_eq!(&first[14..15], "3");
        let variant = u8::from_str_radix(&first[19..20], 16).unwrap();
        assert!(variant >= 8);
        assert_ne!(first, offline_uuid("Herobrine"));
    }

    #[test]
    fn nickname_validation() {
        assert!(validate_nickname("Player_1").is_ok());
        assert!(validate_nickname("ab").is_err());
        assert!(validate_nickname("bad name").is_err());
        assert!(validate_nickname("Игрок").is_err());
    }

    #[test]
    fn ui_theme_normalization() {
        assert_eq!(normalize_ui_theme("neon"), "neon");
        assert_eq!(normalize_ui_theme(" NEON "), "neon");
        assert_eq!(normalize_ui_theme("classic"), "classic");
        assert_eq!(normalize_ui_theme(""), "classic");
        assert_eq!(normalize_ui_theme("unknown"), "classic");
    }

    #[test]
    fn ui_theme_roundtrip_and_legacy_config() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::AppPaths::at(dir.path().to_path_buf()).unwrap();
        let mut config = AppConfig::default();
        config.ui_theme = "neon".to_string();
        config.save(&paths).unwrap();
        assert_eq!(AppConfig::load(&paths).unwrap().ui_theme, "neon");

        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        raw["ui_theme"] = serde_json::json!("neon-pink");
        std::fs::write(
            paths.config_file(),
            serde_json::to_string_pretty(&raw).unwrap(),
        )
        .unwrap();
        assert_eq!(AppConfig::load(&paths).unwrap().ui_theme, "classic");

        let mut legacy: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        legacy.as_object_mut().unwrap().remove("ui_theme");
        std::fs::write(
            paths.config_file(),
            serde_json::to_string_pretty(&legacy).unwrap(),
        )
        .unwrap();
        assert_eq!(AppConfig::load(&paths).unwrap().ui_theme, "classic");
    }

    #[test]
    fn classic_background_roundtrip_and_validation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::AppPaths::at(dir.path().to_path_buf()).unwrap();
        let mut config = AppConfig::load(&paths).unwrap();
        config.classic_background = Some(ClassicBackground {
            kind: "video".to_string(),
            name: "loop.mp4".to_string(),
            media: "media.mp4".to_string(),
            updated_ms: 42,
        });
        config.save(&paths).unwrap();
        let loaded = AppConfig::load(&paths).unwrap();
        let background = loaded.classic_background.expect("background survives");
        assert_eq!(background.kind, "video");
        assert_eq!(background.media, "media.mp4");
        assert_eq!(background.updated_ms, 42);

        // Hand-edited configs cannot point outside the launcher directory.
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        raw["classic_background"]["media"] = serde_json::json!("../escape.mp4");
        std::fs::write(
            paths.config_file(),
            serde_json::to_string_pretty(&raw).unwrap(),
        )
        .unwrap();
        assert!(AppConfig::load(&paths)
            .unwrap()
            .classic_background
            .is_none());
    }

    #[test]
    fn welcome_wizard_state_is_persisted_and_legacy_configs_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::AppPaths::at(dir.path().to_path_buf()).unwrap();

        // A freshly created config starts with the wizard pending.
        assert!(!AppConfig::load(&paths).unwrap().welcome_completed);

        let mut config = AppConfig::load(&paths).unwrap();
        config.welcome_completed = true;
        config.save(&paths).unwrap();
        assert!(AppConfig::load(&paths).unwrap().welcome_completed);

        // Configs from older builds have no field: do not replay the wizard.
        let mut raw: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        raw.as_object_mut().unwrap().remove("welcome_completed");
        std::fs::write(
            paths.config_file(),
            serde_json::to_string_pretty(&raw).unwrap(),
        )
        .unwrap();
        assert!(AppConfig::load(&paths).unwrap().welcome_completed);
    }
}
