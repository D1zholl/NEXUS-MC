//! Server core discovery and installation for Vanilla, Paper, Purpur, Fabric,
//! Forge and NeoForge.
//!
//! Compatibility is derived from official metadata:
//! * Mojang version JSON (`javaVersion`, `downloads.server`)
//! * Paper Fill v3 and Purpur v2 build APIs
//! * Fabric Meta loader/server profile and the official Fabric Installer
//! * Forge/NeoForge Maven metadata and the installer's own `version.json`
//!   (`inheritsFrom`), never from a hardcoded version table.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::AppConfig;
use crate::downloader::{BatchProgress, DownloadRequest, Downloader};
use crate::metadata::MetadataCache;
use crate::minecraft_core::manifest::{fetch_manifest, fetch_version_json, find_version};
use crate::minecraft_core::types::VersionJson;
use crate::server::adoptium;
use crate::server::files;
use crate::server::manager::{Server, ServerCore, ServerMarker};
use crate::AppPaths;

const INSTALLER_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug, Serialize)]
pub struct CoreBuild {
    pub version: String,
    pub build: String,
    pub label: String,
    pub channel: String,
    pub recommended: bool,
    pub latest: bool,
    pub size: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CoreCatalog {
    pub core: String,
    pub mc_version: String,
    pub builds: Vec<CoreBuild>,
    pub default_version: Option<String>,
    pub java_major: Option<u32>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ServerInstallEvent {
    pub phase: String,
    pub message: String,
    pub completed: u64,
    pub total: u64,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
}

pub type InstallEventSink = Arc<dyn Fn(ServerInstallEvent) + Send + Sync>;

#[derive(Clone, Debug, Serialize)]
pub struct InstallOutcome {
    pub core_version: Option<String>,
    pub java_major: u32,
    pub java_path: String,
    pub launch_file: String,
    pub backup: Option<String>,
}

fn emit(sink: &Option<InstallEventSink>, phase: &str, message: impl Into<String>) {
    if let Some(sink) = sink {
        sink(ServerInstallEvent {
            phase: phase.to_string(),
            message: message.into(),
            completed: 0,
            total: 0,
            bytes_downloaded: 0,
            bytes_total: 0,
        });
    }
}

fn progress_sink(
    sink: &Option<InstallEventSink>,
    phase: &'static str,
) -> Option<crate::downloader::ProgressCallback> {
    let sink = sink.clone()?;
    Some(Arc::new(move |progress: BatchProgress| {
        sink(ServerInstallEvent {
            phase: phase.to_string(),
            message: format!("{} — {}", progress.label, progress.current_file),
            completed: progress.completed_files,
            total: progress.total_files,
            bytes_downloaded: progress.downloaded_bytes,
            bytes_total: progress.total_bytes,
        });
    }))
}

fn validate_mc_version(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 80
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        })
    {
        bail!("Некорректная версия Minecraft: {value}");
    }
    Ok(())
}

fn validate_build(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 120
        || value.starts_with('.')
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+')
        })
    {
        bail!("Некорректная версия ядра: {value}");
    }
    Ok(())
}

/// Java major declared by Mojang for this game version. This is the base
/// requirement; a core artifact can require a newer JRE.
pub async fn minecraft_java_major(
    cache: &MetadataCache,
    config: &AppConfig,
    mc_version: &str,
) -> Result<u32> {
    let manifest = fetch_manifest(cache, &config.version_manifest_url, false).await?;
    let summary = find_version(&manifest, mc_version)
        .ok_or_else(|| anyhow::anyhow!("Minecraft {mc_version} отсутствует в манифесте Mojang"))?;
    let json = fetch_version_json(cache, summary).await?;
    Ok(json
        .java_version
        .as_ref()
        .map(|version| version.major_version)
        .unwrap_or(8))
}

pub async fn vanilla_server_download(
    cache: &MetadataCache,
    config: &AppConfig,
    mc_version: &str,
) -> Result<crate::minecraft_core::types::DownloadInfo> {
    validate_mc_version(mc_version)?;
    let manifest = fetch_manifest(cache, &config.version_manifest_url, false).await?;
    let summary = find_version(&manifest, mc_version)
        .ok_or_else(|| anyhow::anyhow!("Minecraft {mc_version} отсутствует в манифесте Mojang"))?;
    let json = fetch_version_json(cache, summary).await?;
    json.downloads.server.ok_or_else(|| {
        anyhow::anyhow!(
            "Mojang не публикует серверный JAR для Minecraft {mc_version}. Выберите другую версию или ядро."
        )
    })
}

