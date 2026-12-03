use anyhow::{bail, Context, Result};

use crate::metadata::{MetadataCache, MANIFEST_TTL};
use crate::minecraft_core::types::{VersionJson, VersionManifest, VersionSummary};

pub async fn fetch_manifest(
    cache: &MetadataCache,
    url: &str,
    force_refresh: bool,
) -> Result<VersionManifest> {
    let manifest: VersionManifest = cache
        .get_json(url, MANIFEST_TTL, force_refresh)
        .await
        .context("Не удалось получить официальный список версий Minecraft")?;
    if manifest.versions.is_empty() {
        bail!("Официальный манифест Minecraft не содержит версий");
    }
    Ok(manifest)
}

pub fn find_version<'a>(manifest: &'a VersionManifest, id: &str) -> Option<&'a VersionSummary> {
    manifest.versions.iter().find(|version| version.id == id)
}

pub async fn fetch_version_json(
    cache: &MetadataCache,
    summary: &VersionSummary,
) -> Result<VersionJson> {
    let json: VersionJson = if let Some(sha1) = summary.sha1.as_deref() {
        cache
            .get_json_verified(&summary.url, crate::metadata::IMMUTABLE_TTL, sha1)
            .await
            .with_context(|| format!("Не удалось загрузить метаданные Minecraft {}", summary.id))?
    } else {
        cache
            .get_json(&summary.url, crate::metadata::IMMUTABLE_TTL, false)
            .await
            .with_context(|| format!("Не удалось загрузить метаданные Minecraft {}", summary.id))?
    };
    if json.id != summary.id {
        bail!(
            "Метаданные версии не совпадают: запрошена {}, получена {}",
            summary.id,
            json.id
        );
    }
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_json_can_be_parsed() {
        let json = r#"{
          "latest": {"release": "1.21.4", "snapshot": "25w02a"},
          "versions": [
            {"id":"1.21.4","type":"release","url":"https://example.invalid/v.json","time":"2024-12-03T10:12:57+00:00","releaseTime":"2024-12-03T10:12:57+00:00","sha1":"abc"}
          ]
        }"#;
        let manifest: VersionManifest = serde_json::from_str(json).unwrap();
        assert!(find_version(&manifest, "1.21.4").is_some());
        assert!(find_version(&manifest, "1.20").is_none());
    }
}
