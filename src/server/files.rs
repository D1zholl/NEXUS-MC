//! Sandboxed server file manager.
//!
//! Every path coming from the web UI is resolved inside one server directory.
//! Traversal (`..`), absolute/drive paths, Windows device names, symlinks and
//! NTFS reparse points are rejected before any filesystem operation runs.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use base64::Engine;
use serde::Serialize;

use crate::util;

pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_WRITE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;
const PROTECTED_FILES: [&str; 3] = [
    "server.json",
    ".server-installed.json",
    "nexus-modrinth.json",
];

#[derive(Clone, Debug, Serialize)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: i64,
    pub is_symlink: bool,
    pub is_text: bool,
    pub extension: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct FileContent {
    pub path: String,
    pub content: String,
    pub size: u64,
    pub modified_ms: i64,
    pub language: String,
    pub truncated: bool,
}

fn canonical_root(root: &Path) -> Result<PathBuf> {
    std::fs::canonicalize(root)
        .with_context(|| format!("Не удалось разрешить каталог сервера {}", root.display()))
}

fn is_reparse_point(path: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn invalid_component(component: &str) -> bool {
    if component.is_empty() || component == "." || component == ".." {
        return true;
    }
    if component
        .chars()
        .any(|character| character.is_control() || "<>:\"/\\|?*".contains(character))
    {
        return true;
    }
    if component.ends_with(' ') || component.ends_with('.') {
        return true;
    }
    let base = component
        .split('.')
        .next()
        .unwrap_or(component)
        .to_ascii_uppercase();
    matches!(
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
    )
}

/// Convert a UI relative path (always `/` separated) into a safe absolute path.
pub fn resolve(root: &Path, relative: &str) -> Result<PathBuf> {
    let root = canonical_root(root)?;
    to_relative(relative)?;
    let mut target = root.clone();
    for component in relative.replace('\\', "/").split('/') {
        if component.is_empty() {
            continue;
        }
        target.push(component);
        if target.exists() && is_reparse_point(&target) {
            bail!(
                "Символические ссылки и точки повторной обработки запрещены: {}",
                relative
            );
        }
    }

    // Verify the nearest existing ancestor resolves inside the server root.
    let mut ancestor = target.clone();
    while !ancestor.exists() {
        if !ancestor.pop() {
            break;
        }
    }
    if ancestor.exists() {
        let canonical = std::fs::canonicalize(&ancestor)
            .with_context(|| format!("Не удалось разрешить {}", ancestor.display()))?;
        if !canonical.starts_with(&root) {
            bail!("Путь выходит за пределы каталога сервера: {relative}");
        }
    }
    if target.exists() {
        let canonical = std::fs::canonicalize(&target)
            .with_context(|| format!("Не удалось разрешить {}", target.display()))?;
        if !canonical.starts_with(&root) {
            bail!("Путь выходит за пределы каталога сервера: {relative}");
        }
    }
    Ok(target)
}

fn to_relative(relative: &str) -> Result<String> {
    let normalized = relative.replace('\\', "/");
    if normalized.contains('\0') {
        bail!("Путь содержит недопустимый символ");
    }
    if normalized.starts_with('/') || normalized.starts_with("//") {
        bail!("Абсолютные пути запрещены");
    }
    if normalized.len() >= 2 && normalized.as_bytes()[1] == b':' {
        bail!("Пути с буквой диска запрещены");
    }
    for component in normalized.split('/') {
        if component.is_empty() {
            continue;
        }
        if invalid_component(component) {
            bail!("Недопустимый элемент пути: {component}");
        }
    }
    Ok(normalized)
}

fn relative_string(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn modified_ms(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn text_extension(extension: &str) -> bool {
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "txt"
            | "properties"
            | "json"
            | "json5"
            | "yml"
            | "yaml"
            | "toml"
            | "conf"
            | "cfg"
            | "ini"
            | "log"
            | "md"
            | "mcmeta"
            | "mcfunction"
            | "sh"
            | "bat"
            | "cmd"
            | "xml"
            | "csv"
            | "tsv"
            | "html"
            | "css"
            | "js"
            | "ts"
            | "java"
            | "kt"
            | "gradle"
            | "env"
            | "gitignore"
            | "editorconfig"
    )
}

fn is_text_file(path: &Path, size: u64) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if name.eq_ignore_ascii_case("eula.txt")
        || name.eq_ignore_ascii_case("server.properties")
        || name.eq_ignore_ascii_case("run.bat")
        || name.eq_ignore_ascii_case("run.sh")
        || name.eq_ignore_ascii_case("user_jvm_args.txt")
        || name.eq_ignore_ascii_case("banned-ips.json")
        || name.eq_ignore_ascii_case("banned-players.json")
        || name.eq_ignore_ascii_case("ops.json")
        || name.eq_ignore_ascii_case("whitelist.json")
        || name.eq_ignore_ascii_case("usercache.json")
    {
        return true;
    }
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    text_extension(extension) && size <= MAX_TEXT_BYTES
}

pub fn language_for(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if name.eq_ignore_ascii_case("server.properties") || name.ends_with(".properties") {
        return "properties".to_string();
    }
    if name.eq_ignore_ascii_case("eula.txt") {
        return "properties".to_string();
    }
    match path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "json" | "json5" | "mcmeta" => "json",
        "yml" | "yaml" => "yaml",
        "toml" => "toml",
        "xml" => "xml",
        "html" => "html",
        "css" => "css",
        "js" => "javascript",
        "ts" => "typescript",
        "java" | "kt" => "java",
        "md" => "markdown",
        "log" => "log",
        "bat" | "cmd" | "sh" => "shell",
        "ini" | "cfg" | "conf" => "ini",
        _ => "text",
    }
    .to_string()
}

