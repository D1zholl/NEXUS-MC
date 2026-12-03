//! Native Modrinth catalogue, compatibility resolver and content installer.
//!
//! Modules:
//! * [`api`] - HTTP client, cache, retries and rate-limit handling;
//! * [`models`] - official Modrinth API v2 payloads;
//! * [`search`] - search filters and paging;
//! * [`filter`] - facets and exact version compatibility;
//! * [`dependencies`] - dependency graph resolution;
//! * [`installer`] - verified downloads and `.mrpack` installation;
//! * [`installed`] - per-instance installed-content manifest.

pub mod api;
pub mod dependencies;
pub mod filter;
pub mod installed;
pub mod installer;
pub mod models;
pub mod search;

pub use api::ModrinthApi;

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::instance_manager::{InstanceManager, LoaderKind};

    #[tokio::test]
    #[ignore = "downloads real Modrinth files"]
    async fn live_install_and_uninstall_with_required_dependency() {
        let temp = tempfile::tempdir().unwrap();
        let manager = InstanceManager::new(temp.path().join("instances"));
        let instance = manager
            .create("Live", "1.20.1", LoaderKind::Fabric)
            .unwrap();
        let api = ModrinthApi::new(temp.path().join("cache"), api::API_BASE).unwrap();
        let project = api.project("iris").await.unwrap();
        let versions = api
            .project_versions(
                &project.id,
                &["fabric".to_string()],
                &["1.20.1".to_string()],
                true,
            )
            .await
            .unwrap();
        let version = filter::pick_best_version(&versions, &project, &instance, "client", &[])
            .cloned()
            .expect("no compatible Iris version");
        let plan = dependencies::resolve(
            &api,
            &instance,
            &project,
            &version,
            &dependencies::ResolveOptions {
                include_optional: Vec::new(),
                environment: "client".into(),
            },
        )
        .await
        .unwrap();
        assert!(plan.can_install(), "{:?} {:?}", plan.errors, plan.conflicts);
        assert!(
            plan.required
                .iter()
                .any(|item| item.slug.eq_ignore_ascii_case("sodium")),
            "Iris must pull Sodium as a required dependency"
        );
        let report = installer::install_plan(&instance, &plan, None)
            .await
            .unwrap();
        assert!(report.installed.len() >= 2);
        let manifest = installed::InstalledManifest::load(&instance).unwrap();
        let iris = manifest.entry(&project.id).expect("Iris not recorded");
        assert!(iris.is_present(&instance.game_dir(), true));
        for entry in report.installed.iter() {
            installed::uninstall(&instance, &entry.project_id).unwrap();
        }
        assert!(installed::InstalledManifest::load(&instance)
            .unwrap()
            .entries
            .is_empty());
        assert!(!iris.primary_path(&instance.game_dir()).unwrap().exists());
    }
}