// ---- Paper ---------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct PaperBuild {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    downloads: HashMap<String, PaperDownload>,
}

#[derive(Clone, Debug, Deserialize)]
struct PaperDownload {
    url: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    checksums: HashMap<String, String>,
}

async fn paper_builds(
    cache: &MetadataCache,
    config: &AppConfig,
    mc_version: &str,
    force: bool,
) -> Result<Vec<PaperBuild>> {
    validate_mc_version(mc_version)?;
    let url = format!(
        "{}/projects/paper/versions/{mc_version}/builds",
        config.paper_api_base.trim_end_matches('/')
    );
    let mut builds: Vec<PaperBuild> = match cache
        .get_json(&url, crate::metadata::LOADER_INDEX_TTL, force)
        .await
    {
        Ok(builds) => builds,
        Err(error) => {
            let text = format!("{error:#}");
            if text.contains("HTTP 404") || text.contains("HTTP 400") {
                Vec::new()
            } else {
                return Err(error).context("Не удалось получить сборки Paper");
            }
        }
    };
    builds.sort_by_key(|build| std::cmp::Reverse(build.id));
    Ok(builds)
}

fn paper_server_download(build: &PaperBuild) -> Option<&PaperDownload> {
    build
        .downloads
        .get("server:default")
        .or_else(|| build.downloads.get("server"))
}

