use std::fmt;

use engine::Address;
use pgp::composed::{
    ArmorOptions, Deserializable, EncryptionCaps, KeyType, SecretKeyParamsBuilder, SignedKeyDetails,
    SignedPublicKey, SignedPublicSubKey, SignedSecretKey, SubkeyParamsBuilder,
};
use pgp::crypto::ecc_curve::ECCCurve;
use pgp::packet::{Signature, SignatureType};
use pgp::ser::Serialize;
use pgp::types::{KeyDetails, Password, SigningKey};

use crate::{Error, Result};

/// Upper-case hex fingerprint of an OpenPGP key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Fingerprint(pub String);

impl From<pgp::types::Fingerprint> for Fingerprint {
    fn from(fingerprint: pgp::types::Fingerprint) -> Self {
        Fingerprint(format!("{fingerprint:X}"))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A public key (certificate) whose self-signatures have been checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicKey(pub(crate) SignedPublicKey);

impl PublicKey {
    /// Parses one armored public key, as exported by GnuPG or [`PublicKey::to_armored`].
    pub fn from_armored(armored: &str) -> Result<PublicKey> {
        let (key, _) = SignedPublicKey::from_reader_single(armored.as_bytes())?;
        key.verify_bindings()?;
        Ok(PublicKey(key))
    }

    pub fn to_armored(&self) -> Result<String> {
        Ok(self.0.to_armored_string(ArmorOptions::default())?)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.0.fingerprint().into()
    }

    /// The lower-cased email addresses of the key's user IDs.
    pub fn emails(&self) -> Vec<String> {
        emails(&self.0.details)
    }

    pub(crate) fn has_email(&self, email: &str) -> bool {
        self.emails().contains(&email.to_lowercase())
    }
}

/// Where secret keys are kept: the encrypted store (ADR-0003). This crate hands secret keys to
/// it and nowhere else; it stores them without a passphrase because the store is encrypted.
pub trait SecretKeyStore {
    /// Keeps `key` (binary OpenPGP transferable secret key), replacing one with the same
    /// fingerprint.
    fn save_secret_key(&mut self, fingerprint: &Fingerprint, key: Vec<u8>) -> Result<()>;

    /// Every secret key saved, in the form it was saved.
    fn secret_keys(&self) -> Result<Vec<Vec<u8>>>;
}

/// Generates an Ed25519 signing key with a Curve25519 encryption subkey for `owner`, saves the
/// secret key in `store` and returns the public key to publish.
pub fn generate_key(owner: &Address, store: &mut impl SecretKeyStore) -> Result<PublicKey> {
    let user_id = match &owner.name {
        Some(name) => format!("{name} <{}>", owner.email),
        None => format!("<{}>", owner.email),
    };
    let encryption = SubkeyParamsBuilder::default()
        .key_type(KeyType::ECDH(ECCCurve::Curve25519Legacy))
        .can_encrypt(EncryptionCaps::All)
        .build()
        .map_err(|e| Error::Pgp(e.to_string()))?;
    let key = SecretKeyParamsBuilder::default()
        .key_type(KeyType::Ed25519Legacy)
        .can_certify(true)
        .can_sign(true)
        .primary_user_id(user_id)
        .subkeys(vec![encryption])
        .build()
        .map_err(|e| Error::Pgp(e.to_string()))?
        .generate(rand::thread_rng())?;
    save(key, store)
}

/// Imports an armored secret key, removing its `passphrase` (empty for none), saves it in
/// `store` and returns its public key.
pub fn import_secret_key(
    armored: &str,
    passphrase: &str,
    store: &mut impl SecretKeyStore,
) -> Result<PublicKey> {
    let (mut key, _) = SignedSecretKey::from_reader_single(armored.as_bytes())?;
    key.verify_bindings()?;
    let passphrase = Password::from(passphrase);
    key.primary_key.remove_password(&passphrase)?;
    for subkey in &mut key.secret_subkeys {
        subkey.key.remove_password(&passphrase)?;
    }
    save(key, store)
}

fn save(key: SignedSecretKey, store: &mut impl SecretKeyStore) -> Result<PublicKey> {
    store.save_secret_key(&key.fingerprint().into(), key.to_bytes()?)?;
    Ok(PublicKey(key.to_public_key()))
}

pub(crate) fn secret_keys(store: &impl SecretKeyStore) -> Result<Vec<SignedSecretKey>> {
    store
        .secret_keys()?
        .iter()
        .map(|bytes| Ok(SignedSecretKey::from_bytes(bytes.as_slice())?))
        .collect()
}

pub(crate) fn emails(details: &SignedKeyDetails) -> Vec<String> {
    details
        .users
        .iter()
        .filter_map(|user| user.id.as_str())
        .filter_map(email_of)
        .collect()
}

fn email_of(user_id: &str) -> Option<String> {
    let address = match (user_id.rfind('<'), user_id.rfind('>')) {
        (Some(start), Some(end)) if start < end => &user_id[start + 1..end],
        _ => user_id.trim(),
    };
    address.contains('@').then(|| address.to_lowercase())
}

/// Subkeys bound for encryption and not revoked.
pub(crate) fn encryption_subkeys(key: &SignedPublicKey) -> Vec<&SignedPublicSubKey> {
    key.public_subkeys
        .iter()
        .filter(|subkey| {
            usable_for(&subkey.signatures, |sig| {
                let flags = sig.key_flags();
                flags.encrypt_comms() || flags.encrypt_storage()
            })
        })
        .collect()
}

/// The first unrevoked signing subkey, or else the primary key.
pub(crate) fn signing_key(key: &SignedSecretKey) -> &dyn SigningKey {
    key.secret_subkeys
        .iter()
        .find(|subkey| usable_for(&subkey.signatures, |sig| sig.key_flags().sign()))
        .map_or(&key.primary_key as &dyn SigningKey, |subkey| &subkey.key)
}

fn usable_for(binding: &[Signature], capable: impl Fn(&Signature) -> bool) -> bool {
    binding.iter().any(capable)
        && !binding
            .iter()
            .any(|sig| sig.typ() == Some(SignatureType::SubkeyRevocation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_of_named_user_id() {
        assert_eq!(
            email_of("Ann Example <Ann@Example.org>"),
            Some("ann@example.org".into())
        );
    }

    #[test]
    fn email_of_bare_address() {
        assert_eq!(email_of("ann@example.org"), Some("ann@example.org".into()));
    }

    #[test]
    fn user_id_without_address_has_no_email() {
        assert_eq!(email_of("Ann Example"), None);
    }
}
