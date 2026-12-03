//! Persistent record of Modrinth content installed into one instance.
//!
//! The manifest lives inside the instance (`data/modrinth/installed.json`), so
//! every instance owns exactly one catalogue state. Actual content files stay
//! in the instance game directory (`mods/`, `resourcepacks/`, `shaderpacks/`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::instance_manager::Instance;
use crate::util;

pub const MANIFEST_SCHEMA: u32 = 1;
pub const MANIFEST_DIR: &str = "modrinth";
pub const MANIFEST_FILE: &str = "installed.json";
pub const LOCAL_CACHE_FILE: &str = "local_files.json";
pub const LOCAL_CACHE_SCHEMA: u32 = 2;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstalledManifest {
    pub schema: u32,
    pub entries: BTreeMap<String, InstalledEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstalledEntry {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub project_type: String,
    /// Icon URL returned by Modrinth for the project. Older manifests have no
    /// value here and are enriched from the API by the instance page.
    pub icon_url: Option<String>,
    /// Project-level side support as reported by Modrinth:
    /// `required`, `optional`, `unsupported` or empty for old entries.
    pub client_side: String,
    pub server_side: String,
    /// Version-level environment (`client_only`, `server_only`,
    /// `client_and_server`) when Modrinth provided one.
    pub environment: serde_json::Value,
    pub version_id: String,
    pub version_number: String,
    pub version_name: String,
    pub version_type: String,
    pub filename: String,
    pub relative_path: String,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    pub size: Option<u64>,
    pub published_at: Option<String>,
    pub installed_at: String,
    pub dependencies: Vec<InstalledDependency>,
    pub optional_dependencies: Vec<InstalledDependency>,
    pub incompatible_projects: Vec<String>,
    pub files: Vec<InstalledFile>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstalledDependency {
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub dependency_type: String,
    pub file_name: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct InstalledFile {
    pub path: String,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    pub size: Option<u64>,
}

/// Cache of Modrinth matches for files that exist in an instance but are not
/// tracked by `installed.json` (manual copies, modpack overrides, old installs).
/// Keyed by the instance-relative path and invalidated when size/mtime change.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalFileCache {
    pub schema: u32,
    pub entries: BTreeMap<String, LocalFileCacheEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalFileCacheEntry {
    pub size: u64,
    pub modified_ms: i64,
    pub sha1: Option<String>,
    pub project_id: Option<String>,
    pub icon_url: Option<String>,
    pub client_side: String,
    pub server_side: String,
    pub environment: serde_json::Value,
    /// Version resolved from the file hash. Catalogue detection uses it to
    /// compare the installed build with the latest compatible release without
    /// hashing the same file again. Older caches load with `None`.
    pub version_id: Option<String>,
    pub version_number: Option<String>,
    pub version_name: Option<String>,
    pub version_type: Option<String>,
    pub date_published: Option<String>,
    pub filename: Option<String>,
}

impl InstalledManifest {
    pub fn path(instance: &Instance) -> PathBuf {
        instance.data_dir().join(MANIFEST_DIR).join(MANIFEST_FILE)
    }

    pub fn load(instance: &Instance) -> Result<Self> {
        let path = Self::path(instance);
        if !path.is_file() {
            return Ok(Self {
                schema: MANIFEST_SCHEMA,
                ..Default::default()
            });
        }
        let mut manifest: Self = util::read_json(&path)
            .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
        if manifest.schema == 0 {
            manifest.schema = MANIFEST_SCHEMA;
        }
        Ok(manifest)
    }

    pub fn save(&self, instance: &Instance) -> Result<()> {
        util::write_json_atomic(&Self::path(instance), self)
    }

    pub fn entry(&self, project_id: &str) -> Option<&InstalledEntry> {
        self.entries.get(project_id)
    }

    pub fn contains(&self, project_id: &str) -> bool {
        self.entries.contains_key(project_id)
    }

    pub fn record(&mut self, entry: InstalledEntry) {
        self.schema = MANIFEST_SCHEMA;
        self.entries.insert(entry.project_id.clone(), entry);
    }

    pub fn remove_entry(&mut self, project_id: &str) -> Option<InstalledEntry> {
        self.entries.remove(project_id)
    }

    pub fn iter_present<'a>(
        &'a self,
        instance: &'a Instance,
    ) -> impl Iterator<Item = (&'a String, &'a InstalledEntry, bool)> + 'a {
        let game_dir = instance.game_dir();
        self.entries.iter().map(move |(id, entry)| {
            let present = entry.is_present(&game_dir, false);
            (id, entry, present)
        })
    }
}

impl LocalFileCache {
    pub fn path(instance: &Instance) -> PathBuf {
        instance
            .data_dir()
            .join(MANIFEST_DIR)
            .join(LOCAL_CACHE_FILE)
    }

    pub fn load(instance: &Instance) -> Result<Self> {
        let path = Self::path(instance);
        if !path.is_file() {
            return Ok(Self {
                schema: LOCAL_CACHE_SCHEMA,
                ..Default::default()
            });
        }
        let mut cache: Self = util::read_json(&path)
            .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
        if cache.schema == 0 {
            cache.schema = LOCAL_CACHE_SCHEMA;
        }
        Ok(cache)
    }

    pub fn save(&self, instance: &Instance) -> Result<()> {
        util::write_json_atomic(&Self::path(instance), self)
    }

    pub fn entry(&self, path: &str, size: u64, modified_ms: i64) -> Option<&LocalFileCacheEntry> {
        self.entries
            .get(path)
            .filter(|entry| entry.size == size && entry.modified_ms == modified_ms)
    }

    pub fn prune(&mut self, game_dir: &Path) {
        self.entries.retain(|path, _| {
            util::safe_join(game_dir, path)
                .map(|target| target.is_file())
                .unwrap_or(false)
        });
    }
}

impl InstalledEntry {
    pub fn primary_path(&self, game_dir: &Path) -> Result<PathBuf> {
        let relative = if self.relative_path.trim().is_empty() {
            self.filename.as_str()
        } else {
            self.relative_path.as_str()
        };
        util::safe_join(game_dir, relative)
    }

    pub fn installed_files(&self) -> Vec<&InstalledFile> {
        if self.files.is_empty() {
            Vec::new()
        } else {
            self.files.iter().collect()
        }
    }

    pub fn is_present(&self, game_dir: &Path, verify_hashes: bool) -> bool {
        if self.files.is_empty() {
            let Ok(path) = self.primary_path(game_dir) else {
                return false;
            };
            if verify_hashes {
                util::verify_file_hashes(
                    &path,
                    self.sha1.as_deref(),
                    None,
                    self.sha512.as_deref(),
                    self.size,
                )
            } else {
                path.is_file()
                    && self
                        .size
                        .map(|size| {
                            std::fs::metadata(&path)
                                .map(|metadata| metadata.len() == size)
                                .unwrap_or(false)
                        })
                        .unwrap_or(true)
            }
        } else {
            self.files.iter().all(|file| {
                let Ok(path) = util::safe_join(game_dir, &file.path) else {
                    return false;
                };
                if verify_hashes {
                    util::verify_file_hashes(
                        &path,
                        file.sha1.as_deref(),
                        None,
                        file.sha512.as_deref(),
                        file.size,
                    )
                } else {
                    path.is_file()
                }
            })
        }
    }

    pub fn delete_files(&self, game_dir: &Path) -> Result<()> {
        let paths: Vec<PathBuf> = if self.files.is_empty() {
            vec![self.primary_path(game_dir)?]
        } else {
            self.files
                .iter()
                .map(|file| util::safe_join(game_dir, &file.path))
                .collect::<Result<Vec<_>>>()?
        };
        for path in paths {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Не удалось удалить {}", path.display()))
                }
            }
        }
        Ok(())
    }
}

