use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use zip::ZipArchive;

use crate::config::AppConfig;
use crate::downloader::{BatchProgress, DownloadRequest, Downloader, ProgressCallback};
use crate::instance_manager::{InstallMarker, Instance, LoaderKind};
use crate::java_manager;
use crate::metadata::MetadataCache;
use crate::minecraft_core::manifest::{fetch_manifest, fetch_version_json, find_version};
use crate::minecraft_core::resolver::resolve_inheritance;
use crate::minecraft_core::rules::rules_allow;
use crate::minecraft_core::types::{AssetIndexFile, DownloadInfo, Library, VersionJson};
use crate::util;
use crate::AppPaths;

pub type InstallEventSink = Arc<dyn Fn(InstallEvent) + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct InstallEvent {
    pub phase: String,
    pub message: String,
    pub completed: u64,
    pub total: u64,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
}

#[derive(Clone, Debug)]
pub struct InstallOutcome {
    pub marker: InstallMarker,
    pub loader_version: Option<String>,
    pub mc_version: String,
    pub profile_id: String,
    pub java_major: u32,
    pub java_component: Option<String>,
}

/// Installation constraints used by NEXUS Workspace. A published manifest is
/// authoritative: Java and loader versions must be installed exactly as
/// declared or the operation fails instead of silently substituting newer ones.
#[derive(Clone, Debug, Default)]
pub struct InstallOptions {
    pub java_major: Option<u32>,
    pub java_min: Option<u32>,
    pub strict_loader: bool,
}

impl InstallOptions {
    pub fn exact(java_major: u32, java_min: u32) -> Self {
        Self {
            java_major: Some(java_major),
            java_min: Some(java_min),
            strict_loader: true,
        }
    }
}

/// Perform the complete install cycle for one isolated instance.
///
/// The caller is responsible for persisting the returned status fields into
/// `instance.json`; the filesystem marker itself is written only after every
/// required file passed validation.
pub async fn install_instance(
    paths: &AppPaths,
    config: &AppConfig,
    cache: &MetadataCache,
    downloader: &Downloader,
    instance: &Instance,
    sink: Option<InstallEventSink>,
) -> Result<InstallOutcome> {
    install_instance_with_options(
        paths,
        config,
        cache,
        downloader,
        instance,
        sink,
        &InstallOptions::default(),
    )
    .await
}

