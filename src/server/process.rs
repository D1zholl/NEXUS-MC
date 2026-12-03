//! Server process control, console buffering, live statistics and the
//! Minecraft Server List Ping status protocol.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::launcher::split_command_line;
use crate::server::manager::{find_forge_args, find_legacy_forge_jar, Server, ServerCore};
use crate::util;

pub const MAX_CONSOLE_LINES: usize = 5000;
const MAX_COMMAND_LEN: usize = 1000;
const MAX_LINE_LEN: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerState {
    #[default]
    Offline,
    Starting,
    Online,
    Stopping,
    Crashed,
}

impl ServerState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Offline => "Offline",
            Self::Starting => "Starting",
            Self::Online => "Online",
            Self::Stopping => "Stopping",
            Self::Crashed => "Crashed",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Online | Self::Stopping)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ConsoleLine {
    pub seq: u64,
    pub at_ms: i64,
    pub stream: String,
    pub kind: String,
    pub text: String,
}

#[derive(Default)]
pub struct ConsoleState {
    lines: VecDeque<ConsoleLine>,
    next_seq: u64,
    pub tps: Option<f32>,
    pub mspt: Option<f32>,
    pub ready: bool,
    pub players_online: Option<u32>,
    pub max_players: Option<u32>,
    pub player_names: Vec<String>,
}

