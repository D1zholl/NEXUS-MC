//! Managed file installation and update for NEXUS Workspace builds.
//!
//! Design goals:
//! * required files are all-or-nothing;
//! * optional files can be selected by the user and a failed optional download
//!   never breaks the build;
//! * every replaced or removed managed file is first moved into a backup
//!   directory;
//! * unmanaged user files are never overwritten or deleted;
//! * a journal allows a crash-interrupted update to be rolled back on the next
//!   run instead of leaving a half-updated instance.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};

use crate::downloader::Downloader;
use crate::instance_manager::{Instance, InstanceManager, WorkspaceLink};
use crate::util;
use crate::workspace::api::WorkspaceClient;
use crate::workspace::manifest::{
    collision_key, join_relative, validate_relative_path, ManifestFile, WorkspaceManifest,
};

pub const REGISTRY_FILE: &str = "workspace.json";
pub const JOURNAL_FILE: &str = "workspace-txn.json";
const STAGING_DIR: &str = "workspace-staging";
const BACKUP_ROOT: &str = "backups/workspace";
const DOWNLOAD_CONCURRENCY: usize = 6;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedFile {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub category: String,
    pub side: String,
    pub required: bool,
    #[serde(default)]
    pub installed_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceRegistry {
    pub schema: u32,
    pub build_id: String,
    pub slug: String,
    pub release: String,
    pub mc_version: String,
    pub loader: String,
    pub loader_version: String,
    pub files: Vec<ManagedFile>,
    pub installed_at: String,
    #[serde(default)]
    pub updated_at: String,
}

impl WorkspaceRegistry {
    pub fn load(instance: &Instance) -> Result<Option<Self>> {
        let path = instance.dir.join(REGISTRY_FILE);
        if !path.is_file() {
            return Ok(None);
        }
        let registry: Self = util::read_json(&path)
            .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
        Ok(Some(registry))
    }

    pub fn save(&self, instance: &Instance) -> Result<()> {
        util::write_json_atomic(&instance.dir.join(REGISTRY_FILE), self)
    }

    pub fn managed_paths(&self) -> HashSet<String> {
        self.files
            .iter()
            .map(|file| collision_key(&file.path))
            .collect()
    }

    pub fn file(&self, path: &str) -> Option<&ManagedFile> {
        self.files.iter().find(|file| file.path == path)
    }
}

#[derive(Clone, Debug, Default)]
pub struct WorkspaceProgress {
    pub phase: String,
    pub message: String,
    pub completed: u64,
    pub total: u64,
    pub bytes_downloaded: u64,
    pub bytes_total: u64,
}

pub type ProgressSink = Arc<dyn Fn(WorkspaceProgress) + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct WorkspaceOutcome {
    pub instance: String,
    pub release: String,
    pub files: usize,
    pub bytes: u64,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug)]
struct DownloadTask {
    file: ManifestFile,
    staging: PathBuf,
}

