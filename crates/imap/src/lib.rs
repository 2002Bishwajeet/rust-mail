//! [`engine::ImapSession`] over `io-imap` and rustls (ADR-0002).
//!
//! `io-imap` is sans-I/O: every command is a coroutine asking for tags, reads and writes.
//! [`Session`] answers them from a tokio TLS socket.

mod convert;

use std::fmt::Display;
use std::io;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use engine::{
    Error, FlagUpdate, Flags, IdleEvent, ImapSession, Mailbox, MessageSummary, ModSeq, Result, StoreMode,
    SyncState, Uid, UidRange, UidValidity,
};
use io_imap::client::{ImapClientAsync, ImapClientError};
use io_imap::codec::fragmentizer::Fragmentizer;
use io_imap::coroutine::{ImapCoroutine, ImapCoroutineState, ImapYield};
use io_imap::rfc2177::idle::{ImapIdle, ImapIdleError, ImapIdleOptions, ImapIdleYield};
use io_imap::rfc3501::append::ImapMessageAppendOptions;
use io_imap::rfc3501::fetch::ImapMessageFetchOptions;
use io_imap::rfc3501::login::ImapLoginOptions;
use io_imap::rfc3501::search::ImapMessageSearchOptions;
use io_imap::rfc3501::select::ImapMailboxSelectOptions;
use io_imap::rfc3501::store::{ImapMessageStoreOptions, ImapMessageStoreSilent};
use io_imap::rfc6851::r#move::ImapMessageMoveOptions;
use io_imap::types::command::{FetchModifier, SelectParameter};
use io_imap::types::core::{AString, Atom, TagGenerator, Vec1};
use io_imap::types::extensions::enable::CapabilityEnable;
use io_imap::types::fetch::{MacroOrMessageDataItemNames, MessageDataItem, MessageDataItemName, Section};
use io_imap::types::flag::StoreType;
use io_imap::types::mailbox::Mailbox as ImapMailbox;
use io_imap::types::response::{Capability, StatusKind};
use io_imap::types::search::SearchKey;
use io_imap::types::sequence::{SeqOrUid, Sequence, SequenceSet};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::convert::Fetched;

const READ_BUFFER: usize = 16 * 1024;
/// Largest single response line plus literal; bounds what a body chunk may ask for.
const MAX_RESPONSE: u32 = 100 * 1024 * 1024;

/// One IMAP connection over implicit TLS.
pub struct Session {
    conn: Connection,
    capabilities: Vec<Capability<'static>>,
}

struct Connection {
    stream: TlsStream<TcpStream>,
    fragmentizer: Fragmentizer,
    tags: TagGenerator,
}

impl Session {
    /// Connects with TLS from the first byte (port 993) and reads the greeting.
    pub async fn connect(host: &str, port: u16, tls: Arc<ClientConfig>) -> Result<Self> {
        let server_name = ServerName::try_from(host.to_owned()).map_err(|e| Error::Network(e.to_string()))?;
        let tcp = TcpStream::connect((host, port)).await.map_err(network)?;
        // A synchronising literal is written in pieces after the server's continuation; with
        // Nagle on, the last piece waits for a delayed ACK (~40 ms per APPEND on Linux).
        tcp.set_nodelay(true).map_err(network)?;
        let stream = TlsConnector::from(tls)
            .connect(server_name, tcp)
            .await
            .map_err(network)?;
        let mut conn = Connection {
            stream,
            fragmentizer: Fragmentizer::new(MAX_RESPONSE),
            tags: TagGenerator::new(),
        };
        let greeting = conn.greeting().await.map_err(error)?;
        Ok(Self {
            conn,
            capabilities: greeting.capability,
        })
    }

