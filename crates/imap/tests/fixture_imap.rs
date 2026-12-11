//! `imap::Session` against the local Stalwart fixture (scripts/fixture/). Each test resets the
//! server, so nextest runs them one at a time (`.config/nextest.toml`).

use std::future::pending;
use std::time::{Duration, Instant};

use engine::{
    BodyPart, Error, Flags, IdleEvent, ImapSession, MailboxRole, Section, StoreMode, SyncState, Uid, UidRange,
};
use fixture::Account;
use imap::Session;

fn uid(n: u32) -> Uid {
    Uid::new(n).unwrap()
}

fn range(first: u32, last: u32) -> UidRange {
    UidRange::new(uid(first), uid(last)).unwrap()
}

fn flagged() -> Flags {
    Flags {
        flagged: true,
        ..Flags::default()
    }
}

fn deleted() -> Flags {
    Flags {
        deleted: true,
        ..Flags::default()
    }
}

/// Starts and resets the fixture; `false` (test skipped) without podman.
fn fresh_fixture() -> bool {
    if !fixture::start() {
        return false;
    }
    fixture::reset();
    true
}

async fn connect() -> Session {
    Session::connect(fixture::HOST, fixture::IMAPS_PORT, fixture::tls_config())
        .await
        .unwrap()
}

async fn login(account: Account) -> Session {
    let mut session = connect().await;
    session.login(account.email, account.password).await.unwrap();
    session
}

async fn inbox(account: Account) -> (Session, SyncState) {
    let mut session = login(account).await;
    let state = session.select("INBOX").await.unwrap();
    (session, state)
}

fn corpus(path: &str) -> Vec<u8> {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/fixture/corpus/");
    std::fs::read(format!("{file}{path}")).unwrap()
}

fn message(n: usize) -> Vec<u8> {
    format!(
        "From: Load <load@rust-mail.test>\r\nTo: Bob <bob@rust-mail.test>\r\n\
         Subject: Load {n}\r\nMessage-ID: <load-{n}@rust-mail.test>\r\n\r\nBody {n}\r\n"
    )
    .into_bytes()
}

/// `VmHWM` or `VmRSS` from /proc/self/status, in KiB.
fn proc_status_kib(field: &str) -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with(field)).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn wrong_password_is_an_auth_error() {
    if !fresh_fixture() {
        return;
    }
    let mut session = connect().await;
    let result = session.login(fixture::ALICE.email, "wrong").await;
    assert!(matches!(result, Err(Error::Auth(_))), "{result:?}");
}

#[tokio::test]
async fn list_reports_special_use_roles() {
    if !fresh_fixture() {
        return;
    }
    let mut session = login(fixture::ALICE).await;
    let mut roles: Vec<(String, Option<MailboxRole>)> = session
        .list_mailboxes()
        .await
        .unwrap()
        .into_iter()
        .map(|m| (m.name, m.role))
        .collect();
    roles.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        roles,
        [
            ("Archive".into(), Some(MailboxRole::Archive)),
            ("Deleted Items".into(), Some(MailboxRole::Trash)),
            ("Drafts".into(), Some(MailboxRole::Drafts)),
            ("INBOX".into(), Some(MailboxRole::Inbox)),
            ("Junk Mail".into(), Some(MailboxRole::Junk)),
            ("Sent Items".into(), Some(MailboxRole::Sent)),
        ]
    );
}

#[tokio::test]
async fn status_reports_what_select_reports() {
    if !fresh_fixture() {
        return;
    }
    let mut session = login(fixture::ALICE).await;
    let status = session.status("Archive").await.unwrap();
    assert_eq!(status, session.select("Archive").await.unwrap());
}

#[tokio::test]
async fn status_of_a_missing_mailbox_is_not_found() {
    if !fresh_fixture() {
        return;
    }
    let result = login(fixture::ALICE).await.status("Nope").await;
    assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
}

