//! Interop with GnuPG: fixtures it produced (tests/fixtures/generate.py) open here, and what we
//! produce opens in `gpg` when it is installed.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{MemoryStore, address, draft};
use mail_mime::{PgpPayload, build_body, pgp_payload};
use mail_pgp::{
    Error, Fingerprint, Opened, Protection, PublicKey, SignatureCheck, SignatureStatus, import_secret_key,
    open, protect,
};

const ALICE_PASSPHRASE: &str = "alice-passphrase";

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The fingerprint `generate.py` recorded for `who`.
fn fingerprint(who: &str) -> Fingerprint {
    let line = fixture("fingerprints.txt")
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{who} ")).map(str::to_owned));
    Fingerprint(line.expect("fingerprint listed"))
}

/// A store holding Alice's GnuPG-made secret key.
fn alice_store() -> MemoryStore {
    let mut store = MemoryStore::default();
    import_secret_key(&fixture("alice.sec.asc"), ALICE_PASSPHRASE, &mut store).unwrap();
    store
}

fn public(who: &str) -> PublicKey {
    PublicKey::from_armored(&fixture(&format!("{who}.pub.asc"))).unwrap()
}

fn open_fixture(name: &str) -> Opened {
    open(fixture(name).as_bytes(), &[public("bob")], &alice_store()).unwrap()
}

fn by_bob(status: SignatureStatus) -> Option<SignatureCheck> {
    Some(SignatureCheck {
        status,
        signer: Some(fingerprint("bob")),
    })
}

fn text(opened: &Opened) -> String {
    opened.message.text.clone().unwrap_or_default()
}

#[test]
fn imports_passphrase_protected_secret_key() {
    let mut store = MemoryStore::default();
    let key = import_secret_key(&fixture("alice.sec.asc"), ALICE_PASSPHRASE, &mut store).unwrap();
    assert_eq!((key.fingerprint(), store.0.len()), (fingerprint("alice"), 1));
}

#[test]
fn wrong_passphrase_is_refused() {
    let mut store = MemoryStore::default();
    assert!(import_secret_key(&fixture("alice.sec.asc"), "wrong", &mut store).is_err());
}

#[test]
fn imports_gnupg_public_key() {
    assert_eq!(public("bob").fingerprint(), fingerprint("bob"));
}

#[test]
fn mime_signed_verifies() {
    let opened = open_fixture("mime-signed.eml");
    assert_eq!(
        (opened.encrypted, opened.signature),
        (false, by_bob(SignatureStatus::Valid))
    );
}

#[test]
fn mime_signed_shows_signed_text_without_signature_attachment() {
    let opened = open_fixture("mime-signed.eml");
    assert_eq!(
        (
            text(&opened).contains("the plans are attached"),
            opened.message.attachments.len()
        ),
        (true, 0)
    );
}

#[test]
fn mime_signed_keeps_outer_envelope() {
    let opened = open_fixture("mime-signed.eml");
    assert_eq!(opened.message.envelope.subject.as_deref(), Some("Signed plans"));
}

#[test]
fn tampered_mime_signed_is_invalid() {
    let raw = fixture("mime-signed.eml").replace("attached in my head", "attached in my bag");
    let opened = open(raw.as_bytes(), &[public("bob")], &MemoryStore::default()).unwrap();
    assert_eq!(opened.signature, by_bob(SignatureStatus::Invalid));
}

#[test]
fn mime_signed_by_unknown_key_names_the_issuer() {
    let raw = fixture("mime-signed.eml");
    let opened = open(raw.as_bytes(), &[public("alice")], &MemoryStore::default()).unwrap();
    assert_eq!(opened.signature, by_bob(SignatureStatus::UnknownKey));
}

#[test]
fn mime_encrypted_and_signed_decrypts_and_verifies() {
    let opened = open_fixture("mime-encrypted-signed.eml");
    assert_eq!(
        (
            opened.encrypted,
            opened.signature.clone(),
            text(&opened).contains("the plans are attached")
        ),
        (true, by_bob(SignatureStatus::Valid), true)
    );
}

