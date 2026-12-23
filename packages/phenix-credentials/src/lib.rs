//! Host-bound credential sources, independent of providers and agent graphs.
//! A source grants access to one secret, not a searchable secret store.
//! Reads return short-lived zeroizing values; this cannot erase copies made
//! by a transport library, operating system, or remote endpoint.

use std::{error::Error, fmt, sync::RwLock};
use zeroize::Zeroizing;

mod fallback;
pub mod oauth;

pub use fallback::FallbackSecret;

#[cfg(unix)]
mod private_file;
#[cfg(unix)]
pub use private_file::PrivateFileSecret;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretError {
    Unavailable,
    /// The backend does not exist here. It is neither locked nor failing.
    NoBackend,
    InvalidEncoding,
    InvalidName,
    InvalidOAuthConfiguration,
    InvalidOAuthCallback,
    OAuthExchangeFailed,
    InsecureFile,
    TooLarge,
}

impl fmt::Display for SecretError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "credential unavailable",
            Self::NoBackend => "credential backend is not present",
            Self::InvalidEncoding => "invalid credential encoding",
            Self::InvalidName => "invalid credential source name",
            Self::InvalidOAuthConfiguration => "invalid OAuth configuration",
            Self::InvalidOAuthCallback => "invalid or expired OAuth callback",
            Self::OAuthExchangeFailed => "OAuth token exchange failed",
            Self::InsecureFile => "credential file is not private and regular",
            Self::TooLarge => "credential exceeds byte limit",
        })
    }
}

impl Error for SecretError {}

/// Implementations may use an OS secret service, a granted file or another
/// explicitly configured backend. No implicit environment fallback or global lookup.
pub trait SecretSource: Send + Sync {
    fn load(&self) -> Result<Zeroizing<String>, SecretError>;
}

/// Host-side credential management. Providers receive only SecretSource,
/// while frontends and login coordinators may be given write authority.
pub trait SecretStore: SecretSource {
    /// Distinguish an empty slot from an unavailable or locked backend.
    /// Only stores able to prove absence may return None.
    fn lookup(&self) -> Result<Option<Zeroizing<String>>, SecretError> {
        self.load().map(Some)
    }
    fn save(&self, secret: Zeroizing<String>) -> Result<(), SecretError>;
    fn clear(&self) -> Result<(), SecretError>;
}

/// Explicitly selected environment variable. Read on every request, without
/// copying its value into a second persistent cache or falling back to another
/// source. The parent process's environment is not a live shared store.
pub struct EnvironmentSecret {
    name: String,
}

impl EnvironmentSecret {
    pub fn new(name: impl Into<String>) -> Result<Self, SecretError> {
        let name = name.into();
        if name.is_empty() || name.contains(['=', '\0']) {
            return Err(SecretError::InvalidName);
        }
        Ok(Self { name })
    }
}

impl SecretSource for EnvironmentSecret {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        let value = std::env::var(&self.name).map_err(|error| match error {
            std::env::VarError::NotPresent => SecretError::Unavailable,
            std::env::VarError::NotUnicode(_) => SecretError::InvalidEncoding,
        })?;
        Ok(Zeroizing::new(value))
    }
}

/// A host-owned, revocable in-memory source. No Debug implementation exposes
/// the value. Rotation affects subsequent reads, not already issued copies.
pub struct MemorySecret(RwLock<Option<Zeroizing<String>>>);

impl MemorySecret {
    pub fn new(secret: Zeroizing<String>) -> Self {
        Self(RwLock::new(Some(secret)))
    }
}

impl SecretStore for MemorySecret {
    fn save(&self, secret: Zeroizing<String>) -> Result<(), SecretError> {
        *self.0.write().map_err(|_| SecretError::Unavailable)? = Some(secret);
        Ok(())
    }

    fn clear(&self) -> Result<(), SecretError> {
        *self.0.write().map_err(|_| SecretError::Unavailable)? = None;
        Ok(())
    }
}

impl SecretSource for MemorySecret {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        self.0
            .read()
            .map_err(|_| SecretError::Unavailable)?
            .clone()
            .ok_or(SecretError::Unavailable)
    }
}

