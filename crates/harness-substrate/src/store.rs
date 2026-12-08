//! Secret storage: macOS Keychain on macOS, a 0600 file elsewhere (on Windows
//! the file relies on the user profile's ACLs).

use std::path::PathBuf;

pub struct SecretStore {
    service: String,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    dir: PathBuf,
}

impl SecretStore {
    pub fn new(service: impl Into<String>, fallback_dir: PathBuf) -> Self {
        Self {
            service: service.into(),
            dir: fallback_dir,
        }
    }

    pub fn backend_name(&self) -> &'static str {
        if cfg!(target_os = "macos") {
            "macOS Keychain"
        } else if cfg!(windows) {
            "local file in your user profile"
        } else {
            "local file (0600)"
        }
    }

    #[cfg(target_os = "macos")]
    pub fn load(&self, key: &str) -> Result<Option<String>, String> {
        let entry = keyring::Entry::new(&self.service, key).map_err(|e| e.to_string())?;
        match entry.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    #[cfg(target_os = "macos")]
    pub fn save(&self, key: &str, value: &str) -> Result<(), String> {
        keyring::Entry::new(&self.service, key)
            .and_then(|e| e.set_password(value))
            .map_err(|e| e.to_string())
    }

    #[cfg(target_os = "macos")]
    pub fn delete(&self, key: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(&self.service, key).map_err(|e| e.to_string())?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}.{key}", self.service))
    }

    #[cfg(not(target_os = "macos"))]
    pub fn load(&self, key: &str) -> Result<Option<String>, String> {
        match std::fs::read_to_string(self.path(key)) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn save(&self, key: &str, value: &str) -> Result<(), String> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.path(key);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&path).map_err(|e| e.to_string())?;
        f.write_all(value.as_bytes()).map_err(|e| e.to_string())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn delete(&self, key: &str) -> Result<(), String> {
        match std::fs::remove_file(self.path(key)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}
