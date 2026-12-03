//! Modrinth search request model. Facet construction lives in [`super::filter`]
//! so search, version matching and dependency resolution all share one set of
//! compatibility rules.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::models;
use crate::instance_manager::LoaderKind;

pub const SEARCH_INDEXES: [&str; 5] = ["relevance", "downloads", "follows", "newest", "updated"];
pub const DEFAULT_LIMIT: u64 = 24;
pub const MAX_LIMIT: u64 = 50;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct SearchFilters {
    pub query: String,
    pub project_type: String,
    pub game_version: Option<String>,
    /// Loader names exactly as returned by `/tag/loader` (plus `vanilla`).
    pub loaders: Vec<String>,
    pub categories: Vec<String>,
    /// `client`, `server` or `both`.
    pub environment: String,
    /// `release`, `beta` and/or `alpha`. Empty means every release channel.
    pub version_types: Vec<String>,
    pub index: String,
    pub offset: u64,
    pub limit: u64,
    pub open_source: bool,
    pub license: Option<String>,
    pub min_downloads: Option<u64>,
    /// Optional Modrinth author/team member name.
    pub author: Option<String>,
    /// Unix timestamp lower bound applied to `created_timestamp` facets.
    pub published_after: Option<i64>,
    /// Unix timestamp lower bound applied to `modified_timestamp` facets.
    pub updated_after: Option<i64>,
}

impl Default for SearchFilters {
    fn default() -> Self {
        Self {
            query: String::new(),
            project_type: models::PROJECT_MOD.to_string(),
            game_version: None,
            loaders: Vec::new(),
            categories: Vec::new(),
            environment: "client".to_string(),
            version_types: Vec::new(),
            index: "relevance".to_string(),
            offset: 0,
            limit: DEFAULT_LIMIT,
            open_source: false,
            license: None,
            min_downloads: None,
            author: None,
            published_after: None,
            updated_after: None,
        }
    }
}

impl SearchFilters {
    pub fn sanitized(mut self) -> Self {
        self.query = self.query.trim().to_string();
        self.project_type = normalize_project_type(&self.project_type).to_string();
        self.game_version = self
            .game_version
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.loaders = normalize_values(self.loaders);
        self.categories = normalize_values(self.categories);
        self.environment = match self.environment.to_ascii_lowercase().as_str() {
            "server" => "server".to_string(),
            "both" | "client_and_server" | "client-and-server" => "both".to_string(),
            _ => "client".to_string(),
        };
        self.version_types = normalize_values(self.version_types)
            .into_iter()
            .filter(|value| matches!(value.as_str(), "release" | "beta" | "alpha"))
            .collect();
        self.index = if SEARCH_INDEXES.contains(&self.index.as_str()) {
            self.index
        } else {
            "relevance".to_string()
        };
        self.limit = self.limit.clamp(1, MAX_LIMIT);
        self.offset = self.offset.min(10_000);
        self.license = self
            .license
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.min_downloads = self.min_downloads.filter(|value| *value > 0);
        self.author = self
            .author
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        self.published_after = self.published_after.filter(|value| *value > 0);
        self.updated_after = self.updated_after.filter(|value| *value > 0);
        self
    }

    pub fn allows_version_type(&self, version_type: &str) -> bool {
        self.version_types.is_empty()
            || self
                .version_types
                .iter()
                .any(|value| value.eq_ignore_ascii_case(version_type))
    }

    pub fn cache_key(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

pub fn normalize_project_type(value: &str) -> &'static str {
    match value.to_ascii_lowercase().as_str() {
        "modpack" | "modpacks" => models::PROJECT_MODPACK,
        "resourcepack" | "resourcepacks" | "resource_pack" | "resource-packs" => {
            models::PROJECT_RESOURCEPACK
        }
        "shader" | "shaders" => models::PROJECT_SHADER,
        "plugin" | "plugins" => models::PROJECT_PLUGIN,
        "datapack" | "datapacks" | "data_pack" | "data-packs" => models::PROJECT_DATAPACK,
        _ => models::PROJECT_MOD,
    }
}

pub fn project_type_label(value: &str) -> &'static str {
    match value {
        models::PROJECT_MODPACK => "Модпак",
        models::PROJECT_RESOURCEPACK => "Ресурспак",
        models::PROJECT_SHADER => "Шейдер",
        models::PROJECT_PLUGIN => "Плагин",
        models::PROJECT_DATAPACK => "Датапак",
        _ => "Мод",
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct InstanceContext {
    pub name: String,
    pub mc_version: String,
    pub loader: String,
    pub loader_version: Option<String>,
    pub environment: String,
}

impl InstanceContext {
    pub fn from_instance(instance: &crate::instance_manager::Instance, environment: &str) -> Self {
        Self {
            name: instance.config.name.clone(),
            mc_version: instance.config.mc_version.clone(),
            loader: loader_key(instance.config.loader).to_string(),
            loader_version: instance.config.loader_version.clone(),
            environment: environment.to_string(),
        }
    }
}

pub fn loader_key(loader: LoaderKind) -> &'static str {
    match loader {
        LoaderKind::Vanilla => "vanilla",
        LoaderKind::Fabric => "fabric",
        LoaderKind::Forge => "forge",
        LoaderKind::NeoForge => "neoforge",
        LoaderKind::Quilt => "quilt",
    }
}

pub fn loader_from_key(value: &str) -> Option<LoaderKind> {
    match value.to_ascii_lowercase().as_str() {
        "vanilla" | "minecraft" => Some(LoaderKind::Vanilla),
        "fabric" => Some(LoaderKind::Fabric),
        "forge" => Some(LoaderKind::Forge),
        "neoforge" | "neo-forge" | "neo_forge" => Some(LoaderKind::NeoForge),
        "quilt" => Some(LoaderKind::Quilt),
        _ => None,
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct SearchPage {
    pub hits: Vec<Value>,
    pub offset: u64,
    pub limit: u64,
    pub total_hits: u64,
    pub note: Option<String>,
    pub context: Option<InstanceContext>,
    pub facets: Value,
}

fn normalize_values(values: Vec<String>) -> Vec<String> {
    let mut result = Vec::new();
    for value in values {
        let value = value.trim().to_ascii_lowercase();
        if value.is_empty() || result.contains(&value) {
            continue;
        }
        result.push(value);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_unknown_values_and_clamps_paging() {
        let filters = SearchFilters {
            project_type: "Shaders".into(),
            loaders: vec!["Fabric".into(), "fabric".into(), " ".into()],
            environment: "server".into(),
            version_types: vec!["release".into(), "snapshot".into()],
            index: "nonsense".into(),
            limit: 999,
            min_downloads: Some(0),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(filters.project_type, models::PROJECT_SHADER);
        assert_eq!(filters.loaders, vec!["fabric".to_string()]);
        assert_eq!(filters.version_types, vec!["release".to_string()]);
        assert_eq!(filters.index, "relevance");
        assert_eq!(filters.limit, MAX_LIMIT);
        assert!(filters.min_downloads.is_none());
    }

    #[test]
    fn version_type_allow_list() {
        let mut filters = SearchFilters::default();
        assert!(filters.allows_version_type("alpha"));
        filters.version_types = vec!["release".into()];
        assert!(filters.allows_version_type("release"));
        assert!(!filters.allows_version_type("beta"));
    }
}
