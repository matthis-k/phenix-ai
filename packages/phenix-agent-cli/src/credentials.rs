//! Launcher-selected credential acquisition. Provider and frontend code do
//! not receive a writable credential store or choose fallback sources.
use phenix_credentials::{EnvironmentSecret, MemorySecret, SecretSource, SecretStore};
use phenix_plugin::PluginSet;
use phenix_provider::{AccountIdentity, CredentialVerification, Limits, ProviderFactory};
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

pub(super) fn store(spec: &str) -> Result<Arc<dyn SecretStore>, LaunchError> {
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

fn validate_secret(secret: &str) -> io::Result<()> {
    if secret.is_empty()
        || secret.len() > 16 * 1024
        || !secret.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(io::Error::other("invalid credential bytes"));
    }
    Ok(())
}

pub fn read_secret() -> Result<Zeroizing<String>, LaunchError> {
    if io::stdin().is_terminal() {
        return Err(io::Error::other("pipe the exact key from a trusted secret prompt").into());
    }
    let mut secret = Zeroizing::new(String::new());
    io::stdin()
        .lock()
        .take(16 * 1024 + 1)
        .read_to_string(&mut secret)?;
    validate_secret(&secret)?;
    Ok(secret)
}

pub fn manage(action: &str, spec: &str) -> Result<(), LaunchError> {
    let slot = store(spec)?;
    match action {
        "save" => slot.save(read_secret()?)?,
        "clear" => slot.clear()?,
        _ => return Err(io::Error::other("expected credential save or clear").into()),
    }
    Ok(())
}

/// Host-owned enrollment. The proposed key is staged in a disposable memory
/// source and never replaces an existing slot until the exact provider
/// verifies it. A public catalog is not sufficient evidence. The provider
/// receives only read authority, never the destination store.
pub fn enroll(
    plugins: &PluginSet,
    factory: &ProviderFactory,
    account: AccountIdentity,
    save: impl FnOnce(Zeroizing<String>) -> Result<(), phenix_credentials::SecretError>,
    secret: Zeroizing<String>,
    limits: Limits,
    cancelled: impl Fn() -> bool,
) -> Result<CredentialVerification, LaunchError> {
    validate_secret(&secret)?;
    if !factory.requires_credential() || !factory.supports_credential_verification() {
        return Ok(CredentialVerification::Unsupported);
    }
    if cancelled() {
        return Err(io::Error::other("credential enrollment cancelled").into());
    }
    let candidate = Arc::new(MemorySecret::new(secret));
    let instance = factory.authorize(plugins, account, candidate.clone())?;
    let result = instance.verify_credentials(plugins, limits, &cancelled);
    instance.revoke();
    let result = result?;
    if cancelled() {
        return Err(io::Error::other("credential enrollment cancelled").into());
    }
    if result == CredentialVerification::Accepted {
        save(candidate.load()?)?;
    }
    Ok(result)
}

/// CLI selection is an explicit host grant. ACP will use the same enrollment
/// operation with a host-resolved account slot, never a path from the peer.
pub fn enroll_at(
    plugins: &PluginSet,
    factory: &ProviderFactory,
    account: AccountIdentity,
    spec: &str,
    limits: Limits,
) -> Result<CredentialVerification, LaunchError> {
    if !factory.requires_credential() || !factory.supports_credential_verification() {
        return Ok(CredentialVerification::Unsupported);
    }
    let slot = store(spec)?;
    enroll(
        plugins,
        factory,
        account,
        |key| slot.save(key),
        read_secret()?,
        limits,
        || false,
    )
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

    #[test]
    fn verified_enrollment_preserves_previous_secret_on_rejection_and_failure() {
        use phenix_graph::Failure;
        use phenix_plugin::PluginCatalog;
        use phenix_provider::{
            AccountId, ApiKey, ConnectionDefinition, CredentialVerifier, Endpoint,
            ObservationContext, ProtocolDefinition, ProviderDefinition,
        };
        use phenix_provider_openai::ChatCompletions;

        struct Verify;
        impl CredentialVerifier for Verify {
            fn verify(
                &self,
                context: ObservationContext<'_>,
            ) -> Result<CredentialVerification, Failure> {
                let headers = context.authority.target("key")?.authorize()?.into_headers();
                match headers.first().map(|header| header.as_str()) {
                    Some("authorization: Bearer accepted") => Ok(CredentialVerification::Accepted),
                    Some("authorization: Bearer rejected") => Ok(CredentialVerification::Rejected),
                    _ => Err(Failure::application_message(
                        "fixture verification unavailable",
                    )),
                }
            }
        }

        let definition = ProviderDefinition::new(
            "fixture",
            vec![
                ConnectionDefinition::new(
                    "api",
                    Endpoint::new("https://example.org/v1").unwrap(),
                    ApiKey::bearer(),
                    vec![ProtocolDefinition::new(ChatCompletions::default()).unwrap()],
                )
                .unwrap()
                .with_verifier(Verify),
            ],
        )
        .unwrap();
        let mut catalog = PluginCatalog::new();
        let key = catalog.register("fixture", Ok).unwrap();
        let mut plugins = catalog.instance();
        plugins.load(&key, definition).unwrap();
        let factory = ProviderFactory::select(&plugins, "fixture", "fixture", "api").unwrap();
        let account = AccountIdentity {
            id: AccountId::generate(),
            label: Some("Work".into()),
        };
        let slot = MemorySecret::new(Zeroizing::new("previous".into()));
        let attempt = |secret: &str, cancelled: bool| {
            enroll(
                &plugins,
                &factory,
                account.clone(),
                |key| slot.save(key),
                Zeroizing::new(secret.into()),
                Limits::default(),
                || cancelled,
            )
        };
        assert_eq!(
            attempt("rejected", false).unwrap(),
            CredentialVerification::Rejected
        );
        assert!(attempt("offline", false).is_err());
        assert!(attempt("accepted", true).is_err());
        assert!(attempt("invalid\nkey", false).is_err());
        assert_eq!(slot.load().unwrap().as_str(), "previous");
        assert_eq!(
            attempt("accepted", false).unwrap(),
            CredentialVerification::Accepted
        );
        assert_eq!(slot.load().unwrap().as_str(), "accepted");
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
