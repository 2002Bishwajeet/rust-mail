//! The POP3 client against the local Stalwart fixture (scripts/fixture/). Each test resets the
//! server, so nextest runs them one at a time (`.config/nextest.toml`).

use engine::{Error, Pop3Session, Result};
use fixture::{ALICE, Account};
use mail_pop3::Session;

fn fresh_fixture() -> bool {
    if !fixture::start() {
        return false;
    }
    fixture::reset();
    true
}

async fn login(account: Account) -> Result<Session> {
    let mut session = Session::connect(fixture::HOST, fixture::POP3S_PORT, fixture::tls_config()).await?;
    session.login(account.email, account.password).await?;
    Ok(session)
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
    let mut session = Session::connect_starttls(fixture::HOST, fixture::POP3_PORT, fixture::tls_config())
        .await
        .unwrap();
    session.login(ALICE.email, ALICE.password).await.unwrap();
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
