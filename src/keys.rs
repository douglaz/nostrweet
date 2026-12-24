//! Deterministic per-account Nostr keys derived from one BIP39 mnemonic.

use anyhow::{Context, Result};
use nostr_sdk::prelude::{Keys, SecretKey};
use sha2::{Digest, Sha256};
use std::fmt;

const DOMAIN: &[u8] = b"nostrweet:v2:";

/// BIP39 mnemonic that never prints its phrase.
pub struct Mnemonic(bip39::Mnemonic);

impl fmt::Debug for Mnemonic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Mnemonic(<redacted>)")
    }
}

impl Mnemonic {
    pub fn parse(phrase: &str) -> Result<Self> {
        bip39::Mnemonic::parse(phrase.trim())
            .map(Self)
            .context("Invalid BIP39 mnemonic")
    }

    /// Keys for a normalized handle: `SHA256(seed || "nostrweet:v2:" || handle)`.
    pub fn derive_keys(&self, handle: &str) -> Result<Keys> {
        let mut hasher = Sha256::new();
        hasher.update(self.0.to_seed(""));
        hasher.update(DOMAIN);
        hasher.update(handle.as_bytes());
        let secret = SecretKey::from_slice(&hasher.finalize())
            .with_context(|| format!("Derived an invalid secret key for @{handle}"))?;
        Ok(Keys::new(secret))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PHRASE: &str = "abandon abandon abandon abandon abandon abandon abandon abandon \
                          abandon abandon abandon about";

    /// The expected key was computed independently. A change here means every mirrored
    /// account would silently move to a new Nostr identity.
    #[test]
    fn derivation_is_stable_and_per_handle() -> Result<()> {
        let mnemonic = Mnemonic::parse(PHRASE)?;
        assert_eq!(
            mnemonic.derive_keys("nasa")?.secret_key().to_secret_hex(),
            "3b577434ffcd2aa0b2555d01d9444a40957049cbf0be6d2c1902aad9f00d1a9d"
        );
        assert_ne!(
            mnemonic.derive_keys("nasa")?.public_key(),
            mnemonic.derive_keys("esa")?.public_key()
        );
        Ok(())
    }

    #[test]
    fn phrase_never_reaches_debug_or_errors() -> Result<()> {
        let debug = format!("{mnemonic:?}", mnemonic = Mnemonic::parse(PHRASE)?);
        assert!(!debug.contains("abandon"), "{debug}");

        let error = Mnemonic::parse("hunter2 hunter2 hunter2").err();
        let error = format!("{error:?}");
        assert!(!error.contains("hunter2"), "{error}");
        Ok(())
    }
}
