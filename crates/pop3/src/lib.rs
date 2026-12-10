//! [`engine::Pop3Session`] over tokio and rustls: POP3 (RFC 1939) with CAPA (RFC 2449) and
//! STLS (RFC 2595).

mod response;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use engine::{Account, Error, Listed, Pop3Session, Result, TlsMode};
use md5::{Digest, Md5};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::response::{Connection, Reply, network, refusal, scan_line, unique_id_line};

const MAX_RESPONSE: usize = 100 * 1024 * 1024;
const MAX_CAPABILITIES: usize = 64 * 1024;

/// A logged-in session with the incoming server of the POP3 `account`: over TLS from the first
/// byte for [`TlsMode::Implicit`], after STLS for [`TlsMode::StartTls`]. [`TlsMode::Plain`] is
/// refused before connecting, so the password never crosses the network in clear text.
pub async fn open(account: &Account, password: &str, tls: Arc<ClientConfig>) -> Result<Session> {
    let mut session = match account.tls {
        TlsMode::Implicit => Session::connect(&account.host, account.port, tls).await?,
        TlsMode::StartTls => Session::connect_starttls(&account.host, account.port, tls).await?,
        TlsMode::Plain => return Err(Error::Protocol("POP3 needs TLS or STLS".into())),
    };
    session.login(&account.username, password).await?;
    Ok(session)
}

/// One POP3 session, over TLS unless built on another stream.
pub struct Session<S = TlsStream<TcpStream>> {
    conn: Connection<S>,
    /// The greeting's APOP timestamp (RFC 1939 §7).
    timestamp: Option<String>,
    login_delay: Option<Duration>,
}

impl Session {
    /// Connects with TLS from the first byte (POP3S, port 995; RFC 8314 §3.3) and reads the
    /// greeting.
    pub async fn connect(host: &str, port: u16, tls: Arc<ClientConfig>) -> Result<Self> {
        let tcp = TcpStream::connect((host, port)).await.map_err(network)?;
        Session::start(handshake(host, tcp, tls).await?).await
    }

    /// Connects in plain text and switches to TLS with STLS (RFC 2595 §4) before sending anything
    /// else. A server that refuses STLS is an error: the session never goes on in plain text.
    pub async fn connect_starttls(host: &str, port: u16, tls: Arc<ClientConfig>) -> Result<Self> {
        let tcp = TcpStream::connect((host, port)).await.map_err(network)?;
        let mut plain = Connection::new(tcp);
        let greeting = plain.reply().await?.ok()?;
        if let Reply::Err(text) = plain.command("STLS").await? {
            return Err(Error::Protocol(format!("the server refused STLS: {text}")));
        }
        let stream = handshake(host, plain.into_inner()?, tls).await?;
        Ok(Session::greeted(Connection::new(stream), &greeting))
    }
}

