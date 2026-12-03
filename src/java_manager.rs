use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::downloader::{DownloadRequest, Downloader, ProgressCallback};
use crate::metadata::{MetadataCache, IMMUTABLE_TTL, RUNTIME_INDEX_TTL};
use crate::util;

#[derive(Clone, Debug)]
pub struct JavaRuntime {
    pub path: PathBuf,
    pub major: u32,
    pub component: String,
    pub version_name: String,
}

#[derive(Clone, Debug, Deserialize)]
struct RuntimeEntry {
    manifest: RuntimeManifestRef,
    version: RuntimeVersion,
}

#[derive(Clone, Debug, Deserialize)]
struct RuntimeManifestRef {
    #[serde(default)]
    sha1: Option<String>,
    url: String,
}

#[derive(Clone, Debug, Deserialize)]
struct RuntimeVersion {
    name: String,
    #[serde(default)]
    released: String,
}

#[derive(Clone, Debug, Deserialize)]
struct RuntimeManifest {
    files: HashMap<String, RuntimeFile>,
}

#[derive(Clone, Debug, Deserialize)]
struct RuntimeFile {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    downloads: Option<RuntimeDownloads>,
}

#[derive(Clone, Debug, Deserialize)]
struct RuntimeDownloads {
    #[serde(default)]
    raw: Option<RuntimeRawDownload>,
}