    /// SELECT with QRESYNC (RFC 7162 §3.2.5): the mailbox state plus the UIDs expunged since
    /// `modseq`, which the server reports as VANISHED (EARLIER). Needs a prior [`login`]
    /// on a server offering QRESYNC; a changed UIDVALIDITY reports no UIDs.
    ///
    /// [`login`]: ImapSession::login
    pub async fn select_qresync(
        &mut self,
        mailbox: &str,
        uid_validity: UidValidity,
        modseq: ModSeq,
    ) -> Result<(SyncState, Vec<Uid>)> {
        let known = NonZeroU32::new(uid_validity.get()).unwrap_or(NonZeroU32::MIN);
        let data = self
            .conn
            .select_qresync(mailbox_arg(mailbox)?, known, modseq.get(), &self.capabilities)
            .await
            .map_err(|e| select_error(e, mailbox))?
            .data;
        let vanished = data
            .vanished_earlier
            .iter()
            .flat_map(|range| range.start().get()..=range.end().get())
            .filter_map(Uid::new)
            .collect();
        Ok((convert::sync_state(&data)?, vanished))
    }

    fn condstore(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| matches!(c, Capability::CondStore | Capability::QResync))
    }

    async fn fetch(
        &mut self,
        set: SequenceSet,
        items: Vec<MessageDataItemName<'static>>,
        modifiers: Vec<FetchModifier>,
    ) -> Result<Vec<Vec1<MessageDataItem<'static>>>> {
        let opts = ImapMessageFetchOptions { uid: true, modifiers };
        let items = MacroOrMessageDataItemNames::MessageDataItemNames(items);
        let out = self.conn.fetch(set, items, opts).await.map_err(error)?;
        Ok(out.data.into_values().collect())
    }
}

