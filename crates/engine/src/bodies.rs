use std::cmp::Reverse;
use std::future::poll_fn;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use std::time::{Duration, SystemTime};

use crate::sync::report_failure;
use crate::{
    AccountId, BodyPart, Error, ImapSession, LocalStore, Mailbox, MailboxId, MailboxRole, MessageId,
    MessageStructure, Result, Section, SyncEvent, Uid, UidValidity,
};

/// Messages up to this size are fetched whole.
const WHOLE_UP_TO: u64 = 2 * 1024 * 1024;
/// Estimated bytes of planned messages that share one FETCH.
const BATCH_BYTES: u64 = 8 * 1024 * 1024;
/// OpenPGP messages over this are left for [`fetch_body`], which reads them in chunks.
const PGP_IN_BACKGROUND_UP_TO: u64 = BATCH_BYTES;
/// Messages planned at once; bounds what a page of structures holds in memory.
const PAGE: usize = 200;
/// Estimate for a header section, whose size BODYSTRUCTURE doesn't give.
const HEADER_BYTES: u64 = 2 * 1024;
const BODY_CHUNK: u32 = 1024 * 1024;
const MIME_FIELDS: [&str; 4] = [
    "Content-Type",
    "Content-Transfer-Encoding",
    "Content-Disposition",
    "MIME-Version",
];
const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

/// Bytes that background body downloads may hold at once. Share one budget between the
/// [`fetch_bodies`] of every account, e.g. in a `static`.
pub struct ByteBudget {
    limit: u64,
    held: Mutex<Held>,
}

struct Held {
    bytes: u64,
    waiting: Vec<Waker>,
}

/// Bytes held in a [`ByteBudget`] until it drops.
pub struct Reservation<'a> {
    budget: &'a ByteBudget,
    bytes: u64,
}

impl ByteBudget {
    pub const fn new(limit: u64) -> Self {
        Self {
            limit,
            held: Mutex::new(Held {
                bytes: 0,
                waiting: Vec::new(),
            }),
        }
    }

    /// Waits until `bytes` fit beside what others hold, then holds them until the reservation
    /// drops. A request over the whole budget waits until it can have all of it.
    pub async fn reserve(&self, bytes: u64) -> Reservation<'_> {
        let bytes = bytes.min(self.limit);
        poll_fn(|cx| {
            let mut held = self.lock();
            if held.bytes + bytes <= self.limit {
                held.bytes += bytes;
                return Poll::Ready(());
            }
            if !held.waiting.iter().any(|w| w.will_wake(cx.waker())) {
                held.waiting.push(cx.waker().clone());
            }
            Poll::Pending
        })
        .await;
        Reservation { budget: self, bytes }
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let waiting = {
            let mut held = self.budget.lock();
            held.bytes -= self.bytes;
            std::mem::take(&mut held.waiting)
        };
        waiting.into_iter().for_each(Waker::wake);
    }
}

/// Downloads the bodies the store lacks for `account`, the Inbox first and in each mailbox the
/// newest first. Run it on a connection of its own, so the Inbox watcher stays free.
///
/// Each message is planned from its BODYSTRUCTURE. One up to 2 MiB, or signed or encrypted with
/// OpenPGP (RFC 3156), which needs every byte, is fetched whole; a larger one only its header and
/// text parts, its attachments left for [`fetch_source`] and stored as their MIME header with the
/// size the RFC 2183 `size` parameter of their Content-Disposition gives. Messages with the same plan share a
/// FETCH of up to 8 MiB, which first waits for its bytes in `budget`. An OpenPGP message over
/// 8 MiB is left for [`fetch_body`] and looked at again a day later. A message removed from the
/// store meanwhile, as sync on another connection does, is skipped.
///
/// A FETCH whose answer can't be read is split in halves until the messages that break it are
/// alone. Those keep their headers only and are tried again after a minute for the first 3
/// failures, 15 minutes up to 20, then daily; [`fetch_body`] doesn't wait. A mailbox renumbered
/// with a new UIDVALIDITY meanwhile is left for the next fetch. A mailbox that fails, or whose
/// FETCH the server refuses ([`Error::Deferred`]), is reported as [`SyncEvent::Failed`] and
/// skipped without counting against its messages; only a lost connection, a refused login or a
/// busy server stops the fetch.
pub async fn fetch_bodies(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    budget: &ByteBudget,
    account: AccountId,
    now: SystemTime,
    mut on_event: impl FnMut(SyncEvent),
) -> Result<()> {
    let mut mailboxes = store.mailboxes(account)?;
    mailboxes.sort_by_key(|(_, m)| m.role != Some(MailboxRole::Inbox));
    for (id, mailbox) in mailboxes {
        let result = mailbox_bodies(imap, store, budget, account, id, &mailbox, now).await;
        report_failure(result, mailbox.name, &mut on_event)?;
    }
    Ok(())
}

