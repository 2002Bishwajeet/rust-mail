//! The MCP server end to end against the local Stalwart fixture (scripts/fixture/): a store seeded
//! from alice's mailboxes, and an MCP client that searches, reads a thread and saves a draft that
//! then exists on the server.

mod common;

use common::{call, connect, failed, text, unfenced};
use engine::{Account, AccountId, Identities, Identity, ImapSession, Mailbox, TlsMode, Uid, UidRange};
use mail_mcp::{Connect, MailServer};
use mail_store::{Key, Store};
use serde_json::{Value, json};
use tempfile::TempDir;

const LARGEST_MESSAGE: u32 = 10 * 1024 * 1024;

#[derive(Clone)]
struct Alice;

impl Connect for Alice {
    type Session = imap::Session;

    async fn connect(&self, account: &Account) -> engine::Result<imap::Session> {
        let mut session = imap::Session::connect(&account.host, account.port, fixture::tls_config()).await?;
        session
            .login(fixture::ALICE.email, fixture::ALICE.password)
            .await?;
        Ok(session)
    }
}

fn alice() -> Account {
    Account {
        id: AccountId(1),
        host: fixture::HOST.into(),
        port: fixture::IMAPS_PORT,
        tls: TlsMode::Implicit,
        username: fixture::ALICE.email.into(),
        identities: Identities::new(Identity {
            name: Some("Alice".into()),
            email: fixture::ALICE.email.into(),
            reply_to: None,
            signature: String::new(),
        }),
    }
}

/// Copies every message of alice's selectable mailboxes, bodies included, into `store`.
async fn seed(store: &mut Store) {
    let account = alice();
    store.save_account(&account).unwrap();
    let mut imap = Alice.connect(&account).await.unwrap();
    for mailbox in imap.list_mailboxes().await.unwrap() {
        let Ok(state) = imap.select(&mailbox.name).await else {
            continue;
        };
        let stored = Mailbox {
            sync: Some(state),
            ..mailbox
        };
        let id = store.save_mailbox(account.id, &stored).unwrap();
        let Some(last) = Uid::new(state.uid_next.get() - 1) else {
            continue;
        };
        let all = UidRange::new(Uid::new(1).unwrap(), last).unwrap();
        let summaries = imap.fetch_summaries(all).await.unwrap();
        let ids = store.add_messages(id, &summaries).unwrap();
        for (id, summary) in ids.into_iter().zip(&summaries) {
            let raw = imap
                .fetch_body_chunk(summary.uid, 0, LARGEST_MESSAGE)
                .await
                .unwrap();
            let text = mail_mime::parse(&raw).plain_text();
            store.set_body(id, &raw, &text).unwrap();
        }
    }
}

fn ids(found: &Value) -> Vec<u64> {
    found["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_u64().unwrap())
        .collect()
}

/// Every raw message in alice's Drafts mailbox.
fn drafts_on_server() -> Vec<String> {
    let mut imap = fixture::Imap::login(&fixture::ALICE);
    let select = imap.run("SELECT Drafts", None).unwrap();
    assert!(select.status.starts_with("OK"), "{}", select.status);
    let fetch = imap.run("FETCH 1:* (BODY.PEEK[])", None).unwrap();
    fetch
        .untagged
        .iter()
        .flat_map(|u| &u.literals)
        .map(|raw| String::from_utf8_lossy(raw).into_owned())
        .collect()
}

#[tokio::test]
async fn agent_searches_reads_a_thread_and_saves_a_draft_on_the_server() {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(&dir.path().join("mail.db"), &Key::from_bytes([7; 32])).unwrap();
    seed(&mut store).await;
    let client = connect(MailServer::new(store, Alice)).await;

    let found = unfenced(&call(&client, "search", json!({"query": "plans release"})).await);
    let first = *ids(&found).first().expect("search finds the thread");

    let thread = unfenced(&call(&client, "read_thread", json!({"id": first})).await);
    let bodies: Vec<&str> = thread["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["body"].as_str().unwrap().trim_end())
        .collect();
    assert_eq!(
        bodies,
        (1..=5)
            .map(|n| format!("Thread message {n} of 5."))
            .collect::<Vec<_>>()
    );

    let last = *ids(&thread).last().unwrap();
    let args = json!({
        "to": ["bob@rust-mail.test"],
        "subject": "Re: Plans for the release",
        "body": "Drafted over MCP.",
        "in_reply_to": last,
    });
    let saved = call(&client, "create_draft", args).await;
    assert!(!failed(&saved), "{}", text(&saved));

    let drafts = drafts_on_server();
    assert!(
        drafts
            .iter()
            .any(|d| d.contains("Drafted over MCP.") && d.contains("In-Reply-To: <34@corpus.rust-mail.test>")),
        "{drafts:?}"
    );
}