async fn handshake(host: &str, tcp: TcpStream, tls: Arc<ClientConfig>) -> Result<TlsStream<TcpStream>> {
    let name = ServerName::try_from(host.to_owned()).map_err(|e| Error::Network(e.to_string()))?;
    TlsConnector::from(tls).connect(name, tcp).await.map_err(network)
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Session<S> {
    async fn start(stream: S) -> Result<Self> {
        let mut conn = Connection::new(stream);
        let greeting = conn.reply().await?.ok()?;
        Ok(Self::greeted(conn, &greeting))
    }

    fn greeted(conn: Connection<S>, greeting: &str) -> Self {
        Self {
            conn,
            timestamp: response::timestamp(greeting).map(str::to_owned),
            login_delay: None,
        }
    }

    /// Logs in with APOP when the greeting offers it, else, or when the server refuses APOP, with
    /// USER and PASS (RFC 1939 §7). Then reads the server's LOGIN-DELAY (RFC 2449 §6.5).
    pub async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        let apop = match &self.timestamp {
            Some(timestamp) => {
                let digest = apop_digest(timestamp, password);
                Some(self.conn.command(&format!("APOP {username} {digest}")).await?)
            }
            None => None,
        };
        match apop {
            Some(Reply::Ok(_)) => {}
            Some(Reply::Err(text)) => match refusal(text) {
                error @ Error::Deferred(_) => return Err(error),
                _ => self.user_pass(username, password).await?,
            },
            None => self.user_pass(username, password).await?,
        }
        let capabilities = match self.conn.command("CAPA").await? {
            Reply::Ok(_) => self.conn.multiline(MAX_CAPABILITIES).await?,
            Reply::Err(_) => Vec::new(),
        };
        self.login_delay = response::login_delay(&capabilities);
        Ok(())
    }

    async fn user_pass(&mut self, username: &str, password: &str) -> Result<()> {
        for command in [format!("USER {username}"), format!("PASS {password}")] {
            if let Reply::Err(text) = self.conn.command(&command).await? {
                return Err(match refusal(text) {
                    Error::Protocol(text) => Error::Auth(text),
                    other => other,
                });
            }
        }
        Ok(())
    }

    async fn listing<T>(&mut self, command: &str, line: fn(&[u8]) -> Result<T>) -> Result<Vec<T>> {
        self.conn.command(command).await?.ok()?;
        let body = self.conn.multiline(MAX_RESPONSE).await?;
        body.split_inclusive(|&b| b == b'\n').map(line).collect()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Pop3Session for Session<S> {
    async fn list(&mut self) -> Result<Vec<Listed>> {
        let uidls = self.listing("UIDL", unique_id_line).await?;
        let sizes: HashMap<u32, u64> = self.listing("LIST", scan_line).await?.into_iter().collect();
        uidls
            .into_iter()
            .map(|(number, uidl)| {
                let size = sizes.get(&number).copied();
                let size =
                    size.ok_or_else(|| Error::Protocol(format!("no size listed for message {number}")))?;
                Ok(Listed { number, uidl, size })
            })
            .collect()
    }

    async fn retrieve(&mut self, number: u32) -> Result<Vec<u8>> {
        self.conn.command(&format!("RETR {number}")).await?.ok()?;
        self.conn.multiline(MAX_RESPONSE).await
    }

    async fn delete(&mut self, number: u32) -> Result<()> {
        self.conn.command(&format!("DELE {number}")).await?.ok()?;
        Ok(())
    }

    async fn quit(&mut self) -> Result<()> {
        self.conn.command("QUIT").await?.ok()?;
        Ok(())
    }

    fn login_delay(&self) -> Option<Duration> {
        self.login_delay
    }
}

/// MD5 of the timestamp and the password, in lower-case hex (RFC 1939 §7).
fn apop_digest(timestamp: &str, password: &str) -> String {
    let hash = Md5::digest(format!("{timestamp}{password}"));
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use tokio::io::{Join, Sink, join, sink};

    use super::*;

    type Scripted = Session<Join<&'static [u8], Vec<u8>>>;

    async fn scripted(replies: &'static str) -> Scripted {
        Session::start(join(replies.as_bytes(), Vec::new()))
            .await
            .unwrap()
    }

    fn sent(session: &Scripted) -> String {
        String::from_utf8_lossy(session.conn.get_ref().writer()).into_owned()
    }

    #[tokio::test]
    async fn a_plain_text_account_is_refused_before_connecting() {
        let account = engine::Account {
            id: engine::AccountId(1),
            protocol: engine::Protocol::Pop3 {
                delete_after_days: None,
            },
            host: "pop3.invalid".into(),
            port: 110,
            tls: TlsMode::Plain,
            username: "alice".into(),
            identities: engine::Identities::new(engine::Identity {
                name: None,
                email: "alice@example.com".into(),
                reply_to: None,
                signature: String::new(),
            }),
        };
        assert!(matches!(
            open(&account, "secret", fixture::tls_config()).await,
            Err(Error::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn logs_in_with_user_and_pass_when_the_greeting_offers_no_apop() {
        let mut session = scripted("+OK ready\r\n+OK\r\n+OK\r\n-ERR\r\n").await;
        session.login("alice", "secret").await.unwrap();
        assert_eq!(sent(&session), "USER alice\r\nPASS secret\r\nCAPA\r\n");
    }

    #[tokio::test]
    async fn logs_in_with_apop_when_the_greeting_offers_it() {
        let mut session =
            scripted("+OK POP3 server ready <1896.697170952@dbc.mtview.ca.us>\r\n+OK\r\n-ERR\r\n").await;
        session.login("mrose", "tanstaaf").await.unwrap();
        assert_eq!(
            sent(&session),
            "APOP mrose c4c9334bac560ecc979e58001b3e22fb\r\nCAPA\r\n"
        );
    }

    #[tokio::test]
    async fn falls_back_to_user_and_pass_when_apop_is_refused() {
        let mut session = scripted("+OK <1.2@host>\r\n-ERR no APOP here\r\n+OK\r\n+OK\r\n-ERR\r\n").await;
        session.login("alice", "secret").await.unwrap();
        assert!(sent(&session).ends_with("USER alice\r\nPASS secret\r\nCAPA\r\n"));
    }

    #[tokio::test]
    async fn a_refused_password_is_an_auth_error() {
        let mut session = scripted("+OK\r\n+OK\r\n-ERR invalid password\r\n").await;
        assert!(matches!(
            session.login("alice", "wrong").await,
            Err(Error::Auth(_))
        ));
    }

    #[tokio::test]
    async fn a_password_refused_without_a_response_code_keeps_its_text() {
        let mut session = scripted("+OK\r\n+OK\r\n-ERR unable to lock maildrop\r\n").await;
        assert_eq!(
            session.login("alice", "secret").await,
            Err(Error::Auth("unable to lock maildrop".into()))
        );
    }

    #[tokio::test]
    async fn a_maildrop_in_use_is_deferred_not_a_bad_password() {
        let mut session = scripted("+OK\r\n+OK\r\n-ERR [IN-USE] mailbox locked\r\n").await;
        assert!(matches!(
            session.login("alice", "secret").await,
            Err(Error::Deferred(_))
        ));
    }

    #[tokio::test]
    async fn login_reads_the_login_delay() {
        let mut session = scripted("+OK\r\n+OK\r\n+OK\r\n+OK\r\nUIDL\r\nLOGIN-DELAY 300\r\n.\r\n").await;
        session.login("alice", "secret").await.unwrap();
        assert_eq!(session.login_delay(), Some(Duration::from_secs(300)));
    }

    #[tokio::test]
    async fn a_username_with_a_line_break_is_never_sent() {
        let mut session = scripted("+OK\r\n+OK\r\n+OK\r\n").await;
        let result = session.login("alice\r\nDELE 1", "secret").await;
        assert_eq!((result.is_err(), sent(&session)), (true, String::new()));
    }

    #[tokio::test]
    async fn list_joins_unique_ids_and_sizes() {
        let mut session = scripted("+OK\r\n+OK\r\n1 whqtswO00WBw418f9t5JxYwZ\r\n2 QhdPYR:00WBw1Ph7x7\r\n.\r\n+OK\r\n1 120\r\n2 200\r\n.\r\n").await;
        let listed = session.list().await.unwrap();
        assert_eq!(
            listed,
            [
                Listed {
                    number: 1,
                    uidl: "whqtswO00WBw418f9t5JxYwZ".into(),
                    size: 120
                },
                Listed {
                    number: 2,
                    uidl: "QhdPYR:00WBw1Ph7x7".into(),
                    size: 200
                }
            ]
        );
    }

    #[tokio::test]
    async fn list_ignores_what_follows_the_size_in_a_scan_line() {
        let mut session = scripted("+OK\r\n+OK\r\n1 a\r\n.\r\n+OK\r\n1 120 extra-info\r\n.\r\n").await;
        let listed = session.list().await.unwrap();
        assert_eq!(
            listed,
            [Listed {
                number: 1,
                uidl: "a".into(),
                size: 120
            }]
        );
    }

    #[tokio::test]
    async fn a_unique_id_without_a_size_is_a_protocol_error() {
        let mut session = scripted("+OK\r\n+OK\r\n1 a\r\n.\r\n+OK\r\n.\r\n").await;
        assert!(matches!(session.list().await, Err(Error::Protocol(_))));
    }

    #[tokio::test]
    async fn a_server_without_uidl_is_a_protocol_error() {
        let mut session = scripted("+OK\r\n-ERR unknown command\r\n").await;
        assert!(matches!(session.list().await, Err(Error::Protocol(_))));
    }

    #[tokio::test]
    async fn retrieve_returns_the_unstuffed_message() {
        let mut session = scripted("+OK\r\n+OK 22 octets\r\nSubject: a\r\n\r\n..b\r\n.\r\n").await;
        let raw = session.retrieve(1).await.unwrap();
        assert_eq!(
            (raw, sent(&session)),
            (b"Subject: a\r\n\r\n.b\r\n".to_vec(), "RETR 1\r\n".to_owned())
        );
    }

    #[tokio::test]
    async fn delete_and_quit_send_dele_and_quit() {
        let mut session = scripted("+OK\r\n+OK\r\n+OK\r\n").await;
        session.delete(3).await.unwrap();
        session.quit().await.unwrap();
        assert_eq!(sent(&session), "DELE 3\r\nQUIT\r\n");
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

    const TRANSCRIPT: &[u8] =
        b"+OK ready <1.2@host>\r\n-ERR no\r\n+OK\r\n+OK\r\n+OK\r\nLOGIN-DELAY 60\r\n.\r\n\
        +OK\r\n1 a\r\n2 b\r\n.\r\n+OK\r\n1 20\r\n2 30\r\n.\r\n\
        +OK\r\nSubject: one\r\n\r\n..x\r\n.\r\n+OK\r\n+OK\r\nSubject: two\r\n\r\nbody\r\n.\r\n+OK\r\n+OK\r\n";

    #[tokio::test]
    async fn the_fuzz_transcript_is_a_valid_session() {
        run_session(TRANSCRIPT).await.unwrap();
    }

    /// Fuzzes the response parser: mutated and random server output must end every session in
    /// `Ok` or an error, never a panic or a hang. Deterministic, so a failure reproduces.
    #[tokio::test]
    async fn fuzzed_server_output_never_panics() {
        let mut random = Xorshift(0x9e37_79b9_7f4a_7c15);
        let tokens: [&[u8]; 8] = [
            b"\r\n",
            b".\r\n",
            b"+OK ",
            b"-ERR [IN-USE] ",
            b"..",
            b"\n",
            b"4294967296 x\r\n",
            b"\xff\xfe",
        ];
        for _ in 0..20_000 {
            let mut input = TRANSCRIPT.to_vec();
            for _ in 0..=random.below(8) {
                let at = random.below(input.len() + 1);
                match random.below(5) {
                    0 if at < input.len() => input[at] = random.step() as u8,
                    1 => input.truncate(at),
                    2 => {
                        let end = (at + random.below(16)).min(input.len());
                        input.drain(at..end);
                    }
                    3 => {
                        let token = tokens[random.below(tokens.len())];
                        input.splice(at..at, token.iter().copied());
                    }
                    _ => {
                        let noise: Vec<u8> = (0..random.below(32)).map(|_| random.step() as u8).collect();
                        input.splice(at..at, noise);
                    }
                }
            }
            let _ = run_session(&input).await;
        }
    }

    struct Xorshift(u64);

    impl Xorshift {
        fn step(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.step() % n.max(1) as u64) as usize
        }
    }
}
