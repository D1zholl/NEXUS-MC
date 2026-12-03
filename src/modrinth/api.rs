//! Asynchronous Modrinth API v2 client.
//!
//! Responsibilities kept here:
//! * one HTTP client with a unique launcher User-Agent;
//! * disk caching with per-endpoint TTL and stale-cache fallback;
//! * retries for transient failures and HTTP 429 rate-limit back-off.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use reqwest::{Client, StatusCode, Url};
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use super::models::{Project, SearchResponse, TagBundle, Version};
use super::search::{SearchFilters, SEARCH_INDEXES};
use crate::util;

pub const API_BASE: &str = "https://api.modrinth.com/v2";
const TAGS_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const SEARCH_TTL: Duration = Duration::from_secs(3 * 60);
const PROJECT_TTL: Duration = Duration::from_secs(15 * 60);
const VERSIONS_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_ATTEMPTS: usize = 6;

#[derive(Clone)]
pub struct ModrinthApi {
    http: Client,
    base: String,
    cache_dir: PathBuf,
    rate: Arc<Mutex<RateState>>,
}

#[derive(Default)]
struct RateState {
    blocked_until: Option<Instant>,
}

impl ModrinthApi {
    pub fn new(cache_dir: PathBuf, base: impl Into<String>) -> Result<Self> {
        let base = base.into();
        let base = if base.trim().is_empty() {
            API_BASE.to_string()
        } else {
            base.trim().trim_end_matches('/').to_string()
        };
        std::fs::create_dir_all(&cache_dir)
            .with_context(|| format!("Не удалось создать кэш Modrinth {}", cache_dir.display()))?;
        let http = Client::builder()
            // Modrinth asks applications to identify themselves uniquely.
            .user_agent(format!(
                "NexusMC/{} (Minecraft Java launcher; +https://github.com/nexusmc/nexus-mc)",
                crate::LAUNCHER_VERSION
            ))
            .connect_timeout(Duration::from_secs(20))
            .timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(8)
            .build()
            .context("Не удалось создать HTTP-клиент Modrinth")?;
        Ok(Self {
            http,
            base,
            cache_dir,
            rate: Arc::new(Mutex::new(RateState::default())),
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub async fn tags(&self) -> Result<TagBundle> {
        let categories = self.get_json("/tag/category", TAGS_TTL, false).await?;
        let loaders = self.get_json("/tag/loader", TAGS_TTL, false).await?;
        let game_versions = self.get_json("/tag/game_version", TAGS_TTL, false).await?;
        let project_types = self.get_json("/tag/project_type", TAGS_TTL, false).await?;
        let side_types = self.get_json("/tag/side_type", TAGS_TTL, false).await?;
        let licenses = self
            .get_json("/tag/license", TAGS_TTL, false)
            .await
            .unwrap_or_default();
        Ok(TagBundle {
            categories,
            loaders,
            game_versions,
            project_types,
            side_types,
            licenses,
        })
    }

    pub async fn search(&self, filters: &SearchFilters, force: bool) -> Result<SearchResponse> {
        let url = self.search_url(filters)?;
        self.get_json_url(&url, SEARCH_TTL, force).await
    }

    /// Search with a caller-provided facet plan. Server content uses project
    /// types (`plugin`, `datapack`) that are not exposed by the client UI.
    pub async fn search_facets(
        &self,
        query: &str,
        index: &str,
        offset: u64,
        limit: u64,
        facets: &[Vec<String>],
        force: bool,
    ) -> Result<SearchResponse> {
        let url = self.search_facets_url(query, index, offset, limit, facets)?;
        self.get_json_url(&url, SEARCH_TTL, force).await
    }

    pub fn search_facets_url(
        &self,
        query: &str,
        index: &str,
        offset: u64,
        limit: u64,
        facets: &[Vec<String>],
    ) -> Result<String> {
        let mut url = Url::parse(&format!("{}/search", self.base))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("query", query);
            pairs.append_pair(
                "index",
                if SEARCH_INDEXES.contains(&index) {
                    index
                } else {
                    "relevance"
                },
            );
            pairs.append_pair("offset", &offset.min(10_000).to_string());
            pairs.append_pair("limit", &limit.clamp(1, 100).to_string());
            if !facets.is_empty() {
                pairs.append_pair("facets", &serde_json::to_string(facets)?);
            }
        }
        Ok(url.into())
    }

    pub async fn project(&self, id_or_slug: &str) -> Result<Project> {
        let id = validate_path_segment(id_or_slug)?;
        let url = format!("{}/project/{}", self.base, id);
        self.get_json_url(&url, PROJECT_TTL, false)
            .await
            .with_context(|| format!("Не удалось получить проект Modrinth {id_or_slug}"))
    }

    /// Fetch several projects in one request. The instance page uses this to
    /// fill in icons and side support for manifest entries created by older
    /// launcher versions.
    pub async fn projects(&self, ids: &[String]) -> Result<Vec<Project>> {
        let mut projects = Vec::new();
        // Keep request URLs short for large modpacks and stay inside the
        // documented batch shape.
        for chunk in ids.chunks(100) {
            if chunk.is_empty() {
                continue;
            }
            let mut url = Url::parse(&format!("{}/projects", self.base))?;
            url.query_pairs_mut()
                .append_pair("ids", &serde_json::to_string(chunk)?);
            let page: Vec<Project> = self
                .get_json_url(url.as_str(), PROJECT_TTL, false)
                .await
                .context("Не удалось получить проекты Modrinth")?;
            projects.extend(page);
        }
        Ok(projects)
    }

    pub async fn version(&self, version_id: &str) -> Result<Version> {
        let id = validate_path_segment(version_id)?;
        let url = format!("{}/version/{}", self.base, id);
        self.get_json_url(&url, VERSIONS_TTL, false)
            .await
            .with_context(|| format!("Не удалось получить версию Modrinth {version_id}"))
    }

    /// Match local file hashes to Modrinth versions. This lets the instance page
    /// show icons for content that is present on disk but missing from the
    /// launcher manifest.
    pub async fn versions_by_hashes(&self, hashes: &[String]) -> Result<BTreeMap<String, Version>> {
        let mut matched = BTreeMap::new();
        for chunk in hashes.chunks(100) {
            if chunk.is_empty() {
                continue;
            }
            let url = format!("{}/version_files", self.base);
            let body = serde_json::json!({
                "hashes": chunk,
                "algorithm": "sha1",
            });
            let bytes = self
                .post_bytes(&url, &body)
                .await
                .context("Не удалось сопоставить файлы с Modrinth")?;
            let page: BTreeMap<String, Version> = serde_json::from_slice(&bytes)
                .context("Modrinth вернул некорректный список версий для хешей")?;
            matched.extend(page);
        }
        Ok(matched)
    }

    /// Fetch project versions using the real `loaders` and `game_versions`
    /// arrays exposed by the API. No version is constructed locally.
    pub async fn project_versions(
        &self,
        project_id: &str,
        loaders: &[String],
        game_versions: &[String],
        force: bool,
    ) -> Result<Vec<Version>> {
        let id = validate_path_segment(project_id)?;
        let mut url = Url::parse(&format!("{}/project/{}/version", self.base, id))?;
        {
            let mut query = url.query_pairs_mut();
            if !loaders.is_empty() {
                query.append_pair("loaders", &serde_json::to_string(loaders)?);
            }
            if !game_versions.is_empty() {
                query.append_pair("game_versions", &serde_json::to_string(game_versions)?);
            }
        }
        self.get_json_url(url.as_str(), VERSIONS_TTL, force).await
    }

    pub fn search_url(&self, filters: &SearchFilters) -> Result<String> {
        let mut url = Url::parse(&format!("{}/search", self.base))?;
        let plan = super::filter::build_facets(filters);
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("query", &filters.query);
            query.append_pair("index", &filters.index);
            query.append_pair("offset", &filters.offset.to_string());
            query.append_pair("limit", &filters.limit.to_string());
            if !plan.facets.is_empty() {
                query.append_pair("facets", &serde_json::to_string(&plan.facets)?);
            }
        }
        Ok(url.into())
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        ttl: Duration,
        force: bool,
    ) -> Result<T> {
        let url = format!("{}{}", self.base, path);
        self.get_json_url(&url, ttl, force).await
    }

    async fn get_json_url<T: DeserializeOwned>(
        &self,
        url: &str,
        ttl: Duration,
        force: bool,
    ) -> Result<T> {
        let path = self.cache_path(url);
        if !force {
            if let Ok(bytes) = std::fs::read(&path) {
                if is_fresh(&path, ttl) {
                    if let Ok(value) = serde_json::from_slice(&bytes) {
                        log::debug!("Кэш Modrinth: {url}");
                        return Ok(value);
                    }
                    log::warn!("Повреждён кэш Modrinth {url}; выполняется повторный запрос");
                }
            }
        }

        match self.fetch_bytes(url).await {
            Ok(bytes) => {
                let value = serde_json::from_slice(&bytes)
                    .with_context(|| format!("Modrinth вернул некорректный JSON: {url}"))?;
                util::write_bytes_atomic(&path, &bytes).with_context(|| {
                    format!("Не удалось записать кэш Modrinth {}", path.display())
                })?;
                Ok(value)
            }
            Err(error) => {
                // Stale metadata is preferable to an empty catalogue when the
                // network is temporarily unavailable.
                if let Ok(bytes) = std::fs::read(&path) {
                    if let Ok(value) = serde_json::from_slice(&bytes) {
                        log::warn!("Modrinth недоступен ({url}), используется кэш: {error:#}");
                        return Ok(value);
                    }
                }
                Err(error)
            }
        }
    }

    async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        self.fetch_bytes_request(url, None).await
    }

