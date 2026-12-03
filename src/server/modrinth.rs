//! Modrinth catalogue integration for local servers.
//!
//! Project type, Minecraft version, loader tokens and server environment are
//! derived from the selected server. Search facets narrow the catalogue, and
//! every concrete version is re-checked against the real `game_versions`,
//! `loaders` and `environment` arrays before installation.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::downloader::{DownloadRequest, Downloader};
use crate::modrinth::api::ModrinthApi;
use crate::modrinth::filter;
use crate::modrinth::models::{self, Project, Version};
use crate::modrinth::search::SEARCH_INDEXES;
use crate::server::core::{InstallEventSink, ServerInstallEvent};
use crate::server::files;
use crate::server::manager::Server;
use crate::util;

const MANIFEST_FILE: &str = "nexus-modrinth.json";
const MAX_SEARCH_LIMIT: u64 = 48;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ServerFilters {
    pub query: String,
    pub categories: Vec<String>,
    pub version_types: Vec<String>,
    pub index: String,
    pub offset: u64,
    pub limit: u64,
    pub open_source: bool,
    pub license: Option<String>,
    pub min_downloads: Option<u64>,
    pub author: Option<String>,
    /// Only content updated during the last N days.
    pub updated_days: Option<u64>,
}

impl ServerFilters {
    pub fn sanitized(mut self) -> Self {
        self.query = self.query.trim().to_string();
        self.categories = normalize(self.categories);
        self.version_types = normalize(self.version_types)
            .into_iter()
            .filter(|value| matches!(value.as_str(), "release" | "beta" | "alpha"))
            .collect();
        self.index = if SEARCH_INDEXES.contains(&self.index.as_str()) {
            self.index
        } else {
            "relevance".to_string()
        };
        self.offset = self.offset.min(10_000);
        self.limit = if self.limit == 0 {
            24
        } else {
            self.limit.clamp(1, MAX_SEARCH_LIMIT)
        };
        self.license = self
            .license
            .map(|value| value.trim().to_string())
            .filter(|value| valid_token(value));
        self.author = self
            .author
            .map(|value| value.trim().to_string())
            .filter(|value| valid_token(value));
        self.min_downloads = self.min_downloads.filter(|value| *value > 0);
        self.updated_days = self.updated_days.filter(|value| (1..=3650).contains(value));
        self
    }

