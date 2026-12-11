use engine::{MessageId, Query, ServerHit, Term};
use rusqlite::types::Value;
use rusqlite::{OptionalExtension, params, params_from_iter};

use crate::messages::{FIRST_COPY, FLAGGED, MESSAGE_COLUMNS, SEEN, stored_message};
use crate::{Result, Store, StoredMessage};

const IN_INDEX: &str = "m.id IN (SELECT rowid FROM search WHERE search MATCH ?)";

/// How search results are sorted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// Best match first, or newest first for a query without words.
    #[default]
    Relevance,
    Newest,
}

/// What a search found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// The first stored copy of each message.
    pub messages: Vec<StoredMessage>,
    /// No message matched every word, so `messages` match any of them ([`Query::any_word`]).
    pub any_word: bool,
    /// Messages that only the server has, from [`Store::widen`].
    pub server: Vec<ServerHit>,
}

impl Store {
    /// Up to `limit` messages matching `query`. A word or phrase matches the words starting with
    /// it in the sender, recipients, subject or body, whatever their case and accents; a
    /// one-letter word matches only itself, since as a prefix it would match nearly every
    /// message. When no message matches every word, those matching any word are found instead.
    /// An empty query finds the newest messages.
    pub fn search(&self, query: &Query, order: Order, limit: usize) -> Result<Found> {
        let messages = self.matching(query, order, limit)?;
        if let (true, Some(any_word)) = (messages.is_empty(), query.any_word()) {
            let messages = self.matching(&any_word, order, limit)?;
            return Ok(Found {
                any_word: !messages.is_empty(),
                messages,
                server: Vec::new(),
            });
        }
        Ok(Found {
            messages,
            ..Found::default()
        })
    }

    /// Adds the server's `hits` for `query` that `found` lacks: as the stored message when the
    /// store holds it under the same UIDVALIDITY and it could match `query`, else as they are. A
    /// stored message whose body is fetched is added only if it matches; one whose body is not
    /// only if what the store knows of it doesn't rule it out. What was found stays, so a server
    /// search only widens the results.
    pub fn widen(&self, query: &Query, found: &mut Found, hits: Vec<ServerHit>) -> Result<()> {
        let mut stored = self.conn.prepare_cached(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM mailbox_messages c JOIN messages m ON m.id = c.message_id
             JOIN mailboxes b ON b.id = c.mailbox_id
             WHERE b.account_id = ?1 AND b.name = ?2 AND b.uid_validity = ?3 AND c.uid = ?4"
        ))?;
        let unfetched = unfetched_body(query, true);
        for hit in hits {
            let message = stored
                .query_row(
                    params![
                        hit.account.0,
                        hit.mailbox,
                        hit.uid_validity.get(),
                        hit.summary.uid.get()
                    ],
                    stored_message,
                )
                .optional()?;
            match message {
                Some(message) if !found.messages.iter().any(|m| m.id == message.id) => {
                    let possible = match message.body_fetched {
                        true => query,
                        false => &unfetched,
                    };
                    if self.could_match(possible, message.id)? {
                        found.messages.push(message);
                    }
                }
                None if !found.server.contains(&hit) => found.server.push(hit),
                _ => {}
            }
        }
        Ok(())
    }

    fn could_match(&self, query: &Query, id: MessageId) -> Result<bool> {
        Ok(!self.select(query, Order::Newest, 1, Some(id))?.is_empty())
    }

    fn matching(&self, query: &Query, order: Order, limit: usize) -> Result<Vec<StoredMessage>> {
        self.select(query, order, limit, None)
    }

    fn select(
        &self,
        query: &Query,
        order: Order,
        limit: usize,
        only: Option<MessageId>,
    ) -> Result<Vec<StoredMessage>> {
        let parts = match query {
            Query::And(parts) => parts.as_slice(),
            query => std::slice::from_ref(query),
        };
        let (ranked, filters): (Vec<&Query>, Vec<&Query>) =
            parts.iter().partition(|part| fts(part).is_some());
        let mut params = Vec::new();
        let mut conditions = Vec::new();
        let source = match ranked.is_empty() {
            true => "messages m",
            false => {
                let expressions: Vec<String> = ranked.iter().filter_map(|part| fts(part)).collect();
                params.push(Value::Text(expressions.join(" AND ")));
                conditions.push("search MATCH ?".to_owned());
                "search JOIN messages m ON m.id = search.rowid"
            }
        };
        conditions.extend(filters.iter().map(|filter| condition(filter, &mut params)));
        if let Some(id) = only {
            params.push(Value::Integer(i64::try_from(id.0).unwrap_or(i64::MAX)));
            conditions.push("m.id = ?".to_owned());
        }
        conditions.push("1".to_owned());
        let sort = match (order, ranked.is_empty()) {
            (Order::Relevance, false) => "search.rank",
            _ => "m.date DESC, m.id DESC",
        };
        params.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {MESSAGE_COLUMNS} FROM {source} {FIRST_COPY} WHERE {} ORDER BY {sort} LIMIT ?",
            conditions.join(" AND ")
        ))?;
        let rows = stmt.query_map(params_from_iter(params), stored_message)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// What `query` asks of a message whose body is not fetched: words that must match may be in the