    async fn post_bytes(&self, url: &str, body: &serde_json::Value) -> Result<Vec<u8>> {
        self.fetch_bytes_request(url, Some(body)).await
    }

    async fn fetch_bytes_request(
        &self,
        url: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<Vec<u8>> {
        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 0..MAX_ATTEMPTS {
            self.wait_for_rate_limit().await;
            let request = match body {
                Some(body) => self.http.post(url).json(body),
                None => self.http.get(url),
            };
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(anyhow::Error::new(error));
                    if attempt + 1 < MAX_ATTEMPTS {
                        tokio::time::sleep(backoff(attempt)).await;
                    }
                    continue;
                }
            };
            let status = response.status();
            self.observe_rate_limit(&response);

            if status.is_success() {
                return response
                    .bytes()
                    .await
                    .map(|bytes| bytes.to_vec())
                    .with_context(|| format!("Ошибка чтения ответа {url}"));
            }

            if status == StatusCode::NOT_FOUND {
                return Err(anyhow!("не найдено (HTTP 404): {url}"));
            }

            let retry_after = rate_limit_delay(&response);
            let text = response.text().await.unwrap_or_default();
            let snippet: String = text.chars().take(300).collect();
            let error = anyhow!("HTTP {status}: {snippet}");

            if status == StatusCode::TOO_MANY_REQUESTS {
                let delay = retry_after.unwrap_or_else(|| backoff(attempt));
                log::warn!(
                    "Modrinth ограничил запросы; пауза {} мс ({url})",
                    delay.as_millis()
                );
                self.block_for(delay);
                last_error = Some(error);
                continue;
            }

            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::BAD_GATEWAY
            {
                last_error = Some(error);
                if attempt + 1 < MAX_ATTEMPTS {
                    tokio::time::sleep(backoff(attempt)).await;
                }
                continue;
            }

            return Err(error).with_context(|| format!("Запрос Modrinth отклонён: {url}"));
        }
        Err(last_error.unwrap_or_else(|| anyhow!("Неизвестная сетевая ошибка Modrinth")))
            .with_context(|| format!("Не удалось выполнить запрос {url}"))
    }

    fn cache_path(&self, url: &str) -> PathBuf {
        let digest = Sha256::digest(url.as_bytes());
        self.cache_dir.join(format!("{}.json", hex::encode(digest)))
    }

    async fn wait_for_rate_limit(&self) {
        let wait = {
            let state = self.rate.lock().unwrap_or_else(|error| error.into_inner());
            state
                .blocked_until
                .and_then(|until| until.checked_duration_since(Instant::now()))
        };
        if let Some(wait) = wait {
            tokio::time::sleep(wait + Duration::from_millis(60)).await;
        }
    }

    fn block_for(&self, duration: Duration) {
        let mut state = self.rate.lock().unwrap_or_else(|error| error.into_inner());
        let until = Instant::now() + duration;
        state.blocked_until = Some(match state.blocked_until {
            Some(current) if current > until => current,
            _ => until,
        });
    }

    fn observe_rate_limit(&self, response: &reqwest::Response) {
        let remaining = response
            .headers()
            .get("x-ratelimit-remaining")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok());
        if remaining == Some(0) {
            if let Some(delay) = response
                .headers()
                .get("x-ratelimit-reset")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse::<f64>().ok())
            {
                self.block_for(Duration::from_secs_f64(delay.max(1.0)));
            }
        }
    }
}

