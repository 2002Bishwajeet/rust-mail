use mail_mime::{Draft, build_body, build_encrypted, build_signed};
use pgp::composed::{ArmorOptions, DetachedSignature, MessageBuilder, SignedPublicKey};
use pgp::crypto::hash::HashAlgorithm;
use pgp::crypto::sym::SymmetricKeyAlgorithm;
use pgp::types::{KeyDetails, Password};

use crate::keys::{emails, encryption_subkeys, secret_keys, signing_key};
use crate::{Error, PublicKey, Result, SecretKeyStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protection {
    Sign,
    Encrypt,
    SignAndEncrypt,
}

/// Serialises `draft` as RFC 3156 PGP/MIME. Signing uses the secret key in `store` whose user
/// ID carries the sender's address. Encryption is to the sender and to every To and Cc recipient,
/// whose public keys must be in `keyring` unless the recipient is the sender. Combined signing
/// and encryption signs inside the OpenPGP message (§6.2).
pub fn protect(
    draft: &Draft,
    protection: Protection,
    keyring: &[PublicKey],
    store: &impl SecretKeyStore,
) -> Result<Vec<u8>> {
    let sender = draft.from.email.to_lowercase();
    let secret = secret_keys(store)?
        .into_iter()
        .find(|key| emails(&key.details).contains(&sender))
        .ok_or_else(|| Error::NoSecretKey(draft.from.email.clone()))?;
    let entity = build_body(draft);
    let mut rng = rand::thread_rng();
    let signer = signing_key(&secret);
    if protection == Protection::Sign {
        let signature = DetachedSignature::sign_binary_data(
            &mut rng,
            &Box::new(signer),
            &Password::empty(),
            HashAlgorithm::Sha256,
            entity.as_slice(),
        )?;
        let armored = signature.to_armored_string(ArmorOptions::default())?;
        return Ok(build_signed(draft, &entity, &armored));
    }

    let own_emails = emails(&secret.details);
    let mut recipients = vec![secret.to_public_key()];
    for address in draft.to.iter().chain(&draft.cc) {
        if own_emails.contains(&address.email.to_lowercase()) {
            continue;
        }
        let PublicKey(key) = keyring
            .iter()
            .find(|key| key.has_email(&address.email))
            .ok_or_else(|| Error::NoPublicKey(address.email.clone()))?;
        if !recipients
            .iter()
            .any(|known| known.fingerprint() == key.fingerprint())
        {
            recipients.push(key.clone());
        }
    }
    let mut builder =
        MessageBuilder::from_bytes("", entity).seipd_v1(&mut rng, SymmetricKeyAlgorithm::AES256);
    for key in &recipients {
        let subkeys = encryption_subkeys(key);
        if subkeys.is_empty() {
            return Err(Error::NoEncryptionSubkey(fingerprint(key)));
        }
        for subkey in subkeys {
            builder.encrypt_to_key(&mut rng, subkey)?;
        }
    }
    if protection == Protection::SignAndEncrypt {
        builder.sign(signer, Password::empty(), HashAlgorithm::Sha256);
    }
    let armored = builder.to_armored_string(&mut rng, ArmorOptions::default())?;
    Ok(build_encrypted(draft, &armored))
}

fn fingerprint(key: &SignedPublicKey) -> String {
    crate::Fingerprint::from(key.fingerprint()).0
}
