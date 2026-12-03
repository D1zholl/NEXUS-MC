use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};

use crate::config::{offline_uuid, validate_nickname};
use crate::instance_manager::Instance;
use crate::minecraft_core::rules::{collect_arguments, substitute};
use crate::minecraft_core::types::VersionJson;
use crate::util;

pub struct LaunchResult {
    pub child: Child,
    pub pid: u32,
    pub command_line: String,
}

/// Build and spawn a Minecraft process. This intentionally implements only an
/// offline local identity: no Microsoft OAuth device flow or session tokens are
/// fabricated or bypassed.
pub fn launch_instance(instance: &Instance, nickname: &str) -> Result<LaunchResult> {
    let nickname = validate_nickname(nickname).map_err(anyhow::Error::msg)?;
    instance.validate_install()?;
    let marker = instance.marker()?;
    let version_json_path = instance
        .versions_dir()
        .join(&marker.profile_id)
        .join(format!("{}.json", marker.profile_id));
    let version: VersionJson = util::read_json(&version_json_path).with_context(|| {
        format!(
            "Не удалось прочитать метаданные {}",
            version_json_path.display()
        )
    })?;

    let uuid = offline_uuid(nickname);
    let uuid_undashed = uuid.replace('-', "");
    let assets_root = marker.assets_root.clone();
    let game_assets = marker
        .legacy_assets_dir
        .clone()
        .unwrap_or_else(|| assets_root.clone());
    let game_dir = instance.game_dir();
    std::fs::create_dir_all(&game_dir)?;

    let classpath = marker
        .classpath
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    let classpath_string = classpath
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(";");

    let mut variables = HashMap::new();
    for (name, value) in [
        ("auth_player_name", nickname.to_string()),
        ("auth_uuid", uuid_undashed.clone()),
        ("auth_access_token", "0".to_string()),
        ("auth_session", format!("token:0:{uuid_undashed}")),
        ("auth_xuid", String::new()),
        ("clientid", String::new()),
        ("user_type", "legacy".to_string()),
        ("user_properties", "{}".to_string()),
        ("version_type", "NexusMC".to_string()),
        ("version_name", marker.profile_id.clone()),
        ("game_directory", game_dir.to_string_lossy().into_owned()),
        ("assets_root", assets_root.clone()),
        ("game_assets", game_assets),
        ("assets_index_name", marker.asset_index.clone()),
        ("natives_directory", marker.natives_dir.clone()),
        ("classpath", classpath_string.clone()),
        ("launcher_name", crate::LAUNCHER_NAME.to_string()),
        ("launcher_version", crate::LAUNCHER_VERSION.to_string()),
        ("resolution_width", "854".to_string()),
        ("resolution_height", "480".to_string()),
        ("quickPlayPath", String::new()),
        ("quickPlaySingleplayer", String::new()),
        ("quickPlayMultiplayer", String::new()),
        ("quickPlayRealms", String::new()),
        (
            "library_directory",
            instance.libraries_dir().to_string_lossy().into_owned(),
        ),
        ("classpath_separator", ";".to_string()),
    ] {
        variables.insert(name.to_string(), value);
    }

    let features = HashMap::new();
    let mut jvm_arguments = Vec::new();
    let mut game_arguments = Vec::new();
    let has_modern_jvm = version
        .arguments
        .as_ref()
        .map(|arguments| !arguments.jvm.is_empty())
        .unwrap_or(false);
    if let Some(arguments) = &version.arguments {
        jvm_arguments = collect_arguments(&arguments.jvm, &features)
            .into_iter()
            .map(|argument| substitute(&argument, &variables))
            .collect();
        game_arguments = collect_arguments(&arguments.game, &features)
            .into_iter()
            .map(|argument| substitute(&argument, &variables))
            .collect();
    }
    if game_arguments.is_empty() {
        if let Some(legacy) = &version.minecraft_arguments {
            game_arguments = legacy
                .split_whitespace()
                .map(|argument| substitute(argument, &variables))
                .collect();
        }
    }
    if game_arguments.is_empty() {
        bail!("В метаданных версии нет игровых аргументов");
    }

    if !has_modern_jvm {
        jvm_arguments.push(format!("-Djava.library.path={}", marker.natives_dir));
        jvm_arguments.push("-Dminecraft.launcher.brand=NexusMC".to_string());
        jvm_arguments.push(format!(
            "-Dminecraft.launcher.version={}",
            crate::LAUNCHER_VERSION
        ));
        jvm_arguments.push("-cp".to_string());
        jvm_arguments.push(classpath_string.clone());
    } else {
        ensure_classpath_argument(&mut jvm_arguments, &classpath_string);
        if !jvm_arguments
            .iter()
            .any(|argument| argument.starts_with("-Djava.library.path="))
        {
            jvm_arguments.push(format!("-Djava.library.path={}", marker.natives_dir));
        }
    }

    if let Some(log_config) = marker.log_config.as_deref() {
        let logging_argument = version
            .logging
            .as_ref()
            .and_then(|logging| logging.client.as_ref())
            .map(|client| client.argument.clone())
            .filter(|argument| !argument.is_empty())
            .unwrap_or_else(|| "-Dlog4j.configurationFile=${path}".to_string());
        let argument = logging_argument.replace("${path}", log_config);
        if !jvm_arguments.iter().any(|existing| existing == &argument) {
            jvm_arguments.push(argument);
        }
    }

    let memory_mb = instance.config.memory_mb.max(512);
    jvm_arguments.push("-Xms512M".to_string());
    jvm_arguments.push(format!("-Xmx{memory_mb}M"));
    for argument in split_command_line(&instance.config.extra_jvm_args) {
        jvm_arguments.push(substitute(&argument, &variables));
    }

    let main_class = marker.main_class.clone();
    if main_class.is_empty() {
        bail!("В маркере установки отсутствует mainClass");
    }

    let mut command = Command::new(&marker.java_path);
    command
        .args(&jvm_arguments)
        .arg(&main_class)
        .args(&game_arguments)
        .current_dir(&game_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut command);

    let command_line = format!(
        "{} {} {} {}",
        marker.java_path,
        jvm_arguments.join(" "),
        main_class,
        game_arguments.join(" ")
    );
    log::info!(
        "Запуск Minecraft для инстанса «{}»: {}",
        instance.config.name,
        command_line
    );

    let mut child = command.spawn().with_context(|| {
        format!(
            "Не удалось запустить Java {}. Проверьте антивирус и путь к Java.",
            marker.java_path
        )
    })?;
    let pid = child.id();
    let log_path = instance.logs_dir().join("game-process.log");
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("Не удалось открыть {}", log_path.display()))?;
    {
        let mut file = log_file
            .try_clone()
            .context("Не удалось подготовить лог процесса")?;
        let _ = writeln!(
            file,
            "\n===== {} | PID {pid} | {} =====\n{}",
            util::now_rfc3339(),
            instance.config.name,
            command_line
        );
    }
    let log_file = Arc::new(Mutex::new(log_file));
    if let Some(stdout) = child.stdout.take() {
        spawn_output_reader(stdout, "stdout", Arc::clone(&log_file));
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_output_reader(stderr, "stderr", log_file);
    }
    log::info!("Minecraft запущен, PID {pid}, лог {}", log_path.display());
    Ok(LaunchResult {
        child,
        pid,
        command_line,
    })
}

