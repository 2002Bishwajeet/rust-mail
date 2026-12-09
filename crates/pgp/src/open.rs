use mail_mime::{ParsedMessage, Pgp, PgpPayload, parse, pgp_payload};
use pgp::composed::{CleartextSignedMessage, Deserializable, DetachedSignature, Message};
use pgp::packet::Signature;
use pgp::types::{KeyDetails, Password};

use crate::keys::secret_keys;
use crate::{Error, Fingerprint, PublicKey, Result, SecretKeyStore};

/// A received message with its OpenPGP protection removed and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// The decrypted content under the original envelope.
    pub message: ParsedMessage,
    pub encrypted: bool,
    /// `None` when the message is not signed.
    pub signature: Option<SignatureCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureCheck {
    pub status: SignatureStatus,
    /// The signer's primary key when known; for an unknown key, the issuer fingerprint the
    /// signature names (which may be a subkey's), if any.
    pub signer: Option<Fingerprint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureStatus {
    Valid,
    Invalid,
    /// None of the given public keys made the signature.
    UnknownKey,
}

const MESSAGE_BEGIN: &str = "-----BEGIN PGP MESSAGE-----";
const MESSAGE_END: &str = "-----END PGP MESSAGE-----";
const SIGNED_BEGIN: &str = "-----BEGIN PGP SIGNED MESSAGE-----";
const SIGNED_END: &str = "-----END PGP SIGNATURE-----";

/// Decrypts and verifies a raw message protected with PGP/MIME or inline PGP, using the secret
/// keys in `store` and the senders' public keys in `keyring`. Unprotected messages come back
/// parsed, neither encrypted nor signed.
pub fn open(raw: &[u8], keyring: &[PublicKey], store: &impl SecretKeyStore) -> Result<Opened> {
    let outer = parse(raw);
    let text = outer.text.as_deref().unwrap_or_default();
    let mut opened = match outer.pgp {
        Some(Pgp::MimeEncrypted | Pgp::MimeSigned) => open_mime(raw, keyring, store)?,
        Some(Pgp::InlineEncrypted) => {
            let block = armored_block(text, MESSAGE_BEGIN, MESSAGE_END)?;
            let (plain, signature) = decrypt(block.as_bytes(), keyring, store)?;
            inline(
                &outer,
                String::from_utf8_lossy(&plain).into_owned(),
                true,
                signature,
            )
        }
        Some(Pgp::InlineSigned) => {
            let block = armored_block(text, SIGNED_BEGIN, SIGNED_END)?;
            let (cleartext, _) = CleartextSignedMessage::from_string(block)?;
            let signed = cleartext.signed_text();
            let signature = cleartext
                .signatures()
                .first()
                .map(|sig| verify(sig, signed.as_bytes(), keyring));
            inline(&outer, signed, false, signature)
        }
        None => Opened {
            message: outer.clone(),
            encrypted: false,
            signature: None,
        },
    };
    opened.message.envelope = outer.envelope;
    opened.message.reply_to = outer.reply_to;
    Ok(opened)
}

/// RFC 3156: a `multipart/encrypted` entity decrypts to another entity, which may itself be
/// `multipart/signed` (§6.1) or carry its signature inside the OpenPGP message (§6.2).
fn open_mime(raw: &[u8], keyring: &[PublicKey], store: &impl SecretKeyStore) -> Result<Opened> {
    match pgp_payload(raw) {
        Some(PgpPayload::Encrypted(data)) => {
            let (entity, signature) = decrypt(&data, keyring, store)?;
            let mut inner = open_mime(&entity, keyring, store)?;
            inner.encrypted = true;
            inner.signature = inner.signature.or(signature);
            Ok(inner)
        }
        Some(PgpPayload::Signed { content, signature }) => {
            let (detached, _) = DetachedSignature::from_reader_single(signature.as_slice())?;
            Ok(Opened {
                message: parse(&content),
                encrypted: false,
                signature: Some(verify(&detached.signature, &content, keyring)),
            })
        }
        None => Ok(Opened {
            message: parse(raw),
            encrypted: false,
            signature: None,
        }),
    }
}

/// The message showing only `text` from the armored block: what surrounds the block is neither
/// signed nor encrypted, so it must not appear under the block's indicators.
fn inline(outer: &ParsedMessage, text: String, encrypted: bool, signature: Option<SignatureCheck>) -> Opened {
    Opened {
        message: ParsedMessage {
            text: Some(text),
            html: None,
            ..outer.clone()
        },
        encrypted,
        signature,
    }
}

fn armored_block<'t>(text: &'t str, begin: &str, end: &str) -> Result<&'t str> {
    let start = text.find(begin);
    let block = start.and_then(|start| Some(&text[start..start + text[start..].find(end)? + end.len()]));
    block.ok_or_else(|| Error::Pgp(format!("no complete {begin} block")))
}

/// The plaintext of an OpenPGP message, armored or binary, and the check of the signature
/// inside it, if any.
fn decrypt(
    data: &[u8],
    keyring: &[PublicKey],
    store: &impl SecretKeyStore,
) -> Result<(Vec<u8>, Option<SignatureCheck>)> {
    let secret_keys = secret_keys(store)?;
    let (message, _) = Message::from_reader(data)?;
    let no_password = Password::empty();
    let mut message = message
        .decrypt_with_keys(
            vec![&no_password; secret_keys.len()],
            secret_keys.iter().collect(),
        )
        .map_err(|error| match error {
            pgp::errors::Error::MissingKey => Error::NoDecryptionKey,
            other => other.into(),
        })?;
    if message.is_compressed() {
        message = message.decompress()?;
    }
    let plain = message.as_data_vec()?;
    let signature = match &message {
        Message::Signed { reader, .. } => reader.signature(0)?.map(|sig| verify(sig, &plain, keyring)),
        _ => None,
    };
    Ok((plain, signature))
}

/// Checks `signature` over `data` against the key in `keyring` that its issuer names.
fn verify(signature: &Signature, data: &[u8], keyring: &[PublicKey]) -> SignatureCheck {
    let names = |key: &dyn KeyDetails| {
        signature.issuer_fingerprint().contains(&&key.fingerprint())
            || signature.issuer_key_id().contains(&&key.legacy_key_id())
    };
    for PublicKey(key) in keyring {
        let valid = if names(&key.primary_key) {
            Some(signature.verify(&key.primary_key, data).is_ok())
        } else {
            key.public_subkeys
                .iter()
                .find(|subkey| names(&subkey.key))
                .map(|subkey| signature.verify(&subkey.key, data).is_ok())
        };
        if let Some(valid) = valid {
            return SignatureCheck {
                status: if valid {
                    SignatureStatus::Valid
                } else {
                    SignatureStatus::Invalid
                },
                signer: Some(key.fingerprint().into()),
            };
        }
    }
    SignatureCheck {
        status: SignatureStatus::UnknownKey,
        signer: signature
            .issuer_fingerprint()
            .first()
            .map(|fingerprint| (*fingerprint).clone().into()),
    }
}