/// Remove a project and its recorded files from one instance.
pub fn uninstall(instance: &Instance, project_id: &str) -> Result<Option<InstalledEntry>> {
    let mut manifest = InstalledManifest::load(instance)?;
    let Some(entry) = manifest.entry(project_id).cloned() else {
        return Ok(None);
    };
    entry.delete_files(&instance.game_dir())?;
    manifest.remove_entry(project_id);
    manifest.save(instance)?;
    Ok(Some(entry))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_instance() -> (tempfile::TempDir, Instance) {
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::instance_manager::InstanceManager::new(temp.path().to_path_buf());
        let instance = manager
            .create(
                "Modrinth",
                "1.20.1",
                crate::instance_manager::LoaderKind::Fabric,
            )
            .unwrap();
        (temp, instance)
    }

    #[test]
    fn manifest_roundtrip_and_file_removal() {
        let (_temp, instance) = temp_instance();
        let mods = instance.game_dir().join("mods");
        std::fs::create_dir_all(&mods).unwrap();
        let file = mods.join("example.jar");
        std::fs::write(&file, b"jar").unwrap();
        let mut manifest = InstalledManifest::load(&instance).unwrap();
        manifest.record(InstalledEntry {
            project_id: "P".into(),
            title: "Example".into(),
            project_type: "mod".into(),
            version_id: "V".into(),
            version_number: "1.0".into(),
            filename: "example.jar".into(),
            relative_path: "mods/example.jar".into(),
            size: Some(3),
            installed_at: util::now_rfc3339(),
            files: vec![InstalledFile {
                path: "mods/example.jar".into(),
                size: Some(3),
                ..Default::default()
            }],
            ..Default::default()
        });
        manifest.save(&instance).unwrap();
        let loaded = InstalledManifest::load(&instance).unwrap();
        assert!(loaded
            .entry("P")
            .unwrap()
            .is_present(&instance.game_dir(), false));
        let removed = uninstall(&instance, "P").unwrap().unwrap();
        assert_eq!(removed.project_id, "P");
        assert!(!file.exists());
        assert!(!InstalledManifest::load(&instance).unwrap().contains("P"));
    }

    #[test]
    fn legacy_entries_load_without_icon_or_side_metadata() {
        let entry: InstalledEntry =
            serde_json::from_str(r#"{"project_id":"P","title":"Old"}"#).unwrap();
        assert!(entry.icon_url.is_none());
        assert!(entry.client_side.is_empty());
        assert!(entry.server_side.is_empty());
        assert_eq!(entry.environment, serde_json::Value::Null);
    }

    #[test]
    fn legacy_local_cache_entries_load_without_version_metadata() {
        let entry: LocalFileCacheEntry =
            serde_json::from_str(r#"{"size":10,"modified_ms":5,"project_id":"P"}"#).unwrap();
        assert_eq!(entry.size, 10);
        assert_eq!(entry.project_id.as_deref(), Some("P"));
        assert!(entry.version_id.is_none());
        assert!(entry.date_published.is_none());
    }

    #[test]
    fn local_cache_hits_require_matching_size_and_mtime() {
        let mut cache = LocalFileCache::default();
        cache.entries.insert(
            "mods/example.jar".into(),
            LocalFileCacheEntry {
                size: 10,
                modified_ms: 5,
                project_id: Some("P".into()),
                ..Default::default()
            },
        );
        assert!(cache.entry("mods/example.jar", 10, 5).is_some());
        assert!(cache.entry("mods/example.jar", 11, 5).is_none());
        assert!(cache.entry("mods/example.jar", 10, 6).is_none());
    }

    #[test]
    fn local_cache_roundtrips_and_prunes_missing_files() {
        let (_temp, instance) = temp_instance();
        let game_dir = instance.game_dir();
        std::fs::create_dir_all(game_dir.join("mods")).unwrap();
        std::fs::write(game_dir.join("mods/present.jar"), b"jar").unwrap();
        let mut cache = LocalFileCache {
            schema: LOCAL_CACHE_SCHEMA,
            ..Default::default()
        };
        cache.entries.insert(
            "mods/present.jar".into(),
            LocalFileCacheEntry {
                size: 3,
                modified_ms: 1,
                project_id: Some("P".into()),
                ..Default::default()
            },
        );
        cache.entries.insert(
            "mods/missing.jar".into(),
            LocalFileCacheEntry {
                size: 3,
                modified_ms: 1,
                project_id: Some("Q".into()),
                ..Default::default()
            },
        );
        cache.save(&instance).unwrap();
        let mut loaded = LocalFileCache::load(&instance).unwrap();
        assert_eq!(loaded.entries.len(), 2);
        loaded.prune(&game_dir);
        assert!(loaded.entries.contains_key("mods/present.jar"));
        assert!(!loaded.entries.contains_key("mods/missing.jar"));
    }

    #[test]
    fn safe_join_blocks_traversal_in_manifest() {
        let (_temp, instance) = temp_instance();
        let entry = InstalledEntry {
            relative_path: "../outside.jar".into(),
            ..Default::default()
        };
        assert!(entry.primary_path(&instance.game_dir()).is_err());
    }
}
