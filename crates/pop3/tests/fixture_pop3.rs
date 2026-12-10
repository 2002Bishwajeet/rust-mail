//! The POP3 client against the local Stalwart fixture (scripts/fixture/). Each test resets the
//! server, so nextest runs them one at a time (`.config/nextest.toml`).

use engine::{AccountId, Error, Identities, Identity, Pop3Session, Protocol, Result, TlsMode};
use fixture::{ALICE, Account};
use mail_pop3::{Session, open};

fn fresh_fixture() -> bool {
    if !fixture::start() {
        return false;
    }
    fixture::reset();
    true
}

fn pop3_account(port: u16, tls: TlsMode) -> engine::Account {
    engine::Account {
        id: AccountId(1),
        protocol: Protocol::Pop3 {
            delete_after_days: None,
        },
        host: fixture::HOST.into(),
        port,
        tls,
        username: ALICE.email.into(),
        identities: Identities::new(Identity {
            name: None,
            email: ALICE.email.into(),
            reply_to: None,
            signature: String::new(),
        }),
    }
}

async fn login(account: Account) -> Result<Session> {
    let pop3s = engine::Account {
        username: account.email.into(),
        ..pop3_account(fixture::POP3S_PORT, TlsMode::Implicit)
    };
    open(&pop3s, account.password, fixture::tls_config()).await
}

#[tokio::test]
async fn lists_the_seeded_inbox_over_implicit_tls() {
    if !fresh_fixture() {
        return;
    }
    let listed = login(ALICE).await.unwrap().list().await.unwrap();
    assert_eq!(listed.len(), fixture::seeded("INBOX"));
}

#[tokio::test]
async fn logs_in_after_stls() {
    if !fresh_fixture() {
        return;
    }
    let account = pop3_account(fixture::POP3_PORT, TlsMode::StartTls);
    let mut session = open(&account, ALICE.password, fixture::tls_config())
        .await
        .unwrap();
    assert_eq!(session.list().await.unwrap().len(), fixture::seeded("INBOX"));
}

#[tokio::test]
async fn a_wrong_password_is_an_auth_error() {
    if !fresh_fixture() {
        return;
    }
    let wrong = Account {
        password: "wrong",
        ..ALICE
    };
    assert!(matches!(login(wrong).await, Err(Error::Auth(_))));
}

#[tokio::test]
async fn retrieves_a_whole_message_of_the_listed_size() {
    if !fresh_fixture() {
        return;
    }
    let mut session = login(ALICE).await.unwrap();
    let first = session.list().await.unwrap().remove(0);
    let raw = session.retrieve(first.number).await.unwrap();
    assert_eq!(raw.len() as u64, first.size);
}

#[tokio::test]
async fn unique_ids_are_the_same_in_every_session() {
    if !fresh_fixture() {
        return;
    }
    let uidls = async || -> Vec<String> {
        let listed = login(ALICE).await.unwrap().list().await.unwrap();
        listed.into_iter().map(|l| l.uidl).collect()
    };
    assert_eq!(uidls().await, uidls().await);
}

#[tokio::test]
async fn a_deletion_takes_effect_at_quit() {
    if !fresh_fixture() {
        return;
    }
    let mut session = login(ALICE).await.unwrap();
    session.delete(1).await.unwrap();
    session.quit().await.unwrap();
    let left = login(ALICE).await.unwrap().list().await.unwrap().len();
    assert_eq!(left, fixture::seeded("INBOX") - 1);
}

#[tokio::test]
async fn a_session_dropped_without_quit_deletes_nothing() {
    if !fresh_fixture() {
        return;
    }
    let mut session = login(ALICE).await.unwrap();
    session.delete(1).await.unwrap();
    drop(session);
    let left = login(ALICE).await.unwrap().list().await.unwrap().len();
    assert_eq!(left, fixture::seeded("INBOX"));
}
