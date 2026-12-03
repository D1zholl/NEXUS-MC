//! Forge and NeoForge support.
//!
//! The catalog is built exclusively from the loaders' own published metadata:
//! Maven `maven-metadata.xml` files, Forge's promotion file and the installer
//! JARs themselves. No compatibility tables are hard-coded; when a build is
//! selected its installer is inspected and its `inheritsFrom` value is checked
//! against the requested Minecraft version.
//!
//! Three installation strategies cover every published Forge generation:
//! * modern installers (`version.json` inside the JAR) are executed with their
//!   official headless `--installClient` command;
//! * legacy installers (`install_profile.json` with `versionInfo`) are applied
//!   by extracting their bundled universal JAR and writing the profile;
//! * pre-installer builds (1.1 - 1.5.1) ship a client/universal ZIP that is
//!   merged into the isolated vanilla client JAR, exactly like the historical
//!   manual installation instructions described.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use crate::config::AppConfig;
use crate::downloader::{DownloadRequest, Downloader};
use crate::instance_manager::{Instance, LoaderKind};
use crate::java_manager;
use crate::metadata::{MetadataCache, IMMUTABLE_TTL, LOADER_INDEX_TTL};
use crate::minecraft_core::types::VersionJson;
use crate::util;

/// Progress messages emitted while a loader is being prepared. The installer
/// phase does not expose a reliable percentage, so it reports text milestones.
pub type LoaderNotice = Arc<dyn Fn(&str) + Send + Sync>;

const MAX_PROFILE_BYTES: u64 = 32 * 1024 * 1024;
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoaderChannel {
    Recommended,
    Latest,
    Stable,
    Beta,
    Alpha,
    Legacy,
}

impl LoaderChannel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Recommended => "Recommended",
            Self::Latest => "Latest",
            Self::Stable => "Stable",
            Self::Beta => "Beta",
            Self::Alpha => "Alpha",
            Self::Legacy => "Legacy",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LoaderBuild {
    pub loader: LoaderKind,
    pub mc_version: String,
    /// Exact Maven artifact version, used for URLs and the instance config.
    pub version: String,
    /// Human readable loader build (Forge strips the repeated MC suffix).
    pub build: String,
    pub channel: LoaderChannel,
    pub recommended: bool,
    pub latest: bool,
    /// NeoForge 1.20.1 was published as `net.neoforged:forge`.
    pub legacy_neoforge_artifact: bool,
}

impl LoaderBuild {
    pub fn label(&self) -> String {
        let mut tag = self.channel.label().to_string();
        if self.recommended {
            tag = "Recommended".to_string();
        } else if self.latest {
            tag = "Latest".to_string();
        }
        format!("{}  ·  {tag}", self.build)
    }

    fn artifact_base(&self, config: &AppConfig) -> String {
        if self.loader == LoaderKind::NeoForge {
            let repo = config.neoforge_maven_base.trim_end_matches('/');
            if self.legacy_neoforge_artifact {
                format!("{repo}/net/neoforged/forge/{}", self.version)
            } else {
                format!("{repo}/net/neoforged/neoforge/{}", self.version)
            }
        } else {
            let repo = config.forge_maven_base.trim_end_matches('/');
            format!("{repo}/net/minecraftforge/forge/{}", self.version)
        }
    }

    pub fn installer_url(&self, config: &AppConfig) -> String {
        let prefix = if self.loader == LoaderKind::NeoForge && !self.legacy_neoforge_artifact {
            "neoforge"
        } else {
            "forge"
        };
        format!(
            "{}/{prefix}-{}-installer.jar",
            self.artifact_base(config),
            self.version
        )
    }

    fn zip_url(&self, config: &AppConfig, suffix: &str) -> String {
        format!(
            "{}/forge-{}-{suffix}",
            self.artifact_base(config),
            self.version
        )
    }
}

#[derive(Clone, Debug)]
pub enum PostInstallAction {
    /// Merge the patch classes of a pre-installer Forge archive into the
    /// downloaded vanilla client JAR (historical 1.1 - 1.5.1 install).
    MergeClientJar { archive: PathBuf },
}

#[derive(Clone, Debug)]
pub struct LoaderPreparation {
    pub loader: LoaderKind,
    /// Version stored in `instance.json` (exact Maven version).
    pub loader_version: String,
    pub display_version: String,
    /// Child profile to merge over the vanilla version.
    pub profile: VersionJson,
    pub post_install: Option<PostInstallAction>,
    /// Java major that was needed by the official installer, if any.
    pub installer_java: Option<u32>,
}

pub struct PrepareRequest<'a> {
    pub cache: &'a MetadataCache,
    pub config: &'a AppConfig,
    pub downloader: &'a Downloader,
    pub instance: &'a Instance,
    pub runtimes_dir: &'a Path,
    pub mc_version: &'a str,
    pub base_java_major: u32,
    pub base_java_component: Option<&'a str>,
    pub pinned: Option<&'a str>,
    /// NEXUS Workspace manifests must install the exact loader build.
    pub strict_pinned: bool,
    pub notice: Option<LoaderNotice>,
}