#[derive(Clone, Debug)]
struct Downloaded {
    file: ManifestFile,
    staging: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PlacedFile {
    path: String,
    sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Journal {
    schema: u32,
    phase: String,
    staging: String,
    backup: String,
    placed: Vec<PlacedFile>,
    backed_up: Vec<String>,
    removed: Vec<String>,
    #[serde(default)]
    old_registry: Option<WorkspaceRegistry>,
    #[serde(default)]
    old_link: Option<WorkspaceLink>,
}

pub struct ApplyRequest<'a> {
    pub client: &'a WorkspaceClient,
    pub downloader: &'a Downloader,
    pub manager: &'a InstanceManager,
    pub instance: &'a Instance,
    pub manifest: &'a WorkspaceManifest,
    pub optional: &'a HashSet<String>,
    pub progress: Option<ProgressSink>,
    pub replace_existing: bool,
}

/// Install or update the managed files of a manifest into `instance.game_dir()`.
///
/// The caller must have already installed the Minecraft version/loader for a
/// fresh instance, and must have verified that Minecraft/loader match for an
/// update. This function is responsible for files, backups, the local registry
/// and the `build.*` link in `instance.json`.
pub async fn apply_manifest(request: ApplyRequest<'_>) -> Result<WorkspaceOutcome> {
    let ApplyRequest {
        client,
        downloader,
        manager,
        instance,
        manifest,
        optional,
        progress,
        replace_existing,
    } = request;
    crate::workspace::manifest::validate_manifest(manifest)?;
    instance.ensure_dirs()?;
    recover_interrupted(manager, instance)?;

    let old_registry = WorkspaceRegistry::load(instance)?;
    let old_link = instance.config.workspace.clone();
    if !replace_existing && old_registry.is_some() {
        bail!(
            "В инстансе «{}» уже установлена сборка NEXUS Workspace",
            instance.config.name
        );
    }
    let old_managed: HashMap<String, ManagedFile> = old_registry
        .as_ref()
        .map(|registry| {
            registry
                .files
                .iter()
                .cloned()
                .map(|file| (collision_key(&file.path), file))
                .collect()
        })
        .unwrap_or_default();

    let selected = selected_files(manifest, optional)?;
    let selected_keys: HashSet<String> = selected
        .iter()
        .map(|file| collision_key(&file.path))
        .collect();
    let removed: Vec<ManagedFile> = old_registry
        .as_ref()
        .map(|registry| {
            registry
                .files
                .iter()
                .filter(|file| !selected_keys.contains(&collision_key(&file.path)))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    // Never remove a path that is not inside this instance.
    for file in &removed {
        validate_relative_path(&file.path)?;
    }

    let game_dir = instance.game_dir();
    let staging_root = instance.dir.join(STAGING_DIR).join("download");
    let mut download_tasks = Vec::new();
    let mut current_entries: HashMap<String, ManagedFile> = HashMap::new();
    let mut total_bytes = 0_u64;
    emit(
        &progress,
        "files",
        "Проверка локальных файлов сборки",
        0,
        0,
        0,
        0,
    );

    for file in selected.iter().copied() {
        total_bytes += file.size;
        let target = join_relative(&game_dir, &file.path)?;
        ensure_no_reparse(&game_dir, &file.path)?;
        let key = collision_key(&file.path);
        if target.exists() {
            let metadata = std::fs::metadata(&target)
                .with_context(|| format!("Не удалось проверить {}", target.display()))?;
            if !metadata.is_file() {
                bail!("Путь {} занят каталогом, а не файлом", file.path);
            }
            if util::verify_file(&target, None, Some(&file.sha256), Some(file.size)) {
                current_entries.insert(key, managed_entry(file));
                continue;
            }
            if !old_managed.contains_key(&key) {
                bail!(
                    "Файл {} уже существует и не управляется NEXUS Workspace; он не будет перезаписан",
                    file.path
                );
            }
        }
        let staging = join_relative(&staging_root, &file.path)?;
        download_tasks.push(DownloadTask {
            file: file.clone(),
            staging,
        });
    }

    let mut warnings = Vec::new();
    let downloaded = download_files(
        client,
        downloader,
        download_tasks,
        total_bytes,
        &progress,
        &mut warnings,
    )
    .await?;

    // Optional files that failed to download keep their previously managed
    // version when one exists; they will be retried by a later update.
    for warning in &warnings {
        if let Some(path) = warning.strip_prefix("OPTIONAL_FAILED:") {
            let key = collision_key(path);
            if let Some(old) = old_managed.get(&key) {
                if join_relative(&game_dir, &old.path)?.is_file() {
                    current_entries.insert(key, old.clone());
                }
            }
        }
    }
    warnings = warnings
        .into_iter()
        .filter_map(|warning| warning.strip_prefix("OPTIONAL_FAILED:").map(str::to_string))
        .collect();

    let pending: Vec<(ManifestFile, PathBuf)> = downloaded
        .into_iter()
        .map(|item| (item.file, item.staging))
        .collect();

    let mut placed = Vec::new();
    for (file, staging) in &pending {
        placed.push(PlacedFile {
            path: file.path.clone(),
            sha256: file.sha256.clone(),
        });
        current_entries.insert(collision_key(&file.path), managed_entry(file));
        let _ = staging;
    }
    let mut files: Vec<ManagedFile> = current_entries.into_values().collect();
    files.sort_by(|left, right| left.path.cmp(&right.path));
    // Remove stale entries that were replaced by a failed optional retry and no
    // longer correspond to any selected file.
    files.retain(|file| selected_keys.contains(&collision_key(&file.path)));

    let registry = WorkspaceRegistry {
        schema: 1,
        build_id: manifest.build.id.clone(),
        slug: manifest.build.slug.clone(),
        release: manifest.build.release.clone(),
        mc_version: manifest.minecraft.version.clone(),
        loader: manifest.loader.kind.clone(),
        loader_version: manifest.loader.version.clone(),
        files,
        installed_at: old_registry
            .as_ref()
            .map(|registry| registry.installed_at.clone())
            .unwrap_or_else(util::now_rfc3339),
        updated_at: util::now_rfc3339(),
    };

    let files_before = registry.files.len();
    let backup = instance.dir.join(BACKUP_ROOT).join(format!(
        "{}-{}",
        safe_timestamp(),
        sanitize_component(&manifest.build.release)
    ));
    let backup_relative = relative_string(instance, &backup)?;
    let staging_relative = relative_string(instance, &staging_root)?;
    let backed_up: Vec<String> = {
        let mut paths: Vec<String> = removed.iter().map(|file| file.path.clone()).collect();
        for (file, _) in &pending {
            if join_relative(&game_dir, &file.path)?.exists() {
                paths.push(file.path.clone());
            }
        }
        paths.sort();
        paths.dedup();
        paths
    };
    let journal = Journal {
        schema: 1,
        phase: "applying".to_string(),
        staging: staging_relative,
        backup: backup_relative,
        placed,
        backed_up,
        removed: removed.iter().map(|file| file.path.clone()).collect(),
        old_registry: old_registry.clone(),
        old_link: old_link.clone(),
    };
    util::write_json_atomic(&instance.dir.join(JOURNAL_FILE), &journal)?;

    let apply_result = apply_transaction(
        manager, instance, manifest, &journal, &pending, &removed, &registry, &progress,
    )
    .await;
    if let Err(error) = apply_result {
        let rollback = rollback(manager, instance, &journal);
        let _ = std::fs::remove_dir_all(instance.dir.join(&journal.staging));
        return match rollback {
            Ok(()) => {
                Err(error).context("Обновление отменено, файлы восстановлены из резервной копии")
            }
            Err(rollback_error) => Err(error).context(format!(
                "Не удалось полностью отменить обновление: {rollback_error:#}. Резервная копия: {}",
                instance.dir.join(&journal.backup).display()
            )),
        };
    }
    // Mark the transaction committed before cleaning the journal. If the
    // process dies between these steps, recovery sees the marker and will not
    // roll a fully applied update back.
    let mut committed = journal.clone();
    committed.phase = "committed".to_string();
    if let Err(error) = util::write_json_atomic(&instance.dir.join(JOURNAL_FILE), &committed) {
        log::warn!("Не удалось отметить обновление NEXUS завершённым: {error:#}");
    }
    if let Err(error) = std::fs::remove_file(instance.dir.join(JOURNAL_FILE)) {
        log::warn!(
            "Не удалось удалить журнал {}: {error}",
            instance.dir.join(JOURNAL_FILE).display()
        );
    }
    let _ = std::fs::remove_dir_all(instance.dir.join(&journal.staging));

    emit(
        &progress,
        "done",
        &format!(
            "Сборка {} {} установлена",
            manifest.build.name, manifest.build.release
        ),
        1,
        1,
        total_bytes,
        total_bytes,
    );
    Ok(WorkspaceOutcome {
        instance: instance.config.name.clone(),
        release: manifest.build.release.clone(),
        files: files_before,
        bytes: total_bytes,
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
async fn apply_transaction(
    manager: &InstanceManager,
    instance: &Instance,
    manifest: &WorkspaceManifest,
    journal: &Journal,
    pending: &[(ManifestFile, PathBuf)],
    removed: &[ManagedFile],
    registry: &WorkspaceRegistry,
    progress: &Option<ProgressSink>,
) -> Result<()> {
    let game_dir = instance.game_dir();
    let backup_dir = instance.dir.join(&journal.backup);
    tokio::fs::create_dir_all(&backup_dir)
        .await
        .with_context(|| format!("Не удалось создать {}", backup_dir.display()))?;

    // 1. Move obsolete managed files into the backup.
    for file in removed {
        let target = join_relative(&game_dir, &file.path)?;
        ensure_no_reparse(&game_dir, &file.path)?;
        if !target.exists() {
            continue;
        }
        let backup = join_relative(&backup_dir, &file.path)?;
        move_file(&target, &backup).await.with_context(|| {
            format!(
                "Не удалось сохранить удаляемый файл {} в резервную копию",
                file.path
            )
        })?;
    }

    // 2. Back up replaced targets, then atomically move verified staging files.
    let mut done = 0_u64;
    let total = pending.len() as u64;
    for (file, staging) in pending {
        let target = join_relative(&game_dir, &file.path)?;
        ensure_no_reparse(&game_dir, &file.path)?;
        if target.exists() {
            let backup = join_relative(&backup_dir, &file.path)?;
            move_file(&target, &backup).await.with_context(|| {
                format!(
                    "Не удалось сохранить {} в резервную копию перед обновлением",
                    file.path
                )
            })?;
        }
        if let Some(parent) = target.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Не удалось создать {}", parent.display()))?;
        }
        move_file(staging, &target)
            .await
            .with_context(|| format!("Не удалось установить {}", file.path))?;
        done += 1;
        emit(
            progress,
            "files",
            &format!("Установка {}", file.path),
            done,
            total,
            0,
            0,
        );
    }

    // 3. Persist the instance/build link before the registry.
    manager.update(&instance.config.name, |config| {
        config.workspace = Some(WorkspaceLink {
            build_id: manifest.build.id.clone(),
            slug: manifest.build.slug.clone(),
            release: manifest.build.release.clone(),
            installed_at: registry.installed_at.clone(),
        });
        Ok(())
    })?;

    // 4. Publish the new managed-file registry atomically.
    registry.save(instance)?;
    Ok(())
}

fn rollback(manager: &InstanceManager, instance: &Instance, journal: &Journal) -> Result<()> {
    let game_dir = instance.game_dir();
    let backup_dir = instance.dir.join(&journal.backup);
    let mut errors = Vec::new();

    // Remove files that were placed by the interrupted transaction, but only if
    // they still match the expected new content.
    for placed in journal.placed.iter().rev() {
        let target = join_relative(&game_dir, &placed.path)?;
        if !target.exists() {
            continue;
        }
        if util::verify_file(&target, None, Some(&placed.sha256), None) {
            if let Err(error) = std::fs::remove_file(&target) {
                errors.push(format!("не удалось удалить {}: {error}", placed.path));
            }
        } else {
            errors.push(format!(
                "файл {} изменён после начала обновления и оставлен на месте",
                placed.path
            ));
        }
    }

    // Restore every backed-up original.
    for path in &journal.backed_up {
        let target = join_relative(&game_dir, path)?;
        let backup = join_relative(&backup_dir, path)?;
        if !backup.is_file() {
            continue;
        }
        if target.exists() {
            if let Err(error) = std::fs::remove_file(&target) {
                errors.push(format!("не удалось очистить {}: {error}", path));
                continue;
            }
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(error) = std::fs::rename(&backup, &target) {
            errors.push(format!("не удалось восстановить {}: {error}", path));
        }
    }

    // Restore registry and build link to their pre-update state.
    let registry_path = instance.dir.join(REGISTRY_FILE);
    match &journal.old_registry {
        Some(registry) => {
            if let Err(error) = registry.save(instance) {
                errors.push(format!("не удалось восстановить registry: {error:#}"));
            }
        }
        None => {
            let _ = std::fs::remove_file(&registry_path);
        }
    }
    if let Err(error) = manager.update(&instance.config.name, |config| {
        config.workspace = journal.old_link.clone();
        Ok(())
    }) {
        errors.push(format!("не удалось восстановить instance.json: {error:#}"));
    }

    if errors.is_empty() {
        Ok(())
    } else {
        bail!("{}", errors.join("; "))
    }
}

/// Undo a journal left by a process that was killed during an update.
pub fn recover_interrupted(manager: &InstanceManager, instance: &Instance) -> Result<()> {
    let path = instance.dir.join(JOURNAL_FILE);
    if !path.is_file() {
        return Ok(());
    }
    let journal: Journal = util::read_json(&path)
        .with_context(|| format!("Не удалось прочитать журнал {}", path.display()))?;
    if journal.phase == "committed" {
        let _ = std::fs::remove_dir_all(instance.dir.join(&journal.staging));
        let _ = std::fs::remove_file(&path);
        return Ok(());
    }
    log::warn!(
        "Обнаружено незавершённое обновление NEXUS Workspace в «{}»; выполняется откат",
        instance.config.name
    );
    rollback(manager, instance, &journal)?;
    let _ = std::fs::remove_dir_all(instance.dir.join(&journal.staging));
    let _ = std::fs::remove_file(&path);
    Ok(())
}

async fn download_files(
    client: &WorkspaceClient,
    downloader: &Downloader,
    tasks: Vec<DownloadTask>,
    total_bytes: u64,
    progress: &Option<ProgressSink>,
    warnings: &mut Vec<String>,
) -> Result<Vec<Downloaded>> {
    let total = tasks.len() as u64;
    if total == 0 {
        return Ok(Vec::new());
    }
    emit(
        progress,
        "files",
        &format!("Скачивание файлов сборки: {total}"),
        0,
        total,
        0,
        total_bytes,
    );
    let completed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let bytes_done = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut stream = futures_util::stream::iter(tasks.into_iter().map(|task| {
        let client = client.clone();
        let downloader = downloader.clone();
        let progress = progress.clone();
        let completed = Arc::clone(&completed);
        let bytes_done = Arc::clone(&bytes_done);
        async move {
            let request = match client.artifact_request(&task.file, task.staging.clone()) {
                Ok(request) => request,
                Err(error) => {
                    return (task, Err(error));
                }
            };
            let result = downloader.download_one(&request).await;
            match result {
                Ok(()) => {
                    let valid = tokio::task::spawn_blocking({
                        let staging = task.staging.clone();
                        let sha = task.file.sha256.clone();
                        let size = task.file.size;
                        move || util::verify_file(&staging, None, Some(&sha), Some(size))
                    })
                    .await
                    .unwrap_or(false);
                    if !valid {
                        return (
                            task,
                            Err(anyhow::anyhow!(
                                "файл не совпал по размеру или SHA-256 после загрузки"
                            )),
                        );
                    }
                    bytes_done.fetch_add(task.file.size, std::sync::atomic::Ordering::Relaxed);
                    let done = completed.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    emit(
                        &progress,
                        "files",
                        &format!("Загружено {} из {total}", done),
                        done,
                        total,
                        bytes_done.load(std::sync::atomic::Ordering::Relaxed),
                        total_bytes,
                    );
                    (task, Ok(()))
                }
                Err(error) => (task, Err(error)),
            }
        }
    }))
    .buffer_unordered(DOWNLOAD_CONCURRENCY);

    let mut downloaded = Vec::new();
    let mut required_error: Option<anyhow::Error> = None;
    while let Some((task, result)) = stream.next().await {
        match result {
            Ok(()) => downloaded.push(Downloaded {
                file: task.file,
                staging: task.staging,
            }),
            Err(error) if task.file.required => {
                if required_error.is_none() {
                    required_error = Some(error.context(format!(
                        "Не удалось загрузить обязательный файл {}",
                        task.file.path
                    )));
                }
            }
            Err(error) => {
                log::warn!("Необязательный файл {} пропущен: {error:#}", task.file.path);
                warnings.push(format!("OPTIONAL_FAILED:{}", task.file.path));
            }
        }
    }
    drop(stream);
    if let Some(error) = required_error {
        return Err(error);
    }
    Ok(downloaded)
}

fn selected_files<'a>(
    manifest: &'a WorkspaceManifest,
    optional: &HashSet<String>,
) -> Result<Vec<&'a ManifestFile>> {
    let mut selected = Vec::new();
    let mut known_optional = HashSet::new();
    for file in manifest.client_files() {
        if file.required {
            selected.push(file);
        } else {
            known_optional.insert(file.path.as_str());
        }
    }
    for path in optional {
        validate_relative_path(path)?;
        if !known_optional.contains(path.as_str()) {
            bail!("Файл {path} не является необязательным файлом клиентской части этого манифеста");
        }
        if let Some(file) = manifest.file_by_path(path) {
            selected.push(file);
        }
    }
    Ok(selected)
}

fn managed_entry(file: &ManifestFile) -> ManagedFile {
    ManagedFile {
        path: file.path.clone(),
        sha256: file.sha256.clone(),
        size: file.size,
        category: file.category.clone(),
        side: file.side.clone(),
        required: file.required,
        installed_at: util::now_rfc3339(),
    }
}

fn emit(
    sink: &Option<ProgressSink>,
    phase: &str,
    message: &str,
    completed: u64,
    total: u64,
    bytes_downloaded: u64,
    bytes_total: u64,
) {
    if let Some(sink) = sink {
        sink(WorkspaceProgress {
            phase: phase.to_string(),
            message: message.to_string(),
            completed,
            total,
            bytes_downloaded,
            bytes_total,
        });
    }
}

/// Reject symlinks/junctions in every existing component of the target path.
///
/// A manifest path can be lexically contained but still escape through a
/// reparse point created by the user or another program.
pub fn ensure_no_reparse(root: &Path, relative: &str) -> Result<()> {
    validate_relative_path(relative)?;
    let mut current = root.to_path_buf();
    for segment in relative.split('/') {
        current.push(segment);
        let Ok(metadata) = std::fs::symlink_metadata(&current) else {
            continue;
        };
        if is_reparse_point(&metadata) {
            bail!(
                "Путь {} проходит через символическую ссылку или reparse point",
                current.display()
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

async fn move_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("Не удалось создать {}", parent.display()))?;
    }
    match tokio::fs::rename(from, to).await {
        Ok(()) => Ok(()),
        Err(error) => {
            // Windows rename fails if the destination exists; remove it only
            // after it has been moved into the backup by the transaction.
            if to.exists() {
                tokio::fs::remove_file(to).await.ok();
                tokio::fs::rename(from, to).await.with_context(|| {
                    format!(
                        "Не удалось переместить {} в {} ({error})",
                        from.display(),
                        to.display()
                    )
                })
            } else {
                Err(error).with_context(|| {
                    format!(
                        "Не удалось переместить {} в {}",
                        from.display(),
                        to.display()
                    )
                })
            }
        }
    }
}

fn relative_string(instance: &Instance, path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(&instance.dir)
        .with_context(|| format!("Путь {} находится вне инстанса", path.display()))?;
    Ok(relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/"))
}

fn safe_timestamp() -> String {
    chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f").to_string()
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
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use crate::instance_manager::LoaderKind;
    use crate::workspace::manifest::{
        BuildBlock, ManifestJava, ManifestLoader, ManifestMinecraft, WorkspaceManifest,
    };

    #[test]
    fn selects_required_and_requested_optional_client_files() {
        let manifest = test_manifest(
            "1.0.0",
            vec![
                test_file("mods/required.jar", "both", true),
                test_file("resourcepacks/optional.zip", "client", false),
                test_file("mods/server.jar", "server", true),
            ],
        );
        let mut optional = HashSet::new();
        optional.insert("resourcepacks/optional.zip".to_string());
        let selected = selected_files(&manifest, &optional).unwrap();
        assert_eq!(selected.len(), 2);
        assert!(selected.iter().any(|file| file.path == "mods/required.jar"));
        assert!(selected
            .iter()
            .any(|file| file.path == "resourcepacks/optional.zip"));
        assert!(selected_files(&manifest, &HashSet::new()).unwrap().len() == 1);
    }

    #[tokio::test]
    async fn installs_required_and_selected_optional_files_into_nested_paths() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().join("instances"));
        let instance = manager
            .create("Demo", "1.20.1", LoaderKind::Vanilla)
            .unwrap();
        std::fs::create_dir_all(instance.game_dir().join("config")).unwrap();
        std::fs::write(instance.game_dir().join("config/user.txt"), b"user").unwrap();

        let required = test_file_with_body(2, "mods/deep/required.jar", "both", true, b"required");
        let optional = test_file_with_body(
            3,
            "resourcepacks/optional.zip",
            "client",
            false,
            b"optional",
        );
        let server_only = test_file_with_body(4, "mods/server.jar", "server", true, b"server");
        let mut manifest = test_manifest(
            "1.0.0",
            vec![required.clone(), optional.clone(), server_only],
        );
        manifest.files = vec![
            required.clone(),
            optional.clone(),
            manifest.files[2].clone(),
        ];
        let server = MockServer::start(&[required.clone(), optional.clone()]);
        let client = server.client();
        let downloader = Downloader::without_redirects(2).unwrap();
        let mut optional_set = HashSet::new();
        optional_set.insert(optional.path.clone());

        let outcome = apply_manifest(ApplyRequest {
            client: &client,
            downloader: &downloader,
            manager: &manager,
            instance: &instance,
            manifest: &manifest,
            optional: &optional_set,
            progress: None,
            replace_existing: false,
        })
        .await
        .unwrap();

        assert_eq!(outcome.release, "1.0.0");
        assert_eq!(
            std::fs::read(instance.game_dir().join("mods/deep/required.jar")).unwrap(),
            b"required"
        );
        assert_eq!(
            std::fs::read(instance.game_dir().join("resourcepacks/optional.zip")).unwrap(),
            b"optional"
        );
        assert!(!instance.game_dir().join("mods/server.jar").exists());
        assert_eq!(
            std::fs::read(instance.game_dir().join("config/user.txt")).unwrap(),
            b"user"
        );
        let registry = WorkspaceRegistry::load(&instance).unwrap().unwrap();
        assert_eq!(registry.release, "1.0.0");
        assert_eq!(registry.files.len(), 2);
        let stored = manager.load("Demo").unwrap();
        assert_eq!(stored.config.workspace.unwrap().release, "1.0.0");
        assert!(server.saw_authorization());
        assert!(!server.saw_path("mods/server.jar"));
    }

    #[tokio::test]
    async fn update_only_touches_managed_files_and_keeps_backups() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().join("instances"));
        let instance = manager
            .create("Demo", "1.20.1", LoaderKind::Vanilla)
            .unwrap();
        std::fs::create_dir_all(instance.game_dir().join("config")).unwrap();
        std::fs::write(instance.game_dir().join("config/user.txt"), b"user").unwrap();

        let old_a = test_file_with_body(5, "mods/a.jar", "both", true, b"a-v1");
        let old_optional =
            test_file_with_body(6, "resourcepacks/old.zip", "client", false, b"old-optional");
        let old_manifest = test_manifest("1.0.0", vec![old_a.clone(), old_optional.clone()]);
        let server = MockServer::start(&[old_a.clone(), old_optional.clone()]);
        let client = server.client();
        let downloader = Downloader::without_redirects(2).unwrap();
        let mut optional = HashSet::new();
        optional.insert(old_optional.path.clone());
        apply_manifest(ApplyRequest {
            client: &client,
            downloader: &downloader,
            manager: &manager,
            instance: &instance,
            manifest: &old_manifest,
            optional: &optional,
            progress: None,
            replace_existing: false,
        })
        .await
        .unwrap();

        let new_a = test_file_with_body(7, "mods/a.jar", "both", true, b"a-v2");
        let new_b = test_file_with_body(8, "config/new.json", "both", true, b"new");
        let new_manifest = test_manifest("2.0.0", vec![new_a.clone(), new_b.clone()]);
        server.add(&[new_a.clone(), new_b.clone()]);
        let instance = manager.load("Demo").unwrap();
        let outcome = apply_manifest(ApplyRequest {
            client: &client,
            downloader: &downloader,
            manager: &manager,
            instance: &instance,
            manifest: &new_manifest,
            optional: &HashSet::new(),
            progress: None,
            replace_existing: true,
        })
        .await
        .unwrap();

        assert_eq!(outcome.release, "2.0.0");
        assert_eq!(
            std::fs::read(instance.game_dir().join("mods/a.jar")).unwrap(),
            b"a-v2"
        );
        assert_eq!(
            std::fs::read(instance.game_dir().join("config/new.json")).unwrap(),
            b"new"
        );
        assert!(!instance.game_dir().join("resourcepacks/old.zip").exists());
        assert_eq!(
            std::fs::read(instance.game_dir().join("config/user.txt")).unwrap(),
            b"user"
        );
        let registry = WorkspaceRegistry::load(&instance).unwrap().unwrap();
        assert_eq!(registry.release, "2.0.0");
        assert_eq!(registry.files.len(), 2);
        let backups = instance.dir.join("backups/workspace");
        let backup_files: Vec<_> = walk(&backups)
            .into_iter()
            .filter(|path| path.is_file())
            .collect();
        assert!(backup_files.iter().any(|path| path.ends_with("mods/a.jar")));
        assert!(backup_files
            .iter()
            .any(|path| path.ends_with("resourcepacks/old.zip")));
    }

    #[tokio::test]
    async fn required_hash_mismatch_leaves_no_partial_install() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().join("instances"));
        let instance = manager
            .create("Demo", "1.20.1", LoaderKind::Vanilla)
            .unwrap();
        let mut file = test_file_with_body(9, "mods/bad.jar", "both", true, b"payload");
        file.sha256 = "0".repeat(64);
        let manifest = test_manifest("1.0.0", vec![file.clone()]);
        let server = MockServer::start(&[file]);
        let client = server.client();
        let downloader = Downloader::without_redirects(2).unwrap();
        let result = apply_manifest(ApplyRequest {
            client: &client,
            downloader: &downloader,
            manager: &manager,
            instance: &instance,
            manifest: &manifest,
            optional: &HashSet::new(),
            progress: None,
            replace_existing: false,
        })
        .await;
        assert!(result.is_err());
        assert!(!instance.game_dir().join("mods/bad.jar").exists());
        assert!(WorkspaceRegistry::load(&instance).unwrap().is_none());
        assert!(manager.load("Demo").unwrap().config.workspace.is_none());
    }