    pub fn cache_key(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

fn normalize(values: Vec<String>) -> Vec<String> {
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

fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
}

fn facets_for(server: &Server, filters: &ServerFilters) -> Vec<Vec<String>> {
    let kind = server.config.core.content_kind();
    let mut facets: Vec<Vec<String>> = Vec::new();
    if kind == models::PROJECT_MOD {
        facets.push(vec![format!("project_type:{}", models::PROJECT_MOD)]);
    } else {
        // Modrinth supports `all_project_types` for plugin/datapack projects.
        facets.push(vec![format!("all_project_types:{kind}")]);
    }
    facets.push(vec![format!("versions:{}", server.config.mc_version)]);
    if let Some(updated_days) = filters.updated_days {
        let cutoff = chrono::Utc::now().timestamp() - (updated_days as i64) * 86_400;
        facets.push(vec![format!("modified_timestamp>={cutoff}")]);
    }
    if kind == models::PROJECT_MOD {
        facets.push(
            server
                .config
                .core
                .modrinth_loaders()
                .into_iter()
                .map(|loader| format!("categories:{loader}"))
                .collect(),
        );
    } else if kind == models::PROJECT_PLUGIN {
        facets.push(
            server
                .config
                .core
                .modrinth_loaders()
                .into_iter()
                .map(|loader| format!("categories:{loader}"))
                .collect(),
        );
    }
    // Server-capable environment values. Modrinth currently returns no
    // environment facet matches for plugin projects, so that facet is applied
    // client-side for plugins/datapacks together with `server_side`.
    if kind == models::PROJECT_MOD {
        let environments = vec![
            "environment:server_only",
            "environment:client_and_server",
            "environment:server_only_client_optional",
            "environment:dedicated_server_only",
            "environment:client_or_server",
            "environment:client_or_server_prefers_both",
            "environment:unknown",
        ];
        facets.push(environments.into_iter().map(str::to_string).collect());
    }
    if !filters.categories.is_empty() {
        facets.push(
            filters
                .categories
                .iter()
                .map(|value| format!("categories:{value}"))
                .collect(),
        );
    }
    if filters.open_source {
        facets.push(vec!["open_source:true".to_string()]);
    }
    if let Some(license) = filters.license.as_deref() {
        facets.push(vec![format!("license:{license}")]);
    }
    if let Some(author) = filters.author.as_deref() {
        facets.push(vec![format!("author:{author}")]);
    }
    if let Some(downloads) = filters.min_downloads {
        facets.push(vec![format!("downloads>={downloads}")]);
    }
    facets
}

fn loaders_for(server: &Server) -> Vec<String> {
    server
        .config
        .core
        .modrinth_loaders()
        .into_iter()
        .map(str::to_string)
        .collect()
}

fn hit_supports_server(hit: &models::SearchHit, server: &Server) -> bool {
    if !hit.versions.is_empty() && !hit.versions.iter().any(|v| v == &server.config.mc_version) {
        return false;
    }
    if hit.server_side.eq_ignore_ascii_case("unsupported") {
        return false;
    }
    let kind = server.config.core.content_kind();
    if kind == models::PROJECT_MOD || kind == models::PROJECT_PLUGIN {
        let loaders = server.config.core.modrinth_loaders();
        let matched = hit.categories.iter().any(|category| {
            loaders
                .iter()
                .any(|loader| category.eq_ignore_ascii_case(loader))
        });
        if !matched && !hit.categories.is_empty() {
            return false;
        }
    }
    environment_allows_server(&hit.environment)
}

fn environment_allows_server(value: &Value) -> bool {
    let mut values: Vec<&str> = Vec::new();
    match value {
        Value::String(text) => values.push(text),
        Value::Array(items) => {
            for item in items {
                if let Some(text) = item.as_str() {
                    values.push(text);
                }
            }
        }
        _ => {}
    }
    if values.is_empty() {
        return true;
    }
    values.iter().any(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "server_only"
                | "client_and_server"
                | "both"
                | "server_only_client_optional"
                | "dedicated_server_only"
                | "client_or_server"
                | "client_or_server_prefers_both"
                | "unknown"
        )
    })
}

fn version_compatible(version: &Version, project: &Project, server: &Server) -> bool {
    if !version
        .game_versions
        .iter()
        .any(|value| value == &server.config.mc_version)
    {
        return false;
    }
    let kind = version_content_kind(project, version);
    let loader_ok = match kind {
        models::PROJECT_MOD => {
            let wanted = server.config.core.modrinth_loaders();
            version.loaders.iter().any(|loader| {
                wanted
                    .iter()
                    .any(|wanted| loader.eq_ignore_ascii_case(wanted))
            })
        }
        models::PROJECT_PLUGIN => {
            let wanted = server.config.core.modrinth_loaders();
            version.loaders.is_empty()
                || version.loaders.iter().any(|loader| {
                    wanted
                        .iter()
                        .any(|wanted| loader.eq_ignore_ascii_case(wanted))
                })
        }
        models::PROJECT_DATAPACK => {
            version.loaders.is_empty()
                || version
                    .loaders
                    .iter()
                    .any(|loader| matches!(loader.as_str(), "datapack" | "minecraft"))
        }
        _ => false,
    };
    if !loader_ok {
        return false;
    }
    filter::version_supports_side(version, project, "server")
}

