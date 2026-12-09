//! Keys we generate, and messages we protect and then open.

mod common;

use std::io::{self, Read};
use std::slice;

use common::{MemoryStore, address, draft};
use engine::Address;
use mail_mime::{Draft, NewAttachment, Pgp, build_encrypted, build_message, parse};
use mail_pgp::{
    Error, MAX_PLAINTEXT, Protection, PublicKey, SignatureCheck, SignatureStatus, generate_key, open, protect,
};
use pgp::composed::{ArmorOptions, MessageBuilder};
use pgp::types::CompressionAlgorithm;

struct Person {
    address: Address,
    key: PublicKey,
    store: MemoryStore,
}

fn person(name: &str) -> Person {
    let address = address(name, &format!("{}@example.org", name.to_lowercase()));
    let mut store = MemoryStore::default();
    let key = generate_key(&address, &mut store).unwrap();
    Person { address, key, store }
}

fn to(from: &Person, to: &Person) -> Draft {
    draft(from.address.clone(), to.address.clone())
}

/// Ann's message to Bob, protected with `protection`.
fn ann_to_bob(protection: Protection) -> (Person, Person, Vec<u8>) {
    let (ann, bob) = (person("Ann"), person("Bob"));
    let raw = protect(&to(&ann, &bob), protection, slice::from_ref(&bob.key), &ann.store).unwrap();
    (ann, bob, raw)
}

fn signed_by(person: &Person) -> Option<SignatureCheck> {
    Some(SignatureCheck {
        status: SignatureStatus::Valid,
        signer: Some(person.key.fingerprint()),
    })
}

#[test]
fn generated_key_is_saved_only_to_the_store() {
    let ann = person("Ann");
    assert_eq!(
        (ann.store.0.len(), &ann.store.0[0].0),
        (1, &ann.key.fingerprint())
    );
}

#[test]
fn generated_key_carries_the_owner_address() {
    assert_eq!(person("Ann").key.emails(), vec!["ann@example.org".to_owned()]);
}

#[test]
fn exported_public_key_imports_again() {
    let key = person("Ann").key;
    let again = PublicKey::from_armored(&key.to_armored().unwrap()).unwrap();
    assert_eq!(again, key);
}

