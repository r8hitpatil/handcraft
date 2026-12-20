//! OS-backed secret vault trait and error type.

use thiserror::Error;
pub use zeroize::Zeroizing;

/// Default secret name for the cache master key.
pub const CACHE_MASTER_KEY_NAME: &str = "handcraft.cache.master";

/// Expected byte length of the cache master key.
pub const MASTER_KEY_LEN: usize = 32;

/// Errors raised by the OS secret vault.
#[derive(Debug, Error)]
pub enum VaultError {
    /// Reading from the OS secret vault failed.
    #[error("Could not read secret from OS vault: {0}")]
    Read(String),

    /// Writing to the OS secret vault failed.
    #[error("Could not write secret to OS vault: {0}")]
    Write(String),

    /// Deleting from the OS secret vault failed.
    #[error("Could not delete secret from OS vault: {0}")]
    Delete(String),

    /// Random key generation failed.
    #[error("Could not generate random key: {0}")]
    KeyGen(String),

    /// Stored key had an unexpected byte length.
    #[error("Stored vault key has invalid length ({0} bytes, expected {MASTER_KEY_LEN})")]
    InvalidKeyLength(usize),
}

/// Trait abstracting OS credential/secret storage for the cache master key.
pub trait SecretVault: Send + Sync {
    /// Retrieves the secret bytes for `name`, or `None` if no entry exists.
    fn get(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, VaultError>;

    /// Stores or overwrites `secret` under `name`.
    fn set(&self, name: &str, secret: &[u8]) -> Result<(), VaultError>;

    /// Deletes the entry for `name` if it exists (no-op if absent).
    fn delete(&self, name: &str) -> Result<(), VaultError>;

    /// Returns the 32-byte cache master key, generating and persisting a new one if absent.
    fn get_or_create_key(&self) -> Result<[u8; MASTER_KEY_LEN], VaultError> {
        if let Some(existing) = self.get(CACHE_MASTER_KEY_NAME)? {
            if existing.len() != MASTER_KEY_LEN {
                return Err(VaultError::InvalidKeyLength(existing.len()));
            }
            let mut key = [0u8; MASTER_KEY_LEN];
            key.copy_from_slice(&existing);
            return Ok(key);
        }

        let mut key = Zeroizing::new([0u8; MASTER_KEY_LEN]);
        getrandom::fill(key.as_mut()).map_err(|err| VaultError::KeyGen(err.to_string()))?;
        self.set(CACHE_MASTER_KEY_NAME, key.as_ref())?;
        Ok(*key)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct MemoryVault {
        entries: Mutex<HashMap<String, Vec<u8>>>,
    }

    impl SecretVault for MemoryVault {
        fn get(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>, VaultError> {
            let guard = self.entries.lock().expect("lock");
            Ok(guard.get(name).cloned().map(Zeroizing::new))
        }

        fn set(&self, name: &str, secret: &[u8]) -> Result<(), VaultError> {
            let mut guard = self.entries.lock().expect("lock");
            guard.insert(name.to_owned(), secret.to_vec());
            Ok(())
        }

        fn delete(&self, name: &str) -> Result<(), VaultError> {
            let mut guard = self.entries.lock().expect("lock");
            guard.remove(name);
            Ok(())
        }
    }

    #[test]
    fn get_or_create_key_creates_then_reuses_key() {
        let vault = MemoryVault::default();
        let first = vault.get_or_create_key().expect("create key");
        let second = vault.get_or_create_key().expect("read existing key");
        assert_eq!(first, second);
        assert_ne!(first, [0u8; MASTER_KEY_LEN]);
    }

    #[test]
    fn get_or_create_key_rejects_wrong_length() {
        let vault = MemoryVault::default();
        vault.set(CACHE_MASTER_KEY_NAME, &[1, 2, 3]).expect("seed");
        let err = vault
            .get_or_create_key()
            .expect_err("wrong length must fail");
        assert!(matches!(err, VaultError::InvalidKeyLength(3)));
    }
}