#[tokio::test]
async fn select_with_condstore_reports_highest_modseq() {
    if !fresh_fixture() {
        return;
    }
    let (_, state) = inbox(fixture::ALICE).await;
    let seeded = u32::try_from(fixture::seeded("INBOX")).unwrap();
    assert_eq!(
        (
            state.message_count,
            state.uid_next.get(),
            state.highest_modseq.is_some()
        ),
        (seeded, seeded + 1, true)
    );
}

#[tokio::test]
async fn selecting_a_missing_mailbox_is_not_found() {
    if !fresh_fixture() {
        return;
    }
    let mut session = login(fixture::ALICE).await;
    let result = session.select("No Such Mailbox").await;
    assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
}

#[tokio::test]
async fn fetch_summaries_returns_envelopes_for_a_uid_range() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    let summaries = session.fetch_summaries(range(23, 29)).await.unwrap();
    let uids: Vec<u32> = summaries.iter().map(|s| s.uid.get()).collect();
    assert_eq!(uids, (23..=29).collect::<Vec<_>>());
    let first = &summaries[0].envelope;
    assert_eq!(first.subject.as_deref(), Some("Grüße aus München"));
    assert_eq!(first.from[0].name.as_deref(), Some("Dave Müller"));
    assert!(first.date.is_some());
    assert_eq!(
        summaries[6].envelope.references,
        ["<30@corpus.rust-mail.test>", "<31@corpus.rust-mail.test>"]
    );
    assert!(summaries.iter().all(|s| s.modseq.is_some()));
}

#[tokio::test]
async fn flags_changed_since_modseq_lists_only_the_stored_message() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, state) = inbox(fixture::ALICE).await;
    let before = state.highest_modseq.unwrap();
    session
        .store_flags(&[uid(5)], StoreMode::Add, &flagged())
        .await
        .unwrap();
    let updates = session.fetch_flags_changed_since(before).await.unwrap();
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(updates[0].uid, uid(5));
    assert!(updates[0].flags.flagged);
    assert!(updates[0].modseq > Some(before));
}

#[tokio::test]
async fn store_replace_and_remove_change_flags() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    let work = Flags {
        flagged: true,
        keywords: vec!["$Work".into()],
        ..Flags::default()
    };
    session
        .store_flags(&[uid(1), uid(2)], StoreMode::Replace, &work)
        .await
        .unwrap();
    session
        .store_flags(&[uid(2)], StoreMode::Remove, &flagged())
        .await
        .unwrap();
    let flags: Vec<Flags> = session
        .fetch_summaries(range(1, 2))
        .await
        .unwrap()
        .into_iter()
        .map(|s| {
            let mut flags = s.flags;
            // Stalwart sets $hasnoattachment itself and keeps it through a FLAGS replace.
            flags.keywords.retain(|k| k != "$hasnoattachment");
            flags
        })
        .collect();
    let keyword_only = Flags {
        keywords: vec!["$Work".into()],
        ..Flags::default()
    };
    assert_eq!(flags, [work, keyword_only]);
}

#[tokio::test]
async fn body_streams_in_chunks_that_add_up_to_the_message() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    const CHUNK: u32 = 256;
    let mut body = Vec::new();
    let mut chunks = 0;
    loop {
        let offset = u64::try_from(body.len()).unwrap();
        let chunk = session.fetch_body_chunk(uid(22), offset, CHUNK).await.unwrap();
        assert!(chunk.len() <= CHUNK as usize);
        let last = chunk.len() < CHUNK as usize;
        body.extend_from_slice(&chunk);
        chunks += 1;
        if last {
            break;
        }
    }
    assert!(chunks > 1);
    assert_eq!(body, corpus("INBOX/22-attachments.eml"));
}

fn part(content_type: &str, attachment: bool) -> (String, bool) {
    (content_type.to_owned(), attachment)
}

#[tokio::test]
async fn bodystructure_lists_the_parts_and_the_attachments() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    let structures = session.fetch_structures(&[uid(22)]).await.unwrap();
    let leaves: Vec<(String, bool)> = structures[0]
        .body
        .parts
        .iter()
        .map(|p: &BodyPart| (p.content_type.clone(), p.attachment))
        .collect();
    assert_eq!(
        (structures[0].body.content_type.as_str(), leaves),
        (
            "multipart/mixed",
            vec![
                part("text/plain", false),
                part("text/plain", true),
                part("application/pdf", true)
            ]
        )
    );
}