/// Modrinth's `project_type` is the project's primary type, while one project
/// can publish plugin and mod versions (EssentialsX is a plugin whose primary
/// type is `mod`). The loader tokens of the concrete version are authoritative.
pub fn version_content_kind(project: &Project, version: &Version) -> &'static str {
    const PLUGIN_LOADERS: [&str; 10] = [
        "paper",
        "purpur",
        "spigot",
        "bukkit",
        "folia",
        "velocity",
        "waterfall",
        "bungeecord",
        "bungee",
        "sponge",
    ];
    if version
        .loaders
        .iter()
        .any(|loader| PLUGIN_LOADERS.contains(&loader.to_ascii_lowercase().as_str()))
    {
        return models::PROJECT_PLUGIN;
    }
    if matches!(
        project.project_type.as_str(),
        models::PROJECT_RESOURCEPACK | models::PROJECT_SHADER | models::PROJECT_MODPACK
    ) {
        return match project.project_type.as_str() {
            models::PROJECT_RESOURCEPACK => models::PROJECT_RESOURCEPACK,
            models::PROJECT_SHADER => models::PROJECT_SHADER,
            _ => models::PROJECT_MODPACK,
        };
    }
    if project.project_type == models::PROJECT_DATAPACK
        || version.loaders.iter().any(|loader| {
            matches!(
                loader.to_ascii_lowercase().as_str(),
                "datapack" | "minecraft"
            )
        })
    {
        return models::PROJECT_DATAPACK;
    }
    models::PROJECT_MOD
}

pub fn project_type_for(server: &Server) -> &'static str {
    server.config.core.content_kind()
}

fn best_version(versions: Vec<Version>, project: &Project, server: &Server) -> Option<Version> {
    let mut compatible: Vec<Version> = versions
        .into_iter()
        .filter(|version| version_compatible(version, project, server))
        .collect();
    compatible.sort_by(|left, right| {
        filter::version_rank(&left.version_type)
            .cmp(&filter::version_rank(&right.version_type))
            .then_with(|| right.date_published.cmp(&left.date_published))
    });
    compatible.into_iter().next()
}

async fn compatible_versions(
    api: &ModrinthApi,
    project: &Project,
    server: &Server,
    force: bool,
) -> Result<Vec<Version>> {
    let loaders = if server.config.core.content_kind() == models::PROJECT_DATAPACK {
        Vec::new()
    } else {
        loaders_for(server)
    };
    let versions = api
        .project_versions(
            &project.id,
            &loaders,
            &[server.config.mc_version.clone()],
            force,
        )
        .await?;
    let mut compatible: Vec<Version> = versions
        .into_iter()
        .filter(|version| version_compatible(version, project, server))
        .collect();
    compatible.sort_by(|left, right| {
        filter::version_rank(&left.version_type)
            .cmp(&filter::version_rank(&right.version_type))
            .then_with(|| right.date_published.cmp(&left.date_published))
    });
    Ok(compatible)
}

pub async fn search(
    api: &ModrinthApi,
    server: &Server,
    filters: ServerFilters,
    force: bool,
) -> Result<Value> {
    let filters = filters.sanitized();
    let facets = facets_for(server, &filters);
    let page = api
        .search_facets(
            &filters.query,
            &filters.index,
            filters.offset,
            filters.limit,
            &facets,
            force,
        )
        .await?;
    let original_hits = page.hits.clone();
    let mut hits: Vec<models::SearchHit> = page
        .hits
        .into_iter()
        .filter(|hit| hit_supports_server(hit, server))
        .collect();

    let mut note = None;
    if !filters.version_types.is_empty() {
        let mut tasks =
            futures_util::stream::iter(hits.into_iter().enumerate().map(|(index, hit)| {
                let api = api.clone();
                let server = server.clone();
                let version_types = filters.version_types.clone();
                async move {
                    let result = api.project(&hit.project_id).await.map(|project| {
                        let loaders =
                            if server.config.core.content_kind() == models::PROJECT_DATAPACK {
                                Vec::new()
                            } else {
                                loaders_for(&server)
                            };
                        (project, loaders)
                    });
                    let (project, loaders) = match result {
                        Ok(value) => value,
                        Err(_) => return (index, None),
                    };
                    let versions = api
                        .project_versions(
                            &project.id,
                            &loaders,
                            &[server.config.mc_version.clone()],
                            false,
                        )
                        .await
                        .unwrap_or_default();
                    let chosen = versions.into_iter().find(|version| {
                        version_compatible(version, &project, &server)
                            && filters_allow_type(&version_types, &version.version_type)
                    });
                    (index, chosen)
                }
            }))
            .buffer_unordered(6);
        let mut kept: Vec<(usize, models::SearchHit, Option<Version>)> = Vec::new();
        while let Some((index, version)) = tasks.next().await {
            let Some(hit) = page_hit(&original_hits, index) else {
                continue;
            };
            if version.is_some() {
                kept.push((index, hit.clone(), version));
            }
        }
        kept.sort_by_key(|(index, _, _)| *index);
        note = Some("Тип релиза проверен по метаданным выбранных версий Modrinth".to_string());
        let mut values = Vec::new();
        for (_, hit, version) in kept {
            let mut value = serde_json::to_value(&hit)?;
            if let Some(version) = version {
                value["server_version"] = json!({
                    "id": version.id,
                    "name": version.name,
                    "version_number": version.version_number,
                    "version_type": version.version_type,
                    "date_published": version.date_published,
                });
            }
            values.push(value);
        }
        return Ok(json!({
            "hits": values,
            "offset": page.offset,
            "limit": page.limit,
            "total_hits": page.total_hits,
            "context": context_json(server),
            "note": note,
        }));
    }

    // Even without a release-type filter, attach the latest compatible version
    // when it is already cheaply known from version metadata. Project details
    // always re-check exact versions before installation.
    hits.dedup_by(|left, right| left.project_id == right.project_id);
    Ok(json!({
        "hits": hits,
        "offset": page.offset,
        "limit": page.limit,
        "total_hits": page.total_hits,
        "context": context_json(server),
        "note": note,
    }))
}