// ---- Purpur --------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct PurpurVersion {
    #[serde(default)]
    builds: PurpurBuilds,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct PurpurBuilds {
    #[serde(default)]
    latest: String,
    #[serde(default)]
    all: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
struct PurpurBuildInfo {
    #[serde(default)]
    build: String,
    #[serde(default)]
    result: String,
    #[serde(default)]
    md5: Option<String>,
}

async fn purpur_version(
    cache: &MetadataCache,
    config: &AppConfig,
    mc_version: &str,
) -> Result<PurpurVersion> {
    validate_mc_version(mc_version)?;
    let url = format!(
        "{}/purpur/{mc_version}",
        config.purpur_api_base.trim_end_matches('/')
    );
    cache
        .get_json(&url, crate::metadata::LOADER_INDEX_TTL, false)
        .await
        .with_context(|| format!("Purpur не поддерживает Minecraft {mc_version}"))
}

// ---- Fabric --------------------------------------------------------------

#[derive(Clone, Debug, Deserialize)]
struct FabricInstaller {
    url: String,
    version: String,
    #[serde(default)]
    stable: bool,
}

async fn fabric_installer(cache: &MetadataCache, config: &AppConfig) -> Result<FabricInstaller> {
    let url = format!(
        "{}/versions/installer",
        config.fabric_api_base.trim_end_matches('/')
    );
    let mut installers: Vec<FabricInstaller> = cache
        .get_json(&url, crate::metadata::FABRIC_TTL, false)
        .await
        .context("Не удалось получить официальный Fabric Installer")?;
    if installers.is_empty() {
        bail!("Fabric не опубликовал установщик");
    }
    // Stable first, newest first within each group (Fabric lists newest first).
    if let Some(index) = installers.iter().position(|installer| installer.stable) {
        Ok(installers.remove(index))
    } else {
        Ok(installers.remove(0))
    }
}

async fn fabric_server_profile(
    cache: &MetadataCache,
    config: &AppConfig,
    mc_version: &str,
    loader_version: &str,
) -> Result<VersionJson> {
    validate_mc_version(mc_version)?;
    crate::fabric_installer::validate_version_segment(loader_version)?;
    let url = format!(
        "{}/versions/loader/{mc_version}/{loader_version}/server/json",
        config.fabric_api_base.trim_end_matches('/')
    );
    let profile: VersionJson = cache
        .get_json(&url, crate::metadata::IMMUTABLE_TTL, false)
        .await
        .context("Не удалось получить серверный профиль Fabric")?;
    if profile.inherits_from.as_deref() != Some(mc_version) {
        bail!("Fabric вернул серверный профиль для другой версии Minecraft");
    }
    let main = profile.main_class.as_deref().unwrap_or("");
    if main.is_empty() || !main.to_ascii_lowercase().contains("server") {
        bail!("Fabric вернул некорректный серверный профиль (нет mainClass сервера)");
    }
    Ok(profile)
}

// ---- Public catalogue ----------------------------------------------------

pub async fn list_core_builds(
    cache: &MetadataCache,
    config: &AppConfig,
    core: ServerCore,
    mc_version: &str,
    force: bool,
) -> Result<CoreCatalog> {
    validate_mc_version(mc_version)?;
    let java_major = minecraft_java_major(cache, config, mc_version).await.ok();
    let mut note = None;
    let mut builds = Vec::new();
    let default_version: Option<String>;

    match core {
        ServerCore::Vanilla => {
            let download = vanilla_server_download(cache, config, mc_version).await?;
            builds.push(CoreBuild {
                version: mc_version.to_string(),
                build: mc_version.to_string(),
                label: format!("Vanilla {mc_version}"),
                channel: "release".to_string(),
                recommended: true,
                latest: true,
                size: download.size,
            });
            default_version = Some(mc_version.to_string());
        }
        ServerCore::Paper => {
            let all = paper_builds(cache, config, mc_version, force).await?;
            let stable: Vec<_> = all
                .into_iter()
                .filter(|build| build.channel.eq_ignore_ascii_case("STABLE"))
                .collect();
            if stable.is_empty() {
                bail!(
                    "Для Minecraft {mc_version} нет стабильных сборок Paper. Выберите другую версию или ядро."
                );
            }
            for (index, build) in stable.iter().enumerate() {
                let Some(download) = paper_server_download(build) else {
                    continue;
                };
                builds.push(CoreBuild {
                    version: build.id.to_string(),
                    build: build.id.to_string(),
                    label: format!("Paper build {}", build.id),
                    channel: build.channel.clone(),
                    recommended: index == 0,
                    latest: index == 0,
                    size: download.size,
                });
            }
            if builds.is_empty() {
                bail!("Paper не опубликовал серверный JAR для Minecraft {mc_version}");
            }
            default_version = builds.first().map(|build| build.version.clone());
        }
        ServerCore::Purpur => {
            let version = purpur_version(cache, config, mc_version).await?;
            let mut numbers = version.builds.all;
            numbers.sort_by_key(|build| std::cmp::Reverse(build.parse::<u64>().unwrap_or(0)));
            for (index, build) in numbers.iter().enumerate() {
                builds.push(CoreBuild {
                    version: build.clone(),
                    build: build.clone(),
                    label: format!("Purpur build {build}"),
                    channel: "stable".to_string(),
                    recommended: index == 0,
                    latest: index == 0,
                    size: None,
                });
            }
            if builds.is_empty() {
                bail!("Purpur не опубликовал сборок для Minecraft {mc_version}");
            }
            let fallback = builds.first().map(|build| build.version.clone());
            default_version = Some(version.builds.latest)
                .filter(|latest| !latest.is_empty())
                .or(fallback);
        }
        ServerCore::Fabric => {
            let loaders = crate::fabric_installer::compatible_loaders(
                cache,
                &config.fabric_api_base,
                mc_version,
            )
            .await?;
            if loaders.is_empty() {
                bail!("Fabric Loader не поддерживает Minecraft {mc_version}");
            }
            for entry in &loaders {
                if !entry.loader.stable {
                    continue;
                }
                builds.push(CoreBuild {
                    version: entry.loader.version.clone(),
                    build: entry.loader.version.clone(),
                    label: format!("Fabric Loader {}", entry.loader.version),
                    channel: "stable".to_string(),
                    recommended: builds.is_empty(),
                    latest: false,
                    size: None,
                });
            }
            if builds.is_empty() {
                // Brand-new snapshots may only have beta loaders. These are
                // still published by Fabric Meta for exactly this game version.
                for entry in &loaders {
                    builds.push(CoreBuild {
                        version: entry.loader.version.clone(),
                        build: entry.loader.version.clone(),
                        label: format!("Fabric Loader {} (beta)", entry.loader.version),
                        channel: "beta".to_string(),
                        recommended: builds.is_empty(),
                        latest: false,
                        size: None,
                    });
                }
                note = Some(
                    "Для этой версии игры Fabric предлагает только beta-загрузчик".to_string(),
                );
            }
            if let Some(first) = builds.first_mut() {
                first.latest = true;
            }
            default_version = builds.first().map(|build| build.version.clone());
        }
        ServerCore::Forge | ServerCore::NeoForge => {
            let loader = core
                .loader_kind()
                .ok_or_else(|| anyhow::anyhow!("Некорректное ядро"))?;
            let loader_builds =
                crate::loader_catalog::list_builds(cache, config, loader, mc_version, force)
                    .await?;
            if loader_builds.is_empty() {
                bail!(
                    "Для Minecraft {mc_version} нет опубликованных сборок {core}. Выберите другую версию игры."
                );
            }
            for build in &loader_builds {
                builds.push(CoreBuild {
                    version: build.version.clone(),
                    build: build.build.clone(),
                    label: build.label(),
                    channel: build.channel.label().to_string(),
                    recommended: build.recommended,
                    latest: build.latest,
                    size: None,
                });
            }
            default_version = builds.first().map(|build| build.version.clone());
            note = Some(
                "Совместимость выбранной сборки дополнительно проверяется по version.json официального установщика."
                    .to_string(),
            );
        }
    }

    Ok(CoreCatalog {
        core: core.key().to_string(),
        mc_version: mc_version.to_string(),
        builds,
        default_version,
        java_major,
        note,
    })
}

fn select_build<'a>(catalog: &'a CoreCatalog, pinned: Option<&str>) -> Result<&'a CoreBuild> {
    if let Some(pinned) = pinned.map(str::trim).filter(|value| !value.is_empty()) {
        validate_build(pinned)?;
        return catalog
            .builds
            .iter()
            .find(|build| build.version == pinned || build.build == pinned)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Сборка {pinned} больше не доступна для Minecraft {}",
                    catalog.mc_version
                )
            });
    }
    catalog
        .builds
        .first()
        .ok_or_else(|| anyhow::anyhow!("Нет доступных сборок {}", catalog.core))
}