#[tokio::test]
async fn bodystructure_size_is_the_message_size() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    let structures = session.fetch_structures(&[uid(21), uid(22)]).await.unwrap();
    let sizes: Vec<(u32, u64)> = structures.iter().map(|s| (s.uid.get(), s.size)).collect();
    let expected = |n: u32, name: &str| (n, corpus(&format!("INBOX/{name}")).len() as u64);
    assert_eq!(
        sizes,
        [
            expected(21, "21-attachments.eml"),
            expected(22, "22-attachments.eml")
        ]
    );
}

#[tokio::test]
async fn sections_come_back_in_the_order_asked() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    let sections = [Section::Part(vec![1]), Section::Mime(vec![1]), Section::Header];
    let fetched = session.fetch_sections(&[uid(22)], &sections).await.unwrap();
    let (fetched_uid, parts) = &fetched[0];
    let parts: Vec<String> = parts
        .iter()
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    assert_eq!(
        (
            *fetched_uid,
            parts[0].trim(),
            parts[1].starts_with("Content-Type: text/plain"),
            parts[2].contains("Subject: Meeting invite and notes"),
        ),
        (uid(22), "See attached.", true, true),
        "{parts:?}"
    );
}

#[tokio::test]
async fn whole_messages_of_a_batch_come_in_one_fetch() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    let mut fetched = session
        .fetch_sections(&[uid(1), uid(22)], &[Section::Full])
        .await
        .unwrap();
    fetched.sort_unstable();
    let expected = [
        (uid(1), vec![corpus("INBOX/01-plain.eml")]),
        (uid(22), vec![corpus("INBOX/22-attachments.eml")]),
    ];
    assert_eq!(fetched, expected);
}

#[tokio::test]
async fn body_of_a_missing_uid_is_not_found() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    let result = session.fetch_body_chunk(uid(999), 0, 64).await;
    assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
}

#[tokio::test]
async fn move_takes_messages_out_of_the_mailbox() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    session.move_messages(&[uid(1), uid(2)], "Archive").await.unwrap();
    let left = session.list_uids().await.unwrap();
    let archive = session.select("Archive").await.unwrap();
    let seeded = u32::try_from(fixture::seeded("Archive")).unwrap();
    assert_eq!(
        (left.first().copied(), archive.message_count),
        (Some(uid(3)), seeded + 2)
    );
}

#[tokio::test]
async fn expunge_removes_only_the_named_deleted_messages() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    session
        .store_flags(&[uid(1), uid(2)], StoreMode::Add, &deleted())
        .await
        .unwrap();
    session.expunge(&[uid(1)]).await.unwrap();
    let uids = session.list_uids().await.unwrap();
    assert_eq!(&uids[..2], [uid(2), uid(3)]);
}

#[tokio::test]
async fn append_reports_the_new_uid() {
    if !fresh_fixture() {
        return;
    }
    let mut session = login(fixture::BOB).await;
    let appended = session.append("INBOX", &message(1), &flagged()).await.unwrap();
    let state = session.select("INBOX").await.unwrap();
    let summary = session
        .fetch_summaries(range(1, state.uid_next.get()))
        .await
        .unwrap();
    assert_eq!(appended, Some(summary[0].uid));
    assert!(summary[0].flags.flagged);
}

#[tokio::test]
async fn qresync_reports_vanished_uids_on_reconnect_after_a_delete() {
    if !fresh_fixture() {
        return;
    }
    let (_, before) = inbox(fixture::ALICE).await;

    let (mut other, _) = inbox(fixture::ALICE).await;
    other
        .store_flags(&[uid(3), uid(4)], StoreMode::Add, &deleted())
        .await
        .unwrap();
    other.expunge(&[uid(3), uid(4)]).await.unwrap();

    let mut reconnected = login(fixture::ALICE).await;
    let (after, vanished) = reconnected
        .select_qresync("INBOX", before.uid_validity, before.highest_modseq.unwrap())
        .await
        .unwrap();
    assert_eq!(vanished, Some(vec![range(3, 4)]));
    assert_eq!(after.message_count, before.message_count - 2);
}

