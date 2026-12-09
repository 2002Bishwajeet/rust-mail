use std::io::Read;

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

/// A signature block that does not parse, which anyone can send, so it never fails the message.
const UNREADABLE_SIGNATURE: SignatureCheck = SignatureCheck {
    status: SignatureStatus::Invalid,
    signer: None,
};

/// The largest decrypted or decompressed message [`open`] reads; a few KB of compressed data can
/// expand far past it.
pub const MAX_PLAINTEXT: usize = 32 * 1024 * 1024;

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
            let read = read_message(block.as_bytes(), keyring, store)?;
            inline(
                &outer,
                String::from_utf8_lossy(&read.plain).into_owned(),
                read.encrypted,
                read.signature,
            )
        }
        Some(Pgp::InlineSigned) => {
            let (shown, check) = match clearsigned(text) {
                Ok(cleartext) => {
                    let signed = cleartext.signed_text();
                    let check = cleartext
                        .signatures()
                        .first()
                        .map_or(UNREADABLE_SIGNATURE, |sig| {
                            verify(sig, signed.as_bytes(), keyring)
                        });
                    (signed, check)
                }
                Err(_) => (text.to_owned(), UNREADABLE_SIGNATURE),
            };
            inline(&outer, shown, false, Some(check))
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
/// `multipart/signed` (§6.1) or carry its signature inside the OpenPGP message (§6.2). A
/// decrypted entity that is `multipart/encrypted` again is shown as it is, not opened.
fn open_mime(raw: &[u8], keyring: &[PublicKey], store: &impl SecretKeyStore) -> Result<Opened> {
    match pgp_payload(raw) {
        Some(PgpPayload::Encrypted(data)) => {
            let read = read_message(&data, keyring, store)?;
            let mut inner = verify_mime(pgp_payload(&read.plain), &read.plain, keyring);
            inner.encrypted |= read.encrypted;
            inner.signature = inner.signature.or(read.signature);
            Ok(inner)
        }
        payload => Ok(verify_mime(payload, raw, keyring)),
    }
}

fn verify_mime(payload: Option<PgpPayload>, raw: &[u8], keyring: &[PublicKey]) -> Opened {
    match payload {
        Some(PgpPayload::Signed { content, signature }) => {
            let check = match DetachedSignature::from_reader_single(signature.as_slice()) {
                Ok((detached, _)) => verify(&detached.signature, &content, keyring),
                Err(_) => UNREADABLE_SIGNATURE,
            };
            Opened {
                message: parse(&content),
                encrypted: false,
                signature: Some(check),
            }
        }
        _ => Opened {
            message: parse(raw),
            encrypted: false,
            signature: None,
        },
    }
}

/// The message showing only `text` from the armored block: what surrounds the block, other
/// body parts and attachments included, is neither signed nor encrypted, so it must not appear
/// under the block's indicators.
fn inline(outer: &ParsedMessage, text: String, encrypted: bool, signature: Option<SignatureCheck>) -> Opened {
    Opened {
        message: ParsedMessage {
            text: Some(text),
            pgp: outer.pgp,
            ..ParsedMessage::default()
        },
        encrypted,
        signature,
    }
}

fn clearsigned(text: &str) -> Result<CleartextSignedMessage> {
    let block = armored_block(text, SIGNED_BEGIN, SIGNED_END)?;
    Ok(CleartextSignedMessage::from_string(block)?.0)
}

fn armored_block<'t>(text: &'t str, begin: &str, end: &str) -> Result<&'t str> {
    let start = text.find(begin);
    let block = start.and_then(|start| Some(&text[start..start + text[start..].find(end)? + end.len()]));
    block.ok_or_else(|| Error::Pgp(format!("no complete {begin} block")))
}

struct ReadMessage {
    plain: Vec<u8>,
    encrypted: bool,
    signature: Option<SignatureCheck>,
}

/// The plaintext of an OpenPGP message, armored or binary and encrypted or only signed, and the
/// check of the signature inside it, if any.
fn read_message(data: &[u8], keyring: &[PublicKey], store: &impl SecretKeyStore) -> Result<ReadMessage> {
    let (mut message, _) = Message::from_reader(data)?;
    let encrypted = message.is_encrypted();
    let keys;
    let no_password = Password::empty();
    if encrypted {
        keys = secret_keys(store)?;
        message = message
            .decrypt_with_keys(vec![&no_password; keys.len()], keys.iter().collect())
            .map_err(|error| match error {
                pgp::errors::Error::MissingKey => Error::NoDecryptionKey,
                other => other.into(),
            })?;
    }
    if message.is_compressed() {
        message = message.decompress()?;
    }
    let mut plain = Vec::new();
    message
        .by_ref()
        .take(MAX_PLAINTEXT as u64 + 1)
        .read_to_end(&mut plain)?;
    if plain.len() > MAX_PLAINTEXT {
        return Err(Error::TooLarge);
    }
    let signature = match &message {
        Message::Signed { reader, .. } => reader.signature(0)?.map(|sig| verify(sig, &plain, keyring)),
        _ => None,
    };
    Ok(ReadMessage {
        plain,
        encrypted,
        signature,
    })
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
