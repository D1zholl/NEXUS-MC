//! Local Minecraft server instances.
//!
//! Every server is a self-contained directory under the configured
//! `servers_dir`. The folder is the Java working directory, so worlds,
//! `mods`, `plugins`, `config`, libraries and logs never leak between servers.
//! `server.json` stores only launcher settings; files that Minecraft owns
//! (`server.properties`, `eula.txt`, worlds) stay readable and editable by the
//! user through the file manager.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::util;

pub const SERVER_CONFIG_FILE: &str = "server.json";
pub const SERVER_MARKER_FILE: &str = ".server-installed.json";
pub const SERVER_JAR: &str = "server.jar";
pub const FABRIC_LAUNCH_JAR: &str = "fabric-server-launch.jar";
pub const DEFAULT_MIN_MEMORY_MB: u32 = 1024;
pub const DEFAULT_MAX_MEMORY_MB: u32 = 4096;
pub const DEFAULT_PORT: u16 = 25565;
pub const MAX_SERVER_NAME: usize = 48;

/// Server software families supported by the installer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerCore {
    #[default]
    Vanilla,
    Paper,
    Purpur,
    Fabric,
    Forge,
    #[serde(rename = "neoforge")]
    NeoForge,
}

impl fmt::Display for ServerCore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}",
            match self {
                Self::Vanilla => "Vanilla",
                Self::Paper => "Paper",
                Self::Purpur => "Purpur",
                Self::Fabric => "Fabric",
                Self::Forge => "Forge",
                Self::NeoForge => "NeoForge",
            }
        )
    }
}

impl ServerCore {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "vanilla" => Ok(Self::Vanilla),
            "paper" => Ok(Self::Paper),
            "purpur" => Ok(Self::Purpur),
            "fabric" => Ok(Self::Fabric),
            "forge" => Ok(Self::Forge),
            "neoforge" | "neo-forge" | "neo_forge" => Ok(Self::NeoForge),
            other => bail!("Неизвестное ядро сервера: {other}"),
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Vanilla => "vanilla",
            Self::Paper => "paper",
            Self::Purpur => "purpur",
            Self::Fabric => "fabric",
            Self::Forge => "forge",
            Self::NeoForge => "neoforge",
        }
    }

    pub fn is_modded(self) -> bool {
        matches!(self, Self::Fabric | Self::Forge | Self::NeoForge)
    }

    pub fn is_plugin_based(self) -> bool {
        matches!(self, Self::Paper | Self::Purpur)
    }

    /// Content family used by Modrinth for this server.
    pub fn content_kind(self) -> &'static str {
        if self.is_plugin_based() {
            "plugin"
        } else if self.is_modded() {
            "mod"
        } else {
            "datapack"
        }
    }

    /// Loader tokens searched in Modrinth metadata. Plugins can run on several
    /// server implementations, so every compatible loader is accepted.
    pub fn modrinth_loaders(self) -> Vec<&'static str> {
        match self {
            Self::Vanilla => Vec::new(),
            Self::Paper => vec!["paper", "purpur", "spigot", "bukkit", "folia"],
            Self::Purpur => vec!["purpur", "paper", "spigot", "bukkit", "folia"],
            Self::Fabric => vec!["fabric"],
            Self::Forge => vec!["forge"],
            Self::NeoForge => vec!["neoforge"],
        }
    }

    pub fn loader_kind(self) -> Option<crate::instance_manager::LoaderKind> {
        match self {
            Self::Forge => Some(crate::instance_manager::LoaderKind::Forge),
            Self::NeoForge => Some(crate::instance_manager::LoaderKind::NeoForge),
            Self::Fabric => Some(crate::instance_manager::LoaderKind::Fabric),
            Self::Vanilla | Self::Paper | Self::Purpur => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub schema: u32,
    pub name: String,
    pub mc_version: String,
    pub core: ServerCore,
    /// Exact core build: Paper build number, Purpur build, Fabric loader
    /// version, or Forge/NeoForge Maven version. `None` means "newest stable"
    /// for Vanilla and unsupported cores.
    pub core_version: Option<String>,
    pub min_memory_mb: u32,
    pub max_memory_mb: u32,
    pub jvm_args: String,
    pub port: u16,
    /// Optional explicit Java executable. Empty means an Adoptium runtime
    /// installed by the launcher is used.
    pub java_path: Option<String>,
    pub java_major: Option<u32>,
    pub installed: bool,
    pub created_at: String,
    pub updated_at: String,
    pub last_error: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        let now = util::now_rfc3339();
        Self {
            schema: 1,
            name: String::new(),
            mc_version: String::new(),
            core: ServerCore::Vanilla,
            core_version: None,
            min_memory_mb: DEFAULT_MIN_MEMORY_MB,
            max_memory_mb: DEFAULT_MAX_MEMORY_MB,
            jvm_args: String::new(),
            port: DEFAULT_PORT,
            java_path: None,
            java_major: None,
            installed: false,
            created_at: now.clone(),
            updated_at: now,
            last_error: None,
        }
    }
}