pub fn list(root: &Path, relative: &str) -> Result<Vec<FileEntry>> {
    let root_canon = canonical_root(root)?;
    let dir = resolve(root, relative)?;
    if is_reparse_point(&dir) {
        bail!("Ссылки запрещены");
    }
    let metadata = std::fs::metadata(&dir)
        .with_context(|| format!("Не удалось прочитать {}", dir.display()))?;
    if !metadata.is_dir() {
        bail!("Это не папка");
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&dir)
        .with_context(|| format!("Не удалось прочитать {}", dir.display()))?
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                log::warn!("Пропущен файл: {error}");
                continue;
            }
        };
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let link = is_reparse_point(&path);
        let is_dir = metadata.is_dir() && !link;
        let size = if is_dir { 0 } else { metadata.len() };
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        entries.push(FileEntry {
            name: name.to_string(),
            path: relative_string(&root_canon, &path),
            is_dir,
            size,
            modified_ms: modified_ms(&metadata),
            is_symlink: link,
            is_text: !is_dir && !link && is_text_file(&path, size),
            extension,
        });
    }
    entries.sort_by(|left, right| {
        right
            .is_dir
            .cmp(&left.is_dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });
    Ok(entries)
}

pub fn read_text(root: &Path, relative: &str) -> Result<FileContent> {
    let path = resolve(root, relative)?;
    if is_reparse_point(&path) {
        bail!("Ссылки запрещены");
    }
    let metadata = std::fs::metadata(&path)
        .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
    if !metadata.is_file() {
        bail!("Это не файл");
    }
    let size = metadata.len();
    if size > MAX_TEXT_BYTES {
        bail!(
            "Файл слишком большой для редактора ({} > {})",
            util::format_bytes(size),
            util::format_bytes(MAX_TEXT_BYTES)
        );
    }
    let mut file = std::fs::File::open(&path)?;
    let mut bytes = Vec::with_capacity(size as usize);
    file.read_to_end(&mut bytes)?;
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        bail!("Файл выглядит бинарным и не может быть открыт в редакторе");
    }
    let mut text = String::from_utf8(bytes).context("Файл не в кодировке UTF-8")?;
    if text.starts_with('\u{feff}') {
        text.remove(0);
    }
    Ok(FileContent {
        path: relative_string(&canonical_root(root)?, &path),
        language: language_for(&path),
        content: text,
        size,
        modified_ms: modified_ms(&metadata),
        truncated: false,
    })
}

pub fn write_text(root: &Path, relative: &str, content: &str) -> Result<()> {
    let path = resolve(root, relative)?;
    if is_reparse_point(&path) {
        bail!("Ссылки запрещены");
    }
    if content.len() as u64 > MAX_WRITE_BYTES {
        bail!("Файл слишком большой для сохранения");
    }
    if let Ok(metadata) = std::fs::symlink_metadata(&path) {
        if metadata.is_dir() {
            bail!("Нельзя записать текст в папку");
        }
        if is_reparse_point(&path) {
            bail!("Ссылки запрещены");
        }
    }
    util::write_bytes_atomic(&path, content.as_bytes())
}

