//! Reading POP3 responses (RFC 1939 §3) with every length bounded, since the server is not
//! trusted.

use std::time::Duration;

use engine::{Error, Result};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::time::timeout;

/// How long the server has to send the next part of an answer before the connection counts as
/// dead.
const ANSWER_TIME: Duration = Duration::from_secs(60);
/// Longest status or listing line. RFC 2449 §4 allows 512 octets; some servers send more.
const MAX_LINE: usize = 4096;

/// A status line (RFC 1939 §3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reply {
    Ok(String),
    /// `-ERR`, with the text after it, which may start with a response code (RFC 2449 §8).
    Err(String),
}

impl Reply {
    /// The text of `+OK`; a `-ERR` becomes the error its response code names.
    pub(crate) fn ok(self) -> Result<String> {
        match self {
            Reply::Ok(text) => Ok(text),
            Reply::Err(text) => Err(refusal(text)),
        }
    }
}

/// The error a `-ERR` with `text` stands for: `[IN-USE]`, `[LOGIN-DELAY]` and `[SYS/TEMP]` ask
/// to come back later (RFC 2449 §8.1, RFC 3206 §4), `[AUTH]` refuses the credentials.
pub(crate) fn refusal(text: String) -> Error {
    match code(&text) {
        Some("IN-USE" | "LOGIN-DELAY" | "SYS/TEMP") => Error::Deferred(text),
        Some("AUTH") => Error::Auth(text),
        _ => Error::Protocol(text),
    }
}

fn code(text: &str) -> Option<&str> {
    let (code, _) = text.strip_prefix('[')?.split_once(']')?;
    Some(code)
}

/// A line that is neither `+OK` nor `-ERR` leaves no way to tell where the server's answer ends,
/// so the connection is as good as lost.
pub(crate) fn status(line: &[u8]) -> Result<Reply> {
    let line = String::from_utf8_lossy(trim_end(line));
    let (word, text) = line.split_once(' ').unwrap_or((&line, ""));
    match word {
        "+OK" => Ok(Reply::Ok(text.to_owned())),
        "-ERR" => Ok(Reply::Err(text.to_owned())),
        _ => Err(Error::Network(format!(
            "the POP3 server is out of step, it answered {line:?}"
        ))),
    }
}

/// `n unique-id` from a UIDL listing; the unique-id is printable ASCII (RFC 1939 §7).
pub(crate) fn unique_id_line(line: &[u8]) -> Result<(u32, String)> {
    let parsed = std::str::from_utf8(trim_end(line)).ok().and_then(|text| {
        let (number, arg) = text.split_once(' ')?;
        let arg = arg.trim();
        let printable = !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_graphic());
        let number = message_number(number)?;
        printable.then(|| (number, arg.to_owned()))
    });
    parsed.ok_or_else(|| not_a_listing(line))
}

/// `n size` from a LIST scan listing. Whatever follows the size is ignored: RFC 1939 §5 makes
/// no requirement on it.
pub(crate) fn scan_line(line: &[u8]) -> Result<(u32, u64)> {
    let parsed = std::str::from_utf8(trim_end(line)).ok().and_then(|text| {
        let mut words = text.split_ascii_whitespace();
        let number = message_number(words.next()?)?;
        Some((number, words.next()?.parse().ok()?))
    });
    parsed.ok_or_else(|| not_a_listing(line))
}

fn message_number(text: &str) -> Option<u32> {
    text.parse().ok().filter(|&n| n > 0)
}

fn not_a_listing(line: &[u8]) -> Error {
    Error::Protocol(format!(
        "not a POP3 listing line: {:?}",
        String::from_utf8_lossy(line)
    ))
}

/// The APOP timestamp in a greeting, `<...>` with its brackets (RFC 1939 §7).
pub(crate) fn timestamp(greeting: &str) -> Option<&str> {
    let start = greeting.find('<')?;
    let end = start + greeting[start..].find('>')?;
    Some(&greeting[start..=end]).filter(|t| t.contains('@'))
}

/// The LOGIN-DELAY in CAPA lines (RFC 2449 §6.5).
pub(crate) fn login_delay(capabilities: &[u8]) -> Option<Duration> {
    String::from_utf8_lossy(capabilities).lines().find_map(|line| {
        let mut words = line.split_whitespace();
        let name = words.next()?;
        let seconds = words.next()?.parse().ok()?;
        name.eq_ignore_ascii_case("LOGIN-DELAY")
            .then_some(Duration::from_secs(seconds))
    })
}

fn trim_end(line: &[u8]) -> &[u8] {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    line.strip_suffix(b"\r").unwrap_or(line)
}

