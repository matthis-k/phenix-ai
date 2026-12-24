//! Persistent slots inside a host-granted private directory.
//! Use directory-relative operations; neither a renamed parent path nor a
//! symlink at the credential name can redirect a read to another directory.
use crate::{FileSecret, SecretError, SecretSource, SecretStore};
use rustix::{
    fs::{self, AtFlags, Mode, OFlags},
    io::Errno,
};
use std::{fs::File, io::Write, os::unix::fs::MetadataExt};
use zeroize::Zeroizing;

/// Plaintext at rest, protected by Unix directory/file permissions. This is
/// an explicit alternative to an OS keyring, not an encrypted vault.
/// The host opens the private directory and chooses the slot name.
pub struct PrivateFileSecret {
    directory: File,
    name: String,
}

impl PrivateFileSecret {
    pub fn new(directory: File, name: impl Into<String>) -> Result<Self, SecretError> {
        let name = name.into();
        if name.is_empty()
            || name.len() > 128
            || matches!(name.as_str(), "." | "..")
            || name.contains(['/', '\0'])
            || name.starts_with(".phenix-tmp-")
        {
            return Err(SecretError::InvalidName);
        }
        let source = Self { directory, name };
        source.check_directory()?;
        Ok(source)
    }

    fn check_directory(&self) -> Result<(), SecretError> {
        let metadata = self
            .directory
            .metadata()
            .map_err(|_| SecretError::Unavailable)?;
        if !metadata.is_dir() || metadata.mode() & 0o077 != 0 {
            return Err(SecretError::InsecureFile);
        }
        Ok(())
    }
}

impl SecretSource for PrivateFileSecret {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        self.lookup()?.ok_or(SecretError::Unavailable)
    }
}

impl SecretStore for PrivateFileSecret {
    fn lookup(&self) -> Result<Option<Zeroizing<String>>, SecretError> {
        self.check_directory()?;
        let fd = match fs::openat(
            &self.directory,
            self.name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => return Err(SecretError::InsecureFile),
            Err(_) => return Err(SecretError::Unavailable),
        };
        let value = FileSecret::new(File::from(fd))?.load()?;
        self.check_directory()?;
        Ok(Some(value))
    }

    /// Replace atomically within the granted directory. Concurrent readers
    /// see the old or new complete value. A failed directory sync may mean
    /// the replacement occurred but its crash durability is uncertain.
    fn save(&self, secret: Zeroizing<String>) -> Result<(), SecretError> {
        self.check_directory()?;
        if secret.len() > FileSecret::MAX_BYTES {
            return Err(SecretError::TooLarge);
        }
        let fail = SecretError::Unavailable;
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|_| fail)?;
        let temporary = format!(".phenix-tmp-{:032x}", u128::from_ne_bytes(random));
        let fd = fs::openat(
            &self.directory,
            temporary.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| fail)?;
        let mut file = File::from(fd);
        let result = (|| {
            file.write_all(secret.as_bytes()).map_err(|_| fail)?;
            file.sync_all().map_err(|_| fail)?;
            self.check_directory()?;
            fs::renameat(
                &self.directory,
                temporary.as_str(),
                &self.directory,
                self.name.as_str(),
            )
            .map_err(|_| fail)?;
            self.directory.sync_all().map_err(|_| fail)
        })();
        if result.is_err() {
            let _ = fs::unlinkat(&self.directory, temporary.as_str(), AtFlags::empty());
        }
        result
    }

    /// Remove the directory entry without following symlinks. This is not
    /// secure physical erasure or revocation of already-issued credentials.
    fn clear(&self) -> Result<(), SecretError> {
        self.check_directory()?;
        match fs::unlinkat(&self.directory, self.name.as_str(), AtFlags::empty()) {
            Ok(()) => self
                .directory
                .sync_all()
                .map_err(|_| SecretError::Unavailable),
            Err(Errno::NOENT) => Ok(()),
            Err(_) => Err(SecretError::Unavailable),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn directory() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    #[test]
    fn stored_key_survives_reopen_and_atomic_rotation() {
        let dir = directory();
        let slot = PrivateFileSecret::new(File::open(dir.path()).unwrap(), "key").unwrap();
        assert!(slot.lookup().unwrap().is_none());
        assert_eq!(slot.load().err(), Some(SecretError::Unavailable));
        slot.save(Zeroizing::new("first".into())).unwrap();
        let old = File::open(dir.path().join("key")).unwrap();
        let reopened = PrivateFileSecret::new(File::open(dir.path()).unwrap(), "key").unwrap();
        reopened.save(Zeroizing::new("second".into())).unwrap();
        assert_eq!(
            FileSecret::new(old).unwrap().load().unwrap().as_str(),
            "first"
        );
        assert_eq!(slot.load().unwrap().as_str(), "second");
        assert_eq!(
            std::fs::metadata(dir.path().join("key")).unwrap().mode() & 0o077,
            0
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        slot.clear().unwrap();
        reopened.clear().unwrap();
        assert_eq!(reopened.load().err(), Some(SecretError::Unavailable));
    }

    #[test]
    fn symlink_and_directory_permissions_fail_closed() {
        let dir = directory();
        let outside = directory();
        let target = outside.path().join("target");
        std::fs::write(&target, b"untouched").unwrap();
        symlink(&target, dir.path().join("key")).unwrap();
        let slot = PrivateFileSecret::new(File::open(dir.path()).unwrap(), "key").unwrap();
        assert_eq!(slot.load().err(), Some(SecretError::InsecureFile));
        slot.save(Zeroizing::new("replacement".into())).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched");
        assert_eq!(slot.load().unwrap().as_str(), "replacement");
        assert!(PrivateFileSecret::new(File::open(dir.path()).unwrap(), "../escape").is_err());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(slot.load().err(), Some(SecretError::InsecureFile));
        assert_eq!(
            slot.save(Zeroizing::new("new".into())).err(),
            Some(SecretError::InsecureFile)
        );
    }
}