pub fn create(root: &Path, relative: &str, kind: &str) -> Result<()> {
    let path = resolve(root, relative)?;
    if path == canonical_root(root)? {
        bail!("Нельзя создать элемент с пустым именем");
    }
    if path.exists() {
        bail!("Файл или папка уже существует");
    }
    match kind {
        "dir" => std::fs::create_dir_all(&path)?,
        "file" => {
            let parent = path.parent().context("Некорректный путь")?;
            std::fs::create_dir_all(parent)?;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
        }
        other => bail!("Неизвестный тип: {other}"),
    }
    Ok(())
}

fn ensure_not_protected(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if PROTECTED_FILES
        .iter()
        .any(|protected| name.eq_ignore_ascii_case(protected))
    {
        bail!("Этот служебный файл нельзя изменять через файловый менеджер");
    }
    Ok(())
}

pub fn rename(root: &Path, from: &str, to: &str) -> Result<()> {
    let source = resolve(root, from)?;
    let target = resolve(root, to)?;
    if source == canonical_root(root)? || target == canonical_root(root)? {
        bail!("Нельзя переименовать корень сервера");
    }
    ensure_not_protected(&source)?;
    if !source.exists() {
        bail!("Исходный файл не найден");
    }
    if target.exists() {
        bail!("Файл или папка с таким именем уже существует");
    }
    let parent = target.parent().context("Некорректный путь")?;
    std::fs::create_dir_all(parent)?;
    std::fs::rename(&source, &target)
        .with_context(|| format!("Не удалось переименовать {} в {}", from, to))
}

pub fn delete(root: &Path, relative: &str) -> Result<()> {
    let path = resolve(root, relative)?;
    if path == canonical_root(root)? {
        bail!("Нельзя удалить корень сервера");
    }
    ensure_not_protected(&path)?;
    if is_reparse_point(&path) {
        std::fs::remove_file(&path)?;
        return Ok(());
    }
    let metadata = std::fs::symlink_metadata(&path)?;
    if metadata.is_dir() {
        std::fs::remove_dir_all(&path)?;
    } else {
        std::fs::remove_file(&path)?;
    }
    Ok(())
}

/// Upload a base64 payload from the browser. The file name is always a single
/// sanitized component, so an upload can never overwrite a parent directory.
pub fn upload(root: &Path, directory: &str, name: &str, data_base64: &str) -> Result<String> {
    if invalid_component(name) {
        bail!("Недопустимое имя файла");
    }
    let directory = directory.trim_matches('/');
    let relative = if directory.is_empty() {
        name.to_string()
    } else {
        format!("{directory}/{name}")
    };
    let path = resolve(root, &relative)?;
    if path.exists() {
        bail!("Файл уже существует");
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_base64)
        .context("Некорректные данные загрузки")?;
    if bytes.len() as u64 > MAX_UPLOAD_BYTES {
        bail!(
            "Файл слишком большой (максимум {})",
            util::format_bytes(MAX_UPLOAD_BYTES)
        );
    }
    util::write_bytes_atomic(&path, &bytes)?;
    Ok(relative)
}

