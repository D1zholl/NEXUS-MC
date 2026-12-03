//! Facet construction and strict compatibility checks.
//!
//! Modrinth's search facets are AND groups that contain OR values. The UI
//! exposes multiple categories and loaders, therefore every selected value is
//! OR-ed inside its own group while different filter groups are AND-ed. Exact
//! Minecraft/loader compatibility is re-checked against every version's real
//! `game_versions` and `loaders` arrays before a version can be installed.

use serde_json::Value;

use super::models::{self, Project, Version};
use super::search::{loader_key, SearchFilters};
use crate::instance_manager::{Instance, LoaderKind};

const MOD_LOADERS: [&str; 9] = [
    "fabric",
    "forge",
    "neoforge",
    "quilt",
    "liteloader",
    "rift",
    "modloader",
    "niloader",
    "ornithe",
];
const SHADER_LOADERS: [&str; 3] = ["iris", "optifine", "canvas"];

#[derive(Clone, Debug, Default)]
pub struct FacetPlan {
    pub facets: Vec<Vec<String>>,
    pub note: Option<String>,
    pub empty: bool,
}

/// Map UI loader names to the loader tokens stored by Modrinth.
///
/// Resource packs are loader-independent. Shaders use Iris/Optifine/Canvas as
/// their loader tokens regardless of the mod loader of the host instance.
pub fn loader_tokens_for(project_type: &str, selected: &[String]) -> Vec<String> {
    let selected: Vec<String> = selected
        .iter()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
        .collect();
    match project_type {
        models::PROJECT_RESOURCEPACK => Vec::new(),
        models::PROJECT_SHADER => {
            let modded = selected.iter().any(|value| {
                matches!(
                    value.as_str(),
                    "fabric" | "forge" | "neoforge" | "quilt" | "liteloader" | "rift"
                )
            });
            if selected.is_empty() {
                Vec::new()
            } else if modded {
                SHADER_LOADERS
                    .iter()
                    .map(|value| value.to_string())
                    .collect()
            } else {
                vec!["optifine".to_string(), "canvas".to_string()]
            }
        }
        _ => selected
            .into_iter()
            .filter(|value| value != "vanilla" && value != "minecraft")
            .filter(|value| MOD_LOADERS.contains(&value.as_str()))
            .collect(),
    }
}

pub fn game_loader_token(loader: LoaderKind) -> &'static str {
    loader_key(loader)
}

/// Loader filters used when requesting `/project/{id}/version`.
pub fn version_request_loaders(project_type: &str, loader: LoaderKind) -> Vec<String> {
    match project_type {
        models::PROJECT_RESOURCEPACK => Vec::new(),
        models::PROJECT_SHADER => SHADER_LOADERS
            .iter()
            .map(|value| value.to_string())
            .collect(),
        _ => {
            if loader == LoaderKind::Vanilla {
                Vec::new()
            } else {
                vec![game_loader_token(loader).to_string()]
            }
        }
    }
}