impl ServerConfig {
    pub fn validate(&self) -> Result<()> {
        if self.mc_version.trim().is_empty() {
            bail!("Не выбрана версия Minecraft");
        }
        if !(512..=131_072).contains(&self.min_memory_mb) {
            bail!("Минимальная память должна быть от 512 МБ до 128 ГБ");
        }
        if !(512..=131_072).contains(&self.max_memory_mb) {
            bail!("Максимальная память должна быть от 512 МБ до 128 ГБ");
        }
        if self.min_memory_mb > self.max_memory_mb {
            bail!("Минимальная память не может быть больше максимальной");
        }
        if self.port < 1024 {
            bail!("Порт должен быть не меньше 1024");
        }
        if self.jvm_args.chars().count() > 4096 {
            bail!("JVM-аргументы слишком длинные");
        }
        if self.jvm_args.contains(['\r', '\n', '\0']) {
            bail!("JVM-аргументы не могут содержать переводы строк");
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct Server {
    pub config: ServerConfig,
    pub dir: PathBuf,
}

impl Server {
    pub fn jar_path(&self) -> PathBuf {
        self.dir.join(SERVER_JAR)
    }

    pub fn fabric_launch_jar(&self) -> PathBuf {
        self.dir.join(FABRIC_LAUNCH_JAR)
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }

    pub fn mods_dir(&self) -> PathBuf {
        self.dir.join("mods")
    }

    pub fn plugins_dir(&self) -> PathBuf {
        self.dir.join("plugins")
    }

    pub fn config_dir(&self) -> PathBuf {
        self.dir.join("config")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.dir.join("backups")
    }

    pub fn world_dir(&self) -> PathBuf {
        let name = crate::server::files::level_name(&self.dir).unwrap_or_else(|| "world".into());
        self.dir.join(name)
    }

    pub fn datapacks_dir(&self) -> PathBuf {
        self.world_dir().join("datapacks")
    }

    pub fn properties_path(&self) -> PathBuf {
        self.dir.join("server.properties")
    }

    pub fn eula_path(&self) -> PathBuf {
        self.dir.join("eula.txt")
    }

    pub fn marker_path(&self) -> PathBuf {
        self.dir.join(SERVER_MARKER_FILE)
    }

    pub fn config_path(&self) -> PathBuf {
        self.dir.join(SERVER_CONFIG_FILE)
    }

    pub fn is_installed(&self) -> bool {
        if !self.marker_path().is_file() {
            return false;
        }
        match self.config.core {
            ServerCore::Fabric => self.fabric_launch_jar().is_file() || self.jar_path().is_file(),
            ServerCore::Forge | ServerCore::NeoForge => {
                find_forge_args(&self.dir).is_some()
                    || find_legacy_forge_jar(&self.dir).is_some()
                    || self.jar_path().is_file()
            }
            _ => self.jar_path().is_file(),
        }
    }

    pub fn marker(&self) -> Result<ServerMarker> {
        util::read_json(&self.marker_path())
    }

    pub fn write_marker(&self, marker: &ServerMarker) -> Result<()> {
        util::write_json_atomic(&self.marker_path(), marker)
    }

    pub fn eula_accepted(&self) -> bool {
        crate::server::files::eula_accepted(&self.dir)
    }

    pub fn ensure_common_dirs(&self) -> Result<()> {
        for dir in [
            self.logs_dir(),
            self.mods_dir(),
            self.plugins_dir(),
            self.config_dir(),
            self.backups_dir(),
        ] {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("Не удалось создать каталог {}", dir.display()))?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerMarker {
    pub schema: u32,
    pub mc_version: String,
    pub core: ServerCore,
    pub core_version: Option<String>,
    pub java_path: String,
    pub java_major: u32,
    pub launch_file: String,
    pub installed_at: String,
}

#[derive(Clone, Debug)]
pub struct ServerManager {
    root: PathBuf,
}

impl ServerManager {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_root(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root).with_context(|| {
            format!(
                "Не удалось создать каталог серверов {}",
                self.root.display()
            )
        })
    }

    pub fn list(&self) -> Result<Vec<Server>> {
        self.ensure_root()?;
        let mut servers = Vec::new();
        for entry in std::fs::read_dir(&self.root)
            .with_context(|| format!("Не удалось прочитать {}", self.root.display()))?
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    log::warn!("Не удалось прочитать элемент каталога серверов: {error}");
                    continue;
                }
            };
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let dir = entry.path();
            if !dir.join(SERVER_CONFIG_FILE).is_file() {
                continue;
            }
            match self.load_at(&dir) {
                Ok(server) => servers.push(server),
                Err(error) => {
                    log::warn!("Пропущен некорректный сервер {}: {error:#}", dir.display())
                }
            }
        }
        servers.sort_by_key(|server| server.config.name.to_lowercase());
        Ok(servers)
    }

    pub fn load(&self, name: &str) -> Result<Server> {
        validate_server_name(name).map_err(anyhow::Error::msg)?;
        self.load_at(&self.root.join(name))
    }

    fn load_at(&self, dir: &Path) -> Result<Server> {
        let config_path = dir.join(SERVER_CONFIG_FILE);
        let mut config: ServerConfig = util::read_json(&config_path)
            .with_context(|| format!("Не удалось прочитать {}", config_path.display()))?;
        let folder = dir
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| anyhow::anyhow!("Некорректное имя каталога сервера"))?
            .to_string();
        config.name = folder;
        if config.max_memory_mb < 512 {
            config.max_memory_mb = DEFAULT_MAX_MEMORY_MB;
        }
        if config.min_memory_mb < 512 {
            config.min_memory_mb = DEFAULT_MIN_MEMORY_MB;
        }
        if config.min_memory_mb > config.max_memory_mb {
            config.min_memory_mb = config.max_memory_mb;
        }
        if config.port == 0 {
            config.port = DEFAULT_PORT;
        }
        Ok(Server {
            config,
            dir: dir.to_path_buf(),
        })
    }