impl ImapSession for Session {
    async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        let opts = ImapLoginOptions {
            ensure_capabilities: true,
            auto_id: None,
        };
        let capabilities =
            self.conn
                .login(username, password, opts)
                .await
                .map_err(|e| match refused(&e) {
                    true => Error::Auth(e.to_string()),
                    false => error(e),
                })?;
        self.capabilities = capabilities;
        if self.capabilities.contains(&Capability::QResync) {
            let qresync = Atom::try_from("QRESYNC").map_err(invalid)?;
            let enabled = self
                .conn
                .enable(Vec1::from(CapabilityEnable::from(qresync)))
                .await
                .map_err(error)?
                .unwrap_or_default();
            if !enabled
                .iter()
                .any(|c| c.to_string().eq_ignore_ascii_case("QRESYNC"))
            {
                self.capabilities.retain(|c| *c != Capability::QResync);
            }
        }
        Ok(())
    }

    async fn list_mailboxes(&mut self) -> Result<Vec<Mailbox>> {
        let reference = ImapMailbox::try_from("").map_err(invalid)?;
        let pattern = "*".try_into().map_err(invalid)?;
        let listing = self.conn.list(reference, pattern).await.map_err(error)?.data;
        Ok(listing
            .iter()
            .map(|(name, delimiter, attributes)| convert::mailbox(name, delimiter.as_ref(), attributes))
            .collect())
    }

    async fn select(&mut self, mailbox: &str) -> Result<SyncState> {
        let parameters = match self.condstore() {
            true => vec![SelectParameter::CondStore],
            false => Vec::new(),
        };
        let data = self
            .conn
            .select(mailbox_arg(mailbox)?, ImapMailboxSelectOptions { parameters })
            .await
            .map_err(|e| select_error(e, mailbox))?
            .data;
        convert::sync_state(&data)
    }

    async fn fetch_summaries(&mut self, uids: UidRange) -> Result<Vec<MessageSummary>> {
        let references = AString::try_from("REFERENCES").map_err(invalid)?;
        let mut items = vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Flags,
            MessageDataItemName::Envelope,
            MessageDataItemName::BodyExt {
                section: Some(Section::HeaderFields(None, Vec1::from(references))),
                partial: None,
                peek: true,
            },
        ];
        if self.condstore() {
            items.push(MessageDataItemName::ModSeq);
        }
        let fetched = self.fetch(convert::uid_range(uids), items, Vec::new()).await?;
        let mut summaries: Vec<MessageSummary> = fetched
            .iter()
            .filter_map(|items| Fetched::new(items.as_ref()).summary())
            .filter(|summary| uids.contains(summary.uid))
            .collect();
        summaries.sort_by_key(|summary| summary.uid);
        Ok(summaries)
    }

    async fn fetch_flags_changed_since(&mut self, modseq: ModSeq) -> Result<Vec<FlagUpdate>> {
        if !self.condstore() {
            return Err(Error::Protocol("server lacks CONDSTORE".into()));
        }
        let since = NonZeroU64::new(modseq.get()).unwrap_or(NonZeroU64::MIN);
        let all = Sequence::Range(SeqOrUid::Value(NonZeroU32::MIN), SeqOrUid::Asterisk).into();
        let items = vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Flags,
            MessageDataItemName::ModSeq,
        ];
        let fetched = self
            .fetch(all, items, vec![FetchModifier::ChangedSince(since)])
            .await?;
        let mut updates: Vec<FlagUpdate> = fetched
            .iter()
            .filter_map(|items| Fetched::new(items.as_ref()).flag_update())
            .collect();
        updates.sort_by_key(|update| update.uid);
        Ok(updates)
    }

    async fn list_uids(&mut self) -> Result<Vec<Uid>> {
        let opts = ImapMessageSearchOptions { uid: true };
        let found = self
            .conn
            .search(Vec1::from(SearchKey::All), opts)
            .await
            .map_err(error)?
            .data;
        let mut uids: Vec<Uid> = found.into_iter().filter_map(|n| Uid::new(n.get())).collect();
        uids.sort();
        Ok(uids)
    }

    async fn fetch_body_chunk(&mut self, uid: Uid, offset: u64, max_len: u32) -> Result<Vec<u8>> {
        let offset = u32::try_from(offset)
            .map_err(|_| Error::Protocol("IMAP partial fetch offsets stop at 4 GiB".into()))?;
        let Some(len) = NonZeroU32::new(max_len) else {
            return Ok(Vec::new());
        };
        let set = convert::uid_set(&[uid]).ok_or_else(|| Error::NotFound(uid_label(uid)))?;
        let items = vec![
            MessageDataItemName::Uid,
            MessageDataItemName::BodyExt {
                section: None,
                partial: Some((offset, len)),
                peek: true,
            },
        ];
        let fetched = self.fetch(set, items, Vec::new()).await?;
        fetched
            .iter()
            .map(|items| Fetched::new(items.as_ref()))
            .find(|f| f.uid == Some(uid))
            .and_then(|f| f.body.map(<[u8]>::to_vec))
            .ok_or_else(|| Error::NotFound(uid_label(uid)))
    }

    async fn store_flags(&mut self, uids: &[Uid], mode: StoreMode, flags: &Flags) -> Result<()> {
        let Some(set) = convert::uid_set(uids) else {
            return Ok(());
        };
        let kind = match mode {
            StoreMode::Add => StoreType::Add,
            StoreMode::Remove => StoreType::Remove,
            StoreMode::Replace => StoreType::Replace,
        };
        let opts = ImapMessageStoreOptions { uid: true };
        let store = ImapMessageStoreSilent::new(set, kind, convert::imap_flags(flags)?, opts);
        self.conn.run(store).await.map_err(error)
    }

    async fn move_messages(&mut self, uids: &[Uid], to: &str) -> Result<()> {
        let Some(set) = convert::uid_set(uids) else {
            return Ok(());
        };
        let opts = ImapMessageMoveOptions { uid: true };
        self.conn
            .r#move(set, mailbox_arg(to)?, opts)
            .await
            .map_err(error)?;
        Ok(())
    }

    async fn expunge(&mut self, uids: &[Uid]) -> Result<()> {
        let Some(set) = convert::uid_set(uids) else {
            return Ok(());
        };
        self.conn.uid_expunge(set).await.map_err(error)?;
        Ok(())
    }

    async fn append(&mut self, mailbox: &str, message: &[u8], flags: &Flags) -> Result<Option<Uid>> {
        let opts = ImapMessageAppendOptions {
            flags: convert::imap_flags(flags)?,
            date: None,
            non_sync: false,
        };
        let (_, appended) = self
            .conn
            .append(mailbox_arg(mailbox)?, message, opts)
            .await
            .map_err(|e| select_error(e, mailbox))?;
        Ok(appended.and_then(|(_, uid)| Uid::new(uid)))
    }

    async fn idle(&mut self, timeout: Duration) -> Result<IdleEvent> {
        match self.conn.idle(timeout).await? {
            true => Ok(IdleEvent::Changed),
            false => Ok(IdleEvent::TimedOut),
        }
    }
}

