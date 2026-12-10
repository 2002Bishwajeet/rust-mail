use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use rustls::{ClientConnection, StreamOwned};

use crate::{Account, HOST, IMAPS_PORT, tls_config};

/// A blocking TLS connection to the fixture, read line by line.
pub struct Connection(BufReader<StreamOwned<ClientConnection, TcpStream>>);

impl Connection {
    /// Connects to `port` on the fixture with a 10 s read timeout.
    pub fn open(port: u16) -> io::Result<Self> {
        let tcp = TcpStream::connect((HOST, port))?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        let name = "localhost".try_into().map_err(io::Error::other)?;
        let tls = ClientConnection::new(tls_config(), name).map_err(io::Error::other)?;
        Ok(Self(BufReader::new(StreamOwned::new(tls, tcp))))
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let stream = self.0.get_mut();
        stream.write_all(bytes)?;
        stream.flush()
    }

    /// Writes `line` followed by CRLF.
    pub fn send(&mut self, line: &str) -> io::Result<()> {
        self.write(format!("{line}\r\n").as_bytes())
    }

    /// The next line without its line ending.
    pub fn line(&mut self) -> io::Result<String> {
        let mut line = Vec::new();
        self.0.read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(String::from_utf8_lossy(&line).trim_end().to_owned())
    }

    fn bytes(&mut self, len: usize) -> io::Result<Vec<u8>> {
        let mut bytes = vec![0; len];
        self.0.read_exact(&mut bytes)?;
        Ok(bytes)
    }
}

/// One untagged response line, with the literals it carried.
pub struct Untagged {
    pub line: String,
    pub literals: Vec<Vec<u8>>,
}

/// A command's untagged responses and its tagged status, e.g. `OK done` or `NO [OVERQUOTA]`.
pub struct Reply {
    pub untagged: Vec<Untagged>,
    pub status: String,
}

/// A blocking IMAP client for checking what the fixture holds.
pub struct Imap {
    conn: Connection,
    tag: u32,
}

impl Imap {
    /// Connects and logs in as `account`. Panics if either fails.
    pub fn login(account: &Account) -> Self {
        let mut conn = Connection::open(IMAPS_PORT).expect("connect to fixture");
        let greeting = conn.line().expect("greeting");
        assert!(greeting.starts_with("* OK"), "{greeting}");
        let mut imap = Self { conn, tag: 0 };
        let login = format!("LOGIN \"{}\" \"{}\"", account.email, account.password);
        let reply = imap.run(&login, None).expect("login");
        assert!(reply.status.starts_with("OK"), "LOGIN: {}", reply.status);
        imap
    }

    /// Runs `command`, sending `literal` after the server's continuation (RFC 9051 §4.3).
    pub fn run(&mut self, command: &str, literal: Option<&[u8]>) -> io::Result<Reply> {
        self.tag += 1;
        let tag = format!("a{} ", self.tag);
        self.conn.send(&format!("{tag}{command}"))?;
        if let Some(literal) = literal {
            let continuation = self.conn.line()?;
            if let Some(status) = continuation.strip_prefix(&tag) {
                return Ok(Reply {
                    untagged: Vec::new(),
                    status: status.to_owned(),
                });
            }
            self.conn.write(&[literal, b"\r\n"].concat())?;
        }
        let mut untagged = Vec::new();
        loop {
            let mut line = self.conn.line()?;
            if let Some(status) = line.strip_prefix(&tag) {
                return Ok(Reply {
                    untagged,
                    status: status.to_owned(),
                });
            }
            let mut literals = Vec::new();
            while let Some(size) = literal_size(&line) {
                literals.push(self.conn.bytes(size)?);
                line.push_str(&self.conn.line()?);
            }
            untagged.push(Untagged { line, literals });
        }
    }
}

/// `N` when `line` ends with the literal marker `{N}` (RFC 9051 §4.3).
fn literal_size(line: &str) -> Option<usize> {
    line.strip_suffix('}')?.rsplit_once('{')?.1.parse().ok()
}