impl ConsoleState {
    pub fn push(&mut self, stream: &str, kind: &str, text: String) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.lines.push_back(ConsoleLine {
            seq,
            at_ms: now_ms(),
            stream: stream.to_string(),
            kind: kind.to_string(),
            text,
        });
        while self.lines.len() > MAX_CONSOLE_LINES {
            self.lines.pop_front();
        }
    }

    pub fn since(&self, after: u64, limit: usize) -> (Vec<ConsoleLine>, u64) {
        let mut result = Vec::new();
        let mut last = after;
        for line in self.lines.iter().filter(|line| line.seq > after) {
            if result.len() >= limit {
                break;
            }
            last = line.seq;
            result.push(line.clone());
        }
        let newest = self.lines.back().map(|line| line.seq).unwrap_or(0);
        let last = if result.is_empty() { newest } else { last };
        (result, last)
    }

    pub fn all(&self) -> Vec<ConsoleLine> {
        self.lines.iter().cloned().collect()
    }

    pub fn clear(&mut self) {
        self.lines.clear();
    }

    pub fn search(&self, query: &str, limit: usize) -> Vec<ConsoleLine> {
        let needle = query.to_lowercase();
        self.lines
            .iter()
            .filter(|line| line.text.to_lowercase().contains(&needle))
            .rev()
            .take(limit)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

pub struct ServerProcess {
    pub name: String,
    pub child: Option<Child>,
    pub stdin: Option<ChildStdin>,
    pub pid: Option<u32>,
    pub state: ServerState,
    pub started_at: Option<SystemTime>,
    pub started_instant: Option<Instant>,
    pub shared: Arc<Mutex<ConsoleState>>,
    pub stop_requested: bool,
    pub restart_pending: bool,
    pub last_error: Option<String>,
    pub java_major: u32,
    pub command_line: String,
}

impl ServerProcess {
    pub fn console(&self) -> Arc<Mutex<ConsoleState>> {
        Arc::clone(&self.shared)
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn strip_formatting(input: &str) -> String {
    static ANSI: OnceLock<regex::Regex> = OnceLock::new();
    let ansi = ANSI.get_or_init(|| {
        regex::Regex::new(r"\x1b(?:\[[0-9;?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\)|[@-_])").unwrap()
    });
    let without_ansi = ansi.replace_all(input, "");
    let mut output = String::with_capacity(without_ansi.len());
    let mut chars = without_ansi.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '§' {
            chars.next();
            continue;
        }
        output.push(character);
    }
    output.trim_end_matches('\r').to_string()
}

fn classify(stream: &str, text: &str) -> &'static str {
    let lower = text.to_ascii_lowercase();
    if text.starts_with('>') {
        return "input";
    }
    if lower.contains("done (") {
        return "success";
    }
    if lower.contains("warn") {
        return "warning";
    }
    // Check real log-level markers and exception headers instead of the bare
    // word "error": Forge frequently logs class names such as ErrorHandler at
    // INFO level, which are not errors.
    if lower.contains("exception")
        || lower.contains("caused by")
        || lower.contains("fatal")
        || lower.contains("severe")
        || lower.contains("failed to ")
        || lower.contains("[error]")
        || lower.contains("/error]")
        || lower.contains(" error]:")
        || lower.contains("error:")
    {
        return "error";
    }
    if stream == "stderr" {
        return "warning";
    }
    "info"
}

fn parse_metrics(state: &mut ConsoleState, text: &str) {
    static TPS_FROM: OnceLock<regex::Regex> = OnceLock::new();
    static TPS: OnceLock<regex::Regex> = OnceLock::new();
    static MSPT: OnceLock<regex::Regex> = OnceLock::new();
    static LIST: OnceLock<regex::Regex> = OnceLock::new();
    let tps_from = TPS_FROM.get_or_init(|| {
        regex::Regex::new(r"(?i)TPS\s+from\s+(?:last\s+)?([^:]+):\s*([0-9][0-9.,\s]*)").unwrap()
    });
    let tps =
        TPS.get_or_init(|| regex::Regex::new(r"(?i)\bTPS\s*[:=]\s*([0-9]+(?:\.[0-9]+)?)").unwrap());
    let mspt = MSPT.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:MSPT|average tick time|tick time)[^0-9]{0,24}([0-9]+(?:\.[0-9]+)?)\s*ms",
        )
        .unwrap()
    });
    let list = LIST.get_or_init(|| {
        regex::Regex::new(r"(?i)There are\s+(\d+)\s+of a max of\s+(\d+)\s+players online:?\s*(.*)")
            .unwrap()
    });
    if let Some(captures) = tps_from.captures(text) {
        let labels = captures[1].split(',');
        let values = captures[2].split(',');
        let mut parsed = None;
        let mut first = None;
        for (label, value) in labels.zip(values) {
            let Ok(value) = value.trim().parse::<f32>() else {
                continue;
            };
            first.get_or_insert(value);
            if label.trim().to_ascii_lowercase().contains("1m") {
                parsed = Some(value);
                break;
            }
        }
        if let Some(value) = parsed.or(first) {
            state.tps = Some(value);
        }
    } else if let Some(captures) = tps.captures(text) {
        if let Ok(value) = captures[1].parse::<f32>() {
            state.tps = Some(value);
        }
    }
    if let Some(captures) = mspt.captures(text) {
        if let Ok(value) = captures[1].parse::<f32>() {
            state.mspt = Some(value);
        }
    }
    if let Some(captures) = list.captures(text) {
        if let Ok(online) = captures[1].parse::<u32>() {
            state.players_online = Some(online);
        }
        if let Ok(maximum) = captures[2].parse::<u32>() {
            state.max_players = Some(maximum);
        }
        let names = captures[3].trim();
        state.player_names = if names.is_empty() {
            Vec::new()
        } else {
            names
                .split(',')
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect()
        };
    }
    if text.contains("Done (") {
        state.ready = true;
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    reader: R,
    stream: &'static str,
    shared: Arc<Mutex<ConsoleState>>,
    log: Option<Arc<Mutex<std::fs::File>>>,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    if buffer.len() > MAX_LINE_LEN {
                        buffer.truncate(MAX_LINE_LEN);
                    }
                    let text = strip_formatting(&String::from_utf8_lossy(&buffer));
                    if text.is_empty() {
                        continue;
                    }
                    let kind = classify(stream, &text);
                    if let Ok(mut state) = shared.lock() {
                        parse_metrics(&mut state, &text);
                        state.push(stream, kind, text.clone());
                    }
                    if let Some(log) = &log {
                        if let Ok(mut file) = log.lock() {
                            let _ = writeln!(file, "[{}] [{stream}] {text}", util::now_rfc3339());
                            let _ = file.flush();
                        }
                    }
                }
                Err(error) => {
                    log::warn!("Ошибка чтения консоли сервера ({stream}): {error}");
                    break;
                }
            }
        }
    });
}

