//! NEXUS Workspace integration: catalogue, manifests, managed files and updates.

pub mod api;
pub mod install;
pub mod manifest;
pub mod store;

use std::collections::HashSet;

use anyhow::{bail, Context, Result};

use crate::config::AppConfig;
use crate::downloader::Downloader;
use crate::instance_manager::{validate_instance_name, Instance, InstanceManager, LoaderKind};
use crate::metadata::MetadataCache;
use crate::minecraft_core::installer::{install_instance_with_options, InstallOptions};
use crate::workspace::api::WorkspaceClient;
use crate::workspace::install::{
    apply_manifest, ApplyRequest, ProgressSink, WorkspaceOutcome, WorkspaceRegistry,
};
use crate::workspace::manifest::WorkspaceManifest;
use crate::AppPaths;

/// Create a new isolated instance from a published build and install every
/// managed file. The instance is removed if any stage fails, so a failed first
/// install never leaves a half-created build behind.
#[allow(clippy::too_many_arguments)]
pub async fn install_new_build(
    paths: &AppPaths,
    config: &AppConfig,
    cache: &MetadataCache,
    downloader: &Downloader,
    artifact_downloader: &Downloader,
    manager: &InstanceManager,
    client: &WorkspaceClient,
    manifest: &WorkspaceManifest,
    optional: &HashSet<String>,
    progress: Option<ProgressSink>,
    mc_progress: Option<crate::minecraft_core::installer::InstallEventSink>,
) -> Result<WorkspaceOutcome> {
    manifest::validate_manifest(manifest)?;
    if manifest.minecraft.version.trim().is_empty() {
        bail!("В манифесте не указана версия Minecraft — установка невозможна");
    }
    let loader = manifest.loader_kind()?;
    let loader_version = optional_loader_version(manifest, loader)?;
    let name = unique_instance_name(manager, &instance_name_for(manifest));
    let instance = manager.create_with_loader(
        &name,
        manifest.minecraft.version.trim(),
        loader,
        loader_version.as_deref(),
    )?;

    let result = async {
        install_instance_with_options(
            paths,
            config,
            cache,
            downloader,
            &instance,
            mc_progress,
            &InstallOptions::exact(manifest.java.major, manifest.java.min),
        )
        .await
        .context("Не удалось установить Minecraft и загрузчик")?;
        let outcome = apply_manifest(ApplyRequest {
            client,
            downloader: artifact_downloader,
            manager,
            instance: &instance,
            manifest,
            optional,
            progress,
            replace_existing: false,
        })
        .await?;
        Ok::<WorkspaceOutcome, anyhow::Error>(outcome)
    }
    .await;

    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            let _ = manager.delete(&name);
            return Err(error);
        }
    };

    // Persist the Minecraft installation result after files and the build link
    // are committed. A failure here is not fatal for the files themselves.
    if let Err(error) = manager.update(&name, |stored| {
        stored.installed = true;
        stored.last_error = None;
        stored.loader_version = outcome_loader_version(manifest, loader);
        stored.java_major = Some(manifest.java.major);
        Ok(())
    }) {
        log::warn!("Не удалось сохранить состояние инстанса «{name}»: {error:#}");
    }
    Ok(outcome)
}