/// Reject values that are interpolated into URLs and cache file names.
pub fn validate_artifact_version(value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 120
        || value.starts_with('.')
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+')
        })
    {
        bail!("Некорректная версия загрузчика: {value}");
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LoaderQuery {
    pub loader: LoaderKind,
    pub mc_version: String,
}

/// All published builds of a loader that match one Minecraft version.
pub async fn list_builds(
    cache: &MetadataCache,
    config: &AppConfig,
    loader: LoaderKind,
    mc_version: &str,
    force_refresh: bool,
) -> Result<Vec<LoaderBuild>> {
    validate_mc_version(mc_version)?;
    match loader {
        LoaderKind::Forge => forge_builds(cache, config, mc_version, force_refresh).await,
        LoaderKind::NeoForge => neoforge_builds(cache, config, mc_version, force_refresh).await,
        LoaderKind::Vanilla | LoaderKind::Fabric | LoaderKind::Quilt => Ok(Vec::new()),
    }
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

async fn forge_builds(
    cache: &MetadataCache,
    config: &AppConfig,
    mc_version: &str,
    force_refresh: bool,
) -> Result<Vec<LoaderBuild>> {
    let xml = cache
        .get_text(&config.forge_metadata_url, LOADER_INDEX_TTL, force_refresh)
        .await
        .context("Не удалось получить список сборок Forge")?;
    let versions = parse_maven_versions(&xml);
    if versions.is_empty() {
        bail!("Maven-метаданные Forge не содержат версий");
    }
    let promotions = forge_promotions(cache, config, force_refresh)
        .await
        .unwrap_or_default();

    let recommended = promotions
        .get(&format!("{mc_version}-recommended"))
        .or_else(|| promotions.get(&format!("{}-recommended", mc_version.replace('-', "_"))))
        .cloned();
    let latest = promotions
        .get(&format!("{mc_version}-latest"))
        .or_else(|| promotions.get(&format!("{}-latest", mc_version.replace('-', "_"))))
        .cloned();

    let mut builds = Vec::new();
    for version in versions {
        let Some((mc_raw, build)) = split_forge_version(&version) else {
            continue;
        };
        if !mc_matches(&mc_raw, mc_version) {
            continue;
        }
        let is_recommended = recommended
            .as_deref()
            .map(|promo| forge_build_matches(&build, promo))
            .unwrap_or(false);
        let is_latest = latest
            .as_deref()
            .map(|promo| forge_build_matches(&build, promo))
            .unwrap_or(false);
        let channel = if is_recommended {
            LoaderChannel::Recommended
        } else if is_latest {
            LoaderChannel::Latest
        } else if is_prerelease(&version) {
            LoaderChannel::Beta
        } else {
            LoaderChannel::Stable
        };
        builds.push(LoaderBuild {
            loader: LoaderKind::Forge,
            mc_version: mc_version.to_string(),
            version,
            build,
            channel,
            recommended: is_recommended,
            latest: is_latest,
            legacy_neoforge_artifact: false,
        });
    }
    sort_builds(&mut builds);
    Ok(builds)
}

async fn neoforge_builds(
    cache: &MetadataCache,
    config: &AppConfig,
    mc_version: &str,
    force_refresh: bool,
) -> Result<Vec<LoaderBuild>> {
    let mut builds = Vec::new();

    let xml = cache
        .get_text(
            &config.neoforge_metadata_url,
            LOADER_INDEX_TTL,
            force_refresh,
        )
        .await
        .context("Не удалось получить список сборок NeoForge")?;
    for version in parse_maven_versions(&xml) {
        let Some(candidates) = neoforge_mc_candidates(&version) else {
            continue;
        };
        if !candidates.iter().any(|candidate| candidate == mc_version) {
            continue;
        }
        let channel = if version.contains("-alpha") {
            LoaderChannel::Alpha
        } else if version.contains("-beta") {
            LoaderChannel::Beta
        } else {
            LoaderChannel::Stable
        };
        builds.push(LoaderBuild {
            loader: LoaderKind::NeoForge,
            mc_version: mc_version.to_string(),
            version: version.clone(),
            build: version,
            channel,
            recommended: false,
            latest: false,
            legacy_neoforge_artifact: false,
        });
    }

    // NeoForge 1.20.1 was released under `net.neoforged:forge`; newer versions
    // moved to `net.neoforged:neoforge`. The legacy metadata is tiny, so it is
    // always consulted and simply yields no matches for other versions.
    if let Ok(xml) = cache
        .get_text(
            &config.neoforge_legacy_metadata_url,
            LOADER_INDEX_TTL,
            force_refresh,
        )
        .await
    {
        for version in parse_maven_versions(&xml) {
            let Some((mc_raw, build)) = split_forge_version(&version) else {
                continue;
            };
            if !mc_matches(&mc_raw, mc_version) {
                continue;
            }
            builds.push(LoaderBuild {
                loader: LoaderKind::NeoForge,
                mc_version: mc_version.to_string(),
                version,
                build,
                channel: LoaderChannel::Legacy,
                recommended: false,
                latest: false,
                legacy_neoforge_artifact: true,
            });
        }
    }

    sort_builds(&mut builds);
    if let Some(first_stable) = builds
        .iter_mut()
        .find(|build| matches!(build.channel, LoaderChannel::Stable | LoaderChannel::Legacy))
    {
        first_stable.latest = true;
    }
    Ok(builds)
}

async fn forge_promotions(
    cache: &MetadataCache,
    config: &AppConfig,
    force_refresh: bool,
) -> Result<HashMap<String, String>> {
    #[derive(Deserialize)]
    struct Promotions {
        #[serde(default)]
        promos: HashMap<String, String>,
    }
    let value: Promotions = cache
        .get_json(
            &config.forge_promotions_url,
            LOADER_INDEX_TTL,
            force_refresh,
        )
        .await
        .context("Не удалось получить Forge promotions")?;
    Ok(value.promos)
}

/// Pick the default build: Recommended, then Latest, then the newest stable.
pub fn default_build(builds: &[LoaderBuild]) -> Option<&LoaderBuild> {
    builds
        .iter()
        .find(|build| build.recommended)
        .or_else(|| builds.iter().find(|build| build.latest))
        .or_else(|| {
            builds
                .iter()
                .find(|build| build.channel == LoaderChannel::Stable)
        })
        .or_else(|| builds.first())
}

pub fn select_build<'a>(
    builds: &'a [LoaderBuild],
    pinned: Option<&str>,
) -> Result<&'a LoaderBuild> {
    if let Some(pinned) = pinned.map(str::trim).filter(|value| !value.is_empty()) {
        validate_artifact_version(pinned)?;
        builds
            .iter()
            .find(|build| build.version == pinned || build.build == pinned)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Сборка {} больше не указана как доступная для Minecraft {}",
                    pinned,
                    builds
                        .first()
                        .map(|build| build.mc_version.as_str())
                        .unwrap_or("?")
                )
            })
    } else {
        default_build(builds).ok_or_else(|| {
            anyhow::anyhow!("Для выбранного Minecraft нет доступных сборок этого загрузчика")
        })
    }
}