pub fn build_facets(filters: &SearchFilters) -> FacetPlan {
    let mut facets: Vec<Vec<String>> = Vec::new();
    let mut note = None;
    let mut empty = false;

    facets.push(vec![format!("project_type:{}", filters.project_type)]);

    if let Some(version) = filters.game_version.as_deref() {
        facets.push(vec![format!("versions:{version}")]);
    }

    let tokens = loader_tokens_for(&filters.project_type, &filters.loaders);
    if matches!(
        filters.project_type.as_str(),
        models::PROJECT_MOD | models::PROJECT_MODPACK
    ) && tokens.is_empty()
    {
        let only_vanilla = !filters.loaders.is_empty()
            && filters
                .loaders
                .iter()
                .all(|value| matches!(value.as_str(), "vanilla" | "minecraft"));
        if only_vanilla {
            empty = true;
            note = Some(
                "Vanilla не загружает моды и модпаки. Выберите Fabric, Forge или NeoForge."
                    .to_string(),
            );
        }
    }
    if !tokens.is_empty() {
        facets.push(
            tokens
                .into_iter()
                .map(|value| format!("categories:{value}"))
                .collect(),
        );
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

    match filters.environment.as_str() {
        "server" => facets.push(vec![
            "server_side:required".to_string(),
            "server_side:optional".to_string(),
        ]),
        "both" => {
            facets.push(vec![
                "client_side:required".to_string(),
                "client_side:optional".to_string(),
            ]);
            facets.push(vec![
                "server_side:required".to_string(),
                "server_side:optional".to_string(),
            ]);
        }
        _ => facets.push(vec![
            "client_side:required".to_string(),
            "client_side:optional".to_string(),
        ]),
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
    if let Some(timestamp) = filters.published_after {
        facets.push(vec![format!("created_timestamp>={timestamp}")]);
    }
    if let Some(timestamp) = filters.updated_after {
        facets.push(vec![format!("modified_timestamp>={timestamp}")]);
    }

    FacetPlan {
        facets,
        note,
        empty,
    }
}

pub fn project_supports_side(project: &Project, side: &str) -> bool {
    let value = if side == "server" {
        &project.server_side
    } else {
        &project.client_side
    };
    !matches!(value.to_ascii_lowercase().as_str(), "unsupported")
}

/// The version-level `environment` field is authoritative when present.
/// Search hits use an array, version payloads use a string; both are accepted.
pub fn version_supports_side(version: &Version, project: &Project, side: &str) -> bool {
    let parsed = environment_sides(&version.environment);
    if let Some((client, server)) = parsed {
        return if side == "server" { server } else { client };
    }
    project_supports_side(project, side)
}

fn environment_sides(value: &Value) -> Option<(bool, bool)> {
    let mut values: Vec<&str> = Vec::new();
    match value {
        Value::String(value) => values.push(value),
        Value::Array(items) => {
            for item in items {
                if let Some(value) = item.as_str() {
                    values.push(value);
                }
            }
        }
        _ => {}
    }
    if values.is_empty() {
        return None;
    }
    let mut client = false;
    let mut server = false;
    let mut recognised = false;
    for value in values {
        match value.to_ascii_lowercase().as_str() {
            "client_only" | "client" | "client_only_server_optional" | "singleplayer_only" => {
                client = true;
                recognised = true;
            }
            "server_only" | "server" | "dedicated_server_only" => {
                server = true;
                recognised = true;
            }
            "server_only_client_optional" => {
                server = true;
                client = true;
                recognised = true;
            }
            "client_and_server" | "both" | "client_or_server" | "client_or_server_prefers_both" => {
                client = true;
                server = true;
                recognised = true;
            }
            "unknown" => {}
            _ => {
                client = true;
                server = true;
                recognised = true;
            }
        }
    }
    recognised.then_some((client, server))
}

pub fn environment_satisfied(version: &Version, project: &Project, wanted: &str) -> bool {
    match wanted {
        "server" => version_supports_side(version, project, "server"),
        "both" => {
            version_supports_side(version, project, "client")
                && version_supports_side(version, project, "server")
        }
        _ => version_supports_side(version, project, "client"),
    }
}

pub fn version_type_or_release(value: &str) -> &str {
    if value.trim().is_empty() {
        "release"
    } else {
        value
    }
}

/// Modrinth only exposes `listed` versions to normal clients. Draft, archived,
/// unlisted and scheduled versions must never be installed automatically.
pub fn version_is_available(version: &Version) -> bool {
    matches!(
        version.status.trim().to_ascii_lowercase().as_str(),
        "" | "listed"
    )
}

/// A project must be publicly approved before the launcher may install it.
pub fn project_is_available(project: &Project) -> bool {
    matches!(
        project.status.trim().to_ascii_lowercase().as_str(),
        "" | "approved"
    )
}

/// Exact matching only: the module never guesses a version by similar name.
pub fn version_matches_instance(
    version: &Version,
    project: &Project,
    instance: &Instance,
    environment: &str,
    allowed_version_types: &[String],
) -> bool {
    if !version_is_available(version) {
        return false;
    }
    if !version
        .game_versions
        .iter()
        .any(|value| value == &instance.config.mc_version)
    {
        return false;
    }
    if !allowed_version_types.is_empty() {
        let version_type = version_type_or_release(&version.version_type);
        if !allowed_version_types
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(version_type))
        {
            return false;
        }
    }
    let loader_ok = match project.project_type.as_str() {
        models::PROJECT_RESOURCEPACK => {
            version.loaders.is_empty() || version.loaders.iter().any(|value| value == "minecraft")
        }
        models::PROJECT_SHADER => {
            version.loaders.is_empty()
                || version
                    .loaders
                    .iter()
                    .any(|value| SHADER_LOADERS.contains(&value.to_ascii_lowercase().as_str()))
        }
        _ => {
            if instance.config.loader == LoaderKind::Vanilla {
                false
            } else {
                let wanted = game_loader_token(instance.config.loader);
                version
                    .loaders
                    .iter()
                    .any(|value| value.eq_ignore_ascii_case(wanted))
            }
        }
    };
    if !loader_ok {
        return false;
    }
    environment_satisfied(version, project, environment)
}

pub fn compatible_versions(
    versions: Vec<Version>,
    project: &Project,
    instance: &Instance,
    environment: &str,
    allowed_version_types: &[String],
) -> Vec<Version> {
    let mut versions: Vec<Version> = versions
        .into_iter()
        .filter(|version| {
            version_matches_instance(
                version,
                project,
                instance,
                environment,
                allowed_version_types,
            )
        })
        .collect();
    versions.sort_by(|left, right| right.date_published.cmp(&left.date_published));
    versions
}

/// Choose the newest version by `date_published` among exact matches. The
/// release-channel filter is applied first, so enabling Beta/Alpha simply adds
/// them to the candidate set without inventing a version ranking.
pub fn pick_latest_version<'a>(
    versions: &'a [Version],
    project: &Project,
    instance: &Instance,
    environment: &str,
    allowed_version_types: &[String],
) -> Option<&'a Version> {
    versions
        .iter()
        .filter(|version| {
            version_matches_instance(
                version,
                project,
                instance,
                environment,
                allowed_version_types,
            )
        })
        .max_by(|left, right| left.date_published.cmp(&right.date_published))
}