pub async fn install_instance_with_options(
    paths: &AppPaths,
    config: &AppConfig,
    cache: &MetadataCache,
    downloader: &Downloader,
    instance: &Instance,
    sink: Option<InstallEventSink>,
    options: &InstallOptions,
) -> Result<InstallOutcome> {
    instance.ensure_dirs()?;
    log::info!(
        "Начата установка инстанса «{}»: Minecraft {}, {}",
        instance.config.name,
        instance.config.mc_version,
        instance.config.loader
    );
    emit(
        &sink,
        "metadata",
        "Получение официального манифеста Minecraft",
        0,
        1,
        0,
        0,
    );

    let mut manifest = fetch_manifest(cache, &config.version_manifest_url, false)
        .await
        .context("Не удалось загрузить список версий Minecraft")?;
    if find_version(&manifest, &instance.config.mc_version).is_none() {
        manifest = fetch_manifest(cache, &config.version_manifest_url, true)
            .await
            .context("Не удалось обновить список версий Minecraft")?;
    }
    let summary = find_version(&manifest, &instance.config.mc_version)
        .cloned()
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Версия Minecraft {} отсутствует в официальном манифесте",
                instance.config.mc_version
            )
        })?;
    let base_version = fetch_version_json(cache, &summary)
        .await
        .context("Не удалось загрузить метаданные выбранной версии Minecraft")?;
    emit(
        &sink,
        "metadata",
        &format!("Метаданные Minecraft {} получены", summary.id),
        1,
        1,
        0,
        0,
    );

    let base_java_major = base_version
        .java_version
        .as_ref()
        .map(|java| java.major_version)
        .unwrap_or(8);
    let base_java_component = base_version
        .java_version
        .as_ref()
        .map(|java| java.component.clone());
    let mut loader_version = None;
    let mut post_install = None;
    let mut loader_java_floor = 0_u32;
    let root_version = match instance.config.loader {
        LoaderKind::Vanilla => base_version,
        LoaderKind::Fabric => {
            emit(
                &sink,
                "fabric",
                &format!(
                    "Подбор совместимого Fabric Loader для Minecraft {}",
                    summary.id
                ),
                0,
                1,
                0,
                0,
            );
            let resolution = if let Some(pinned) = instance.config.loader_version.as_deref() {
                match crate::fabric_installer::resolve_specific(
                    cache,
                    &config.fabric_api_base,
                    &summary.id,
                    pinned,
                    base_java_major,
                )
                .await
                {
                    Ok(resolution) => resolution,
                    Err(error) if options.strict_loader => {
                        return Err(error).with_context(|| {
                            format!("Точная версия Fabric Loader {pinned} недоступна")
                        });
                    }
                    Err(error) => {
                        log::warn!(
                            "Закреплённый Fabric Loader {pinned} недоступен ({error:#}); выбирается актуальный"
                        );
                        crate::fabric_installer::resolve(
                            cache,
                            &config.fabric_api_base,
                            &summary.id,
                            base_java_major,
                        )
                        .await?
                    }
                }
            } else {
                crate::fabric_installer::resolve(
                    cache,
                    &config.fabric_api_base,
                    &summary.id,
                    base_java_major,
                )
                .await?
            };
            loader_version = Some(resolution.loader_version.clone());
            emit(
                &sink,
                "fabric",
                &format!("Выбран Fabric Loader {}", resolution.loader_version),
                1,
                1,
                0,
                0,
            );
            resolution.profile
        }
        LoaderKind::Quilt => {
            emit(
                &sink,
                "quilt",
                &format!(
                    "Подбор совместимого Quilt Loader для Minecraft {}",
                    summary.id
                ),
                0,
                1,
                0,
                0,
            );
            let resolution = if let Some(pinned) = instance.config.loader_version.as_deref() {
                match crate::quilt_installer::resolve_specific(
                    cache,
                    &config.quilt_api_base,
                    &summary.id,
                    pinned,
                    base_java_major,
                )
                .await
                {
                    Ok(resolution) => resolution,
                    Err(error) if options.strict_loader => {
                        return Err(error).with_context(|| {
                            format!("Точная версия Quilt Loader {pinned} недоступна")
                        });
                    }
                    Err(error) => {
                        log::warn!(
                            "Закреплённый Quilt Loader {pinned} недоступен ({error:#}); выбирается актуальный"
                        );
                        crate::quilt_installer::resolve(
                            cache,
                            &config.quilt_api_base,
                            &summary.id,
                            base_java_major,
                        )
                        .await?
                    }
                }
            } else {
                crate::quilt_installer::resolve(
                    cache,
                    &config.quilt_api_base,
                    &summary.id,
                    base_java_major,
                )
                .await?
            };
            loader_version = Some(resolution.loader_version.clone());
            emit(
                &sink,
                "quilt",
                &format!("Выбран Quilt Loader {}", resolution.loader_version),
                1,
                1,
                0,
                0,
            );
            resolution.profile
        }
        loader @ (LoaderKind::Forge | LoaderKind::NeoForge) => {
            emit(
                &sink,
                "loader",
                &format!("Подбор сборки {loader} для Minecraft {}", summary.id),
                0,
                0,
                0,
                0,
            );
            let notice: Option<crate::loader_catalog::LoaderNotice> = sink.as_ref().map(|sink| {
                let sink = Arc::clone(sink);
                let callback: crate::loader_catalog::LoaderNotice =
                    Arc::new(move |message: &str| {
                        sink(InstallEvent {
                            phase: "loader".to_string(),
                            message: message.to_string(),
                            completed: 0,
                            total: 0,
                            bytes_downloaded: 0,
                            bytes_total: 0,
                        });
                    });
                callback
            });
            let preparation =
                crate::loader_catalog::prepare(crate::loader_catalog::PrepareRequest {
                    cache,
                    config,
                    downloader,
                    instance,
                    runtimes_dir: &paths.runtimes,
                    mc_version: &summary.id,
                    base_java_major,
                    base_java_component: base_java_component.as_deref(),
                    pinned: instance.config.loader_version.as_deref(),
                    strict_pinned: options.strict_loader,
                    notice,
                })
                .await?;
            loader_version = Some(preparation.loader_version.clone());
            loader_java_floor = preparation.installer_java.unwrap_or(0);
            post_install = preparation.post_install;
            emit(
                &sink,
                "loader",
                &format!("Выбрана {loader} {}", preparation.display_version),
                1,
                1,
                0,
                0,
            );
            preparation.profile
        }
    };

    emit(
        &sink,
        "metadata",
        "Объединение цепочки версий и загрузчика",
        0,
        1,
        0,
        0,
    );
    let resolved = resolve_inheritance(cache, &manifest, root_version).await?;
    let profile_id = resolved.id.clone();
    validate_component(&profile_id, "идентификатор профиля")?;
    let required_java = resolved
        .java_version
        .as_ref()
        .map(|java| java.major_version)
        .unwrap_or(8)
        .max(loader_java_floor);
    let java_major = match options.java_major {
        Some(requested) => {
            if !(8..=30).contains(&requested) {
                bail!("Манифест требует неподдерживаемую Java {requested} (допустимо 8–30)");
            }
            if let Some(minimum) = options.java_min {
                if requested < minimum {
                    bail!(
                        "Манифест требует Java {requested}, но указывает минимальную Java {minimum}"
                    );
                }
            }
            if requested < required_java {
                bail!(
                    "Манифест требует Java {requested}, но Minecraft/загрузчик требуют Java {required_java}. Точная конфигурация недоступна."
                );
            }
            requested
        }
        None => required_java,
    };
    let java_component = resolved
        .java_version
        .as_ref()
        .map(|java| java.component.clone());
    emit(
        &sink,
        "metadata",
        &format!("Профиль {} готов (Java {})", profile_id, java_major),
        1,
        1,
        0,
        0,
    );

    emit(
        &sink,
        "java",
        &format!("Проверка Java {java_major}"),
        0,
        0,
        0,
        0,
    );
    let java = java_manager::ensure_java(
        cache,
        downloader,
        &paths.runtimes,
        &config.java_manifest_url,
        java_major,
        java_component.as_deref(),
        download_callback("java", &sink),
    )
    .await?;
    emit(
        &sink,
        "java",
        &format!("Java {} готова: {}", java.major, java.path.display()),
        1,
        1,
        0,
        0,
    );

    let versions_dir = instance.versions_dir().join(&profile_id);
    tokio::fs::create_dir_all(&versions_dir).await?;
    let version_json_path = versions_dir.join(format!("{profile_id}.json"));
    util::write_json_atomic(&version_json_path, &resolved)
        .context("Не удалось сохранить объединённые метаданные версии")?;

    let client = resolved
        .downloads
        .client
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("В метаданных версии нет клиента Minecraft"))?;
    if client.url.trim().is_empty() {
        bail!("В метаданных клиента Minecraft отсутствует URL");
    }
    let client_path = versions_dir.join(format!("{profile_id}.jar"));
    emit(
        &sink,
        "client",
        "Загрузка клиента Minecraft",
        0,
        1,
        0,
        client.size.unwrap_or(0),
    );
    downloader
        .download_all(
            vec![
                DownloadRequest::new(client.url.clone(), client_path.clone())
                    .with_sha1(client.sha1.clone())
                    .with_sha256(client.sha256.clone())
                    .with_size(client.size),
            ],
            "Клиент Minecraft",
            download_callback("client", &sink),
        )
        .await?;
    emit(
        &sink,
        "client",
        "Клиент Minecraft установлен",
        1,
        1,
        client.size.unwrap_or(0),
        client.size.unwrap_or(0),
    );

    if let Some(post_install) = post_install {
        match post_install {
            crate::loader_catalog::PostInstallAction::MergeClientJar { archive } => {
                emit(
                    &sink,
                    "loader",
                    "Применение патча Forge к клиенту",
                    0,
                    0,
                    0,
                    0,
                );
                let output = client_path.clone();
                let vanilla = client_path.clone();
                tokio::task::spawn_blocking(move || {
                    crate::loader_catalog::merge_jar_mod(&vanilla, &archive, &output)
                })
                .await
                .context("Ошибка задачи применения патча Forge")??;
                emit(&sink, "loader", "Патч Forge применён", 1, 1, 0, 0);
            }
        }
    }

    emit(&sink, "libraries", "Подготовка библиотек", 0, 0, 0, 0);
    let library_plan = build_library_plan(instance, &resolved)?;
    downloader
        .download_all(
            library_plan.downloads,
            "Библиотеки Minecraft",
            download_callback("libraries", &sink),
        )
        .await?;
    emit(
        &sink,
        "libraries",
        "Распаковка нативных библиотек",
        0,
        0,
        0,
        0,
    );
    let natives_dir = instance.natives_dir();
    let native_jars = library_plan.native_jars;
    let natives_for_task = natives_dir.clone();
    tokio::task::spawn_blocking(move || extract_natives(native_jars, &natives_for_task))
        .await
        .context("Ошибка задачи распаковки natives")??;
    // LWJGL/JNA/Netty extract into subdirectories on current versions.
    for subdirectory in ["java", "jna", "lwjgl", "netty"] {
        tokio::fs::create_dir_all(natives_dir.join(subdirectory)).await?;
    }
    emit(&sink, "libraries", "Библиотеки готовы", 1, 1, 0, 0);

    let mut classpath = library_plan.classpath;
    classpath.push(client_path);
    dedupe_classpath(&mut classpath)?;

    let log_config = download_logging_config(downloader, instance, &resolved, &sink).await?;

    emit(&sink, "assets", "Загрузка индекса ресурсов", 0, 1, 0, 0);
    let asset_index = resolved
        .asset_index
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("В метаданных версии нет assetIndex"))?;
    if asset_index.url.trim().is_empty() {
        bail!("В метаданных assetIndex отсутствует URL");
    }
    let asset_index_id = if asset_index.id.is_empty() {
        resolved
            .assets
            .clone()
            .unwrap_or_else(|| "legacy".to_string())
    } else {
        asset_index.id.clone()
    };
    validate_component(&asset_index_id, "идентификатор assetIndex")?;
    let indexes_dir = instance.assets_dir().join("indexes");
    tokio::fs::create_dir_all(&indexes_dir).await?;
    let index_path = indexes_dir.join(format!("{asset_index_id}.json"));
    downloader
        .download_all(
            vec![
                DownloadRequest::new(asset_index.url.clone(), index_path.clone())
                    .with_sha1(asset_index.sha1.clone())
                    .with_size(asset_index.size),
            ],
            "Индекс ресурсов",
            download_callback("assets", &sink),
        )
        .await?;
    let assets: AssetIndexFile =
        util::read_json(&index_path).context("Не удалось прочитать индекс ресурсов")?;
    emit(
        &sink,
        "assets",
        &format!("Скачивание {} объектов ресурсов", assets.objects.len()),
        0,
        assets.objects.len() as u64,
        0,
        0,
    );
    let objects_dir = instance.assets_dir().join("objects");
    let mut asset_downloads = Vec::with_capacity(assets.objects.len());
    for object in assets.objects.values() {
        if !is_valid_sha1(&object.hash) {
            bail!("Некорректный SHA-1 объекта ресурсов: {}", object.hash);
        }
        let prefix = &object.hash[..2];
        let destination = objects_dir.join(prefix).join(&object.hash);
        let url = format!(
            "https://resources.download.minecraft.net/{prefix}/{}",
            object.hash
        );
        asset_downloads.push(
            DownloadRequest::new(url, destination)
                .with_sha1(Some(object.hash.clone()))
                .with_size(Some(object.size)),
        );
    }
    downloader
        .download_all(
            asset_downloads,
            "Ресурсы Minecraft",
            download_callback("assets", &sink),
        )
        .await?;

    let mut legacy_assets_dir = None;
    if assets.virtual_assets || assets.map_to_resources {
        emit(
            &sink,
            "assets",
            "Подготовка ресурсов для старой версии игры",
            0,
            0,
            0,
            0,
        );
        let objects = objects_dir.clone();
        let game_dir = instance.game_dir();
        let assets_dir = instance.assets_dir();
        let index_id = asset_index_id.clone();
        let is_virtual = assets.virtual_assets;
        let map_to_resources = assets.map_to_resources;
        let objects_map = assets.objects.clone();
        let virtual_dir = assets_dir.join("virtual").join(&index_id);
        let virtual_dir_for_task = virtual_dir.clone();
        tokio::task::spawn_blocking(move || {
            prepare_legacy_assets(
                &objects_map,
                &objects,
                &virtual_dir_for_task,
                &game_dir,
                is_virtual,
                map_to_resources,
            )
        })
        .await
        .context("Ошибка подготовки legacy-ресурсов")??;
        if assets.virtual_assets {
            legacy_assets_dir = Some(virtual_dir.to_string_lossy().into_owned());
        }
    }
    emit(&sink, "assets", "Ресурсы готовы", 1, 1, 0, 0);

    let marker = InstallMarker {
        schema: 1,
        mc_version: instance.config.mc_version.clone(),
        profile_id: profile_id.clone(),
        loader: instance.config.loader,
        loader_version: loader_version.clone(),
        java_path: java.path.to_string_lossy().into_owned(),
        java_major: java.major,
        classpath: classpath
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect(),
        main_class: resolved.main_class.clone().unwrap_or_default(),
        assets_root: instance.assets_dir().to_string_lossy().into_owned(),
        asset_index: asset_index_id,
        legacy_assets_dir,
        natives_dir: natives_dir.to_string_lossy().into_owned(),
        log_config: log_config.map(|path| path.to_string_lossy().into_owned()),
        installed_at: util::now_rfc3339(),
    };
    instance.write_marker(&marker)?;
    emit(&sink, "done", "Установка завершена", 1, 1, 0, 0);
    log::info!(
        "Инстанс «{}» успешно установлен (профиль {profile_id})",
        instance.config.name
    );

    Ok(InstallOutcome {
        marker,
        loader_version,
        mc_version: instance.config.mc_version.clone(),
        profile_id,
        java_major: java.major,
        java_component,
    })
}