/// Download/verify the loader artifact and prepare everything the generic
/// installer needs. Runs the official installer when the version publishes one.
pub async fn prepare(request: PrepareRequest<'_>) -> Result<LoaderPreparation> {
    let PrepareRequest {
        cache,
        config,
        downloader,
        instance,
        runtimes_dir,
        mc_version,
        base_java_major,
        base_java_component,
        pinned,
        strict_pinned,
        notice,
    } = request;
    let loader = instance.config.loader;
    if !matches!(loader, LoaderKind::Forge | LoaderKind::NeoForge) {
        bail!("Подготовка загрузчика вызвана для {loader}");
    }
    emit(&notice, &format!("Получение списка сборок {loader}"));
    let builds = list_builds(cache, config, loader, mc_version, false).await?;
    if builds.is_empty() {
        bail!(
            "Для Minecraft {mc_version} нет опубликованных сборок {loader}. \
             Выберите другую версию игры или загрузчик."
        );
    }
    let build = match select_build(&builds, pinned) {
        Ok(build) => build.clone(),
        Err(error) => {
            if pinned
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .is_some()
            {
                if strict_pinned {
                    return Err(error).with_context(|| {
                        format!("Точная сборка {loader} недоступна для Minecraft {mc_version}")
                    });
                }
                log::warn!(
                    "Закреплённая сборка {loader} недоступна ({error:#}); выбирается актуальная"
                );
                default_build(&builds)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("Нет доступных сборок {loader}"))?
            } else {
                return Err(error);
            }
        }
    };
    emit(
        &notice,
        &format!(
            "Выбрана {loader} {} ({})",
            build.build,
            build.channel.label()
        ),
    );

    let cache_dir = cache.cache_dir().join("loaders");
    let installer_url = build.installer_url(config);
    let installer = match download_artifact(
        cache,
        downloader,
        &installer_url,
        &cache_dir,
        &format!("{loader} {}", build.build),
    )
    .await
    {
        Ok(path) => Some(path),
        Err(error) => {
            if error.to_string().contains("404") || format!("{error:#}").contains("404") {
                log::info!(
                    "Для {loader} {} не опубликован установщик: {error:#}",
                    build.version
                );
                None
            } else {
                return Err(error).with_context(|| {
                    format!("Не удалось загрузить установщик {loader} {}", build.build)
                });
            }
        }
    };

    let Some(installer) = installer else {
        return prepare_preinstaller(cache, downloader, config, instance, &build, mc_version).await;
    };

    let entries = InstallerEntries::read(&installer)?;
    if let Some(profile) = entries.version_json? {
        if let Some(inherits) = profile.inherits_from.as_deref() {
            if inherits != mc_version {
                bail!(
                    "Установщик {loader} {} предназначен для Minecraft {inherits}, а не {mc_version}",
                    build.build
                );
            }
        } else {
            bail!(
                "Установщик {loader} {} не содержит inheritsFrom — невозможно проверить совместимость",
                build.build
            );
        }
        validate_profile(&profile, mc_version, loader)?;
        let profile_id = profile.id.clone();

        let class_major = installer_java_major(&installer).unwrap_or(0);
        let required_java = base_java_major.max(class_major).max(8);
        emit(
            &notice,
            &format!("Подготовка Java {required_java} для установщика"),
        );
        let java = java_manager::ensure_java(
            cache,
            downloader,
            runtimes_dir,
            &config.java_manifest_url,
            required_java,
            base_java_component,
            None,
        )
        .await
        .with_context(|| {
            format!(
                "Не удалось подготовить Java {required_java} для установщика {loader} {}",
                build.build
            )
        })?;

        let target = instance.data_dir();
        tokio::fs::create_dir_all(&target).await?;
        ensure_launcher_profiles(&target)?;
        emit(
            &notice,
            &format!("Запуск официального установщика {loader} {}", build.build),
        );
        run_official_installer(&java.path, &installer, &target, &notice).await?;

        // The installer writes its own profile into the isolated instance.
        let produced_path = instance
            .versions_dir()
            .join(&profile_id)
            .join(format!("{profile_id}.json"));
        let mut produced: VersionJson = util::read_json(&produced_path).with_context(|| {
            format!(
                "Установщик {loader} не создал профиль {}",
                produced_path.display()
            )
        })?;
        if produced.id != profile_id {
            bail!(
                "Установщик {loader} создал профиль с неожиданным id {}",
                produced.id
            );
        }
        if produced.inherits_from.as_deref() != Some(mc_version) {
            // A previous install replaced the installer's profile with the
            // merged launch profile. If the installer did not refresh it, use
            // the profile embedded in the installer JAR and restore the raw
            // file so future repairs start from a clean state.
            log::warn!(
                "Установщик {loader} не обновил профиль {}; используется version.json из установщика",
                produced_path.display()
            );
            produced = profile.clone();
            produced.id = profile_id.clone();
            util::write_json_atomic(&produced_path, &produced)?;
        }
        if produced.inherits_from.as_deref() != Some(mc_version) {
            bail!(
                "Профиль {loader} наследуется от {:?}, а не от {mc_version}",
                produced.inherits_from
            );
        }
        validate_profile(&produced, mc_version, loader)?;

        Ok(LoaderPreparation {
            loader,
            loader_version: build.version.clone(),
            display_version: build.build.clone(),
            profile: produced,
            post_install: None,
            installer_java: Some(required_java),
        })
    } else if let Some(legacy) = entries.legacy_profile? {
        let install = legacy
            .install
            .ok_or_else(|| anyhow::anyhow!("В старом установщике Forge нет блока install"))?;
        if let Some(mc) = install.minecraft.as_deref() {
            if mc != mc_version {
                bail!(
                    "Установщик Forge {} предназначен для Minecraft {mc}, а не {mc_version}",
                    build.build
                );
            }
        }
        let mut profile = legacy
            .version_info
            .ok_or_else(|| anyhow::anyhow!("В старом установщике Forge нет versionInfo"))?;
        if profile.id.trim().is_empty() {
            profile.id = install.target.clone();
        }
        validate_component(&profile.id, "идентификатор профиля Forge")?;
        if let Some(inherits) = profile.inherits_from.as_deref() {
            if inherits != mc_version {
                bail!("Профиль Forge наследуется от {inherits}, а не от {mc_version}");
            }
        }
        // Old profiles (1.5 - 1.6) omit assets/downloads and rely on the
        // vanilla parent, so inheritance is always forced to the game version.
        profile.inherits_from = Some(mc_version.to_string());
        validate_profile(&profile, mc_version, loader)?;
        extract_legacy_universal(&installer, &install, &instance.libraries_dir(), &profile.id)?;
        emit(
            &notice,
            &format!(
                "Применён старый установщик Forge {} (профиль {})",
                build.build, profile.id
            ),
        );
        Ok(LoaderPreparation {
            loader,
            loader_version: build.version.clone(),
            display_version: build.build.clone(),
            profile,
            post_install: None,
            installer_java: None,
        })
    } else {
        bail!(
            "Установщик {loader} {} не содержит ни version.json, ни versionInfo",
            build.build
        )
    }
}