async fn mailbox_bodies(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    budget: &ByteBudget,
    account: AccountId,
    id: MailboxId,
    mailbox: &Mailbox,
    now: SystemTime,
) -> Result<()> {
    let mut wanted = store.bodies_wanted(id, now, PAGE)?;
    let Some(stored) = mailbox.sync.filter(|_| !wanted.is_empty()) else {
        return Ok(());
    };
    let selected = imap.select(&mailbox.name).await?.uid_validity;
    if selected != stored.uid_validity {
        return Ok(());
    }
    while !wanted.is_empty() {
        let uids: Vec<Uid> = wanted.iter().map(|w| w.uid).collect();
        let mut structures = Vec::new();
        let mut isolating = Isolating::new(&uids);
        while let Some(part) = isolating.next_batch() {
            let fetched = imap.fetch_structures(part).await;
            structures.extend(isolating.found(part, fetched)?);
        }
        structures.sort_by_key(|s| Reverse(s.uid));
        let mut settled = Vec::new();
        for left in structures.iter().filter(|s| left_for_open(s)) {
            if let Some(w) = wanted.iter().find(|w| w.uid == left.uid) {
                store.body_failed(w.message, w.failures, now + DAY)?;
                settled.push(left.uid);
            }
        }
        structures.retain(|s| !left_for_open(s));
        for batch in batches(&structures) {
            let _held = budget.reserve(batch.bytes).await;
            let uids: Vec<Uid> = batch.messages.iter().map(|s| s.uid).collect();
            let mut isolating = Isolating::new(&uids);
            while let Some(part) = isolating.next_batch() {
                let fetched = imap.fetch_sections(part, &batch.plan).await;
                let found = isolating.found(part, fetched)?;
                if renumbered(store, account, id, selected)? {
                    return Ok(());
                }
                for (uid, sections) in found {
                    let message = wanted.iter().find(|w| w.uid == uid).map(|w| w.message);
                    let structure = batch.messages.iter().find(|s| s.uid == uid);
                    let (Some(message), Some(structure)) = (message, structure) else {
                        continue;
                    };
                    match save(store, message, structure, &batch.plan, &sections) {
                        Ok(()) | Err(Error::NotFound(_)) => settled.push(uid),
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        for failed in wanted.iter().filter(|w| !settled.contains(&w.uid)) {
            let failures = failed.failures + 1;
            store.body_failed(failed.message, failures, now + retry_after(failures))?;
        }
        if renumbered(store, account, id, selected)? {
            return Ok(());
        }
        wanted = store.bodies_wanted(id, now, PAGE)?;
    }
    Ok(())
}

/// Whether sync on another connection gave `mailbox` a UIDVALIDITY other than `selected` since
/// it was selected, or removed it: the stored UIDs then name other messages than this session's
/// (RFC 9051 §2.3.1.1).
fn renumbered(
    store: &impl LocalStore,
    account: AccountId,
    mailbox: MailboxId,
    selected: UidValidity,
) -> Result<bool> {
    let stored = store
        .mailboxes(account)?
        .into_iter()
        .find(|(id, _)| *id == mailbox)
        .and_then(|(_, m)| m.sync);
    Ok(stored.map(|s| s.uid_validity) != Some(selected))
}

fn save(
    store: &mut impl LocalStore,
    message: MessageId,
    structure: &MessageStructure,
    plan: &[Section],
    sections: &[Vec<u8>],
) -> Result<()> {
    match plan {
        [Section::Full] => store.save_body(message, sections.first().map_or(&[], Vec::as_slice)),
        _ => store.save_text_parts(message, &readable(&structure.body, plan, sections)),
    }
}

/// The message to read: from the store, or else fetched and stored. A message over 2 MiB comes
/// with its text parts only, its attachments left on the server for [`fetch_source`] and listed
/// as in [`fetch_bodies`], unless it is signed or encrypted with OpenPGP. Unlike [`fetch_bodies`] it tries at once, however often
/// the message failed before, and fetches the whole message when its structure can't be read.
///
/// A copy the server no longer has is removed from the store and the next copy is read;
/// [`Error::Gone`] once no copy is left.
pub async fn fetch_body(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    message: MessageId,
) -> Result<Vec<u8>> {
    if let Some(body) = store.body(message)? {
        return Ok(body);
    }
    from_server(imap, store, message, async |imap, store, uid| {
        match text_parts(imap, uid).await {
            Ok(Some(readable)) => {
                store.save_text_parts(message, &readable)?;
                return Ok(readable);
            }
            Ok(None) | Err(Error::Protocol(_)) => {}
            Err(error) => return Err(error),
        }
        let raw = fetch_whole(imap, uid).await?;
        store.save_body(message, &raw)?;
        Ok(raw)
    })
    .await
}

/// The whole raw message, for View source, saving attachments and verifying a signature again:
/// from the store, or else fetched and stored in place of the text parts [`fetch_body`] or
/// [`fetch_bodies`] stored. Copies the server no longer has go as in [`fetch_body`].
pub async fn fetch_source(
    imap: &mut impl ImapSession,
    store: &mut impl LocalStore,
    message: MessageId,
) -> Result<Vec<u8>> {
    if let Some(raw) = store.source(message)? {
        return Ok(raw);
    }
    from_server(imap, store, message, async |imap, store, uid| {
        let raw = fetch_whole(imap, uid).await?;
        store.save_body(message, &raw)?;
        Ok(raw)
    })
    .await
}

/// Runs `fetch` on a stored copy of `message`, with its mailbox selected. A copy the selected
/// mailbox no longer has is removed from the store and the next one tried, until
/// [`Error::Gone`]. A mailbox that cannot be selected, perhaps only for now (RFC 5530
/// `[UNAVAILABLE]`, `[INUSE]`), keeps its copies: the next sync drops a deleted mailbox.
async fn from_server<I: ImapSession, S: LocalStore, T>(
    imap: &mut I,
    store: &mut S,
    message: MessageId,
    mut fetch: impl AsyncFnMut(&mut I, &mut S, Uid) -> Result<T>,
) -> Result<T> {
    let mut copy = store
        .copy_of(message)?
        .ok_or_else(|| Error::NotFound(format!("message {}", message.0)))?;
    loop {
        let (mailbox, stored, uid) = copy;
        select(imap, &stored).await?;
        let fetched = fetch(imap, store, uid).await;
        let Err(Error::NotFound(_)) = fetched else {
            return fetched;
        };
        store.remove_messages(mailbox, &[uid])?;
        copy = store.copy_of(message)?.ok_or(Error::Gone)?;
    }
}

async fn select(imap: &mut impl ImapSession, mailbox: &Mailbox) -> Result<()> {
    let state = imap.select(&mailbox.name).await?;
    if mailbox.sync.map(|s| s.uid_validity) != Some(state.uid_validity) {
        return Err(Error::UidValidityChanged {
            mailbox: mailbox.name.clone(),
        });
    }
    Ok(())
}

/// The readable message when its plan leaves attachments out; `None` when it is fetched whole.
async fn text_parts(imap: &mut impl ImapSession, uid: Uid) -> Result<Option<Vec<u8>>> {
    let Some(structure) = imap.fetch_structures(&[uid]).await?.pop() else {
        return Ok(None);
    };
    let plan = plan(&structure);
    if plan == [Section::Full] {
        return Ok(None);
    }
    let fetched = imap.fetch_sections(&[uid], &plan).await?.pop();
    Ok(fetched.map(|(_, sections)| readable(&structure.body, &plan, &sections)))
}

async fn fetch_whole(imap: &mut impl ImapSession, uid: Uid) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    loop {
        let chunk = imap.fetch_body_chunk(uid, raw.len() as u64, BODY_CHUNK).await?;
        let last = chunk.len() < BODY_CHUNK as usize;
        raw.extend_from_slice(&chunk);
        if last {
            return Ok(raw);
        }
    }
}

/// The batches to fetch of some UIDs: all of them at first, then the halves of each batch whose
/// answer can't be read, down to single messages, which are left out.
struct Isolating<'a> {
    pending: Vec<&'a [Uid]>,
}

impl<'a> Isolating<'a> {
    fn new(uids: &'a [Uid]) -> Self {
        Self { pending: vec![uids] }
    }

    fn next_batch(&mut self) -> Option<&'a [Uid]> {
        self.pending.pop()
    }

    /// What the fetch of `batch` found: nothing when its answer couldn't be read, so the halves
    /// are tried next. Any other error, a refused FETCH included, stops.
    fn found<T>(&mut self, batch: &'a [Uid], fetched: Result<Vec<T>>) -> Result<Vec<T>> {
        match fetched {
            Err(Error::Protocol(_)) => {
                if batch.len() > 1 {
                    let (first, second) = batch.split_at(batch.len() / 2);
                    self.pending.extend([second, first]);
                }
                Ok(Vec::new())
            }
            other => other,
        }
    }
}

/// How long a message whose body failed `failures` times waits for the next background attempt.
fn retry_after(failures: u32) -> Duration {
    match failures {
        0..=3 => MINUTE,
        4..=20 => 15 * MINUTE,
        _ => 24 * 60 * MINUTE,
    }
}

/// What to fetch of a message: all of it, or its header, the MIME header of each part and the
/// content of its text parts.
fn plan(structure: &MessageStructure) -> Vec<Section> {
    let body = &structure.body;
    if structure.size <= WHOLE_UP_TO || is_pgp(body) {
        return vec![Section::Full];
    }
    let mut plan = vec![Section::Header];
    if is_text(body) {
        plan.push(Section::Text);
    }
    part_sections(body, &mut Vec::new(), &mut plan);
    plan
}

/// Signed or encrypted with OpenPGP (RFC 3156), so it needs every byte.
fn is_pgp(body: &BodyPart) -> bool {
    matches!(
        body.content_type.as_str(),
        "multipart/signed" | "multipart/encrypted"
    )
}

/// Whether the background leaves the message for [`fetch_body`]: whole and too large for one
/// FETCH.
fn left_for_open(structure: &MessageStructure) -> bool {
    is_pgp(&structure.body) && structure.size > PGP_IN_BACKGROUND_UP_TO
}

fn part_sections(part: &BodyPart, path: &mut Vec<u32>, plan: &mut Vec<Section>) {
    for (n, child) in (1..).zip(&part.parts) {
        path.push(n);
        if child.parts.is_empty() {
            plan.push(Section::Mime(path.clone()));
        }
        if is_text(child) {
            plan.push(Section::Part(path.clone()));
        }
        part_sections(child, path, plan);
        path.pop();
    }
}

fn is_text(part: &BodyPart) -> bool {
    part.parts.is_empty() && part.content_type.starts_with("text/") && !part.attachment
}

struct Batch<'a> {
    plan: Vec<Section>,
    messages: Vec<&'a MessageStructure>,
    bytes: u64,
}