fn emit(
    sink: &Option<InstallEventSink>,
    phase: &str,
    message: &str,
    completed: u64,
    total: u64,
    bytes_downloaded: u64,
    bytes_total: u64,
) {
    if let Some(sink) = sink {
        sink(InstallEvent {
            phase: phase.to_string(),
            message: message.to_string(),
            completed,
            total,
            bytes_downloaded,
            bytes_total,
        });
    }
}

fn download_callback(phase: &str, sink: &Option<InstallEventSink>) -> Option<ProgressCallback> {
    let sink = sink.clone()?;
    let phase = phase.to_string();
    Some(Arc::new(move |progress: BatchProgress| {
        let current = if progress.current_file.is_empty() {
            progress.label.clone()
        } else {
            format!("{} · {}", progress.label, progress.current_file)
        };
        sink(InstallEvent {
            phase: phase.clone(),
            message: current,
            completed: progress.completed_files,
            total: progress.total_files,
            bytes_downloaded: progress.downloaded_bytes,
            bytes_total: progress.total_bytes,
        });
    }))
}

struct LibraryPlan {
    downloads: Vec<DownloadRequest>,
    classpath: Vec<PathBuf>,
    native_jars: Vec<NativeJar>,
}

struct NativeJar {
    path: PathBuf,
    excludes: Vec<String>,
}