async fn prepare_preinstaller(
    cache: &MetadataCache,
    downloader: &Downloader,
    config: &AppConfig,
    instance: &Instance,
    build: &LoaderBuild,
    mc_version: &str,
) -> Result<LoaderPreparation> {
    if build.loader != LoaderKind::Forge {
        bail!(
            "Для {loader} {version} не найден установщик. Проверьте официальный репозиторий.",
            loader = build.loader,
            version = build.version
        );
    }
    let cache_dir = instance.data_dir().join("loader");
    tokio::fs::create_dir_all(&cache_dir).await?;
    let mut last_error = None;
    for suffix in ["universal.zip", "client.zip"] {
        let url = build.zip_url(config, suffix);
        match download_artifact(
            cache,
            downloader,
            &url,
            &cache_dir,
            &format!("Forge {}", build.build),
        )
        .await
        {
            Ok(archive) => {
                let profile = VersionJson {
                    id: format!("{mc_version}-forge-{}", build.build),
                    version_type: Some("release".to_string()),
                    inherits_from: Some(mc_version.to_string()),
                    ..Default::default()
                };
                validate_profile(&profile, mc_version, build.loader)?;
                log::info!(
                    "Forge {} не имеет установщика; применяется архив {}",
                    build.build,
                    archive.display()
                );
                return Ok(LoaderPreparation {
                    loader: LoaderKind::Forge,
                    loader_version: build.version.clone(),
                    display_version: build.build.clone(),
                    profile,
                    post_install: Some(PostInstallAction::MergeClientJar { archive }),
                    installer_java: None,
                });
            }
            Err(error) => {
                log::debug!("Архив Forge {url} недоступен: {error:#}");
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Нет установщика или архива")))
        .with_context(|| {
            format!(
                "Для Forge {} (Minecraft {mc_version}) не найден ни установщик, ни клиентский архив",
                build.build
            )
        })
}

fn validate_profile(profile: &VersionJson, mc_version: &str, loader: LoaderKind) -> Result<()> {
    validate_component(&profile.id, "идентификатор профиля")?;
    // Pre-installer Forge builds only patch the vanilla client JAR. Their
    // synthetic profile intentionally has no launch data of its own and takes
    // everything (including mainClass) from the vanilla parent.
    let synthetic_patch_only = profile.inherits_from.as_deref() == Some(mc_version)
        && profile.libraries.is_empty()
        && profile.arguments.is_none()
        && profile.minecraft_arguments.is_none()
        && profile.downloads.client.is_none();
    if !synthetic_patch_only
        && profile
            .main_class
            .as_deref()
            .unwrap_or("")
            .trim()
            .is_empty()
    {
        bail!("Профиль {loader} {} не содержит mainClass", profile.id);
    }
    if profile.id == mc_version {
        bail!("Профиль загрузчика совпал с идентификатором vanilla-версии");
    }
    Ok(())
}

fn validate_component(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 160
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+')
        })
    {
        bail!("Некорректный {label}: {value}");
    }
    Ok(())
}

/// Parse `<version>` entries from a Maven metadata document without pulling in
/// a full XML dependency. Maven metadata is flat and machine generated.
pub fn parse_maven_versions(xml: &str) -> Vec<String> {
    let mut versions = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<version>") {
        rest = &rest[start + "<version>".len()..];
        let Some(end) = rest.find("</version>") else {
            break;
        };
        let value = rest[..end].trim();
        if !value.is_empty() {
            versions.push(value.to_string());
        }
        rest = &rest[end + "</version>".len()..];
    }
    versions
}

/// Split `1.20.1-47.4.29` / `1.7.10-10.13.4.1614-1.7.10` into Minecraft id and
/// Forge build. The trailing repeated Minecraft id is removed for display.
pub fn split_forge_version(version: &str) -> Option<(String, String)> {
    let (mc, build) = version.split_once('-')?;
    if mc.is_empty() || build.is_empty() {
        return None;
    }
    let suffix = format!("-{mc}");
    let build = build.strip_suffix(&suffix).unwrap_or(build).to_string();
    Some((mc.to_string(), build))
}

fn mc_matches(raw: &str, wanted: &str) -> bool {
    raw == wanted || raw.replace('_', "-") == wanted
}

fn forge_build_matches(build: &str, promo: &str) -> bool {
    build == promo
        || build
            .strip_prefix(promo)
            .map(|rest| rest.starts_with('-'))
            .unwrap_or(false)
}

