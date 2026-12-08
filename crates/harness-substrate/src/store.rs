//! Secret storage: a private file (0600, in a 0700 folder) by default, or the
//! macOS Keychain when asked for.
//!
//! The Keychain is opt-in because macOS ties an item to the binary that wrote
//! it: after every `cargo install` the new, unsigned binary is a stranger and
//! macOS asks for the Keychain password on each read and write.

use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretBackend {
    File,
    Keychain,
}

pub struct SecretStore {
    service: String,
    dir: PathBuf,
    backend: SecretBackend,
}

impl SecretStore {
    /// File store in `dir`.
    pub fn new(service: impl Into<String>, dir: PathBuf) -> Self {
        Self {
            service: service.into(),
            dir,
            backend: SecretBackend::File,
        }
    }

    /// Use the macOS Keychain instead (ignored on other systems).
    pub fn with_keychain(mut self, on: bool) -> Self {
        if on && cfg!(target_os = "macos") {
            self.backend = SecretBackend::Keychain;
        }
        self
    }

    pub fn backend(&self) -> SecretBackend {
        self.backend
    }

    pub fn backend_name(&self) -> String {
        match self.backend {
            SecretBackend::Keychain => "macOS Keychain".into(),
            SecretBackend::File => format!("{} (owner-only file)", self.dir.display()),
        }
    }

    pub fn load(&self, key: &str) -> Result<Option<String>, String> {
        match self.backend {
            SecretBackend::Keychain => keychain::load(&self.service, key),
            SecretBackend::File => match std::fs::read_to_string(self.path(key)) {
                Ok(v) => Ok(Some(v)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.to_string()),
            },
        }
    }

    pub fn save(&self, key: &str, value: &str) -> Result<(), String> {
        match self.backend {
            SecretBackend::Keychain => keychain::save(&self.service, key, value),
            SecretBackend::File => self.save_file(key, value),
        }
    }

    pub fn delete(&self, key: &str) -> Result<(), String> {
        match self.backend {
            SecretBackend::Keychain => keychain::delete(&self.service, key),
            SecretBackend::File => match std::fs::remove_file(self.path(key)) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            },
        }
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}.{key}", self.service))
    }

    fn save_file(&self, key: &str, value: &str) -> Result<(), String> {
        use std::io::Write;
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let path = self.path(key);
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            opts.mode(0o600);
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
            // `mode` only applies when the file is created; tighten old ones too.
            if path.exists() {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| e.to_string())?;
            }
        }
        let mut f = opts.open(&path).map_err(|e| e.to_string())?;
        f.write_all(value.as_bytes()).map_err(|e| e.to_string())
    }
}

#[cfg(target_os = "macos")]
mod keychain {
    pub fn load(service: &str, key: &str) -> Result<Option<String>, String> {
        let entry = keyring::Entry::new(service, key).map_err(|e| e.to_string())?;
        match entry.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn save(service: &str, key: &str, value: &str) -> Result<(), String> {
        keyring::Entry::new(service, key)
            .and_then(|e| e.set_password(value))
            .map_err(|e| e.to_string())
    }

    pub fn delete(service: &str, key: &str) -> Result<(), String> {
        let entry = keyring::Entry::new(service, key).map_err(|e| e.to_string())?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod keychain {
    const NO: &str = "the Keychain is only available on macOS";
    pub fn load(_: &str, _: &str) -> Result<Option<String>, String> {
        Err(NO.into())
    }
    pub fn save(_: &str, _: &str, _: &str) -> Result<(), String> {
        Err(NO.into())
    }
    pub fn delete(_: &str, _: &str) -> Result<(), String> {
        Err(NO.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_store_round_trip_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::new("svc", dir.path().join("secrets"));
        assert_eq!(store.backend(), SecretBackend::File);
        assert_eq!(store.load("k").unwrap(), None);
        store.save("k", "v1").unwrap();
        store.save("k", "v2").unwrap();
        assert_eq!(store.load("k").unwrap().as_deref(), Some("v2"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(dir.path().join("secrets/svc.k")), 0o600);
            assert_eq!(mode(dir.path().join("secrets")), 0o700);
        }
        store.delete("k").unwrap();
        assert_eq!(store.load("k").unwrap(), None);
    }
}
