//! Quilt Meta API integration.
//!
//! Quilt publishes the same launcher-profile shape as Fabric, so the generic
//! installer can consume the returned `VersionJson` without a separate launch
//! path. Only discovery and profile validation live here.

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::metadata::{MetadataCache, FABRIC_TTL, IMMUTABLE_TTL};
use crate::minecraft_core::types::VersionJson;

#[derive(Clone, Debug, Deserialize)]
pub struct QuiltLoaderEntry {
    pub loader: QuiltLoaderInfo,
    #[serde(default)]
    pub intermediary: Option<QuiltIntermediary>,
    #[serde(default, rename = "launcherMeta")]
    pub launcher_meta: Option<QuiltLauncherMeta>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuiltLoaderInfo {
    pub version: String,
    #[serde(default)]
    pub stable: bool,
    #[serde(default)]
    pub maven: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct QuiltIntermediary {
    pub version: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct QuiltLauncherMeta {
    #[serde(default)]
    pub min_java_version: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct QuiltResolution {
    pub loader_version: String,
    pub profile_id: String,
    pub profile: VersionJson,
}

pub async fn compatible_loaders(
    cache: &MetadataCache,
    api_base: &str,
    mc_version: &str,
) -> Result<Vec<QuiltLoaderEntry>> {
    validate_version_segment(mc_version)?;
    let url = format!(
        "{}/versions/loader/{}",
        api_base.trim_end_matches('/'),
        mc_version
    );
    let loaders: Vec<QuiltLoaderEntry> = match cache.get_json(&url, FABRIC_TTL, false).await {
        Ok(loaders) => loaders,
        Err(error) => {
            let text = format!("{error:#}");
            if text.contains("HTTP 400") || text.contains("HTTP 404") {
                log::info!("Quilt Meta не поддерживает Minecraft {mc_version} (HTTP 400/404)");
                Vec::new()
            } else {
                return Err(error).with_context(|| {
                    format!("Не удалось получить версии Quilt Loader для Minecraft {mc_version}")
                });
            }
        }
    };
    Ok(loaders)
}

pub async fn resolve(
    cache: &MetadataCache,
    api_base: &str,
    mc_version: &str,
    minecraft_java_major: u32,
) -> Result<QuiltResolution> {
    let loaders = compatible_loaders(cache, api_base, mc_version).await?;
    if loaders.is_empty() {
        bail!(
            "Quilt Loader не поддерживает Minecraft {mc_version}. Выберите Vanilla или другую версию."
        );
    }
    let selected = loaders
        .iter()
        .find(|entry| entry.loader.stable)
        .or_else(|| loaders.first())
        .cloned()
        .unwrap();
    check_java(&selected, mc_version, minecraft_java_major)?;
    let profile = fetch_profile(cache, api_base, mc_version, &selected.loader.version).await?;
    validate_profile(&profile, mc_version, &selected.loader.version)?;
    Ok(QuiltResolution {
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
) -> Result<QuiltResolution> {
    validate_version_segment(loader_version)?;
    let loaders = compatible_loaders(cache, api_base, mc_version).await?;
    let selected = loaders
        .iter()
        .find(|entry| entry.loader.version == loader_version)
        .cloned()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Quilt Loader {loader_version} не указан как совместимый с Minecraft {mc_version}"
            )
        })?;
    check_java(&selected, mc_version, minecraft_java_major)?;
    let profile = fetch_profile(cache, api_base, mc_version, loader_version).await?;
    validate_profile(&profile, mc_version, loader_version)?;
    Ok(QuiltResolution {
        loader_version: selected.loader.version,
        profile_id: profile.id.clone(),
        profile,
    })
}

fn check_java(entry: &QuiltLoaderEntry, mc_version: &str, minecraft_java_major: u32) -> Result<()> {
    if let Some(min_java) = entry
        .launcher_meta
        .as_ref()
        .and_then(|meta| meta.min_java_version)
    {
        if minecraft_java_major < min_java {
            bail!(
                "Quilt Loader {} требует Java {min_java}+, а Minecraft {mc_version} объявляет Java {minecraft_java_major}",
                entry.loader.version
            );
        }
    }
    Ok(())
}

async fn fetch_profile(
    cache: &MetadataCache,
    api_base: &str,
    mc_version: &str,
    loader_version: &str,
) -> Result<VersionJson> {
    let profile_url = format!(
        "{}/versions/loader/{}/{}/profile/json",
        api_base.trim_end_matches('/'),
        mc_version,
        loader_version
    );
    cache
        .get_json(&profile_url, IMMUTABLE_TTL, false)
        .await
        .with_context(|| {
            format!("Не удалось загрузить профиль Quilt Loader {loader_version} для Minecraft {mc_version}")
        })
}

fn validate_profile(profile: &VersionJson, mc_version: &str, loader_version: &str) -> Result<()> {
    if profile.inherits_from.as_deref() != Some(mc_version) {
        bail!(
            "Quilt вернул профиль для другой версии Minecraft (ожидалась {mc_version}, получено {:?})",
            profile.inherits_from
        );
    }
    if !profile
        .libraries
        .iter()
        .any(|library| library.name.starts_with("org.quiltmc:quilt-loader:"))
    {
        bail!("Профиль Quilt Loader {loader_version} не содержит библиотеку quilt-loader");
    }
    if profile.main_class.as_deref().unwrap_or("").is_empty() {
        bail!("Профиль Quilt Loader {loader_version} не содержит mainClass");
    }
    Ok(())
}

pub fn validate_version_segment(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 80
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        })
    {
        bail!("Некорректный идентификатор версии для Quilt API: {value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_url_injection_in_versions() {
        assert!(validate_version_segment("1.21.4").is_ok());
        assert!(validate_version_segment("0.27.1-beta.1").is_ok());
        assert!(validate_version_segment("../evil").is_err());
    }

    #[test]
    fn validates_quilt_launcher_profile() {
        let json = r#"{
          "id": "quilt-loader-0.27.1-1.20.1",
          "inheritsFrom": "1.20.1",
          "mainClass": "org.quiltmc.loader.impl.launch.knot.KnotClient",
          "libraries": [
            { "name": "org.quiltmc:quilt-loader:0.27.1" },
            { "name": "org.quiltmc:quilt-json5:1.0.3" }
          ]
        }"#;
        let profile: VersionJson = serde_json::from_str(json).unwrap();
        validate_profile(&profile, "1.20.1", "0.27.1").unwrap();
        assert!(validate_profile(&profile, "1.21.1", "0.27.1").is_err());
    }
}