/// Derive candidate Minecraft ids from a NeoForge artifact version.
///
/// The numbering changed over time:
/// * `20.2.88`      -> Minecraft 1.20.2
/// * `21.0.167`     -> Minecraft 1.21     (patch zero is omitted in game ids)
/// * `21.1.77`      -> Minecraft 1.21.1
/// * `26.1.2.126`   -> Minecraft 26.1.2   (four-part scheme since 2026)
/// * `26.1.0.0-alpha.1+snapshot-4` -> Minecraft 26.1-snapshot-4
/// * `0.25w14craftmine.3-beta`     -> Minecraft 25w14craftmine
///
/// Candidates are only a hint: the installer's `inheritsFrom` is always
/// verified before anything is installed.
pub fn neoforge_mc_candidates(version: &str) -> Option<Vec<String>> {
    let (core, meta) = version.split_once('+').unwrap_or((version, ""));
    let core = core
        .split("-alpha")
        .next()
        .unwrap_or(core)
        .split("-beta")
        .next()
        .unwrap_or(core);
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() < 3 {
        return None;
    }
    if parts
        .iter()
        .all(|part| part.chars().all(|c| c.is_ascii_digit()))
    {
        // Snapshot/pre-release builds carry the exact game id in the build
        // metadata suffix (`+snapshot-4`, `+pre-2`, `+rc-1`). They must not be
        // offered for the matching release (e.g. 26.1), because their profile
        // inherits the snapshot version instead.
        if !meta.is_empty()
            && (meta.starts_with("snapshot-")
                || meta.starts_with("pre-")
                || meta.starts_with("rc-"))
        {
            let base = format!("{}.{}", parts[0], parts[1]);
            return Some(vec![format!("{base}-{meta}")]);
        }
        let mut candidates = Vec::new();
        match parts.len() {
            3 => {
                // Legacy scheme: `21.1.268` -> `1.21.1`.
                let major = parts[0];
                let minor = parts[1];
                if major.len() > 2 {
                    return None;
                }
                if minor == "0" {
                    candidates.push(format!("1.{major}"));
                }
                candidates.push(format!("1.{major}.{minor}"));
            }
            4 => {
                // New scheme: `26.1.2.126` -> `26.1.2`, `26.1.0.5` -> `26.1`.
                let base = format!("{}.{}", parts[0], parts[1]);
                let patch = format!("{}.{}", base, parts[2]);
                if parts[2] == "0" {
                    candidates.push(base.clone());
                }
                candidates.push(patch);
            }
            _ => return None,
        }
        candidates.dedup();
        return Some(candidates);
    }
    // Snapshot naming used a `0.<snapshotId>.<build>` prefix for a while.
    if parts[0] == "0" && parts.len() >= 2 {
        return Some(vec![parts[1].to_string()]);
    }
    None
}

pub fn is_prerelease(version: &str) -> bool {
    let lower = version.to_ascii_lowercase();
    lower.contains("-alpha")
        || lower.contains("-beta")
        || lower.contains("-pre")
        || lower.contains("-rc")
        || lower.contains("snapshot")
}

fn sort_builds(builds: &mut Vec<LoaderBuild>) {
    builds.sort_by(|left, right| compare_versions(&right.version, &left.version));
    builds.dedup_by(|left, right| left.version == right.version);
}

fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let left_tokens = numeric_tokens(left);
    let right_tokens = numeric_tokens(right);
    for index in 0..left_tokens.len().max(right_tokens.len()) {
        let ordering = left_tokens
            .get(index)
            .copied()
            .unwrap_or(0)
            .cmp(&right_tokens.get(index).copied().unwrap_or(0));
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    // Equal numeric prefixes: a stable build sorts above a pre-release.
    let left_pre = is_prerelease(left);
    let right_pre = is_prerelease(right);
    match (left_pre, right_pre) {
        (false, true) => Ordering::Greater,
        (true, false) => Ordering::Less,
        _ => left.cmp(right),
    }
}

fn numeric_tokens(value: &str) -> Vec<u64> {
    value
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

fn emit(notice: &Option<LoaderNotice>, message: &str) {
    log::info!("{message}");
    if let Some(notice) = notice {
        notice(message);
    }
}

async fn download_artifact(
    cache: &MetadataCache,
    downloader: &Downloader,
    url: &str,
    directory: &Path,
    label: &str,
) -> Result<PathBuf> {
    let file_name = url
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .map(sanitize_file_name)
        .unwrap_or_else(|| "artifact.bin".to_string());
    let destination = directory.join(file_name);
    let (sha1, sha256) = fetch_hashes(cache, url).await;
    downloader
        .download_one(
            &DownloadRequest::new(url, destination.clone())
                .with_sha1(sha1)
                .with_sha256(sha256),
        )
        .await
        .with_context(|| format!("Не удалось скачать {label}"))?;
    Ok(destination)
}

async fn fetch_hashes(cache: &MetadataCache, url: &str) -> (Option<String>, Option<String>) {
    let sha1 = fetch_hash(cache, &format!("{url}.sha1"), 40).await;
    let sha256 = fetch_hash(cache, &format!("{url}.sha256"), 64).await;
    (sha1, sha256)
}

async fn fetch_hash(cache: &MetadataCache, url: &str, length: usize) -> Option<String> {
    let text = cache.get_text(url, IMMUTABLE_TTL, false).await.ok()?;
    let value = text.split_whitespace().next()?.trim().to_ascii_lowercase();
    if value.len() == length && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Some(value)
    } else {
        None
    }
}

fn sanitize_file_name(value: &str) -> String {
    let result: String = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | '+') {
                character
            } else {
                '_'
            }
        })
        .collect();
    if result.is_empty() {
        "artifact.bin".to_string()
    } else {
        result
    }
}

