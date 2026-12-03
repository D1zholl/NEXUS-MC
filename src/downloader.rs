use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest::header::{CONTENT_RANGE, RANGE};
use reqwest::{Client, StatusCode};
use tokio::io::AsyncWriteExt;

use crate::util;

#[derive(Clone)]
pub struct DownloadRequest {
    pub url: String,
    pub destination: PathBuf,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    pub sha512: Option<String>,
    pub md5: Option<String>,
    pub size: Option<u64>,
    /// Extra headers for API-authenticated downloads. Values are secrets and
    /// must never be logged, so this type implements `Debug` manually.
    pub headers: Vec<(String, String)>,
}

impl std::fmt::Debug for DownloadRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DownloadRequest")
            .field("url", &self.url)
            .field("destination", &self.destination)
            .field("sha1", &self.sha1)
            .field("sha256", &self.sha256)
            .field("sha512", &self.sha512)
            .field("md5", &self.md5)
            .field("size", &self.size)
            .field(
                "headers",
                &self
                    .headers
                    .iter()
                    .map(|(name, _)| name)
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl DownloadRequest {
    pub fn new(url: impl Into<String>, destination: PathBuf) -> Self {
        Self {
            url: url.into(),
            destination,
            sha1: None,
            sha256: None,
            sha512: None,
            md5: None,
            size: None,
            headers: Vec::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_sha1(mut self, sha1: Option<String>) -> Self {
        self.sha1 = sha1;
        self
    }

    pub fn with_sha256(mut self, sha256: Option<String>) -> Self {
        self.sha256 = sha256;
        self
    }

    pub fn with_sha512(mut self, sha512: Option<String>) -> Self {
        self.sha512 = sha512;
        self
    }

    pub fn with_md5(mut self, md5: Option<String>) -> Self {
        self.md5 = md5;
        self
    }

    pub fn with_size(mut self, size: Option<u64>) -> Self {
        self.size = size;
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct BatchProgress {
    pub label: String,
    pub current_file: String,
    pub completed_files: u64,
    pub total_files: u64,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
}

pub type ProgressCallback = Arc<dyn Fn(BatchProgress) + Send + Sync>;

struct BatchState {
    label: String,
    total_files: u64,
    total_bytes: u64,
    completed_files: AtomicU64,
    downloaded_bytes: AtomicU64,
    current_file: Mutex<String>,
    last_report: Mutex<Instant>,
    callback: Option<ProgressCallback>,
}

impl BatchState {
    fn report(&self) {
        let Some(callback) = &self.callback else {
            return;
        };
        let now = Instant::now();
        {
            let mut last = self.last_report.lock().unwrap_or_else(|e| e.into_inner());
            if now.duration_since(*last) < Duration::from_millis(120) {
                return;
            }
            *last = now;
        }
        callback(self.snapshot());
    }

    fn force_report(&self) {
        if let Some(callback) = &self.callback {
            callback(self.snapshot());
        }
    }

    fn snapshot(&self) -> BatchProgress {
        BatchProgress {
            label: self.label.clone(),
            current_file: self
                .current_file
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            completed_files: self.completed_files.load(Ordering::Relaxed),
            total_files: self.total_files,
            downloaded_bytes: self.downloaded_bytes.load(Ordering::Relaxed),
            total_bytes: self.total_bytes,
        }
    }

    fn add_bytes(&self, bytes: u64) {
        self.downloaded_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.report();
    }

    fn complete_file(&self) {
        self.completed_files.fetch_add(1, Ordering::Relaxed);
        self.force_report();
    }

    fn set_current(&self, name: String) {
        *self.current_file.lock().unwrap_or_else(|e| e.into_inner()) = name;
    }

    fn finish(&self) {
        self.completed_files
            .store(self.total_files, Ordering::Relaxed);
        self.downloaded_bytes
            .store(self.total_bytes, Ordering::Relaxed);
        self.force_report();
    }
}

#[derive(Clone)]
pub struct Downloader {
    client: Client,
    retries: usize,
    concurrency: usize,
}

impl Downloader {
    pub fn new(concurrency: usize) -> Result<Self> {
        Self::build(concurrency, reqwest::redirect::Policy::limited(10))
    }

    /// Client that refuses redirects. Used for NEXUS Workspace artifacts: an
    /// artifact URL must never be able to forward the bearer token elsewhere.
    pub fn without_redirects(concurrency: usize) -> Result<Self> {
        Self::build(concurrency, reqwest::redirect::Policy::none())
    }

    fn build(concurrency: usize, redirects: reqwest::redirect::Policy) -> Result<Self> {
        let client = Client::builder()
            .user_agent(format!(
                "NexusMC/{} (Minecraft Java launcher)",
                crate::LAUNCHER_VERSION
            ))
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(15 * 60))
            .pool_max_idle_per_host(concurrency.max(4))
            .redirect(redirects)
            .build()
            .context("Не удалось создать HTTP-клиент")?;
        Ok(Self {
            client,
            retries: 4,
            concurrency: concurrency.clamp(1, 16),
        })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn concurrency(&self) -> usize {
        self.concurrency
    }

    /// Download a single file. Existing valid files are never overwritten.
    pub async fn download_one(&self, request: &DownloadRequest) -> Result<()> {
        if let Some(parent) = request.destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Не удалось создать каталог {}", parent.display()))?;
        }

        let dest = request.destination.clone();
        let sha1 = request.sha1.clone();
        let sha256 = request.sha256.clone();
        let sha512 = request.sha512.clone();
        let md5 = request.md5.clone();
        let size = request.size;
        if tokio::task::spawn_blocking(move || {
            util::verify_file_all(
                &dest,
                sha1.as_deref(),
                sha256.as_deref(),
                sha512.as_deref(),
                md5.as_deref(),
                size,
            )
        })
        .await
        .unwrap_or(false)
        {
            log::debug!("Файл уже корректен: {}", request.destination.display());
            return Ok(());
        }

        let part = part_path(&request.destination);
        if let Ok(metadata) = tokio::fs::metadata(&part).await {
            if let Some(expected) = request.size {
                if metadata.len() > expected {
                    let _ = tokio::fs::remove_file(&part).await;
                }
            }
        }
        if let Ok(metadata) = tokio::fs::metadata(&request.destination).await {
            if metadata.is_file() {
                // It exists but failed the hash check (or size check).
                let _ = tokio::fs::remove_file(&request.destination).await;
            }
        }

        let mut last_error: Option<anyhow::Error> = None;
        for attempt in 0..=self.retries {
            if attempt > 0 {
                let delay = Duration::from_millis(500 * (1 << (attempt - 1).min(3)));
                log::warn!(
                    "Повторная загрузка {} ({}/{}): {}",
                    request.url,
                    attempt + 1,
                    self.retries + 1,
                    last_error
                        .as_ref()
                        .map(|error| format!("{error:#}"))
                        .unwrap_or_default()
                );
                tokio::time::sleep(delay).await;
            }
            match self.download_attempt(request, &part).await {
                Ok(()) => {
                    // Re-check with the expected hashes before publishing.
                    let part_check = part.clone();
                    let sha1 = request.sha1.clone();
                    let sha256 = request.sha256.clone();
                    let sha512 = request.sha512.clone();
                    let md5 = request.md5.clone();
                    let size = request.size;
                    let valid = tokio::task::spawn_blocking(move || {
                        util::verify_file_all(
                            &part_check,
                            sha1.as_deref(),
                            sha256.as_deref(),
                            sha512.as_deref(),
                            md5.as_deref(),
                            size,
                        )
                    })
                    .await
                    .unwrap_or(false);
                    if !valid {
                        let _ = tokio::fs::remove_file(&part).await;
                        last_error = Some(anyhow::anyhow!(
                            "файл повреждён после загрузки (не совпала контрольная сумма)"
                        ));
                        continue;
                    }
                    if tokio::fs::rename(&part, &request.destination)
                        .await
                        .is_err()
                    {
                        // Try once more after removing a possible stale target.
                        let _ = tokio::fs::remove_file(&request.destination).await;
                        tokio::fs::rename(&part, &request.destination)
                            .await
                            .with_context(|| {
                                format!(
                                    "Не удалось переименовать {} в {}",
                                    part.display(),
                                    request.destination.display()
                                )
                            })?;
                    }
                    log::debug!(
                        "Загружен {} ({} байт)",
                        request.destination.display(),
                        request.size.unwrap_or(0)
                    );
                    return Ok(());
                }
                Err(error) => {
                    let retryable = error
                        .downcast_ref::<Retryable>()
                        .map(|retryable| retryable.0)
                        .unwrap_or(true);
                    log::warn!("Ошибка загрузки {}: {error:#}", request.url);
                    if !retryable {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("Не удалось загрузить {}", request.url)))
            .with_context(|| format!("Загрузка не удалась после {} попыток", self.retries + 1))
    }

    async fn download_attempt(&self, request: &DownloadRequest, part: &Path) -> Result<()> {
        let existing = tokio::fs::metadata(part)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let mut builder = self.client.get(&request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        if existing > 0 {
            builder = builder.header(RANGE, format!("bytes={existing}-"));
        }
        let response = builder
            .send()
            .await
            .with_context(|| format!("Сетевая ошибка при запросе {}", request.url))?;
        let status = response.status();

        if status == StatusCode::RANGE_NOT_SATISFIABLE && existing > 0 {
            // Perhaps the previous download was already complete.
            if let Some(expected) = request.size {
                if existing == expected {
                    return Ok(());
                }
            }
            let _ = tokio::fs::remove_file(part).await;
            return Err(Retryable(
                true,
                anyhow::anyhow!("сервер отклонил продолжение загрузки"),
            )
            .into());
        }
        if status == StatusCode::NOT_FOUND {
            return Err(Retryable(
                false,
                anyhow::anyhow!("файл не найден (HTTP 404): {}", request.url),
            )
            .into());
        }
        if !status.is_success() {
            let retry = status.is_server_error()
                || status == StatusCode::TOO_MANY_REQUESTS
                || status == StatusCode::REQUEST_TIMEOUT;
            return Err(Retryable(
                retry,
                anyhow::anyhow!("HTTP {status} при загрузке {}", request.url),
            )
            .into());
        }

        let resumed = status == StatusCode::PARTIAL_CONTENT && existing > 0;
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).write(true);
        if resumed {
            options.append(true);
        } else {
            options.truncate(true);
        }
        let mut file = options
            .open(part)
            .await
            .with_context(|| format!("Не удалось открыть {}", part.display()))?;

        let mut content_length = response.content_length();
        if let Some(range) = response.headers().get(CONTENT_RANGE) {
            // `bytes start-end/total` - use total when the server sends it.
            if let Ok(range) = range.to_str() {
                if let Some(total) = range.rsplit('/').next() {
                    if let Ok(total) = total.parse::<u64>() {
                        content_length = Some(total);
                    }
                }
            }
        }
        if let (Some(expected), Some(actual)) = (request.size, content_length) {
            if !resumed && actual != expected {
                log::debug!(
                    "Размер {} по HTTP ({actual}) отличается от метаданных ({expected})",
                    request.url
                );
            }
        }

        let mut stream = response.bytes_stream();
        let mut transferred = 0_u64;
        while let Some(chunk) = stream.next().await {
            let chunk = chunk
                .with_context(|| format!("Соединение прервано при загрузке {}", request.url))?;
            file.write_all(&chunk)
                .await
                .with_context(|| format!("Не удалось записать {}", part.display()))?;
            transferred += chunk.len() as u64;
            if let Some(expected) = request.size {
                let current = existing + transferred;
                if current > expected {
                    drop(file);
                    let _ = tokio::fs::remove_file(part).await;
                    return Err(Retryable(
                        false,
                        anyhow::anyhow!(
                            "Сервер передал больше данных, чем ожидалось ({} > {expected})",
                            current
                        ),
                    )
                    .into());
                }
            }
        }
        file.flush()
            .await
            .with_context(|| format!("Не удалось сохранить {}", part.display()))?;
        file.sync_all().await.ok();
        Ok(())
    }

    /// Download a set of files with bounded parallelism. Duplicate destinations
    /// are coalesced, which protects against overlapping metadata entries.
    pub async fn download_all(
        &self,
        requests: Vec<DownloadRequest>,
        label: &str,
        callback: Option<ProgressCallback>,
    ) -> Result<()> {
        let mut unique: HashMap<PathBuf, DownloadRequest> = HashMap::new();
        for request in requests {
            if let Some(previous) = unique.get(&request.destination) {
                if previous.url != request.url
                    || previous.sha1 != request.sha1
                    || previous.sha256 != request.sha256
                    || previous.sha512 != request.sha512
                    || previous.md5 != request.md5
                    || previous.size != request.size
                    || previous.headers != request.headers
                {
                    bail!(
                        "Конфликт метаданных для {}: {} и {}",
                        request.destination.display(),
                        previous.url,
                        request.url
                    );
                }
                continue;
            }
            unique.insert(request.destination.clone(), request);
        }
        let requests: Vec<_> = unique.into_values().collect();
        let total_files = requests.len() as u64;
        let total_bytes = requests.iter().filter_map(|request| request.size).sum();
        let state = Arc::new(BatchState {
            label: label.to_string(),
            total_files,
            total_bytes,
            completed_files: AtomicU64::new(0),
            downloaded_bytes: AtomicU64::new(0),
            current_file: Mutex::new(String::new()),
            last_report: Mutex::new(Instant::now() - Duration::from_secs(1)),
            callback,
        });
        state.force_report();

        let mut stream = futures_util::stream::iter(requests.into_iter().map(|request| {
            let downloader = self.clone();
            let state = Arc::clone(&state);
            async move {
                let name = request
                    .destination
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| request.destination.display().to_string());
                state.set_current(name);
                state.report();
                let result = downloader.download_one(&request).await;
                if result.is_ok() {
                    if let Some(size) = request.size {
                        state.add_bytes(size);
                    }
                    state.complete_file();
                }
                result
            }
        }))
        .buffer_unordered(self.concurrency);

        let mut first_error = None;
        while let Some(result) = stream.next().await {
            if let Err(error) = result {
                if first_error.is_none() {
                    first_error = Some(error);
                    break;
                }
            }
        }
        drop(stream);
        if let Some(error) = first_error {
            return Err(error).with_context(|| format!("Не удалось завершить этап «{label}»"));
        }
        state.finish();
        log::info!(
            "Этап «{label}» завершён: {total_files} файлов, {}",
            util::format_bytes(total_bytes)
        );
        Ok(())
    }
}

#[derive(Debug)]
struct Retryable(bool, anyhow::Error);

impl std::fmt::Display for Retryable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.1)
    }
}

impl std::error::Error for Retryable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.1.as_ref())
    }
}

