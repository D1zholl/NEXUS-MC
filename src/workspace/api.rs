//! HTTP client for the authenticated NEXUS Launcher API.
//!
//! Only endpoints documented by the NEXUS backend are used:
//! `POST /api/v1/launcher/auth/token`, `GET /api/v1/launcher/catalog`,
//! `/builds/{slug}`, `/builds/{slug}/releases`, manifests, `/icon` and
//! `/artifacts/{id}`. Unknown endpoints are not guessed.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use reqwest::{Client, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::downloader::DownloadRequest;
use crate::workspace::manifest::{
    validate_manifest, CatalogPage, ManifestFile, ReleasesPage, WorkspaceManifest,
};

const API_PREFIX: &str = "/api/v1/launcher";
const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_ICON_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub struct WorkspaceClient {
    base: Url,
    token: String,
    http: Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssuedToken {
    pub token: String,
    #[serde(default)]
    pub token_type: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub expires_at: Option<String>,
}

impl WorkspaceClient {
    /// Create a client for an authenticated launcher connection.
    ///
    /// The token is kept in memory only and is attached exclusively to requests
    /// on the configured NEXUS origin.
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        let base = normalize_base_url(base_url)?;
        let token = token.trim();
        if token.is_empty() {
            bail!("Токен NEXUS Workspace не задан");
        }
        if token.chars().any(char::is_whitespace) {
            bail!("Токен NEXUS Workspace содержит недопустимые символы");
        }
        let http = Client::builder()
            .user_agent(user_agent())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Не удалось создать HTTP-клиент NEXUS Workspace")?;
        Ok(Self {
            base,
            token: token.to_string(),
            http,
        })
    }

    pub fn base_url(&self) -> &str {
        self.base.as_str().trim_end_matches('/')
    }

    pub async fn catalog(&self) -> Result<CatalogPage> {
        let mut page: CatalogPage = self.get_json(&format!("{API_PREFIX}/catalog")).await?;
        page.count = page.builds.len();
        for build in &page.builds {
            crate::workspace::manifest::validate_slug(&build.slug)
                .with_context(|| format!("Некорректный slug в каталоге NEXUS: {}", build.slug))?;
            if let Some(release) = build.latest_release.as_deref() {
                crate::workspace::manifest::validate_release_version(release)
                    .with_context(|| format!("Некорректная версия релиза в каталоге: {release}"))?;
            }
            // The catalog is also a trust boundary: reject a server response
            // that could not possibly produce a valid manifest for this slug.
            if build.manifest_url.as_deref().is_some_and(|url| {
                url != format!("{API_PREFIX}/builds/{}/latest/manifest", build.slug)
            }) {
                bail!(
                    "Сервер вернул некорректный manifestUrl для сборки {}",
                    build.slug
                );
            }
        }
        Ok(page)
    }

    pub async fn build(&self, slug: &str) -> Result<Value> {
        validate_slug(slug)?;
        self.get_json(&format!("{API_PREFIX}/builds/{slug}")).await
    }

    pub async fn releases(&self, slug: &str) -> Result<ReleasesPage> {
        validate_slug(slug)?;
        self.get_json(&format!("{API_PREFIX}/builds/{slug}/releases"))
            .await
    }

    pub async fn manifest(&self, slug: &str, version: Option<&str>) -> Result<WorkspaceManifest> {
        validate_slug(slug)?;
        let path = match version {
            Some(version) => {
                validate_release_segment(version)?;
                format!("{API_PREFIX}/builds/{slug}/releases/{version}/manifest")
            }
            None => format!("{API_PREFIX}/builds/{slug}/latest/manifest"),
        };
        let manifest: WorkspaceManifest = self.get_json(&path).await?;
        validate_manifest(&manifest).with_context(|| format!("Манифест сборки {slug} отклонён"))?;
        if manifest.build.slug != slug {
            bail!(
                "Сервер вернул манифест другой сборки: ожидалась {slug}, получена {}",
                manifest.build.slug
            );
        }
        if let Some(version) = version {
            if manifest.build.release != version {
                bail!(
                    "Сервер вернул манифест релиза {}, а запрошен {version}",
                    manifest.build.release
                );
            }
        }
        Ok(manifest)
    }

    /// Download and validate the icon. Returns bytes and MIME type. The token is
    /// sent only to the configured NEXUS origin and redirects are disabled.
    pub async fn icon(&self, slug: &str) -> Result<(Vec<u8>, String)> {
        validate_slug(slug)?;
        let path = format!("{API_PREFIX}/builds/{slug}/icon");
        let url = self.api_url(&path)?;
        let response = self
            .http
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(USER_AGENT, user_agent())
            .send()
            .await
            .context("Не удалось загрузить иконку сборки")?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.response_error(response).await);
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            content_type.as_str(),
            "image/png" | "image/jpeg" | "image/webp"
        ) {
            bail!("Сервер вернул иконку с недопустимым Content-Type: {content_type:?}");
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_ICON_BYTES as u64)
        {
            bail!("Иконка сборки слишком большая");
        }
        let bytes = response
            .bytes()
            .await
            .context("Не удалось прочитать иконку сборки")?;
        if bytes.len() > MAX_ICON_BYTES {
            bail!("Иконка сборки слишком большая");
        }
        if !image_signature_matches(&bytes, &content_type) {
            bail!("Содержимое иконки не соответствует заявленному Content-Type");
        }
        Ok((bytes.to_vec(), content_type))
    }

    /// Prepare an integrity-checked artifact download for the existing downloader.
    ///
    /// `download_url` has already been validated as the exact relative API path
    /// for this artifact id, so a malicious server cannot redirect the bearer
    /// token to another host.
    pub fn artifact_request(
        &self,
        file: &ManifestFile,
        destination: std::path::PathBuf,
    ) -> Result<DownloadRequest> {
        let url = self.api_url(&file.download_url)?;
        Ok(DownloadRequest::new(url.to_string(), destination)
            .with_sha256(Some(file.sha256.clone()))
            .with_size(Some(file.size))
            .with_header("Authorization", format!("Bearer {}", self.token))
            .with_header("User-Agent", user_agent()))
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let url = self.api_url(path)?;
        let response = self
            .http
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {}", self.token))
            .header(USER_AGENT, user_agent())
            .send()
            .await
            .with_context(|| format!("Не удалось выполнить запрос {path}"))?;
        let status = response.status();
        if !status.is_success() {
            return Err(self.response_error(response).await);
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_JSON_BYTES as u64)
        {
            bail!("Ответ NEXUS Workspace слишком большой");
        }
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("Не удалось прочитать ответ {path}"))?;
        if bytes.len() > MAX_JSON_BYTES {
            bail!("Ответ NEXUS Workspace слишком большой");
        }
        let envelope: ApiEnvelope<T> = serde_json::from_slice(&bytes)
            .with_context(|| format!("Некорректный JSON от NEXUS Workspace ({path})"))?;
        Ok(envelope.data)
    }

    fn api_url(&self, relative: &str) -> Result<Url> {
        if !relative.starts_with('/') || relative.starts_with("//") {
            bail!("Некорректный относительный адрес NEXUS API: {relative}");
        }
        if relative.contains('\\')
            || relative.contains("..")
            || relative.contains('?')
            || relative.contains('#')
        {
            bail!("Некорректный относительный адрес NEXUS API: {relative}");
        }
        let url = self
            .base
            .join(relative)
            .with_context(|| format!("Не удалось построить URL {relative}"))?;
        if url.scheme() != self.base.scheme()
            || url.host_str() != self.base.host_str()
            || url.port_or_known_default() != self.base.port_or_known_default()
        {
            bail!("Адрес NEXUS API указывает на другой сервер");
        }
        Ok(url)
    }

    async fn response_error(&self, response: reqwest::Response) -> anyhow::Error {
        let status = response.status();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let body = response.text().await.unwrap_or_default();
        let parsed: Option<ApiErrorEnvelope> = serde_json::from_str(&body).ok();
        let message = parsed
            .as_ref()
            .map(|value| value.error.message.clone())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        let code = parsed
            .as_ref()
            .map(|value| value.error.code.clone())
            .filter(|value| !value.is_empty());
        let mut text = message;
        if let Some(code) = code {
            text = format!("{text} ({code})");
        }
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
            if let Some(retry) = retry_after {
                text = format!("{text}. Повторите через {retry} с");
            }
        }
        anyhow::anyhow!("NEXUS Workspace: {text}")
    }
}