/// Build the Java command line for a server. Forge/NeoForge modern installs use
/// the argument file produced by the official installer, which avoids shell
/// scripts and keeps stdin attached directly to the Java process.
pub fn build_command(server: &Server, java_path: &Path) -> Result<(Command, String)> {
    let mut args: Vec<String> = Vec::new();
    for argument in split_command_line(&server.config.jvm_args) {
        args.push(argument);
    }
    args.push(format!("-Xms{}M", server.config.min_memory_mb));
    args.push(format!("-Xmx{}M", server.config.max_memory_mb));
    args.push("-Dfile.encoding=UTF-8".to_string());

    match server.config.core {
        ServerCore::Fabric => {
            let jar = if server.fabric_launch_jar().is_file() {
                server.fabric_launch_jar()
            } else {
                server.jar_path()
            };
            if !jar.is_file() {
                bail!("Не найден {} — переустановите Fabric", jar.display());
            }
            args.push("-jar".to_string());
            args.push(jar.to_string_lossy().into_owned());
            args.push("nogui".to_string());
        }
        ServerCore::Forge | ServerCore::NeoForge => {
            if let Some(arguments_file) = find_forge_args(&server.dir) {
                args.push(format!("@{}", arguments_file.to_string_lossy()));
                args.push("nogui".to_string());
            } else if let Some(jar) = find_legacy_forge_jar(&server.dir) {
                args.push("-jar".to_string());
                args.push(jar.to_string_lossy().into_owned());
                args.push("nogui".to_string());
            } else if server.jar_path().is_file() {
                args.push("-jar".to_string());
                args.push(server.jar_path().to_string_lossy().into_owned());
                args.push("nogui".to_string());
            } else {
                bail!(
                    "Не найден серверный JAR {} — переустановите {}",
                    server.config.core,
                    server.config.core
                );
            }
        }
        _ => {
            let jar = server.jar_path();
            if !jar.is_file() {
                bail!("Не найден {} — установите сервер", jar.display());
            }
            args.push("-jar".to_string());
            args.push(jar.to_string_lossy().into_owned());
            args.push("nogui".to_string());
        }
    }

    let command_line = format!("{} {}", java_path.display(), args.join(" "));
    let mut command = Command::new(java_path);
    command
        .args(&args)
        .current_dir(&server.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    Ok((command, command_line))
}

pub fn launch(server: &Server, java_path: &Path, java_major: u32) -> Result<ServerProcess> {
    let (mut command, command_line) = build_command(server, java_path)?;
    log::info!("Запуск сервера «{}»: {}", server.config.name, command_line);
    let mut child = command.spawn().with_context(|| {
        format!(
            "Не удалось запустить Java {}. Проверьте путь к Java.",
            java_path.display()
        )
    })?;
    let pid = child.id();
    let stdin = child.stdin.take();
    let shared = Arc::new(Mutex::new(ConsoleState::default()));
    {
        let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
        state.push(
            "launcher",
            "info",
            format!(
                "Запуск сервера «{}» (PID {pid}), Minecraft {}, {}",
                server.config.name, server.config.mc_version, server.config.core
            ),
        );
        state.push("launcher", "info", command_line.clone());
    }
    std::fs::create_dir_all(server.logs_dir())?;
    let log_path = server.logs_dir().join("nexus-console.log");
    let log_handle = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("Не удалось открыть {}", log_path.display()))?;
    let log = Arc::new(Mutex::new(log_handle));
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(
            stdout,
            "stdout",
            Arc::clone(&shared),
            Some(Arc::clone(&log)),
        );
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, "stderr", Arc::clone(&shared), Some(log));
    }
    Ok(ServerProcess {
        name: server.config.name.clone(),
        child: Some(child),
        stdin,
        pid: Some(pid),
        state: ServerState::Starting,
        started_at: Some(SystemTime::now()),
        started_instant: Some(Instant::now()),
        shared,
        stop_requested: false,
        restart_pending: false,
        last_error: None,
        java_major,
        command_line,
    })
}

pub fn send_command(process: &mut ServerProcess, command: &str) -> Result<()> {
    send_command_internal(process, command, true)
}

/// Send a command without echoing it in the user terminal (used for periodic
/// status queries such as Paper's `tps`).
pub fn send_silent_command(process: &mut ServerProcess, command: &str) -> Result<()> {
    send_command_internal(process, command, false)
}

fn send_command_internal(process: &mut ServerProcess, command: &str, echo: bool) -> Result<()> {
    let command = command.trim();
    if command.is_empty() {
        bail!("Введите команду");
    }
    if command.chars().count() > MAX_COMMAND_LEN {
        bail!("Команда слишком длинная");
    }
    if command.contains(['\r', '\n', '\0']) {
        bail!("Команда не может содержать перевод строки");
    }
    let Some(stdin) = process.stdin.as_mut() else {
        bail!("Сервер не запущен: stdin недоступен");
    };
    stdin
        .write_all(format!("{command}\n").as_bytes())
        .context("Не удалось отправить команду в stdin сервера")?;
    stdin.flush().context("Не удалось отправить команду")?;
    if echo {
        if let Ok(mut state) = process.shared.lock() {
            state.push("stdin", "input", format!("> {command}"));
        }
    }
    log::info!("Сервер «{}» ← {command}", process.name);
    Ok(())
}

