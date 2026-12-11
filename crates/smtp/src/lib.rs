//! SMTP submission with `lettre` over rustls (ADR-0002), and building outgoing mail with the
//! mime crate.

use engine::{Address, Error, Outgoing, Result, TlsMode, Transport};
use lettre::address::Envelope;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters, TlsParametersBuilder};
use lettre::{AsyncSmtpTransport, AsyncTransport, Tokio1Executor};
use mail_mime::{Draft, build_message};

/// Where and as whom to submit mail. The password lives in the OS keyring, never here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpServer {
    pub host: String,
    pub port: u16,
    pub tls: TlsMode,
    pub username: String,
}

/// An SMTP submission client. It opens a connection per message and keeps none open.
pub struct Smtp(AsyncSmtpTransport<Tokio1Executor>);

impl Smtp {
    /// Logs in with `password` (an app password), trusting certificates that chain to the
    /// Mozilla root store.
    pub fn new(server: &SmtpServer, password: &str) -> Result<Self> {
        Self::build(server, password, TlsParameters::builder(server.host.clone()))
    }

    /// Skips certificate checks. Only for the local test fixture's self-signed certificate.
    #[cfg(feature = "testing")]
    pub fn accepting_any_certificate(server: &SmtpServer, password: &str) -> Result<Self> {
        let tls = TlsParameters::builder(server.host.clone())
            .dangerous_accept_invalid_certs(true)
            .dangerous_accept_invalid_hostnames(true);
        Self::build(server, password, tls)
    }

    fn build(server: &SmtpServer, password: &str, tls: TlsParametersBuilder) -> Result<Self> {
        let tls = tls.build_rustls().map_err(|e| Error::Protocol(e.to_string()))?;
        let tls = match server.tls {
            TlsMode::Implicit => Tls::Wrapper(tls),
            TlsMode::StartTls => Tls::Required(tls),
            TlsMode::Plain => Tls::None,
        };
        let transport = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&server.host)
            .port(server.port)
            .tls(tls)
            .credentials(Credentials::new(server.username.clone(), password.to_owned()))
            .build();
        Ok(Self(transport))
    }
}

impl Transport for Smtp {
    async fn send(&mut self, message: &Outgoing) -> Result<()> {
        let envelope = envelope(message)?;
        self.0
            .send_raw(&envelope, &message.message)
            .await
            .map(drop)
            .map_err(engine_error)
    }
}

/// `draft` built into RFC 5322 bytes, addressed to its To and Cc and to `bcc`, who receive it
/// without appearing in it.
pub fn outgoing(draft: &Draft, bcc: &[Address]) -> Outgoing {
    Outgoing {
        from: draft.from.email.clone(),
        recipients: draft
            .to
            .iter()
            .chain(&draft.cc)
            .chain(bcc)
            .map(|a| a.email.clone())
            .collect(),
        message: build_message(draft),
    }
}

/// Whether the provider behind `smtp_host` files submitted mail in Sent itself, in which case
/// appending a copy would duplicate it.
pub fn server_saves_sent(smtp_host: &str) -> bool {
    // Gmail and Outlook.com / Microsoft 365 copy SMTP submissions to Sent.
    const SAVING: [&str; 4] = [
        "smtp.gmail.com",
        "smtp.googlemail.com",
        "smtp.office365.com",
        "smtp-mail.outlook.com",
    ];
    let host = smtp_host.trim_end_matches('.');
    SAVING.iter().any(|h| h.eq_ignore_ascii_case(host))
}

fn envelope(message: &Outgoing) -> Result<Envelope> {
    let parse = |address: &str| {
        address
            .parse::<lettre::Address>()
            .map_err(|e| Error::Rejected(format!("{address}: {e}")))
    };
    let recipients = message
        .recipients
        .iter()
        .map(|r| parse(r))
        .collect::<Result<Vec<_>>>()?;
    Envelope::new(Some(parse(&message.from)?), recipients).map_err(|e| Error::Rejected(e.to_string()))
}

/// RFC 5321 §4.2.1: 4yz replies are transient and 5yz permanent; 530, 534 and 535 refuse the
/// login (RFC 4954 §6). 421 closes the connection (RFC 5321 §3.8) and 454 is a temporary
/// login or TLS failure (RFC 4954 §6, RFC 3207 §4), so neither is about the message: the
/// server is busy when its words say so, or when a 421 carries an X.7 policy code (RFC 3463
/// §3.8), as Gmail's `421 4.7.0 Try again later, closing connection` does, and else the
/// connection failed. Any other transient reply, X.7 or not, turns away only this message, as
/// greylisting's `450 4.7.1` does.
fn engine_error(error: lettre::transport::smtp::Error) -> Error {
    let reply = error.to_string();
    match error.status().map(u16::from) {
        Some(530 | 534 | 535) => Error::Auth(reply),
        _ if error.is_permanent() => Error::Rejected(reply),
        Some(status @ (421 | 454)) => {
            engine::server_busy(&reply).unwrap_or_else(|| match status == 421 && reply.contains(" 4.7.") {
                true => Error::Busy {
                    reason: reply,
                    wait: None,
                },
                false => Error::Network(reply),
            })
        }
        _ if error.is_transient() => Error::Deferred(reply),
        _ if error.is_client() || error.is_response() || error.is_tls() || failed_tls(&error) => {
            Error::Protocol(reply)
        }
        _ => Error::Network(reply),
    }
}