/// Exchange a NEXUS username/password for a scoped launcher token.
///
/// The password is used once and never stored or logged. The returned token is
/// encrypted by the caller before it reaches disk.
pub async fn issue_token(base_url: &str, username: &str, password: &str) -> Result<IssuedToken> {
    let base = normalize_base_url(base_url)?;
    let username = username.trim();
    if username.is_empty() {
        bail!("Укажите логин NEXUS");
    }
    if password.is_empty() {
        bail!("Укажите пароль NEXUS");
    }
    let http = Client::builder()
        .user_agent(user_agent())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("Не удалось создать HTTP-клиент NEXUS Workspace")?;
    let url = base.join(&format!("{API_PREFIX}/auth/token"))?;
    let response = http
        .post(url)
        .header(USER_AGENT, user_agent())
        .json(&serde_json::json!({
            "name": format!("NEXUS MC {}", crate::LAUNCHER_VERSION),
            "username": username,
            "password": password,
            "scopes": ["launcher.catalog", "launcher.artifacts"],
            "expiresInHours": 720,
        }))
        .send()
        .await
        .context("Не удалось подключиться к NEXUS Workspace")?;
    let status = response.status();
    let body = response
        .bytes()
        .await
        .context("Не удалось прочитать ответ авторизации NEXUS")?;
    if !status.is_success() {
        let parsed: Option<ApiErrorEnvelope> = serde_json::from_slice(&body).ok();
        let message = parsed
            .map(|value| value.error.message)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        bail!("Не удалось получить токен NEXUS: {message}");
    }
    let envelope: ApiEnvelope<IssuedToken> =
        serde_json::from_slice(&body).context("Некорректный ответ авторизации NEXUS")?;
    if envelope.data.token.trim().is_empty() {
        bail!("NEXUS вернул пустой токен");
    }
    Ok(envelope.data)
}

