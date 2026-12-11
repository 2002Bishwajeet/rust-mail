use std::time::SystemTime;

use engine::{AccountId, Answer, AttachedFile, LocalDraft, MessageId};
use rusqlite::{OptionalExtension, Row, params};

use crate::messages::{FIELD, RECORD, decode_addresses, encode_addresses, unix_seconds};
use crate::{Result, Store};

const ANSWERS: [(Answer, &str); 3] = [
    (Answer::Reply, "reply"),
    (Answer::ReplyAll, "reply-all"),
    (Answer::Forward, "forward"),
];

const DRAFT_COLUMNS: &str = "id, account_id, answers_message, answer, sender, recipients, cc, bcc, \
    subject, body, quoted, in_reply_to, refs, attachments, sending";

impl Store {
    /// Saves `draft` in place of the version saved before.
    pub fn put_draft(&mut self, draft: &LocalDraft) -> Result<()> {
        let (answers_message, answer) = match draft.answers {
            Some((message, answer)) => (Some(message.0), Some(answer_name(answer))),
            None => (None, None),
        };
        self.conn
            .prepare_cached(&format!(
                "INSERT OR REPLACE INTO drafts ({DRAFT_COLUMNS}, saved_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)"
            ))?
            .execute(params![
                draft.id,
                draft.account.0,
                answers_message,
                answer,
                encode_addresses(std::slice::from_ref(&draft.from)),
                encode_addresses(&draft.to),
                encode_addresses(&draft.cc),
                encode_addresses(&draft.bcc),
                draft.subject,
                draft.text,
                draft.quoted,
                draft.in_reply_to,
                draft.references.join(" "),
                encode_files(&draft.attachments),
                draft.sending,
                unix_seconds(SystemTime::now()),
            ])?;
        Ok(())
    }

    pub fn draft(&self, id: u64) -> Result<Option<LocalDraft>> {
        let sql = format!("SELECT {DRAFT_COLUMNS} FROM drafts WHERE id = ?1");
        Ok(self.conn.query_row(&sql, [id], draft).optional()?)
    }

    /// The draft of `account` that answers `answers` that way, or the newest new message when
    /// `answers` is `None`, unless it is being sent.
    pub fn draft_for(
        &self,
        account: AccountId,
        answers: Option<(MessageId, Answer)>,
    ) -> Result<Option<LocalDraft>> {
        let (message, answer) = match answers {
            Some((message, answer)) => (Some(message.0), Some(answer_name(answer))),
            None => (None, None),
        };
        let sql = format!(
            "SELECT {DRAFT_COLUMNS} FROM drafts WHERE account_id = ?1 AND sending = 0
             AND answers_message IS ?2 AND answer IS ?3 ORDER BY saved_at DESC, id DESC LIMIT 1"
        );
        Ok(self
            .conn
            .query_row(&sql, params![account.0, message, answer], draft)
            .optional()?)
    }

    /// The drafts of `account` handed over to be sent, oldest first.
    pub fn drafts_to_send(&self, account: AccountId) -> Result<Vec<LocalDraft>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DRAFT_COLUMNS} FROM drafts WHERE account_id = ?1 AND sending = 1 ORDER BY saved_at, id"
        ))?;
        let drafts = stmt.query_map([account.0], draft)?;
        Ok(drafts.collect::<rusqlite::Result<_>>()?)
    }

    pub fn remove_draft(&mut self, id: u64) -> Result<()> {
        self.conn.execute("DELETE FROM drafts WHERE id = ?1", [id])?;
        Ok(())
    }
}

fn answer_name(answer: Answer) -> &'static str {
    ANSWERS
        .iter()
        .find(|(known, _)| *known == answer)
        .map_or("reply", |(_, name)| name)
}

fn draft(row: &Row) -> rusqlite::Result<LocalDraft> {
    let answer: Option<String> = row.get(3)?;
    let answer = ANSWERS
        .iter()
        .find(|(_, name)| Some(*name) == answer.as_deref())
        .map(|(answer, _)| *answer);
    let answers = row
        .get::<_, Option<u64>>(2)?
        .zip(answer)
        .map(|(message, answer)| (MessageId(message), answer));
    let refs: String = row.get(12)?;
    Ok(LocalDraft {
        id: row.get(0)?,
        account: AccountId(row.get(1)?),
        answers,
        from: decode_addresses(&row.get::<_, String>(4)?)
            .into_iter()
            .next()
            .unwrap_or(engine::Address {
                name: None,
                email: String::new(),
            }),
        to: decode_addresses(&row.get::<_, String>(5)?),
        cc: decode_addresses(&row.get::<_, String>(6)?),
        bcc: decode_addresses(&row.get::<_, String>(7)?),
        subject: row.get(8)?,
        text: row.get(9)?,
        quoted: row.get(10)?,
        in_reply_to: row.get(11)?,
        references: refs.split_whitespace().map(String::from).collect(),
        attachments: decode_files(&row.get::<_, String>(13)?),
        sending: row.get(14)?,
    })
}

fn encode_files(files: &[AttachedFile]) -> String {
    let records: Vec<String> = files
        .iter()
        .map(|file| format!("{}{FIELD}{}{FIELD}{}", file.path, file.name, file.size))
        .collect();
    records.join(&RECORD.to_string())
}

