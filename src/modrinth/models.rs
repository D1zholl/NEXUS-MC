//! Serialized Modrinth API v2 payloads.
//!
//! Modrinth adds fields without warning and occasionally returns `null` for
//! optional values, so every struct is tolerant: missing fields become empty
//! collections and optional values stay optional. Nothing in this module is
//! invented - field names match the official v2 responses.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROJECT_MOD: &str = "mod";
pub const PROJECT_MODPACK: &str = "modpack";
pub const PROJECT_RESOURCEPACK: &str = "resourcepack";
pub const PROJECT_SHADER: &str = "shader";
pub const PROJECT_PLUGIN: &str = "plugin";
pub const PROJECT_DATAPACK: &str = "datapack";

pub const DEPENDENCY_REQUIRED: &str = "required";
pub const DEPENDENCY_OPTIONAL: &str = "optional";
pub const DEPENDENCY_INCOMPATIBLE: &str = "incompatible";
pub const DEPENDENCY_EMBEDDED: &str = "embedded";

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub hits: Vec<SearchHit>,
    #[serde(default)]
    pub offset: u64,
    #[serde(default)]
    pub limit: u64,
    #[serde(default)]
    pub total_hits: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SearchHit {
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub project_type: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub display_categories: Vec<String>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub follows: u64,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub date_created: String,
    #[serde(default)]
    pub date_modified: String,
    #[serde(default)]
    pub latest_version: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub client_side: String,
    #[serde(default)]
    pub server_side: String,
    #[serde(default)]
    pub environment: Value,
    #[serde(default)]
    pub gallery: Vec<String>,
    #[serde(default)]
    pub featured_gallery: Option<String>,
    #[serde(default)]
    pub color: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Project {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub project_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub license: Option<License>,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub followers: u64,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub additional_categories: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub gallery: Vec<GalleryItem>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub issues_url: Option<String>,
    #[serde(default)]
    pub wiki_url: Option<String>,
    #[serde(default)]
    pub discord_url: Option<String>,
    #[serde(default)]
    pub client_side: String,
    #[serde(default)]
    pub server_side: String,
    #[serde(default)]
    pub published: String,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub color: Option<u64>,
    #[serde(default)]
    pub team: String,
    #[serde(default)]
    pub organization: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct License {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct GalleryItem {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub raw_url: String,
    #[serde(default)]
    pub featured: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub created: String,
    #[serde(default)]
    pub ordering: i64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Version {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub project_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version_number: String,
    #[serde(default)]
    pub changelog: String,
    #[serde(default)]
    pub dependencies: Vec<Dependency>,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    /// Modrinth returns `client_only`, `server_only`, `client_and_server` or
    /// `unknown`. Older responses omitted it, hence the default.
    #[serde(default)]
    pub environment: Value,
    #[serde(default)]
    pub version_type: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub featured: bool,
    #[serde(default)]
    pub files: Vec<VersionFile>,
    #[serde(default)]
    pub date_published: String,
    #[serde(default)]
    pub downloads: u64,
}

impl Version {
    pub fn primary_file(&self) -> Option<&VersionFile> {
        self.files
            .iter()
            .find(|file| file.primary)
            .or_else(|| self.files.first())
    }

    pub fn additional_files(&self) -> impl Iterator<Item = &VersionFile> {
        let primary = self.primary_file().map(|file| file.url.as_str());
        self.files
            .iter()
            .filter(move |file| Some(file.url.as_str()) != primary)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Dependency {
    #[serde(default)]
    pub version_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub dependency_type: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct VersionFile {
    #[serde(default)]
    pub hashes: Hashes,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub file_type: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct Hashes {
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub sha512: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CategoryTag {
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub project_type: String,
    #[serde(default)]
    pub header: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct LoaderTag {
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub supported_project_types: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct GameVersionTag {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub version_type: String,
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub major: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct LicenseTag {
    #[serde(default)]
    pub short: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TagBundle {
    #[serde(default)]
    pub categories: Vec<CategoryTag>,
    #[serde(default)]
    pub loaders: Vec<LoaderTag>,
    #[serde(default)]
    pub game_versions: Vec<GameVersionTag>,
    #[serde(default)]
    pub project_types: Vec<String>,
    #[serde(default)]
    pub side_types: Vec<String>,
    #[serde(default)]
    pub licenses: Vec<LicenseTag>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_hit_tolerates_missing_and_null_optional_fields() {
        let hit: SearchHit = serde_json::from_str(
            r#"{
                "project_id": "AANobbMI",
                "project_type": "mod",
                "title": "Sodium",
                "icon_url": null,
                "environment": ["client_only"],
                "downloads": 12
            }"#,
        )
        .unwrap();
        assert_eq!(hit.title, "Sodium");
        assert_eq!(hit.downloads, 12);
        assert!(hit.icon_url.is_none());
    }

    #[test]
    fn version_selects_primary_file() {
        let version: Version = serde_json::from_str(
            r#"{
                "id": "v1",
                "files": [
                    {"url": "https://cdn/extra.jar", "filename": "extra.jar", "primary": false},
                    {"url": "https://cdn/main.jar", "filename": "main.jar", "primary": true}
                ]
            }"#,
        )
        .unwrap();
        assert_eq!(version.primary_file().unwrap().filename, "main.jar");
        assert_eq!(version.additional_files().count(), 1);
    }
}