/// Unix backend for an already opened, host-granted regular file. No path
/// lookup, creation or permission widening. Reads observe in-place changes;
/// atomic path replacement requires the host to grant a new file handle.
/// Exact UTF-8 bytes are returned; no trimming or format inference.
#[cfg(unix)]
pub struct FileSecret(std::fs::File);

#[cfg(unix)]
impl FileSecret {
    pub const MAX_BYTES: usize = 64 * 1024; // Includes signed OAuth credentials.

    pub fn new(file: std::fs::File) -> Result<Self, SecretError> {
        let source = Self(file);
        source.check()?;
        Ok(source)
    }

    fn check(&self) -> Result<(), SecretError> {
        use std::os::unix::fs::MetadataExt;
        let metadata = self.0.metadata().map_err(|_| SecretError::Unavailable)?;
        if !metadata.is_file() || metadata.mode() & 0o077 != 0 {
            return Err(SecretError::InsecureFile);
        }
        if metadata.len() > Self::MAX_BYTES as u64 {
            return Err(SecretError::TooLarge);
        }
        Ok(())
    }
}

#[cfg(unix)]
impl SecretSource for FileSecret {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        use std::os::unix::fs::FileExt;
        self.check()?;
        let mut bytes = Zeroizing::new(vec![0; Self::MAX_BYTES + 1]);
        let mut used = 0;
        while used < bytes.len() {
            match self.0.read_at(&mut bytes[used..], used as u64) {
                Ok(0) => break,
                Ok(count) => used += count,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return Err(SecretError::Unavailable),
            }
        }
        if used > Self::MAX_BYTES {
            return Err(SecretError::TooLarge);
        }
        self.check()?;
        let text = std::str::from_utf8(&bytes[..used]).map_err(|_| SecretError::InvalidEncoding)?;
        Ok(Zeroizing::new(text.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_rotation_and_revocation_affect_subsequent_reads() {
        let source = MemorySecret::new(Zeroizing::new("first".into()));
        let first = source.load().unwrap();
        source.save(Zeroizing::new("second".into())).unwrap();
        assert_eq!(first.as_str(), "first");
        assert_eq!(source.load().unwrap().as_str(), "second");
        source.clear().unwrap();
        assert_eq!(source.load().err(), Some(SecretError::Unavailable));
    }

    #[test]
    fn explicitly_bound_environment_source_validates_names_and_reads_on_demand() {
        assert!(EnvironmentSecret::new("").is_err());
        assert!(EnvironmentSecret::new("A=B").is_err());
        assert!(EnvironmentSecret::new("A\0B").is_err());
        // No process-wide environment mutation in parallel Rust tests.
        let source = EnvironmentSecret::new("PATH").unwrap();
        match std::env::var("PATH") {
            Ok(value) => assert_eq!(source.load().unwrap().as_str(), value),
            Err(_) => assert!(source.load().is_err()),
        }
    }

    #[cfg(unix)]
    #[test]
    fn granted_file_rechecks_permissions_encoding_and_size() {
        use std::io::{Seek, Write};
        use std::os::unix::fs::PermissionsExt;

        let mut file = tempfile::tempfile().unwrap();
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .unwrap();
        file.write_all(b"first").unwrap();
        let source = FileSecret::new(file.try_clone().unwrap()).unwrap();
        assert_eq!(source.load().unwrap().as_str(), "first");
        file.rewind().unwrap();
        file.write_all(b"other").unwrap();
        assert_eq!(source.load().unwrap().as_str(), "other");

        file.set_permissions(std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert_eq!(source.load().err(), Some(SecretError::InsecureFile));
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .unwrap();
        file.rewind().unwrap();
        file.write_all(&[0xff]).unwrap();
        assert_eq!(source.load().err(), Some(SecretError::InvalidEncoding));
        file.set_len(FileSecret::MAX_BYTES as u64 + 1).unwrap();
        assert_eq!(source.load().err(), Some(SecretError::TooLarge));
    }
}