    #[tokio::test]
    async fn optional_failure_does_not_block_required_files() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().join("instances"));
        let instance = manager
            .create("Demo", "1.20.1", LoaderKind::Vanilla)
            .unwrap();
        let required = test_file_with_body(10, "mods/ok.jar", "both", true, b"ok");
        let mut optional = test_file_with_body(11, "mods/opt.jar", "client", false, b"opt");
        optional.sha256 = "f".repeat(64);
        let manifest = test_manifest("1.0.0", vec![required.clone(), optional.clone()]);
        let server = MockServer::start(&[required, optional.clone()]);
        let client = server.client();
        let downloader = Downloader::without_redirects(2).unwrap();
        let mut optional_set = HashSet::new();
        optional_set.insert(optional.path.clone());
        let outcome = apply_manifest(ApplyRequest {
            client: &client,
            downloader: &downloader,
            manager: &manager,
            instance: &instance,
            manifest: &manifest,
            optional: &optional_set,
            progress: None,
            replace_existing: false,
        })
        .await
        .unwrap();
        assert_eq!(outcome.warnings, vec!["mods/opt.jar".to_string()]);
        assert!(instance.game_dir().join("mods/ok.jar").is_file());
        assert!(!instance.game_dir().join("mods/opt.jar").exists());
    }

    #[test]
    fn interrupted_update_is_rolled_back_from_the_journal() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().join("instances"));
        let instance = manager
            .create("Demo", "1.20.1", LoaderKind::Vanilla)
            .unwrap();
        let game_dir = instance.game_dir();
        std::fs::create_dir_all(game_dir.join("mods")).unwrap();
        std::fs::write(game_dir.join("mods/a.jar"), b"new").unwrap();
        let backup = instance.dir.join("backups/workspace/20260101-000000-1.0.0");
        std::fs::create_dir_all(backup.join("mods")).unwrap();
        std::fs::write(backup.join("mods/a.jar"), b"old").unwrap();
        let sha = util::hash_file_sha256(&game_dir.join("mods/a.jar")).unwrap();
        let journal = Journal {
            schema: 1,
            phase: "applying".into(),
            staging: "workspace-staging/download".into(),
            backup: "backups/workspace/20260101-000000-1.0.0".into(),
            placed: vec![PlacedFile {
                path: "mods/a.jar".into(),
                sha256: sha,
            }],
            backed_up: vec!["mods/a.jar".into()],
            removed: vec![],
            old_registry: None,
            old_link: None,
        };
        util::write_json_atomic(&instance.dir.join(JOURNAL_FILE), &journal).unwrap();
        recover_interrupted(&manager, &instance).unwrap();
        assert_eq!(std::fs::read(game_dir.join("mods/a.jar")).unwrap(), b"old");
        assert!(!instance.dir.join(JOURNAL_FILE).exists());
    }

    fn test_manifest(release: &str, files: Vec<ManifestFile>) -> WorkspaceManifest {
        WorkspaceManifest {
            schema_version: "1.0".into(),
            build: BuildBlock {
                id: "11111111-1111-4111-8111-111111111111".into(),
                slug: "demo-pack".into(),
                name: "Demo pack".into(),
                release: release.into(),
                changelog: String::new(),
            },
            minecraft: ManifestMinecraft {
                version: "1.20.1".into(),
            },
            loader: ManifestLoader {
                kind: "vanilla".into(),
                version: String::new(),
            },
            java: ManifestJava {
                major: 17,
                min: 17,
                notes: String::new(),
            },
            icon: None,
            files,
        }
    }

    fn test_file(path: &str, side: &str, required: bool) -> ManifestFile {
        test_file_with_body(1, path, side, required, b"payload")
    }

    fn test_file_with_body(
        number: u32,
        path: &str,
        side: &str,
        required: bool,
        body: &[u8],
    ) -> ManifestFile {
        use sha2::{Digest, Sha256};
        let id = format!("00000000-0000-4000-8000-{number:012}");
        ManifestFile {
            id: id.clone(),
            path: path.into(),
            category: "mods".into(),
            side: side.into(),
            required,
            size: body.len() as u64,
            sha256: hex::encode(Sha256::digest(body)),
            download_url: format!("/api/v1/launcher/artifacts/{id}"),
        }
    }

    fn walk(root: &Path) -> Vec<PathBuf> {
        let mut result = Vec::new();
        let Ok(entries) = std::fs::read_dir(root) else {
            return result;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                result.extend(walk(&path));
            } else {
                result.push(path);
            }
        }
        result
    }

    struct MockServer {
        address: std::net::SocketAddr,
        files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
        requests: Arc<Mutex<Vec<String>>>,
    }

    impl MockServer {
        fn start(files: &[ManifestFile]) -> Self {
            Self::with_files(
                files
                    .iter()
                    .map(|file| (file, artifact_body(file)))
                    .collect(),
            )
        }

        fn with_files(files: Vec<(&ManifestFile, Vec<u8>)>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let map: HashMap<String, Vec<u8>> = files
                .into_iter()
                .map(|(file, body)| (file.download_url.clone(), body))
                .collect();
            let files = Arc::new(Mutex::new(map));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let files_for_thread = Arc::clone(&files);
            let requests_for_thread = Arc::clone(&requests);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut buffer = Vec::new();
                    let mut chunk = [0_u8; 2048];
                    while let Ok(read) = stream.read(&mut chunk) {
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buffer);
                    let mut lines = text.lines();
                    let request_line = lines.next().unwrap_or("");
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    let authorized = lines.any(|line| {
                        line.to_ascii_lowercase()
                            .starts_with("authorization: bearer nxl_test_token")
                    });
                    requests_for_thread.lock().unwrap().push(path.clone());
                    let body = if authorized {
                        files_for_thread.lock().unwrap().get(&path).cloned()
                    } else {
                        None
                    };
                    let (status, payload) = match body {
                        Some(body) => ("200 OK", body),
                        None if !authorized => ("401 Unauthorized", b"unauthorized".to_vec()),
                        None => ("404 Not Found", b"not found".to_vec()),
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&payload);
                }
            });
            Self {
                address,
                files,
                requests,
            }
        }

        fn client(&self) -> WorkspaceClient {
            WorkspaceClient::new(&format!("http://{}", self.address), "nxl_test_token").unwrap()
        }

        fn add(&self, files: &[ManifestFile]) {
            let mut map = self.files.lock().unwrap();
            for file in files {
                map.insert(file.download_url.clone(), artifact_body(file));
            }
        }

        fn saw_authorization(&self) -> bool {
            !self.requests.lock().unwrap().is_empty()
        }

        fn saw_path(&self, path: &str) -> bool {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.ends_with(path))
        }
    }

    fn artifact_body(file: &ManifestFile) -> Vec<u8> {
        match file.path.as_str() {
            "mods/deep/required.jar" => b"required".to_vec(),
            "resourcepacks/optional.zip" => b"optional".to_vec(),
            "mods/server.jar" => b"server".to_vec(),
            "mods/a.jar" => {
                if file.sha256 == hex::encode(<sha2::Sha256 as sha2::Digest>::digest(b"a-v1")) {
                    b"a-v1".to_vec()
                } else {
                    b"a-v2".to_vec()
                }
            }
            "resourcepacks/old.zip" => b"old-optional".to_vec(),
            "config/new.json" => b"new".to_vec(),
            "mods/ok.jar" => b"ok".to_vec(),
            "mods/opt.jar" => b"opt".to_vec(),
            "mods/bad.jar" => b"payload".to_vec(),
            _ => b"payload".to_vec(),
        }
    }
}