fn page_hit(hits: &[models::SearchHit], index: usize) -> Option<&models::SearchHit> {
    hits.get(index)
}

fn filters_allow_type(allowed: &[String], value: &str) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let value = filter::version_type_or_release(value);
    allowed
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(value))
}

pub fn context_json(server: &Server) -> Value {
    json!({
        "name": server.config.name,
        "mc_version": server.config.mc_version,
        "core": server.config.core.key(),
        "core_label": server.config.core.to_string(),
        "loader_version": server.config.core_version,
        "project_type": server.config.core.content_kind(),
        "environment": "server",
        "loaders": server.config.core.modrinth_loaders(),
    })
}

pub async fn project_details(
    api: &ModrinthApi,
    server: &Server,
    id_or_slug: &str,
) -> Result<Value> {
    let project = api.project(id_or_slug).await?;
    let versions = compatible_versions(api, &project, server, false).await?;
    Ok(json!({
        "project": project,
        "versions": versions,
        "context": context_json(server),
        "notes": if versions.is_empty() {
            Some("Нет версии, совместимой с этим сервером".to_string())
        } else {
            None
        },
    }))
}

#[derive(Clone, Debug, Serialize)]
pub struct PlannedItem {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub project_type: String,
    pub version_id: String,
    pub version_name: String,
    pub version_number: String,
    pub version_type: String,
    pub filename: String,
    pub url: String,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    pub size: Option<u64>,
    pub relative_path: String,
    pub dependency_type: String,
    pub installed: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ContentPlan {
    pub root: Option<PlannedItem>,
    pub required: Vec<PlannedItem>,
    pub optional: Vec<Value>,
    pub errors: Vec<String>,
    pub conflicts: Vec<String>,
    pub note: Option<String>,
}

impl ContentPlan {
    pub fn can_install(&self) -> bool {
        self.errors.is_empty() && self.conflicts.is_empty()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ContentManifest {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub entries: BTreeMap<String, ContentEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ContentEntry {
    pub project_id: String,
    #[serde(default)]
    pub slug: String,
    pub title: String,
    pub project_type: String,
    pub version_id: String,
    #[serde(default)]
    pub version_number: String,
    pub filename: String,
    pub relative_path: String,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    #[serde(default)]
    pub installed_at: String,
}

fn manifest_path(server: &Server) -> PathBuf {
    server.dir.join(MANIFEST_FILE)
}

pub fn load_manifest(server: &Server) -> Result<ContentManifest> {
    let path = manifest_path(server);
    if !path.is_file() {
        return Ok(ContentManifest::default());
    }
    let mut manifest: ContentManifest = util::read_json(&path)?;
    manifest.schema = 1;
    Ok(manifest)
}

fn save_manifest(server: &Server, manifest: &ContentManifest) -> Result<()> {
    let mut stored = manifest.clone();
    stored.schema = 1;
    util::write_json_atomic(&manifest_path(server), &stored)
}

fn safe_filename(filename: &str, target_dir: &str) -> Result<String> {
    let name = filename.trim();
    let base = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', ':', '\0', '<', '>', '"', '|', '?', '*'])
        || name.ends_with(' ')
        || name.ends_with('.')
        || name.chars().any(char::is_control)
        || matches!(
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
    {
        bail!("Modrinth вернул небезопасное имя файла: {filename}");
    }
    Ok(format!("{target_dir}/{name}"))
}

fn target_dir(server: &Server, project_type: &str) -> Result<String> {
    match project_type {
        models::PROJECT_MOD => Ok("mods".to_string()),
        models::PROJECT_PLUGIN => Ok("plugins".to_string()),
        models::PROJECT_DATAPACK => {
            let level = files::level_name(&server.dir).unwrap_or_else(|| "world".to_string());
            Ok(format!("{level}/datapacks"))
        }
        other => bail!("Тип контента {other} нельзя установить на сервер"),
    }
}

fn planned_item(
    project: &Project,
    version: &Version,
    dependency_type: &str,
    server: &Server,
) -> Result<PlannedItem> {
    let file = version
        .primary_file()
        .ok_or_else(|| anyhow::anyhow!("У версии {} нет файлов", version.version_number))?;
    let kind = version_content_kind(project, version);
    let directory = target_dir(server, kind)?;
    let relative_path = safe_filename(&file.filename, &directory)?;
    Ok(PlannedItem {
        project_id: project.id.clone(),
        slug: project.slug.clone(),
        title: project.title.clone(),
        project_type: kind.to_string(),
        version_id: version.id.clone(),
        version_name: version.name.clone(),
        version_number: version.version_number.clone(),
        version_type: version.version_type.clone(),
        filename: file.filename.clone(),
        url: file.url.clone(),
        sha1: file.hashes.sha1.clone(),
        sha512: file.hashes.sha512.clone(),
        size: if file.size == 0 {
            None
        } else {
            Some(file.size)
        },
        relative_path,
        dependency_type: dependency_type.to_string(),
        installed: false,
    })
}

async fn resolve_dependency(
    api: &ModrinthApi,
    server: &Server,
    project_id: Option<&str>,
    version_id: Option<&str>,
) -> Result<(Project, Version)> {
    if let Some(version_id) = version_id {
        let version = api.version(version_id).await?;
        let project = api.project(&version.project_id).await?;
        return Ok((project, version));
    }
    let project_id =
        project_id.ok_or_else(|| anyhow::anyhow!("У зависимости нет project_id и version_id"))?;
    let project = api.project(project_id).await?;
    let version = best_version(
        compatible_versions(api, &project, server, false).await?,
        &project,
        server,
    )
    .ok_or_else(|| {
        anyhow::anyhow!(
            "У зависимости «{}» нет версии для Minecraft {}",
            project.title,
            server.config.mc_version
        )
    })?;
    Ok((project, version))
}

pub async fn plan_content(
    api: &ModrinthApi,
    server: &Server,
    project_id: &str,
    version_id: Option<&str>,
) -> Result<ContentPlan> {
    let project = api.project(project_id).await?;
    let version = match version_id {
        Some(id) => {
            let version = api.version(id).await?;
            if version.project_id != project.id {
                bail!("Версия {id} принадлежит другому проекту Modrinth");
            }
            version
        }
        None => best_version(
            compatible_versions(api, &project, server, false).await?,
            &project,
            server,
        )
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Нет версии «{}», совместимой с Minecraft {}",
                project.title,
                server.config.mc_version
            )
        })?,
    };
    let mut plan = ContentPlan::default();
    let expected = server.config.core.content_kind();
    let actual = version_content_kind(&project, &version);
    if actual != expected {
        plan.errors.push(format!(
            "«{}» публикует версии типа {}, а серверу нужен {}",
            project.title, actual, expected
        ));
        return Ok(plan);
    }
    if !version_compatible(&version, &project, server) {
        plan.errors.push(format!(
            "Версия {} не совместима с Minecraft {} и ядром {}",
            version.version_number, server.config.mc_version, server.config.core
        ));
        return Ok(plan);
    }
    let manifest = load_manifest(server)?;
    let mut root = planned_item(&project, &version, "root", server)?;
    root.installed = manifest.entries.contains_key(&project.id);
    plan.root = Some(root.clone());

    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(project.id.clone());
    let mut queue: VecDeque<(Project, Version)> = VecDeque::new();
    queue.push_back((project, version));

    while let Some((parent_project, parent_version)) = queue.pop_front() {
        for dependency in &parent_version.dependencies {
            let kind = dependency.dependency_type.to_ascii_lowercase();
            match kind.as_str() {
                models::DEPENDENCY_REQUIRED => {
                    let (dep_project, dep_version) = match resolve_dependency(
                        api,
                        server,
                        dependency.project_id.as_deref(),
                        dependency.version_id.as_deref(),
                    )
                    .await
                    {
                        Ok(value) => value,
                        Err(error) => {
                            plan.errors.push(format!(
                                "«{}»: обязательная зависимость не разрешена: {error:#}",
                                parent_project.title
                            ));
                            continue;
                        }
                    };
                    if !version_compatible(&dep_version, &dep_project, server) {
                        plan.errors.push(format!(
                            "Зависимость «{}» не совместима с сервером (Minecraft {}, {})",
                            dep_project.title, server.config.mc_version, server.config.core
                        ));
                        continue;
                    }
                    if !visited.insert(dep_project.id.clone()) {
                        continue;
                    }
                    match planned_item(&dep_project, &dep_version, "required", server) {
                        Ok(item) => {
                            plan.required.push(item);
                            queue.push_back((dep_project, dep_version));
                        }
                        Err(error) => plan.errors.push(format!("{error:#}")),
                    }
                }
                models::DEPENDENCY_OPTIONAL => {
                    let title = dependency
                        .project_id
                        .as_deref()
                        .or(dependency.file_name.as_deref())
                        .unwrap_or("неизвестная зависимость");
                    plan.optional.push(json!({
                        "project_id": dependency.project_id,
                        "version_id": dependency.version_id,
                        "file_name": dependency.file_name,
                        "title": title,
                    }));
                }
                models::DEPENDENCY_INCOMPATIBLE => {
                    if let Some(project_id) = dependency.project_id.as_deref() {
                        if manifest.entries.contains_key(project_id) {
                            plan.conflicts.push(format!(
                                "«{}» несовместим с уже установленным «{}»",
                                parent_project.title,
                                manifest
                                    .entries
                                    .get(project_id)
                                    .map(|entry| entry.title.as_str())
                                    .unwrap_or(project_id)
                            ));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if plan
        .required
        .iter()
        .any(|item| item.relative_path.starts_with("mods/"))
        && server.config.core.content_kind() != models::PROJECT_MOD
    {
        plan.note = Some("Часть зависимостей относится к модам и может не загрузиться".to_string());
    }
    Ok(plan)
}

fn emit(sink: &Option<InstallEventSink>, phase: &str, message: impl Into<String>) {
    if let Some(sink) = sink {
        sink(ServerInstallEvent {
            phase: phase.to_string(),
            message: message.into(),
            completed: 0,
            total: 0,
            bytes_downloaded: 0,
            bytes_total: 0,
        });
    }
}

pub async fn install_content(
    api: &ModrinthApi,
    downloader: &Downloader,
    server: &Server,
    project_id: &str,
    version_id: Option<&str>,
    sink: Option<InstallEventSink>,
) -> Result<ContentPlan> {
    let plan = plan_content(api, server, project_id, version_id).await?;
    if !plan.can_install() {
        bail!(
            "{}{}",
            plan.errors.join("\n"),
            if !plan.conflicts.is_empty() {
                format!("\n{}", plan.conflicts.join("\n"))
            } else {
                String::new()
            }
        );
    }
    let mut manifest = load_manifest(server)?;
    let mut items: Vec<PlannedItem> = plan.required.clone();
    if let Some(root) = plan.root.clone() {
        items.push(root);
    }
    let datapacks = items
        .iter()
        .any(|item| item.project_type == models::PROJECT_DATAPACK);
    if datapacks {
        emit(
            &sink,
            "backup",
            "Резервное копирование мира перед установкой датапаков",
        );
        let dir = server.dir.clone();
        let _ = tokio::task::spawn_blocking(move || files::backup_world(&dir)).await;
    }
    let total = items.len() as u64;
    for (index, item) in items.iter().enumerate() {
        let destination = files::resolve(&server.dir, &item.relative_path)?;
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        emit(
            &sink,
            "download",
            format!(
                "({}/{total}) {} {}",
                index + 1,
                item.title,
                item.version_number
            ),
        );
        let already_valid = destination.is_file()
            && util::verify_file_hashes(
                &destination,
                item.sha1.as_deref(),
                None,
                item.sha512.as_deref(),
                item.size,
            );
        if !already_valid {
            downloader
                .download_one(
                    &DownloadRequest::new(item.url.clone(), destination.clone())
                        .with_sha1(item.sha1.clone())
                        .with_sha512(item.sha512.clone())
                        .with_size(item.size),
                )
                .await
                .with_context(|| format!("Не удалось скачать {}", item.title))?;
        }
        manifest.entries.insert(
            item.project_id.clone(),
            ContentEntry {
                project_id: item.project_id.clone(),
                slug: item.slug.clone(),
                title: item.title.clone(),
                project_type: item.project_type.clone(),
                version_id: item.version_id.clone(),
                version_number: item.version_number.clone(),
                filename: item.filename.clone(),
                relative_path: item.relative_path.clone(),
                sha1: item.sha1.clone(),
                sha512: item.sha512.clone(),
                installed_at: util::now_rfc3339(),
            },
        );
    }
    save_manifest(server, &manifest)?;
    emit(&sink, "done", "Контент установлен");
    Ok(plan)
}

pub fn installed(server: &Server) -> Result<Value> {
    let manifest = load_manifest(server)?;
    let mut entries = Vec::new();
    for entry in manifest.entries.values() {
        let present = files::resolve(&server.dir, &entry.relative_path)
            .map(|path| path.is_file())
            .unwrap_or(false);
        let mut value = serde_json::to_value(entry)?;
        value["present"] = json!(present);
        entries.push(value);
    }
    Ok(json!({
        "entries": entries,
        "context": context_json(server),
    }))
}

pub fn uninstall(server: &Server, project_id: &str) -> Result<Option<ContentEntry>> {
    let mut manifest = load_manifest(server)?;
    let Some(entry) = manifest.entries.remove(project_id) else {
        return Ok(None);
    };
    if let Ok(path) = files::resolve(&server.dir, &entry.relative_path) {
        if path.is_file() {
            std::fs::remove_file(path)?;
        }
    }
    save_manifest(server, &manifest)?;
    Ok(Some(entry))
}

pub async fn check_updates(api: &ModrinthApi, server: &Server) -> Result<Value> {
    let manifest = load_manifest(server)?;
    let mut updates = Vec::new();
    let entries: Vec<ContentEntry> = manifest.entries.into_values().collect();
    let mut tasks = futures_util::stream::iter(entries.into_iter().map(|entry| {
        let api = api.clone();
        let server = server.clone();
        async move {
            let project = match api.project(&entry.project_id).await {
                Ok(project) => project,
                Err(_) => return None,
            };
            let versions = compatible_versions(&api, &project, &server, false)
                .await
                .ok()?;
            let latest = versions.into_iter().next()?;
            if latest.id == entry.version_id {
                None
            } else {
                Some(json!({
                    "entry": entry,
                    "latest": {
                        "id": latest.id,
                        "name": latest.name,
                        "version_number": latest.version_number,
                        "version_type": latest.version_type,
                        "date_published": latest.date_published,
                    }
                }))
            }
        }
    }))
    .buffer_unordered(4);
    while let Some(update) = tasks.next().await {
        if let Some(update) = update {
            updates.push(update);
        }
    }
    Ok(json!({
        "updates": updates,
        "checked": manifest.schema,
        "context": context_json(server),
    }))
}

pub async fn update_installed(
    api: &ModrinthApi,
    downloader: &Downloader,
    server: &Server,
    project_id: &str,
    sink: Option<InstallEventSink>,
) -> Result<ContentPlan> {
    let project = api.project(project_id).await?;
    let version = best_version(
        compatible_versions(api, &project, server, true).await?,
        &project,
        server,
    )
    .ok_or_else(|| anyhow::anyhow!("Нет совместимой версии для {}", project.title))?;
    install_content(api, downloader, server, project_id, Some(&version.id), sink).await
}

pub fn tags_note() -> &'static str {
    "Загрузчики, версии игры и категории берутся из /tag Modrinth"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::manager::ServerCore;

    fn server(core: ServerCore) -> Server {
        Server {
            config: crate::server::manager::ServerConfig {
                name: "Test".into(),
                mc_version: "1.20.1".into(),
                core,
                ..Default::default()
            },
            dir: std::env::temp_dir().join("nexus-server-modrinth-test"),
        }
    }

    #[test]
    fn facets_reflect_server_core() {
        let fabric = server(ServerCore::Fabric);
        let facets = facets_for(
            &fabric,
            &ServerFilters {
                updated_days: Some(30),
                min_downloads: Some(1000),
                author: Some("jellysquid".into()),
                ..Default::default()
            }
            .sanitized(),
        );
        let flat = facets.iter().flatten().cloned().collect::<Vec<_>>();
        assert!(flat.contains(&"project_type:mod".to_string()));
        assert!(flat.contains(&"categories:fabric".to_string()));
        assert!(flat.contains(&"versions:1.20.1".to_string()));
        assert!(flat
            .iter()
            .any(|value| value.starts_with("modified_timestamp>=")));
        assert!(flat.contains(&"downloads>=1000".to_string()));
        assert!(flat.contains(&"author:jellysquid".to_string()));

        let paper = server(ServerCore::Paper);
        let flat = facets_for(&paper, &ServerFilters::default().sanitized())
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        assert!(flat.contains(&"all_project_types:plugin".to_string()));
        assert!(flat.contains(&"categories:paper".to_string()));

        let vanilla = server(ServerCore::Vanilla);
        let flat = facets_for(&vanilla, &ServerFilters::default().sanitized())
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        assert!(flat.contains(&"all_project_types:datapack".to_string()));
    }

    #[test]
    fn rejects_unsafe_modrinth_filenames() {
        assert!(safe_filename("mod.jar", "mods").is_ok());
        assert!(safe_filename("../evil.jar", "mods").is_err());
        assert!(safe_filename("a/b.jar", "mods").is_err());
        assert!(safe_filename("CON.jar", "mods").is_err());
    }

    #[test]
    fn project_versions_decide_plugin_kind_not_primary_project_type() {
        let project = Project {
            id: "essentials".into(),
            project_type: "mod".into(),
            ..Default::default()
        };
        let version = Version {
            id: "v".into(),
            loaders: vec!["paper".into(), "spigot".into()],
            game_versions: vec!["1.20.1".into()],
            environment: serde_json::json!("server_only"),
            ..Default::default()
        };
        assert_eq!(
            version_content_kind(&project, &version),
            models::PROJECT_PLUGIN
        );
        let paper = server(ServerCore::Paper);
        assert!(version
            .game_versions
            .iter()
            .any(|value| value == &paper.config.mc_version));
        assert!(version.loaders.iter().any(|loader| paper
            .config
            .core
            .modrinth_loaders()
            .iter()
            .any(|wanted| loader.eq_ignore_ascii_case(wanted))));
        assert!(filter::version_supports_side(&version, &project, "server"));
        assert_eq!(
            target_dir(&paper, version_content_kind(&project, &version)).unwrap(),
            "plugins"
        );
        assert!(version_compatible(&version, &project, &paper));
    }

    #[test]
    fn content_targets_depend_on_project_type() {
        let vanilla = server(ServerCore::Vanilla);
        assert_eq!(target_dir(&vanilla, "datapack").unwrap(), "world/datapacks");
        let paper = server(ServerCore::Paper);
        assert_eq!(target_dir(&paper, "plugin").unwrap(), "plugins");
        assert!(target_dir(&paper, "datapack").is_ok());
    }
}
