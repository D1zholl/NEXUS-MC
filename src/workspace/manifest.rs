//! Strict parser and validation for NEXUS Workspace manifest `schema_version: "1.0"`.
//!
//! The server is the authority for paths, sizes and hashes, but a launcher
//! must still reject a malformed or hostile document before touching disk.
//! Consequently every path, URL, hash and loader field is validated here and
//! validation errors abort installation before any file is written.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::instance_manager::LoaderKind;

pub const SCHEMA_VERSION: &str = "1.0";
const MAX_PATH_CHARS: usize = 512;
const MAX_SEGMENT_CHARS: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogBuild {
    pub id: String,
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub category: String,
    pub minecraft: ManifestMinecraft,
    pub loader: ManifestLoader,
    pub java: ManifestJava,
    #[serde(default)]
    pub latest_release: Option<String>,
    #[serde(default)]
    pub latest_release_id: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub file_count: i64,
    #[serde(default)]
    pub total_bytes: i64,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub manifest_url: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogPage {
    #[serde(default)]
    pub builds: Vec<CatalogBuild>,
    #[serde(default)]
    pub count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogRelease {
    pub id: String,
    pub version: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub changelog: String,
    #[serde(default)]
    pub file_count: i64,
    #[serde(default)]
    pub total_bytes: i64,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub is_current: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleasesPage {
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub releases: Vec<CatalogRelease>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceManifest {
    pub schema_version: String,
    pub build: BuildBlock,
    pub minecraft: ManifestMinecraft,
    pub loader: ManifestLoader,
    pub java: ManifestJava,
    #[serde(default)]
    pub icon: Option<IconBlock>,
    pub files: Vec<ManifestFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildBlock {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub release: String,
    #[serde(default)]
    pub changelog: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestMinecraft {
    #[serde(default)]
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestLoader {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestJava {
    pub major: u32,
    pub min: u32,
    #[serde(default)]
    pub notes: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IconBlock {
    pub url: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ManifestFile {
    pub id: String,
    pub path: String,
    pub category: String,
    pub side: String,
    pub required: bool,
    pub size: u64,
    pub sha256: String,
    pub download_url: String,
}

impl ManifestFile {
    pub fn installs_client(&self) -> bool {
        matches!(self.side.as_str(), "client" | "both")
    }

    pub fn category_label(&self) -> &str {
        match self.category.as_str() {
            "mods" => "Моды",
            "config" => "Конфиги",
            "resourcepacks" => "Ресурспаки",
            "shaderpacks" => "Шейдеры",
            "scripts" => "Скрипты",
            "overrides" => "Overrides",
            _ => "Прочее",
        }
    }
}

impl WorkspaceManifest {
    pub fn loader_kind(&self) -> Result<LoaderKind> {
        LoaderKind::parse(&self.loader.kind)
    }

    pub fn client_files(&self) -> impl Iterator<Item = &ManifestFile> {
        self.files.iter().filter(|file| file.installs_client())
    }

    pub fn file_by_path(&self, path: &str) -> Option<&ManifestFile> {
        self.files.iter().find(|file| file.path == path)
    }
}

/// Validate the persisted document before installation or update.
pub fn validate_manifest(manifest: &WorkspaceManifest) -> Result<()> {
    if manifest.schema_version != SCHEMA_VERSION {
        bail!(
            "Неподдерживаемая версия манифеста: {} (ожидается {SCHEMA_VERSION})",
            manifest.schema_version
        );
    }
    validate_uuid(&manifest.build.id).context("build.id в манифесте")?;
    validate_slug(&manifest.build.slug)?;
    if !(2..=96).contains(&manifest.build.name.chars().count()) {
        bail!("Некорректная длина названия сборки в манифесте");
    }
    validate_release_version(&manifest.build.release)?;
    if manifest.minecraft.version.chars().count() > 32 {
        bail!("Слишком длинная версия Minecraft в манифесте");
    }
    let loader = manifest.loader_kind()?;
    if loader != LoaderKind::Vanilla && manifest.loader.version.trim().is_empty() {
        bail!("В манифесте не указана версия загрузчика {loader}");
    }
    if !manifest.loader.version.is_empty() {
        validate_loader_version(&manifest.loader.version)?;
    }
    if !(8..=30).contains(&manifest.java.major) {
        bail!(
            "Некорректная Java {} в манифесте (допустимо 8–30)",
            manifest.java.major
        );
    }
    if !(8..=30).contains(&manifest.java.min) {
        bail!(
            "Некорректная минимальная Java {} в манифесте (допустимо 8–30)",
            manifest.java.min
        );
    }
    if manifest.java.min > manifest.java.major {
        bail!(
            "Манифест требует Java {}, но указывает минимум {}",
            manifest.java.major,
            manifest.java.min
        );
    }
    if let Some(icon) = &manifest.icon {
        validate_sha256(&icon.sha256)?;
        validate_exact_api_path(
            &icon.url,
            &format!("/api/v1/launcher/builds/{}/icon", manifest.build.slug),
            "icon.url",
        )?;
    }
    if manifest.files.len() > 100_000 {
        bail!("Манифест содержит слишком много файлов");
    }
    let mut seen = HashSet::new();
    for file in &manifest.files {
        validate_file(file)?;
        let key = collision_key(&file.path);
        if !seen.insert(key) {
            bail!(
                "Манифест содержит пути, совпадающие без учёта регистра: {}",
                file.path
            );
        }
    }
    Ok(())
}

pub fn validate_file(file: &ManifestFile) -> Result<()> {
    validate_uuid(&file.id).with_context(|| format!("id файла {}", file.path))?;
    validate_relative_path(&file.path)?;
    if !matches!(
        file.category.as_str(),
        "mods" | "config" | "resourcepacks" | "shaderpacks" | "scripts" | "overrides" | "other"
    ) {
        bail!(
            "Неизвестная категория файла {}: {}",
            file.path,
            file.category
        );
    }
    if !matches!(file.side.as_str(), "client" | "server" | "both") {
        bail!("Неизвестная сторона файла {}: {}", file.path, file.side);
    }
    validate_sha256(&file.sha256).with_context(|| format!("sha256 файла {}", file.path))?;
    validate_exact_api_path(
        &file.download_url,
        &format!("/api/v1/launcher/artifacts/{}", file.id),
        "download_url",
    )?;
    Ok(())
}

pub fn validate_uuid(value: &str) -> Result<()> {
    if value.len() != 36 {
        bail!("Ожидается UUID в нижнем регистре");
    }
    let bytes = value.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        let separator = matches!(index, 8 | 13 | 18 | 23);
        if separator {
            if *byte != b'-' {
                bail!("Ожидается UUID в нижнем регистре");
            }
        } else if !matches!(*byte, b'0'..=b'9' | b'a'..=b'f') {
            bail!("Ожидается UUID в нижнем регистре");
        }
    }
    Ok(())
}

pub fn validate_slug(value: &str) -> Result<()> {
    if !(2..=64).contains(&value.len()) {
        bail!("Некорректная длина slug сборки");
    }
    let mut previous_dash = true;
    for character in value.chars() {
        match character {
            'a'..='z' | '0'..='9' => previous_dash = false,
            '-' if !previous_dash => previous_dash = true,
            _ => bail!("Некорректный slug сборки: {value}"),
        }
    }
    if previous_dash {
        bail!("Некорректный slug сборки: {value}");
    }
    Ok(())
}

pub fn validate_release_version(value: &str) -> Result<()> {
    if !(1..=32).contains(&value.len())
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '+' | '-')
        })
    {
        bail!("Некорректная версия релиза: {value}");
    }
    Ok(())
}

fn validate_loader_version(value: &str) -> Result<()> {
    if value.len() > 80
        || !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_')
        })
    {
        bail!("Некорректная версия загрузчика в манифесте: {value}");
    }
    Ok(())
}

pub fn validate_sha256(value: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        bail!("SHA-256 должен состоять из 64 hex-символов в нижнем регистре");
    }
    Ok(())
}

/// A portable relative path as required by the manifest contract.
///
/// Returns the NFC-normalized path segments. Backslashes are rejected rather
/// than normalized because the server already guarantees `/` separators.
pub fn validate_relative_path(path: &str) -> Result<()> {
    if path.is_empty() || path.chars().count() > MAX_PATH_CHARS {
        bail!("Некорректная длина пути: {path:?}");
    }
    if path != path.nfc().collect::<String>() {
        bail!("Путь должен быть в Unicode NFC: {path:?}");
    }
    if path.starts_with('/') || path.starts_with('\\') {
        bail!("Абсолютный путь запрещён: {path:?}");
    }
    if path.contains('\\') {
        bail!("Обратный слэш запрещён в пути: {path:?}");
    }
    if path.contains(':') {
        bail!("ADS и буквы дисков запрещены в пути: {path:?}");
    }
    if path.contains("//") {
        bail!("Пустой сегмент пути запрещён: {path:?}");
    }
    let mut count = 0;
    for segment in path.split('/') {
        count += 1;
        validate_segment(segment).with_context(|| format!("Сегмент пути файла {path:?}"))?;
    }
    if count == 0 {
        bail!("Пустой путь запрещён");
    }
    Ok(())
}

fn validate_segment(segment: &str) -> Result<()> {
    if segment.is_empty() {
        bail!("Пустой сегмент");
    }
    if segment.chars().count() > MAX_SEGMENT_CHARS {
        bail!("Сегмент длиннее {MAX_SEGMENT_CHARS} символов");
    }
    if segment == "." || segment == ".." {
        bail!("Сегменты . и .. запрещены");
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        bail!("Сегмент не может заканчиваться точкой или пробелом");
    }
    if segment
        .chars()
        .any(|character| character.is_control() || "<>:\"|?*".contains(character))
    {
        bail!("Сегмент содержит запрещённые Windows символы");
    }
    let base = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end()
        .to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        bail!("Зарезервированное имя Windows: {segment}");
    }
    Ok(())
}

pub fn collision_key(path: &str) -> String {
    path.nfc().collect::<String>().to_lowercase()
}

/// Join a validated manifest path to an instance directory.
///
/// The returned path is still checked for reparse points by the installer; this
/// function only guarantees lexical containment.
pub fn join_relative(root: &Path, relative: &str) -> Result<PathBuf> {
    validate_relative_path(relative)?;
    let mut result = root.to_path_buf();
    for segment in relative.split('/') {
        result.push(segment);
    }
    Ok(result)
}

/// Restrict a server-provided relative URL to the exact endpoint shape.
///
/// Absolute URLs, schemes, network-path references and query/fragment parts are
/// rejected. This is also the gate that prevents sending the launcher token to
/// an arbitrary host.
pub fn validate_exact_api_path(value: &str, expected: &str, field: &str) -> Result<()> {
    if value != expected {
        bail!("Некорректный {field}: ожидается относительный путь {expected}");
    }
    if !value.starts_with("/api/")
        || value.starts_with("//")
        || value.contains('\\')
        || value.contains('?')
        || value.contains('#')
        || value.contains("..")
    {
        bail!("Некорректный {field}: {value}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> ManifestFile {
        ManifestFile {
            id: "11111111-1111-4111-8111-111111111111".into(),
            path: path.into(),
            category: "mods".into(),
            side: "both".into(),
            required: true,
            size: 1,
            sha256: "a".repeat(64),
            download_url: "/api/v1/launcher/artifacts/11111111-1111-4111-8111-111111111111".into(),
        }
    }

    #[test]
    fn accepts_nested_portable_paths() {
        validate_relative_path("config/create/quests.json").unwrap();
        validate_relative_path("mods/Мод.jar").unwrap();
    }

    #[test]
    fn rejects_windows_escape_and_reserved_paths() {
        for path in [
            "../evil.jar",
            "mods/../../evil.jar",
            "/abs.jar",
            "C:/x.jar",
            "mods\\x.jar",
            "//server/share/x.jar",
            "mods/a.jar:stream",
            "CON",
            "config/NUL.txt",
            "mods/ends.",
            "mods/ends ",
            "mods/a?b.jar",
            "mods//x.jar",
        ] {
            assert!(validate_relative_path(path).is_err(), "accepted {path}");
        }
    }

    #[test]
    fn detects_case_insensitive_collisions() {
        let manifest = WorkspaceManifest {
            schema_version: "1.0".into(),
            build: BuildBlock {
                id: "11111111-1111-4111-8111-111111111111".into(),
                slug: "demo-pack".into(),
                name: "Demo pack".into(),
                release: "1.0.0".into(),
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
            files: vec![file("Mods/A.jar"), file("mods/a.jar")],
        };
        assert!(validate_manifest(&manifest).is_err());
    }

    #[test]
    fn validates_full_manifest_contract() {
        let mut manifest = WorkspaceManifest {
            schema_version: "1.0".into(),
            build: BuildBlock {
                id: "11111111-1111-4111-8111-111111111111".into(),
                slug: "demo-pack".into(),
                name: "Demo pack".into(),
                release: "1.0.0".into(),
                changelog: "test".into(),
            },
            minecraft: ManifestMinecraft {
                version: "1.20.1".into(),
            },
            loader: ManifestLoader {
                kind: "fabric".into(),
                version: "0.16.9".into(),
            },
            java: ManifestJava {
                major: 21,
                min: 17,
                notes: String::new(),
            },
            icon: Some(IconBlock {
                url: "/api/v1/launcher/builds/demo-pack/icon".into(),
                sha256: "b".repeat(64),
            }),
            files: vec![file("mods/a.jar")],
        };
        validate_manifest(&manifest).unwrap();
        manifest.files[0].download_url = "https://evil.example/a.jar".into();
        assert!(validate_manifest(&manifest).is_err());
        manifest.files[0].download_url =
            "/api/v1/launcher/artifacts/11111111-1111-4111-8111-111111111111".into();
        manifest.java.min = 22;
        assert!(validate_manifest(&manifest).is_err());
    }
}