fn build_library_plan(instance: &Instance, version: &VersionJson) -> Result<LibraryPlan> {
    let features = HashMap::new();
    let libraries_root = instance.libraries_dir();
    let mut downloads = Vec::new();
    let mut classpath = Vec::new();
    let mut classpath_seen = HashSet::new();
    let mut native_jars = Vec::new();
    let mut download_seen = HashSet::new();

    for library in &version.libraries {
        if !rules_allow(&library.rules, &features) {
            continue;
        }
        if classifier_targets_other_arch(&library.name) {
            log::debug!(
                "Пропущена библиотека для другой архитектуры: {}",
                library.name
            );
            continue;
        }
        let (artifact, artifact_path) = resolve_library_artifact(library, None)?;
        if let Some(artifact) = artifact {
            let destination = util::safe_join(&libraries_root, &artifact_path)?;
            let destination_key = destination.to_string_lossy().to_lowercase();
            if classpath_seen.insert(destination_key.clone()) {
                classpath.push(destination.clone());
            }
            if download_seen.insert(destination_key) {
                let mut artifact = artifact;
                artifact.destination = destination;
                downloads.push(artifact);
            }
        }

        if let Some(natives) = &library.natives {
            let classifier = natives
                .get("windows")
                .or_else(|| natives.get("windows-64"))
                .cloned()
                .map(|value| value.replace("${arch}", "64"));
            if let Some(classifier) = classifier {
                if !classifier.is_empty() {
                    let (native_artifact, native_path) =
                        resolve_library_artifact(library, Some(&classifier))?;
                    if let Some(artifact) = native_artifact {
                        let destination = util::safe_join(&libraries_root, &native_path)?;
                        let key = destination.to_string_lossy().to_lowercase();
                        if download_seen.insert(key) {
                            let mut artifact = artifact;
                            artifact.destination = destination.clone();
                            downloads.push(artifact);
                        }
                        native_jars.push(NativeJar {
                            path: destination,
                            excludes: library
                                .extract
                                .as_ref()
                                .map(|extract| extract.exclude.clone())
                                .unwrap_or_default(),
                        });
                    }
                }
            }
        }
    }
    Ok(LibraryPlan {
        downloads,
        classpath,
        native_jars,
    })
}