#[test]
fn exported_public_key_has_no_secret() {
    let armored = person("Ann").key.to_armored().unwrap();
    assert!(armored.starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----"));
}

#[test]
fn signed_message_verifies() {
    let (ann, bob, raw) = ann_to_bob(Protection::Sign);
    let opened = open(&raw, slice::from_ref(&ann.key), &bob.store).unwrap();
    assert_eq!(
        (opened.encrypted, opened.signature, opened.message.text.as_deref()),
        (false, signed_by(&ann), Some("Meet at noon.\r\n"))
    );
}

#[test]
fn encrypted_message_opens_for_recipient() {
    let (ann, bob, raw) = ann_to_bob(Protection::Encrypt);
    let opened = open(&raw, slice::from_ref(&ann.key), &bob.store).unwrap();
    assert_eq!(
        (opened.encrypted, opened.signature, opened.message.text.as_deref()),
        (true, None, Some("Meet at noon.\r\n"))
    );
}

#[test]
fn encrypted_message_hides_the_text() {
    let (_, _, raw) = ann_to_bob(Protection::Encrypt);
    assert!(!String::from_utf8_lossy(&raw).contains("Meet at noon"));
}

#[test]
fn encrypted_message_opens_for_sender() {
    let (ann, _, raw) = ann_to_bob(Protection::Encrypt);
    assert!(open(&raw, &[], &ann.store).is_ok());
}

#[test]
fn encrypted_message_reaches_every_recipient() {
    let (ann, bob, cy) = (person("Ann"), person("Bob"), person("Cy"));
    let mut message = to(&ann, &bob);
    message.cc = vec![cy.address.clone()];
    let keyring = [bob.key.clone(), cy.key.clone()];
    let raw = protect(&message, Protection::Encrypt, &keyring, &ann.store).unwrap();
    assert!(open(&raw, &[], &cy.store).is_ok());
}

#[test]
fn copy_to_yourself_needs_no_public_key_of_your_own() {
    let (ann, bob) = (person("Ann"), person("Bob"));
    let mut message = to(&ann, &bob);
    message.cc = vec![address("Ann", "Ann@Example.org")];
    let raw = protect(
        &message,
        Protection::Encrypt,
        slice::from_ref(&bob.key),
        &ann.store,
    )
    .unwrap();
    assert!(open(&raw, &[], &ann.store).is_ok());
}

#[test]
fn signed_and_encrypted_message_verifies_after_decryption() {
    let (ann, bob, raw) = ann_to_bob(Protection::SignAndEncrypt);
    let opened = open(&raw, slice::from_ref(&ann.key), &bob.store).unwrap();
    assert_eq!((opened.encrypted, opened.signature), (true, signed_by(&ann)));
}

#[test]
fn signature_by_a_key_not_in_the_keyring_is_unknown() {
    let (ann, bob, raw) = ann_to_bob(Protection::SignAndEncrypt);
    let opened = open(&raw, &[], &bob.store).unwrap();
    assert_eq!(
        opened.signature,
        Some(SignatureCheck {
            status: SignatureStatus::UnknownKey,
            signer: Some(ann.key.fingerprint()),
        })
    );
}

#[test]
fn attachments_survive_encryption() {
    let (ann, bob) = (person("Ann"), person("Bob"));
    let mut message = to(&ann, &bob);
    message.attachments = vec![NewAttachment {
        name: "plan.txt".into(),
        content_type: "text/plain".into(),
        data: b"step one".to_vec(),
    }];
    let raw = protect(
        &message,
        Protection::SignAndEncrypt,
        slice::from_ref(&bob.key),
        &ann.store,
    )
    .unwrap();
    let opened = open(&raw, &[], &bob.store).unwrap();
    assert_eq!(
        opened.message.attachments.first().and_then(|a| a.name.as_deref()),
        Some("plan.txt")
    );
}

#[test]
fn protected_message_keeps_its_headers() {
    let (ann, bob, raw) = ann_to_bob(Protection::Encrypt);
    let envelope = open(&raw, &[], &bob.store).unwrap().message.envelope;
    assert_eq!(
        (envelope.subject.as_deref(), envelope.from),
        (Some("Plans"), vec![ann.address])
    );
}

#[test]
fn encrypting_without_a_recipient_key_fails() {
    let ann = person("Ann");
    let bob = address("Bob", "bob@example.org");
    assert_eq!(
        protect(
            &draft(ann.address.clone(), bob),
            Protection::Encrypt,
            &[],
            &ann.store
        ),
        Err(Error::NoPublicKey("bob@example.org".into()))
    );
}

#[test]
fn protecting_without_the_sender_secret_key_fails() {
    let ann = address("Ann", "ann@example.org");
    let bob = address("Bob", "bob@example.org");
    assert_eq!(
        protect(&draft(ann, bob), Protection::Sign, &[], &MemoryStore::default()),
        Err(Error::NoSecretKey("ann@example.org".into()))
    );
}

#[test]
fn unprotected_message_opens_as_is() {
    let message = draft(
        address("Ann", "ann@example.org"),
        address("Bob", "bob@example.org"),
    );
    let raw = build_message(&message);
    let opened = open(&raw, &[], &MemoryStore::default()).unwrap();
    assert_eq!(
        (opened.encrypted, opened.signature, opened.message),
        (false, None, parse(&raw))
    );
}

fn ann_to_bob_draft() -> Draft {
    draft(
        address("Ann", "ann@example.org"),
        address("Bob", "bob@example.org"),
    )
}

/// An OpenPGP message that is neither encrypted nor signed: anyone can send one.
fn armored(data: impl Read, compression: Option<CompressionAlgorithm>) -> String {
    let mut builder = MessageBuilder::from_reader("", data);
    if let Some(algorithm) = compression {
        builder.compression(algorithm);
    }
    builder
        .to_armored_string(rand::thread_rng(), ArmorOptions::default())
        .unwrap()
}

fn compression_bomb() -> String {
    let zeros = io::repeat(0).take(MAX_PLAINTEXT as u64 + 1);
    armored(zeros, Some(CompressionAlgorithm::ZLIB))
}

#[test]
fn inline_message_expanding_past_the_limit_is_refused() {
    let mut message = ann_to_bob_draft();
    message.text = compression_bomb();
    let raw = build_message(&message);
    assert_eq!(open(&raw, &[], &MemoryStore::default()), Err(Error::TooLarge));
}

#[test]
fn mime_encrypted_expanding_past_the_limit_is_refused() {
    let raw = build_encrypted(&ann_to_bob_draft(), &compression_bomb());
    assert_eq!(open(&raw, &[], &MemoryStore::default()), Err(Error::TooLarge));
}

#[test]
fn mime_encrypted_inside_mime_encrypted_is_not_opened_again() {
    let message = ann_to_bob_draft();
    let innermost = build_encrypted(&message, &armored(&b"Hidden twice."[..], None));
    let raw = build_encrypted(&message, &armored(innermost.as_slice(), None));
    let opened = open(&raw, &[], &MemoryStore::default()).unwrap();
    assert_eq!(
        (opened.message.pgp, opened.message.text),
        (Some(Pgp::MimeEncrypted), parse(&innermost).text)
    );
}
