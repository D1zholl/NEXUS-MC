//! Dependency planning for Modrinth versions.
//!
//! The resolver only uses dependency records returned by Modrinth:
//! `version_id` is used verbatim when present; otherwise a compatible version of
//! `project_id` is selected from the real `/version` list. Optional dependencies
//! are surfaced for user choice, incompatible records block the installation and
//! embedded records are satisfied by the already present project.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use super::api::ModrinthApi;
use super::filter;
use super::installed::{InstalledDependency, InstalledEntry, InstalledFile, InstalledManifest};
use super::models::{
    self, Dependency, Project, Version, DEPENDENCY_EMBEDDED, DEPENDENCY_INCOMPATIBLE,
    DEPENDENCY_OPTIONAL, DEPENDENCY_REQUIRED,
};
use crate::instance_manager::Instance;
use crate::util;

#[derive(Clone, Debug, Default, Serialize)]
pub struct PlannedItem {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub project_type: String,
    pub icon_url: Option<String>,
    pub client_side: String,
    pub server_side: String,
    pub environment: serde_json::Value,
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
    pub selected: bool,
    pub installed: bool,
    pub published_at: String,
    #[serde(skip)]
    pub declared_dependencies: Vec<Dependency>,
    #[serde(skip)]
    pub additional_files: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct DependencyPlan {
    pub root: Option<PlannedItem>,
    pub required: Vec<PlannedItem>,
    pub optional: Vec<PlannedItem>,
    pub embedded: Vec<PlannedItem>,
    pub satisfied: Vec<String>,
    pub conflicts: Vec<String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    pub already_installed: bool,
}

impl DependencyPlan {
    pub fn install_order(&self) -> Vec<PlannedItem> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        for item in self.required.iter() {
            if seen.insert(item.project_id.clone()) {
                result.push(item.clone());
            }
        }
        if let Some(root) = &self.root {
            if seen.insert(root.project_id.clone()) {
                result.push(root.clone());
            }
        }
        for item in self.optional.iter().filter(|item| item.selected) {
            if seen.insert(item.project_id.clone()) {
                result.push(item.clone());
            }
        }
        result
    }

