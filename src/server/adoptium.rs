//! Eclipse Temurin runtime installation through the official Adoptium API.
//!
//! Mojang's Java manifest does not publish current JDKs, so server cores that
//! need Java 17/21/25 are provisioned from Adoptium. Downloads are verified
//! against the SHA-256 checksum returned by the API before extraction.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::downloader::{DownloadRequest, Downloader, ProgressCallback};
use crate::metadata::MetadataCache;
use crate::util;

const ADOPTIUM_TTL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Clone, Debug)]
pub struct JavaRuntime {
    pub path: PathBuf,
    pub major: u32,
    pub version_name: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Asset {
    binary: Binary,
    version: VersionInfo,
}

#[derive(Clone, Debug, Deserialize)]
struct Binary {
    package: Package,
}

#[derive(Clone, Debug, Deserialize)]
struct Package {
    #[serde(default)]
    checksum: Option<String>,
    link: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct VersionInfo {
    #[serde(default)]
    semver: Option<String>,
    #[serde(default)]
    openjdk_version: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct AvailableReleases {
    #[serde(default)]
    available_releases: Vec<u32>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct RuntimeMarker {
    major: u32,
    version_name: String,
    archive_sha256: String,
    java_path: String,
}

pub fn asset_url(api_base: &str, major: u32) -> String {
    format!(
        "{}/assets/latest/{major}/hotspot?architecture=x64&heap_size=normal&image_type=jre&os=windows&vendor=eclipse",
        api_base.trim_end_matches('/')
    )
}

async fn fetch_assets(cache: &MetadataCache, api_base: &str, major: u32) -> Result<Vec<Asset>> {
    cache
        .get_json(&asset_url(api_base, major), ADOPTIUM_TTL, false)
        .await
        .with_context(|| {
            format!(
                "Adoptium не предлагает JRE {major} для Windows x64. \
                 Проверьте доступность api.adoptium.net или укажите Java вручную."
            )
        })
}

/// Install (or reuse) a Temurin JRE for the requested major version.
pub async fn ensure_java(
    cache: &MetadataCache,
    downloader: &Downloader,
    runtimes_dir: &Path,
    api_base: &str,
    major: u32,
    progress: Option<ProgressCallback>,
) -> Result<JavaRuntime> {
    if major < 8 || major > 99 {
        bail!("Некорректная требуемая версия Java: {major}");
    }
    let mut major = major;
    let (major, assets) = match fetch_assets(cache, api_base, major).await {
        Ok(assets)
            if assets
                .iter()
                .any(|asset| asset.binary.package.link.ends_with(".zip")) =>
        {
            (major, assets)
        }
        first => {
            let first_error = match first {
                Ok(_) => anyhow::anyhow!("Adoptium не вернул ZIP-архив"),
                Err(error) => error,
            };
            // Older Minecraft versions (for example Java 16 in 1.17) request a
            // JDK that Adoptium no longer publishes a JRE for. The official
            // available releases endpoint tells us the smallest newer runtime.
            let available: AvailableReleases = cache
                .get_json(
                    &format!("{}/info/available_releases", api_base.trim_end_matches('/')),
                    ADOPTIUM_TTL,
                    false,
                )
                .await
                .context("Не удалось получить список доступных версий Adoptium")?;
            let mut candidates: Vec<u32> = available
                .available_releases
                .into_iter()
                .filter(|value| *value >= major)
                .collect();
            candidates.sort_unstable();
            let mut chosen = None;
            for candidate in candidates {
                match fetch_assets(cache, api_base, candidate).await {
                    Ok(assets)
                        if assets
                            .iter()
                            .any(|asset| asset.binary.package.link.ends_with(".zip")) =>
                    {
                        chosen = Some((candidate, assets));
                        break;
                    }
                    _ => continue,
                }
            }
            let (newer, assets) = chosen.ok_or_else(|| {
                anyhow::anyhow!(
                    "Adoptium не предлагает JRE {major} или новее для Windows x64: {first_error:#}"
                )
            })?;
            log::warn!("Adoptium не публикует JRE {major}; используется совместимая JRE {newer}");
            major = newer;
            (major, assets)
        }
    };
    let asset = assets
        .into_iter()
        .find(|asset| asset.binary.package.link.ends_with(".zip"))
        .ok_or_else(|| {
            anyhow::anyhow!("Adoptium не вернул ZIP-архив JRE {major} для Windows x64")
        })?;

    let version_name = asset
        .version
        .semver
        .clone()
        .or(asset.version.openjdk_version.clone())
        .unwrap_or_else(|| format!("jre-{major}"));
    let checksum = asset.binary.package.checksum.clone().unwrap_or_default();
    if checksum.len() != 64 {
        bail!("Adoptium вернул некорректную контрольную сумму для JRE {major}");
    }
    let folder = format!("temurin-{major}-{}", sanitize_component(&version_name));
    let runtime_dir = runtimes_dir.join(&folder);
    let java_path = runtime_dir.join("bin").join("java.exe");
    let marker_path = runtime_dir.join(".nexus-adoptium.json");

    if let Ok(marker) = util::read_json::<RuntimeMarker>(&marker_path) {
        if marker.major == major
            && marker.archive_sha256.eq_ignore_ascii_case(&checksum)
            && java_path.is_file()
        {
            return Ok(JavaRuntime {
                path: java_path,
                major,
                version_name: marker.version_name,
            });
        }
    }

    let file_name = asset
        .binary
        .package
        .name
        .clone()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("temurin-{major}.zip"));
    let archive = cache
        .cache_dir()
        .join("java")
        .join(sanitize_component(&file_name));
    downloader
        .download_one(
            &DownloadRequest::new(asset.binary.package.link.clone(), archive.clone())
                .with_sha256(Some(checksum.clone()))
                .with_size(asset.binary.package.size),
        )
        .await
        .with_context(|| format!("Не удалось скачать Eclipse Temurin JRE {major}"))?;
    if let Some(callback) = &progress {
        callback(crate::downloader::BatchProgress {
            label: format!("Java {major}"),
            current_file: file_name,
            completed_files: 1,
            total_files: 1,
            downloaded_bytes: asset.binary.package.size.unwrap_or(0),
            total_bytes: asset.binary.package.size.unwrap_or(0),
        });
    }

    let unpack_archive = archive.clone();
    let unpack_target = runtime_dir.clone();
    tokio::task::spawn_blocking(move || extract_zip(&unpack_archive, &unpack_target))
        .await
        .context("Задача распаковки Java завершилась ошибкой")??;

    if !java_path.is_file() {
        bail!(
            "После распаковки JRE {major} не найден {}",
            java_path.display()
        );
    }
    probe_java(&java_path, major).await?;
    util::write_json_atomic(
        &marker_path,
        &RuntimeMarker {
            major,
            version_name: version_name.clone(),
            archive_sha256: checksum,
            java_path: java_path.to_string_lossy().into_owned(),
        },
    )?;
    log::info!(
        "Установлена Eclipse Temurin Java {major} ({version_name}): {}",
        java_path.display()
    );
    Ok(JavaRuntime {
        path: java_path,
        major,
        version_name,
    })
}

async fn probe_java(java_path: &Path, major: u32) -> Result<()> {
    let mut command = tokio::process::Command::new(java_path);
    command.arg("-version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .output()
        .await
        .with_context(|| format!("Не удалось запустить {}", java_path.display()))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() {
        bail!(
            "Java {major} не запускается ({}): {}",
            output.status,
            text.lines().next().unwrap_or("")
        );
    }
    if !text.to_ascii_lowercase().contains("version") {
        bail!("Java {major} вернула неожиданный ответ на -version");
    }
    Ok(())
}

fn extract_zip(archive: &Path, target: &Path) -> Result<()> {
    std::fs::create_dir_all(target)?;
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("Повреждён архив Java {}", archive.display()))?;
    // Adoptium archives contain one top-level folder; strip it so
    // <runtime>/bin/java.exe is the stable layout.
    let mut root_folder: Option<String> = None;
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        let Some(path) = entry.enclosed_name() else {
            bail!("Небезопасный путь внутри архива Java");
        };
        let first = path
            .components()
            .next()
            .map(|component| component.as_os_str().to_string_lossy().to_string());
        if let Some(first) = first {
            if first.ends_with('/') {
                continue;
            }
            match &root_folder {
                None => root_folder = Some(first),
                Some(existing) if existing != &first => root_folder = Some(String::new()),
                _ => {}
            }
        }
        if entry.is_dir() {
            continue;
        }
    }
    let strip = root_folder.filter(|name| !name.is_empty());

    for index in 0..zip.len() {
        let mut entry = zip.by_index(index)?;
        if entry.is_dir() {
            continue;
        }
        let Some(path) = entry.enclosed_name() else {
            bail!("Небезопасный путь внутри архива Java");
        };
        let relative = match strip.as_deref() {
            Some(strip) => path.strip_prefix(strip).unwrap_or(&path).to_path_buf(),
            None => path,
        };
        let destination = util::safe_join(target, &relative.to_string_lossy().replace('\\', "/"))?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut output = std::fs::File::create(&destination)?;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let read = entry.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            output.write_all(&buffer[..read])?;
        }
    }
    Ok(())
}

/// List JREs previously installed by the launcher.
pub fn installed_runtimes(runtimes_dir: &Path) -> Vec<JavaRuntime> {
    let mut result = Vec::new();
    let Ok(entries) = std::fs::read_dir(runtimes_dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let marker_path = entry.path().join(".nexus-adoptium.json");
        let Ok(marker) = util::read_json::<RuntimeMarker>(&marker_path) else {
            continue;
        };
        let path = PathBuf::from(&marker.java_path);
        if path.is_file() {
            result.push(JavaRuntime {
                path,
                major: marker.major,
                version_name: marker.version_name,
            });
        }
    }
    result.sort_by_key(|runtime| std::cmp::Reverse(runtime.major));
    result
}

fn sanitize_component(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+') {
                character
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_official_adoptium_url() {
        let url = asset_url("https://api.adoptium.net/v3/", 21);
        assert!(url.starts_with("https://api.adoptium.net/v3/assets/latest/21/hotspot?"));
        assert!(url.contains("image_type=jre"));
        assert!(url.contains("architecture=x64"));
    }

    #[test]
    fn runtime_folder_names_are_safe() {
        assert_eq!(sanitize_component("21.0.5+11"), "21.0.5+11");
        assert_eq!(sanitize_component("../../x"), ".._.._x");
    }
}