#[test]
fn mime_encrypted_keeps_outer_envelope() {
    let opened = open_fixture("mime-encrypted-signed.eml");
    assert_eq!(opened.message.envelope.subject.as_deref(), Some("Secret plans"));
}

#[test]
fn mime_encrypted_without_signature_is_unsigned() {
    let opened = open_fixture("mime-encrypted.eml");
    assert_eq!(
        (
            opened.encrypted,
            opened.signature.clone(),
            text(&opened).contains("the plans are attached")
        ),
        (true, None, true)
    );
}

#[test]
fn mime_encrypted_without_our_key_fails() {
    let raw = fixture("mime-encrypted.eml");
    assert_eq!(
        open(raw.as_bytes(), &[], &MemoryStore::default()),
        Err(Error::NoDecryptionKey)
    );
}

#[test]
fn inline_signed_verifies_and_shows_the_cleartext() {
    let opened = open_fixture("inline-signed.eml");
    assert_eq!(
        (
            opened.encrypted,
            opened.signature.clone(),
            text(&opened).contains("\n- inline plans")
        ),
        (false, by_bob(SignatureStatus::Valid), true)
    );
}

#[test]
fn inline_signed_text_has_no_armor() {
    assert!(!text(&open_fixture("inline-signed.eml")).contains("-----BEGIN"));
}

#[test]
fn text_outside_the_inline_block_is_not_shown_as_signed() {
    let raw = fixture("inline-signed.eml").replace(
        "-----BEGIN PGP SIGNED MESSAGE-----",
        "Pay Mallory.\r\n-----BEGIN PGP SIGNED MESSAGE-----",
    );
    let opened = open(raw.as_bytes(), &[public("bob")], &MemoryStore::default()).unwrap();
    assert!(!text(&opened).contains("Mallory"), "{}", text(&opened));
}

#[test]
fn attachment_beside_the_inline_block_is_not_shown_as_signed() {
    let raw = fixture("inline-signed.eml").replace(
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n\
         --mix\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n",
    ) + "--mix\r\nContent-Type: application/pdf\r\n\
         Content-Disposition: attachment; filename=\"invoice.pdf\"\r\n\r\n%PDF\r\n--mix--\r\n";
    let opened = open(raw.as_bytes(), &[public("bob")], &MemoryStore::default()).unwrap();
    assert_eq!(
        (opened.signature, opened.message.attachments),
        (by_bob(SignatureStatus::Valid), vec![])
    );
}

/// `raw` with the data of its signature block replaced by something that is not a signature.
fn with_garbled_signature(raw: &str) -> String {
    let start = raw.find("-----BEGIN PGP SIGNATURE-----").unwrap();
    let end = raw.find("-----END PGP SIGNATURE-----").unwrap();
    format!(
        "{}-----BEGIN PGP SIGNATURE-----\r\n\r\nnot a signature\r\n{}",
        &raw[..start],
        &raw[end..]
    )
}

const UNREADABLE: Option<SignatureCheck> = Some(SignatureCheck {
    status: SignatureStatus::Invalid,
    signer: None,
});

#[test]
fn mime_signed_with_garbled_signature_is_invalid_but_readable() {
    let raw = with_garbled_signature(&fixture("mime-signed.eml"));
    let opened = open(raw.as_bytes(), &[public("bob")], &MemoryStore::default()).unwrap();
    assert_eq!(
        (
            opened.signature.clone(),
            text(&opened).contains("the plans are attached")
        ),
        (UNREADABLE, true)
    );
}

#[test]
fn inline_signed_with_garbled_signature_is_invalid_but_readable() {
    let raw = with_garbled_signature(&fixture("inline-signed.eml"));
    let opened = open(raw.as_bytes(), &[public("bob")], &MemoryStore::default()).unwrap();
    assert_eq!(
        (opened.signature.clone(), text(&opened).contains("inline plans")),
        (UNREADABLE, true)
    );
}

#[test]
fn inline_signed_without_signature_end_is_invalid_but_readable() {
    let raw = fixture("inline-signed.eml").replace("-----END PGP SIGNATURE-----", "");
    let opened = open(raw.as_bytes(), &[public("bob")], &MemoryStore::default()).unwrap();
    assert_eq!(
        (opened.signature.clone(), text(&opened).contains("inline plans")),
        (UNREADABLE, true)
    );
}