/// Update an existing instance from a newer manifest. Minecraft and loader must
/// already match the manifest exactly; changing them requires a new instance.
pub async fn update_build(
    manager: &InstanceManager,
    client: &WorkspaceClient,
    downloader: &Downloader,
    instance: &Instance,
    manifest: &WorkspaceManifest,
    optional: &HashSet<String>,
    progress: Option<ProgressSink>,
) -> Result<WorkspaceOutcome> {
    manifest::validate_manifest(manifest)?;
    if !instance.is_installed() {
        bail!("Инстанс не установлен — сначала установите сборку");
    }
    let Some(link) = instance.config.workspace.as_ref() else {
        bail!(
            "Инстанс «{}» не связан со сборкой NEXUS Workspace",
            instance.config.name
        );
    };
    if link.slug != manifest.build.slug || link.build_id != manifest.build.id {
        bail!(
            "Инстанс «{}» принадлежит другой сборке NEXUS Workspace",
            instance.config.name
        );
    }
    let registry = WorkspaceRegistry::load(instance)?
        .ok_or_else(|| anyhow::anyhow!("Не найдена информация об управляемых файлах сборки"))?;
    if registry.slug != manifest.build.slug || registry.build_id != manifest.build.id {
        bail!("Локальные файлы управляются другой сборкой NEXUS Workspace");
    }
    let loader = manifest.loader_kind()?;
    if instance.config.mc_version != manifest.minecraft.version {
        bail!(
            "Новый релиз требует Minecraft {}, а инстанс использует {}. Создайте новый инстанс.",
            manifest.minecraft.version,
            instance.config.mc_version
        );
    }
    if instance.config.loader != loader {
        bail!(
            "Новый релиз требует загрузчик {}, а инстанс использует {}. Создайте новый инстанс.",
            loader,
            instance.config.loader
        );
    }
    if instance.config.loader_version.as_deref()
        != optional_loader_version(manifest, loader)?.as_deref()
    {
        bail!(
            "Новый релиз требует версию загрузчика {}, а инстанс использует {}. Создайте новый инстанс.",
            manifest.loader.version,
            instance
                .config
                .loader_version
                .as_deref()
                .unwrap_or("автоматически")
        );
    }
    apply_manifest(ApplyRequest {
        client,
        downloader,
        manager,
        instance,
        manifest,
        optional,
        progress,
        replace_existing: true,
    })
    .await
}

/// Optional paths currently managed for an instance. The UI preselection keeps
/// the user's previous choice when a newer release is installed.
pub fn installed_optional_paths(instance: &Instance) -> Result<HashSet<String>> {
    let Some(registry) = WorkspaceRegistry::load(instance)? else {
        return Ok(HashSet::new());
    };
    Ok(registry
        .files
        .iter()
        .filter(|file| !file.required)
        .map(|file| file.path.clone())
        .collect())
}

pub fn installed_release(instance: &Instance) -> Option<String> {
    instance
        .config
        .workspace
        .as_ref()
        .map(|link| link.release.clone())
}

fn optional_loader_version(
    manifest: &WorkspaceManifest,
    loader: LoaderKind,
) -> Result<Option<String>> {
    if loader == LoaderKind::Vanilla {
        return Ok(None);
    }
    let version = manifest.loader.version.trim();
    if version.is_empty() {
        bail!("Манифест не указывает версию загрузчика {loader}");
    }
    Ok(Some(version.to_string()))
}

fn instance_name_for(manifest: &WorkspaceManifest) -> String {
    let candidate = truncate_chars(manifest.build.name.trim(), 48);
    if validate_instance_name(&candidate).is_ok() {
        return candidate;
    }
    let candidate = truncate_chars(manifest.build.slug.trim(), 48);
    if validate_instance_name(&candidate).is_ok() {
        return candidate;
    }
    truncate_chars(&format!("NEXUS {}", manifest.build.release), 48)
}

fn unique_instance_name(manager: &InstanceManager, desired: &str) -> String {
    if !manager
        .list()
        .map(|instances| {
            instances
                .iter()
                .any(|instance| instance.config.name.eq_ignore_ascii_case(desired))
        })
        .unwrap_or(false)
    {
        return desired.to_string();
    }
    for index in 2..1000 {
        let suffix = format!(" ({index})");
        let base = truncate_chars(desired, 48 - suffix.chars().count());
        let candidate = format!("{base}{suffix}");
        if validate_instance_name(&candidate).is_ok()
            && !manager
                .list()
                .map(|instances| {
                    instances
                        .iter()
                        .any(|instance| instance.config.name.eq_ignore_ascii_case(&candidate))
                })
                .unwrap_or(false)
        {
            return candidate;
        }
    }
    format!("NEXUS {}", chrono::Utc::now().timestamp())
}

fn truncate_chars(value: &str, limit: usize) -> String {
    let mut result = String::new();
    for character in value.chars().take(limit) {
        result.push(character);
    }
    result.trim_end_matches([' ', '.']).to_string()
}

fn outcome_loader_version(manifest: &WorkspaceManifest, loader: LoaderKind) -> Option<String> {
    if loader == LoaderKind::Vanilla || manifest.loader.version.trim().is_empty() {
        None
    } else {
        Some(manifest.loader.version.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_long_instance_names() {
        let name = truncate_chars(&"x".repeat(96), 48);
        assert_eq!(name.chars().count(), 48);
        assert!(validate_instance_name(&name).is_ok());
    }
}