/// Copy a file to the user's Downloads folder. Folders are zipped first.
pub fn export(root: &Path, relative: &str, server_name: &str) -> Result<PathBuf> {
    let source = resolve(root, relative)?;
    if !source.exists() {
        bail!("Файл не найден");
    }
    let downloads = dirs::download_dir()
        .or_else(dirs::home_dir)
        .context("Не удалось найти папку загрузок")?;
    let base = downloads.join("NexusMC").join(server_name);
    let safe_relative = to_relative(relative)?;
    let mut destination = base.join(safe_relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    let metadata = std::fs::symlink_metadata(&source)?;
    if metadata.is_dir() {
        destination.set_extension("zip");
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut counter = 1;
    while destination.exists() {
        let stem = destination
            .file_stem()
            .map(|value| value.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".to_string());
        let extension = destination
            .extension()
            .map(|value| format!(".{}", value.to_string_lossy()))
            .unwrap_or_default();
        destination.set_file_name(format!("{stem} ({counter}){extension}"));
        counter += 1;
    }
    if metadata.is_dir() {
        zip_directory(&source, &destination)?;
    } else {
        std::fs::copy(&source, &destination)?;
    }
    Ok(destination)
}

fn zip_directory(source: &Path, destination: &Path) -> Result<()> {
    let file = std::fs::File::create(destination)?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut stack = vec![source.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)?.flatten() {
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() {
                continue;
            }
            let relative = path
                .strip_prefix(source)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if metadata.is_dir() {
                zip.add_directory(format!("{relative}/"), options)?;
                stack.push(path);
            } else if metadata.is_file() {
                zip.start_file(relative, options)?;
                let mut input = std::fs::File::open(&path)?;
                std::io::copy(&mut input, &mut zip)?;
            }
        }
    }
    zip.finish()?;
    Ok(())
}

pub fn dir_size(path: &Path) -> u64 {
    if let Ok(metadata) = std::fs::symlink_metadata(path) {
        if metadata.is_file() {
            return metadata.len();
        }
    }
    let mut total = 0_u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

/// Parse a `server.properties` file without reordering unrelated lines.
pub fn read_properties(path: &Path) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return result;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            result.insert(key.trim().to_string(), value.trim().to_string());
        }
    }
    result
}

pub fn set_property(path: &Path, key: &str, value: &str) -> Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut found = false;
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with('#')
            && !trimmed.starts_with('!')
            && trimmed
                .split_once('=')
                .map(|(name, _)| name.trim() == key)
                .unwrap_or(false)
        {
            lines.push(format!("{key}={value}"));
            found = true;
        } else {
            lines.push(line.to_string());
        }
    }
    if !found {
        lines.push(format!("{key}={value}"));
    }
    let mut output = lines.join("\n");
    output.push('\n');
    util::write_bytes_atomic(path, output.as_bytes())
}

pub fn level_name(root: &Path) -> Option<String> {
    let value = read_properties(&root.join("server.properties"))
        .get("level-name")
        .cloned()?;
    let value = value.trim();
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', ':'])
        || value.chars().any(|character| character.is_control())
    {
        return None;
    }
    Some(value.to_string())
}

pub fn eula_accepted(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("eula.txt")) else {
        return false;
    };
    text.lines().any(|line| {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with('!') {
            return false;
        }
        line.split_once('=')
            .map(|(key, value)| {
                key.trim().eq_ignore_ascii_case("eula") && value.trim().eq_ignore_ascii_case("true")
            })
            .unwrap_or(false)
    })
}

/// Called only from an explicit user confirmation in the UI.
pub fn accept_eula(root: &Path) -> Result<()> {
    let path = root.join("eula.txt");
    let text = format!(
        "# Согласие с EULA Minecraft подтверждено пользователем {} через NEXUS MC.\n\
         # https://aka.ms/MinecraftEULA\n\
         eula=true\n",
        util::now_rfc3339()
    );
    util::write_bytes_atomic(&path, text.as_bytes())
}

pub fn ensure_server_properties(root: &Path, port: u16) -> Result<()> {
    let path = root.join("server.properties");
    if !path.exists() {
        let defaults = format!(
            "#Minecraft server properties\n\
             #Generated by NEXUS MC\n\
             server-port={port}\n\
             motd=A Minecraft Server\n\
             online-mode=true\n\
             max-players=20\n\
             level-name=world\n\
             view-distance=10\n\
             simulation-distance=10\n\
             enable-command-block=false\n\
             white-list=false\n"
        );
        util::write_bytes_atomic(&path, defaults.as_bytes())?;
        return Ok(());
    }
    let properties = read_properties(&path);
    if properties
        .get("server-port")
        .map(|value| value.trim() != port.to_string())
        .unwrap_or(true)
    {
        set_property(&path, "server-port", &port.to_string())?;
    }
    Ok(())
}