/// Current Mojang metadata lists e.g. both `natives-windows` and
/// `natives-windows-arm64` with the same Windows rule. The official x64 game
/// needs the x64 artifact only. Keep this filter deliberately narrow: it only
/// skips classifiers that name a different CPU architecture.
fn classifier_targets_other_arch(name: &str) -> bool {
    let parts: Vec<&str> = name.split(':').collect();
    let Some(classifier) = parts.get(3).copied() else {
        return false;
    };
    let arch = crate::minecraft_core::rules::platform_arch();
    let classifier = classifier.to_ascii_lowercase();
    if classifier.contains("arm64") && arch != "arm64" {
        return true;
    }
    if classifier.ends_with("-x86") && arch != "x86" {
        return true;
    }
    false
}

fn resolve_library_artifact(
    library: &Library,
    classifier: Option<&str>,
) -> Result<(Option<DownloadRequest>, String)> {
    let info: Option<DownloadInfo> = match classifier {
        Some(classifier) => library
            .downloads
            .classifiers
            .get(classifier)
            .cloned()
            .or_else(|| {
                if classifier.contains("64") {
                    library
                        .downloads
                        .classifiers
                        .get(&classifier.replace("-64", ""))
                        .cloned()
                } else {
                    None
                }
            }),
        None => library.downloads.artifact.clone(),
    };

    // Native-only entries such as old LWJGL have classifiers but no artifact.
    // Their coordinates are not published as plain .jar files, so deriving a
    // Maven URL would produce a guaranteed 404. Fabric profiles, by contrast,
    // omit downloads entirely and do have derivable artifacts.
    let native_only = classifier.is_none()
        && info.is_none()
        && (library.natives.is_some() || !library.downloads.classifiers.is_empty());
    if native_only {
        return Ok((None, String::new()));
    }

    let derived = derive_maven_path(&library.name, classifier)?;
    let relative = info
        .as_ref()
        .and_then(|info| info.path.clone())
        .or(derived.clone());
    let Some(relative) = relative else {
        return Ok((None, String::new()));
    };

    let mut info = info;
    if info.is_none() {
        let top_level_integrity = classifier.is_none();
        let legacy_checksum = top_level_integrity
            .then(|| {
                library
                    .checksums
                    .iter()
                    .find(|value| value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()))
                    .cloned()
            })
            .flatten();
        info = Some(DownloadInfo {
            id: None,
            path: None,
            sha1: top_level_integrity
                .then(|| library.sha1.clone())
                .flatten()
                .or(legacy_checksum),
            sha256: top_level_integrity
                .then(|| library.sha256.clone())
                .flatten(),
            size: top_level_integrity.then_some(library.size).flatten(),
            url: String::new(),
        });
    }
    let info = info.unwrap();
    let url = if !info.url.trim().is_empty() {
        info.url.clone()
    } else {
        let base = library
            .url
            .clone()
            .unwrap_or_else(|| "https://libraries.minecraft.net/".to_string());
        format!("{}/{relative}", base.trim_end_matches('/'))
    };
    if url.is_empty() {
        return Ok((None, relative));
    }
    Ok((
        Some(
            DownloadRequest::new(url, PathBuf::new())
                .with_sha1(info.sha1)
                .with_sha256(info.sha256)
                .with_size(info.size),
        ),
        relative,
    ))
}