    pub fn create(&self, config: ServerConfig) -> Result<Server> {
        let name = validate_server_name(&config.name).map_err(anyhow::Error::msg)?;
        config.validate()?;
        if let Some(version) = config.core_version.as_deref() {
            crate::loader_catalog::validate_artifact_version(version)?;
        }
        self.ensure_root()?;
        if util::unique_case_insensitive_path(&self.root, name).is_some() {
            bail!("Сервер с названием «{name}» уже существует");
        }
        let dir = self.root.join(name);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Не удалось создать каталог {}", dir.display()))?;
        let server = Server {
            config: ServerConfig {
                name: name.to_string(),
                installed: false,
                ..config
            },
            dir,
        };
        server.ensure_common_dirs()?;
        self.save(&server)?;
        log::info!(
            "Создан сервер «{}» (Minecraft {}, {})",
            name,
            server.config.mc_version,
            server.config.core
        );
        Ok(server)
    }

    pub fn save(&self, server: &Server) -> Result<()> {
        let mut config = server.config.clone();
        config.updated_at = util::now_rfc3339();
        util::write_json_atomic(&server.dir.join(SERVER_CONFIG_FILE), &config)
            .with_context(|| format!("Не удалось сохранить настройки сервера «{}»", config.name))
    }

    pub fn update<F>(&self, name: &str, update: F) -> Result<Server>
    where
        F: FnOnce(&mut ServerConfig) -> Result<()>,
    {
        let mut server = self.load(name)?;
        update(&mut server.config)?;
        server.config.validate()?;
        self.save(&server)?;
        Ok(server)
    }