/// Zip the active world (and `_nether` / `_the_end` companions) before a core
/// update. Returns the archive path when something was backed up.
pub fn backup_world(root: &Path) -> Result<Option<PathBuf>> {
    let level = level_name(root).unwrap_or_else(|| "world".to_string());
    let mut sources = Vec::new();
    for candidate in [
        root.join(&level),
        root.join(format!("{level}_nether")),
        root.join(format!("{level}_the_end")),
    ] {
        if candidate.is_dir() && !is_reparse_point(&candidate) {
            sources.push(candidate);
        }
    }
    if sources.is_empty() {
        return Ok(None);
    }
    let backups = root.join("backups");
    std::fs::create_dir_all(&backups)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut archive_path = backups.join(format!("world-{stamp}.zip"));
    let mut counter = 1;
    while archive_path.exists() {
        archive_path = backups.join(format!("world-{stamp}-{counter}.zip"));
        counter += 1;
    }
    let file = std::fs::File::create(&archive_path)?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for source in &sources {
        let prefix = source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let mut stack = vec![source.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)?.flatten() {
                let path = entry.path();
                let metadata = std::fs::symlink_metadata(&path)?;
                if metadata.file_type().is_symlink() {
                    continue;
                }
                let relative = path.strip_prefix(source).unwrap_or(&path);
                let archive_name =
                    format!("{prefix}/{}", relative.to_string_lossy().replace('\\', "/"));
                if metadata.is_dir() {
                    zip.add_directory(format!("{archive_name}/"), options)?;
                    stack.push(path);
                } else if metadata.is_file() {
                    zip.start_file(archive_name, options)?;
                    let mut input = std::fs::File::open(&path)?;
                    std::io::copy(&mut input, &mut zip)?;
                }
            }
        }
    }
    zip.finish()?;
    let size = std::fs::metadata(&archive_path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    log::info!(
        "Резервная копия мира создана: {} ({})",
        archive_path.display(),
        util::format_bytes(size)
    );
    Ok(Some(archive_path))
}

/// Convert a relative path into a safe zip entry name (defensive helper).
pub fn sanitize_archive_name(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_control() || "<>:\"|?*".contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_server() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("Server");
        std::fs::create_dir_all(root.join("world")).unwrap();
        std::fs::write(root.join("world/level.dat"), b"data").unwrap();
        std::fs::write(
            root.join("server.properties"),
            b"level-name=world\nserver-port=25565\n",
        )
        .unwrap();
        (temp, root)
    }

    #[test]
    fn rejects_traversal_absolute_and_device_paths() {
        let (_temp, root) = temp_server();
        assert!(resolve(&root, "").is_ok());
        assert!(resolve(&root, "world/level.dat").is_ok());
        for bad in [
            "../escape",
            "world/../../escape",
            "/etc/passwd",
            "C:/Windows/win.ini",
            "\\\\server\\share",
            "world//..\\escape",
            "CON",
            "world/NUL.txt",
            "a\0b",
        ] {
            assert!(
                resolve(&root, bad).is_err(),
                "path should be rejected: {bad}"
            );
        }
    }

    #[test]
    fn file_operations_stay_inside_the_server() {
        let (_temp, root) = temp_server();
        assert!(read_text(&root, "server.properties")
            .unwrap()
            .content
            .contains("level-name"));
        write_text(&root, "config/new.yml", "a: 1\n").unwrap();
        assert_eq!(
            read_text(&root, "config/new.yml").unwrap().content,
            "a: 1\n"
        );
        create(&root, "plugins", "dir").unwrap();
        rename(&root, "config/new.yml", "config/renamed.yml").unwrap();
        delete(&root, "config/renamed.yml").unwrap();
        assert!(read_text(&root, "config/renamed.yml").is_err());
        assert!(delete(&root, "server.json").is_err());
    }

    #[test]
    fn properties_and_eula_helpers_are_conservative() {
        let (_temp, root) = temp_server();
        assert_eq!(level_name(&root).as_deref(), Some("world"));
        assert!(!eula_accepted(&root));
        ensure_server_properties(&root, 25999).unwrap();
        let properties = read_properties(&root.join("server.properties"));
        assert_eq!(
            properties.get("server-port").map(String::as_str),
            Some("25999")
        );
        accept_eula(&root).unwrap();
        assert!(eula_accepted(&root));
    }

    #[test]
    fn world_backup_creates_a_zip() {
        let (_temp, root) = temp_server();
        let backup = backup_world(&root).unwrap().expect("backup");
        assert!(backup.is_file());
        assert!(backup.extension().unwrap().eq_ignore_ascii_case("zip"));
        assert!(dir_size(&backup) > 0);
    }
}
