use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, Once, OnceLock};

use anyhow::{Context, Result};
use chrono::Local;
use log::{LevelFilter, Log, Metadata, Record};

static LOGGER: OnceLock<FileLogger> = OnceLock::new();
static INIT: Once = Once::new();
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

struct FileLogger {
    file: Mutex<File>,
}

impl Log for FileLogger {
    fn enabled(&self, _metadata: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        let line = format!(
            "{} [{}] {}: {}\n",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            record.level(),
            record.target(),
            record.args()
        );
        // Logging must never panic and never take down an installation.
        if let Ok(mut file) = self.file.lock() {
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
        // A GUI-subsystem executable may not have a valid stderr handle.
        let _ = std::io::stderr().write_all(line.as_bytes());
    }

    fn flush(&self) {
        if let Ok(mut file) = self.file.lock() {
            let _ = file.flush();
        }
    }
}

fn open_log(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Не удалось создать каталог логов {}", parent.display()))?;
    }
    if let Ok(metadata) = std::fs::metadata(path) {
        if metadata.len() > 10 * 1024 * 1024 {
            let rotated = path.with_extension("log.1");
            let _ = std::fs::remove_file(&rotated);
            let _ = std::fs::rename(path, rotated);
        }
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("Не удалось открыть лог {}", path.display()))
}

pub fn init(log_dir: &Path) -> Result<()> {
    let path = log_dir.join("nexusmc.log");
    LOG_PATH.get_or_init(|| path.clone());
    let mut result: Result<()> = Ok(());
    INIT.call_once(|| {
        result = (|| {
            let file = open_log(&path)?;
            let logger = FileLogger {
                file: Mutex::new(file),
            };
            let _ = LOGGER.set(logger);
            log::set_logger(LOGGER.get().expect("logger initialized"))
                .map_err(|error| anyhow::anyhow!("Не удалось установить logger: {error}"))?;
            log::set_max_level(LevelFilter::Debug);
            Ok(())
        })();
    });
    result?;
    log::info!(
        "NEXUS MC {} запущен, лог: {}",
        crate::LAUNCHER_VERSION,
        path.display()
    );
    Ok(())
}

/// Used by the panic/fatal-error path when logging may not be initialized yet.
pub fn fatal_to_disk(message: &str) -> Result<()> {
    if let Some(path) = LOG_PATH.get() {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(
            file,
            "{} [FATAL] {}",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            message
        )?;
    } else if let Some(data_dir) = dirs::data_dir() {
        let dir = data_dir.join("NexusMC").join("logs");
        std::fs::create_dir_all(&dir)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("fatal.log"))?;
        writeln!(
            file,
            "{} [FATAL] {}",
            Local::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            message
        )?;
    }
    Ok(())
}