/// Maven coordinates are the fallback for Fabric profiles, which intentionally
/// omit download objects and rely on their repository URL.
fn derive_maven_path(name: &str, classifier: Option<&str>) -> Result<Option<String>> {
    let (coordinates, extension) = match name.split_once('@') {
        Some((coordinates, extension)) => (coordinates, extension),
        None => (name, "jar"),
    };
    let parts: Vec<&str> = coordinates.split(':').collect();
    if parts.len() < 3 {
        bail!("Некорректные Maven-координаты библиотеки: {name}");
    }
    let group = parts[0];
    let artifact = parts[1];
    let version = parts[2];
    let classifier = classifier.or_else(|| parts.get(3).copied());
    if group.is_empty() || artifact.is_empty() || version.is_empty() {
        bail!("Некорректные Maven-координаты библиотеки: {name}");
    }
    let group_path = group.replace('.', "/");
    let file_name = match classifier {
        Some(classifier) if !classifier.is_empty() => {
            format!("{artifact}-{version}-{classifier}.{extension}")
        }
        _ => format!("{artifact}-{version}.{extension}"),
    };
    Ok(Some(format!(
        "{group_path}/{artifact}/{version}/{file_name}"
    )))
}

fn extract_natives(jars: Vec<NativeJar>, destination: &Path) -> Result<usize> {
    if destination.exists() {
        std::fs::remove_dir_all(destination)
            .with_context(|| format!("Не удалось очистить {}", destination.display()))?;
    }
    std::fs::create_dir_all(destination)?;
    let mut count = 0;
    for native in jars {
        let file = std::fs::File::open(&native.path)
            .with_context(|| format!("Не удалось открыть natives {}", native.path.display()))?;
        let mut archive = ZipArchive::new(file)
            .with_context(|| format!("Повреждён архив natives {}", native.path.display()))?;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            let Some(relative) = entry.enclosed_name() else {
                log::warn!("Пропущен небезопасный путь в natives: {}", entry.name());
                continue;
            };
            let normalized = relative.to_string_lossy().replace('\\', "/");
            if native
                .excludes
                .iter()
                .any(|prefix| normalized.starts_with(prefix))
            {
                continue;
            }
            let output = destination.join(&relative);
            if entry.is_dir() {
                std::fs::create_dir_all(&output)?;
                continue;
            }
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&output)
                .with_context(|| format!("Не удалось создать {}", output.display()))?;
            std::io::copy(&mut entry, &mut out)
                .with_context(|| format!("Не удалось распаковать {}", output.display()))?;
            count += 1;
        }
    }
    log::info!(
        "Распаковано {count} нативных файлов в {}",
        destination.display()
    );
    Ok(count)
}