fn ensure_classpath_argument(jvm_arguments: &mut Vec<String>, classpath: &str) {
    if jvm_arguments.iter().any(|argument| argument == "-cp") {
        return;
    }
    // Some profiles can omit -cp even if they have other JVM arguments.
    jvm_arguments.push("-cp".to_string());
    jvm_arguments.push(classpath.to_string());
}

fn spawn_output_reader<R: std::io::Read + Send + 'static>(
    reader: R,
    stream: &'static str,
    log_file: Arc<Mutex<File>>,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buffer);
                    let line = line.trim_end_matches(['\r', '\n']);
                    if let Ok(mut file) = log_file.lock() {
                        let _ = writeln!(file, "[{stream}] {line}");
                        let _ = file.flush();
                    }
                    log::debug!("[minecraft/{stream}] {line}");
                }
                Err(error) => {
                    log::warn!("Ошибка чтения вывода Minecraft: {error}");
                    break;
                }
            }
        }
    });
}

fn hide_console_window(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

/// Quote-aware split for the optional custom JVM arguments field.
pub fn split_command_line(value: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut escaped = false;
    for character in value.chars() {
        if escaped {
            current.push(character);
            escaped = false;
            continue;
        }
        if character == '\\' && quote == Some('"') {
            escaped = true;
            continue;
        }
        if let Some(active_quote) = quote {
            if character == active_quote {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }
        match character {
            '"' | '\'' => {
                quote = Some(character);
            }
            character if character.is_whitespace() => {
                if !current.is_empty() {
                    result.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        result.push(current);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_splitter_handles_quotes() {
        assert_eq!(
            split_command_line("-Xmx2G -Dfoo=\"bar baz\" 'one two'"),
            vec!["-Xmx2G", "-Dfoo=bar baz", "one two"]
        );
        assert!(split_command_line("").is_empty());
    }

    #[test]
    fn classpath_argument_is_added_once() {
        let mut arguments = vec!["-Dfoo=1".to_string()];
        ensure_classpath_argument(&mut arguments, "a;b");
        ensure_classpath_argument(&mut arguments, "a;b");
        assert_eq!(arguments, vec!["-Dfoo=1", "-cp", "a;b"]);
    }
}
