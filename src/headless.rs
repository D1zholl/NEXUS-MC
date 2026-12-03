use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use crate::config::{validate_nickname, AppConfig};
use crate::downloader::Downloader;
use crate::instance_manager::{InstanceManager, LoaderKind};
use crate::metadata::MetadataCache;
use crate::minecraft_core::{install_instance, InstallEvent, InstallEventSink};
use crate::{logging, AppPaths};

enum Command {
    Gui,
    Help,
    List,
    LoaderVersions(LoaderVersionsArgs),
    Run(RunArgs),
    Install(InstallArgs),
}

struct InstallArgs {
    instance: String,
    mc_version: String,
    loader: LoaderKind,
    loader_version: Option<String>,
    nickname: Option<String>,
    root: Option<PathBuf>,
    launch: bool,
}

struct LoaderVersionsArgs {
    loader: LoaderKind,
    mc_version: String,
    refresh: bool,
    root: Option<PathBuf>,
}

struct RunArgs {
    instance: String,
    nickname: Option<String>,
    root: Option<PathBuf>,
    wait_secs: Option<u64>,
}

pub fn run_from_args() -> Result<()> {
    let command = parse_args(std::env::args().skip(1))?;
    match command {
        Command::Help => {
            print_help();
            Ok(())
        }
        Command::Gui => run_gui(),
        Command::List => run_list(),
        Command::LoaderVersions(args) => run_loader_versions(args),
        Command::Run(args) => run_instance(args),
        Command::Install(args) => run_install(args),
    }
}

fn run_gui() -> Result<()> {
    let paths = AppPaths::discover(None)?;
    logging::init(&paths.logs)?;
    let config = AppConfig::load(&paths)?;
    crate::ui::run(paths, config)
}

fn run_list() -> Result<()> {
    let paths = AppPaths::discover(None)?;
    logging::init(&paths.logs)?;
    let config = AppConfig::load(&paths)?;
    let manager = InstanceManager::new(config.resolved_instances_dir(&paths));
    for instance in manager.list()? {
        let loader = match instance.config.loader_version.as_deref() {
            Some(version) => format!("{} {version}", instance.config.loader),
            None => instance.config.loader.to_string(),
        };
        println!(
            "{}\tMinecraft {}\t{}\t{}\t{} МБ",
            instance.config.name,
            instance.config.mc_version,
            loader,
            if instance.is_installed() {
                "установлен"
            } else {
                "не установлен"
            },
            instance.config.memory_mb
        );
    }
    Ok(())
}

fn run_loader_versions(args: LoaderVersionsArgs) -> Result<()> {
    let paths = AppPaths::discover(args.root.clone())?;
    logging::init(&paths.logs)?;
    let config = AppConfig::load(&paths)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Не удалось запустить асинхронный runtime")?;
    let downloader = Downloader::new(8)?;
    let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;
    let builds = runtime.block_on(crate::loader_catalog::list_builds(
        &cache,
        &config,
        args.loader,
        &args.mc_version,
        args.refresh,
    ))?;
    if builds.is_empty() {
        println!(
            "Для Minecraft {} нет сборок {}",
            args.mc_version, args.loader
        );
        return Ok(());
    }
    println!(
        "{} для Minecraft {}: {} сборок",
        args.loader,
        args.mc_version,
        builds.len()
    );
    for build in builds.iter().take(200) {
        println!(
            "{}\t{}\t{}",
            build.version,
            build.build,
            build.channel.label()
        );
    }
    Ok(())
}