fn decode_files(text: &str) -> Vec<AttachedFile> {
    text.split(RECORD)
        .filter_map(|record| {
            let mut fields = record.split(FIELD);
            Some(AttachedFile {
                path: fields.next()?.to_owned(),
                name: fields.next()?.to_owned(),
                size: fields.next()?.parse().ok()?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use engine::{Account, Address, Identities, Identity, TlsMode};
    use tempfile::TempDir;

    use super::*;
    use crate::{KeySource, TestKey};

    fn store(dir: &TempDir) -> Store {
        let mut store = Store::open(&dir.path().join("mail.db"), &TestKey.key().unwrap()).unwrap();
        store
            .save_account(&Account {
                id: AccountId(1),
                host: "localhost".into(),
                port: 993,
                tls: TlsMode::Implicit,
                username: "me".into(),
                identities: Identities::new(Identity {
                    name: None,
                    email: "me@example.com".into(),
                    reply_to: None,
                    signature: String::new(),
                }),
            })
            .unwrap();
        store
    }

    fn person(email: &str) -> Address {
        Address {
            name: Some("Someone, Else".into()),
            email: email.into(),
        }
    }

    fn draft(id: u64, answers: Option<(MessageId, Answer)>) -> LocalDraft {
        LocalDraft {
            id,
            account: AccountId(1),
            answers,
            from: person("me@example.com"),
            to: vec![person("to@example.com")],
            cc: vec![person("cc@example.com")],
            bcc: vec![person("bcc@example.com"), person("bcc2@example.com")],
            subject: "Re: plans".into(),
            text: "Sounds good.\n\nAda".into(),
            quoted: "\n\nOn Monday, Bob wrote:\n> Lunch?".into(),
            in_reply_to: Some("m1@example.com".into()),
            references: vec!["m0@example.com".into(), "m1@example.com".into()],
            attachments: vec![
                AttachedFile {
                    path: "/home/ada/notes, final.pdf".into(),
                    name: "notes, final.pdf".into(),
                    size: 2_400_000,
                },
                AttachedFile {
                    path: "/tmp/a.png".into(),
                    name: "a.png".into(),
                    size: 7,
                },
            ],
            sending: false,
        }
    }

    #[test]
    fn a_saved_draft_reads_back_whole() {
        let dir = TempDir::new().unwrap();
        let mut store = store(&dir);
        let saved = draft(4, Some((MessageId(9), Answer::ReplyAll)));
        store.put_draft(&saved).unwrap();
        assert_eq!(store.draft(4).unwrap(), Some(saved));
    }

    #[test]
    fn saving_again_replaces_the_draft() {
        let dir = TempDir::new().unwrap();
        let mut store = store(&dir);
        store.put_draft(&draft(4, None)).unwrap();
        let edited = LocalDraft {
            text: "Edited".into(),
            attachments: Vec::new(),
            ..draft(4, None)
        };
        store.put_draft(&edited).unwrap();
        assert_eq!(store.draft(4).unwrap(), Some(edited));
    }

    #[test]
    fn the_draft_for_a_message_is_the_one_answering_it_that_way() {
        let dir = TempDir::new().unwrap();
        let mut store = store(&dir);
        store
            .put_draft(&draft(1, Some((MessageId(9), Answer::Reply))))
            .unwrap();
        store
            .put_draft(&draft(2, Some((MessageId(9), Answer::Forward))))
            .unwrap();
        store
            .put_draft(&draft(3, Some((MessageId(8), Answer::Reply))))
            .unwrap();
        store.put_draft(&draft(4, None)).unwrap();
        let id = |answers| store.draft_for(AccountId(1), answers).unwrap().map(|d| d.id);
        assert_eq!(
            [
                id(Some((MessageId(9), Answer::Reply))),
                id(Some((MessageId(9), Answer::ReplyAll))),
                id(None)
            ],
            [Some(1), None, Some(4)]
        );
    }

    #[test]
    fn a_draft_being_sent_is_not_offered_for_editing() {
        let dir = TempDir::new().unwrap();
        let mut store = store(&dir);
        let sending = LocalDraft {
            sending: true,
            ..draft(1, None)
        };
        store.put_draft(&sending).unwrap();
        assert_eq!(
            (
                store.draft_for(AccountId(1), None).unwrap(),
                store.drafts_to_send(AccountId(1)).unwrap()
            ),
            (None, vec![sending])
        );
    }

    #[test]
    fn a_removed_draft_is_gone() {
        let dir = TempDir::new().unwrap();
        let mut store = store(&dir);
        store.put_draft(&draft(1, None)).unwrap();
        store.remove_draft(1).unwrap();
        assert_eq!(store.draft(1).unwrap(), None);
    }

    #[test]
    fn draft_ids_handed_out_later_are_above_every_kept_draft() {
        let dir = TempDir::new().unwrap();
        let mut store = store(&dir);
        store.put_draft(&draft(41, None)).unwrap();
        drop(store);
        let mut store = Store::open(&dir.path().join("mail.db"), &TestKey.key().unwrap()).unwrap();
        assert_eq!(store.next_draft_id(), 42);
    }
}