pub(crate) struct Connection<S> {
    stream: BufReader<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Connection<S> {
    pub(crate) fn new(stream: S) -> Self {
        Self {
            stream: BufReader::new(stream),
        }
    }

    /// The stream, to start TLS on: refused when the server sent more than was asked for, which
    /// a man in the middle could have injected before the handshake (RFC 2595 §4).
    pub(crate) fn into_inner(self) -> Result<S> {
        if !self.stream.buffer().is_empty() {
            return Err(Error::Protocol("data before the TLS handshake".into()));
        }
        Ok(self.stream.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn get_ref(&self) -> &S {
        self.stream.get_ref()
    }

    pub(crate) async fn command(&mut self, command: &str) -> Result<Reply> {
        if command.contains(['\r', '\n']) {
            return Err(Error::Protocol("line break in a POP3 command".into()));
        }
        let line = format!("{command}\r\n");
        self.stream.write_all(line.as_bytes()).await.map_err(network)?;
        self.stream.flush().await.map_err(network)?;
        self.reply().await
    }

    pub(crate) async fn reply(&mut self) -> Result<Reply> {
        let line = self.line(MAX_LINE).await?;
        status(&line.ok_or_else(|| Error::Protocol(format!("POP3 line over {MAX_LINE} octets")))?)
    }

    /// The body of a multi-line response up to its terminating `.` line, unstuffed (RFC 1939
    /// §3). One over `max` octets is an error, but only once all of it is read, so the next
    /// command still gets its own reply.
    pub(crate) async fn multiline(&mut self, max: usize) -> Result<Vec<u8>> {
        let mut body = Some(Vec::new());
        loop {
            let room = body.as_ref().map_or(0, |b: &Vec<u8>| max.saturating_sub(b.len()));
            let line = self.line(room.max(3)).await?;
            if line.as_deref().map(trim_end) == Some(b".") {
                return body.ok_or_else(|| Error::Protocol(format!("POP3 response over {max} octets")));
            }
            body = match (body, line) {
                (Some(mut body), Some(line)) => {
                    body.extend_from_slice(line.strip_prefix(b".").unwrap_or(&line));
                    Some(body).filter(|body| body.len() <= max)
                }
                _ => None,
            };
        }
    }

    /// The next line, or `None` when it is over `max` octets; either way all of it is read.
    async fn line(&mut self, max: usize) -> Result<Option<Vec<u8>>> {
        let mut line = Some(Vec::new());
        loop {
            let buffered = timeout(ANSWER_TIME, self.stream.fill_buf())
                .await
                .map_err(|_| Error::Network("the POP3 server stopped answering".into()))?
                .map_err(network)?;
            if buffered.is_empty() {
                return Err(Error::Network("the POP3 server closed the connection".into()));
            }
            let end = buffered.iter().position(|&b| b == b'\n');
            let taken = end.map_or(buffered.len(), |i| i + 1);
            line = line.filter(|line| line.len() + taken <= max);
            if let Some(line) = &mut line {
                line.extend_from_slice(&buffered[..taken]);
            }
            self.stream.consume(taken);
            if end.is_some() {
                return Ok(line);
            }
        }
    }
}

pub(crate) fn network(error: std::io::Error) -> Error {
    Error::Network(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_status_keeps_its_text() {
        assert_eq!(status(b"+OK 2 320\r\n").unwrap(), Reply::Ok("2 320".into()));
    }

    #[test]
    fn err_status_keeps_its_text() {
        assert_eq!(
            status(b"-ERR no such message\r\n").unwrap(),
            Reply::Err("no such message".into())
        );
    }

    #[test]
    fn a_bare_ok_has_empty_text() {
        assert_eq!(status(b"+OK\r\n").unwrap(), Reply::Ok(String::new()));
    }

    #[test]
    fn anything_else_loses_the_connection() {
        assert!(matches!(status(b"* OK IMAP\r\n"), Err(Error::Network(_))));
    }

    #[test]
    fn in_use_asks_to_come_back_later() {
        assert!(matches!(refusal("[IN-USE] locked".into()), Error::Deferred(_)));
    }

    #[test]
    fn login_delay_asks_to_come_back_later() {
        assert!(matches!(refusal("[LOGIN-DELAY] wait".into()), Error::Deferred(_)));
    }

    #[test]
    fn sys_temp_asks_to_come_back_later() {
        assert!(matches!(refusal("[SYS/TEMP] disk".into()), Error::Deferred(_)));
    }

    #[test]
    fn auth_refuses_the_credentials() {
        assert!(matches!(refusal("[AUTH] bad".into()), Error::Auth(_)));
    }

    #[test]
    fn an_uncoded_refusal_is_a_protocol_error() {
        assert!(matches!(refusal("no".into()), Error::Protocol(_)));
    }

    #[test]
    fn unique_id_lines_have_a_number_and_a_unique_id() {
        assert_eq!(
            unique_id_line(b"3 QhdPYR:00WBw1Ph7x7\r\n").unwrap(),
            (3, "QhdPYR:00WBw1Ph7x7".into())
        );
    }

    #[test]
    fn a_unique_id_line_without_unique_id_is_refused() {
        assert!(unique_id_line(b"3\r\n").is_err());
    }

    #[test]
    fn a_unique_id_with_control_characters_is_refused() {
        assert!(unique_id_line(b"3 a\x01b\r\n").is_err());
    }

    #[test]
    fn message_number_zero_is_refused() {
        assert!(unique_id_line(b"0 abc\r\n").is_err());
        assert!(scan_line(b"0 120\r\n").is_err());
    }

    #[test]
    fn a_negative_message_number_is_refused() {
        assert!(unique_id_line(b"-1 abc\r\n").is_err());
    }

    #[test]
    fn scan_lines_have_a_number_and_a_size() {
        assert_eq!(scan_line(b"2 200\r\n").unwrap(), (2, 200));
    }

    #[test]
    fn whatever_follows_the_size_in_a_scan_line_is_ignored() {
        assert_eq!(scan_line(b"1 120 extra-info here\r\n").unwrap(), (1, 120));
    }

    #[test]
    fn a_scan_line_without_a_numeric_size_is_refused() {
        assert!(scan_line(b"1 big\r\n").is_err());
        assert!(scan_line(b"1\r\n").is_err());
    }

    #[test]
    fn the_apop_timestamp_is_the_bracketed_part_of_the_greeting() {
        let greeting = "POP3 server ready <1896.697170952@dbc.mtview.ca.us>";
        assert_eq!(timestamp(greeting), Some("<1896.697170952@dbc.mtview.ca.us>"));
    }

    #[test]
    fn a_greeting_without_timestamp_offers_no_apop() {
        assert_eq!(timestamp("Stalwart POP3 at your service."), None);
    }

    #[test]
    fn login_delay_is_read_from_capa() {
        assert_eq!(
            login_delay(b"TOP\r\nLOGIN-DELAY 900\r\nUIDL\r\n"),
            Some(Duration::from_secs(900))
        );
    }

    #[test]
    fn no_login_delay_without_the_capability() {
        assert_eq!(login_delay(b"TOP\r\nUIDL\r\n"), None);
    }

    async fn read_multiline(input: &[u8], max: usize) -> Result<Vec<u8>> {
        Connection::new(tokio::io::join(input, tokio::io::sink()))
            .multiline(max)
            .await
    }

    #[tokio::test]
    async fn a_multiline_body_is_unstuffed_and_ends_before_the_dot() {
        let body = read_multiline(b"a\r\n..b\r\n.\r\n+OK next\r\n", 100)
            .await
            .unwrap();
        assert_eq!(body, b"a\r\n.b\r\n");
    }

    #[tokio::test]
    async fn a_multiline_body_over_the_limit_is_refused() {
        let result = read_multiline(b"0123456789\r\n0123456789\r\n.\r\n", 15).await;
        assert!(matches!(result, Err(Error::Protocol(_))));
    }

    #[tokio::test]
    async fn the_reply_after_a_refused_multiline_body_is_still_read() {
        let mut connection = Connection::new(tokio::io::join(
            &b"0123456789\r\n0123456789012345678901234\r\n..\r\n.\r\n+OK next\r\n"[..],
            tokio::io::sink(),
        ));
        let refused = connection.multiline(15).await;
        assert_eq!(
            (refused.is_err(), connection.reply().await.unwrap()),
            (true, Reply::Ok("next".into()))
        );
    }

    #[tokio::test]
    async fn the_reply_after_an_overlong_status_line_is_still_read() {
        let mut long = vec![b'+'; MAX_LINE + 1];
        long.extend_from_slice(b"\r\n-ERR next\r\n");
        let mut connection = Connection::new(tokio::io::join(&long[..], tokio::io::sink()));
        let refused = connection.reply().await;
        assert_eq!(
            (refused.is_err(), connection.reply().await.unwrap()),
            (true, Reply::Err("next".into()))
        );
    }

    #[tokio::test]
    async fn a_closed_connection_is_a_network_error() {
        let result = read_multiline(b"a\r\n", 100).await;
        assert!(matches!(result, Err(Error::Network(_))));
    }

    #[tokio::test]
    async fn an_overlong_status_line_is_refused() {
        let mut long = vec![b'+'; MAX_LINE + 1];
        long.extend_from_slice(b"\r\n");
        let mut connection = Connection::new(tokio::io::join(&long[..], tokio::io::sink()));
        assert!(matches!(connection.reply().await, Err(Error::Protocol(_))));
    }

    #[tokio::test]
    async fn a_command_with_a_line_break_is_never_sent() {
        let mut connection = Connection::new(tokio::io::join(&b"+OK\r\n"[..], Vec::new()));
        let result = connection.command("USER a\r\nDELE 1").await;
        assert_eq!((result.is_err(), connection.get_ref().writer().len()), (true, 0));
    }
}