// ---- Install -------------------------------------------------------------

pub async fn install_server(
    paths: &AppPaths,
    config: &AppConfig,
    cache: &MetadataCache,
    downloader: &Downloader,
    server: &Server,
    sink: Option<InstallEventSink>,
) -> Result<InstallOutcome> {
    server.config.validate()?;
    server.ensure_common_dirs()?;
    files::ensure_server_properties(&server.dir, server.config.port)?;
    if !server.eula_path().is_file() {
        let eula = "#By changing the setting below to TRUE you are indicating your agreement to our EULA (https://aka.ms/MinecraftEULA).\n\
                    #NEXUS MC never accepts the EULA automatically.\n\
                    eula=false\n";
        std::fs::write(server.eula_path(), eula)?;
    }

    let mut backup = None;
    if server.is_installed() {
        emit(
            &sink,
            "backup",
            "Резервное копирование мира перед установкой ядра",
        );
        let dir = server.dir.clone();
        let result = tokio::task::spawn_blocking(move || files::backup_world(&dir))
            .await
            .context("Задача резервного копирования завершилась ошибкой")??;
        if let Some(path) = result {
            backup = Some(path.to_string_lossy().into_owned());
            emit(
                &sink,
                "backup",
                format!("Резервная копия мира: {}", path.display()),
            );
        }
    }

    let base_java = minecraft_java_major(cache, config, &server.config.mc_version).await?;
    let catalog = list_core_builds(
        cache,
        config,
        server.config.core,
        &server.config.mc_version,
        false,
    )
    .await?;
    let build = select_build(&catalog, server.config.core_version.as_deref())?.clone();
    emit(
        &sink,
        "resolve",
        format!(
            "Выбрано ядро {} {} (Minecraft {})",
            server.config.core, build.label, server.config.mc_version
        ),
    );

    let mut required_java = base_java;
    let launch_file = match server.config.core {
        ServerCore::Vanilla => {
            let download =
                vanilla_server_download(cache, config, &server.config.mc_version).await?;
            emit(
                &sink,
                "download",
                format!("Загрузка Vanilla {}", server.config.mc_version),
            );
            downloader
                .download_all(
                    vec![
                        DownloadRequest::new(download.url.clone(), server.jar_path())
                            .with_sha1(download.sha1.clone())
                            .with_sha256(download.sha256.clone())
                            .with_size(download.size),
                    ],
                    &format!("Vanilla {}", server.config.mc_version),
                    progress_sink(&sink, "download"),
                )
                .await
                .context("Не удалось скачать серверный JAR Vanilla")?;
            if let Some(major) = crate::loader_catalog::installer_java_major(&server.jar_path()) {
                required_java = required_java.max(major);
            }
            crate::server::manager::SERVER_JAR.to_string()
        }
        ServerCore::Paper => {
            let all = paper_builds(cache, config, &server.config.mc_version, false).await?;
            let paper_build = all
                .iter()
                .find(|entry| entry.id.to_string() == build.version)
                .ok_or_else(|| anyhow::anyhow!("Сборка Paper {} исчезла из API", build.version))?;
            let download = paper_server_download(paper_build)
                .ok_or_else(|| anyhow::anyhow!("Paper не вернул серверный JAR"))?;
            emit(
                &sink,
                "download",
                format!("Загрузка Paper build {}", paper_build.id),
            );
            downloader
                .download_all(
                    vec![
                        DownloadRequest::new(download.url.clone(), server.jar_path())
                            .with_sha256(download.checksums.get("sha256").cloned())
                            .with_size(download.size),
                    ],
                    &format!("Paper build {}", paper_build.id),
                    progress_sink(&sink, "download"),
                )
                .await
                .context("Не удалось скачать серверный JAR Paper")?;
            if let Some(major) = crate::loader_catalog::installer_java_major(&server.jar_path()) {
                required_java = required_java.max(major);
            }
            crate::server::manager::SERVER_JAR.to_string()
        }
        ServerCore::Purpur => {
            let base = config.purpur_api_base.trim_end_matches('/');
            let info_url = format!(
                "{base}/purpur/{}/{}",
                server.config.mc_version, build.version
            );
            let info: PurpurBuildInfo = cache
                .get_json(&info_url, crate::metadata::IMMUTABLE_TTL, false)
                .await
                .context("Не удалось получить метаданные сборки Purpur")?;
            if !info.result.eq_ignore_ascii_case("SUCCESS") && !info.result.is_empty() {
                bail!("Сборка Purpur {} помечена как {}", info.build, info.result);
            }
            let url = format!(
                "{base}/purpur/{}/{}/download",
                server.config.mc_version, build.version
            );
            emit(
                &sink,
                "download",
                format!("Загрузка Purpur build {}", build.version),
            );
            downloader
                .download_all(
                    vec![DownloadRequest::new(url, server.jar_path()).with_md5(info.md5.clone())],
                    &format!("Purpur build {}", build.version),
                    progress_sink(&sink, "download"),
                )
                .await
                .context("Не удалось скачать серверный JAR Purpur")?;
            if let Some(major) = crate::loader_catalog::installer_java_major(&server.jar_path()) {
                required_java = required_java.max(major);
            }
            crate::server::manager::SERVER_JAR.to_string()
        }
        ServerCore::Fabric => {
            let loader_version = build.version.clone();
            let source = crate::fabric_installer::compatible_loaders(
                cache,
                &config.fabric_api_base,
                &server.config.mc_version,
            )
            .await?
            .into_iter()
            .find(|entry| entry.loader.version == loader_version)
            .ok_or_else(|| anyhow::anyhow!("Fabric Loader {loader_version} больше не совместим"))?;
            if let Some(min_java) = source
                .launcher_meta
                .as_ref()
                .and_then(|meta| meta.min_java_version)
            {
                required_java = required_java.max(min_java);
            }
            fabric_server_profile(cache, config, &server.config.mc_version, &loader_version)
                .await?;
            let installer = fabric_installer(cache, config).await?;
            let installer_path = cache
                .cache_dir()
                .join("server-installers")
                .join(format!("fabric-installer-{}.jar", installer.version));
            emit(
                &sink,
                "download",
                format!("Загрузка Fabric Installer {}", installer.version),
            );
            let checksum = maven_sha1(cache, &installer.url).await;
            downloader
                .download_all(
                    vec![
                        DownloadRequest::new(installer.url.clone(), installer_path.clone())
                            .with_sha1(checksum),
                    ],
                    &format!("Fabric Installer {}", installer.version),
                    progress_sink(&sink, "download"),
                )
                .await
                .context("Не удалось скачать Fabric Installer")?;
            if let Some(major) = crate::loader_catalog::installer_java_major(&installer_path) {
                required_java = required_java.max(major);
            }
            let java = ensure_java_for(
                cache,
                downloader,
                paths,
                config,
                server,
                required_java,
                &sink,
            )
            .await?;
            emit(
                &sink,
                "installer",
                format!("Официальный Fabric Installer, Loader {loader_version}"),
            );
            run_installer(
                &java.path,
                &installer_path,
                &[
                    "server".to_string(),
                    "-dir".to_string(),
                    server.dir.to_string_lossy().into_owned(),
                    "-mcversion".to_string(),
                    server.config.mc_version.clone(),
                    "-loader".to_string(),
                    loader_version.clone(),
                    "-downloadMinecraft".to_string(),
                ],
                &server.dir,
                &sink,
            )
            .await?;
            if !server.fabric_launch_jar().is_file() {
                bail!(
                    "Fabric Installer не создал {}",
                    server.fabric_launch_jar().display()
                );
            }
            crate::server::manager::FABRIC_LAUNCH_JAR.to_string()
        }
        ServerCore::Forge | ServerCore::NeoForge => {
            let loader = server
                .config
                .core
                .loader_kind()
                .ok_or_else(|| anyhow::anyhow!("Некорректное ядро"))?;
            let builds = crate::loader_catalog::list_builds(
                cache,
                config,
                loader,
                &server.config.mc_version,
                false,
            )
            .await?;
            let loader_build = builds
                .iter()
                .find(|entry| entry.version == build.version || entry.build == build.build)
                .ok_or_else(|| anyhow::anyhow!("Сборка {} больше не доступна", build.version))?;
            let installer_url = loader_build.installer_url(config);
            let installer_path = cache.cache_dir().join("server-installers").join(format!(
                "{}-{}-installer.jar",
                server.config.core.key(),
                loader_build.version
            ));
            emit(
                &sink,
                "download",
                format!(
                    "Загрузка официального установщика {} {}",
                    server.config.core, loader_build.build
                ),
            );
            let checksum = maven_sha1(cache, &installer_url).await;
            downloader
                .download_all(
                    vec![
                        DownloadRequest::new(installer_url.clone(), installer_path.clone())
                            .with_sha1(checksum),
                    ],
                    &format!("{} installer", server.config.core),
                    progress_sink(&sink, "download"),
                )
                .await
                .with_context(|| {
                    format!(
                        "Не удалось скачать установщик {} {}",
                        server.config.core, loader_build.version
                    )
                })?;
            verify_installer_target(
                &installer_path,
                &server.config.mc_version,
                server.config.core,
            )?;
            if let Some(major) = crate::loader_catalog::installer_java_major(&installer_path) {
                required_java = required_java.max(major);
            }
            let java = ensure_java_for(
                cache,
                downloader,
                paths,
                config,
                server,
                required_java,
                &sink,
            )
            .await?;
            emit(
                &sink,
                "installer",
                format!(
                    "Официальный установщик {} {} (--installServer)",
                    server.config.core, loader_build.build
                ),
            );
            run_installer(
                &java.path,
                &installer_path,
                &["--installServer".to_string()],
                &server.dir,
                &sink,
            )
            .await?;
            if let Some(args) = crate::server::manager::find_forge_args(&server.dir) {
                args.strip_prefix(&server.dir)
                    .unwrap_or(&args)
                    .to_string_lossy()
                    .into_owned()
            } else if let Some(jar) = crate::server::manager::find_legacy_forge_jar(&server.dir) {
                jar.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| crate::server::manager::SERVER_JAR.to_string())
            } else {
                bail!(
                    "Установщик {} завершился, но не создал run.bat/libraries и серверный JAR",
                    server.config.core
                );
            }
        }
    };

    // Confirm the main artifact is usable before publishing an install marker.
    if server.config.core == ServerCore::Vanilla
        || server.config.core == ServerCore::Paper
        || server.config.core == ServerCore::Purpur
    {
        if !server.jar_path().is_file() {
            bail!("Серверный JAR не найден после установки");
        }
    }

    let java = ensure_java_for(
        cache,
        downloader,
        paths,
        config,
        server,
        required_java,
        &sink,
    )
    .await?;
    let marker = ServerMarker {
        schema: 1,
        mc_version: server.config.mc_version.clone(),
        core: server.config.core,
        core_version: Some(build.version.clone()),
        java_path: java.path.to_string_lossy().into_owned(),
        java_major: java.major,
        launch_file: launch_file.clone(),
        installed_at: crate::util::now_rfc3339(),
    };
    server.write_marker(&marker)?;
    emit(&sink, "done", "Сервер установлен");
    Ok(InstallOutcome {
        core_version: Some(build.version),
        java_major: java.major,
        java_path: java.path.to_string_lossy().into_owned(),
        launch_file,
        backup,
    })
}

