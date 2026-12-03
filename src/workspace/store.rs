//! Secure at-rest storage for the NEXUS launcher token.
//!
//! Windows DPAPI (`CryptProtectData`) ties the encrypted blob to the current
//! Windows user. The token is never written to `config.json`, logs or the
//! WebView. The file in the launcher data directory is useless on another
//! account or machine.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

const TOKEN_FILE: &str = "workspace-token.bin";
const MAGIC: &[u8; 6] = b"NXTOK1";
const ENTROPY: &[u8] = b"NexusMC-Workspace-Token-v1";

#[derive(Clone, Serialize, Deserialize)]
pub struct StoredToken {
    pub base_url: String,
    pub token: String,
}

pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join(TOKEN_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<Option<StoredToken>> {
        if !self.path.is_file() {
            return Ok(None);
        }
        let bytes = std::fs::read(&self.path)
            .with_context(|| format!("Не удалось прочитать {}", self.path.display()))?;
        if bytes.len() < MAGIC.len() + 1 || &bytes[..MAGIC.len()] != MAGIC {
            bail!("Файл токена NEXUS повреждён");
        }
        let plain = unprotect(&bytes[MAGIC.len()..])?;
        let stored: StoredToken =
            serde_json::from_slice(&plain).context("Токен NEXUS повреждён")?;
        if stored.token.trim().is_empty() || stored.base_url.trim().is_empty() {
            bail!("Файл токена NEXUS пуст");
        }
        Ok(Some(stored))
    }

    /// The token is bound to the server origin it was issued for. Changing the
    /// repository URL in config.json can therefore never forward an existing
    /// token to a different host.
    pub fn save(&self, base_url: &str, token: &str) -> Result<()> {
        if token.trim().is_empty() {
            bail!("Пустой токен NEXUS нельзя сохранить");
        }
        let base_url = base_url.trim_end_matches('/');
        if base_url.is_empty() {
            bail!("Пустой адрес NEXUS нельзя сохранить вместе с токеном");
        }
        let payload = serde_json::to_vec(&StoredToken {
            base_url: base_url.to_string(),
            token: token.to_string(),
        })?;
        let protected = protect(&payload)?;
        let mut bytes = Vec::with_capacity(MAGIC.len() + protected.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&protected);
        crate::util::write_bytes_atomic(&self.path, &bytes)
            .context("Не удалось сохранить токен NEXUS")
    }

    pub fn clear(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error)
                .with_context(|| format!("Не удалось удалить токен {}", self.path.display())),
        }
    }

    pub fn exists(&self) -> bool {
        self.path.is_file()
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;

    use anyhow::{Context, Result};

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            description: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            description: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        transform(data, true)
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        transform(data, false)
    }

    fn transform(data: &[u8], encrypt: bool) -> Result<Vec<u8>> {
        if data.len() > 64 * 1024 {
            anyhow::bail!("Слишком большой блок данных для DPAPI");
        }
        let mut input = data.to_vec();
        let mut entropy = super::ENTROPY.to_vec();
        let input_blob = DataBlob {
            cb_data: input.len() as u32,
            pb_data: input.as_mut_ptr(),
        };
        let entropy_blob = DataBlob {
            cb_data: entropy.len() as u32,
            pb_data: entropy.as_mut_ptr(),
        };
        let mut output = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            if encrypt {
                CryptProtectData(
                    &input_blob,
                    std::ptr::null(),
                    &entropy_blob,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptUnprotectData(
                    &input_blob,
                    std::ptr::null_mut(),
                    &entropy_blob,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error())
                .context("Windows DPAPI не смог обработать токен NEXUS");
        }
        let result =
            unsafe { std::slice::from_raw_parts(output.pb_data, output.cb_data as usize).to_vec() };
        unsafe {
            if !output.pb_data.is_null() {
                LocalFree(output.pb_data as *mut c_void);
            }
        }
        Ok(result)
    }
}

#[cfg(windows)]
fn protect(data: &[u8]) -> Result<Vec<u8>> {
    platform::protect(data)
}

#[cfg(windows)]
fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
    platform::unprotect(data)
}

#[cfg(not(windows))]
fn protect(_data: &[u8]) -> Result<Vec<u8>> {
    bail!("Защищённое хранение токена NEXUS поддерживается только в Windows")
}

#[cfg(not(windows))]
fn unprotect(_data: &[u8]) -> Result<Vec<u8>> {
    bail!("Защищённое хранение токена NEXUS поддерживается только в Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(windows)]
    fn token_roundtrip_is_encrypted() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path());
        assert!(store.load().unwrap().is_none());
        store
            .save("https://nexus.example.com", "nxl_secret_token_value")
            .unwrap();
        let stored = store.load().unwrap().unwrap();
        assert_eq!(stored.base_url, "https://nexus.example.com");
        assert_eq!(stored.token, "nxl_secret_token_value");
        let raw = std::fs::read(store.path()).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("nxl_secret_token_value"));
        store.clear().unwrap();
        assert!(store.load().unwrap().is_none());
    }
}
