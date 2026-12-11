use std::time::SystemTime;

use engine::{
    AccountId, FlagUpdate, LocalStore, Mailbox, MailboxId, MessageId, MessageSummary, Queued, SavedDraft,
    Uid, WantedBody,
};

use crate::{Error, Store};

impl From<Error> for engine::Error {
    fn from(error: Error) -> Self {
        match error {
            Error::NoSuchMessage(_) => engine::Error::NotFound(error.to_string()),
            _ => engine::Error::Store(error.to_string()),
        }
    }
}

impl LocalStore for Store {
    fn mailboxes(&self, account: AccountId) -> engine::Result<Vec<(MailboxId, Mailbox)>> {
        Ok(Store::mailboxes(self, account)?)
    }

    fn save_mailbox(&mut self, account: AccountId, mailbox: &Mailbox) -> engine::Result<MailboxId> {
        Ok(Store::save_mailbox(self, account, mailbox)?)
    }

    fn remove_mailbox(&mut self, mailbox: MailboxId) -> engine::Result<()> {
        Ok(Store::remove_mailbox(self, mailbox)?)
    }

    fn known_uids(&self, mailbox: MailboxId) -> engine::Result<Vec<Uid>> {
        Ok(Store::known_uids(self, mailbox)?)
    }

    fn history_below(&self, mailbox: MailboxId) -> engine::Result<Option<Uid>> {
        Ok(Store::history_below(self, mailbox)?)
    }

    fn set_history_below(&mut self, mailbox: MailboxId, below: Option<Uid>) -> engine::Result<()> {
        Ok(Store::set_history_below(self, mailbox, below)?)
    }

    fn add_messages(&mut self, mailbox: MailboxId, messages: &[MessageSummary]) -> engine::Result<()> {
        Store::add_messages(self, mailbox, messages)?;
        Ok(())
    }

    fn update_flags(&mut self, mailbox: MailboxId, updates: &[FlagUpdate]) -> engine::Result<()> {
        Ok(Store::update_flags(self, mailbox, updates)?)
    }

    fn remove_messages(&mut self, mailbox: MailboxId, uids: &[Uid]) -> engine::Result<()> {
        Ok(Store::remove_messages(self, mailbox, uids)?)
    }

    fn body(&self, message: MessageId) -> engine::Result<Option<Vec<u8>>> {
        Ok(Store::body(self, message)?)
    }

    fn copy_of(&self, message: MessageId) -> engine::Result<Option<(Mailbox, Uid)>> {
        Ok(Store::copy_of(self, message)?)
    }

    fn save_body(&mut self, message: MessageId, raw: &[u8]) -> engine::Result<()> {
        Ok(Store::save_body(self, message, raw)?)
    }

    fn source(&self, message: MessageId) -> engine::Result<Option<Vec<u8>>> {
        Ok(Store::source(self, message)?)
    }

    fn save_text_parts(&mut self, message: MessageId, readable: &[u8]) -> engine::Result<()> {
        Ok(Store::save_text_parts(self, message, readable)?)
    }

    fn bodies_wanted(
        &self,
        mailbox: MailboxId,
        now: SystemTime,
        limit: usize,
    ) -> engine::Result<Vec<WantedBody>> {
        Ok(Store::bodies_wanted(self, mailbox, now, limit)?)
    }

    fn body_failed(&mut self, message: MessageId, failures: u32, retry_at: SystemTime) -> engine::Result<()> {
        Ok(Store::body_failed(self, message, failures, retry_at)?)
    }

    fn next_action(&self, account: AccountId) -> engine::Result<Option<Queued>> {
        Ok(Store::next_action(self, account)?)
    }

    fn dequeue(&mut self, id: u64) -> engine::Result<()> {
        Ok(Store::dequeue(self, id)?)
    }

    fn defer(&mut self, id: u64, deferrals: u32, retry_at: SystemTime) -> engine::Result<()> {
        Ok(Store::defer(self, id, deferrals, retry_at)?)
    }

    fn give_up(&mut self, id: u64, error: &engine::Error) -> engine::Result<()> {
        Ok(Store::give_up(self, id, &error.to_string())?)
    }

    fn draft_saved(
        &mut self,
        account: AccountId,
        id: u64,
        draft: u64,
        versions: &[SavedDraft],
    ) -> engine::Result<Vec<SavedDraft>> {
        Ok(Store::draft_saved(self, account, id, draft, versions)?)
    }

    fn cancel_draft(&mut self, account: AccountId, draft: u64) -> engine::Result<Vec<SavedDraft>> {
        Ok(Store::cancel_draft(self, account, draft)?)
    }

    fn forget_draft(&mut self, account: AccountId, draft: u64) -> engine::Result<()> {
        Ok(Store::forget_draft(self, account, draft)?)
    }

    fn settle_moves(&mut self, mailbox: MailboxId) -> engine::Result<()> {
        Ok(Store::settle_moves(self, mailbox)?)
    }
}
