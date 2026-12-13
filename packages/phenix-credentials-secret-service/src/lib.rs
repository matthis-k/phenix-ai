//! Linux Secret Service credential slots. No D-Bus protocol implementation
//! or fallback to plaintext files; applications explicitly opt into this crate.
#![cfg(target_os = "linux")]

use phenix_credentials::{SecretError, SecretSource, SecretStore};
use secret_service::{EncryptionType, blocking::SecretService};
use std::{collections::HashMap, sync::Mutex};
use zeroize::Zeroizing;

/// A host-selected item in the default desktop keyring. Attribute values
/// identify the slot, not the secret; do not put sensitive information there.
/// Access uses an encrypted D-Bus session. A locked keyring fails closed.
/// The host owns the slot exclusively across processes.
pub struct KeyringSecret {
    slot: String,
    operation: Mutex<()>,
}

impl KeyringSecret {
    const MAX_BYTES: usize = 64 * 1024; // Includes signed OAuth credentials.

    pub fn new(slot: impl Into<String>) -> Result<Self, SecretError> {
        let slot = slot.into();
        if slot.is_empty()
            || slot.len() > 128
            || !slot
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            return Err(SecretError::InvalidName);
        }
        Ok(Self {
            slot,
            operation: Mutex::new(()),
        })
    }

    fn attributes(&self) -> HashMap<&str, &str> {
        HashMap::from([
            ("application", "phenix"),
            ("phenix-credential-slot", self.slot.as_str()),
        ])
    }
}

impl SecretSource for KeyringSecret {
    fn load(&self) -> Result<Zeroizing<String>, SecretError> {
        self.lookup()?.ok_or(SecretError::Unavailable)
    }
}

impl SecretStore for KeyringSecret {
    fn lookup(&self) -> Result<Option<Zeroizing<String>>, SecretError> {
        let fail = SecretError::Unavailable;
        let _operation = self.operation.lock().map_err(|_| fail)?;
        let service = SecretService::connect(EncryptionType::Dh).map_err(|_| fail)?;
        let collection = service.get_default_collection().map_err(|_| fail)?;
        if collection.is_locked().map_err(|_| fail)? {
            return Err(fail);
        }
        let items = collection
            .search_items(self.attributes())
            .map_err(|_| fail)?;
        if items.is_empty() {
            return Ok(None);
        }
        let [item] = items.as_slice() else {
            return Err(fail);
        };
        if item.is_locked().map_err(|_| fail)? {
            return Err(fail);
        }
        let bytes = Zeroizing::new(item.get_secret().map_err(|_| fail)?);
        if bytes.len() > Self::MAX_BYTES {
            return Err(SecretError::TooLarge);
        }
        let value = std::str::from_utf8(&bytes).map_err(|_| SecretError::InvalidEncoding)?;
        Ok(Some(Zeroizing::new(value.to_owned())))
    }

    fn save(&self, secret: Zeroizing<String>) -> Result<(), SecretError> {
        if secret.len() > Self::MAX_BYTES {
            return Err(SecretError::TooLarge);
        }
        let fail = SecretError::Unavailable;
        let _operation = self.operation.lock().map_err(|_| fail)?;
        let service = SecretService::connect(EncryptionType::Dh).map_err(|_| fail)?;
        let collection = service.get_default_collection().map_err(|_| fail)?;
        if collection.is_locked().map_err(|_| fail)? {
            return Err(fail);
        }
        let items = collection
            .search_items(self.attributes())
            .map_err(|_| fail)?;
        match items.as_slice() {
            [] => {
                collection
                    .create_item(
                        "Phenix credential",
                        self.attributes(),
                        secret.as_bytes(),
                        true,
                        "text/plain",
                    )
                    .map_err(|_| fail)?;
            }
            [item] => {
                if item.is_locked().map_err(|_| fail)? {
                    return Err(fail);
                }
                item.set_secret(secret.as_bytes(), "text/plain")
                    .map_err(|_| fail)?;
            }
            _ => return Err(fail),
        }
        Ok(())
    }

    fn clear(&self) -> Result<(), SecretError> {
        let fail = SecretError::Unavailable;
        let _operation = self.operation.lock().map_err(|_| fail)?;
        let service = SecretService::connect(EncryptionType::Dh).map_err(|_| fail)?;
        let collection = service.get_default_collection().map_err(|_| fail)?;
        if collection.is_locked().map_err(|_| fail)? {
            return Err(fail);
        }
        let items = collection
            .search_items(self.attributes())
            .map_err(|_| fail)?;
        match items.as_slice() {
            [] => Ok(()),
            [item] => {
                if item.is_locked().map_err(|_| fail)? {
                    return Err(fail);
                }
                item.delete().map_err(|_| fail)
            }
            _ => Err(fail),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_construction_is_offline_and_checks_identifier() {
        for invalid in ["", "../key", "two slots", "account@example.com"] {
            assert!(KeyringSecret::new(invalid).is_err());
        }
        let slot = KeyringSecret::new("provider.account-1").unwrap();
        assert_eq!(slot.attributes()["application"], "phenix");
        assert_eq!(
            slot.attributes()["phenix-credential-slot"],
            "provider.account-1"
        );
    }

    /// Run only against an explicitly provisioned, disposable unlocked
    /// Secret Service session. Never run automatically on a user's keyring.
    #[test]
    #[ignore = "requires a disposable unlocked Secret Service"]
    fn real_keyring_roundtrip() {
        let slot = std::env::var("PHENIX_TEST_KEYRING_SLOT").unwrap();
        assert!(slot.starts_with("test-"));
        let source = KeyringSecret::new(&slot).unwrap();
        assert!(source.load().is_err());
        source.save(Zeroizing::new("fixture-one".into())).unwrap();
        let reopened = KeyringSecret::new(&slot).unwrap();
        assert_eq!(reopened.load().unwrap().as_str(), "fixture-one");
        reopened.save(Zeroizing::new("fixture-two".into())).unwrap();
        assert_eq!(source.load().unwrap().as_str(), "fixture-two");
        source.clear().unwrap();
        assert_eq!(reopened.load().err(), Some(SecretError::Unavailable));
    }
}