fn ensure_launcher_profiles(target: &Path) -> Result<()> {
    // Forge/NeoForge installers refuse to run without this file. It is written
    // into the instance directory only, never into a shared `.minecraft`.
    let path = target.join("launcher_profiles.json");
    if !path.is_file() {
        util::write_bytes_atomic(&path, br#"{"profiles":{},"settings":{},"version":3}"#)?;
    }
    Ok(())
}

async fn run_official_installer(
    java: &Path,
    installer: &Path,
    target: &Path,
    notice: &Option<LoaderNotice>,
) -> Result<()> {
    use tokio::process::Command;

    let mut command = Command::new(java);
    command
        .arg("-jar")
        .arg(installer)
        .arg("--installClient")
        .arg(target)
        .current_dir(target)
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
        "Запуск установщика: {} -jar {} --installClient {}",
        java.display(),
        installer.display(),
        target.display()
    );
    let mut child = command
        .spawn()
        .with_context(|| format!("Не удалось запустить установщик {}", installer.display()))?;

    let stdout_task = child
        .stdout
        .take()
        .map(|stream| tokio::spawn(read_installer_stream(stream, "stdout")));
    let stderr_task = child
        .stderr
        .take()
        .map(|stream| tokio::spawn(read_installer_stream(stream, "stderr")));

    let status = match tokio::time::timeout(INSTALLER_TIMEOUT, child.wait()).await {
        Ok(result) => result.context("Ошибка ожидания установщика")?,
        Err(_) => {
            let _ = child.kill().await;
            bail!(
                "Установщик не завершился за {} минут",
                INSTALLER_TIMEOUT.as_secs() / 60
            );
        }
    };

    let mut output = Vec::new();
    if let Some(task) = stdout_task {
        if let Ok(lines) = task.await {
            output.extend(lines);
        }
    }
    if let Some(task) = stderr_task {
        if let Ok(lines) = task.await {
            output.extend(lines);
        }
    }
    if let Some(last) = output.last() {
        emit(notice, &format!("Установщик: {last}"));
    }
    if !status.success() {
        let tail = output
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

async fn read_installer_stream<R>(stream: R, prefix: &'static str) -> Vec<String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use std::collections::VecDeque;
    use tokio::io::AsyncBufReadExt;
    let mut reader = tokio::io::BufReader::new(stream);
    let mut collected: VecDeque<String> = VecDeque::with_capacity(400);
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
                log::info!("[installer/{prefix}] {text}");
                if collected.len() == 400 {
                    collected.pop_front();
                }
                collected.push_back(text);
            }
        }
    }
    collected.into_iter().collect()
}

/// Java major needed to load the installer JAR itself. Reading the class file
/// version is metadata-driven and avoids maintaining a table of loader
/// versions; multi-release classes under `META-INF/versions` are ignored.
pub fn installer_java_major(installer: &Path) -> Option<u32> {
    let file = std::fs::File::open(installer).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;
    let mut highest = 0_u16;
    for index in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(index) else {
            continue;
        };
        let name = entry.name().to_string();
        if !name.ends_with(".class")
            || name.starts_with("META-INF/versions/")
            || entry.size() < 8
            || entry.size() > 8 * 1024 * 1024
        {
            continue;
        }
        let mut header = [0_u8; 8];
        if entry.read_exact(&mut header).is_err() {
            continue;
        }
        if header[..4] != [0xCA, 0xFE, 0xBA, 0xBE] {
            continue;
        }
        let major = u16::from_be_bytes([header[6], header[7]]);
        highest = highest.max(major);
    }
    if highest == 0 {
        return None;
    }
    let java = if highest <= 52 {
        8
    } else {
        highest as u32 - 44
    };
    Some(java.max(8))
}

struct InstallerEntries {
    version_json: Result<Option<VersionJson>>,
    legacy_profile: Result<Option<LegacyInstallProfile>>,
}

impl InstallerEntries {
    fn read(path: &Path) -> Result<Self> {
        let version_json = read_zip_json::<VersionJson>(path, "version.json")
            .with_context(|| format!("Не удалось прочитать version.json из {}", path.display()));
        let legacy_profile = read_zip_json::<LegacyInstallProfile>(path, "install_profile.json")
            .with_context(|| {
                format!(
                    "Не удалось прочитать install_profile.json из {}",
                    path.display()
                )
            });
        Ok(Self {
            version_json,
            legacy_profile,
        })
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyInstallProfile {
    #[serde(default)]
    install: Option<LegacyInstall>,
    #[serde(default)]
    version_info: Option<VersionJson>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyInstall {
    #[serde(default)]
    file_path: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    target: String,
    #[serde(default)]
    minecraft: Option<String>,
    #[serde(default)]
    strip_meta: Option<bool>,
}

fn read_zip_json<T: for<'de> Deserialize<'de>>(path: &Path, entry_name: &str) -> Result<Option<T>> {
    let bytes = match read_zip_bytes(path, entry_name)? {
        Some(bytes) => bytes,
        None => return Ok(None),
    };
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .map(Some)
        .with_context(|| format!("Некорректный JSON {entry_name} в {}", path.display()))
}

fn read_zip_bytes(path: &Path, entry_name: &str) -> Result<Option<Vec<u8>>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("Не удалось открыть {}", path.display()))?;
    let mut archive =
        ZipArchive::new(file).with_context(|| format!("Повреждён ZIP-архив {}", path.display()))?;
    let mut entry = match archive.by_name(entry_name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Ошибка ZIP: {entry_name}")),
    };
    if entry.size() > MAX_PROFILE_BYTES {
        bail!("Слишком большой файл {entry_name} в установщике");
    }
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn extract_legacy_universal(
    installer: &Path,
    install: &LegacyInstall,
    libraries_root: &Path,
    profile_id: &str,
) -> Result<()> {
    let file_path = install.file_path.trim().trim_start_matches('/');
    if file_path.is_empty() {
        bail!("В установщике Forge не указан встроенный universal JAR");
    }
    let coordinate = install
        .path
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("В установщике Forge не указаны Maven-координаты"))?;
    let relative = maven_relative_path(coordinate)?;
    let destination = util::safe_join(libraries_root, &relative)?;
    let bytes = read_zip_bytes(installer, file_path)?.ok_or_else(|| {
        anyhow::anyhow!(
            "Установщик не содержит {} (профиль {profile_id})",
            file_path
        )
    })?;
    let mut bytes = bytes;
    if install.strip_meta.unwrap_or(false) {
        bytes = strip_jar_signatures(&bytes)?;
    }
    util::write_bytes_atomic(&destination, &bytes)?;
    log::info!(
        "Извлечён universal JAR Forge {} в {}",
        file_path,
        destination.display()
    );
    Ok(())
}

fn maven_relative_path(coordinate: &str) -> Result<String> {
    let (coordinates, extension) = match coordinate.split_once('@') {
        Some((coordinates, extension)) => (coordinates, extension),
        None => (coordinate, "jar"),
    };
    let parts: Vec<&str> = coordinates.split(':').collect();
    if parts.len() < 3 {
        bail!("Некорректные Maven-координаты: {coordinate}");
    }
    let group_id = parts[0];
    let artifact = parts[1];
    let version = parts[2];
    if group_id.is_empty()
        || artifact.is_empty()
        || version.is_empty()
        || !group_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        || !artifact
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
    {
        bail!("Некорректные Maven-координаты: {coordinate}");
    }
    let group = group_id.replace('.', "/");
    Ok(format!(
        "{group}/{artifact}/{version}/{artifact}-{version}.{extension}"
    ))
}

fn strip_jar_signatures(bytes: &[u8]) -> Result<Vec<u8>> {
    let cursor = std::io::Cursor::new(bytes);
    let mut source = ZipArchive::new(cursor)?;
    let mut output = Vec::new();
    {
        let mut writer = ZipWriter::new(std::io::Cursor::new(&mut output));
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o644);
        for index in 0..source.len() {
            let mut entry = source.by_index(index)?;
            let name = entry.name().to_string();
            if is_signature_entry(&name) || entry.is_dir() {
                continue;
            }
            writer.start_file(name, options)?;
            std::io::copy(&mut entry, &mut writer)?;
        }
        writer.finish()?;
    }
    Ok(output)
}