    pub fn can_install(&self) -> bool {
        self.errors.is_empty() && self.conflicts.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub struct ResolveOptions {
    pub include_optional: Vec<String>,
    pub environment: String,
}

struct Candidate {
    project: Project,
    version: Version,
}

pub async fn resolve(
    api: &ModrinthApi,
    instance: &Instance,
    root_project: &Project,
    root_version: &Version,
    options: &ResolveOptions,
) -> Result<DependencyPlan> {
    let environment = if options.environment.is_empty() {
        "client"
    } else {
        options.environment.as_str()
    };
    if !filter::version_matches_instance(root_version, root_project, instance, environment, &[]) {
        bail!(
            "Версия {} не совместима с Minecraft {} и загрузчиком {}",
            root_version.version_number,
            instance.config.mc_version,
            instance.config.loader
        );
    }
    let mut plan = DependencyPlan::default();
    let manifest = InstalledManifest::load(instance)?;
    let game_dir = instance.game_dir();

    let root_item = build_item(root_project, root_version, "root", true)?;
    if let Some(existing) = manifest.entry(&root_project.id) {
        if existing.version_id == root_version.id && existing.is_present(&game_dir, false) {
            plan.already_installed = true;
            plan.satisfied.push(root_project.title.clone());
        }
    }
    plan.root = Some(root_item);

    // Declared reverse conflicts: an installed project can explicitly list the
    // project being installed as incompatible.
    for entry in manifest.entries.values() {
        if entry
            .incompatible_projects
            .iter()
            .any(|value| value == &root_project.id)
        {
            plan.conflicts.push(format!(
                "«{}» помечен как несовместимый с устанавливаемым проектом",
                entry.title
            ));
        }
    }

    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(root_project.id.clone());
    let mut planned: HashMap<String, (Project, Version)> = HashMap::new();
    planned.insert(
        root_project.id.clone(),
        (root_project.clone(), root_version.clone()),
    );

    let mut queue: Vec<(Project, Version, &'static str)> = Vec::new();
    queue.push((root_project.clone(), root_version.clone(), "root"));

    while let Some((project, version, kind)) = queue.pop() {
        for dependency in &version.dependencies {
            let dependency_type = dependency.dependency_type.to_ascii_lowercase();
            match dependency_type.as_str() {
                DEPENDENCY_INCOMPATIBLE => {
                    if let Some(project_id) = dependency.project_id.as_deref() {
                        if manifest.contains(project_id) || planned.contains_key(project_id) {
                            let title = manifest
                                .entry(project_id)
                                .map(|entry| entry.title.clone())
                                .or_else(|| {
                                    planned
                                        .get(project_id)
                                        .map(|(project, _)| project.title.clone())
                                })
                                .unwrap_or_else(|| project_id.to_string());
                            plan.conflicts
                                .push(format!("«{}» несовместим с «{}»", project.title, title));
                        }
                    }
                }
                DEPENDENCY_EMBEDDED => {
                    if let Some(project_id) = dependency.project_id.as_deref() {
                        if manifest.contains(project_id) || planned.contains_key(project_id) {
                            plan.satisfied.push(
                                dependency
                                    .file_name
                                    .clone()
                                    .unwrap_or_else(|| project_id.to_string()),
                            );
                        } else {
                            plan.warnings.push(format!(
                                "Встроенная зависимость «{}» не найдена отдельно; она должна поставляться вместе с «{}»",
                                dependency
                                    .project_id
                                    .as_deref()
                                    .or(dependency.file_name.as_deref())
                                    .unwrap_or("неизвестный проект"),
                                project.title
                            ));
                        }
                    }
                    continue;
                }
                DEPENDENCY_REQUIRED | DEPENDENCY_OPTIONAL => {}
                other => {
                    plan.warnings.push(format!(
                        "Неизвестный тип зависимости «{other}» у «{}»",
                        project.title
                    ));
                    continue;
                }
            }

            let Some(project_id) = dependency.project_id.clone() else {
                if let Some(file_name) = dependency.file_name.as_deref() {
                    plan.warnings.push(format!(
                        "Зависимость «{}» задана только именем файла {} и не может быть надёжно найдена",
                        project.title, file_name
                    ));
                }
                continue;
            };
            if visited.contains(&project_id) {
                continue;
            }

            let candidate = match resolve_candidate(api, instance, dependency, environment).await {
                Ok(candidate) => candidate,
                Err(error) => {
                    if dependency_type == DEPENDENCY_REQUIRED {
                        plan.errors.push(format!(
                            "Обязательная зависимость «{}»: {error:#}",
                            project.title
                        ));
                    } else {
                        plan.warnings.push(format!(
                            "Не удалось проверить опциональную зависимость «{}»: {error:#}",
                            project.title
                        ));
                    }
                    continue;
                }
            };

            if let Some(existing) = manifest.entry(&candidate.project.id) {
                if existing.version_id == candidate.version.id
                    && existing.is_present(&game_dir, false)
                {
                    plan.satisfied.push(candidate.project.title.clone());
                    visited.insert(project_id);
                    continue;
                }
                plan.warnings.push(format!(
                    "Зависимость «{}» будет обновлена: {} → {}",
                    candidate.project.title,
                    existing.version_number,
                    candidate.version.version_number
                ));
            }

            let selected = dependency_type == DEPENDENCY_REQUIRED
                || options
                    .include_optional
                    .iter()
                    .any(|value| value == &project_id);
            let mut item = match build_item(
                &candidate.project,
                &candidate.version,
                if dependency_type == DEPENDENCY_OPTIONAL {
                    "optional"
                } else {
                    "required"
                },
                selected,
            ) {
                Ok(item) => item,
                Err(error) => {
                    if dependency_type == DEPENDENCY_REQUIRED {
                        plan.errors.push(format!(
                            "Обязательная зависимость «{}»: {error:#}",
                            candidate.project.title
                        ));
                    } else {
                        plan.warnings.push(format!(
                            "Опциональная зависимость «{}» не может быть установлена: {error:#}",
                            candidate.project.title
                        ));
                    }
                    continue;
                }
            };
            item.installed = manifest
                .entry(&project_id)
                .map(|entry| entry.version_id == candidate.version.id)
                .unwrap_or(false);

            if dependency_type == DEPENDENCY_OPTIONAL {
                if plan
                    .optional
                    .iter()
                    .any(|existing| existing.project_id == project_id)
                {
                    continue;
                }
                plan.optional.push(item);
                if !selected {
                    continue;
                }
            } else {
                plan.required.push(item);
            }

            visited.insert(project_id.clone());
            planned.insert(
                project_id,
                (candidate.project.clone(), candidate.version.clone()),
            );
            queue.push((
                candidate.project,
                candidate.version,
                if selected { "selected" } else { "required" },
            ));

            // `kind` is intentionally only diagnostic here; dependencies of
            // optional items become required only when the optional item is
            // selected, which is handled by the queue above.
            let _ = kind;
        }
    }

    plan.required.sort_by(|left, right| {
        left.project_type
            .cmp(&right.project_type)
            .then_with(|| left.title.to_lowercase().cmp(&right.title.to_lowercase()))
    });
    plan.optional.sort_by_key(|left| left.title.to_lowercase());
    Ok(plan)
}

async fn resolve_candidate(
    api: &ModrinthApi,
    instance: &Instance,
    dependency: &Dependency,
    environment: &str,
) -> Result<Candidate> {
    let (project, version) = if let Some(version_id) = dependency.version_id.as_deref() {
        let version = api.version(version_id).await?;
        let project_id = if version.project_id.is_empty() {
            dependency
                .project_id
                .clone()
                .ok_or_else(|| anyhow::anyhow!("У версии зависимости нет project_id"))?
        } else {
            version.project_id.clone()
        };
        if let Some(expected) = dependency.project_id.as_deref() {
            if expected != project_id {
                bail!(
                    "version_id {} принадлежит проекту {project_id}, а не {expected}",
                    version_id
                );
            }
        }
        let project = api.project(&project_id).await?;
        (project, version)
    } else if let Some(project_id) = dependency.project_id.as_deref() {
        let project = api.project(project_id).await?;
        let loaders =
            filter::version_request_loaders(&project.project_type, instance.config.loader);
        let versions = api
            .project_versions(
                &project.id,
                &loaders,
                std::slice::from_ref(&instance.config.mc_version),
                false,
            )
            .await?;
        let version = filter::pick_best_version(&versions, &project, instance, environment, &[])
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "нет совместимой версии для Minecraft {} и {}",
                    instance.config.mc_version,
                    instance.config.loader
                )
            })?;
        (project, version)
    } else {
        bail!("в записи зависимости нет project_id/version_id");
    };