/// `structures` in the order given, grouped by plan into FETCHes of up to [`BATCH_BYTES`]; a
/// message over that goes alone.
fn batches(structures: &[MessageStructure]) -> Vec<Batch<'_>> {
    let mut batches: Vec<Batch> = Vec::new();
    for structure in structures {
        let plan = plan(structure);
        let bytes = estimate(structure, &plan);
        match batches
            .iter_mut()
            .find(|b| b.plan == plan && b.bytes + bytes <= BATCH_BYTES)
        {
            Some(batch) => {
                batch.messages.push(structure);
                batch.bytes += bytes;
            }
            None => batches.push(Batch {
                plan,
                messages: vec![structure],
                bytes,
            }),
        }
    }
    batches
}

fn estimate(structure: &MessageStructure, plan: &[Section]) -> u64 {
    plan.iter()
        .map(|section| match section {
            Section::Full => structure.size,
            Section::Header | Section::Mime(_) => HEADER_BYTES,
            Section::Text => structure.body.size,
            Section::Part(path) => part_at(&structure.body, path).map_or(0, |p| p.size),
        })
        .sum()
}

fn part_at<'a>(body: &'a BodyPart, path: &[u32]) -> Option<&'a BodyPart> {
    path.iter().try_fold(body, |part, &n| {
        part.parts.get(usize::try_from(n).ok()?.checked_sub(1)?)
    })
}

