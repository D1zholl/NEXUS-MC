use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};

use crate::util;

pub const MANIFEST_TTL: Duration = Duration::from_secs(30 * 60);
pub const FABRIC_TTL: Duration = Duration::from_secs(10 * 60);
pub const LOADER_INDEX_TTL: Duration = Duration::from_secs(20 * 60);
pub const RUNTIME_INDEX_TTL: Duration = Duration::from_secs(6 * 60 * 60);
pub const IMMUTABLE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// HTTP metadata cache with TTL, stale-on-network-error fallback and atomic
/// writes. Version manifests are small but fetched constantly during setup.
#[derive(Clone)]
pub struct MetadataCache {
    client: Client,
    cache_dir: PathBuf,
}

impl MetadataCache {
    pub fn new(cache_dir: PathBuf, client: Client) -> Result<Self> {
        std::fs::create_dir_all(&cache_dir)
            .with_context(|| format!("Не удалось создать кэш {}", cache_dir.display()))?;
        Ok(Self { client, cache_dir })
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    fn path_for(&self, url: &str) -> PathBuf {
        let digest = Sha256::digest(url.as_bytes());
        self.cache_dir.join(format!("{}.json", hex::encode(digest)))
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

    pub async fn get_bytes(
        &self,
        url: &str,
        ttl: Duration,
        force_refresh: bool,
        expected_sha1: Option<&str>,
    ) -> Result<Vec<u8>> {
        let path = self.path_for(url);
        if !force_refresh {
            if let Ok(bytes) = std::fs::read(&path) {
                if Self::is_fresh(&path, ttl) && checksum_matches(&bytes, expected_sha1) {
                    log::debug!("Кэш метаданных: {url}");
                    return Ok(bytes);
                }
            }
        }

        match self.fetch_bytes(url).await {
            Ok(bytes) => {
                if !checksum_matches(&bytes, expected_sha1) {
                    bail!(
                        "Контрольная сумма метаданных не совпала: {url}. Ожидалась {}",
                        expected_sha1.unwrap_or("")
                    );
                }
                util::write_bytes_atomic(&path, &bytes)
                    .with_context(|| format!("Не удалось записать кэш {}", path.display()))?;
                Ok(bytes)
            }
            Err(error) => {
                if let Ok(bytes) = std::fs::read(&path) {
                    if checksum_matches(&bytes, expected_sha1) {
                        log::warn!(
                            "Сеть недоступна ({url}), используется устаревший кэш: {error:#}"
                        );
                        return Ok(bytes);
                    }
                }
                Err(error).with_context(|| format!("Не удалось получить метаданные {url}"))
            }
        }
    }

    pub async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        ttl: Duration,
        force_refresh: bool,
    ) -> Result<T> {
        let bytes = self.get_bytes(url, ttl, force_refresh, None).await?;
        match serde_json::from_slice(&bytes) {
            Ok(value) => Ok(value),
            Err(first_error) if !force_refresh => {
                log::warn!(
                    "Повреждён кэш метаданных {url} ({first_error}); выполняется повторная загрузка"
                );
                let bytes = self.get_bytes(url, ttl, true, None).await?;
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("Сервер вернул некорректный JSON: {url}"))
            }
            Err(error) => {
                Err(error).with_context(|| format!("Сервер вернул некорректный JSON: {url}"))
            }
        }
    }

    pub async fn get_json_verified<T: DeserializeOwned>(
        &self,
        url: &str,
        ttl: Duration,
        sha1: &str,
    ) -> Result<T> {
        let bytes = self.get_bytes(url, ttl, false, Some(sha1)).await?;
        match serde_json::from_slice(&bytes) {
            Ok(value) => Ok(value),
            Err(first_error) => {
                log::warn!(
                    "Повреждён кэш метаданных {url} ({first_error}); выполняется повторная загрузка"
                );
                let bytes = self.get_bytes(url, ttl, true, Some(sha1)).await?;
                serde_json::from_slice(&bytes)
                    .with_context(|| format!("Сервер вернул некорректный JSON: {url}"))
            }
        }
    }

    pub async fn get_text(&self, url: &str, ttl: Duration, force_refresh: bool) -> Result<String> {
        let bytes = self.get_bytes(url, ttl, force_refresh, None).await?;
        String::from_utf8(bytes)
            .with_context(|| format!("Сервер вернул не текстовые данные: {url}"))
    }

    async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let mut last_error = None;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(350 * (1 << (attempt - 1)))).await;
            }
            let result = self.client.get(url).send().await;
            let response = match result {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(anyhow::Error::new(error));
                    continue;
                }
            };
            if !response.status().is_success() {
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                let snippet = text.chars().take(300).collect::<String>();
                let error = anyhow::anyhow!("HTTP {status}: {snippet}");
                if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    last_error = Some(error);
                    continue;
                }
                return Err(error).with_context(|| format!("Запрос отклонён: {url}"));
            }
            return response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .with_context(|| format!("Ошибка чтения ответа {url}"));
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Неизвестная сетевая ошибка")))
            .with_context(|| format!("Не удалось скачать {url}"))
    }
}

fn checksum_matches(bytes: &[u8], expected_sha1: Option<&str>) -> bool {
    match expected_sha1 {
        None => true,
        Some(expected) => {
            let actual = hex::encode(sha1::Sha1::digest(bytes));
            actual.eq_ignore_ascii_case(expected)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_validation() {
        let bytes = b"hello";
        let hash = hex::encode(sha1::Sha1::digest(bytes));
        assert!(checksum_matches(bytes, Some(&hash)));
        assert!(!checksum_matches(bytes, Some("00")));
        assert!(checksum_matches(bytes, None));
    }
}