#[tokio::test]
async fn idle_times_out_when_nothing_changes() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::BOB).await;
    let event = session.idle(Duration::from_millis(500), pending()).await.unwrap();
    assert_eq!(event, IdleEvent::TimedOut);
    assert!(session.list_uids().await.unwrap().is_empty());
}

#[tokio::test]
async fn idle_after_select_qresync_does_not_report_its_own_answer() {
    if !fresh_fixture() {
        return;
    }
    let (_, before) = inbox(fixture::BOB).await;
    let mut session = login(fixture::BOB).await;
    let (state, _) = session
        .select_qresync("INBOX", before.uid_validity, before.highest_modseq.unwrap())
        .await
        .unwrap();
    assert_eq!(state.message_count, before.message_count);
    let event = session.idle(Duration::from_millis(500), pending()).await.unwrap();
    assert_eq!(event, IdleEvent::TimedOut);
}

#[tokio::test]
async fn idle_wakes_within_two_seconds_of_an_append_by_another_session() {
    if !fresh_fixture() {
        return;
    }
    let (mut watcher, _) = inbox(fixture::BOB).await;
    let mut writer = login(fixture::BOB).await;

    let append = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        writer
            .append("INBOX", &message(1), &Flags::default())
            .await
            .unwrap();
        Instant::now()
    };
    let idle = async {
        let event = watcher.idle(Duration::from_secs(10), pending()).await.unwrap();
        (event, Instant::now())
    };
    let (appended_at, (event, woke_at)) = tokio::join!(append, idle);

    assert_eq!(event, IdleEvent::Changed);
    let latency = woke_at.saturating_duration_since(appended_at);
    eprintln!("IDLE woke {latency:?} after the append");
    assert!(
        latency < Duration::from_secs(2),
        "woke {latency:?} after the append"
    );
    assert_eq!(watcher.list_uids().await.unwrap().len(), 1);
}

#[tokio::test]
async fn idle_reports_an_append_announced_during_an_earlier_command() {
    if !fresh_fixture() {
        return;
    }
    let (mut watcher, state) = inbox(fixture::BOB).await;
    let mut writer = login(fixture::BOB).await;
    writer
        .append("INBOX", &message(1), &Flags::default())
        .await
        .unwrap();
    watcher
        .fetch_flags_changed_since(state.highest_modseq.unwrap())
        .await
        .unwrap();

    let started = Instant::now();
    let event = watcher.idle(Duration::from_secs(10), pending()).await.unwrap();
    assert_eq!(event, IdleEvent::Changed);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn fetching_1000_envelopes_grows_peak_rss_by_less_than_20_mb() {
    if !fresh_fixture() {
        return;
    }
    let mut writer = login(fixture::BOB).await;
    for n in 0..1000 {
        writer
            .append("INBOX", &message(n), &Flags::default())
            .await
            .unwrap();
    }
    let (mut session, state) = inbox(fixture::BOB).await;

    // Writing 5 resets VmHWM to the current RSS (proc(5), /proc/pid/clear_refs).
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    let baseline = proc_status_kib("VmRSS:");
    let summaries = session
        .fetch_summaries(range(1, state.uid_next.get() - 1))
        .await
        .unwrap();
    let peak = proc_status_kib("VmHWM:");

    assert_eq!(summaries.len(), 1000);
    let growth_kib = peak.saturating_sub(baseline);
    eprintln!("1000 envelopes: peak RSS grew {growth_kib} KiB");
    assert!(growth_kib < 20 * 1024, "peak RSS grew {growth_kib} KiB");
}

#[tokio::test]
async fn created_mailbox_receives_moved_messages() {
    if !fresh_fixture() {
        return;
    }
    let (mut session, _) = inbox(fixture::ALICE).await;
    session.create_mailbox("Receipts").await.unwrap();
    session.move_messages(&[uid(1)], "Receipts").await.unwrap();
    let receipts = session.select("Receipts").await.unwrap();
    assert_eq!(receipts.message_count, 1);
}