pub fn request_stop(process: &mut ServerProcess) -> Result<()> {
    if process.state == ServerState::Offline || process.state == ServerState::Crashed {
        bail!("Сервер не запущен");
    }
    process.stop_requested = true;
    process.state = ServerState::Stopping;
    if process.stdin.is_none() {
        // The process already lost stdin; force termination below.
        return force_kill(process);
    }
    send_command(process, "stop")
}

/// Force-terminate the complete process tree. Used for hung servers and for
/// explicit user confirmation only.
pub fn force_kill(process: &mut ServerProcess) -> Result<()> {
    let Some(pid) = process.pid else {
        bail!("Сервер не запущен");
    };
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if let Some(child) = process.child.as_mut() {
        let _ = child.kill();
    }
    process.stop_requested = true;
    process.state = ServerState::Stopping;
    Ok(())
}

pub fn take_exit(process: &mut ServerProcess) -> Result<Option<std::process::ExitStatus>> {
    let Some(child) = process.child.as_mut() else {
        return Ok(None);
    };
    match child.try_wait() {
        Ok(Some(status)) => {
            process.child = None;
            process.stdin = None;
            process.pid = None;
            Ok(Some(status))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error).context("Ошибка ожидания Java-процесса"),
    }
}

// ---- Status ping ---------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize)]
pub struct PingInfo {
    pub online: u32,
    pub max: u32,
    pub names: Vec<String>,
    pub version: Option<String>,
    pub motd: Option<String>,
    pub latency_ms: u64,
}

pub fn ping(port: u16, timeout: Duration) -> Result<PingInfo> {
    let started = Instant::now();
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, timeout)
        .with_context(|| format!("Порт {port} не отвечает"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let mut payload = Vec::new();
    write_varint(&mut payload, 0x00);
    write_varint(&mut payload, 769);
    write_string(&mut payload, "127.0.0.1");
    payload.extend_from_slice(&port.to_be_bytes());
    write_varint(&mut payload, 1);
    let mut packet = Vec::new();
    write_varint(&mut packet, payload.len() as i32);
    packet.extend_from_slice(&payload);
    stream.write_all(&packet)?;
    stream.write_all(&[0x01, 0x00])?;
    stream.flush()?;

    let length = read_varint(&mut stream)?;
    if !(0..=4 * 1024 * 1024).contains(&length) {
        bail!("Некорректный ответ сервера (размер {length})");
    }
    let mut body = vec![0_u8; length as usize];
    stream.read_exact(&mut body)?;
    let mut cursor = std::io::Cursor::new(body);
    let _packet_id = read_varint(&mut cursor)?;
    let json_length = read_varint(&mut cursor)?;
    if !(0..=4 * 1024 * 1024).contains(&json_length) {
        bail!("Некорректный JSON в ответе сервера");
    }
    let mut json = vec![0_u8; json_length as usize];
    cursor.read_exact(&mut json)?;
    let value: serde_json::Value =
        serde_json::from_slice(&json).context("Сервер вернул некорректный статус")?;
    let online = value
        .pointer("/players/online")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as u32;
    let max = value
        .pointer("/players/max")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as u32;
    let mut names = Vec::new();
    if let Some(sample) = value
        .pointer("/players/sample")
        .and_then(|value| value.as_array())
    {
        for entry in sample {
            if let Some(name) = entry.get("name").and_then(|value| value.as_str()) {
                names.push(name.to_string());
            }
        }
    }
    let version = value
        .pointer("/version/name")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    let motd = value.get("description").map(flatten_chat);
    Ok(PingInfo {
        online,
        max,
        names,
        version,
        motd,
        latency_ms: started.elapsed().as_millis() as u64,
    })
}

fn flatten_chat(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Object(map) => {
            let mut text = map
                .get("text")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string();
            if let Some(extra) = map.get("extra").and_then(|value| value.as_array()) {
                for item in extra {
                    text.push_str(&flatten_chat(item));
                }
            }
            text
        }
        serde_json::Value::Array(items) => items.iter().map(flatten_chat).collect(),
        _ => String::new(),
    }
}