/// Maven repositories publish a `.sha1` sidecar next to every artifact. When it
/// is available, the downloader verifies the installer before it is executed.
async fn maven_sha1(cache: &MetadataCache, url: &str) -> Option<String> {
    let text = cache
        .get_text(
            &format!("{url}.sha1"),
            crate::metadata::LOADER_INDEX_TTL,
            false,
        )
        .await
        .ok()?;
    let value = text.split_whitespace().next()?.trim().to_ascii_lowercase();
    if value.len() == 40 && value.chars().all(|character| character.is_ascii_hexdigit()) {
        Some(value)
    } else {
        None
    }
}

async fn ensure_java_for(
    cache: &MetadataCache,
    downloader: &Downloader,
    paths: &AppPaths,
    config: &AppConfig,
    server: &Server,
    required_major: u32,
    sink: &Option<InstallEventSink>,
) -> Result<adoptium::JavaRuntime> {
    if let Some(path) = server
        .config
        .java_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let path = PathBuf::from(path);
        if !path.is_file() {
            bail!(
                "Указанная Java не найдена: {}. Исправьте путь в настройках сервера.",
                path.display()
            );
        }
        emit(
            sink,
            "java",
            format!("Используется Java пользователя: {}", path.display()),
        );
        return Ok(adoptium::JavaRuntime {
            path,
            major: required_major,
            version_name: format!("user-java-{required_major}"),
        });
    }
    emit(
        sink,
        "java",
        format!("Подготовка Eclipse Temurin JRE {required_major}"),
    );
    adoptium::ensure_java(
        cache,
        downloader,
        &paths.runtimes,
        &config.adoptium_api_base,
        required_major,
        progress_sink(sink, "java"),
    )
    .await
    .with_context(|| {
        format!(
            "Не удалось установить Java {required_major}. Укажите установленную Java вручную в настройках сервера."
        )
    })
}

