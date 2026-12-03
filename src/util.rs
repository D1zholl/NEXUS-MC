use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|value| value.with_timezone(&Utc))
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let file =
        File::open(path).with_context(|| format!("Не удалось открыть {}", path.display()))?;
    serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("Некорректный JSON в {}", path.display()))
}

pub fn write_json_atomic<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).context("Не удалось сериализовать JSON")?;
    write_bytes_atomic(path, &bytes)
}

pub fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    // Concurrent install tasks can publish metadata into the same cache.
    // Serialize the replace step so two writers never remove each other's file.
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Не удалось создать каталог {}", parent.display()))?;
    }
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = path.with_extension(format!("tmp-{}-{unique}", std::process::id()));
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&temp)
            .with_context(|| format!("Не удалось создать временный файл {}", temp.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("Не удалось записать {}", temp.display()))?;
        file.sync_all().ok();
    }
    if let Err(first_error) = std::fs::rename(&temp, path) {
        // Windows can refuse to replace an existing file in rare cases.
        if path.exists() {
            std::fs::remove_file(path).with_context(|| {
                format!("Не удалось заменить существующий файл {}", path.display())
            })?;
            std::fs::rename(&temp, path).with_context(|| {
                format!(
                    "Не удалось переименовать {} в {} (первая ошибка: {first_error})",
                    temp.display(),
                    path.display()
                )
            })?;
        } else {
            let _ = std::fs::remove_file(&temp);
            return Err(first_error).with_context(|| {
                format!(
                    "Не удалось переименовать {} в {}",
                    temp.display(),
                    path.display()
                )
            });
        }
    }
    Ok(())
}

pub fn hash_file_sha1(path: &Path) -> Result<String> {
    hash_file::<Sha1>(path)
}

pub fn hash_file_sha256(path: &Path) -> Result<String> {
    hash_file::<Sha256>(path)
}

pub fn hash_file_sha512(path: &Path) -> Result<String> {
    hash_file::<Sha512>(path)
}

fn hash_file<D: Digest + Default>(path: &Path) -> Result<String> {
    let file =
        File::open(path).with_context(|| format!("Не удалось открыть {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut hasher = D::default();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn verify_file(
    path: &Path,
    sha1: Option<&str>,
    sha256: Option<&str>,
    size: Option<u64>,
) -> bool {
    verify_file_hashes(path, sha1, sha256, None, size)
}

/// Verify any combination of the hashes published by a metadata source.
/// Modrinth publishes SHA-512 alongside SHA-1; checking the strongest present
/// hash protects mod downloads exactly like Mojang's SHA-1/SHA-256 checks.
pub fn verify_file_hashes(
    path: &Path,
    sha1: Option<&str>,
    sha256: Option<&str>,
    sha512: Option<&str>,
    size: Option<u64>,
) -> bool {
    verify_file_all(path, sha1, sha256, sha512, None, size)
}

/// Same as [`verify_file_hashes`] but also supports the MD5 checksums published
/// by Purpur's build API.
pub fn verify_file_all(
    path: &Path,
    sha1: Option<&str>,
    sha256: Option<&str>,
    sha512: Option<&str>,
    md5: Option<&str>,
    size: Option<u64>,
) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    if let Some(expected) = size {
        if metadata.len() != expected {
            return false;
        }
    }
    if sha1.is_none() && sha256.is_none() && sha512.is_none() && md5.is_none() {
        return true;
    }
    if let Some(expected) = sha512 {
        match hash_file_sha512(path) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected) => {}
            _ => return false,
        }
    }
    if let Some(expected) = sha256 {
        match hash_file_sha256(path) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected) => {}
            _ => return false,
        }
    }
    if let Some(expected) = sha1 {
        match hash_file_sha1(path) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected) => {}
            _ => return false,
        }
    }
    if let Some(expected) = md5 {
        match hash_file_md5(path) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected) => {}
            _ => return false,
        }
    }
    true
}

pub fn hash_file_md5(path: &Path) -> Result<String> {
    use md5::{Digest, Md5};
    let file =
        File::open(path).with_context(|| format!("Не удалось открыть {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut hasher = Md5::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Join metadata-controlled relative paths without allowing traversal outside
/// the destination directory. Metadata is public, but a compromised mirror
/// must not be able to write arbitrary files.
pub fn safe_join(root: &Path, relative: &str) -> Result<PathBuf> {
    let normalized = relative.replace('\\', "/");
    if normalized.starts_with('/') || normalized.contains(':') {
        anyhow::bail!("Небезопасный абсолютный путь в метаданных: {relative}");
    }
    let mut result = root.to_path_buf();
    for component in normalized.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            anyhow::bail!("Небезопасный путь в метаданных: {relative}");
        }
        result.push(component);
    }
    if result == root {
        anyhow::bail!("Пустой путь в метаданных");
    }
    Ok(result)
}

pub fn unique_case_insensitive_path(root: &Path, name: &str) -> Option<PathBuf> {
    let wanted = name.to_lowercase();
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let entry_name = entry.file_name().to_string_lossy().to_lowercase();
        if entry_name == wanted {
            return Some(entry.path());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_formatting_is_readable() {
        assert_eq!(format_bytes(999), "999 Б");
        assert_eq!(format_bytes(1024), "1.0 КиБ");
    }

    #[test]
    fn sha512_verification_matches_modrinth_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mod.jar");
        std::fs::write(&path, b"modrinth-payload").unwrap();
        let sha512 = hash_file_sha512(&path).unwrap();
        let sha1 = hash_file_sha1(&path).unwrap();
        assert!(verify_file_hashes(
            &path,
            Some(&sha1),
            None,
            Some(&sha512),
            Some(16)
        ));
        assert!(!verify_file_hashes(
            &path,
            None,
            None,
            Some(&"00".repeat(64)),
            None
        ));
    }

    #[test]
    fn atomic_json_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.json");
        let value = serde_json::json!({"hello": "мир", "n": 3});
        write_json_atomic(&path, &value).unwrap();
        let read: serde_json::Value = read_json(&path).unwrap();
        assert_eq!(value, read);
        // A second write must replace the file.
        write_json_atomic(&path, &serde_json::json!({"ok": true})).unwrap();
        let read: serde_json::Value = read_json(&path).unwrap();
        assert_eq!(read["ok"], true);
    }
}
