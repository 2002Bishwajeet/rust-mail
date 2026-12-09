use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::thread::sleep;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fixture::{ALICE, Account, BOB, HOST, IMAPS_PORT, SMTPS_PORT};
use rustls::{ClientConnection, StreamOwned};

struct Connection(BufReader<StreamOwned<ClientConnection, TcpStream>>);

impl Connection {
    fn open(port: u16) -> Self {
        let tcp = TcpStream::connect((HOST, port)).expect("connect to fixture");
        tcp.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("set timeout");
        let tls = ClientConnection::new(fixture::tls_config(), "localhost".try_into().expect("name"))
            .expect("tls client");
        Self(BufReader::new(StreamOwned::new(tls, tcp)))
    }

    fn send(&mut self, line: &str) {
        let stream = self.0.get_mut();
        stream.write_all(format!("{line}\r\n").as_bytes()).expect("write");
        stream.flush().expect("flush");
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        self.0.read_line(&mut line).expect("read");
        assert!(!line.is_empty(), "server closed the connection");
        line.trim_end().to_owned()
    }
}

struct Imap {
    conn: Connection,
    tag: u32,
}

impl Imap {
    fn login(account: &Account) -> Self {
        let mut conn = Connection::open(IMAPS_PORT);
        let greeting = conn.line();
        assert!(greeting.starts_with("* OK"), "{greeting}");
        let mut imap = Self { conn, tag: 0 };
        imap.run(&format!("LOGIN {} {}", account.email, account.password));
        imap
    }

    /// Runs a command, asserts the tagged OK and returns the untagged responses.
    fn run(&mut self, command: &str) -> Vec<String> {
        self.tag += 1;
        let tag = format!("a{}", self.tag);
        self.conn.send(&format!("{tag} {command}"));
        let mut untagged = Vec::new();
        loop {
            let line = self.conn.line();
            if let Some(status) = line.strip_prefix(&format!("{tag} ")) {
                assert!(status.starts_with("OK"), "{command}: {line}");
                return untagged;
            }
            untagged.push(line);
        }
    }

    fn messages(&mut self, mailbox: &str) -> usize {
        let status = self.run(&format!("STATUS \"{mailbox}\" (MESSAGES)"));
        let count = status[0].rsplit_once("MESSAGES ").expect("MESSAGES in STATUS").1;
        count.trim_end_matches(')').parse().expect("message count")
    }
}

struct Smtp(Connection);

impl Smtp {
    /// Sends a command and returns the final line of the reply, asserting its code.
    fn expect(&mut self, command: &str, code: &str) -> String {
        if !command.is_empty() {
            self.0.send(command);
        }
        loop {
            let line = self.0.line();
            if line.as_bytes().get(3) != Some(&b'-') {
                assert!(line.starts_with(code), "{command}: {line}");
                return line;
            }
        }
    }
}

#[test]
fn imap_lists_mailboxes_and_counts_seeded_inbox() {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let mut imap = Imap::login(&ALICE);

    let list = imap.run("LIST \"\" \"*\"");
    for mailbox in ["\"INBOX\"", "\"Archive\"", "\"Sent Items\""] {
        assert!(
            list.iter().any(|line| line.ends_with(mailbox)),
            "{mailbox} missing from {list:?}"
        );
    }
    assert_eq!(imap.messages("INBOX"), fixture::seeded("INBOX"));
}

#[test]
fn smtp_delivers_from_alice_to_bob() {
    if !fixture::start() {
        return;
    }
    fixture::reset();
    let mut smtp = Smtp(Connection::open(SMTPS_PORT));
    smtp.expect("", "220");
    smtp.expect("EHLO localhost", "250");
    let credentials = STANDARD.encode(format!("\0{}\0{}", ALICE.email, ALICE.password));
    smtp.expect(&format!("AUTH PLAIN {credentials}"), "235");
    smtp.expect(&format!("MAIL FROM:<{}>", ALICE.email), "250");
    smtp.expect(&format!("RCPT TO:<{}>", BOB.email), "250");
    smtp.expect("DATA", "354");
    smtp.expect(
        &format!(
            "From: {}\r\nTo: {}\r\nSubject: fixture smoke\r\nMessage-ID: <smoke@rust-mail.test>\r\n\r\nHello Bob.\r\n.",
            ALICE.email, BOB.email
        ),
        "250",
    );
    smtp.expect("QUIT", "221");

    let mut imap = Imap::login(&BOB);
    let deadline = Instant::now() + Duration::from_secs(10);
    while imap.messages("INBOX") == 0 && Instant::now() < deadline {
        sleep(Duration::from_millis(200));
    }
    assert_eq!(imap.messages("INBOX"), 1);
}