pub fn normalize_base_url(value: &str) -> Result<Url> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("Укажите адрес сервера NEXUS Workspace");
    }
    let mut url = Url::parse(trimmed).context("Некорректный адрес NEXUS Workspace")?;
    if !matches!(url.scheme(), "http" | "https") {
        bail!("Адрес NEXUS Workspace должен использовать http или https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("Адрес NEXUS Workspace не должен содержать логин или пароль");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("Адрес NEXUS Workspace не должен содержать query или fragment");
    }
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("В адресе NEXUS Workspace нет хоста"))?
        .to_string();
    if url.scheme() == "http" && !is_local_host(&host) {
        bail!("HTTP разрешён только для локального сервера NEXUS; используйте HTTPS");
    }
    if url.path().is_empty() {
        url.set_path("/");
    }
    Ok(url)
}

fn is_local_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".local") || host == "::1" {
        return true;
    }
    if let Ok(address) = host.parse::<std::net::Ipv4Addr>() {
        let octets = address.octets();
        return address.is_loopback()
            || address.is_private()
            || (octets[0] == 169 && octets[1] == 254)
            || (octets[0] == 100 && (64..=127).contains(&octets[1]));
    }
    false
}

fn validate_slug(slug: &str) -> Result<()> {
    crate::workspace::manifest::validate_slug(slug)
}

fn validate_release_segment(value: &str) -> Result<()> {
    crate::workspace::manifest::validate_release_version(value)
        .map_err(|_| anyhow::anyhow!("Некорректная версия релиза: {value}"))
}

fn user_agent() -> String {
    format!(
        "NexusMC/{} (Minecraft Java launcher)",
        crate::LAUNCHER_VERSION
    )
}