fn verify_installer_target(installer: &Path, mc_version: &str, core: ServerCore) -> Result<()> {
    let mut archive = zip::ZipArchive::new(
        std::fs::File::open(installer)
            .with_context(|| format!("Не удалось открыть {}", installer.display()))?,
    )
    .with_context(|| format!("Установщик {} повреждён", installer.display()))?;
    let mut version_text = String::new();
    let mut has_version = true;
    match archive.by_name("version.json") {
        Ok(mut entry) => {
            entry
                .read_to_string(&mut version_text)
                .context("Не удалось прочитать version.json установщика")?;
        }
        Err(zip::result::ZipError::FileNotFound) => has_version = false,
        Err(error) => return Err(error).context("Ошибка ZIP в установщике"),
    }
    if has_version {
        let profile: VersionJson = serde_json::from_str(&version_text)
            .context("Некорректный version.json в установщике")?;
        return match profile.inherits_from.as_deref() {
            Some(version) if version == mc_version => Ok(()),
            Some(version) => {
                bail!("Установщик {core} предназначен для Minecraft {version}, а не {mc_version}")
            }
            None => bail!(
                "Установщик {core} не сообщает inheritsFrom — совместимость подтвердить невозможно"
            ),
        };
    }

    // Legacy Forge installers only carry install_profile.json. Its `minecraft`
    // field (or versionInfo/inheritsFrom) is still official metadata.
    let mut legacy_text = String::new();
    {
        let mut entry = archive.by_name("install_profile.json").with_context(|| {
            format!("В установщике {core} нет ни version.json, ни install_profile.json")
        })?;
        entry
            .read_to_string(&mut legacy_text)
            .context("Не удалось прочитать install_profile.json")?;
    }
    let value: serde_json::Value =
        serde_json::from_str(&legacy_text).context("Некорректный install_profile.json")?;
    let declared = value
        .pointer("/install/minecraft")
        .and_then(|value| value.as_str())
        .or_else(|| {
            value
                .pointer("/versionInfo/inheritsFrom")
                .and_then(|value| value.as_str())
        })
        .or_else(|| value.get("minecraft").and_then(|value| value.as_str()));
    match declared {
        Some(version) if version == mc_version => Ok(()),
        Some(version) => {
            bail!("Установщик {core} предназначен для Minecraft {version}, а не {mc_version}")
        }
        None => bail!(
            "Установщик {core} не содержит сведений о целевой версии Minecraft — установка отменена"
        ),
    }
}