#[derive(Clone, Debug, Deserialize)]
struct RuntimeRawDownload {
    #[serde(default)]
    sha1: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    url: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RuntimeMarker {
    component: String,
    version_name: String,
    manifest_sha1: String,
    java_path: String,
}

#[derive(Clone, Debug)]
struct Candidate {
    component: String,
    version_name: String,
    released: String,
    manifest: RuntimeManifestRef,
}

pub async fn ensure_java(
    cache: &MetadataCache,
    downloader: &Downloader,
    runtimes_dir: &Path,
    index_url: &str,
    required_major: u32,
    requested_component: Option<&str>,
    progress: Option<ProgressCallback>,
) -> Result<JavaRuntime> {
    let index: HashMap<String, HashMap<String, Vec<RuntimeEntry>>> = cache
        .get_json(index_url, RUNTIME_INDEX_TTL, false)
        .await
        .context("Не удалось получить официальный манифест Java Runtime от Mojang")?;
    let platform_key = if cfg!(target_arch = "x86_64") {
        "windows-x64"
    } else if cfg!(target_arch = "aarch64") {
        "windows-arm64"
    } else {
        "windows-x86"
    };
    let platform = index
        .get(platform_key)
        .ok_or_else(|| anyhow::anyhow!("В манифесте Java Runtime нет платформы {platform_key}"))?;

    let mut candidates = Vec::new();
    for (component, entries) in platform {
        for entry in entries {
            if parse_java_major(&entry.version.name).is_some() {
                candidates.push(Candidate {
                    component: component.clone(),
                    version_name: entry.version.name.clone(),
                    released: entry.version.released.clone(),
                    manifest: entry.manifest.clone(),
                });
            }
        }
    }
    if candidates.is_empty() {
        bail!("Mojang не предлагает Java Runtime для Windows x64");
    }

    let exact: Vec<_> = candidates
        .iter()
        .filter(|candidate| {
            parse_java_major(&candidate.version_name) == Some(required_major)
                && requested_component
                    .map(|component| candidate.component == component)
                    .unwrap_or(false)
        })
        .cloned()
        .collect();
    let selected = if let Some(candidate) = exact
        .into_iter()
        .max_by(|left, right| left.released.cmp(&right.released))
    {
        candidate
    } else {
        let matching: Vec<_> = candidates
            .iter()
            .filter(|candidate| parse_java_major(&candidate.version_name) == Some(required_major))
            .cloned()
            .collect();
        if matching.is_empty() {
            let available = candidates
                .iter()
                .map(|candidate| {
                    format!(
                        "Java {} ({})",
                        parse_java_major(&candidate.version_name).unwrap_or(0),
                        candidate.component
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "Для Minecraft требуется Java {required_major}, но в официальном манифесте Mojang нет подходящего runtime. Доступно: {available}"
            );
        }
        matching
            .into_iter()
            .max_by(|left, right| left.released.cmp(&right.released))
            .unwrap()
    };

    let manifest_sha1 = selected.manifest.sha1.clone().unwrap_or_default();
    let directory_name = format!(
        "{}-{}",
        sanitize_runtime_dir(&selected.component),
        sanitize_runtime_dir(&selected.version_name)
    );
    let runtime_dir = runtimes_dir.join(&directory_name);
    let java_path = runtime_dir.join("bin").join("java.exe");
    let marker_path = runtime_dir.join(".nexus-runtime.json");

    // Several instances may be installed at the same time. They share the
    // runtime cache, so only one task may unpack a given runtime directory at
    // once; the next task then reuses the published marker.
    let runtime_lock = runtime_lock(&runtime_dir);
    let _runtime_guard = runtime_lock.lock().await;

    if let Ok(marker) = util::read_json::<RuntimeMarker>(&marker_path) {
        if marker.manifest_sha1 == manifest_sha1
            && marker.component == selected.component
            && marker.version_name == selected.version_name
            && java_path.is_file()
        {
            log::info!(
                "Используется установленная Java {}: {}",
                marker.version_name,
                java_path.display()
            );
            return Ok(JavaRuntime {
                path: java_path,
                major: required_major,
                component: selected.component,
                version_name: selected.version_name,
            });
        }
    }

    log::info!(
        "Установка Mojang Java {} ({}, {}) в {}",
        required_major,
        selected.component,
        selected.version_name,
        runtime_dir.display()
    );
    tokio::fs::create_dir_all(&runtime_dir)
        .await
        .with_context(|| format!("Не удалось создать {}", runtime_dir.display()))?;

    let manifest: RuntimeManifest = cache
        .get_json_verified(&selected.manifest.url, IMMUTABLE_TTL, &manifest_sha1)
        .await
        .context("Не удалось загрузить манифест Java Runtime")?;

    let mut downloads = Vec::new();
    for (relative, file) in &manifest.files {
        let destination = util::safe_join(&runtime_dir, relative)?;
        match file.kind.as_str() {
            "directory" => {
                tokio::fs::create_dir_all(&destination)
                    .await
                    .with_context(|| {
                        format!("Не удалось создать каталог Java {}", destination.display())
                    })?;
            }
            "file" => {
                if let Some(raw) = file
                    .downloads
                    .as_ref()
                    .and_then(|downloads| downloads.raw.as_ref())
                {
                    if let Some(parent) = destination.parent() {
                        tokio::fs::create_dir_all(parent).await.ok();
                    }
                    downloads.push(
                        DownloadRequest::new(raw.url.clone(), destination)
                            .with_sha1(raw.sha1.clone())
                            .with_size(raw.size),
                    );
                } else {
                    log::warn!("В runtime-манифесте нет файла для {relative}");
                }
            }
            other => log::debug!("Пропущен тип записи Java runtime: {other} ({relative})"),
        }
    }

    if !downloads
        .iter()
        .any(|request| request.destination == java_path)
    {
        bail!("В официальном Java Runtime отсутствует bin/java.exe");
    }

    downloader
        .download_all(downloads, &format!("Java {required_major}"), progress)
        .await
        .with_context(|| format!("Не удалось установить Java {required_major}"))?;

    if !java_path.is_file() {
        bail!("После установки Java не найден {}", java_path.display());
    }

    // Validate the runtime is actually executable before publishing a marker.
    let mut java_probe = tokio::process::Command::new(&java_path);
    java_probe.arg("-version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        java_probe.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }
    match java_probe.output().await {
        Ok(output) if output.status.success() => {
            let version_output = String::from_utf8_lossy(&output.stderr);
            log::info!(
                "Java {} запущена успешно: {}",
                required_major,
                version_output.lines().next().unwrap_or("")
            );
        }
        Ok(output) => {
            bail!(
                "Загруженная Java не запускается (код {}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Err(error) => {
            bail!("Не удалось проверить Java {}: {error}", java_path.display());
        }
    }

    let marker = RuntimeMarker {
        component: selected.component.clone(),
        version_name: selected.version_name.clone(),
        manifest_sha1,
        java_path: java_path.to_string_lossy().into_owned(),
    };
    util::write_json_atomic(&marker_path, &marker)?;
    log::info!(
        "Java {} установлена: {}",
        required_major,
        java_path.display()
    );

    Ok(JavaRuntime {
        path: java_path,
        major: required_major,
        component: selected.component,
        version_name: selected.version_name,
    })
}

fn parse_java_major(version: &str) -> Option<u32> {
    let digits: String = version
        .chars()
        .take_while(|character| character.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

static RUNTIME_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn runtime_lock(path: &Path) -> Arc<tokio::sync::Mutex<()>> {
    let locks = RUNTIME_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = locks.lock().unwrap_or_else(|error| error.into_inner());
    locks
        .entry(path.to_path_buf())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Public helper used by the UI to label runtimes found in the shared cache.
pub fn runtime_major(version_name: &str) -> Option<u32> {
    parse_java_major(version_name)
}

fn sanitize_runtime_dir(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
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
    fn java_major_parsing() {
        assert_eq!(parse_java_major("8u51-cacert462b08"), Some(8));
        assert_eq!(parse_java_major("17.0.15"), Some(17));
        assert_eq!(parse_java_major("25.0.1"), Some(25));
        assert_eq!(parse_java_major("1.8.0_51"), Some(1));
        assert_eq!(parse_java_major("unknown"), None);
    }

    #[test]
    fn runtime_dirs_are_safe() {
        assert_eq!(
            sanitize_runtime_dir("java-runtime-epsilon"),
            "java-runtime-epsilon"
        );
        assert_eq!(sanitize_runtime_dir("../../x"), ".._.._x");
    }
}