/// The message as read without its attachments, from `sections` fetched by `plan`: its header
/// without the MIME fields, then its parts inside the multiparts that held them, under
/// boundaries that occur nowhere in the fetched bytes. The other parts keep their MIME header,
/// so they are still listed, and have an empty body.
fn readable(body: &BodyPart, plan: &[Section], sections: &[Vec<u8>]) -> Vec<u8> {
    let fetched = |wanted: &Section| {
        plan.iter()
            .position(|s| s == wanted)
            .and_then(|i| sections.get(i))
            .map_or(&[][..], Vec::as_slice)
    };
    let header = fetched(&Section::Header);
    if plan.contains(&Section::Text) {
        return [header, fetched(&Section::Text)].concat();
    }
    if body.parts.is_empty() {
        return left_out(header, body);
    }
    let mut out = without_mime_fields(header);
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    let boundary = unused_boundary(sections);
    write_multipart(body, &mut Vec::new(), &fetched, &boundary, &mut out);
    out
}

fn write_multipart<'a>(
    part: &BodyPart,
    path: &mut Vec<u32>,
    fetched: &impl Fn(&Section) -> &'a [u8],
    base: &str,
    out: &mut Vec<u8>,
) {
    let suffix: String = path.iter().map(|n| format!(".{n}")).collect();
    let boundary = format!("{base}{suffix}=");
    out.extend_from_slice(
        format!(
            "Content-Type: {}; boundary=\"{boundary}\"\r\n\r\n",
            part.content_type
        )
        .as_bytes(),
    );
    for (n, child) in (1..).zip(&part.parts) {
        path.push(n);
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        let mime = fetched(&Section::Mime(path.clone()));
        if !child.parts.is_empty() {
            write_multipart(child, path, fetched, base, out);
        } else if is_text(child) {
            let mime = mime.trim_ascii_end();
            out.extend_from_slice(mime);
            out.extend_from_slice(if mime.is_empty() { b"\r\n" } else { b"\r\n\r\n" });
            out.extend_from_slice(fetched(&Section::Part(path.clone())));
        } else {
            out.extend_from_slice(&left_out(mime, child));
        }
        out.extend_from_slice(b"\r\n");
        path.pop();
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
}

fn unused_boundary(sections: &[Vec<u8>]) -> String {
    let mut n = 0u32;
    loop {
        let boundary = format!("=_rust-mail-{n}");
        let needle = boundary.as_bytes();
        if !sections
            .iter()
            .any(|s| s.windows(needle.len()).any(|w| w == needle))
        {
            return boundary;
        }
        n += 1;
    }
}

/// The header fields up to the blank line, without those that describe the body's MIME type.
fn without_mime_fields(header: &[u8]) -> Vec<u8> {
    fields(header)
        .into_iter()
        .filter(|field| !MIME_FIELDS.iter().any(|name| is_named(field, name)))
        .flat_map(|field| [field, b"\r\n"])
        .collect::<Vec<_>>()
        .concat()
}

/// A part left on the server, `header` being its MIME header: that header, with the size the
/// part has decoded as the RFC 2183 `size` parameter of its Content-Disposition, and an empty
/// body.
fn left_out(header: &[u8], part: &BodyPart) -> Vec<u8> {
    let fields = fields(header);
    let field = |name| fields.iter().find(|f| is_named(f, name));
    let base64 = field("Content-Transfer-Encoding")
        .is_some_and(|f| f.to_ascii_lowercase().windows(6).any(|w| w == b"base64"));
    let size = if base64 { part.size / 4 * 3 } else { part.size };
    let mut out = Vec::new();
    if field("Content-Type").is_none() {
        out.extend_from_slice(format!("Content-Type: {}\r\n", part.content_type).as_bytes());
    }
    for field in &fields {
        out.extend_from_slice(field);
        if is_named(field, "Content-Disposition") {
            out.extend_from_slice(format!(";\r\n size={size}").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
    }
    if field("Content-Disposition").is_none() {
        out.extend_from_slice(format!("Content-Disposition: inline; size={size}\r\n").as_bytes());
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// The fields of `header` up to the blank line, each with its folded lines and without its
/// final line break.
fn fields(header: &[u8]) -> Vec<&[u8]> {
    let mut fields = Vec::new();
    let (mut start, mut end) = (0, 0);
    for line in header.split_inclusive(|&b| b == b'\n') {
        if line.trim_ascii().is_empty() {
            break;
        }
        if end > start && !line.starts_with(b" ") && !line.starts_with(b"\t") {
            fields.push(header[start..end].trim_ascii_end());
            start = end;
        }
        end += line.len();
    }
    if end > start {
        fields.push(header[start..end].trim_ascii_end());
    }
    fields
}

fn is_named(field: &[u8], name: &str) -> bool {
    let field_name = field.split(|&b| b == b':').next().unwrap_or_default();
    field_name.trim_ascii().eq_ignore_ascii_case(name.as_bytes())
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Wake};

    use mail_parser::MessageParser;

    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn uid(n: u32) -> Uid {
        Uid::new(n).unwrap()
    }

    fn leaf(content_type: &str, size: u64) -> BodyPart {
        BodyPart {
            content_type: content_type.into(),
            size,
            attachment: false,
            parts: Vec::new(),
        }
    }

    fn attachment(content_type: &str, size: u64) -> BodyPart {
        BodyPart {
            attachment: true,
            ..leaf(content_type, size)
        }
    }

    fn multipart(subtype: &str, parts: Vec<BodyPart>) -> BodyPart {
        BodyPart {
            content_type: format!("multipart/{subtype}"),
            size: 0,
            attachment: false,
            parts,
        }
    }

    fn structure(n: u32, size: u64, body: BodyPart) -> MessageStructure {
        MessageStructure {
            uid: uid(n),
            size,
            body,
        }
    }

    /// multipart/mixed: an alternative of text and HTML, then a 5 MiB PDF.
    fn report() -> BodyPart {
        multipart(
            "mixed",
            vec![
                multipart("alternative", vec![leaf("text/plain", 10), leaf("text/html", 20)]),
                attachment("application/pdf", 5 * MIB),
            ],
        )
    }

    fn report_sections() -> (Vec<Section>, Vec<Vec<u8>>) {
        let plan = plan(&structure(1, 6 * MIB, report()));
        let sections = vec![
            b"From: ada@example.org\r\nSubject: Report\r\nMIME-Version: 1.0\r\n\
              Content-Type: multipart/mixed;\r\n boundary=\"outer\"\r\n\r\n"
                .to_vec(),
            b"Content-Type: text/plain; charset=utf-8\r\n\
              Content-Transfer-Encoding: quoted-printable\r\n\r\n"
                .to_vec(),
            b"Caf=C3=A9".to_vec(),
            b"Content-Type: text/html; charset=utf-8\r\n\r\n".to_vec(),
            b"<p>Caf\xc3\xa9</p>".to_vec(),
            b"Content-Type: application/pdf; name=\"report.pdf\"\r\n\
              Content-Disposition: attachment;\r\n filename=\"report.pdf\"\r\n\
              Content-Transfer-Encoding: base64\r\n\r\n"
                .to_vec(),
        ];
        (plan, sections)
    }

    fn html_of(raw: &[u8]) -> Option<String> {
        let message = MessageParser::new().parse(raw)?;
        message.body_html(0).map(|t| t.into_owned())
    }

    #[test]
    fn message_up_to_two_mib_is_fetched_whole() {
        assert_eq!(plan(&structure(1, 2 * MIB, report())), [Section::Full]);
    }

    #[test]
    fn large_message_fetches_its_text_parts_and_the_mime_header_of_the_others() {
        assert_eq!(
            plan(&structure(1, 6 * MIB, report())),
            [
                Section::Header,
                Section::Mime(vec![1, 1]),
                Section::Part(vec![1, 1]),
                Section::Mime(vec![1, 2]),
                Section::Part(vec![1, 2]),
                Section::Mime(vec![2]),
            ]
        );
    }

    #[test]
    fn large_text_attachment_is_left_out() {
        let body = multipart(
            "mixed",
            vec![leaf("text/plain", 10), attachment("text/csv", 3 * MIB)],
        );
        let plan = plan(&structure(1, 3 * MIB, body));
        assert!(!plan.contains(&Section::Part(vec![2])), "{plan:?}");
    }

    #[test]
    fn large_single_part_text_fetches_header_and_text() {
        let plan = plan(&structure(1, 3 * MIB, leaf("text/plain", 3 * MIB)));
        assert_eq!(plan, [Section::Header, Section::Text]);
    }

    #[test]
    fn large_single_part_attachment_fetches_the_header_only() {
        let plan = plan(&structure(1, 3 * MIB, attachment("application/zip", 3 * MIB)));
        assert_eq!(plan, [Section::Header]);
    }

    #[test]
    fn large_pgp_messages_are_fetched_whole() {
        let signed = multipart("signed", vec![report(), leaf("application/pgp-signature", 1)]);
        let encrypted = multipart(
            "encrypted",
            vec![
                leaf("application/pgp-encrypted", 1),
                leaf("application/octet-stream", 6 * MIB),
            ],
        );
        let plans = [
            plan(&structure(1, 6 * MIB, signed)),
            plan(&structure(2, 6 * MIB, encrypted)),
        ];
        assert_eq!(plans, [[Section::Full], [Section::Full]]);
    }

    #[test]
    fn readable_message_keeps_the_text_parts_and_their_alternative() {
        let (plan, sections) = report_sections();
        let readable = readable(&report(), &plan, &sections);
        let message = MessageParser::new().parse(&readable).unwrap();
        let read = (
            message.body_text(0).map(|t| t.into_owned()),
            message.body_html(0).map(|t| t.into_owned()),
            message.subject().map(str::to_owned),
        );
        assert_eq!(
            read,
            (
                Some("Café".to_owned()),
                Some("<p>Café</p>".to_owned()),
                Some("Report".to_owned()),
            )
        );
    }

    #[test]
    fn readable_message_lists_the_attachment_with_its_decoded_size() {
        let (plan, sections) = report_sections();
        let readable = readable(&report(), &plan, &sections);
        let message = MessageParser::new().parse(&readable).unwrap();
        let listed: Vec<_> = message
            .attachments()
            .map(|a| {
                let size = a.content_disposition().and_then(|d| d.attribute("size"));
                (
                    a.attachment_name().map(str::to_owned),
                    a.content_type().and_then(|t| t.subtype()).map(str::to_owned),
                    size.map(str::to_owned),
                    a.decoded_len(),
                )
            })
            .collect();
        let decoded = (5 * MIB / 4 * 3).to_string();
        assert_eq!(
            listed,
            [(
                Some("report.pdf".to_owned()),
                Some("pdf".to_owned()),
                Some(decoded),
                0
            )]
        );
    }

    #[test]
    fn left_out_part_without_a_mime_header_keeps_its_type() {
        let left = left_out(b"", &leaf("image/png", 9));
        assert_eq!(
            left,
            b"Content-Type: image/png\r\nContent-Disposition: inline; size=9\r\n\r\n"
        );
    }

    #[test]
    fn readable_message_drops_the_original_mime_header_fields() {
        let (plan, sections) = report_sections();
        let readable = String::from_utf8(readable(&report(), &plan, &sections)).unwrap();
        assert!(!readable.contains("outer"), "{readable}");
    }

    #[test]
    fn readable_boundary_occurs_in_no_part() {
        let (plan, mut sections) = report_sections();
        sections[2] = b"--=_rust-mail-0.1=\r\nContent-Type: text/html\r\n\r\n<script>".to_vec();
        let readable = readable(&report(), &plan, &sections);
        assert_eq!(html_of(&readable), Some("<p>Café</p>".to_owned()));
    }

    #[test]
    fn readable_single_part_is_its_header_and_text() {
        let header = b"Subject: Long\r\nContent-Type: text/plain\r\n\r\n".to_vec();
        let readable = readable(
            &leaf("text/plain", 5),
            &[Section::Header, Section::Text],
            &[header, b"hello".to_vec()],
        );
        assert_eq!(
            readable,
            b"Subject: Long\r\nContent-Type: text/plain\r\n\r\nhello"
        );
    }

    #[test]
    fn readable_message_without_text_is_its_header_with_the_size() {
        let header = b"Subject: Zip\r\nContent-Type: application/zip\r\n\r\n".to_vec();
        let readable = readable(&attachment("application/zip", 9), &[Section::Header], &[header]);
        assert_eq!(
            readable,
            b"Subject: Zip\r\nContent-Type: application/zip\r\n\
              Content-Disposition: inline; size=9\r\n\r\n"
        );
    }

    #[test]
    fn messages_with_the_same_plan_share_a_batch() {
        let small = |n| structure(n, 1000, leaf("text/plain", 900));
        let structures = [small(1), structure(3, 6 * MIB, report()), small(2)];
        let grouped: Vec<Vec<u32>> = batches(&structures)
            .iter()
            .map(|b| b.messages.iter().map(|s| s.uid.get()).collect())
            .collect();
        assert_eq!(grouped, [vec![1, 2], vec![3]]);
    }

    #[test]
    fn batches_stop_at_eight_mib() {
        let whole = |n| structure(n, 2 * MIB, leaf("text/plain", 2 * MIB));
        let structures: Vec<MessageStructure> = (1..=5).map(whole).collect();
        let sizes: Vec<usize> = batches(&structures).iter().map(|b| b.messages.len()).collect();
        assert_eq!(sizes, [4, 1]);
    }

    #[test]
    fn message_over_a_batch_goes_alone() {
        let text = |n| structure(n, 9 * MIB, leaf("text/plain", 9 * MIB));
        let structures = [text(1), text(2)];
        let sizes: Vec<usize> = batches(&structures).iter().map(|b| b.messages.len()).collect();
        assert_eq!(sizes, [1, 1]);
    }

    #[test]
    fn retries_widen_from_a_minute_to_a_day() {
        let waits: Vec<u64> = [1, 3, 4, 20, 21, 100]
            .into_iter()
            .map(|n| retry_after(n).as_secs() / 60)
            .collect();
        assert_eq!(waits, [1, 1, 15, 15, 1440, 1440]);
    }

    fn ready<T>(future: impl Future<Output = T>) -> T {
        match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("future is pending"),
        }
    }

    /// Fetches `uids` through [`Isolating`] from a server that can't send `broken`: what was
    /// found, and the UIDs of every fetch.
    fn isolate(uids: &[Uid], broken: u32) -> (Vec<u32>, Vec<Vec<u32>>) {
        let mut isolating = Isolating::new(uids);
        let (mut found, mut calls) = (Vec::new(), Vec::new());
        while let Some(batch) = isolating.next_batch() {
            let numbers: Vec<u32> = batch.iter().map(|u| u.get()).collect();
            calls.push(numbers.clone());
            let fetched = match numbers.contains(&broken) {
                true => Err(Error::Protocol("unreadable FETCH".into())),
                false => Ok(numbers),
            };
            found.extend(isolating.found(batch, fetched).unwrap());
        }
        found.sort_unstable();
        (found, calls)
    }

    #[test]
    fn unreadable_message_is_isolated_by_splitting_its_batch() {
        let uids: Vec<Uid> = (1..=8).map(uid).collect();
        assert_eq!(isolate(&uids, 6).0, [1, 2, 3, 4, 5, 7, 8]);
    }

    #[test]
    fn splitting_refetches_only_the_halves_that_failed() {
        let uids: Vec<Uid> = (1..=8).map(uid).collect();
        let (_, calls) = isolate(&uids, 6);
        let expected: [&[u32]; 7] = [
            &[1, 2, 3, 4, 5, 6, 7, 8],
            &[1, 2, 3, 4],
            &[5, 6, 7, 8],
            &[5, 6],
            &[5],
            &[6],
            &[7, 8],
        ];
        assert_eq!(calls, expected);
    }

    #[test]
    fn lost_connection_is_not_split() {
        let uids: Vec<Uid> = (1..=4).map(uid).collect();
        let mut isolating = Isolating::new(&uids);
        let batch = isolating.next_batch().unwrap();
        let lost: Result<Vec<u32>> = Err(Error::Network("reset".into()));
        let result = isolating.found(batch, lost);
        assert_eq!(
            (result, isolating.next_batch()),
            (Err(Error::Network("reset".into())), None)
        );
    }

    #[test]
    fn reservation_waits_until_the_bytes_fit() {
        let budget = ByteBudget::new(16);
        let first = ready(budget.reserve(10));
        let mut second = pin!(budget.reserve(10));
        let mut cx = Context::from_waker(Waker::noop());
        let before = second.as_mut().poll(&mut cx).is_pending();
        drop(first);
        let after = second.as_mut().poll(&mut cx).is_ready();
        assert_eq!((before, after), (true, true));
    }

    #[test]
    fn reservation_over_the_budget_takes_all_of_it() {
        let budget = ByteBudget::new(16);
        let large = ready(budget.reserve(100));
        let mut small = pin!(budget.reserve(1));
        let blocked = small
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending();
        drop(large);
        assert!(blocked);
    }

    struct Woken(AtomicBool);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn released_reservation_wakes_the_waiting_one() {
        let woken = Arc::new(Woken(AtomicBool::new(false)));
        let waker = Waker::from(woken.clone());
        let budget = ByteBudget::new(16);
        let held = ready(budget.reserve(16));
        let mut waiting = pin!(budget.reserve(1));
        let _ = waiting.as_mut().poll(&mut Context::from_waker(&waker));
        drop(held);
        assert!(woken.0.load(Ordering::SeqCst));
    }
}
