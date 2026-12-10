//! Test support for the local IMAP/POP3/SMTP fixture in `scripts/fixture/` (ADR-0007).
//!
//! Tests that talk to the server live in test binaries named `fixture_*`, which nextest runs
//! one at a time in the `fixture` group (`.config/nextest.toml`), because [`reset`] wipes the
//! server for everyone. [`start`] also takes a host-wide lock, held until the test process
//! exits, so concurrent test runs in other worktrees on the same machine wait their turn. The ports and accounts here match `scripts/fixture/lib.sh` and `seed.sh`.

mod client;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};

pub use client::{Connection, Imap, Reply, Untagged};

/// The fixture listens on localhost only.
pub const HOST: &str = "127.0.0.1";
/// IMAP with implicit TLS.
pub const IMAPS_PORT: u16 = 31993;
/// SMTP submission with implicit TLS.
pub const SMTPS_PORT: u16 = 31465;
/// POP3 with implicit TLS.
pub const POP3S_PORT: u16 = 31995;
/// POP3 in plain text until STLS.
pub const POP3_PORT: u16 = 31110;

/// A fixture login. The username is the email address.
#[derive(Debug, Clone, Copy)]
pub struct Account {
    pub email: &'static str,
    pub password: &'static str,
}

/// Holds the seed corpus after [`reset`].
pub const ALICE: Account = Account {
    email: "alice@rust-mail.test",
    password: "alice-fixture-pw",
};
/// Starts with empty mailboxes after [`reset`].
pub const BOB: Account = Account {
    email: "bob@rust-mail.test",
    password: "bob-fixture-pw",
};

fn scripts() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/fixture")
}

fn run(script: &str) {
    let path = scripts().join(script);
    let status = Command::new(&path)
        .status()
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(status.success(), "{} failed: {status}", path.display());
}

/// Starts the fixture server if it isn't running. Returns `false`, after printing why, when
/// podman isn't installed: the caller should return early so the test is skipped.
pub fn start() -> bool {
    if Command::new("podman").arg("--version").output().is_err() {
        eprintln!("SKIP: podman not found; fixture tests need it (see scripts/fixture/README.md)");
        return false;
    }
    hold_host_lock();
    run("up.sh");
    true
}

/// One fixture server serves every checkout on the machine, so a test in one worktree could
/// otherwise reset or stop it under a test in another. The lock is released when the process
/// exits, and nextest runs each test in its own process.
fn hold_host_lock() {
    static LOCK: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| {
        let path = std::env::temp_dir().join("rust-mail-fixture.lock");
        let file = std::fs::File::create(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        file.lock().unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        file
    });
}

/// Resets the server to the seed state: alice holds the corpus, bob is empty.
pub fn reset() {
    run("seed.sh");
}

/// Stops the server, keeping its data, as an outage would: connections drop and new ones are
/// refused until [`start`].
pub fn stop() {
    run("stop.sh");
}

/// Number of messages [`reset`] puts in alice's `mailbox` (`INBOX`, `Archive` or `Sent`).
pub fn seeded(mailbox: &str) -> usize {
    let dir = scripts().join("corpus").join(mailbox);
    std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .filter(|entry| {
            entry
                .as_ref()
                .is_ok_and(|e| e.path().extension().is_some_and(|x| x == "eml"))
        })
        .count()
}

#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecates its ring provider for lacking post-quantum key exchange, \
              which a localhost test server doesn't need; aws-lc-rs carries the OpenSSL licence"
)]
fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// TLS client config that accepts the fixture's self-signed certificate. Tests only.
pub fn tls_config() -> Arc<ClientConfig> {
    let provider = Arc::new(ring_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate(provider)))
        .with_no_client_auth();
    Arc::new(config)
}

/// Skips the certificate chain and name checks but still verifies handshake signatures.
#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use rustls::crypto::CryptoProvider;

    use super::{ring_provider, seeded, tls_config};

    #[test]
    fn corpus_holds_fifty_messages_across_three_mailboxes() {
        let counts = [seeded("INBOX"), seeded("Archive"), seeded("Sent")];
        assert_eq!(counts, [30, 12, 8]);
    }

    #[test]
    fn tls_config_ignores_the_process_default_provider() {
        let unusable = CryptoProvider {
            cipher_suites: Vec::new(),
            ..ring_provider()
        };
        unusable.install_default().expect("no provider installed yet");
        assert!(!tls_config().crypto_provider().cipher_suites.is_empty());
    }
}
