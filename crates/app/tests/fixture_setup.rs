//! Adding an account against the local mail fixture (`scripts/fixture/`): the login is checked
//! on the server, and only a login it accepts is saved, synced and kept in the keyring.

use app::Profile;
use app::mail::{Mail, MailEvent, NewAccount, Status};
use gpui_kit::{Entity, TestAppContext};
use tempfile::TempDir;

const REFUSED: &str = "The server refused the login. Check the username and app password.";

fn alice(password: &str) -> NewAccount {
    NewAccount {
        email: fixture::ALICE.email.into(),
        password: password.into(),
        host: fixture::HOST.into(),
        port: fixture::IMAPS_PORT,
        username: fixture::ALICE.email.into(),
    }
}

/// A profile that trusts the fixture, with an empty keyring, and the keyring it writes to.
fn open(cx: &mut TestAppContext) -> (TempDir, Entity<Mail>, app::profile::Passwords) {
    cx.executor().allow_parking();
    let directory = tempfile::tempdir().unwrap();
    let mut profile = Profile::scratch(directory.path());
    profile.tls = fixture::tls_config();
    let passwords = profile.passwords.clone();
    let mail = cx.update(|cx| Mail::open(profile, cx)).unwrap();
    (directory, mail, passwords)
}

fn alice_password(passwords: &app::profile::Passwords) -> Option<String> {
    passwords.get(fixture::HOST, fixture::ALICE.email)
}

#[gpui_kit::test]
async fn fixture_an_account_the_server_accepts_is_saved_kept_in_the_keyring_and_synced(
    cx: &mut TestAppContext,
) {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let (_directory, mail, passwords) = open(cx);
    let (statuses, changes) = async_channel::unbounded();
    cx.update(|cx| {
        cx.subscribe(&mail, move |mail, event: &MailEvent, cx| {
            if *event == MailEvent::Changed
                && let Some(state) = mail.read(cx).accounts().first()
            {
                statuses.try_send(state.status.clone()).ok();
            }
        })
        .detach();
    });
    let added = mail
        .update(cx, |mail, cx| {
            mail.add_account(alice(fixture::ALICE.password), cx)
        })
        .await;
    let mut status = Status::Syncing;
    while status == Status::Syncing {
        status = changes.recv().await.unwrap();
    }
    let saved = cx.update(|cx| {
        let accounts = mail.read(cx).store().accounts().unwrap();
        accounts
            .iter()
            .map(|account| account.username.clone())
            .collect::<Vec<_>>()
    });
    assert_eq!(
        (added, alice_password(&passwords), saved, status),
        (
            Ok(()),
            Some(fixture::ALICE.password.to_owned()),
            vec![fixture::ALICE.email.to_owned()],
            Status::UpToDate
        )
    );
}

#[gpui_kit::test]
async fn fixture_a_refused_login_says_so_and_saves_nothing(cx: &mut TestAppContext) {
    if !fixture::start() {
        return;
    }
    let (_directory, mail, passwords) = open(cx);
    let added = mail
        .update(cx, |mail, cx| mail.add_account(alice("not-alice-fixture-pw"), cx))
        .await;
    let accounts = cx.update(|cx| {
        (
            mail.read(cx).accounts().len(),
            mail.read(cx).store().accounts().unwrap().len(),
        )
    });
    assert_eq!(
        (added, alice_password(&passwords), accounts),
        (Err(REFUSED.to_owned()), None, (0, 0))
    );
}