async fn run_installer(
    java: &Path,
    installer: &Path,
    args: &[String],
    cwd: &Path,
    sink: &Option<InstallEventSink>,
) -> Result<()> {
    use tokio::process::Command;
    let mut command = Command::new(java);
    command
        .arg("-jar")
        .arg(installer)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.as_std_mut().creation_flags(CREATE_NO_WINDOW);
    }
    log::info!(
        "Установщик сервера: {} -jar {} {} (cwd {})",
        java.display(),
        installer.display(),
        args.join(" "),
        cwd.display()
    );
    let mut child = command
        .spawn()
        .with_context(|| format!("Не удалось запустить установщик {}", installer.display()))?;
    let stdout = child
        .stdout
        .take()
        .map(|stream| tokio::spawn(forward_installer_stream(stream, sink.clone())));
    let stderr = child
        .stderr
        .take()
        .map(|stream| tokio::spawn(forward_installer_stream(stream, sink.clone())));
    let status = match tokio::time::timeout(INSTALLER_TIMEOUT, child.wait()).await {
        Ok(result) => result.context("Ошибка ожидания установщика")?,
        Err(_) => {
            let _ = child.kill().await;
            bail!("Установщик не завершился за 60 минут");
        }
    };
    let mut tail = Vec::new();
    for task in [stdout, stderr].into_iter().flatten() {
        if let Ok(lines) = task.await {
            tail.extend(lines);
        }
    }
    if !status.success() {
        let tail = tail
            .iter()
            .rev()
            .take(12)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");
        bail!("Установщик завершился с ошибкой ({status}):\n{tail}");
    }
    Ok(())
}