fn is_signature_entry(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.starts_with("META-INF/")
        && (upper.ends_with(".SF")
            || upper.ends_with(".RSA")
            || upper.ends_with(".DSA")
            || upper.ends_with(".EC"))
}

/// Merge Forge's historical patch archive over the vanilla client JAR.
///
/// Archive entries win over vanilla entries with the same name, which is how
/// Forge 1.1 - 1.5.1 was installed manually. JAR signature files are dropped:
/// the patched archive would otherwise trip Java's signature verification.
pub fn merge_jar_mod(vanilla_jar: &Path, archive: &Path, output: &Path) -> Result<usize> {
    let vanilla = std::fs::File::open(vanilla_jar)
        .with_context(|| format!("Не удалось открыть клиент {}", vanilla_jar.display()))?;
    let mut vanilla_archive = ZipArchive::new(vanilla)
        .with_context(|| format!("Повреждён клиент {}", vanilla_jar.display()))?;
    let patch = std::fs::File::open(archive)
        .with_context(|| format!("Не удалось открыть архив Forge {}", archive.display()))?;
    let mut patch_archive = ZipArchive::new(patch)
        .with_context(|| format!("Повреждён архив Forge {}", archive.display()))?;

    let temp = output.with_extension("jar.tmp");
    if let Some(parent) = temp.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut written = HashSet::new();
    let mut count = 0;
    {
        let file = std::fs::File::create(&temp)
            .with_context(|| format!("Не удалось создать {}", temp.display()))?;
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(0o644);

        for index in 0..patch_archive.len() {
            let mut entry = patch_archive.by_index(index)?;
            let name = entry.name().to_string();
            if entry.is_dir() || is_signature_entry(&name) || name == "META-INF/MANIFEST.MF" {
                continue;
            }
            if !written.insert(name.clone()) {
                continue;
            }
            writer.start_file(name, options)?;
            std::io::copy(&mut entry, &mut writer)?;
            count += 1;
        }
        for index in 0..vanilla_archive.len() {
            let mut entry = vanilla_archive.by_index(index)?;
            let name = entry.name().to_string();
            if entry.is_dir() || is_signature_entry(&name) || written.contains(&name) {
                continue;
            }
            if !written.insert(name.clone()) {
                continue;
            }
            writer.start_file(name, options)?;
            std::io::copy(&mut entry, &mut writer)?;
            count += 1;
        }
        writer
            .finish()
            .context("Не удалось завершить патченный JAR")?;
    }
    drop(patch_archive);
    drop(vanilla_archive);
    if output.exists() {
        std::fs::remove_file(output)
            .with_context(|| format!("Не удалось заменить {}", output.display()))?;
    }
    std::fs::rename(&temp, output)
        .with_context(|| format!("Не удалось переименовать {}", temp.display()))?;
    log::info!(
        "Forge-архив {} объединён с клиентом: {} файлов",
        archive.display(),
        count
    );
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_maven_metadata() {
        let xml = r#"<?xml version="1.0"?><metadata><versioning><versions>
            <version>1.20.1-47.4.29</version>
            <version>26.3-66.1.9</version>
        </versions></versioning></metadata>"#;
        assert_eq!(
            parse_maven_versions(xml),
            vec!["1.20.1-47.4.29", "26.3-66.1.9"]
        );
    }

    #[test]
    fn splits_forge_versions_including_repeated_suffix() {
        assert_eq!(
            split_forge_version("1.20.1-47.4.29"),
            Some(("1.20.1".into(), "47.4.29".into()))
        );
        assert_eq!(
            split_forge_version("1.7.10-10.13.4.1614-1.7.10"),
            Some(("1.7.10".into(), "10.13.4.1614".into()))
        );
        assert_eq!(
            split_forge_version("1.1-1.3.4.29"),
            Some(("1.1".into(), "1.3.4.29".into()))
        );
        assert_eq!(split_forge_version("broken"), None);
    }

    #[test]
    fn normalizes_legacy_underscore_minecraft_ids() {
        assert!(mc_matches("1.7.10_pre4", "1.7.10-pre4"));
        assert!(mc_matches("1.20.1", "1.20.1"));
        assert!(!mc_matches("1.20.1", "1.20.2"));
    }

    #[test]
    fn neoforge_numbering_is_mapped_across_schemes() {
        assert_eq!(
            neoforge_mc_candidates("20.2.88").unwrap(),
            vec!["1.20.2".to_string()]
        );
        assert_eq!(
            neoforge_mc_candidates("20.4.237").unwrap(),
            vec!["1.20.4".to_string()]
        );
        assert_eq!(
            neoforge_mc_candidates("21.0.167").unwrap(),
            vec!["1.21".to_string(), "1.21.0".to_string()]
        );
        assert_eq!(
            neoforge_mc_candidates("21.1.77").unwrap(),
            vec!["1.21.1".to_string()]
        );
        assert_eq!(
            neoforge_mc_candidates("21.10.5").unwrap(),
            vec!["1.21.10".to_string()]
        );
        assert_eq!(
            neoforge_mc_candidates("26.1.0.5").unwrap(),
            vec!["26.1".to_string(), "26.1.0".to_string()]
        );
        assert_eq!(
            neoforge_mc_candidates("26.1.2.126").unwrap(),
            vec!["26.1.2".to_string()]
        );
        assert!(neoforge_mc_candidates("26.1.2.126")
            .unwrap()
            .contains(&"26.1.2".to_string()));
        assert_eq!(
            neoforge_mc_candidates("26.1.0.0-alpha.1+snapshot-4").unwrap(),
            vec!["26.1-snapshot-4".to_string()]
        );
        assert_eq!(
            neoforge_mc_candidates("0.25w14craftmine.3-beta").unwrap(),
            vec!["25w14craftmine".to_string()]
        );
        assert!(neoforge_mc_candidates("garbage").is_none());
    }

    #[test]
    fn rejects_unsafe_artifact_versions() {
        assert!(validate_artifact_version("20.4.237").is_ok());
        assert!(validate_artifact_version("26.1.0.0-alpha.1+snapshot-1").is_ok());
        assert!(validate_artifact_version("../x").is_err());
        assert!(validate_artifact_version("a/b").is_err());
        assert!(validate_artifact_version("").is_err());
    }

    #[test]
    fn sorts_numeric_versions_not_lexicographically() {
        assert_eq!(
            compare_versions("21.1.268", "21.1.77"),
            std::cmp::Ordering::Greater
        );
        assert_eq!(
            compare_versions("21.1.9-beta", "21.1.9"),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_versions("26.1.2.126", "26.1.10.2"),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn promotion_matching_handles_repeated_versions() {
        assert!(forge_build_matches("10.13.4.1614", "10.13.4.1614"));
        assert!(forge_build_matches("10.13.4.1614-1.7.10", "10.13.4.1614"));
        assert!(!forge_build_matches("10.13.4.161", "10.13.4.1614"));
    }

    #[test]
    fn legacy_jar_merge_prefers_patch_entries() {
        let dir = tempfile::tempdir().unwrap();
        let vanilla = dir.path().join("vanilla.jar");
        let patch = dir.path().join("patch.zip");
        let output = dir.path().join("merged.jar");

        let write_zip = |path: &Path, entries: &[(&str, &[u8])]| {
            let file = std::fs::File::create(path).unwrap();
            let mut writer = ZipWriter::new(file);
            for (name, data) in entries {
                writer
                    .start_file(*name, SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        };
        write_zip(
            &vanilla,
            &[
                ("net/minecraft/client/Minecraft.class", b"vanilla"),
                ("META-INF/MANIFEST.MF", b"manifest"),
            ],
        );
        write_zip(
            &patch,
            &[
                ("net/minecraft/client/Minecraft.class", b"forge"),
                ("META-INF/TEST.SF", b"signature"),
                ("cpw/mods/fml/FML.class", b"fml"),
            ],
        );

        merge_jar_mod(&vanilla, &patch, &output).unwrap();
        let file = std::fs::File::open(&output).unwrap();
        let mut archive = ZipArchive::new(file).unwrap();
        let mut text = String::new();
        archive
            .by_name("net/minecraft/client/Minecraft.class")
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, "forge");
        assert!(archive.by_name("cpw/mods/fml/FML.class").is_ok());
        assert!(archive.by_name("META-INF/TEST.SF").is_err());
        assert!(archive.by_name("META-INF/MANIFEST.MF").is_ok());
    }

    #[test]
    fn legacy_maven_paths_are_safe_and_classified() {
        assert_eq!(
            maven_relative_path("net.minecraftforge:forge:1.7.10-10.13.4.1614-1.7.10").unwrap(),
            "net/minecraftforge/forge/1.7.10-10.13.4.1614-1.7.10/forge-1.7.10-10.13.4.1614-1.7.10.jar"
        );
        assert_eq!(
            maven_relative_path("net.neoforged:neoforge:21.1.268").unwrap(),
            "net/neoforged/neoforge/21.1.268/neoforge-21.1.268.jar"
        );
        assert!(maven_relative_path("../../evil:artifact:1").is_err());
        assert!(maven_relative_path("group:artifact:../evil").is_err());
        assert!(maven_relative_path("broken").is_err());
    }

    #[test]
    fn selects_recommended_build_by_default() {
        let build = |version: &str, channel: LoaderChannel| LoaderBuild {
            loader: LoaderKind::Forge,
            mc_version: "1.20.1".into(),
            version: version.into(),
            build: version.into(),
            channel,
            recommended: channel == LoaderChannel::Recommended,
            latest: channel == LoaderChannel::Latest,
            legacy_neoforge_artifact: false,
        };
        let builds = vec![
            build("1.20.1-47.4.29", LoaderChannel::Latest),
            build("1.20.1-47.3.0", LoaderChannel::Recommended),
            build("1.20.1-47.2.0", LoaderChannel::Stable),
        ];
        assert_eq!(default_build(&builds).unwrap().version, "1.20.1-47.3.0");
        assert_eq!(
            select_build(&builds, Some("1.20.1-47.2.0"))
                .unwrap()
                .version,
            "1.20.1-47.2.0"
        );
        assert!(select_build(&builds, Some("1.20.1-1.0.0")).is_err());
    }
}