fn rate_limit_delay(response: &reqwest::Response) -> Option<Duration> {
    if let Some(value) = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_secs(value.min(60)));
    }
    response
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<f64>().ok())
        .map(|seconds| Duration::from_secs_f64(seconds.clamp(1.0, 60.0)))
}

fn backoff(attempt: usize) -> Duration {
    Duration::from_millis(300 * (1_u64 << attempt.min(4)))
}

fn is_fresh(path: &Path, ttl: Duration) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .map(|age| age < ttl)
        .unwrap_or(true)
}

fn validate_path_segment(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty()
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_".contains(character))
    {
        bail!("Некорректный идентификатор Modrinth: {value}");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modrinth::models::PROJECT_MOD;

    fn api() -> ModrinthApi {
        let temp = std::env::temp_dir().join("nexus-modrinth-api-test");
        ModrinthApi::new(temp, API_BASE).unwrap()
    }

    #[test]
    fn rejects_path_traversal_identifiers() {
        assert!(validate_path_segment("sodium").is_ok());
        assert!(validate_path_segment("../evil").is_err());
        assert!(validate_path_segment("a/b").is_err());
    }

    #[test]
    fn search_url_contains_encoded_facets() {
        let filters = SearchFilters {
            project_type: PROJECT_MOD.into(),
            game_version: Some("1.20.1".into()),
            loaders: vec!["fabric".into()],
            ..Default::default()
        }
        .sanitized();
        let url = api().search_url(&filters).unwrap();
        assert!(url.starts_with("https://api.modrinth.com/v2/search?"));
        assert!(url.contains("index=relevance"));
        assert!(url.contains("facets="));
        assert!(url.contains("project_type%3Amod") || url.contains("project_type:mod"));
    }

    #[tokio::test]
    #[ignore = "requires live Modrinth network access"]
    async fn live_tags_search_and_exact_versions() {
        let temp = tempfile::tempdir().unwrap();
        let api = ModrinthApi::new(temp.path().to_path_buf(), API_BASE).unwrap();
        let tags = api.tags().await.unwrap();
        assert!(!tags.categories.is_empty());
        assert!(!tags.loaders.is_empty());
        assert!(!tags.game_versions.is_empty());
        assert!(!tags.licenses.is_empty());

        let filters = SearchFilters {
            query: "sodium".into(),
            project_type: PROJECT_MOD.into(),
            game_version: Some("1.20.1".into()),
            loaders: vec!["fabric".into()],
            environment: "client".into(),
            ..Default::default()
        }
        .sanitized();
        let page = api.search(&filters, true).await.unwrap();
        assert!(!page.hits.is_empty());
        assert!(page.hits.iter().any(|hit| hit.slug == "sodium"));

        let project = api.project("sodium").await.unwrap();
        let versions = api
            .project_versions(
                &project.id,
                &["fabric".to_string()],
                &["1.20.1".to_string()],
                true,
            )
            .await
            .unwrap();
        assert!(!versions.is_empty());
        assert!(versions
            .iter()
            .all(|version| version.game_versions.iter().any(|value| value == "1.20.1")));
        assert!(versions
            .iter()
            .all(|version| version.loaders.iter().any(|value| value == "fabric")));
    }
}