async fn forward_installer_stream<R>(stream: R, sink: Option<InstallEventSink>) -> Vec<String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncBufReadExt;
    let mut reader = tokio::io::BufReader::new(stream);
    let mut lines = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let text = line.trim_end_matches(['\r', '\n']).to_string();
                if text.is_empty() {
                    continue;
                }
                emit(&sink, "installer", text.clone());
                if lines.len() == 100 {
                    lines.remove(0);
                }
                lines.push(text);
            }
        }
    }
    lines
}

/// Resolve the Java executable used to start an installed server.
pub fn launch_java(server: &Server, runtimes_dir: &Path) -> Result<(PathBuf, u32)> {
    if let Some(path) = server
        .config
        .java_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let path = PathBuf::from(path);
        if !path.is_file() {
            bail!(
                "Указанная Java не найдена: {}. Исправьте путь в настройках.",
                path.display()
            );
        }
        return Ok((path, server.config.java_major.unwrap_or(0)));
    }
    let marker = server
        .marker()
        .context("Не найден маркер установки — установите сервер")?;
    let path = PathBuf::from(&marker.java_path);
    if path.is_file() {
        return Ok((path, marker.java_major));
    }
    let runtime = adoptium::installed_runtimes(runtimes_dir)
        .into_iter()
        .find(|runtime| runtime.major == marker.java_major);
    if let Some(runtime) = runtime {
        return Ok((runtime.path, runtime.major));
    }
    bail!(
        "Java {} не найдена ({}). Переустановите сервер, чтобы загрузить JRE.",
        marker.java_major,
        marker.java_path
    )
}

/// Verify that the marker exists and its files still are on disk.
pub fn validate_install(server: &Server) -> Result<ServerMarker> {
    if !server.is_installed() {
        bail!("Сервер не установлен — нажмите «Установить»");
    }
    let marker = server.marker()?;
    if marker.core != server.config.core || marker.mc_version != server.config.mc_version {
        bail!("Ядро или версия Minecraft изменились — переустановите сервер");
    }
    if let Some(pin) = server.config.core_version.as_deref() {
        if marker.core_version.as_deref() != Some(pin) {
            bail!("Версия ядра изменилась — переустановите сервер");
        }
    }
    Ok(marker)
}

/// Choose the Java major for an existing install if the marker is missing.
pub fn marker_java_major(server: &Server) -> Option<u32> {
    server
        .marker()
        .ok()
        .map(|marker| marker.java_major)
        .or(server.config.java_major)
}

pub fn cache_dir_for_installers(cache: &MetadataCache) -> PathBuf {
    cache.cache_dir().join("server-installers")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_minecraft_versions_for_urls() {
        assert!(validate_mc_version("1.21.4").is_ok());
        assert!(validate_mc_version("26.1-snapshot-4").is_ok());
        assert!(validate_mc_version("../evil").is_err());
        assert!(validate_mc_version("1.21/evil").is_err());
    }

    #[test]
    fn core_build_selection_prefers_pinned() {
        let catalog = CoreCatalog {
            core: "paper".into(),
            mc_version: "1.21.4".into(),
            builds: vec![
                CoreBuild {
                    version: "100".into(),
                    build: "100".into(),
                    label: "Paper build 100".into(),
                    channel: "STABLE".into(),
                    recommended: true,
                    latest: true,
                    size: None,
                },
                CoreBuild {
                    version: "90".into(),
                    build: "90".into(),
                    label: "Paper build 90".into(),
                    channel: "STABLE".into(),
                    recommended: false,
                    latest: false,
                    size: None,
                },
            ],
            default_version: Some("100".into()),
            java_major: Some(21),
            note: None,
        };
        assert_eq!(select_build(&catalog, Some("90")).unwrap().version, "90");
        assert_eq!(select_build(&catalog, None).unwrap().version, "100");
        assert!(select_build(&catalog, Some("1")).is_err());
    }
}
