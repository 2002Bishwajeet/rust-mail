use std::collections::HashSet;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};

use engine::{Account, AccountId, TlsMode};
use mail_pgp::{Fingerprint, SecretKeyStore};
use mail_store::{KeySource, KeyringKey, Store};
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};

use crate::{Connect, MailServer, serve_stdio};

const PROFILE: &str = "default";
const DATA_DIR: &str = "rust-mail";
const STORE_FILE: &str = "mail.db";
const DECRYPT_SETTING: &str = "mcp_decrypt_accounts";

/// `rust-mail mcp`: serves MCP over stdio against the app's store, with its key from the OS
/// keyring, until stdin closes.
pub fn run_default() -> ExitCode {
    #[cfg(feature = "testing")]
    if std::env::var_os("RUST_MAIL_TEST_KEY").is_some() {
        return run(&mail_store::TestKey);
    }
    run(&KeyringKey::new(PROFILE))
}

fn run(keys: &dyn KeySource) -> ExitCode {
    match serve(keys) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rust-mail mcp: {error}");
            ExitCode::FAILURE
        }
    }
}

fn serve(keys: &dyn KeySource) -> Result<(), String> {
    let path = store_path().ok_or("cannot tell where the mail store is: set HOME or XDG_DATA_HOME")?;
    if !path.exists() {
        return Err(format!(
            "there is no mail store at {}. Start rust-mail and add an account first.",
            path.display()
        ));
    }
    let store = Store::open_with(&path, keys).map_err(|e| e.to_string())?;
    let accounts = decrypt_accounts(
        store
            .setting(DECRYPT_SETTING)
            .map_err(|e| e.to_string())?
            .as_deref(),
    );
    let secret_keys = if accounts.is_empty() {
        Vec::new()
    } else {
        store.secret_keys().map_err(|e| e.to_string())?
    };
    let mut server = MailServer::new(store, KeyringConnect::new(tls_config()));
    if !accounts.is_empty() {
        server = server.with_decryption(accounts, StoredKeys(secret_keys));
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(serve_stdio(server))
        .map_err(|e| e.to_string())
}

/// `$XDG_DATA_HOME/rust-mail/mail.db`, by default under `~/.local/share`.
fn store_path() -> Option<PathBuf> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".local/share")))?;
    Some(data_home.join(DATA_DIR).join(STORE_FILE))
}

/// The accounts whose encrypted mail agents may read: ids separated by commas. Off when the
/// setting is missing or empty.
fn decrypt_accounts(setting: Option<&str>) -> Vec<AccountId> {
    setting
        .unwrap_or_default()
        .split(',')
        .filter_map(|id| id.trim().parse().ok().map(AccountId))
        .collect()
}

/// The secret keys read from the store at start-up; reading them is all the server does.
struct StoredKeys(Vec<Vec<u8>>);

impl SecretKeyStore for StoredKeys {
    fn save_secret_key(&mut self, _: &Fingerprint, _: Vec<u8>) -> mail_pgp::Result<()> {
        Err(mail_pgp::Error::Store("the MCP server cannot save keys".into()))
    }

    fn secret_keys(&self) -> mail_pgp::Result<Vec<Vec<u8>>> {
        Ok(self.0.clone())
    }
}

/// Signs in with the account's password from the OS keyring. A refused sign-in is remembered
/// until the process exits, because retrying a refused password risks locking the account.
#[derive(Clone)]
struct KeyringConnect {
    tls: Arc<ClientConfig>,
    refused: Arc<Mutex<HashSet<AccountId>>>,
}

impl KeyringConnect {
    fn new(tls: Arc<ClientConfig>) -> Self {
        Self {
            tls,
            refused: Arc::default(),
        }
    }

    fn refused(&self) -> std::sync::MutexGuard<'_, HashSet<AccountId>> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Connect for KeyringConnect {
    type Session = imap::Session;

    async fn connect(&self, account: &Account) -> engine::Result<imap::Session> {
        if account.tls != TlsMode::Implicit {
            return Err(engine::Error::Network(
                "only IMAP over TLS (port 993) is supported".into(),
            ));
        }
        if self.refused().contains(&account.id) {
            return Err(engine::Error::Auth(
                "the sign-in was refused earlier; fix the password in the app and restart".into(),
            ));
        }
        let password =
            mail_store::account_password(account.id).map_err(|e| engine::Error::Auth(e.to_string()))?;
        let mut session = imap::Session::connect(&account.host, account.port, self.tls.clone()).await?;
        let signed_in = engine::ImapSession::login(&mut session, &account.username, &password).await;
        if matches!(signed_in, Err(engine::Error::Auth(_))) {
            self.refused().insert(account.id);
        }
        signed_in?;
        Ok(session)
    }
}

#[expect(
    deprecated,
    reason = "rustls 0.23.48 deprecates its ring provider for lacking post-quantum key exchange; \
              aws-lc-rs carries the OpenSSL licence"
)]
fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn tls_config() -> Arc<ClientConfig> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = ClientConfig::builder_with_provider(Arc::new(ring_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring supports the default protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

#[cfg(test)]
mod tests {
    use engine::{Identities, Identity};

    use super::*;

    fn account(tls: TlsMode) -> Account {
        Account {
            id: AccountId(1),
            host: "imap.example.com".into(),
            port: 143,
            tls,
            username: "ada".into(),
            identities: Identities::new(Identity {
                name: None,
                email: "ada@example.com".into(),
                reply_to: None,
                signature: String::new(),
            }),
        }
    }

    #[tokio::test]
    async fn keyring_connect_refuses_accounts_without_implicit_tls() {
        let connect = KeyringConnect::new(tls_config());
        for tls in [TlsMode::StartTls, TlsMode::Plain] {
            let error = connect.connect(&account(tls)).await.err();
            assert!(
                matches!(error, Some(engine::Error::Network(_))),
                "{tls:?}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn keyring_connect_fails_fast_for_an_account_whose_sign_in_was_refused() {
        let connect = KeyringConnect::new(tls_config());
        connect.refused().insert(AccountId(1));
        let error = connect.connect(&account(TlsMode::Implicit)).await.err();
        assert!(matches!(error, Some(engine::Error::Auth(_))), "{error:?}");
    }

    #[test]
    fn decryption_is_off_without_a_setting() {
        assert_eq!(decrypt_accounts(None), []);
    }

    #[test]
    fn decryption_is_off_for_an_empty_setting() {
        assert_eq!(decrypt_accounts(Some("")), []);
    }

    #[test]
    fn decryption_lists_the_accounts_in_the_setting() {
        assert_eq!(decrypt_accounts(Some("1, 3,x")), [AccountId(1), AccountId(3)]);
    }
}