fn image_signature_matches(bytes: &[u8], content_type: &str) -> bool {
    match content_type {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/webp" => bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

#[derive(Deserialize)]
struct ApiEnvelope<T> {
    data: T,
}

#[derive(Deserialize)]
struct ApiErrorEnvelope {
    error: ApiErrorBody,
}

#[derive(Deserialize)]
struct ApiErrorBody {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    #[test]
    fn base_url_validation_rejects_credentials_and_external_http() {
        assert!(normalize_base_url("https://nexus.example.com").is_ok());
        assert!(normalize_base_url("http://127.0.0.1:8080").is_ok());
        assert!(normalize_base_url("http://nexus.example.com").is_err());
        assert!(normalize_base_url("https://user:pass@nexus.example.com").is_err());
        assert!(normalize_base_url("https://nexus.example.com/?x=1").is_err());
        assert!(normalize_base_url("ftp://nexus.example.com").is_err());
    }

    #[test]
    fn api_relative_url_stays_on_origin() {
        let client = WorkspaceClient::new("https://nexus.example.com/", "nxl_test").unwrap();
        let url = client
            .api_url("/api/v1/launcher/builds/demo/latest/manifest")
            .unwrap();
        assert_eq!(url.host_str(), Some("nexus.example.com"));
        assert!(client.api_url("https://evil.example/x").is_err());
        assert!(client.api_url("//evil.example/x").is_err());
        assert!(client
            .api_url("/api/v1/launcher/artifacts/..%2f..%2fsecret")
            .is_err());
    }

    #[tokio::test]
    async fn catalog_and_manifest_require_the_launcher_bearer_token() {
        let body = r#"{
          "success": true,
          "data": {
            "schema_version": "1.0",
            "build": {
              "id": "11111111-1111-4111-8111-111111111111",
              "slug": "demo-pack",
              "name": "Demo Pack",
              "release": "1.0.0",
              "changelog": ""
            },
            "minecraft": { "version": "1.20.1" },
            "loader": { "type": "vanilla", "version": "" },
            "java": { "major": 17, "min": 17, "notes": "" },
            "files": [{
              "id": "22222222-2222-4222-8222-222222222222",
              "path": "mods/example.jar",
              "category": "mods",
              "side": "both",
              "required": true,
              "size": 1,
              "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
              "download_url": "/api/v1/launcher/artifacts/22222222-2222-4222-8222-222222222222"
            }]
          }
        }"#;
        let catalog = r#"{
          "success": true,
          "data": {
            "builds": [{
              "id": "11111111-1111-4111-8111-111111111111",
              "slug": "demo-pack",
              "name": "Demo Pack",
              "description": "",
              "category": "tech",
              "minecraft": { "version": "1.20.1" },
              "loader": { "type": "vanilla", "version": "" },
              "java": { "major": 17, "min": 17, "notes": "" },
              "latestRelease": "1.0.0",
              "latestReleaseId": "33333333-3333-4333-8333-333333333333",
              "publishedAt": "2026-01-01T00:00:00Z",
              "fileCount": 1,
              "totalBytes": 1,
              "manifestUrl": "/api/v1/launcher/builds/demo-pack/latest/manifest"
            }],
            "count": 1
          }
        }"#;
        let server = MockApi::start(catalog.to_string(), body.to_string());
        let client = WorkspaceClient::new(&server.base(), "nxl_good").unwrap();
        let page = client.catalog().await.unwrap();
        assert_eq!(page.builds.len(), 1);
        let manifest = client.manifest("demo-pack", None).await.unwrap();
        assert_eq!(manifest.build.release, "1.0.0");
        assert!(server.saw_authorization());

        let bad = WorkspaceClient::new(&server.base(), "nxl_bad").unwrap();
        let error = bad.catalog().await.unwrap_err();
        assert!(format!("{error:#}").contains("LAUNCHER_SCOPE_REQUIRED"));
    }

    struct MockApi {
        address: std::net::SocketAddr,
        authorized: Arc<std::sync::Mutex<bool>>,
    }

    impl MockApi {
        fn start(catalog: String, manifest: String) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let authorized = Arc::new(std::sync::Mutex::new(false));
            let flag = Arc::clone(&authorized);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut buffer = Vec::new();
                    let mut chunk = [0_u8; 2048];
                    while let Ok(read) = stream.read(&mut chunk) {
                        if read == 0 {
                            break;
                        }
                        buffer.extend_from_slice(&chunk[..read]);
                        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buffer);
                    let mut lines = text.lines();
                    let request_line = lines.next().unwrap_or("");
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    let good = lines.any(|line| {
                        line.to_ascii_lowercase()
                            .starts_with("authorization: bearer nxl_good")
                    });
                    if good {
                        *flag.lock().unwrap() = true;
                    }
                    let (status, payload, content_type) = if !good {
                        (
                            "403 Forbidden",
                            r#"{"success":false,"error":{"code":"LAUNCHER_SCOPE_REQUIRED","message":"scope required"}}"#,
                            "application/json",
                        )
                    } else if path.ends_with("/catalog") {
                        ("200 OK", catalog.as_str(), "application/json")
                    } else if path.ends_with("/latest/manifest") {
                        ("200 OK", manifest.as_str(), "application/json")
                    } else {
                        (
                            "404 Not Found",
                            r#"{"success":false,"error":{"code":"NOT_FOUND","message":"not found"}}"#,
                            "application/json",
                        )
                    };
                    let header = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(payload.as_bytes());
                }
            });
            Self {
                address,
                authorized,
            }
        }

        fn base(&self) -> String {
            format!("http://{}", self.address)
        }

        fn saw_authorization(&self) -> bool {
            *self.authorized.lock().unwrap()
        }
    }
}