    if !filter::version_matches_instance(&version, &project, instance, environment, &[]) {
        bail!(
            "версия {} не совместима с Minecraft {} / {}",
            version.version_number,
            instance.config.mc_version,
            instance.config.loader
        );
    }
    Ok(Candidate { project, version })
}

fn build_item(
    project: &Project,
    version: &Version,
    dependency_type: &str,
    selected: bool,
) -> Result<PlannedItem> {
    let file = version
        .primary_file()
        .ok_or_else(|| anyhow::anyhow!("у версии {} нет файлов", version.version_number))?;
    let filename = safe_filename(&file.filename)?;
    let directory = directory_for_project_type(&project.project_type).with_context(|| {
        format!(
            "проект «{}» имеет неподдерживаемый тип {}",
            project.title, project.project_type
        )
    })?;
    Ok(PlannedItem {
        project_id: project.id.clone(),
        slug: project.slug.clone(),
        title: project.title.clone(),
        project_type: project.project_type.clone(),
        icon_url: project.icon_url.clone(),
        client_side: project.client_side.clone(),
        server_side: project.server_side.clone(),
        environment: version.environment.clone(),
        version_id: version.id.clone(),
        version_name: version.name.clone(),
        version_number: version.version_number.clone(),
        version_type: filter::version_type_or_release(&version.version_type).to_string(),
        filename: filename.clone(),
        url: file.url.clone(),
        sha1: file.hashes.sha1.clone(),
        sha512: file.hashes.sha512.clone(),
        size: if file.size == 0 {
            None
        } else {
            Some(file.size)
        },
        relative_path: format!("{directory}/{filename}"),
        dependency_type: dependency_type.to_string(),
        selected,
        installed: false,
        published_at: version.date_published.clone(),
        declared_dependencies: version.dependencies.clone(),
        additional_files: version.additional_files().count(),
    })
}

pub fn directory_for_project_type(project_type: &str) -> Option<&'static str> {
    match project_type {
        models::PROJECT_MOD => Some("mods"),
        models::PROJECT_RESOURCEPACK => Some("resourcepacks"),
        models::PROJECT_SHADER => Some("shaderpacks"),
        // Modpacks are extracted through their own index and do not live in a
        // regular content directory.
        models::PROJECT_MODPACK => Some("modpacks"),
        _ => None,
    }
}

fn safe_filename(value: &str) -> Result<String> {
    let name = std::path::Path::new(value)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| anyhow::anyhow!("некорректное имя файла зависимости: {value}"))?;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name
            .chars()
            .any(|character| character.is_control() || "<>:\"/\\|?*".contains(character))
    {
        bail!("небезопасное имя файла зависимости: {value}");
    }
    Ok(name.to_string())
}