    pub fn rename(&self, old_name: &str, new_name: &str) -> Result<Server> {
        let old_name = validate_server_name(old_name).map_err(anyhow::Error::msg)?;
        let new_name = validate_server_name(new_name).map_err(anyhow::Error::msg)?;
        if old_name == new_name {
            return self.load(old_name);
        }
        let old_dir = self.root.join(old_name);
        let mut server = self.load_at(&old_dir)?;
        if util::unique_case_insensitive_path(&self.root, new_name).is_some() {
            bail!("Сервер с названием «{new_name}» уже существует");
        }
        let new_dir = self.root.join(new_name);
        std::fs::rename(&old_dir, &new_dir)
            .with_context(|| format!("Не удалось переименовать «{old_name}» в «{new_name}»"))?;
        server.dir = new_dir;
        server.config.name = new_name.to_string();
        if let Err(error) = self.save(&server) {
            // Best-effort rollback keeps folder and JSON consistent.
            let _ = std::fs::rename(&server.dir, &old_dir);
            return Err(error);
        }
        log::info!("Сервер «{old_name}» переименован в «{new_name}»");
        Ok(server)
    }

    /// Copy a complete server directory. Logs and backups are intentionally
    /// excluded: they are historical and would only waste disk space.
    pub fn clone(&self, source: &str, new_name: &str) -> Result<Server> {
        let source = self.load(source)?;
        let new_name = validate_server_name(new_name).map_err(anyhow::Error::msg)?;
        if util::unique_case_insensitive_path(&self.root, new_name).is_some() {
            bail!("Сервер с названием «{new_name}» уже существует");
        }
        let target = self.root.join(new_name);
        std::fs::create_dir_all(&target)?;
        if let Err(error) = copy_tree(&source.dir, &target, true) {
            let _ = std::fs::remove_dir_all(&target);
            return Err(error).context("Не удалось скопировать сервер");
        }
        let mut config = source.config.clone();
        config.name = new_name.to_string();
        config.created_at = util::now_rfc3339();
        config.updated_at = config.created_at.clone();
        config.last_error = None;
        let server = Server {
            config,
            dir: target,
        };
        self.save(&server)?;
        log::info!(
            "Сервер «{}» склонирован в «{}»",
            source.config.name,
            new_name
        );
        Ok(server)
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let name = validate_server_name(name).map_err(anyhow::Error::msg)?;
        let dir = self.root.join(name);
        if !dir.exists() {
            bail!("Сервер «{name}» не найден");
        }
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("Не удалось удалить сервер «{name}» ({})", dir.display()))?;
        log::info!("Сервер «{name}» удалён");
        Ok(())
    }
}