fn write_varint(output: &mut Vec<u8>, value: i32) {
    let mut value = value as u32;
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        output.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn write_string(output: &mut Vec<u8>, value: &str) {
    write_varint(output, value.len() as i32);
    output.extend_from_slice(value.as_bytes());
}

fn read_varint<R: Read>(reader: &mut R) -> Result<i32> {
    let mut result = 0_u32;
    for shift in 0..5 {
        let mut byte = [0_u8; 1];
        reader.read_exact(&mut byte)?;
        result |= ((byte[0] & 0x7F) as u32) << (shift * 7);
        if byte[0] & 0x80 == 0 {
            return Ok(result as i32);
        }
    }
    bail!("VarInt слишком длинный")
}

// ---- System statistics ---------------------------------------------------

#[derive(Clone, Debug, Default, Serialize)]
pub struct ProcessStats {
    pub cpu_percent: f32,
    pub memory_bytes: u64,
    pub run_time_secs: u64,
    pub disk_read_bytes: u64,
    pub disk_written_bytes: u64,
}

pub fn sample_process(system: &mut sysinfo::System, pid: u32) -> Option<ProcessStats> {
    use sysinfo::{Pid, ProcessesToUpdate};
    let pid = Pid::from_u32(pid);
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    let process = system.process(pid)?;
    let disk = process.disk_usage();
    Some(ProcessStats {
        cpu_percent: process.cpu_usage(),
        memory_bytes: process.memory(),
        run_time_secs: process.run_time(),
        disk_read_bytes: disk.total_read_bytes,
        disk_written_bytes: disk.total_written_bytes,
    })
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct NetworkSample {
    pub received_bytes: u64,
    pub transmitted_bytes: u64,
}

pub fn network_totals(networks: &sysinfo::Networks) -> NetworkSample {
    let mut received = 0_u64;
    let mut transmitted = 0_u64;
    for (_, data) in networks.iter() {
        received = received.saturating_add(data.total_received());
        transmitted = transmitted.saturating_add(data.total_transmitted());
    }
    NetworkSample {
        received_bytes: received,
        transmitted_bytes: transmitted,
    }
}

pub fn new_networks() -> sysinfo::Networks {
    sysinfo::Networks::new_with_refreshed_list()
}

pub fn refresh_networks(networks: &mut sysinfo::Networks) -> NetworkSample {
    networks.refresh(true);
    network_totals(networks)
}

pub fn log_tail(path: &Path, lines: usize) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .rev()
        .take(lines)
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

pub fn log_path(server: &Server) -> PathBuf {
    server.logs_dir().join("latest.log")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tps_and_player_lines_are_parsed() {
        let mut state = ConsoleState::default();
        parse_metrics(&mut state, "TPS from last 1m, 5m, 15m: 19.98, 20.0, 20.0");
        assert_eq!(state.tps, Some(19.98));
        parse_metrics(
            &mut state,
            "[Server thread/INFO]: Done (3.221s)! For help, type \"help\"",
        );
        assert!(state.ready);
        parse_metrics(
            &mut state,
            "There are 2 of a max of 20 players online: Alex, Steve",
        );
        assert_eq!(state.players_online, Some(2));
        assert_eq!(state.max_players, Some(20));
        assert_eq!(state.player_names, vec!["Alex", "Steve"]);
        parse_metrics(&mut state, "Average tick time: 4.21 ms");
        assert_eq!(state.mspt, Some(4.21));

        let mut purpur = ConsoleState::default();
        parse_metrics(
            &mut purpur,
            "TPS from last 5s, 1m, 5m, 15m: 18.0, 19.5, 20.0, 20.0",
        );
        assert_eq!(purpur.tps, Some(19.5));
    }

    #[test]
    fn console_buffer_is_bounded_and_incremental() {
        let mut state = ConsoleState::default();
        for index in 0..(MAX_CONSOLE_LINES + 20) {
            state.push("stdout", "info", format!("line {index}"));
        }
        assert_eq!(state.all().len(), MAX_CONSOLE_LINES);
        let (lines, last) = state.since(MAX_CONSOLE_LINES as u64 + 10, 100);
        assert!(!lines.is_empty());
        assert!(lines
            .iter()
            .all(|line| line.seq > MAX_CONSOLE_LINES as u64 + 10));
        assert_eq!(last, MAX_CONSOLE_LINES as u64 + 19);
        assert_eq!(state.search("line 5010", 5).len(), 1);
    }

    #[test]
    fn varints_roundtrip() {
        for value in [0, 1, 127, 128, 255, 300, 25565, 1_000_000] {
            let mut buffer = Vec::new();
            write_varint(&mut buffer, value);
            let mut cursor = std::io::Cursor::new(buffer);
            assert_eq!(read_varint(&mut cursor).unwrap(), value);
        }
    }

    #[test]
    fn formatting_codes_are_removed() {
        assert_eq!(strip_formatting("\x1b[31mRed\x1b[0m §aGreen"), "Red Green");
    }
}