/// body and an attachment may be there, so they are taken to match; negated, they must still be
/// absent from what is stored.
fn unfetched_body(query: &Query, positive: bool) -> Query {
    match query {
        Query::And(parts) => Query::And(parts.iter().map(|p| unfetched_body(p, positive)).collect()),
        Query::Or(parts) => Query::Or(parts.iter().map(|p| unfetched_body(p, positive)).collect()),
        Query::Not(inner) => Query::Not(Box::new(unfetched_body(inner, !positive))),
        Query::Term(Term::Text(_) | Term::Body(_) | Term::HasAttachment) if positive => {
            Query::And(Vec::new())
        }
        Query::Term(_) => query.clone(),
    }
}

/// The FTS5 expression for a query made only of words and phrases, `AND` and `OR`.
fn fts(query: &Query) -> Option<String> {
    let (parts, joiner) = match query {
        Query::Term(term) => return phrase(term),
        Query::And(parts) => (parts, " AND "),
        Query::Or(parts) => (parts, " OR "),
        Query::Not(_) => return None,
    };
    let expressions = parts.iter().map(fts).collect::<Option<Vec<_>>>()?;
    (!expressions.is_empty()).then(|| format!("({})", expressions.join(joiner)))
}

/// A word or phrase as a quoted FTS5 phrase, so user input never parses as FTS5 syntax, in its
/// column, its last word a prefix unless it is a single letter.
fn phrase(term: &Term) -> Option<String> {
    let (column, text) = match term {
        Term::Text(text) => ("", text),
        Term::From(text) => ("sender : ", text),
        Term::To(text) => ("recipients : ", text),
        Term::Subject(text) => ("subject : ", text),
        Term::Body(text) => ("body : ", text),
        _ => return None,
    };
    let last_word = text
        .split(|c: char| !c.is_alphanumeric())
        .rfind(|w| !w.is_empty());
    let prefix = match last_word?.chars().nth(1) {
        Some(_) => "*",
        None => "",
    };
    Some(format!("{column}\"{}\"{prefix}", text.replace('"', "\"\"")))
}

/// The SQL condition for `query` over `m`, a message, and `c`, its first copy.
fn condition(query: &Query, params: &mut Vec<Value>) -> String {
    let (parts, joiner, empty) = match query {
        Query::Term(term) => return term_condition(term, params),
        Query::Not(inner) => return format!("NOT ({})", condition(inner, params)),
        Query::And(parts) => (parts, " AND ", "1"),
        Query::Or(parts) => (parts, " OR ", "0"),
    };
    if let Some(expression) = fts(query) {
        params.push(Value::Text(expression));
        return IN_INDEX.to_owned();
    }
    if parts.is_empty() {
        return empty.to_owned();
    }
    let conditions: Vec<String> = parts.iter().map(|part| condition(part, params)).collect();
    format!("({})", conditions.join(joiner))
}

fn term_condition(term: &Term, params: &mut Vec<Value>) -> String {
    let (sql, param) = match term {
        Term::HasAttachment => (
            "EXISTS (SELECT 1 FROM attachments a WHERE a.message_id = m.id)".to_owned(),
            None,
        ),
        Term::Unread => (format!("(c.flags & {SEEN} = 0)"), None),
        Term::Read => (format!("(c.flags & {SEEN} != 0)"), None),
        Term::Starred => (format!("(c.flags & {FLAGGED} != 0)"), None),
        Term::Before(day) => (
            "IFNULL(m.date < ?, 0)".to_owned(),
            Some(Value::Integer(day.unix_seconds())),
        ),
        Term::After(day) => (
            "IFNULL(m.date >= ?, 0)".to_owned(),
            Some(Value::Integer(day.unix_seconds())),
        ),
        text => match phrase(text) {
            Some(expression) => (IN_INDEX.to_owned(), Some(Value::Text(expression))),
            None => ("0".to_owned(), None),
        },
    };
    params.extend(param);
    sql
}
