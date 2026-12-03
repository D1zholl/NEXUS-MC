//! Small diagnostic CLI for the local server subsystem.
//!
//! It is intentionally not part of the GUI surface: it makes the exact same
//! backend calls as the launcher and is useful for verifying official APIs,
//! installer behaviour and Java provisioning without opening a window.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};

use nexus_mc::config::AppConfig;
use nexus_mc::downloader::Downloader;
use nexus_mc::metadata::MetadataCache;
use nexus_mc::modrinth::api::ModrinthApi;
use nexus_mc::server::core::{self, ServerInstallEvent};
use nexus_mc::server::manager::{ServerConfig, ServerCore, ServerManager};
use nexus_mc::server::modrinth as server_modrinth;
use nexus_mc::server::process as server_process;
use nexus_mc::AppPaths;

fn main() {
    if let Err(error) = run() {
        eprintln!("server_tool: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        println!(
            "server_tool versions --core paper --mc 1.21.4 [--root PATH]\n\
             server_tool install --name Test --core paper --mc 1.21.4 [--core-version 232] [--root PATH]\n\
             server_tool list [--root PATH]"
        );
        return Ok(());
    }
    let command = args[0].clone();
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut index = 1;
    while index < args.len() {
        let key = args[index].clone();
        if !key.starts_with("--") {
            bail!("Неизвестный аргумент: {key}");
        }
        index += 1;
        let value = args
            .get(index)
            .cloned()
            .with_context(|| format!("После {key} нужно значение"))?;
        flags.push((key, value));
        index += 1;
    }
    let flag = |name: &str| {
        flags
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let root = flag("--root").map(PathBuf::from);
    let paths = AppPaths::discover(root)?;
    nexus_mc::logging::init(&paths.logs)?;
    let config = AppConfig::load(&paths)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let downloader = Downloader::new(8)?;
    let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;

    match command.as_str() {
        "versions" => {
            let core = ServerCore::parse(&flag("--core").context("Нужен --core")?)?;
            let mc = flag("--mc").context("Нужен --mc")?;
            let catalog =
                runtime.block_on(core::list_core_builds(&cache, &config, core, &mc, false))?;
            println!(
                "{} для Minecraft {}: {} сборок, Java {:?}",
                core,
                mc,
                catalog.builds.len(),
                catalog.java_major
            );
            if let Some(note) = catalog.note {
                println!("note: {note}");
            }
            for build in catalog.builds.iter().take(10) {
                println!("{}\t{}", build.version, build.label);
            }
        }
        "install" => {
            let name = flag("--name").context("Нужен --name")?;
            let core = ServerCore::parse(&flag("--core").context("Нужен --core")?)?;
            let mc = flag("--mc").context("Нужен --mc")?;
            let manager = ServerManager::new(config.resolved_servers_dir(&paths));
            let server = match manager.load(&name) {
                Ok(server) => server,
                Err(_) => manager.create(ServerConfig {
                    name,
                    mc_version: mc,
                    core,
                    core_version: flag("--core-version"),
                    ..Default::default()
                })?,
            };
            let sink = Arc::new(|event: ServerInstallEvent| {
                println!("[{}] {}", event.phase, event.message);
            });
            let outcome = runtime.block_on(core::install_server(
                &paths,
                &config,
                &cache,
                &downloader,
                &server,
                Some(sink),
            ))?;
            println!("OK: {outcome:?}");
            println!("Каталог: {}", server.dir.display());
        }
        "list" => {
            let manager = ServerManager::new(config.resolved_servers_dir(&paths));
            for server in manager.list()? {
                println!(
                    "{}\tMinecraft {}\t{}\t{}",
                    server.config.name,
                    server.config.mc_version,
                    server.config.core,
                    if server.is_installed() {
                        "установлен"
                    } else {
                        "не установлен"
                    }
                );
            }
        }
        "mr" => {
            let core = ServerCore::parse(&flag("--core").context("Нужен --core")?)?;
            let mc = flag("--mc").context("Нужен --mc")?;
            let server = nexus_mc::server::manager::Server {
                config: ServerConfig {
                    name: "Probe".into(),
                    mc_version: mc,
                    core,
                    ..Default::default()
                },
                dir: paths.root.join("mr-probe"),
            };
            let api = ModrinthApi::new(paths.cache.join("modrinth"), &config.modrinth_api_base)?;
            let filters = server_modrinth::ServerFilters {
                query: flag("--query").unwrap_or_default(),
                limit: 10,
                version_types: flag("--release")
                    .map(|value| vec![value])
                    .unwrap_or_default(),
                author: flag("--author"),
                min_downloads: flag("--downloads").and_then(|value| value.parse().ok()),
                updated_days: flag("--days").and_then(|value| value.parse().ok()),
                ..Default::default()
            };
            let result =
                runtime.block_on(server_modrinth::search(&api, &server, filters, false))?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        "mrupdates" => {
            let name = flag("--name").context("Нужен --name")?;
            let manager = ServerManager::new(config.resolved_servers_dir(&paths));
            let server = manager.load(&name)?;
            let api = ModrinthApi::new(paths.cache.join("modrinth"), &config.modrinth_api_base)?;
            let updates = runtime.block_on(server_modrinth::check_updates(&api, &server))?;
            println!("{}", serde_json::to_string_pretty(&updates)?);
        }
        "mrinstall" => {
            let name = flag("--name").context("Нужен --name")?;
            let project = flag("--project").context("Нужен --project")?;
            let manager = ServerManager::new(config.resolved_servers_dir(&paths));
            let server = manager.load(&name)?;
            let api = ModrinthApi::new(paths.cache.join("modrinth"), &config.modrinth_api_base)?;
            let project = runtime.block_on(api.project(&project))?;
            let plan = runtime.block_on(server_modrinth::plan_content(
                &api,
                &server,
                &project.id,
                flag("--version").as_deref(),
            ))?;
            println!("{}", serde_json::to_string_pretty(&plan)?);
            let sink = Arc::new(|event: ServerInstallEvent| {
                println!("[{}] {}", event.phase, event.message);
            });
            runtime.block_on(server_modrinth::install_content(
                &api,
                &downloader,
                &server,
                &project.id,
                flag("--version").as_deref(),
                Some(sink),
            ))?;
            println!("Установлено в {}", server.dir.display());
        }
        "run" => {
            let name = flag("--name").context("Нужен --name")?;
            let manager = ServerManager::new(config.resolved_servers_dir(&paths));
            let server = manager.load(&name)?;
            if flag("--accept-eula").as_deref() == Some("true") {
                nexus_mc::server::files::accept_eula(&server.dir)?;
            }
            let (java, major) = core::launch_java(&server, &paths.runtimes)?;
            let mut process = server_process::launch(&server, &java, major)?;
            let started = std::time::Instant::now();
            let mut online = false;
            while started.elapsed() < std::time::Duration::from_secs(90) {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if let Some(status) = server_process::take_exit(&mut process)? {
                    println!("Сервер завершился: {status}");
                    return Ok(());
                }
                if let Ok(console) = process.shared.lock() {
                    if console.ready && !online {
                        online = true;
                        println!(
                            "Сервер готов за {:.1} с, TPS {:?}, MSPT {:?}",
                            started.elapsed().as_secs_f64(),
                            console.tps,
                            console.mspt
                        );
                    }
                }
                if online {
                    break;
                }
            }
            if !online {
                bail!("Сервер не сообщил о готовности за 90 секунд");
            }
            if let Ok(ping) =
                server_process::ping(server.config.port, std::time::Duration::from_secs(2))
            {
                println!("Ping: {ping:?}");
            }
            server_process::send_command(&mut process, "tps").ok();
            std::thread::sleep(std::time::Duration::from_secs(3));
            server_process::send_command(&mut process, "stop")?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                if let Some(status) = server_process::take_exit(&mut process)? {
                    println!("Сервер остановлен: {status}");
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    server_process::force_kill(&mut process)?;
                    println!("Сервер не остановился за 60 секунд, процесс завершён принудительно");
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        }
        other => bail!("Неизвестная команда: {other}"),
    }
    Ok(())
}