fn copy_tree(source: &Path, target: &Path, skip_history: bool) -> Result<()> {
    for entry in std::fs::read_dir(source)
        .with_context(|| format!("Не удалось прочитать {}", source.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if skip_history && matches!(name_str.as_ref(), "logs" | "backups") {
            continue;
        }
        if name_str.ends_with(".part") || name_str.ends_with(".tmp") {
            continue;
        }
        let file_type = entry.file_type()?;
        let destination = target.join(&name);
        if file_type.is_symlink() {
            // Never follow links outside the server directory while cloning.
            continue;
        }
        if file_type.is_dir() {
            std::fs::create_dir_all(&destination)?;
            copy_tree(&entry.path(), &destination, skip_history)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), &destination).with_context(|| {
                format!(
                    "Не удалось скопировать {} в {}",
                    entry.path().display(),
                    destination.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Find the modern Forge/NeoForge argument file created by `--installServer`.
/// `win_args.txt` is preferred on Windows, with `unix_args.txt` as a fallback
/// for servers copied from another machine.
pub fn find_forge_args(dir: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for base in [
        "net/minecraftforge/forge",
        "net/neoforged/neoforge",
        "net/neoforged/forge",
    ] {
        let root = dir.join("libraries").join(base);
        collect_arg_files(&root, 0, &mut candidates);
    }
    candidates.sort();
    candidates
        .iter()
        .find(|path| path.file_name().and_then(OsStr::to_str) == Some("win_args.txt"))
        .or_else(|| candidates.first())
        .cloned()
}

fn collect_arg_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let path = entry.path();
        if kind.is_dir() {
            collect_arg_files(&path, depth + 1, out);
        } else if matches!(
            path.file_name().and_then(OsStr::to_str),
            Some("win_args.txt" | "unix_args.txt")
        ) {
            out.push(path);
        }
    }
}

pub fn find_legacy_forge_jar(dir: &Path) -> Option<PathBuf> {
    let mut jars = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("forge-") && name.ends_with(".jar") && !name.contains("installer") {
            jars.push(entry.path());
        }
    }
    jars.sort();
    jars.pop()
}

/// Server names become directory names, so the same Windows restrictions as
/// client instances apply.
pub fn validate_server_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Введите название сервера".to_string());
    }
    if name.chars().count() > MAX_SERVER_NAME {
        return Err(format!(
            "Название сервера не должно быть длиннее {MAX_SERVER_NAME} символов"
        ));
    }
    if name == "." || name == ".." {
        return Err("Это название зарезервировано Windows".to_string());
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err("Название не может заканчиваться пробелом или точкой".to_string());
    }
    if name
        .chars()
        .any(|character| character.is_control() || "<>:\"/\\|?*".contains(character))
    {
        return Err(
            "Название содержит запрещённые Windows символы: < > : \" / \\ | ? *".to_string(),
        );
    }
    let base = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err("Это имя зарезервировано Windows".to_string());
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(name: &str) -> ServerConfig {
        ServerConfig {
            name: name.into(),
            mc_version: "1.21.4".into(),
            ..Default::default()
        }
    }

    #[test]
    fn creates_renames_clones_and_deletes_servers() {
        let temp = tempfile::tempdir().unwrap();
        let manager = ServerManager::new(temp.path().to_path_buf());
        let server = manager.create(config("Alpha")).unwrap();
        std::fs::write(
            server.properties_path(),
            "server-port=25565\nlevel-name=world\n",
        )
        .unwrap();
        std::fs::create_dir_all(server.world_dir()).unwrap();
        std::fs::write(server.world_dir().join("level.dat"), b"world").unwrap();

        let renamed = manager.rename("Alpha", "Beta").unwrap();
        assert!(!server.dir.exists());
        assert!(renamed.properties_path().is_file());
        assert_eq!(renamed.config.name, "Beta");

        let clone = manager.clone("Beta", "Gamma").unwrap();
        assert!(clone.world_dir().join("level.dat").is_file());
        assert!(!clone.logs_dir().exists());
        assert_eq!(manager.list().unwrap().len(), 2);

        manager.delete("Gamma").unwrap();
        assert_eq!(manager.list().unwrap().len(), 1);
    }

    #[test]
    fn rejects_bad_names_and_memory() {
        assert!(validate_server_name("Мой сервер").is_ok());
        assert!(validate_server_name("bad/name").is_err());
        assert!(validate_server_name("CON").is_err());
        assert!(validate_server_name("").is_err());
        let mut invalid = config("Memory");
        invalid.min_memory_mb = 8192;
        invalid.max_memory_mb = 2048;
        assert!(invalid.validate().is_err());
        let mut invalid = config("Port");
        invalid.port = 80;
        assert!(invalid.validate().is_err());
    }

    #[test]
    fn serializes_cores_as_expected() {
        assert_eq!(
            serde_json::to_string(&ServerCore::NeoForge).unwrap(),
            "\"neoforge\""
        );
        assert_eq!(ServerCore::parse("Paper").unwrap(), ServerCore::Paper);
    }
}
