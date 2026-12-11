//! Where a profile keeps its mail: the encrypted database and its key, the account passwords,
//! the certificates TLS trusts, and where accounts submit mail.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use engine::{Account, TlsMode};
use keyring_core::CredentialStore;
use mail_smtp::{Smtp, SmtpServer};
use mail_store::{Key, KeySource as _, KeyringKey, Store};
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};

/// Overrides the directory the profile lives in.
pub const HOME_VARIABLE: &str = "RUST_MAIL_HOME";
const DATABASE: &str = "mail.db";
const PROFILE: &str = "default";
const PASSWORD_SERVICE: &str = "rust-mail";
const SUBMISSIONS_PORT: u16 = 465;

pub struct Profile {
    pub database: PathBuf,
    pub key: Key,
    pub passwords: Passwords,
    pub tls: Arc<ClientConfig>,
    /// Where an account submits mail.
    pub smtp_server: fn(&Account) -> SmtpServer,
    /// Logs in to an SMTP server with an account's password.
    pub smtp: fn(&SmtpServer, &str) -> engine::Result<Smtp>,
}

impl Profile {
    /// The user's profile: the database in the platform's data directory (or `$RUST_MAIL_HOME`),
    /// its key and the account passwords in the OS keyring, and TLS that trusts the web's root
    /// certificates.
    pub fn user() -> Result<Profile, String> {
        let directory = match std::env::var_os(HOME_VARIABLE) {
            Some(directory) => PathBuf::from(directory),
            None => dirs::data_dir()
                .ok_or("There is no data directory to keep mail in.")?
                .join("rust-mail"),
        };
        std::fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
        let database = directory.join(DATABASE);
        let keys = KeyringKey::new(PROFILE);
        Store::open_with(&database, &keys).map_err(|error| error.to_string())?;
        let key = keys.key().map_err(|error| error.to_string())?;
        keyring::Entry::store_status()
            .as_ref()
            .map_err(|error| format!("The system keyring is unavailable: {error}"))?;
        let passwords = keyring_core::get_default_store().ok_or("The system keyring is unavailable.")?;
        Ok(Profile {
            database,
            key,
            passwords: Passwords(passwords),
            tls: web_tls(),
            smtp_server: submission_server,
            smtp: Smtp::new,
        })
    }

    /// A profile in `directory` for tests and scripted runs: a fixed database key, and passwords
    /// kept in memory only.
    pub fn scratch(directory: &Path) -> Profile {
        let passwords: Arc<CredentialStore> =
            keyring_core::mock::Store::new().expect("the in-memory keyring always opens");
        Profile {
            database: directory.join(DATABASE),
            key: Key::from_bytes([0x5a; 32]),
            passwords: Passwords(passwords),
            tls: web_tls(),
            smtp_server: submission_server,
            smtp: Smtp::new,
        }
    }
}

/// Accounts keep only their IMAP server, so mail goes to the SMTP server named like it, as
/// providers name them: `imap.example.org` submits to `smtp.example.org`, over implicit TLS on
/// port 465 (RFC 8314), with the same login.
pub fn submission_server(account: &Account) -> SmtpServer {
    let host = match account.host.strip_prefix("imap.") {
        Some(domain) => format!("smtp.{domain}"),
        None => account.host.clone(),
    };
    SmtpServer {
        host,
        port: SUBMISSIONS_PORT,
        tls: TlsMode::Implicit,
        username: account.username.clone(),
    }
}

/// Account passwords in a keyring, by login: every profile shares the OS keyring, and account
/// ids are only unique within one profile.
#[derive(Clone)]
pub struct Passwords(Arc<CredentialStore>);

impl Passwords {
    pub fn get(&self, host: &str, username: &str) -> Option<String> {
        self.entry(host, username).ok()?.get_password().ok()
    }

    pub fn set(&self, host: &str, username: &str, password: &str) -> Result<(), String> {
        self.entry(host, username)
            .and_then(|entry| entry.set_password(password))
            .map_err(|error| format!("The keyring didn't save the password: {error}"))
    }

    fn entry(&self, host: &str, username: &str) -> keyring_core::Result<keyring_core::Entry> {
        let login = format!("{username}@{}", host.to_lowercase());
        keyring_core::Entry::new_in_store(&self.0, PASSWORD_SERVICE, &login)
    }
}

#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecates its ring provider for lacking post-quantum key exchange; \
              aws-lc-rs, the alternative, carries the OpenSSL licence"
)]
fn ring() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn web_tls() -> Arc<ClientConfig> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = ClientConfig::builder_with_provider(Arc::new(ring()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_is_submitted_to_the_smtp_server_named_like_the_imap_one() {
        let account = |host: &str| Account {
            id: engine::AccountId(1),
            host: host.into(),
            port: 993,
            tls: TlsMode::Implicit,
            username: "ada".into(),
            identities: engine::Identities::new(engine::Identity {
                name: None,
                email: "ada@example.org".into(),
                reply_to: None,
                signature: String::new(),
            }),
        };
        let servers = ["imap.example.org", "mail.example.org"].map(|host| submission_server(&account(host)));
        assert_eq!(
            servers.map(|server| (server.host, server.port, server.username)),
            [
                ("smtp.example.org".to_owned(), 465, "ada".to_owned()),
                ("mail.example.org".to_owned(), 465, "ada".to_owned())
            ]
        );
    }

    #[test]
    fn passwords_are_kept_per_login_whatever_the_account_id() {
        let directory = tempfile::tempdir().unwrap();
        let passwords = Profile::scratch(directory.path()).passwords;
        passwords.set("imap.example.org", "ada", "one").unwrap();
        passwords.set("imap.example.org", "grace", "two").unwrap();
        assert_eq!(
            (
                passwords.get("IMAP.example.org", "ada"),
                passwords.get("imap.example.org", "grace"),
                passwords.get("imap.example.com", "ada")
            ),
            (Some("one".to_owned()), Some("two".to_owned()), None)
        );
    }
}