impl Connection {
    /// Answers `coroutine`'s tag, read and write requests until it completes. With `idle`,
    /// a read still pending at the deadline, or mailbox data arriving, raises the flag so the
    /// IDLE coroutine sends DONE; the returned bool says whether mailbox data arrived.
    async fn drive<C>(
        &mut self,
        mut coroutine: C,
        idle: Option<(&AtomicBool, Instant)>,
    ) -> io::Result<(C::Return, bool)>
    where
        C: ImapCoroutine + Send,
        C::Yield: Into<ImapIdleYield>,
    {
        let mut buf = vec![0; READ_BUFFER];
        let mut changed = false;
        let mut arg: Option<&[u8]> = None;
        let mut tag;
        loop {
            let step = match coroutine.resume(&mut self.fragmentizer, arg.take()) {
                ImapCoroutineState::Complete(output) => return Ok((output, changed)),
                ImapCoroutineState::Yielded(step) => step.into(),
            };
            match step {
                ImapIdleYield::WantsTag => {
                    tag = self.tags.generate();
                    arg = Some(tag.as_ref().as_bytes());
                }
                ImapIdleYield::WantsWrite(bytes) => {
                    self.stream.write_all(&bytes).await?;
                    self.stream.flush().await?;
                    arg = None;
                }
                ImapIdleYield::WantsRead => {
                    let read = self.stream.read(&mut buf);
                    let n = match idle {
                        Some((done, deadline)) if !done.load(Ordering::Relaxed) => {
                            match tokio::time::timeout_at(deadline, read).await {
                                Ok(n) => n?,
                                Err(_) => {
                                    done.store(true, Ordering::Relaxed);
                                    arg = None;
                                    continue;
                                }
                            }
                        }
                        _ => read.await?,
                    };
                    if n == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    arg = Some(&buf[..n]);
                }
                ImapIdleYield::Event(event) => {
                    if !event.data.is_empty() {
                        changed = true;
                        if let Some((done, _)) = idle {
                            done.store(true, Ordering::Relaxed);
                        }
                    }
                    arg = None;
                }
            }
        }
    }

    /// IDLE (RFC 2177) until the selected mailbox reports a change or `timeout` passes.
    async fn idle(&mut self, timeout: Duration) -> Result<bool> {
        let done = Arc::new(AtomicBool::new(false));
        let opts = ImapIdleOptions {
            timeout: Some(timeout),
        };
        let coroutine = ImapIdle::new(done.clone(), opts);
        let deadline = Instant::now() + timeout;
        let (output, changed) = self
            .drive(coroutine, Some((&done, deadline)))
            .await
            .map_err(network)?;
        output.map_err(|e| match e {
            ImapIdleError::Bye(_) | ImapIdleError::Eof => Error::Network(e.to_string()),
            _ => invalid(e),
        })?;
        Ok(changed)
    }
}

impl ImapClientAsync for Connection {
    async fn run<C, T, E>(&mut self, coroutine: C) -> std::result::Result<T, ImapClientError>
    where
        C: ImapCoroutine<Yield = ImapYield, Return = std::result::Result<T, E>> + Send,
        T: Send,
        E: Send,
        ImapClientError: From<E>,
    {
        let (output, _) = self.drive(coroutine, None).await?;
        Ok(output?)
    }
}

fn invalid(err: impl Display) -> Error {
    Error::Protocol(err.to_string())
}

fn mailbox_arg(name: &str) -> Result<ImapMailbox<'static>> {
    ImapMailbox::try_from(name.to_owned()).map_err(|e| Error::Protocol(format!("mailbox name {name:?}: {e}")))
}

fn uid_label(uid: Uid) -> String {
    format!("UID {}", uid.get())
}

fn refused(err: &ImapClientError) -> bool {
    err.status().is_some_and(|status| status.kind == StatusKind::No)
}

fn select_error(err: ImapClientError, mailbox: &str) -> Error {
    match refused(&err) {
        true => Error::NotFound(format!("{mailbox}: {err}")),
        false => error(err),
    }
}

fn error(err: ImapClientError) -> Error {
    match err.is_connection_lost() {
        true => Error::Network(err.to_string()),
        false => Error::Protocol(err.to_string()),
    }
}

fn network(err: io::Error) -> Error {
    Error::Network(err.to_string())
}