fn run_instance(args: RunArgs) -> Result<()> {
    let paths = AppPaths::discover(args.root.clone())?;
    logging::init(&paths.logs)?;
    let config = AppConfig::load(&paths)?;
    let manager = InstanceManager::new(config.resolved_instances_dir(&paths));
    let instance = manager.load(&args.instance)?;
    let nickname = args
        .nickname
        .as_deref()
        .or({
            if config.nickname.is_empty() {
                None
            } else {
                Some(config.nickname.as_str())
            }
        })
        .unwrap_or("Player");
    validate_nickname(nickname).map_err(anyhow::Error::msg)?;
    let mut launch = crate::launcher::launch_instance(&instance, nickname)?;
    println!("Minecraft запущен, PID {}", launch.pid);
    if let Some(wait_secs) = args.wait_secs {
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        loop {
            if let Some(status) = launch.child.try_wait()? {
                println!("Minecraft завершён: {status}");
                break;
            }
            if Instant::now() >= deadline {
                let _ = launch.child.kill();
                let _ = launch.child.wait();
                println!("Minecraft остановлен по таймауту через {wait_secs} с");
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    println!(
        "Лог процесса: {}",
        instance.logs_dir().join("game-process.log").display()
    );
    Ok(())
}

fn run_install(args: InstallArgs) -> Result<()> {
    let paths = AppPaths::discover(args.root.clone())?;
    logging::init(&paths.logs)?;
    let config = AppConfig::load(&paths)?;
    let manager = InstanceManager::new(config.resolved_instances_dir(&paths));
    let mut instance = match manager.load(&args.instance) {
        Ok(instance) => {
            if instance.config.mc_version != args.mc_version {
                bail!(
                    "Инстанс «{}» уже настроен на Minecraft {}, а не {}",
                    args.instance,
                    instance.config.mc_version,
                    args.mc_version
                );
            }
            if instance.config.loader != args.loader {
                bail!(
                    "Инстанс «{}» уже использует загрузчик {}, а не {}",
                    args.instance,
                    instance.config.loader,
                    args.loader
                );
            }
            instance
        }
        Err(_) => manager.create_with_loader(
            &args.instance,
            &args.mc_version,
            args.loader,
            args.loader_version.as_deref(),
        )?,
    };
    if let Some(version) = args.loader_version.as_deref() {
        if instance.config.loader_version.as_deref() != Some(version) {
            instance = manager.update(&args.instance, |config| {
                config.loader_version = Some(version.to_string());
                config.installed = false;
                config.last_error = None;
                Ok(())
            })?;
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Не удалось запустить асинхронный runtime")?;
    let downloader = Downloader::new(8)?;
    let cache = MetadataCache::new(paths.cache.clone(), downloader.client().clone())?;
    let last_report = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(5)));
    let sink_time = Arc::clone(&last_report);
    let sink: InstallEventSink = Arc::new(move |event: InstallEvent| {
        let mut last = sink_time.lock().unwrap_or_else(|error| error.into_inner());
        if last.elapsed() < Duration::from_millis(900)
            && event.phase != "done"
            && event.phase != "error"
        {
            return;
        }
        *last = Instant::now();
        if event.total > 0 {
            println!(
                "[{:<10}] {} ({}/{})",
                event.phase, event.message, event.completed, event.total
            );
        } else {
            println!("[{:<10}] {}", event.phase, event.message);
        }
    });

    let result = runtime.block_on(install_instance(
        &paths,
        &config,
        &cache,
        &downloader,
        &instance,
        Some(sink),
    ));
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            let message = format!("{error:#}");
            let _ = manager.update(&args.instance, |config| {
                config.installed = false;
                config.last_error = Some(message.clone());
                Ok(())
            });
            return Err(error);
        }
    };

    manager.update(&args.instance, |stored| {
        stored.installed = true;
        stored.last_error = None;
        stored.profile_id = Some(outcome.profile_id.clone());
        stored.loader_version = outcome.loader_version.clone();
        stored.java_major = Some(outcome.java_major);
        stored.java_component = outcome.java_component.clone();
        Ok(())
    })?;
    println!(
        "Установлен инстанс «{}»: Minecraft {}, {}, профиль {}",
        args.instance, outcome.mc_version, instance.config.loader, outcome.profile_id
    );
    println!("Каталог: {}", instance.dir.display());

    if args.launch {
        let fallback_nickname = if config.nickname.is_empty() {
            None
        } else {
            Some(config.nickname.as_str())
        };
        let nickname = args
            .nickname
            .as_deref()
            .or(fallback_nickname)
            .unwrap_or("Player");
        validate_nickname(nickname).map_err(anyhow::Error::msg)?;
        let instance = manager.load(&args.instance)?;
        let mut launch = crate::launcher::launch_instance(&instance, nickname)?;
        println!("Minecraft запущен, PID {}", launch.pid);
        let status = launch.child.wait()?;
        println!("Minecraft завершён: {status}");
    }
    Ok(())
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Command> {
    let args: Vec<String> = args.collect();
    if args.is_empty() {
        return Ok(Command::Gui);
    }
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return Ok(Command::Help);
    }
    if args.len() == 1 && args[0] == "--list" {
        return Ok(Command::List);
    }
    if args.iter().any(|arg| arg == "--loader-versions") {
        let mut loader = LoaderKind::Forge;
        let mut mc_version = None;
        let mut refresh = false;
        let mut root = None;
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--loader-versions" => {}
                "--refresh" => refresh = true,
                "--loader" => {
                    index += 1;
                    loader = LoaderKind::parse(
                        args.get(index)
                            .context("После --loader нужен тип загрузчика")?,
                    )?;
                }
                "--mc" => {
                    index += 1;
                    mc_version = Some(
                        args.get(index)
                            .cloned()
                            .context("После --mc нужна версия Minecraft")?,
                    );
                }
                "--root" => {
                    index += 1;
                    root = Some(PathBuf::from(
                        args.get(index).context("После --root нужен путь")?,
                    ));
                }
                other => bail!("Неизвестный аргумент: {other}"),
            }
            index += 1;
        }
        if !matches!(loader, LoaderKind::Forge | LoaderKind::NeoForge) {
            bail!("--loader-versions поддерживает только forge и neoforge");
        }
        return Ok(Command::LoaderVersions(LoaderVersionsArgs {
            loader,
            mc_version: mc_version.context("Не указан --mc")?,
            refresh,
            root,
        }));
    }
    if args.iter().any(|arg| arg == "--run") {
        let mut instance = None;
        let mut nickname = None;
        let mut root = None;
        let mut wait_secs = None;
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--run" => {}
                "--instance" => {
                    index += 1;
                    instance = Some(
                        args.get(index)
                            .cloned()
                            .context("После --instance нужно название")?,
                    );
                }
                "--nickname" => {
                    index += 1;
                    nickname = Some(
                        args.get(index)
                            .cloned()
                            .context("После --nickname нужен никнейм")?,
                    );
                }
                "--root" => {
                    index += 1;
                    root = Some(PathBuf::from(
                        args.get(index).context("После --root нужен путь")?,
                    ));
                }
                "--wait" => {
                    index += 1;
                    wait_secs = Some(
                        args.get(index)
                            .context("После --wait нужно число секунд")?
                            .parse()
                            .context("Некорректное значение --wait")?,
                    );
                }
                other => bail!("Неизвестный аргумент: {other}"),
            }
            index += 1;
        }
        return Ok(Command::Run(RunArgs {
            instance: instance.context("Не указан --instance")?,
            nickname,
            root,
            wait_secs,
        }));
    }
    if !args.iter().any(|arg| arg == "--install") {
        bail!("Неизвестные аргументы. Используйте --help");
    }

    let mut instance = None;
    let mut mc_version = None;
    let mut loader = LoaderKind::Vanilla;
    let mut loader_version = None;
    let mut nickname = None;
    let mut root = None;
    let mut launch = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--install" => {}
            "--launch" => launch = true,
            "--instance" => {
                index += 1;
                instance = Some(
                    args.get(index)
                        .cloned()
                        .context("После --instance нужно название")?,
                );
            }
            "--mc" => {
                index += 1;
                mc_version = Some(
                    args.get(index)
                        .cloned()
                        .context("После --mc нужна версия Minecraft")?,
                );
            }
            "--loader" => {
                index += 1;
                loader = LoaderKind::parse(
                    args.get(index)
                        .context("После --loader нужен тип загрузчика")?,
                )?;
            }
            "--loader-version" => {
                index += 1;
                loader_version = Some(
                    args.get(index)
                        .cloned()
                        .context("После --loader-version нужна версия загрузчика")?,
                );
            }
            "--nickname" => {
                index += 1;
                nickname = Some(
                    args.get(index)
                        .cloned()
                        .context("После --nickname нужен никнейм")?,
                );
            }
            "--root" => {
                index += 1;
                root = Some(PathBuf::from(
                    args.get(index).context("После --root нужен путь")?,
                ));
            }
            other => bail!("Неизвестный аргумент: {other}"),
        }
        index += 1;
    }
    let args = InstallArgs {
        instance: instance.context("Не указан --instance")?,
        mc_version: mc_version.context("Не указан --mc")?,
        loader,
        loader_version,
        nickname,
        root,
        launch,
    };
    Ok(Command::Install(args))
}