fn prepare_legacy_assets(
    objects: &HashMap<String, crate::minecraft_core::types::AssetObject>,
    objects_dir: &Path,
    virtual_dir: &Path,
    game_dir: &Path,
    is_virtual: bool,
    map_to_resources: bool,
) -> Result<()> {
    let copy_target = |name: &str,
                       object: &crate::minecraft_core::types::AssetObject,
                       dest_root: &Path|
     -> Result<()> {
        let source = objects_dir.join(&object.hash[..2]).join(&object.hash);
        let destination = util::safe_join(dest_root, name)?;
        if let (Ok(source_meta), Ok(dest_meta)) =
            (std::fs::metadata(&source), std::fs::metadata(&destination))
        {
            if source_meta.len() == dest_meta.len() {
                return Ok(());
            }
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&source, &destination).with_context(|| {
            format!(
                "Не удалось скопировать ресурс {} в {}",
                source.display(),
                destination.display()
            )
        })?;
        Ok(())
    };

    if is_virtual {
        std::fs::create_dir_all(virtual_dir)?;
        for (name, object) in objects {
            copy_target(name, object, virtual_dir)?;
        }
    }
    if map_to_resources {
        let resources = game_dir.join("resources");
        std::fs::create_dir_all(&resources)?;
        for (name, object) in objects {
            copy_target(name, object, &resources)?;
        }
    }
    Ok(())
}

async fn download_logging_config(
    downloader: &Downloader,
    instance: &Instance,
    version: &VersionJson,
    sink: &Option<InstallEventSink>,
) -> Result<Option<PathBuf>> {
    let Some(client) = version
        .logging
        .as_ref()
        .and_then(|logging| logging.client.as_ref())
    else {
        return Ok(None);
    };
    if client.file.url.trim().is_empty() {
        log::warn!("В метаданных logging нет URL, конфигурация логирования пропущена");
        return Ok(None);
    }
    let file_name = client
        .file
        .id
        .clone()
        .or_else(|| {
            client
                .file
                .url
                .rsplit('/')
                .next()
                .map(|name| name.to_string())
        })
        .unwrap_or_else(|| "client-log4j.xml".to_string());
    let file_name = sanitize_component(&file_name);
    let directory = instance.data_dir().join("logging");
    tokio::fs::create_dir_all(&directory).await?;
    let destination = directory.join(file_name);
    emit(
        sink,
        "logging",
        "Загрузка конфигурации логирования",
        0,
        1,
        0,
        client.file.size.unwrap_or(0),
    );
    downloader
        .download_all(
            vec![
                DownloadRequest::new(client.file.url.clone(), destination.clone())
                    .with_sha1(client.file.sha1.clone())
                    .with_sha256(client.file.sha256.clone())
                    .with_size(client.file.size),
            ],
            "Конфигурация логирования",
            download_callback("logging", sink),
        )
        .await?;
    Ok(Some(destination))
}

