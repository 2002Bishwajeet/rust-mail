//! [`engine::ImapSession`] over `io-imap` and rustls (ADR-0002).
//!
//! `io-imap` is sans-I/O: every command is a coroutine asking for tags, reads and writes.
//! [`Session`] answers them from a tokio TLS socket.

mod convert;
mod updates;

use std::fmt::Display;
use std::io;
use std::num::{NonZeroU32, NonZeroU64};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use engine::{
    Error, FlagUpdate, Flags, IdleEvent, ImapSession, Mailbox, MessageStructure, MessageSummary, ModSeq,
    Query, Result, Section, StoreMode, SyncState, Uid, UidRange, UidValidity,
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
use io_imap::send::ImapFetchPartial;
use io_imap::types::command::{FetchModifier, SelectParameter};
use io_imap::types::core::{AString, Atom, TagGenerator, Vec1};
use io_imap::types::extensions::enable::CapabilityEnable;
use io_imap::types::fetch::{
    MacroOrMessageDataItemNames, MessageDataItem, MessageDataItemName, Section as ImapSection,
};
use io_imap::types::flag::StoreType;
use io_imap::types::mailbox::Mailbox as ImapMailbox;
use io_imap::types::response::{Capability, StatusKind};
use io_imap::types::search::SearchKey;
use io_imap::types::sequence::{SeqOrUid, Sequence, SequenceSet};
use io_imap::types::status::StatusDataItemName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::convert::{Fetched, SUMMARY_FIELDS};
use crate::updates::Updates;

const READ_BUFFER: usize = 16 * 1024;
/// Largest single response line plus literal; bounds what a body chunk may ask for.
const MAX_RESPONSE: u32 = 100 * 1024 * 1024;
/// How long the server has to complete IDLE after DONE before the connection counts as dead.
const DONE_ANSWER: Duration = Duration::from_secs(10);

/// One IMAP connection, over implicit TLS unless built on another stream.
pub struct Session<S = TlsStream<TcpStream>> {
    conn: Connection<S>,
    capabilities: Vec<Capability<'static>>,
}

type Wake<'a> = Pin<&'a mut (dyn Future<Output = ()> + Send + 'a)>;

struct Idling<'a> {
    done: &'a AtomicBool,
    deadline: Instant,
    wake: Wake<'a>,
}

struct Connection<S> {
    stream: S,
    fragmentizer: Fragmentizer,
    tags: TagGenerator,
    updates: Updates,
    fetching: bool,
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
        Self::start(stream).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Session<S> {
    async fn start(stream: S) -> Result<Self> {
        let mut conn = Connection {
            stream,
            fragmentizer: Fragmentizer::new(MAX_RESPONSE),
            tags: TagGenerator::new(),
            updates: Updates::new(),
            fetching: false,
        };
        let greeting = conn.greeting().await.map_err(error)?;
        Ok(Self {
            conn,
            capabilities: greeting.capability,
        })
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
        self.conn.fetching = true;
        let out = self.conn.fetch(set, items, opts).await;
        self.conn.fetching = false;
        let out = out.map_err(fetch_error)?;
        if !out.skipped.is_empty() || !out.partial.is_empty() {
            return Err(Error::Protocol(undecoded(out.skipped.len(), &out.partial)));
        }
        Ok(out.data.into_values().collect())
    }

    async fn flag_updates(
        &mut self,
        set: SequenceSet,
        modifiers: Vec<FetchModifier>,
    ) -> Result<Vec<FlagUpdate>> {
        let mut items = vec![MessageDataItemName::Uid, MessageDataItemName::Flags];
        if self.condstore() {
            items.push(MessageDataItemName::ModSeq);
        }
        let fetched = self.fetch(set, items, modifiers).await?;
        let mut updates: Vec<FlagUpdate> = fetched
            .iter()
            .filter_map(|items| Fetched::new(items.as_ref()).flag_update())
            .collect();
        updates.sort_by_key(|update| update.uid);
        Ok(updates)
    }

    /// Summaries of the messages in `set` whose UID is `wanted`, in UID order: a server may
    /// answer for more than was asked.
    async fn summaries(
        &mut self,
        set: SequenceSet,
        wanted: impl Fn(Uid) -> bool,
    ) -> Result<Vec<MessageSummary>> {
        let fields = SUMMARY_FIELDS
            .into_iter()
            .map(|name| AString::try_from(name).map_err(invalid))
            .collect::<Result<Vec<_>>>()?;
        let fields = Vec1::try_from(fields).map_err(invalid)?;
        let mut items = vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Flags,
            MessageDataItemName::Envelope,
            MessageDataItemName::BodyExt {
                section: Some(ImapSection::HeaderFields(None, fields)),
                partial: None,
                peek: true,
            },
        ];
        if self.condstore() {
            items.push(MessageDataItemName::ModSeq);
        }
        let fetched = self.fetch(set, items, Vec::new()).await?;
        let mut summaries: Vec<MessageSummary> = fetched
            .iter()
            .filter_map(|items| Fetched::new(items.as_ref()).summary())
            .filter(|summary| wanted(summary.uid))
            .collect();
        summaries.sort_by_key(|summary| summary.uid);
        Ok(summaries)
    }

    /// UIDs of the messages matching `key` in the selected mailbox, ascending.
    async fn uid_search(&mut self, key: SearchKey<'static>) -> Result<Vec<Uid>> {
        let opts = ImapMessageSearchOptions { uid: true };
        let found = self.conn.search(Vec1::from(key), opts).await.map_err(error)?.data;
        let mut uids: Vec<Uid> = found.into_iter().filter_map(|n| Uid::new(n.get())).collect();
        uids.sort();
        Ok(uids)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> ImapSession for Session<S> {
    async fn login(&mut self, username: &str, password: &str) -> Result<()> {
        let opts = ImapLoginOptions {
            ensure_capabilities: true,
            auto_id: None,
        };
        let capabilities = self
            .conn
            .login(username, password, opts)
            .await
            .map_err(sign_in_error)?;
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
        self.conn.updates.begin_select();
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

    async fn status(&mut self, mailbox: &str) -> Result<SyncState> {
        let mut items = vec![
            StatusDataItemName::UidValidity,
            StatusDataItemName::UidNext,
            StatusDataItemName::Messages,
        ];
        if self.condstore() {
            items.push(StatusDataItemName::HighestModSeq);
        }
        let data = self
            .conn
            .status(mailbox_arg(mailbox)?, items.into())
            .await
            .map_err(|e| select_error(e, mailbox))?
            .data;
        convert::status(&data)
    }

    /// Needs a prior [`login`](ImapSession::login), which enables QRESYNC when offered.
    async fn select_qresync(
        &mut self,
        mailbox: &str,
        uid_validity: UidValidity,
        modseq: ModSeq,
    ) -> Result<(SyncState, Option<Vec<UidRange>>)> {
        if !self.capabilities.contains(&Capability::QResync) {
            return Ok((self.select(mailbox).await?, None));
        }
        self.conn.updates.begin_select();
        let known = NonZeroU32::new(uid_validity.get()).unwrap_or(NonZeroU32::MIN);
        let data = self
            .conn
            .select_qresync(mailbox_arg(mailbox)?, known, modseq.get(), &self.capabilities)
            .await
            .map_err(|e| select_error(e, mailbox))?
            .data;
        let vanished = convert::uid_ranges(&data.vanished_earlier);
        Ok((convert::sync_state(&data)?, Some(vanished)))
    }

    async fn fetch_summaries(&mut self, uids: UidRange) -> Result<Vec<MessageSummary>> {
        self.summaries(convert::uid_range(uids), |uid| uids.contains(uid))
            .await
    }

    async fn fetch_summaries_of(&mut self, uids: &[Uid]) -> Result<Vec<MessageSummary>> {
        let Some(set) = convert::uid_set(uids) else {
            return Ok(Vec::new());
        };
        self.summaries(set, |uid| uids.contains(&uid)).await
    }

    async fn search(&mut self, query: &Query) -> Result<Vec<Uid>> {
        self.uid_search(convert::search_key(query)?).await
    }

    async fn fetch_flags(&mut self, uids: UidRange) -> Result<Vec<FlagUpdate>> {
        let mut updates = self.flag_updates(convert::uid_range(uids), Vec::new()).await?;
        updates.retain(|update| uids.contains(update.uid));
        Ok(updates)
    }

    async fn fetch_flags_changed_since(&mut self, modseq: ModSeq) -> Result<Vec<FlagUpdate>> {
        if !self.condstore() {
            return Err(Error::Protocol("server lacks CONDSTORE".into()));
        }
        let since = NonZeroU64::new(modseq.get()).unwrap_or(NonZeroU64::MIN);
        let all = Sequence::Range(SeqOrUid::Value(NonZeroU32::MIN), SeqOrUid::Asterisk).into();
        self.flag_updates(all, vec![FetchModifier::ChangedSince(since)])
            .await
    }

    async fn list_uids(&mut self) -> Result<Vec<Uid>> {
        self.uid_search(SearchKey::All).await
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

    async fn fetch_structures(&mut self, uids: &[Uid]) -> Result<Vec<MessageStructure>> {
        let Some(set) = convert::uid_set(uids) else {
            return Ok(Vec::new());
        };
        let items = vec![
            MessageDataItemName::Uid,
            MessageDataItemName::Rfc822Size,
            MessageDataItemName::BodyStructure,
        ];
        let fetched = self.fetch(set, items, Vec::new()).await?;
        Ok(fetched
            .iter()
            .filter_map(|items| Fetched::new(items.as_ref()).structure())
            .filter(|structure| uids.contains(&structure.uid))
            .collect())
    }

    async fn fetch_sections(
        &mut self,
        uids: &[Uid],
        sections: &[Section],
    ) -> Result<Vec<(Uid, Vec<Vec<u8>>)>> {
        let Some(set) = convert::uid_set(uids) else {
            return Ok(Vec::new());
        };
        let wanted = sections
            .iter()
            .map(convert::imap_section)
            .collect::<Result<Vec<_>>>()?;
        let items = [MessageDataItemName::Uid]
            .into_iter()
            .chain(wanted.iter().map(|section| MessageDataItemName::BodyExt {
                section: section.clone(),
                partial: None,
                peek: true,
            }))
            .collect();
        let fetched = self.fetch(set, items, Vec::new()).await?;
        let mut messages = Vec::new();
        for fetched in fetched.iter().map(|items| Fetched::new(items.as_ref())) {
            let Some(uid) = fetched.uid.filter(|uid| uids.contains(uid)) else {
                continue;
            };
            let parts = wanted
                .iter()
                .map(|section| fetched.section(section.as_ref()).map(<[u8]>::to_vec))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| Error::Protocol(format!("FETCH of {} lacks a section", uid_label(uid))))?;
            messages.push((uid, parts));
        }
        Ok(messages)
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

    fn can_idle(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| *c == Capability::Idle || c.to_string().eq_ignore_ascii_case("IMAP4rev2"))
    }

    /// `Changed` at once when an earlier command's response already reported a change.
    async fn idle(&mut self, timeout: Duration, wake: impl Future<Output = ()> + Send) -> Result<IdleEvent> {
        if self.conn.updates.take_changed() {
            return Ok(IdleEvent::Changed);
        }
        let woken = AtomicBool::new(false);
        let wake = pin!(async {
            wake.await;
            woken.store(true, Ordering::Relaxed);
        });
        let idle_data = self.conn.idle(timeout, wake).await?;
        Ok(
            match (
                idle_data | self.conn.updates.take_changed(),
                woken.load(Ordering::Relaxed),
            ) {
                (true, _) => IdleEvent::Changed,
                (false, true) => IdleEvent::Woken,
                (false, false) => IdleEvent::TimedOut,
            },
        )
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Connection<S> {
    /// Answers `coroutine`'s tag, read and write requests until it completes. With `idle`,
    /// a read still pending at the deadline or once the wake future completes, or mailbox data
    /// arriving, raises the flag so the IDLE coroutine sends DONE; the returned bool says whether
    /// mailbox data arrived. A server that has not completed IDLE [`DONE_ANSWER`] after DONE is a
    /// `TimedOut` error.
    async fn drive<C>(
        &mut self,
        mut coroutine: C,
        mut idle: Option<Idling<'_>>,
    ) -> io::Result<(C::Return, bool)>
    where
        C: ImapCoroutine + Send,
        C::Yield: Into<ImapIdleYield>,
    {
        let mut buf = vec![0; READ_BUFFER];
        let mut changed = false;
        let mut done_answer_by = None;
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
                    let n = match &mut idle {
                        None => read.await?,
                        Some(Idling { done, deadline, wake }) => {
                            let done_sent = done.load(Ordering::Relaxed);
                            let until = match done_sent {
                                true => *done_answer_by.get_or_insert_with(|| Instant::now() + DONE_ANSWER),
                                false => *deadline,
                            };
                            tokio::select! {
                                read = tokio::time::timeout_at(until, read) => match read {
                                    Ok(n) => n?,
                                    Err(_) if done_sent => return Err(io::ErrorKind::TimedOut.into()),
                                    Err(_) => {
                                        done.store(true, Ordering::Relaxed);
                                        arg = None;
                                        continue;
                                    }
                                },
                                () = wake.as_mut(), if !done_sent => {
                                    done.store(true, Ordering::Relaxed);
                                    arg = None;
                                    continue;
                                }
                            }
                        }
                    };
                    if n == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    self.updates.observe(&buf[..n], self.fetching);
                    arg = Some(&buf[..n]);
                }
                ImapIdleYield::Event(event) => {
                    if !event.data.is_empty() {
                        changed = true;
                        if let Some(Idling { done, .. }) = &idle {
                            done.store(true, Ordering::Relaxed);
                        }
                    }
                    arg = None;
                }
            }
        }
    }

    /// IDLE (RFC 2177) until the selected mailbox reports a change, `timeout` passes or `wake`
    /// completes.
    async fn idle(&mut self, timeout: Duration, wake: Wake<'_>) -> Result<bool> {
        let done = Arc::new(AtomicBool::new(false));
        let opts = ImapIdleOptions {
            timeout: Some(timeout),
        };
        let coroutine = ImapIdle::new(done.clone(), opts);
        let deadline = Instant::now() + timeout;
        let (output, changed) = self
            .drive(
                coroutine,
                Some(Idling {
                    done: &done,
                    deadline,
                    wake,
                }),
            )
            .await
            .map_err(network)?;
        output.map_err(|e| match e {
            ImapIdleError::Bye(_) | ImapIdleError::Eof => Error::Network(e.to_string()),
            _ => invalid(e),
        })?;
        Ok(changed)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> ImapClientAsync for Connection<S> {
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

/// Names what a FETCH response lost: a summary missing its envelope, or a message missing
/// altogether, would pass for complete data.
fn undecoded(skipped_lines: usize, partial: &[ImapFetchPartial]) -> String {
    let mut text = String::from("FETCH response did not decode:");
    if skipped_lines > 0 {
        text += &format!(" {skipped_lines} untagged line(s) skipped;");
    }
    for message in partial {
        let failed: Vec<&str> = message.failed.iter().map(|item| item.name.as_str()).collect();
        let uid = message.uid.map_or_else(|| "?".to_owned(), |uid| uid.to_string());
        text += &format!(" message {} (UID {uid}) lost {};", message.seq, failed.join(", "));
    }
    text.pop();
    text
}

fn uid_label(uid: Uid) -> String {
    format!("UID {}", uid.get())
}

fn refused(err: &ImapClientError) -> bool {
    err.status().is_some_and(|status| status.kind == StatusKind::No)
}

fn code(err: &ImapClientError) -> Option<String> {
    let code = err.status()?.code_bytes()?;
    Some(String::from_utf8_lossy(&code).into_owned())
}

fn with_response_code(err: &ImapClientError) -> String {
    match code(err) {
        Some(code) => format!("[{code}] {err}"),
        None => err.to_string(),
    }
}

/// Only a refusal that doesn't ask us to come back later blames the password (RFC 5530 §3).
fn sign_in_error(err: ImapClientError) -> Error {
    let text = with_response_code(&err);
    match engine::server_busy(&text) {
        Some(busy) => busy,
        None if refused(&err) => Error::Auth(text),
        None => error(err),
    }
}

fn select_error(err: ImapClientError, mailbox: &str) -> Error {
    let refused = refused(&err);
    match error(err) {
        Error::Protocol(text) if refused => Error::NotFound(format!("{mailbox}: {text}")),
        other => other,
    }
}

/// A server reply asking the whole account to come back later. After sign-in, `LIMIT`,
/// `UNAVAILABLE` and `INUSE` answer for one mailbox or message, such as a mailbox whose store is
/// offline or a hard limit on flags (RFC 5530 §3), so they stay an answer to that command.
fn busy(err: &ImapClientError) -> Option<Error> {
    const ONE_COMMAND: [&str; 3] = ["LIMIT", "UNAVAILABLE", "INUSE"];
    let replied = err.status().is_some() || err.is_connection_lost();
    let one_command = code(err).is_some_and(|code| ONE_COMMAND.iter().any(|c| code.eq_ignore_ascii_case(c)));
    if !replied || one_command {
        return None;
    }
    engine::server_busy(&with_response_code(err))
}

/// A tagged NO to a FETCH is the server turning it away for now, as Gmail's `[THROTTLED]` does,
/// not an answer that can't be read (RFC 9051 §6.4.5).
fn fetch_error(err: ImapClientError) -> Error {
    let refused = refused(&err);
    match error(err) {
        Error::Protocol(text) if refused => Error::Deferred(text),
        other => other,
    }
}

/// A tagged NO with one of these codes may pass on its own: a mailbox over quota, in use or
/// offline (RFC 5530 §3), or Gmail throttling the account.
const TEMPORARY: [&str; 4] = ["OVERQUOTA", "INUSE", "UNAVAILABLE", "THROTTLED"];

fn error(err: ImapClientError) -> Error {
    if let Some(busy) = busy(&err) {
        return busy;
    }
    if err.is_connection_lost() {
        return Error::Network(err.to_string());
    }
    let temporary = refused(&err)
        && code(&err).is_some_and(|code| {
            let name = code.split(' ').next().unwrap_or_default();
            TEMPORARY.iter().any(|t| name.eq_ignore_ascii_case(t))
        });
    match temporary {
        true => Error::Deferred(with_response_code(&err)),
        false => Error::Protocol(with_response_code(&err)),
    }
}

fn network(err: io::Error) -> Error {
    Error::Network(err.to_string())
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};

    use super::*;

    const SELECTED: &str = "* 30 EXISTS\r\n* OK [UIDVALIDITY 7] v\r\n* OK [UIDNEXT 31] n\r\n\
                            * OK [HIGHESTMODSEQ 53] m\r\nTAG OK [READ-WRITE] selected\r\n";

    /// A server that answers each command line with the next reply, `TAG` replaced by the
    /// command's tag (for DONE, the IDLE's), then stays connected and silent.
    async fn scripted(replies: &[&'static str]) -> Session<DuplexStream> {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let replies = replies.to_vec();
        tokio::spawn(async move {
            let mut server = BufReader::new(server);
            let greeting = "* OK [CAPABILITY IMAP4rev1 CONDSTORE QRESYNC IDLE] ready\r\n";
            server.get_mut().write_all(greeting.as_bytes()).await.unwrap();
            let mut tag = String::new();
            for reply in replies {
                let mut line = String::new();
                server.read_line(&mut line).await.unwrap();
                if line != "DONE\r\n" {
                    tag = line.split(' ').next().unwrap().to_owned();
                }
                let reply = reply.replace("TAG", &tag);
                server.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
            std::future::pending::<()>().await;
        });
        Session::start(client).await.unwrap()
    }

    fn uid(n: u32) -> Uid {
        Uid::new(n).unwrap()
    }

    fn range(first: u32, last: u32) -> UidRange {
        UidRange::new(uid(first), uid(last)).unwrap()
    }

    #[tokio::test]
    async fn vanished_earlier_over_every_uid_stays_one_range() {
        let reply = "* 0 EXISTS\r\n* OK [UIDVALIDITY 7] v\r\n* OK [UIDNEXT 31] n\r\n\
                     * OK [HIGHESTMODSEQ 60] m\r\n* VANISHED (EARLIER) 1:4294967295\r\n\
                     TAG OK [READ-WRITE] selected\r\n";
        let mut session = scripted(&[reply]).await;
        let (_, vanished) = session
            .select_qresync("INBOX", UidValidity::new(7).unwrap(), ModSeq::new(53).unwrap())
            .await
            .unwrap();
        assert_eq!(vanished, Some(vec![range(1, u32::MAX)]));
    }

    #[tokio::test]
    async fn status_reads_the_state_a_select_would_report() {
        let reply = "* STATUS INBOX (UIDVALIDITY 7 UIDNEXT 31 MESSAGES 30 HIGHESTMODSEQ 53)\r\n\
                     TAG OK done\r\n";
        let mut status = scripted(&[reply]).await;
        let mut select = scripted(&[SELECTED]).await;
        assert_eq!(
            status.status("INBOX").await.unwrap(),
            select.select("INBOX").await.unwrap()
        );
    }

    #[tokio::test]
    async fn status_of_a_mailbox_the_server_refuses_is_not_found() {
        let mut session = scripted(&["TAG NO [NONEXISTENT] no such mailbox\r\n"]).await;
        let result = session.status("Gone").await;
        assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
    }

    #[tokio::test]
    async fn fetch_with_an_undecodable_envelope_is_a_protocol_error() {
        let reply = "* 1 FETCH (UID 1 FLAGS () ENVELOPE (\"date\" \"subject\"))\r\n\
                     * 2 FETCH (UID 2 FLAGS () ENVELOPE (NIL NIL NIL NIL NIL NIL NIL NIL NIL NIL))\r\n\
                     TAG OK done\r\n";
        let mut session = scripted(&[SELECTED, reply]).await;
        session.select("INBOX").await.unwrap();
        let result = session.fetch_summaries(range(1, 2)).await;
        match result {
            Err(Error::Protocol(text)) => {
                assert!(text.contains("UID 1") && text.contains("ENVELOPE"), "{text}")
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn fetch_with_a_skipped_line_is_a_protocol_error() {
        let reply = "* 1 FETCH (UID 1 BODY[]<0> {3}\r\nabc)\r\n* 2 FETCH \x01\r\nTAG OK done\r\n";
        let mut session = scripted(&[SELECTED, reply]).await;
        session.select("INBOX").await.unwrap();
        let result = session.fetch_body_chunk(uid(1), 0, 3).await;
        assert!(matches!(result, Err(Error::Protocol(_))), "{result:?}");
    }

    #[tokio::test]
    async fn refused_fetch_is_deferred() {
        let reply = "TAG NO [THROTTLED] try again later\r\n";
        let mut session = scripted(&[SELECTED, reply]).await;
        session.select("INBOX").await.unwrap();
        let result = session.fetch_sections(&[uid(1)], &[Section::Full]).await;
        assert!(matches!(result, Err(Error::Deferred(_))), "{result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_reports_an_exists_sent_with_an_earlier_fetch() {
        let fetch = "* 31 EXISTS\r\n* 5 FETCH (UID 5 FLAGS (\\Seen) MODSEQ (54))\r\nTAG OK done\r\n";
        let mut session = scripted(&[SELECTED, fetch]).await;
        session.select("INBOX").await.unwrap();
        let since = ModSeq::new(53).unwrap();
        assert_eq!(session.fetch_flags_changed_since(since).await.unwrap().len(), 1);

        let started = Instant::now();
        let event = session
            .idle(Duration::from_secs(29 * 60), pending())
            .await
            .unwrap();
        assert_eq!((event, started.elapsed()), (IdleEvent::Changed, Duration::ZERO));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_reports_an_exists_arriving_right_after_the_select_completion() {
        let reply = format!("{SELECTED}* 31 EXISTS\r\n");
        let mut session = scripted(&[&*Box::leak(reply.into_boxed_str())]).await;
        let state = session.select("INBOX").await.unwrap();
        assert_eq!(state.message_count, 31);

        let started = Instant::now();
        let event = session
            .idle(Duration::from_secs(29 * 60), pending())
            .await
            .unwrap();
        assert_eq!((event, started.elapsed()), (IdleEvent::Changed, Duration::ZERO));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_reports_an_exists_arriving_right_after_the_qresync_completion() {
        let reply = format!("{SELECTED}* 31 EXISTS\r\n");
        let mut session = scripted(&[&*Box::leak(reply.into_boxed_str())]).await;
        let (state, _) = session
            .select_qresync("INBOX", UidValidity::new(7).unwrap(), ModSeq::new(53).unwrap())
            .await
            .unwrap();
        assert_eq!(state.message_count, 31);

        let started = Instant::now();
        let event = session
            .idle(Duration::from_secs(29 * 60), pending())
            .await
            .unwrap();
        assert_eq!((event, started.elapsed()), (IdleEvent::Changed, Duration::ZERO));
    }

    #[tokio::test]
    async fn idle_is_offered_by_the_idle_capability_or_imap4rev2() {
        let mut after_login = Vec::new();
        for capabilities in ["IMAP4rev1 CONDSTORE", "IMAP4rev2"] {
            let reply = format!("TAG OK [CAPABILITY {capabilities}] logged in\r\n");
            let mut session = scripted(&[&*Box::leak(reply.into_boxed_str())]).await;
            session.login("ada", "secret").await.unwrap();
            after_login.push(session.can_idle());
        }
        let greeted = scripted(&[]).await.can_idle();
        assert_eq!((greeted, after_login), (true, vec![false, true]));
    }

    async fn sign_in_refused_with(reply: &'static str) -> Result<()> {
        scripted(&[reply]).await.login("ada", "secret").await
    }

    #[tokio::test]
    async fn sign_in_refused_without_a_code_is_a_wrong_password() {
        let result = sign_in_refused_with("TAG NO [AUTHENTICATIONFAILED] invalid credentials\r\n").await;
        assert!(matches!(result, Err(Error::Auth(_))), "{result:?}");
    }

    #[tokio::test]
    async fn sign_in_refused_as_unavailable_asks_to_come_back_later() {
        let result = sign_in_refused_with("TAG NO [UNAVAILABLE] backend offline\r\n").await;
        assert!(
            matches!(result, Err(Error::Busy { wait: None, .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn sign_in_refused_by_gmail_throttling_asks_to_come_back_later() {
        let reply = "TAG NO [ALERT] Account exceeded command or bandwidth limits. (Failure)\r\n";
        let result = sign_in_refused_with(reply).await;
        assert!(
            matches!(result, Err(Error::Busy { wait: None, .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn sign_in_refused_with_a_suggested_backoff_names_the_wait() {
        let reply = "TAG NO Request is throttled. Suggested Backoff Time: 60000 milliseconds\r\n";
        let result = sign_in_refused_with(reply).await;
        let wait = Some(Duration::from_secs(60));
        assert!(
            matches!(result, Err(Error::Busy { wait: w, .. }) if w == wait),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn sign_in_refused_for_too_many_connections_is_not_a_wrong_password() {
        let result = sign_in_refused_with("TAG NO Too many simultaneous connections\r\n").await;
        assert!(matches!(result, Err(Error::TooManyConnections(_))), "{result:?}");
    }

    #[tokio::test]
    async fn sign_in_cut_off_for_too_many_connections_is_not_a_lost_network() {
        let reply = "* BYE Maximum number of connections from user+IP exceeded\r\n";
        let result = sign_in_refused_with(reply).await;
        assert!(matches!(result, Err(Error::TooManyConnections(_))), "{result:?}");
    }

    #[tokio::test]
    async fn fetch_throttled_by_gmail_asks_to_come_back_later() {
        let reply = "TAG NO [ALERT] Account exceeded command or bandwidth limits. (Failure)\r\n";
        let mut session = scripted(&[SELECTED, reply]).await;
        session.select("INBOX").await.unwrap();
        let result = session.fetch_summaries(range(1, 2)).await;
        assert!(
            matches!(result, Err(Error::Busy { wait: None, .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn select_refused_as_unavailable_is_deferred_for_that_mailbox_only() {
        let replies = ["TAG NO [UNAVAILABLE] Mailbox store offline\r\n", SELECTED];
        let mut session = scripted(&replies).await;
        let offline = session.select("Shared/Team").await;
        let inbox = session.select("INBOX").await;
        assert!(
            matches!(offline, Err(Error::Deferred(_))) && inbox.is_ok(),
            "{offline:?} {inbox:?}"
        );
    }

    #[tokio::test]
    async fn select_throttled_by_gmail_asks_to_come_back_later() {
        let reply = "TAG NO [ALERT] Account exceeded command or bandwidth limits. (Failure)\r\n";
        let result = scripted(&[reply]).await.select("INBOX").await;
        assert!(
            matches!(result, Err(Error::Busy { wait: None, .. })),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn actions_refused_as_in_use_or_unavailable_are_deferred_not_a_busy_server() {
        let mut session = scripted(&[
            SELECTED,
            "TAG NO [INUSE] Mailbox in use\r\n",
            "TAG NO [UNAVAILABLE] Mailbox store offline\r\n",
            "TAG NO [INUSE] Mailbox in use\r\n",
        ])
        .await;
        session.select("INBOX").await.unwrap();
        let seen = Flags {
            seen: true,
            ..Flags::default()
        };
        let store = session.store_flags(&[uid(1)], StoreMode::Add, &seen).await;
        let moved = session.move_messages(&[uid(1)], "Archive").await;
        let appended = session
            .append("Sent", b"Subject: a\r\n\r\nb\r\n", &Flags::default())
            .await;
        assert!(
            matches!(store, Err(Error::Deferred(_)))
                && matches!(moved, Err(Error::Deferred(_)))
                && matches!(appended, Err(Error::Deferred(_))),
            "{store:?} {moved:?} {appended:?}"
        );
    }

    #[tokio::test]
    async fn append_to_a_mailbox_over_quota_is_deferred() {
        let mut session = scripted(&["TAG NO [OVERQUOTA] Mailbox is full\r\n"]).await;
        let appended = session
            .append("Drafts", b"Subject: a\r\n\r\nb\r\n", &Flags::default())
            .await;
        assert!(
            matches!(&appended, Err(Error::Deferred(text)) if text.starts_with("[OVERQUOTA]")),
            "{appended:?}"
        );
    }

    #[tokio::test]
    async fn move_refused_for_good_is_a_protocol_error_naming_its_code() {
        let mut session = scripted(&[SELECTED, "TAG NO [NOPERM] Read-only mailbox\r\n"]).await;
        session.select("INBOX").await.unwrap();
        let moved = session.move_messages(&[uid(1)], "Archive").await;
        assert!(
            matches!(&moved, Err(Error::Protocol(text)) if text.starts_with("[NOPERM]")),
            "{moved:?}"
        );
    }

    #[tokio::test]
    async fn select_refused_otherwise_is_not_found() {
        let mut session = scripted(&["TAG NO [NONEXISTENT] no such mailbox\r\n"]).await;
        let result = session.select("Gone").await;
        assert!(matches!(result, Err(Error::NotFound(_))), "{result:?}");
    }

    #[tokio::test]
    async fn fetch_cut_off_for_too_many_connections_is_not_a_lost_network() {
        let reply = "* BYE Too many simultaneous connections\r\n";
        let mut session = scripted(&[SELECTED, reply]).await;
        session.select("INBOX").await.unwrap();
        let result = session.fetch_summaries(range(1, 2)).await;
        assert!(matches!(result, Err(Error::TooManyConnections(_))), "{result:?}");
    }

    #[tokio::test]
    async fn fetch_over_a_limit_is_deferred_not_busy() {
        let reply = "TAG NO [LIMIT] response too large\r\n";
        let mut session = scripted(&[SELECTED, reply]).await;
        session.select("INBOX").await.unwrap();
        let result = session.fetch_summaries(range(1, 2)).await;
        assert!(matches!(result, Err(Error::Deferred(_))), "{result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_times_out_when_the_fetch_brought_no_news() {
        let fetch = "* 30 EXISTS\r\n* 5 FETCH (UID 5 FLAGS (\\Seen) MODSEQ (54))\r\nTAG OK done\r\n";
        let mut session = scripted(&[SELECTED, fetch, "+ idling\r\n", "TAG OK idle done\r\n"]).await;
        session.select("INBOX").await.unwrap();
        session
            .fetch_flags_changed_since(ModSeq::new(53).unwrap())
            .await
            .unwrap();
        let event = session.idle(Duration::from_secs(60), pending()).await.unwrap();
        assert_eq!(event, IdleEvent::TimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn woken_idle_sends_done_and_leaves_the_connection_usable() {
        let search = "* SEARCH 4\r\nTAG OK done\r\n";
        let mut session = scripted(&[SELECTED, "+ idling\r\n", "TAG OK idle done\r\n", search]).await;
        session.select("INBOX").await.unwrap();
        let started = Instant::now();
        let wake = tokio::time::sleep(Duration::from_secs(5));
        let event = session.idle(Duration::from_secs(29 * 60), wake).await.unwrap();
        assert_eq!(
            (event, started.elapsed(), session.list_uids().await.unwrap()),
            (IdleEvent::Woken, Duration::from_secs(5), vec![uid(4)])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn idle_without_an_answer_to_done_is_a_network_error() {
        let mut session = scripted(&[SELECTED, "+ idling\r\n"]).await;
        session.select("INBOX").await.unwrap();
        let started = Instant::now();
        let result = session.idle(Duration::from_secs(60), pending()).await;
        assert!(matches!(result, Err(Error::Network(_))), "{result:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(60) + DONE_ANSWER);
    }
}