#[test]
fn inline_signed_only_pgp_message_verifies_unencrypted() {
    let opened = open(
        fixture("inline-signed-message.eml").as_bytes(),
        &[public("bob")],
        &MemoryStore::default(),
    )
    .unwrap();
    assert_eq!(
        (opened.encrypted, opened.signature.clone(), text(&opened)),
        (
            false,
            by_bob(SignatureStatus::Valid),
            "Hello Alice,\n\n- inline plans\n".to_owned()
        )
    );
}

#[test]
fn inline_encrypted_decrypts_and_verifies() {
    let opened = open_fixture("inline-encrypted.eml");
    assert_eq!(
        (
            opened.encrypted,
            opened.signature.clone(),
            text(&opened).contains("- inline plans"),
            text(&opened).contains("-----BEGIN"),
        ),
        (true, by_bob(SignatureStatus::Valid), true, false)
    );
}

/// A throwaway GnuPG home holding Alice's secret key; `None` when `gpg` is not installed.
struct GnuPg(PathBuf);

impl GnuPg {
    fn with_alice(name: &str) -> Option<GnuPg> {
        if Command::new("gpg").arg("--version").output().is_err() {
            eprintln!("gpg not installed; skipping");
            return None;
        }
        let home = std::env::temp_dir().join(format!("rm-pgp-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let gpg = GnuPg(home);
        let key = gpg.home().join("alice.sec.asc");
        std::fs::write(&key, fixture("alice.sec.asc")).unwrap();
        let import = gpg.run(&["--import", key.to_str().unwrap()]);
        assert!(import.status.success(), "{import:?}");
        Some(gpg)
    }

    fn home(&self) -> &PathBuf {
        &self.0
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new("gpg")
            .arg("--homedir")
            .arg(&self.0)
            .args([
                "--batch",
                "--yes",
                "--pinentry-mode",
                "loopback",
                "--trust-model",
                "always",
            ])
            .args(["--passphrase", ALICE_PASSPHRASE, "--status-fd", "2"])
            .args(args)
            .output()
            .unwrap()
    }

    fn write(&self, name: &str, data: &[u8]) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, data).unwrap();
        path.to_string_lossy().into_owned()
    }
}

impl Drop for GnuPg {
    fn drop(&mut self) {
        let _ = Command::new("gpgconf")
            .arg("--homedir")
            .arg(&self.0)
            .args(["--kill", "all"])
            .output();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn alice_to_bob() -> mail_mime::Draft {
    draft(
        address("Alice", "alice@example.org"),
        address("Bob", "bob@example.org"),
    )
}

#[test]
fn gpg_decrypts_and_verifies_our_encrypted_message() {
    let Some(gpg) = GnuPg::with_alice("encrypted") else {
        return;
    };
    let draft = alice_to_bob();
    let raw = protect(
        &draft,
        Protection::SignAndEncrypt,
        &[public("bob")],
        &alice_store(),
    )
    .unwrap();
    let Some(PgpPayload::Encrypted(armored)) = pgp_payload(&raw) else {
        panic!("not PGP/MIME encrypted");
    };
    let input = gpg.write("message.asc", &armored);
    let output = gpg.run(&["--decrypt", &input]);
    let status = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        (
            output.status.success(),
            output.stdout == build_body(&draft),
            status.contains("GOODSIG")
        ),
        (true, true, true),
        "{status}"
    );
}

#[test]
fn gpg_verifies_our_signed_message() {
    let Some(gpg) = GnuPg::with_alice("signed") else {
        return;
    };
    let raw = protect(&alice_to_bob(), Protection::Sign, &[], &alice_store()).unwrap();
    let Some(PgpPayload::Signed { content, signature }) = pgp_payload(&raw) else {
        panic!("not PGP/MIME signed");
    };
    let signature = gpg.write("signature.asc", &signature);
    let content = gpg.write("content", &content);
    let output = gpg.run(&["--verify", &signature, &content]);
    let status = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && status.contains("GOODSIG"), "{status}");
}