pub fn installed_dependency(dependency: &Dependency) -> InstalledDependency {
    InstalledDependency {
        project_id: dependency.project_id.clone(),
        version_id: dependency.version_id.clone(),
        dependency_type: dependency.dependency_type.clone(),
        file_name: dependency.file_name.clone(),
    }
}

pub fn installed_entry_for(item: &PlannedItem) -> InstalledEntry {
    InstalledEntry {
        project_id: item.project_id.clone(),
        slug: item.slug.clone(),
        title: item.title.clone(),
        project_type: item.project_type.clone(),
        icon_url: item.icon_url.clone(),
        client_side: item.client_side.clone(),
        server_side: item.server_side.clone(),
        environment: item.environment.clone(),
        version_id: item.version_id.clone(),
        version_number: item.version_number.clone(),
        version_name: item.version_name.clone(),
        version_type: item.version_type.clone(),
        filename: item.filename.clone(),
        relative_path: item.relative_path.clone(),
        sha1: item.sha1.clone(),
        sha512: item.sha512.clone(),
        size: item.size,
        published_at: Some(item.published_at.clone()),
        installed_at: util::now_rfc3339(),
        dependencies: item
            .declared_dependencies
            .iter()
            .filter(|dependency| {
                !matches!(
                    dependency.dependency_type.as_str(),
                    DEPENDENCY_OPTIONAL | DEPENDENCY_EMBEDDED
                )
            })
            .map(installed_dependency)
            .collect(),
        optional_dependencies: item
            .declared_dependencies
            .iter()
            .filter(|dependency| dependency.dependency_type == DEPENDENCY_OPTIONAL)
            .map(installed_dependency)
            .collect(),
        incompatible_projects: item
            .declared_dependencies
            .iter()
            .filter(|dependency| dependency.dependency_type == DEPENDENCY_INCOMPATIBLE)
            .filter_map(|dependency| dependency.project_id.clone())
            .collect(),
        files: vec![InstalledFile {
            path: item.relative_path.clone(),
            sha1: item.sha1.clone(),
            sha512: item.sha512.clone(),
            size: item.size,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn safe_file_names_reject_traversal() {
        assert_eq!(safe_filename("mod.jar").unwrap(), "mod.jar");
        assert!(safe_filename("../mod.jar").is_ok());
        assert_eq!(safe_filename("../mod.jar").unwrap(), "mod.jar");
        assert!(safe_filename("..").is_err());
        assert!(safe_filename("a/b.jar").is_ok());
        assert_eq!(safe_filename("a/b.jar").unwrap(), "b.jar");
    }

    #[test]
    fn planned_item_keeps_modrinth_icon_and_side_metadata() {
        let project = Project {
            id: "P".into(),
            slug: "p".into(),
            title: "P".into(),
            project_type: "mod".into(),
            icon_url: Some("https://cdn.modrinth.com/data/P/icon.png".into()),
            client_side: "required".into(),
            server_side: "unsupported".into(),
            ..Default::default()
        };
        let version = Version {
            id: "V".into(),
            version_number: "1.0".into(),
            environment: serde_json::json!("client_only"),
            files: vec![models::VersionFile {
                url: "https://cdn.example/p.jar".into(),
                filename: "p.jar".into(),
                primary: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let item = build_item(&project, &version, "root", true).unwrap();
        assert_eq!(
            item.icon_url.as_deref(),
            Some("https://cdn.modrinth.com/data/P/icon.png")
        );
        let entry = installed_entry_for(&item);
        assert_eq!(entry.client_side, "required");
        assert_eq!(entry.server_side, "unsupported");
        assert_eq!(entry.environment, serde_json::json!("client_only"));
    }

    #[test]
    fn install_order_puts_dependencies_before_root() {
        let item = |id: &str, project_type: &str| PlannedItem {
            project_id: id.into(),
            title: id.into(),
            project_type: project_type.into(),
            ..Default::default()
        };
        let plan = DependencyPlan {
            root: Some(item("root", "mod")),
            required: vec![item("dep", "mod")],
            optional: vec![
                PlannedItem {
                    selected: true,
                    ..item("optional-selected", "resourcepack")
                },
                PlannedItem {
                    selected: false,
                    ..item("optional-skipped", "mod")
                },
            ],
            ..Default::default()
        };
        let order: Vec<String> = plan
            .install_order()
            .into_iter()
            .map(|item| item.project_id)
            .collect();
        assert_eq!(order, vec!["dep", "root", "optional-selected"]);
    }

    fn fixture_project(id: &str, title: &str) -> String {
        format!(
            r#"{{"id":"{id}","slug":"{id}","project_type":"mod","title":"{title}","client_side":"required","server_side":"unsupported"}}"#
        )
    }

    fn fixture_version(id: &str, project: &str, number: &str) -> String {
        format!(
            r#"{{"id":"{id}","project_id":"{project}","name":"{number}","version_number":"{number}","game_versions":["1.20.1"],"loaders":["fabric"],"environment":"client_only","version_type":"release","date_published":"2025-01-01T00:00:00Z","files":[{{"url":"https://cdn.example/{id}.jar","filename":"{id}.jar","primary":true,"size":10,"hashes":{{"sha1":"aa","sha512":"bb"}}}}]}}"#
        )
    }

    fn mock_modrinth() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..16 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buffer = [0_u8; 4096];
                let read = stream.read(&mut buffer).unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();
                let body = match path.as_str() {
                    "/project/root" => fixture_project("root", "Root"),
                    "/project/dep" => fixture_project("dep", "Dependency"),
                    "/project/opt" => fixture_project("opt", "Optional"),
                    "/project/root/version" => format!(
                        "[{}]",
                        fixture_version("root-v", "root", "1.0").replace(
                            r#""files""#,
                            r#""dependencies":[{"project_id":"dep","dependency_type":"required"},{"project_id":"opt","dependency_type":"optional"},{"project_id":"enemy","dependency_type":"incompatible"}],"files""#
                        )
                    ),
                    "/project/dep/version" => format!("[{}]", fixture_version("dep-v", "dep", "2.0")),
                    "/project/opt/version" => format!("[{}]", fixture_version("opt-v", "opt", "3.0")),
                    _ => {
                        let response = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        stream.write_all(response.as_bytes()).ok();
                        continue;
                    }
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                stream.write_all(response.as_bytes()).ok();
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn resolves_required_optional_and_incompatible_dependencies() {
        let base = mock_modrinth();
        let temp = tempfile::tempdir().unwrap();
        let manager = crate::instance_manager::InstanceManager::new(temp.path().to_path_buf());
        let instance = manager
            .create(
                "Test",
                "1.20.1",
                crate::instance_manager::LoaderKind::Fabric,
            )
            .unwrap();
        let api = ModrinthApi::new(temp.path().join("cache"), base).unwrap();
        let project = api.project("root").await.unwrap();
        let versions = api
            .project_versions(
                "root",
                &["fabric".to_string()],
                &["1.20.1".to_string()],
                false,
            )
            .await
            .unwrap();
        let version = versions[0].clone();
        let plan = resolve(
            &api,
            &instance,
            &project,
            &version,
            &ResolveOptions {
                include_optional: Vec::new(),
                environment: "client".into(),
            },
        )
        .await
        .unwrap();
        assert!(plan.can_install());
        assert_eq!(plan.required.len(), 1);
        assert_eq!(plan.required[0].project_id, "dep");
        assert_eq!(plan.optional.len(), 1);
        assert_eq!(plan.optional[0].project_id, "opt");
        assert!(!plan.optional[0].selected);

        let selected_plan = resolve(
            &api,
            &instance,
            &project,
            &version,
            &ResolveOptions {
                include_optional: vec!["opt".into()],
                environment: "client".into(),
            },
        )
        .await
        .unwrap();
        assert!(selected_plan
            .optional
            .iter()
            .any(|item| item.project_id == "opt" && item.selected));
        assert!(selected_plan
            .install_order()
            .iter()
            .any(|item| item.project_id == "opt"));

        // A project declared incompatible must block the installation when it
        // is already present in the instance.
        let mut manifest = InstalledManifest::load(&instance).unwrap();
        let enemy_path = instance.game_dir().join("mods").join("enemy.jar");
        std::fs::create_dir_all(enemy_path.parent().unwrap()).unwrap();
        std::fs::write(&enemy_path, b"enemy").unwrap();
        manifest.record(InstalledEntry {
            project_id: "enemy".into(),
            title: "Enemy".into(),
            project_type: "mod".into(),
            version_id: "enemy-v".into(),
            version_number: "1.0".into(),
            relative_path: "mods/enemy.jar".into(),
            files: vec![InstalledFile {
                path: "mods/enemy.jar".into(),
                size: Some(5),
                ..Default::default()
            }],
            ..Default::default()
        });
        manifest.save(&instance).unwrap();
        let conflicted = resolve(
            &api,
            &instance,
            &project,
            &version,
            &ResolveOptions {
                include_optional: Vec::new(),
                environment: "client".into(),
            },
        )
        .await
        .unwrap();
        assert!(!conflicted.can_install());
        assert!(!conflicted.conflicts.is_empty());
    }
}