fn part_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_string());
    path.with_file_name(format!("{name}.part"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_path_keeps_extension() {
        assert_eq!(
            part_path(Path::new("C:/x/a.jar")),
            PathBuf::from("C:/x/a.jar.part")
        );
    }

    #[tokio::test]
    async fn resumes_partial_download_and_verifies_hash() {
        use sha1::Digest;
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let data = b"resumable-download-payload";
        let sha1 = hex::encode(sha1::Sha1::digest(data));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let expected_prefix = data[..7].to_vec();
        let body = data[7..].to_vec();
        let total = data.len();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(request.contains("range: bytes=7-"));
            let header = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 7-{}/{}\r\nConnection: close\r\n\r\n",
                body.len(),
                total - 1,
                total
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("payload.bin");
        let partial = dir.path().join("payload.bin.part");
        std::fs::write(&partial, &expected_prefix).unwrap();
        let downloader = Downloader::new(1).unwrap();
        let request =
            DownloadRequest::new(format!("http://{address}/payload.bin"), destination.clone())
                .with_sha1(Some(sha1))
                .with_size(Some(data.len() as u64));
        downloader.download_one(&request).await.unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), data.to_vec());
        server.join().unwrap();
    }

    #[test]
    fn batch_progress_is_clamped() {
        let state = BatchState {
            label: "test".into(),
            total_files: 2,
            total_bytes: 10,
            completed_files: AtomicU64::new(0),
            downloaded_bytes: AtomicU64::new(0),
            current_file: Mutex::new(String::new()),
            last_report: Mutex::new(Instant::now()),
            callback: None,
        };
        state.complete_file();
        state.finish();
        let snapshot = state.snapshot();
        assert_eq!(snapshot.completed_files, 2);
        assert_eq!(snapshot.downloaded_bytes, 10);
    }
}
