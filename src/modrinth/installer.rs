//! Downloads and installs a resolved Modrinth plan into one instance.
//!
//! Ordinary projects are written to `mods/`, `resourcepacks/` or
//! `shaderpacks/`. Modpacks are installed from their official `.mrpack`
//! archive: the pack index supplies direct download URLs and hashes, and the
//! overrides are extracted into the selected instance only.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::downloader::{BatchProgress, DownloadRequest, Downloader, ProgressCallback};
use crate::instance_manager::{Instance, LoaderKind};
use crate::util;

use super::dependencies::{installed_entry_for, DependencyPlan, PlannedItem};
use super::installed::{InstalledEntry, InstalledFile, InstalledManifest};
use super::models::{Hashes, PROJECT_MODPACK};

#[derive(Clone, Debug, Default)]
pub struct ModrinthProgress {
    pub phase: String,
    pub message: String,
    pub completed: u64,
    pub total: u64,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
}

pub type ProgressSink = Arc<dyn Fn(ModrinthProgress) + Send + Sync>;

#[derive(Clone, Debug, Default, Serialize)]
pub struct InstallReport {
    pub installed: Vec<InstalledEntry>,
    pub skipped: Vec<String>,
    pub optional: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct InstallOptions {
    /// Replace files that are not owned by this project. The UI asks the user
    /// for confirmation first and only then repeats the install.
    pub overwrite: bool,
}

pub async fn install_plan(
    instance: &Instance,
    plan: &DependencyPlan,
    sink: Option<ProgressSink>,
) -> Result<InstallReport> {
    install_plan_with_options(instance, plan, sink, &InstallOptions::default()).await
}

pub async fn install_plan_with_options(
    instance: &Instance,
    plan: &DependencyPlan,
    sink: Option<ProgressSink>,
    options: &InstallOptions,
) -> Result<InstallReport> {
    if !plan.can_install() {
        let mut reasons = plan.errors.clone();
        reasons.extend(plan.conflicts.clone());
        bail!("Установка заблокирована: {}", reasons.join("; "));
    }
    let conflicts = plan_conflicts(instance, plan)?;
    if !conflicts.is_empty() && !options.overwrite {
        bail!(
            "Файлы уже существуют и не принадлежат этому проекту: {}",
            conflicts.join("; ")
        );
    }
    let game_dir = instance.game_dir();
    let mut manifest = InstalledManifest::load(instance)?;
    let mut report = InstallReport::default();
    for item in plan.optional.iter().filter(|item| !item.selected) {
        report.optional.push(item.title.clone());
    }
    let existing: BTreeMap<String, InstalledEntry> = manifest.entries.clone();
    let mut stale: Vec<(InstalledEntry, InstalledEntry)> = Vec::new();

    let order = plan.install_order();
    let mut normal: Vec<PlannedItem> = Vec::new();
    let mut modpacks: Vec<PlannedItem> = Vec::new();
    for item in order {
        if let Some(current) = existing.get(&item.project_id) {
            if current.version_id == item.version_id && current.is_present(&game_dir, false) {
                report.skipped.push(format!(
                    "{} {} уже установлен",
                    item.title, item.version_number
                ));
                continue;
            }
        }
        if item.project_type == PROJECT_MODPACK {
            modpacks.push(item);
        } else {
            normal.push(item);
        }
    }

    if !normal.is_empty() {
        let total = normal.len() as u64;
        let total_bytes: u64 = normal.iter().filter_map(|item| item.size).sum();
        if let Some(sink) = &sink {
            sink(ModrinthProgress {
                phase: "download".into(),
                message: format!("Подготовка загрузки Modrinth ({total} файлов)"),
                completed: 0,
                total,
                bytes_downloaded: 0,
                bytes_total: total_bytes,
            });
        }
        let mut requests = Vec::new();
        let mut destinations = Vec::new();
        for item in &normal {
            let destination = util::safe_join(&game_dir, &item.relative_path)
                .with_context(|| format!("Некорректный путь для «{}»", item.title))?;
            if item.url.is_empty() || !item.url.starts_with("https://") {
                bail!(
                    "Modrinth вернул небезопасный URL для «{}»: {}",
                    item.title,
                    item.url
                );
            }
            if item.sha1.is_none() && item.sha512.is_none() {
                bail!(
                    "Для «{}» отсутствует SHA-512/SHA-1; установка без проверки целостности запрещена",
                    item.title
                );
            }
            requests.push(
                DownloadRequest::new(item.url.clone(), destination.clone())
                    .with_sha1(item.sha1.clone())
                    .with_sha512(item.sha512.clone())
                    .with_size(item.size),
            );
            destinations.push(destination);
            if item.additional_files > 0 {
                report.warnings.push(format!(
                    "«{}»: {} дополнительных файлов версии не устанавливаются (основной файл primary)",
                    item.title, item.additional_files
                ));
            }
        }
        let downloader = Downloader::new(4)?;
        let callback = download_callback(sink.clone());
        downloader
            .download_all(requests, "Modrinth", callback)
            .await
            .context("Не удалось загрузить файлы Modrinth")?;
        for (item, destination) in normal.iter().zip(destinations.iter()) {
            if !util::verify_file_hashes(
                destination,
                item.sha1.as_deref(),
                None,
                item.sha512.as_deref(),
                item.size,
            ) {
                bail!(
                    "Контрольная сумма не совпала после загрузки: {}",
                    destination.display()
                );
            }
            let entry = installed_entry_for(item);
            if let Some(previous) = existing.get(&entry.project_id) {
                stale.push((previous.clone(), entry.clone()));
            }
            manifest.record(entry.clone());
            report.installed.push(entry);
        }
        // Persist the dependency batch before a possible modpack extraction
        // failure, so downloaded files always have a matching manifest entry.
        manifest.save(instance)?;
        if let Some(sink) = &sink {
            sink(ModrinthProgress {
                phase: "verify".into(),
                message: "Файлы Modrinth проверены по SHA-512/SHA-1".into(),
                completed: total,
                total,
                bytes_downloaded: total_bytes,
                bytes_total: total_bytes,
            });
        }
    }

    for item in modpacks {
        if let Some(sink) = &sink {
            sink(ModrinthProgress {
                phase: "extract".into(),
                message: format!("Распаковка модпака «{}»", item.title),
                completed: 0,
                total: 1,
                bytes_downloaded: 0,
                bytes_total: item.size.unwrap_or(0),
            });
        }
        let (entry, pack_warnings) = install_modpack(instance, &item, sink.clone()).await?;
        report.warnings.extend(pack_warnings);
        if let Some(previous) = existing.get(&entry.project_id) {
            stale.push((previous.clone(), entry.clone()));
        }
        manifest.record(entry.clone());
        report.installed.push(entry);
    }

    manifest.save(instance)?;
    for (previous, current) in stale {
        if previous.version_id != current.version_id
            || previous.relative_path != current.relative_path
        {
            if let Err(error) = delete_stale_files(&previous, &current, &game_dir) {
                report.warnings.push(format!(
                    "Не удалось удалить старые файлы «{}»: {error:#}",
                    previous.title
                ));
            }
        }
    }

    if let Some(sink) = &sink {
        sink(ModrinthProgress {
            phase: "done".into(),
            message: if report.installed.is_empty() {
                "Установка не требовалась".into()
            } else {
                format!("Установлено проектов: {}", report.installed.len())
            },
            completed: 1,
            total: 1,
            bytes_downloaded: 0,
            bytes_total: 0,
        });
    }
    log::info!(
        "Modrinth: установлено {} проектов в «{}», пропущено {}",
        report.installed.len(),
        instance.config.name,
        report.skipped.len()
    );
    Ok(report)
}

/// Report destination collisions before any download starts. Files recorded in
/// the instance manifest for the same project may be updated in place; files
/// owned by another project or by the user are blocked until confirmation.
pub fn plan_conflicts(instance: &Instance, plan: &DependencyPlan) -> Result<Vec<String>> {
    let manifest = InstalledManifest::load(instance)?;
    let game_dir = instance.game_dir();
    let mut owners: HashMap<String, &InstalledEntry> = HashMap::new();
    for entry in manifest.entries.values() {
        if entry.files.is_empty() {
            if !entry.relative_path.is_empty() {
                owners.insert(entry.relative_path.clone(), entry);
            }
            continue;
        }
        for file in &entry.files {
            owners.insert(file.path.clone(), entry);
        }
    }

    let mut conflicts = Vec::new();
    for item in plan.install_order() {
        if item.project_type == PROJECT_MODPACK {
            continue;
        }
        let destination = util::safe_join(&game_dir, &item.relative_path)
            .with_context(|| format!("Некорректный путь для «{}»", item.title))?;
        if !destination.exists() {
            continue;
        }
        if let Some(owner) = owners.get(&item.relative_path) {
            if owner.project_id == item.project_id {
                continue;
            }
            conflicts.push(format!(
                "{} уже принадлежит «{}»",
                item.relative_path, owner.title
            ));
            continue;
        }
        let identical = util::verify_file_hashes(
            &destination,
            item.sha1.as_deref(),
            None,
            item.sha512.as_deref(),
            item.size,
        );
        if !identical {
            conflicts.push(format!(
                "{} уже существует и не управляется лаунчером",
                item.relative_path
            ));
        }
    }
    Ok(conflicts)
}

fn download_callback(sink: Option<ProgressSink>) -> Option<ProgressCallback> {
    sink.map(|sink| {
        Arc::new(move |progress: BatchProgress| {
            sink(ModrinthProgress {
                phase: "download".into(),
                message: if progress.current_file.is_empty() {
                    progress.label.clone()
                } else {
                    format!("{} · {}", progress.label, progress.current_file)
                },
                completed: progress.completed_files,
                total: progress.total_files,
                bytes_downloaded: progress.downloaded_bytes,
                bytes_total: progress.total_bytes,
            });
        }) as ProgressCallback
    })
}

fn delete_stale_files(
    previous: &InstalledEntry,
    current: &InstalledEntry,
    game_dir: &Path,
) -> Result<()> {
    let keep: HashSet<&str> = current
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    let stale_files: Vec<&InstalledFile> = if previous.files.is_empty() {
        Vec::new()
    } else {
        previous
            .files
            .iter()
            .filter(|file| !keep.contains(file.path.as_str()))
            .collect()
    };
    if previous.files.is_empty() {
        let path = previous.primary_path(game_dir)?;
        if path.is_file() && previous.relative_path != current.relative_path {
            let _ = std::fs::remove_file(path);
        }
    } else {
        for file in stale_files {
            if let Ok(path) = util::safe_join(game_dir, &file.path) {
                if path.is_file() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
    Ok(())
}

// ---- Modpack support ---------------------------------------------------

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct PackIndex {
    files: Vec<PackFile>,
    dependencies: HashMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct PackFile {
    path: String,
    hashes: Hashes,
    env: Option<PackEnv>,
    downloads: Vec<String>,
    file_size: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct PackEnv {
    client: String,
    server: String,
}

async fn install_modpack(
    instance: &Instance,
    item: &PlannedItem,
    sink: Option<ProgressSink>,
) -> Result<(InstalledEntry, Vec<String>)> {
    validate_pack_target(instance, item)?;
    let game_dir = instance.game_dir();
    let downloads_dir = instance.data_dir().join("modrinth").join("downloads");
    std::fs::create_dir_all(&downloads_dir)
        .with_context(|| format!("Не удалось создать {}", downloads_dir.display()))?;
    let archive_path = downloads_dir.join(&item.filename);
    let downloader = Downloader::new(2)?;
    downloader
        .download_all(
            vec![DownloadRequest::new(item.url.clone(), archive_path.clone())
                .with_sha1(item.sha1.clone())
                .with_sha512(item.sha512.clone())
                .with_size(item.size)],
            "Modrinth modpack",
            download_callback(sink.clone()),
        )
        .await
        .context("Не удалось загрузить .mrpack")?;

    let index = read_pack_index(&archive_path)?;
    validate_pack_dependencies(instance, &index)?;

    let mut warnings = Vec::new();
    let mut files = Vec::new();
    let mut requests = Vec::new();
    let mut destinations = Vec::new();
    for file in &index.files {
        if let Some(env) = &file.env {
            if env.client.eq_ignore_ascii_case("unsupported") {
                continue;
            }
        }
        let relative = file.path.replace('\\', "/");
        let destination = util::safe_join(&game_dir, &relative)
            .with_context(|| format!("Некорректный путь в модпаке: {}", file.path))?;
        let Some(url) = file.downloads.first() else {
            warnings.push(format!("В модпаке нет URL для {}", file.path));
            continue;
        };
        if !url.starts_with("https://") {
            bail!("Модпак содержит небезопасный URL: {url}");
        }
        let size = file.file_size.filter(|size| *size > 0);
        requests.push(
            DownloadRequest::new(url.clone(), destination.clone())
                .with_sha1(file.hashes.sha1.clone())
                .with_sha512(file.hashes.sha512.clone())
                .with_size(size),
        );
        destinations.push((relative, destination, file.clone()));
    }
    let total = requests.len() as u64;
    let total_bytes: u64 = requests.iter().filter_map(|request| request.size).sum();
    if let Some(sink) = &sink {
        sink(ModrinthProgress {
            phase: "download".into(),
            message: format!("Загрузка файлов модпака ({total})"),
            completed: 0,
            total,
            bytes_downloaded: 0,
            bytes_total: total_bytes,
        });
    }
    downloader
        .download_all(
            requests,
            "Modrinth modpack",
            download_callback(sink.clone()),
        )
        .await
        .context("Не удалось загрузить файлы модпака")?;
    for (relative, destination, file) in destinations {
        if !util::verify_file_hashes(
            &destination,
            file.hashes.sha1.as_deref(),
            None,
            file.hashes.sha512.as_deref(),
            file.file_size.filter(|size| *size > 0),
        ) {
            bail!(
                "Файл модпака не прошёл проверку хеша: {}",
                destination.display()
            );
        }
        files.push(InstalledFile {
            path: relative,
            sha1: file.hashes.sha1,
            sha512: file.hashes.sha512,
            size: file.file_size,
        });
    }

    // Overrides are applied after the pack's index files so client configs and
    // resource overrides supplied by the author win, as the .mrpack format
    // intends. They are regular files without hashes.
    let override_result = {
        let archive_path = archive_path.clone();
        let game_dir = game_dir.clone();
        tokio::task::spawn_blocking(move || extract_overrides(&archive_path, &game_dir))
            .await
            .context("Задача распаковки модпака завершилась ошибкой")??
    };
    warnings.extend(override_result.warnings);
    files.extend(override_result.files);

    let _ = std::fs::remove_file(&archive_path);
    let mut entry = installed_entry_for(item);
    entry.relative_path = files
        .first()
        .map(|file| file.path.clone())
        .unwrap_or_default();
    entry.size = None;
    entry.files = files;
    entry.dependencies.clear();
    entry.optional_dependencies.clear();
    if !warnings.is_empty() {
        log::warn!("Модпак «{}»: {}", item.title, warnings.join("; "));
    }
    Ok((entry, warnings))
}

fn validate_pack_target(instance: &Instance, item: &PlannedItem) -> Result<()> {
    if !item.url.starts_with("https://") {
        bail!("Modrinth вернул небезопасный URL модпака");
    }
    let filename = item.filename.to_ascii_lowercase();
    if !filename.ends_with(".mrpack") && !filename.ends_with(".zip") {
        bail!("Основной файл модпака не является .mrpack архивом");
    }
    let _ = instance;
    Ok(())
}

fn read_pack_index(path: &Path) -> Result<PackIndex> {
    let file = File::open(path)
        .with_context(|| format!("Не удалось открыть модпак {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("Некорректный zip-архив модпака {}", path.display()))?;
    let mut index = archive
        .by_name("modrinth.index.json")
        .context("В .mrpack отсутствует modrinth.index.json")?;
    let mut text = String::new();
    index
        .read_to_string(&mut text)
        .context("Не удалось прочитать modrinth.index.json")?;
    serde_json::from_str(&text).context("Некорректный modrinth.index.json")
}

fn validate_pack_dependencies(instance: &Instance, index: &PackIndex) -> Result<()> {
    if let Some(version) = index.dependencies.get("minecraft") {
        if version != &instance.config.mc_version {
            bail!(
                "Модпак требует Minecraft {version}, а инстанс использует {}",
                instance.config.mc_version
            );
        }
    }
    let loader_entry = if let Some(version) = index.dependencies.get("fabric-loader") {
        Some((LoaderKind::Fabric, version))
    } else if let Some(version) = index.dependencies.get("forge") {
        Some((LoaderKind::Forge, version))
    } else if let Some(version) = index.dependencies.get("neoforge") {
        Some((LoaderKind::NeoForge, version))
    } else if index.dependencies.contains_key("quilt-loader") {
        let version = index
            .dependencies
            .get("quilt-loader")
            .expect("checked above");
        Some((LoaderKind::Quilt, version))
    } else {
        None
    };
    if let Some((required_loader, pack_loader_version)) = loader_entry {
        if required_loader != instance.config.loader {
            bail!(
                "Модпак требует загрузчик {}, а инстанс использует {}",
                required_loader,
                instance.config.loader
            );
        }
        if let Some(installed) = instance.config.loader_version.as_deref() {
            if !installed.is_empty() && installed != pack_loader_version {
                bail!(
                    "Модпак требует {} {}, а инстанс использует {}. Создайте инстанс с версией загрузчика {}.",
                    required_loader,
                    pack_loader_version,
                    installed,
                    pack_loader_version
                );
            }
        }
    }
    Ok(())
}

struct OverrideResult {
    files: Vec<InstalledFile>,
    warnings: Vec<String>,
}

fn extract_overrides(archive_path: &Path, game_dir: &Path) -> Result<OverrideResult> {
    let file = File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name().replace('\\', "/");
        let relative = if let Some(value) = name.strip_prefix("overrides/") {
            value
        } else if let Some(value) = name.strip_prefix("client-overrides/") {
            value
        } else {
            continue;
        };
        if relative.is_empty() {
            continue;
        }
        let destination = util::safe_join(game_dir, relative)
            .with_context(|| format!("Некорректный override-путь: {name}"))?;
        if entry.is_dir() {
            std::fs::create_dir_all(&destination)?;
            continue;
        }
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut output = File::create(&destination)
            .with_context(|| format!("Не удалось создать {}", destination.display()))?;
        std::io::copy(&mut entry, &mut output)
            .with_context(|| format!("Не удалось распаковать {}", destination.display()))?;
        let size = std::fs::metadata(&destination).ok().map(|meta| meta.len());
        files.push(InstalledFile {
            path: relative.to_string(),
            size,
            ..Default::default()
        });
    }
    if files.is_empty() {
        warnings.push("Модпак не содержит overrides/client-overrides".to_string());
    }
    Ok(OverrideResult { files, warnings })
}

/// Validate that every planned file would be written inside the instance game
/// directory. Used by tests and as an explicit safety statement before install.
pub fn validate_plan_paths(instance: &Instance, plan: &DependencyPlan) -> Result<()> {
    let game_dir = instance.game_dir();
    for item in plan.install_order() {
        if item.project_type == PROJECT_MODPACK {
            continue;
        }
        util::safe_join(&game_dir, &item.relative_path)?;
    }
    Ok(())
}

/// Human-readable target directory for a project type.
pub fn target_directory(project_type: &str) -> &'static str {
    match project_type {
        "resourcepack" => "resourcepacks",
        "shader" => "shaderpacks",
        "modpack" => "modpacks (индекс модпака)",
        _ => "mods",
    }
}

pub fn state_label(entry: &InstalledEntry, latest: Option<&str>) -> &'static str {
    if latest
        .map(|value| value == entry.version_id)
        .unwrap_or(true)
    {
        "Installed"
    } else {
        "Update Available"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_directories_match_launcher_layout() {
        assert_eq!(target_directory("mod"), "mods");
        assert_eq!(target_directory("resourcepack"), "resourcepacks");
        assert_eq!(target_directory("shader"), "shaderpacks");
    }

    #[test]
    fn state_label_reports_updates() {
        let entry = InstalledEntry {
            version_id: "v1".into(),
            ..Default::default()
        };
        assert_eq!(state_label(&entry, Some("v1")), "Installed");
        assert_eq!(state_label(&entry, Some("v2")), "Update Available");
        assert_eq!(state_label(&entry, None), "Installed");
    }

    #[test]
    fn plan_conflicts_block_unmanaged_files_but_adopt_identical_files() {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::instance_manager::InstanceManager::new(temp.path().to_path_buf());
        let instance = manager
            .create(
                "Test",
                "1.20.1",
                crate::instance_manager::LoaderKind::Fabric,
            )
            .unwrap();
        let mods = instance.game_dir().join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        std::fs::write(mods.join("user.jar"), b"user").unwrap();
        let user_hash = crate::util::hash_file_sha512(&mods.join("user.jar")).unwrap();

        let item = |path: &str, sha512: Option<String>| PlannedItem {
            project_id: "root".into(),
            title: "Root".into(),
            project_type: "mod".into(),
            version_id: "v".into(),
            relative_path: path.into(),
            url: "https://cdn.example/root.jar".into(),
            sha512,
            ..Default::default()
        };
        let plan = DependencyPlan {
            root: Some(item("mods/user.jar", Some("00".into()))),
            ..Default::default()
        };
        assert_eq!(plan_conflicts(&instance, &plan).unwrap().len(), 1);

        let identical = DependencyPlan {
            root: Some(item("mods/user.jar", Some(user_hash))),
            ..Default::default()
        };
        assert!(plan_conflicts(&instance, &identical).unwrap().is_empty());

        let mut manifest = InstalledManifest::load(&instance).unwrap();
        manifest.record(InstalledEntry {
            project_id: "other".into(),
            title: "Other".into(),
            project_type: "mod".into(),
            relative_path: "mods/user.jar".into(),
            files: vec![InstalledFile {
                path: "mods/user.jar".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        manifest.save(&instance).unwrap();
        assert_eq!(plan_conflicts(&instance, &identical).unwrap().len(), 1);
    }

    #[test]
    fn path_conflict_detection_ignores_modpacks() {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::instance_manager::InstanceManager::new(temp.path().to_path_buf());
        let instance = manager
            .create(
                "Pack",
                "1.20.1",
                crate::instance_manager::LoaderKind::Fabric,
            )
            .unwrap();
        let plan = DependencyPlan {
            root: Some(PlannedItem {
                project_id: "pack".into(),
                title: "Pack".into(),
                project_type: PROJECT_MODPACK.into(),
                relative_path: "modpacks/pack.mrpack".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(plan_conflicts(&instance, &plan).unwrap().is_empty());
    }

    #[tokio::test]
    async fn blocked_plan_is_rejected_before_any_download() {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::instance_manager::InstanceManager::new(temp.path().to_path_buf());
        let instance = manager
            .create(
                "Test",
                "1.20.1",
                crate::instance_manager::LoaderKind::Fabric,
            )
            .unwrap();
        let plan = DependencyPlan {
            errors: vec!["dependency missing".into()],
            root: Some(PlannedItem {
                project_id: "root".into(),
                project_type: "mod".into(),
                version_id: "v".into(),
                relative_path: "mods/root.jar".into(),
                url: "https://cdn.example/root.jar".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(install_plan(&instance, &plan, None).await.is_err());
        assert!(!instance.game_dir().join("mods").join("root.jar").exists());
    }

    #[test]
    fn reads_mrpack_index_and_extracts_client_overrides() {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("pack.mrpack");
        let file = File::create(&archive_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        writer.start_file("modrinth.index.json", options).unwrap();
        writer
            .write_all(
                br#"{"formatVersion":1,"game":"minecraft","files":[],"dependencies":{"minecraft":"1.20.1","fabric-loader":"0.15.0"}}"#,
            )
            .unwrap();
        writer
            .start_file("overrides/config/example.txt", options)
            .unwrap();
        writer.write_all(b"override-value").unwrap();
        writer.finish().unwrap();

        let index = read_pack_index(&archive_path).unwrap();
        assert_eq!(
            index.dependencies.get("minecraft").map(String::as_str),
            Some("1.20.1")
        );

        let game_dir = temp.path().join("game");
        let extracted = extract_overrides(&archive_path, &game_dir).unwrap();
        assert!(extracted.warnings.is_empty());
        assert!(extracted
            .files
            .iter()
            .any(|file| file.path == "config/example.txt"));
        assert_eq!(
            std::fs::read_to_string(game_dir.join("config/example.txt")).unwrap(),
            "override-value"
        );
    }

    #[test]
    fn pack_dependencies_must_match_instance() {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::instance_manager::InstanceManager::new(temp.path().to_path_buf());
        let instance = manager
            .create_with_loader(
                "Pack",
                "1.20.1",
                crate::instance_manager::LoaderKind::Fabric,
                Some("0.15.0"),
            )
            .unwrap();
        let valid = PackIndex {
            dependencies: HashMap::from([
                ("minecraft".to_string(), "1.20.1".to_string()),
                ("fabric-loader".to_string(), "0.15.0".to_string()),
            ]),
            ..Default::default()
        };
        assert!(validate_pack_dependencies(&instance, &valid).is_ok());

        let wrong_game = PackIndex {
            dependencies: HashMap::from([("minecraft".to_string(), "1.21.1".to_string())]),
            ..Default::default()
        };
        assert!(validate_pack_dependencies(&instance, &wrong_game).is_err());

        let wrong_loader = PackIndex {
            dependencies: HashMap::from([("fabric-loader".to_string(), "0.16.0".to_string())]),
            ..Default::default()
        };
        assert!(validate_pack_dependencies(&instance, &wrong_loader).is_err());
    }

    #[test]
    fn stale_files_are_removed_but_current_file_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let game_dir = temp.path();
        std::fs::create_dir_all(game_dir.join("mods")).unwrap();
        std::fs::write(game_dir.join("mods/old.jar"), b"old").unwrap();
        std::fs::write(game_dir.join("mods/new.jar"), b"new").unwrap();
        let previous = InstalledEntry {
            files: vec![
                InstalledFile {
                    path: "mods/old.jar".into(),
                    ..Default::default()
                },
                InstalledFile {
                    path: "mods/new.jar".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let current = InstalledEntry {
            files: vec![InstalledFile {
                path: "mods/new.jar".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        delete_stale_files(&previous, &current, game_dir).unwrap();
        assert!(!game_dir.join("mods/old.jar").exists());
        assert!(game_dir.join("mods/new.jar").exists());
    }
}