/// A refused certificate or a garbled handshake, which lettre reports as a connection error.
/// rustls surfaces these as `InvalidData`; retrying won't fix them.
fn failed_tls(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut source = error.source();
    while let Some(cause) = source {
        if cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::InvalidData)
        {
            return true;
        }
        source = cause.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;

    use mail_mime::{NewAttachment, parse};

    use super::*;

    fn addr(email: &str) -> Address {
        Address {
            name: None,
            email: email.to_owned(),
        }
    }

    fn draft() -> Draft {
        Draft {
            from: addr("ada@example.org"),
            to: vec![addr("bob@example.org")],
            cc: vec![addr("cy@example.org")],
            subject: "Engines".into(),
            text: "Notes attached.\n".into(),
            signature: String::new(),
            quoted: String::new(),
            in_reply_to: None,
            references: Vec::new(),
            reply_to: None,
            attachments: vec![NewAttachment {
                name: "notes.txt".into(),
                content_type: "text/plain".into(),
                data: b"G".to_vec(),
            }],
        }
    }

    fn server(port: u16) -> SmtpServer {
        SmtpServer {
            host: "127.0.0.1".into(),
            port,
            tls: TlsMode::Plain,
            username: "ada@example.org".into(),
        }
    }

    /// What a scripted SMTP server saw: every command line, and the DATA payload.
    #[derive(Debug, Default)]
    struct Session {
        commands: Vec<String>,
        data: String,
    }

    /// Serves one SMTP session on a free port, answering a command that starts with one of
    /// `replies`' verbs with that reply, and any other with `250 OK`.
    fn scripted(replies: &[(&str, &str)]) -> (u16, mpsc::Receiver<Session>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let replies: Vec<(String, String)> = replies
            .iter()
            .map(|(verb, reply)| ((*verb).to_owned(), (*reply).to_owned()))
            .collect();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let _ = tx.send(serve(stream, &replies));
        });
        (port, rx)
    }

    fn serve(stream: TcpStream, replies: &[(String, String)]) -> Session {
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        let mut session = Session::default();
        let mut say = |line: &str| writer.write_all(format!("{line}\r\n").as_bytes());
        say("220 test ESMTP").unwrap();
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            let command = line.trim_end().to_owned();
            line.clear();
            session.commands.push(command.clone());
            let scripted = replies
                .iter()
                .find(|(verb, _)| command.starts_with(verb.as_str()));
            let reply = match (scripted, command.as_str()) {
                (Some((_, reply)), _) => reply.clone(),
                (None, c) if c.starts_with("EHLO") => "250-test\r\n250 AUTH PLAIN LOGIN".into(),
                (None, "DATA") => {
                    say("354 go ahead").unwrap();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 && line != ".\r\n" {
                        session.data.push_str(&line);
                        line.clear();
                    }
                    line.clear();
                    "250 queued".into()
                }
                (None, "QUIT") => {
                    say("221 bye").unwrap();
                    break;
                }
                (None, c) if c.starts_with("AUTH") => "235 ok".into(),
                (None, _) => "250 OK".into(),
            };
            if say(&reply).is_err() {
                break;
            }
        }
        session
    }

    async fn send_to(port: u16, message: &Outgoing) -> Result<()> {
        Smtp::new(&server(port), "app-password")?.send(message).await
    }

    #[tokio::test]
    async fn sends_to_every_recipient_including_bcc() {
        let (port, seen) = scripted(&[]);
        send_to(port, &outgoing(&draft(), &[addr("eve@example.org")]))
            .await
            .unwrap();
        let rcpt: Vec<String> = seen
            .recv()
            .unwrap()
            .commands
            .into_iter()
            .filter(|c| c.starts_with("RCPT"))
            .collect();
        assert_eq!(
            rcpt,
            [
                "RCPT TO:<bob@example.org>",
                "RCPT TO:<cy@example.org>",
                "RCPT TO:<eve@example.org>"
            ]
        );
    }

    #[tokio::test]
    async fn logs_in_with_the_app_password() {
        let (port, seen) = scripted(&[]);
        send_to(port, &outgoing(&draft(), &[])).await.unwrap();
        let commands = seen.recv().unwrap().commands;
        let plain = "AUTH PLAIN AGFkYUBleGFtcGxlLm9yZwBhcHAtcGFzc3dvcmQ=";
        assert!(commands.iter().any(|c| c == plain), "{commands:?}");
    }

    #[tokio::test]
    async fn bcc_is_not_in_the_message() {
        let (port, seen) = scripted(&[]);
        send_to(port, &outgoing(&draft(), &[addr("eve@example.org")]))
            .await
            .unwrap();
        assert!(!seen.recv().unwrap().data.contains("eve@"));
    }

    #[test]
    fn outgoing_message_carries_the_draft() {
        let parsed = parse(&outgoing(&draft(), &[]).message);
        assert_eq!(
            (
                parsed.envelope.subject.as_deref(),
                parsed.attachments[0].name.as_deref()
            ),
            (Some("Engines"), Some("notes.txt"))
        );
    }

    #[tokio::test]
    async fn refused_login_is_an_auth_error() {
        let (port, _seen) = scripted(&[("AUTH", "535 5.7.8 bad credentials")]);
        let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
        assert!(matches!(err, Error::Auth(_)), "{err:?}");
    }

    #[tokio::test]
    async fn refused_recipient_is_rejected() {
        let (port, _seen) = scripted(&[("RCPT", "550 5.1.1 no such user")]);
        let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
        assert!(matches!(err, Error::Rejected(_)), "{err:?}");
    }

    #[tokio::test]
    async fn transient_reply_defers_the_message() {
        let (port, _seen) = scripted(&[("RCPT", "452 4.5.3 too many recipients")]);
        let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
        assert!(matches!(err, Error::Deferred(_)), "{err:?}");
    }

    #[tokio::test]
    async fn closing_connection_is_a_network_error() {
        let (port, _seen) = scripted(&[("MAIL", "421 4.3.2 shutting down")]);
        let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
    }

    #[tokio::test]
    async fn too_many_connections_is_not_a_network_error() {
        let (port, _seen) = scripted(&[("MAIL", "421 4.7.0 Too many concurrent SMTP connections")]);
        let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
        assert!(matches!(err, Error::TooManyConnections(_)), "{err:?}");
    }

    #[tokio::test]
    async fn throttling_is_a_busy_server() {
        for reply in [
            "421 4.7.0 Try again later, closing connection.",
            "454 4.7.0 Too many login attempts, please try again later.",
        ] {
            let (port, _seen) = scripted(&[("MAIL", reply)]);
            let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
            assert!(matches!(err, Error::Busy { wait: None, .. }), "{reply}: {err:?}");
        }
    }

    #[tokio::test]
    async fn a_policy_refusal_of_one_message_defers_only_that_message() {
        for (verb, reply) in [
            (
                "RCPT",
                "450 4.7.1 <bob@example.org>: Recipient address rejected: Greylisted",
            ),
            ("MAIL", "450 4.7.1 Error: too much mail from 192.0.2.7"),
        ] {
            let (port, _seen) = scripted(&[(verb, reply)]);
            let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
            assert!(matches!(err, Error::Deferred(_)), "{reply}: {err:?}");
        }
    }

    #[tokio::test]
    async fn tls_unavailable_on_the_server_is_a_network_error() {
        let (port, _seen) = scripted(&[("MAIL", "454 4.7.0 TLS not available due to local problem")]);
        let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
    }

    #[tokio::test]
    async fn starttls_missing_from_ehlo_never_sends_the_password() {
        let (port, seen) = scripted(&[("EHLO", "250-test\r\n250 AUTH PLAIN LOGIN")]);
        let server = SmtpServer {
            tls: TlsMode::StartTls,
            ..server(port)
        };
        let result = Smtp::new(&server, "app-password")
            .unwrap()
            .send(&outgoing(&draft(), &[]))
            .await;
        let commands = seen.recv().unwrap().commands;
        assert!(result.is_err(), "{result:?}");
        assert!(!commands.iter().any(|c| c.starts_with("AUTH")), "{commands:?}");
    }

    #[tokio::test]
    async fn unreachable_server_is_a_network_error() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let err = send_to(port, &outgoing(&draft(), &[])).await.unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
    }

    #[tokio::test]
    async fn failed_tls_handshake_is_a_protocol_error() {
        let (port, _seen) = scripted(&[]);
        let server = SmtpServer {
            tls: TlsMode::Implicit,
            ..server(port)
        };
        let err = Smtp::new(&server, "app-password")
            .unwrap()
            .send(&outgoing(&draft(), &[]))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
    }

    #[tokio::test]
    async fn invalid_address_is_rejected_before_connecting() {
        let mut message = outgoing(&draft(), &[]);
        message.recipients.push("not an address".into());
        let err = send_to(1, &message).await.unwrap_err();
        assert!(matches!(err, Error::Rejected(_)), "{err:?}");
    }

    #[test]
    fn gmail_saves_sent_mail_itself() {
        assert!(server_saves_sent("SMTP.gmail.com."));
    }

    #[test]
    fn other_servers_need_a_sent_copy() {
        assert!(!server_saves_sent("mail.example.org"));
    }
}
