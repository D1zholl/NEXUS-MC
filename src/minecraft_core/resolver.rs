use std::collections::HashSet;

use anyhow::{bail, Context, Result};

use crate::metadata::MetadataCache;
use crate::minecraft_core::manifest::{fetch_version_json, find_version};
use crate::minecraft_core::types::{Library, VersionJson, VersionManifest};

/// Merge a child profile over its parent. Child values win; argument lists are
/// appended (parent first) and libraries with the same Maven artifact replace
/// the parent entry instead of creating duplicate classpath records.
pub fn merge_versions(parent: &VersionJson, child: &VersionJson) -> VersionJson {
    let mut libraries = parent.libraries.clone();
    for library in &child.libraries {
        let key = library_key(library);
        if let Some(index) = libraries.iter().position(|entry| library_key(entry) == key) {
            libraries[index] = library.clone();
        } else {
            libraries.push(library.clone());
        }
    }

    let arguments = match (&parent.arguments, &child.arguments) {
        (None, None) => None,
        (Some(parent), None) => Some(parent.clone()),
        (None, Some(child)) => Some(child.clone()),
        (Some(parent), Some(child)) => Some(crate::minecraft_core::types::Arguments {
            game: parent
                .game
                .iter()
                .chain(child.game.iter())
                .cloned()
                .collect(),
            jvm: parent.jvm.iter().chain(child.jvm.iter()).cloned().collect(),
            default_user_jvm: parent
                .default_user_jvm
                .iter()
                .chain(child.default_user_jvm.iter())
                .cloned()
                .collect(),
        }),
    };

    VersionJson {
        id: child.id.clone(),
        version_type: child
            .version_type
            .clone()
            .or_else(|| parent.version_type.clone()),
        inherits_from: None,
        main_class: child
            .main_class
            .clone()
            .or_else(|| parent.main_class.clone()),
        assets: child.assets.clone().or_else(|| parent.assets.clone()),
        asset_index: child
            .asset_index
            .clone()
            .or_else(|| parent.asset_index.clone()),
        downloads: if child.downloads.client.is_some() {
            child.downloads.clone()
        } else {
            parent.downloads.clone()
        },
        java_version: child
            .java_version
            .clone()
            .or_else(|| parent.java_version.clone()),
        libraries,
        arguments,
        minecraft_arguments: child
            .minecraft_arguments
            .clone()
            .or_else(|| parent.minecraft_arguments.clone()),
        logging: child.logging.clone().or_else(|| parent.logging.clone()),
        release_time: child
            .release_time
            .clone()
            .or_else(|| parent.release_time.clone()),
        time: child.time.clone().or_else(|| parent.time.clone()),
    }
}

fn library_key(library: &Library) -> String {
    let mut parts = library.name.split(':');
    let group = parts.next().unwrap_or_default();
    let artifact = parts.next().unwrap_or_default();
    let _version = parts.next();
    let classifier = parts.next().unwrap_or_default();
    format!("{group}:{artifact}:{classifier}")
}

/// Fetch the complete inheritance chain (Fabric profile -> vanilla version)
/// and merge it into one launchable metadata object.
pub async fn resolve_inheritance(
    cache: &MetadataCache,
    manifest: &VersionManifest,
    root: VersionJson,
) -> Result<VersionJson> {
    let mut chain = vec![root];
    let mut seen = HashSet::new();
    seen.insert(chain[0].id.clone());

    while let Some(parent_id) = chain
        .last()
        .and_then(|version| version.inherits_from.clone())
    {
        if !seen.insert(parent_id.clone()) {
            bail!("Циклическое наследование версий Minecraft: {parent_id}");
        }
        if chain.len() >= 8 {
            bail!("Слишком длинная цепочка наследования версий Minecraft");
        }
        let summary = find_version(manifest, &parent_id).ok_or_else(|| {
            anyhow::anyhow!("В официальном манифесте отсутствует родительская версия {parent_id}")
        })?;
        let parent = fetch_version_json(cache, summary)
            .await
            .with_context(|| format!("Не удалось загрузить родительскую версию {parent_id}"))?;
        chain.push(parent);
    }

    let mut resolved = chain
        .pop()
        .ok_or_else(|| anyhow::anyhow!("Пустая цепочка версий"))?;
    while let Some(child) = chain.pop() {
        resolved = merge_versions(&resolved, &child);
    }
    if resolved.main_class.as_deref().unwrap_or("").is_empty() {
        bail!("В метаданных версии отсутствует mainClass");
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::minecraft_core::types::{Argument, LibraryDownloads};

    fn empty_version(id: &str) -> VersionJson {
        VersionJson {
            id: id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn child_overrides_libraries_and_appends_arguments() {
        let mut parent = empty_version("1.21.4");
        parent.main_class = Some("net.minecraft.client.main.Main".into());
        parent.asset_index = Some(
            serde_json::from_value(serde_json::json!({
                "id":"19", "url":"https://example.invalid/index.json"
            }))
            .unwrap(),
        );
        parent.libraries = vec![
            Library {
                name: "org.ow2.asm:asm:9.7".into(),
                ..Default::default()
            },
            Library {
                name: "com.example:keep:1".into(),
                ..Default::default()
            },
        ];
        parent.arguments = Some(crate::minecraft_core::types::Arguments {
            game: vec![Argument::Plain("--game".into())],
            jvm: vec![Argument::Plain("-cp".into())],
            ..Default::default()
        });

        let mut child = empty_version("fabric-loader-test");
        child.inherits_from = Some("1.21.4".into());
        child.main_class = Some("net.fabricmc.loader.impl.launch.knot.KnotClient".into());
        child.libraries = vec![
            Library {
                name: "org.ow2.asm:asm:9.10.1".into(),
                downloads: LibraryDownloads::default(),
                ..Default::default()
            },
            Library {
                name: "net.fabricmc:fabric-loader:0.16.9".into(),
                ..Default::default()
            },
        ];
        child.arguments = Some(crate::minecraft_core::types::Arguments {
            game: vec![],
            jvm: vec![Argument::Plain("-DFabricMcEmu".into())],
            ..Default::default()
        });

        let merged = merge_versions(&parent, &child);
        assert_eq!(merged.id, "fabric-loader-test");
        assert_eq!(
            merged.main_class.as_deref(),
            Some("net.fabricmc.loader.impl.launch.knot.KnotClient")
        );
        assert_eq!(merged.libraries.len(), 3);
        assert_eq!(
            merged
                .libraries
                .iter()
                .find(|library| library.name.starts_with("org.ow2.asm"))
                .unwrap()
                .name,
            "org.ow2.asm:asm:9.10.1"
        );
        let arguments = merged.arguments.unwrap();
        assert_eq!(arguments.game.len(), 1);
        assert_eq!(arguments.jvm.len(), 2);
        assert!(merged.inherits_from.is_none());
        assert!(merged.asset_index.is_some());
    }
}
