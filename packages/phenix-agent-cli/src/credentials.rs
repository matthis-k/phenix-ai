//! Launcher-selected credential acquisition. Provider and frontend code do
//! not receive a writable credential store or choose fallback sources.
use phenix_credentials::{EnvironmentSecret, SecretSource, SecretStore};
use std::{
    error::Error,
    io::{self, IsTerminal, Read},
    sync::Arc,
};
use zeroize::Zeroizing;

type LaunchError = Box<dyn Error + Send + Sync>;

fn split(spec: &str) -> Result<(&str, &str), LaunchError> {
    let (kind, name) = spec
        .split_once(':')
        .ok_or_else(|| io::Error::other("expected env:, file: or keyring: credential source"))?;
    if name.is_empty() {
        return Err(io::Error::other("credential source must name a slot").into());
    }
    Ok((kind, name))
}

pub fn source(spec: &str) -> Result<Arc<dyn SecretSource>, LaunchError> {
    let (kind, name) = split(spec)?;
    if kind == "env" {
        return Ok(Arc::new(EnvironmentSecret::new(name)?));
    }
    let slot = store(spec)?;
    Ok(slot)
}

fn store(spec: &str) -> Result<Arc<dyn SecretStore>, LaunchError> {
    let (kind, name) = split(spec)?;
    match kind {
        #[cfg(unix)]
        "file" => {
            use std::{fs::File, path::Path};
            let path = Path::new(name);
            if !path.is_absolute() {
                return Err(io::Error::other("credential slot must be an absolute path").into());
            }
            let directory = path
                .parent()
                .ok_or_else(|| io::Error::other("missing credential directory"))?;
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::other("invalid credential slot name"))?;
            if !std::fs::symlink_metadata(directory)?.is_dir() {
                return Err(io::Error::other("credential directory must not be a symlink").into());
            }
            Ok(Arc::new(phenix_credentials::PrivateFileSecret::new(
                File::open(directory)?,
                name,
            )?))
        }
        #[cfg(target_os = "linux")]
        "keyring" => Ok(Arc::new(
            phenix_credentials_secret_service::KeyringSecret::new(name)?,
        )),
        _ => Err(io::Error::other("unsupported or non-writable credential source").into()),
    }
}

pub fn manage(action: &str, spec: &str) -> Result<(), LaunchError> {
    let slot = store(spec)?;
    match action {
        "save" => {
            if io::stdin().is_terminal() {
                return Err(
                    io::Error::other("pipe the exact key from a trusted secret prompt").into(),
                );
            }
            let mut secret = Zeroizing::new(String::new());
            io::stdin()
                .lock()
                .take(16 * 1024 + 1)
                .read_to_string(&mut secret)?;
            if secret.is_empty()
                || secret.len() > 16 * 1024
                || !secret.bytes().all(|byte| byte.is_ascii_graphic())
            {
                return Err(io::Error::other("invalid credential bytes").into());
            }
            slot.save(secret)?;
        }
        "clear" => slot.clear()?,
        _ => return Err(io::Error::other("expected credential save or clear").into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_selection_is_explicit_and_offline() {
        assert!(source("env:PATH").is_ok());
        assert!(source("PATH").is_err());
        assert!(source("env:").is_err());
        assert!(source("env:A=B").is_err());
        assert!(store("env:PATH").is_err());
        assert!(source("unknown:slot").is_err());
        #[cfg(target_os = "linux")]
        {
            assert!(source("keyring:openai.personal").is_ok());
            assert!(source("keyring:../escape").is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn stored_source_observes_rotation_and_revocation() {
        use std::os::unix::fs::DirBuilderExt;
        let dir =
            std::env::temp_dir().join(format!("phenix-launcher-secret-{}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let spec = format!("file:{}/key", dir.display());
        let slot = store(&spec).unwrap();
        let reader = source(&spec).unwrap();
        assert!(reader.load().is_err());
        slot.save(Zeroizing::new("first".into())).unwrap();
        assert_eq!(reader.load().unwrap().as_str(), "first");
        slot.save(Zeroizing::new("second".into())).unwrap();
        assert_eq!(reader.load().unwrap().as_str(), "second");
        slot.clear().unwrap();
        assert!(reader.load().is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