fn dedupe_classpath(classpath: &mut Vec<PathBuf>) -> Result<()> {
    let mut seen = HashSet::new();
    classpath.retain(|path| seen.insert(path.to_string_lossy().to_lowercase()));
    for path in classpath.iter() {
        if !path.is_file() {
            bail!("После установки отсутствует библиотека {}", path.display());
        }
    }
    Ok(())
}

fn is_valid_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn validate_component(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 120
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        })
    {
        bail!("Некорректный {label}: {value}");
    }
    Ok(())
}

fn sanitize_component(value: &str) -> String {
    let result: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if result.is_empty() {
        "file".to_string()
    } else {
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maven_paths_are_derived_without_download_objects() {
        assert_eq!(
            derive_maven_path("net.fabricmc:fabric-loader:0.16.9", None)
                .unwrap()
                .unwrap(),
            "net/fabricmc/fabric-loader/0.16.9/fabric-loader-0.16.9.jar"
        );
        assert_eq!(
            derive_maven_path("org.lwjgl:lwjgl:3.3.3:natives-windows", None)
                .unwrap()
                .unwrap(),
            "org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar"
        );
        assert!(derive_maven_path("broken", None).is_err());
    }

    #[test]
    fn component_validation_blocks_traversal() {
        assert!(validate_component("fabric-loader-0.16.9-1.21.4", "id").is_ok());
        assert!(validate_component("../evil", "id").is_err());
        assert!(validate_component("1.21/4", "id").is_err());
    }

    #[test]
    fn asset_hashes_are_strict_sha1() {
        assert!(is_valid_sha1("52621d6c5cb22c73d3f4203b931ce8e5a1dbdf5d"));
        assert!(!is_valid_sha1("../../escape"));
        assert!(!is_valid_sha1("abc"));
        assert!(!is_valid_sha1("zz621d6c5cb22c73d3f4203b931ce8e5a1dbdf5d"));
    }

    #[test]
    fn fabric_top_level_hashes_are_used() {
        let library = Library {
            name: "org.ow2.asm:asm:9.10.1".into(),
            url: Some("https://maven.fabricmc.net/".into()),
            sha1: Some("ada2141c0cc52ee8f5c48cd5fa4ce0e794f22236".into()),
            sha256: Some("ed825d10ab1395c8c0cb669e688cf0c8c82629b4c8399b58352b68e92ca10fcb".into()),
            size: Some(126151),
            ..Default::default()
        };
        let (request, path) = resolve_library_artifact(&library, None).unwrap();
        let request = request.unwrap();
        assert_eq!(path, "org/ow2/asm/asm/9.10.1/asm-9.10.1.jar");
        assert_eq!(
            request.sha1.as_deref(),
            Some("ada2141c0cc52ee8f5c48cd5fa4ce0e794f22236")
        );
        assert_eq!(request.size, Some(126151));
    }

    #[test]
    fn filters_foreign_architecture_classifiers() {
        assert!(classifier_targets_other_arch(
            "org.lwjgl:lwjgl:3.4.3:natives-windows-arm64"
        ));
        assert!(!classifier_targets_other_arch(
            "org.lwjgl:lwjgl:3.4.3:natives-windows"
        ));
        assert!(!classifier_targets_other_arch("org.lwjgl:lwjgl:3.4.3"));
    }

    #[test]
    fn sanitize_logging_names() {
        assert_eq!(sanitize_component("client-1.21.xml"), "client-1.21.xml");
        assert_eq!(sanitize_component("../x"), ".._x");
    }

    #[test]
    fn classpath_deduplication_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.jar");
        std::fs::write(&first, b"x").unwrap();
        let mut classpath = vec![first.clone(), first.clone()];
        dedupe_classpath(&mut classpath).unwrap();
        assert_eq!(classpath.len(), 1);
    }
}