pub fn pick_best_version<'a>(
    versions: &'a [Version],
    project: &Project,
    instance: &Instance,
    environment: &str,
    allowed_version_types: &[String],
) -> Option<&'a Version> {
    versions
        .iter()
        .filter(|version| {
            version_matches_instance(
                version,
                project,
                instance,
                environment,
                allowed_version_types,
            )
        })
        .min_by(|left, right| {
            version_rank(&left.version_type)
                .cmp(&version_rank(&right.version_type))
                .then_with(|| right.date_published.cmp(&left.date_published))
        })
}

pub fn version_rank(version_type: &str) -> u8 {
    match version_type_or_release(version_type)
        .to_ascii_lowercase()
        .as_str()
    {
        "release" => 0,
        "beta" => 1,
        "alpha" => 2,
        _ => 3,
    }
}

pub fn version_type_label(value: &str) -> &'static str {
    match version_type_or_release(value) {
        "beta" => "Beta",
        "alpha" => "Alpha",
        _ => "Release",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(loader: LoaderKind) -> Instance {
        let temp = std::env::temp_dir().join("nexus-modrinth-filter-test");
        let mut config = crate::instance_manager::InstanceConfig {
            name: "Test".into(),
            mc_version: "1.20.1".into(),
            loader,
            ..Default::default()
        };
        config.loader_version = Some("0.15.0".into());
        Instance { config, dir: temp }
    }

    fn project(project_type: &str) -> Project {
        Project {
            id: "P".into(),
            project_type: project_type.into(),
            client_side: "required".into(),
            server_side: "optional".into(),
            ..Default::default()
        }
    }

    fn version(loaders: &[&str], games: &[&str], environment: &str) -> Version {
        Version {
            id: "V".into(),
            loaders: loaders.iter().map(|value| value.to_string()).collect(),
            game_versions: games.iter().map(|value| value.to_string()).collect(),
            environment: Value::String(environment.into()),
            version_type: "release".into(),
            date_published: "2025-01-01T00:00:00Z".into(),
            ..Default::default()
        }
    }

    #[test]
    fn accepts_exact_minecraft_and_loader_only() {
        let instance = instance(LoaderKind::Fabric);
        let project = project(models::PROJECT_MOD);
        let exact = version(&["fabric"], &["1.20.1"], "client_only");
        let similar = version(&["fabric"], &["1.20"], "client_only");
        let wrong_loader = version(&["forge"], &["1.20.1"], "client_only");
        assert!(version_matches_instance(
            &exact,
            &project,
            &instance,
            "client",
            &[]
        ));
        assert!(!version_matches_instance(
            &similar,
            &project,
            &instance,
            "client",
            &[]
        ));
        assert!(!version_matches_instance(
            &wrong_loader,
            &project,
            &instance,
            "client",
            &[]
        ));
    }

    #[test]
    fn rejects_wrong_environment() {
        let project = project(models::PROJECT_MOD);
        let client = version(&["fabric"], &["1.20.1"], "client_only");
        let server = version(&["fabric"], &["1.20.1"], "server_only");
        assert!(environment_satisfied(&client, &project, "client"));
        assert!(!environment_satisfied(&client, &project, "server"));
        assert!(environment_satisfied(&server, &project, "server"));
        assert!(!environment_satisfied(&server, &project, "both"));
    }

    #[test]
    fn compatible_versions_are_ordered_by_publication_date() {
        let mut old_release = version(&["fabric"], &["1.20.1"], "client_only");
        old_release.id = "release".into();
        old_release.date_published = "2024-01-01".into();
        let mut beta = version(&["fabric"], &["1.20.1"], "client_only");
        beta.id = "beta".into();
        beta.version_type = "beta".into();
        beta.date_published = "2025-06-01".into();
        let versions = vec![old_release, beta];
        let project = project(models::PROJECT_MOD);
        let instance = instance(LoaderKind::Fabric);
        let sorted = compatible_versions(versions, &project, &instance, "client", &[]);
        assert_eq!(sorted[0].id, "beta");
        let release_only =
            compatible_versions(sorted, &project, &instance, "client", &["release".into()]);
        assert_eq!(release_only[0].id, "release");
    }

    #[test]
    fn latest_version_uses_date_after_channel_filter() {
        let mut release = version(&["fabric"], &["1.20.1"], "client_only");
        release.id = "release".into();
        release.date_published = "2024-01-01".into();
        let mut beta = version(&["fabric"], &["1.20.1"], "client_only");
        beta.id = "beta".into();
        beta.version_type = "beta".into();
        beta.date_published = "2025-06-01".into();
        let project = project(models::PROJECT_MOD);
        let instance = instance(LoaderKind::Fabric);
        let versions = vec![release, beta];
        assert_eq!(
            pick_latest_version(
                &versions,
                &project,
                &instance,
                "client",
                &["release".into()]
            )
            .unwrap()
            .id,
            "release"
        );
        assert_eq!(
            pick_latest_version(
                &versions,
                &project,
                &instance,
                "client",
                &["release".into(), "beta".into()]
            )
            .unwrap()
            .id,
            "beta"
        );
    }

    #[test]
    fn archived_draft_and_unlisted_versions_are_rejected() {
        let project = project(models::PROJECT_MOD);
        let instance = instance(LoaderKind::Fabric);
        for status in ["archived", "draft", "unlisted", "scheduled"] {
            let mut candidate = version(&["fabric"], &["1.20.1"], "client_only");
            candidate.status = status.into();
            assert!(!version_matches_instance(
                &candidate,
                &project,
                &instance,
                "client",
                &[]
            ));
        }
        let mut listed = version(&["fabric"], &["1.20.1"], "client_only");
        listed.status = "listed".into();
        assert!(version_matches_instance(
            &listed,
            &project,
            &instance,
            "client",
            &[]
        ));
    }

    #[test]
    fn resourcepacks_ignore_mod_loader_and_shader_loaders_map_to_iris() {
        let resource = version(&["minecraft"], &["1.20.1"], "client_only");
        let shader = version(&["iris", "optifine"], &["1.20.1"], "client_only");
        let fabric = instance(LoaderKind::Fabric);
        assert!(version_matches_instance(
            &resource,
            &project(models::PROJECT_RESOURCEPACK),
            &fabric,
            "client",
            &[]
        ));
        assert!(version_matches_instance(
            &shader,
            &project(models::PROJECT_SHADER),
            &fabric,
            "client",
            &[]
        ));
    }

    #[test]
    fn facets_are_grouped_or_inside_and_between_groups() {
        let filters = SearchFilters {
            project_type: models::PROJECT_MOD.into(),
            game_version: Some("1.20.1".into()),
            loaders: vec!["fabric".into(), "forge".into()],
            categories: vec!["technology".into(), "magic".into()],
            environment: "both".into(),
            open_source: true,
            license: Some("MIT".into()),
            author: Some("jellysquid".into()),
            published_after: Some(1_700_000_000),
            updated_after: Some(1_710_000_000),
            ..Default::default()
        }
        .sanitized();
        let plan = build_facets(&filters);
        assert!(!plan.empty);
        assert!(plan
            .facets
            .iter()
            .any(|group| group.contains(&"versions:1.20.1".to_string())));
        assert!(plan
            .facets
            .iter()
            .any(|group| group.contains(&"author:jellysquid".to_string())));
        assert!(plan
            .facets
            .iter()
            .any(|group| group.contains(&"created_timestamp>=1700000000".to_string())));
        assert!(plan
            .facets
            .iter()
            .any(|group| group.contains(&"modified_timestamp>=1710000000".to_string())));
        assert!(plan.facets.iter().any(|group| group.len() == 2
            && group.contains(&"categories:fabric".to_string())
            && group.contains(&"categories:forge".to_string())));
        assert!(plan
            .facets
            .iter()
            .any(|group| group.contains(&"client_side:required".to_string())));
        assert!(plan
            .facets
            .iter()
            .any(|group| group.contains(&"server_side:required".to_string())));
    }

    #[test]
    fn vanilla_mods_produce_an_empty_search_note() {
        let filters = SearchFilters {
            project_type: models::PROJECT_MOD.into(),
            loaders: vec!["vanilla".into()],
            ..Default::default()
        };
        let plan = build_facets(&filters);
        assert!(plan.empty);
        assert!(plan.note.is_some());
    }
}
