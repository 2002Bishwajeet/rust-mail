//! Fuzzes the response parser with proptest: whatever the server sends, every parse ends in a
//! value or an error, never a panic or a hang, and what it accepts keeps its invariants.

use std::future::Future;

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::{Index, select};
use tokio::io::{Join, Sink, join, sink};

use super::*;
use crate::response::{login_delay, status, timestamp};

const PIECES: &[&[u8]] = &[
    b"+OK",
    b"-ERR",
    b" ",
    b"[IN-USE]",
    b"[AUTH]",
    b"[",
    b"]",
    b"<",
    b">",
    b"@",
    b".",
    b"..",
    b"\r",
    b"\n",
    b"\r\n",
    b".\r\n",
    b"0",
    b"1",
    b"-1",
    b"4294967296",
    b"18446744073709551616",
    b"LOGIN-DELAY",
    b"\xff\xfe",
];

const TRANSCRIPT: &[u8] = b"+OK ready <1.2@host>\r\n-ERR no\r\n+OK\r\n+OK\r\n+OK\r\nLOGIN-DELAY 60\r\n.\r\n\
    +OK\r\n1 a\r\n2 b\r\n.\r\n+OK\r\n1 20\r\n2 30\r\n.\r\n\
    +OK\r\nSubject: one\r\n\r\n..x\r\n.\r\n+OK\r\n+OK\r\nSubject: two\r\n\r\nbody\r\n.\r\n+OK\r\n+OK\r\n";

/// Bytes built from protocol pieces and random octets, so inputs reach past the first check.
fn server_bytes(pieces: std::ops::Range<usize>) -> impl Strategy<Value = Vec<u8>> {
    let piece = prop_oneof![select(PIECES).prop_map(<[u8]>::to_vec), vec(any::<u8>(), 0..4)];
    vec(piece, pieces).prop_map(|pieces| pieces.concat())
}

/// [`TRANSCRIPT`] with a few spans replaced by server bytes.
fn mutated_transcript() -> impl Strategy<Value = Vec<u8>> {
    vec((any::<Index>(), 0..16usize, server_bytes(0..4)), 1..8).prop_map(|edits| {
        let mut input = TRANSCRIPT.to_vec();
        for (at, removed, inserted) in edits {
            let at = at.index(input.len() + 1);
            let end = (at + removed).min(input.len());
            input.splice(at..end, inserted);
        }
        input
    })
}

fn block_on<F: Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}

fn connection(input: &[u8]) -> Connection<Join<&[u8], Sink>> {
    Connection::new(join(input, sink()))
}

async fn run_session(replies: &[u8]) -> Result<()> {
    let mut session = Session::<Join<&[u8], Sink>>::start(join(replies, sink())).await?;
    session.login("alice", "secret").await?;
    for listed in session.list().await? {
        session.retrieve(listed.number).await?;
        session.delete(listed.number).await?;
    }
    session.quit().await
}

#[test]
fn the_transcript_is_a_valid_session() {
    block_on(run_session(TRANSCRIPT)).unwrap();
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    fn a_status_is_ok_or_err_only_when_the_line_says_so(line in server_bytes(0..12)) {
        match status(&line) {
            Ok(Reply::Ok(_)) => prop_assert!(line.starts_with(b"+OK")),
            Ok(Reply::Err(_)) => prop_assert!(line.starts_with(b"-ERR")),
            Err(error) => prop_assert!(matches!(error, Error::Network(_))),
        }
    }

    #[test]
    fn an_accepted_unique_id_line_has_a_message_number_and_a_printable_id(line in server_bytes(0..12)) {
        if let Ok((number, uidl)) = unique_id_line(&line) {
            prop_assert!(number > 0);
            prop_assert!(!uidl.is_empty() && uidl.bytes().all(|b| b.is_ascii_graphic()));
        }
    }

    #[test]
    fn an_accepted_scan_line_has_a_message_number(line in server_bytes(0..12)) {
        if let Ok((number, _)) = scan_line(&line) {
            prop_assert!(number > 0);
        }
    }

    #[test]
    fn an_apop_timestamp_is_bracketed_and_has_an_at(line in server_bytes(0..12)) {
        let greeting = String::from_utf8_lossy(&line);
        if let Some(stamp) = timestamp(&greeting) {
            prop_assert!(stamp.starts_with('<') && stamp.ends_with('>') && stamp.contains('@'));
        }
    }

    #[test]
    fn capabilities_never_panic(capabilities in server_bytes(0..24)) {
        let _ = login_delay(&capabilities);
    }

    #[test]
    fn a_reply_is_read_or_refused(input in server_bytes(0..24)) {
        let _ = block_on(connection(&input).reply());
    }

    #[test]
    fn an_accepted_multiline_body_is_within_its_limit(input in server_bytes(0..24), max in 0..64usize) {
        if let Ok(body) = block_on(connection(&input).multiline(max)) {
            prop_assert!(body.len() <= max);
        }
    }

    #[test]
    fn a_dot_stuffed_body_reads_back_unchanged(lines in vec(vec(any::<u8>().prop_filter("no line end", |&b| b != b'\n'), 0..8), 0..8)) {
        let mut wire = Vec::new();
        let mut body = Vec::new();
        for line in &lines {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.starts_with(b".") {
                wire.push(b'.');
            }
            wire.extend_from_slice(line);
            wire.extend_from_slice(b"\r\n");
            body.extend_from_slice(line);
            body.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b".\r\n");
        prop_assert_eq!(block_on(connection(&wire).multiline(usize::MAX)).unwrap(), body);
    }

    #[test]
    fn a_mangled_session_ends_in_ok_or_an_error(input in mutated_transcript()) {
        let _ = block_on(run_session(&input));
    }
}
