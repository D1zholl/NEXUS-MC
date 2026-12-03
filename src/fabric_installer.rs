use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::metadata::{MetadataCache, FABRIC_TTL, IMMUTABLE_TTL};
use crate::minecraft_core::types::VersionJson;

#[derive(Clone, Debug, Deserialize)]
pub struct FabricLoaderEntry {
    pub loader: FabricLoaderInfo,
    #[serde(default)]
    pub intermediary: Option<FabricIntermediary>,
    #[serde(default, rename = "launcherMeta")]
    pub launcher_meta: Option<FabricLauncherMeta>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FabricLoaderInfo {
    pub version: String,
    #[serde(default)]
    pub stable: bool,
    #[serde(default)]
    pub maven: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FabricIntermediary {
    pub version: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct FabricLauncherMeta {
    #[serde(default)]
    pub min_java_version: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct FabricResolution {
    pub loader_version: String,
    pub profile_id: String,
    pub profile: VersionJson,
}

pub async fn compatible_loaders(
    cache: &MetadataCache,
    api_base: &str,
    mc_version: &str,
) -> Result<Vec<FabricLoaderEntry>> {
    validate_version_segment(mc_version)?;
    let url = format!(
        "{}/versions/loader/{}",
        api_base.trim_end_matches('/'),
        mc_version
    );
    let loaders: Vec<FabricLoaderEntry> = match cache.get_json(&url, FABRIC_TTL, false).await {
        Ok(loaders) => loaders,
        Err(error) => {
            // Fabric Meta returns 400/404 (empty array or empty body) for game
            // versions it has never supported, such as ancient alpha/beta IDs.
            let text = format!("{error:#}");
            if text.contains("HTTP 400") || text.contains("HTTP 404") {
                log::info!("Fabric Meta не поддерживает Minecraft {mc_version} (HTTP 400/404)");
                Vec::new()
            } else {
                return Err(error).with_context(|| {
                    format!("Не удалось получить версии Fabric Loader для Minecraft {mc_version}")
                });
            }
        }
    };
    Ok(loaders)
}

/// Resolve the newest stable compatible Fabric loader and its launcher profile.
/// The loader endpoint itself is the compatibility authority: Fabric only lists
/// loaders that its metadata considers valid for the requested game version.
pub async fn resolve(
    cache: &MetadataCache,
    api_base: &str,
    mc_version: &str,
    minecraft_java_major: u32,
) -> Result<FabricResolution> {
    let loaders = compatible_loaders(cache, api_base, mc_version).await?;
    if loaders.is_empty() {
        bail!(
            "Fabric Loader не поддерживает Minecraft {mc_version}. Выберите Vanilla или другую версию."
        );
    }

    // Prefer stable builds; fall back to the newest beta loader if Fabric has
    // not marked any loader stable for a brand-new snapshot.
    let selected = loaders
        .iter()
        .find(|entry| entry.loader.stable)
        .or_else(|| loaders.first())
        .cloned()
        .unwrap();
    if let Some(min_java) = selected
        .launcher_meta
        .as_ref()
        .and_then(|meta| meta.min_java_version)
    {
        if minecraft_java_major < min_java {
            bail!(
                "Fabric Loader {} требует Java {min_java}+, а Minecraft {} объявляет Java {}",
                selected.loader.version,
                mc_version,
                minecraft_java_major
            );
        }
    }

    validate_version_segment(&selected.loader.version)?;
    let profile_url = format!(
        "{}/versions/loader/{}/{}/profile/json",
        api_base.trim_end_matches('/'),
        mc_version,
        selected.loader.version
    );
    let profile: VersionJson = cache
        .get_json(&profile_url, IMMUTABLE_TTL, false)
        .await
        .with_context(|| {
            format!(
                "Не удалось загрузить профиль Fabric Loader {} для Minecraft {}",
                selected.loader.version, mc_version
            )
        })?;

    if profile.inherits_from.as_deref() != Some(mc_version) {
        bail!(
            "Fabric вернул профиль для другой версии Minecraft (ожидалась {mc_version}, получено {:?})",
            profile.inherits_from
        );
    }
    if !profile
        .libraries
        .iter()
        .any(|library| library.name.starts_with("net.fabricmc:fabric-loader:"))
    {
        bail!("Профиль Fabric не содержит библиотеку fabric-loader");
    }
    if profile.main_class.as_deref().unwrap_or("").is_empty() {
        bail!("Профиль Fabric не содержит mainClass");
    }

    log::info!(
        "Fabric: для Minecraft {} выбрана стабильная сборка {}",
        mc_version,
        selected.loader.version
    );
    Ok(FabricResolution {
        loader_version: selected.loader.version,
        profile_id: profile.id.clone(),
        profile,
    })
}

pub async fn resolve_specific(
    cache: &MetadataCache,
    api_base: &str,
    mc_version: &str,
    loader_version: &str,
    minecraft_java_major: u32,
) -> Result<FabricResolution> {
    validate_version_segment(loader_version)?;
    let loaders = compatible_loaders(cache, api_base, mc_version).await?;
    let selected = loaders
        .iter()
        .find(|entry| entry.loader.version == loader_version)
        .cloned()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Fabric Loader {loader_version} больше не указан как совместимый с Minecraft {mc_version}"
            )
        })?;
    if let Some(min_java) = selected
        .launcher_meta
        .as_ref()
        .and_then(|meta| meta.min_java_version)
    {
        if minecraft_java_major < min_java {
            bail!(
                "Fabric Loader {loader_version} требует Java {min_java}+, а Minecraft {mc_version} объявляет Java {minecraft_java_major}"
            );
        }
    }
    let profile_url = format!(
        "{}/versions/loader/{}/{}/profile/json",
        api_base.trim_end_matches('/'),
        mc_version,
        loader_version
    );
    let profile: VersionJson = cache
        .get_json(&profile_url, IMMUTABLE_TTL, false)
        .await
        .with_context(|| format!("Не удалось загрузить профиль Fabric Loader {loader_version}"))?;
    if profile.inherits_from.as_deref() != Some(mc_version) {
        bail!("Fabric вернул профиль для другой версии Minecraft");
    }
    if !profile
        .libraries
        .iter()
        .any(|library| library.name.starts_with("net.fabricmc:fabric-loader:"))
    {
        bail!("Профиль Fabric не содержит библиотеку fabric-loader");
    }
    Ok(FabricResolution {
        loader_version: selected.loader.version,
        profile_id: profile.id.clone(),
        profile,
    })
}

pub fn validate_version_segment(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 80
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        })
    {
        bail!("Некорректный идентификатор версии для Fabric API: {value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_url_injection_in_versions() {
        assert!(validate_version_segment("1.21.4").is_ok());
        assert!(validate_version_segment("26.3-snapshot-2").is_ok());
        assert!(validate_version_segment("../evil").is_err());
        assert!(validate_version_segment("1.21/evil").is_err());
    }

    #[test]
    fn parses_fabric_loader_entries() {
        let json = r#"[{
          "loader":{"separator":".","build":1,"maven":"net.fabricmc:fabric-loader:0.16.9","version":"0.16.9","stable":true},
          "intermediary":{"maven":"net.fabricmc:intermediary:1.21.4","version":"1.21.4","stable":true},
          "launcherMeta":{"version":2,"min_java_version":8,"libraries":{"client":[],"common":[]}}
        }]"#;
        let entries: Vec<FabricLoaderEntry> = serde_json::from_str(json).unwrap();
        assert_eq!(entries[0].loader.version, "0.16.9");
        assert!(entries[0].loader.stable);
        assert_eq!(
            entries[0].launcher_meta.as_ref().unwrap().min_java_version,
            Some(8)
        );
    }
}