fn print_help() {
    println!(
        "NEXUS MC {}\n\
         \n\
         Запуск без аргументов открывает графический интерфейс.\n\
         \n\
         Диагностические команды:\n\
         --list                              список инстансов\n\
         --install --instance NAME --mc VER --loader vanilla|fabric|forge|neoforge\n\
         --loader-version VER                конкретная сборка Forge/NeoForge\n\
         --launch                            запустить после установки\n\
         --run --instance NAME [--wait SEC]  запустить установленный инстанс\n\
         --loader-versions --loader forge|neoforge --mc VER [--refresh]\n\
         --nickname NAME                     никнейм для --launch\n\
         --root PATH                         переопределить каталог данных NEXUS MC\n\
         --help                              эта справка\n",
        crate::LAUNCHER_VERSION
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_install_arguments() {
        let command = parse_args(
            [
                "--install",
                "--instance",
                "Test",
                "--mc",
                "1.21.4",
                "--loader",
                "fabric",
                "--launch",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .unwrap();
        match command {
            Command::Install(args) => {
                assert_eq!(args.instance, "Test");
                assert_eq!(args.mc_version, "1.21.4");
                assert_eq!(args.loader, LoaderKind::Fabric);
                assert!(args.launch);
            }
            _ => panic!("wrong command"),
        }
    }
}
