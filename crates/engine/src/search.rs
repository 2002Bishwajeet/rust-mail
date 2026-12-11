use std::iter::Peekable;
use std::str::Chars;
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::civil::Date;

/// A search, parsed from what the user typed: words and `"phrases"` that match words starting
/// with them, Gmail-style operators (`from:`, `to:`, `subject:`, `body:`, `has:attachment`,
/// `is:unread`, `is:read`, `is:starred`, `before:`, `after:`), `OR`, parentheses and `-` for
/// negation. Juxtaposed parts must all match; `OR` binds tighter, so `a b OR c` is `a (b OR c)`.
/// Text that is not an operator, such as `Re:`, is searched for as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    /// Every part matches. With no parts it matches every message.
    And(Vec<Query>),
    /// Some part matches. With no parts it matches no message.
    Or(Vec<Query>),
    Not(Box<Query>),
    Term(Term),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    /// In the sender, recipients, subject or body.
    Text(String),
    From(String),
    /// In To or Cc.
    To(String),
    Subject(String),
    Body(String),
    HasAttachment,
    Unread,
    Read,
    Starred,
    /// Dated before the start of this day, UTC.
    Before(Day),
    /// Dated on or after this day, UTC.
    After(Day),
}

/// A calendar day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Day(Date);

/// What [`Query::matches`] looks at in a message.
#[derive(Debug, Clone, Default)]
pub struct Searchable {
    pub from: String,
    pub to: String,
    pub subject: String,
    pub body: String,
    pub unread: bool,
    pub starred: bool,
    pub has_attachment: bool,
    pub date: Option<SystemTime>,
}

/// How deep `-` and parentheses nest before further ones are dropped, so that a query can't
/// recurse the parser, or whatever walks the query, off the stack.
const MAX_DEPTH: usize = 32;

const EVERYTHING: Query = Query::And(Vec::new());
const NOTHING: Query = Query::Or(Vec::new());

impl Query {
    pub fn parse(input: &str) -> Query {
        Parser {
            tokens: tokens(input).into_iter().peekable(),
            depth: 0,
        }
        .sequence(false)
    }

    /// Whether nothing was typed that selects messages: the query matches every message.
    pub fn is_empty(&self) -> bool {
        *self == EVERYTHING
    }

    /// The query to try when nothing matches this one: its words and phrases each optional but
    /// at least one required, its operators still required. `None` when it has fewer than two
    /// words.
    pub fn any_word(&self) -> Option<Query> {
        let Query::And(parts) = self else {
            return None;
        };
        let (words, rest): (Vec<Query>, Vec<Query>) = parts
            .iter()
            .cloned()
            .partition(|part| matches!(part, Query::Term(Term::Text(_))));
        (words.len() > 1).then(|| and(rest.into_iter().chain([or(words)]).collect()))
    }

    /// The query for an IMAP SEARCH (RFC 9051 §6.4.4) that finds at least every message this one
    /// matches. What IMAP can't express, such as `has:attachment`, is left out so that it widens
    /// the search, also under negation; dates widen by a day, since IMAP compares them in the
    /// sender's time zone.
    pub fn for_server(&self) -> Query {
        widened(self, true)
    }

    /// Whether `message` matches, a word matching each word that starts with it. Unlike the
    /// store's search it does not fold accents.
    pub fn matches(&self, message: &Searchable) -> bool {
        match self {
            Query::And(parts) => parts.iter().all(|part| part.matches(message)),
            Query::Or(parts) => parts.iter().any(|part| part.matches(message)),
            Query::Not(inner) => !inner.matches(message),
            Query::Term(term) => term.matches(message),
        }
    }
}

impl Term {
    fn matches(&self, message: &Searchable) -> bool {
        let seconds = message
            .date
            .and_then(|date| date.duration_since(UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_secs()).ok());
        match self {
            Term::Text(text) => [&message.from, &message.to, &message.subject, &message.body]
                .iter()
                .any(|field| contains_words(field, text)),
            Term::From(text) => contains_words(&message.from, text),
            Term::To(text) => contains_words(&message.to, text),
            Term::Subject(text) => contains_words(&message.subject, text),
            Term::Body(text) => contains_words(&message.body, text),
            Term::HasAttachment => message.has_attachment,
            Term::Unread => message.unread,
            Term::Read => !message.unread,
            Term::Starred => message.starred,
            Term::Before(day) => seconds.is_some_and(|s| s < day.unix_seconds()),
            Term::After(day) => seconds.is_some_and(|s| s >= day.unix_seconds()),
        }
    }
}

impl Day {
    /// `None` for a day that doesn't exist, or a year outside 1 to 9999.
    pub fn new(year: i16, month: i8, day: i8) -> Option<Day> {
        (1..=9999)
            .contains(&year)
            .then(|| Date::new(year, month, day).ok().map(Day))
            .flatten()
    }

    /// `2026-03-15` or `2026/3/15`.
    fn parse(text: &str) -> Option<Day> {
        let date = Date::strptime("%Y-%m-%d", text.replace('/', "-")).ok()?;
        Day::new(date.year(), date.month(), date.day())
    }

    pub fn year(self) -> i16 {
        self.0.year()
    }

    pub fn month(self) -> i8 {
        self.0.month()
    }

    pub fn day(self) -> i8 {
        self.0.day()
    }

    /// Seconds from 1970-01-01 UTC to the start of the day, UTC.
    pub fn unix_seconds(self) -> i64 {
        self.0.duration_since(Date::constant(1970, 1, 1)).as_secs()
    }

    fn next(self) -> Day {
        self.0.tomorrow().map_or(self, Day)
    }

    fn previous(self) -> Day {
        self.0.yesterday().map_or(self, Day)
    }
}

/// Whether `field` has a run of words matching those of `text`: equal, the last only starting
/// with its counterpart, unless that is a single letter.
fn contains_words(field: &str, text: &str) -> bool {
    let wanted = words(text);
    let Some((last, before)) = wanted.split_last() else {
        return false;
    };
    let field = words(field);
    field.windows(wanted.len()).any(|run| {
        run[..before.len()] == *before
            && match last.chars().nth(1) {
                Some(_) => run[before.len()].starts_with(last.as_str()),
                None => run[before.len()] == *last,
            }
    })
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn widened(query: &Query, positive: bool) -> Query {
    match query {
        Query::And(parts) => and(parts.iter().map(|part| widened(part, positive)).collect()),
        Query::Or(parts) => or(parts.iter().map(|part| widened(part, positive)).collect()),
        Query::Not(inner) => not(widened(inner, !positive)),
        Query::Term(term) => match (term, positive) {
            (Term::Unread | Term::Read | Term::Starred, _) => Query::Term(term.clone()),
            (Term::HasAttachment, true) => EVERYTHING,
            (Term::Before(day), true) => Query::Term(Term::Before(day.next())),
            (Term::After(day), true) => Query::Term(Term::After(day.previous())),
            // IMAP matches substrings, more than the words matched locally.
            (_, true) => Query::Term(term.clone()),
            (_, false) => NOTHING,
        },
    }
}

fn and(parts: Vec<Query>) -> Query {
    let mut flat = Vec::new();
    for part in parts {
        match part {
            Query::And(inner) => flat.extend(inner),
            nothing if nothing == NOTHING => return NOTHING,
            part => flat.push(part),
        }
    }
    single(flat).unwrap_or_else(Query::And)
}

fn or(parts: Vec<Query>) -> Query {
    let mut flat = Vec::new();
    for part in parts {
        match part {
            Query::Or(inner) => flat.extend(inner),
            everything if everything == EVERYTHING => return EVERYTHING,
            part => flat.push(part),
        }
    }
    single(flat).unwrap_or_else(Query::Or)
}

/// The only part, or the parts back to build a group of.
fn single(mut parts: Vec<Query>) -> Result<Query, Vec<Query>> {
    match parts.len() {
        1 => Ok(parts.remove(0)),
        _ => Err(parts),
    }
}

fn not(query: Query) -> Query {
    match query {
        Query::Not(inner) => *inner,
        everything if everything == EVERYTHING => NOTHING,
        nothing if nothing == NOTHING => EVERYTHING,
        query => Query::Not(Box::new(query)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Open,
    Close,
    Not,
    Or,
    Word(String),
    Phrase(String),
}

fn tokens(input: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '(' => tokens.push(Token::Open),
            ')' => tokens.push(Token::Close),
            '"' => tokens.push(Token::Phrase(quoted(&mut chars))),
            '-' => {
                if chars.peek().is_some_and(|next| !next.is_whitespace()) {
                    tokens.push(Token::Not);
                }
            }
            c if c.is_whitespace() => {}
            c => {
                let mut word = String::from(c);
                while let Some(&next) = chars.peek() {
                    if next.is_whitespace() || next == '(' || next == ')' {
                        break;
                    }
                    chars.next();
                    if next == '"' && word.ends_with(':') {
                        word.push_str(&quoted(&mut chars));
                        break;
                    }
                    word.push(next);
                }
                match word.as_str() {
                    "OR" => tokens.push(Token::Or),
                    "AND" => {}
                    _ => tokens.push(Token::Word(word)),
                }
            }
        }
    }
    tokens
}

/// The text up to the closing quote, or to the end when there is none.
fn quoted(chars: &mut Peekable<Chars>) -> String {
    chars.by_ref().take_while(|&c| c != '"').collect()
}

struct Parser {
    tokens: Peekable<std::vec::IntoIter<Token>>,
    /// The `-` and `(` the part being parsed is inside.
    depth: usize,
}

impl Parser {
    /// Parts up to the end, or with `nested`, to the closing parenthesis. A stray closing
    /// parenthesis is skipped.
    fn sequence(&mut self, nested: bool) -> Query {
        let mut parts = Vec::new();
        while let Some(token) = self.tokens.peek() {
            if *token == Token::Close {
                self.tokens.next();
                if nested {
                    break;
                }
                continue;
            }
            parts.extend(self.alternatives());
        }
        and(parts)
    }

    fn alternatives(&mut self) -> Option<Query> {
        let mut options: Vec<Query> = self.unary().into_iter().collect();
        while self.tokens.next_if_eq(&Token::Or).is_some() {
            options.extend(self.unary());
        }
        (!options.is_empty()).then(|| or(options))
    }

    /// One negated or plain part; `None`, having consumed the token, for one that selects
    /// nothing such as a dangling `OR` or a `-` or `(` past [`MAX_DEPTH`], and without consuming
    /// it at a closing parenthesis.
    fn unary(&mut self) -> Option<Query> {
        let token = self.tokens.next_if(|token| *token != Token::Close)?;
        if matches!(token, Token::Not | Token::Open) {
            if self.depth == MAX_DEPTH {
                return None;
            }
            self.depth += 1;
        }
        let part = match token {
            Token::Not => self.unary().map(not),
            Token::Open => Some(self.sequence(true)).filter(|group| !group.is_empty()),
            Token::Or | Token::Close => return None,
            Token::Word(word) => return term(&word),
            Token::Phrase(phrase) => return text(phrase),
        };
        self.depth -= 1;
        part
    }
}

fn term(word: &str) -> Option<Query> {
    let Some((key, value)) = word.split_once(':').filter(|(_, value)| !value.is_empty()) else {
        return text(word.to_owned());
    };
    let field = |make: fn(String) -> Term| has_words(value).then(|| make(value.to_owned()));
    let term = match (key.to_lowercase().as_str(), value.to_lowercase().as_str()) {
        ("from", _) => field(Term::From),
        ("to", _) => field(Term::To),
        ("subject", _) => field(Term::Subject),
        ("body", _) => field(Term::Body),
        ("has", "attachment") => Some(Term::HasAttachment),
        ("is", "unread") => Some(Term::Unread),
        ("is", "read") => Some(Term::Read),
        ("is", "starred" | "flagged") => Some(Term::Starred),
        ("before", _) => Day::parse(value).map(Term::Before),
        ("after", _) => Day::parse(value).map(Term::After),
        _ => None,
    };
    match term {
        Some(term) => Some(Query::Term(term)),
        None => text(word.to_owned()),
    }
}

fn text(text: String) -> Option<Query> {
    has_words(&text).then_some(Query::Term(Term::Text(text)))
}

fn has_words(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn text(word: &str) -> Query {
        Query::Term(Term::Text(word.into()))
    }

    fn term(term: Term) -> Query {
        Query::Term(term)
    }

    fn day(year: i16, month: i8, day: i8) -> Day {
        Day::new(year, month, day).unwrap()
    }

    fn not(query: Query) -> Query {
        Query::Not(Box::new(query))
    }

    #[test]
    fn juxtaposed_words_must_all_match() {
        assert_eq!(
            Query::parse("quarterly  results "),
            Query::And(vec![text("quarterly"), text("results")])
        );
    }

    #[test]
    fn quotes_keep_a_phrase_together() {
        assert_eq!(Query::parse("\"bon de commande\""), text("bon de commande"));
    }

    #[test]
    fn from_takes_a_name_or_address() {
        assert_eq!(
            Query::parse("from:carol@corp.example"),
            term(Term::From("carol@corp.example".into()))
        );
    }

    #[test]
    fn to_takes_a_recipient() {
        assert_eq!(Query::parse("to:erin"), term(Term::To("erin".into())));
    }

    #[test]
    fn subject_takes_a_quoted_phrase() {
        assert_eq!(
            Query::parse("subject:\"bon de commande\" alice"),
            Query::And(vec![term(Term::Subject("bon de commande".into())), text("alice")])
        );
    }

    #[test]
    fn body_takes_a_word() {
        assert_eq!(Query::parse("body:pelican"), term(Term::Body("pelican".into())));
    }

    #[test]
    fn has_attachment_is_a_filter() {
        assert_eq!(Query::parse("has:attachment"), term(Term::HasAttachment));
    }

    #[test]
    fn is_takes_unread_read_and_starred() {
        let parsed: Vec<Query> = ["is:unread", "IS:Read", "is:starred", "is:flagged"]
            .iter()
            .map(|q| Query::parse(q))
            .collect();
        assert_eq!(
            parsed,
            [Term::Unread, Term::Read, Term::Starred, Term::Starred].map(term)
        );
    }

    #[test]
    fn before_and_after_take_dashed_or_slashed_dates() {
        assert_eq!(
            Query::parse("after:2026/3/1 before:2026-03-15"),
            Query::And(vec![
                term(Term::After(day(2026, 3, 1))),
                term(Term::Before(day(2026, 3, 15)))
            ])
        );
    }

    #[test]
    fn an_impossible_date_is_searched_as_text() {
        assert_eq!(Query::parse("before:2026-02-30"), text("before:2026-02-30"));
    }

    #[test]
    fn unknown_operators_and_bare_colons_stay_text() {
        assert_eq!(
            Query::parse("Re: lunch:friday has:dog"),
            Query::And(vec![text("Re:"), text("lunch:friday"), text("has:dog")])
        );
    }

    #[test]
    fn or_binds_tighter_than_juxtaposition() {
        assert_eq!(
            Query::parse("a b OR c"),
            Query::And(vec![text("a"), Query::Or(vec![text("b"), text("c")])])
        );
    }

    #[test]
    fn lowercase_or_is_a_word() {
        assert_eq!(
            Query::parse("this or that"),
            Query::And(vec![text("this"), text("or"), text("that")])
        );
    }

    #[test]
    fn parentheses_group() {
        assert_eq!(
            Query::parse("(a b) OR c"),
            Query::Or(vec![Query::And(vec![text("a"), text("b")]), text("c")])
        );
    }

    #[test]
    fn minus_negates_a_word_an_operator_or_a_group() {
        assert_eq!(
            Query::parse("-a -is:unread -(b OR c)"),
            Query::And(vec![
                not(text("a")),
                not(term(Term::Unread)),
                not(Query::Or(vec![text("b"), text("c")]))
            ])
        );
    }

    #[test]
    fn a_hyphen_inside_a_word_is_not_negation() {
        assert_eq!(Query::parse("e-mail"), text("e-mail"));
    }

    #[test]
    fn unbalanced_parentheses_and_dangling_operators_are_forgiven() {
        assert_eq!(
            Query::parse(") OR a OR (b - ("),
            Query::Or(vec![text("a"), text("b")])
        );
    }

    #[test]
    fn nesting_up_to_the_limit_is_kept() {
        let groups = format!("{}a OR b{}", "(".repeat(32), ")".repeat(32));
        let negations = format!("{}a", "-(".repeat(16));
        assert_eq!(
            (Query::parse(&groups), Query::parse(&negations)),
            (Query::Or(vec![text("a"), text("b")]), text("a"))
        );
    }

    #[test]
    fn nesting_past_the_limit_is_dropped_instead_of_overflowing_the_stack() {
        let groups = format!("{}a{}", "(".repeat(100_000), ")".repeat(100_000));
        let negations = format!("{}a", "-".repeat(100_000));
        let negated = Query::parse(&negations);
        assert_eq!(
            (Query::parse(&groups), negated.for_server() == negated),
            (text("a"), true)
        );
    }

    #[test]
    fn blank_or_wordless_input_matches_everything() {
        assert!(Query::parse("  - \"\" () ").is_empty());
    }

    #[test]
    fn any_word_keeps_operators_and_needs_one_word() {
        let query = Query::parse("from:ada quarterly lunch");
        assert_eq!(
            query.any_word(),
            Some(Query::And(vec![
                term(Term::From("ada".into())),
                Query::Or(vec![text("quarterly"), text("lunch")])
            ]))
        );
    }

    #[test]
    fn one_word_has_no_any_word_fallback() {
        assert_eq!(Query::parse("from:ada lunch").any_word(), None);
    }

    #[test]
    fn server_query_drops_what_imap_cannot_express() {
        assert_eq!(
            Query::parse("has:attachment invoice").for_server(),
            text("invoice")
        );
    }

    #[test]
    fn server_query_drops_negated_text_since_substrings_match_more() {
        assert_eq!(Query::parse("invoice -draft").for_server(), text("invoice"));
    }

    #[test]
    fn server_query_keeps_negated_flags() {
        assert_eq!(Query::parse("-is:unread").for_server(), not(term(Term::Unread)));
    }

    #[test]
    fn server_query_widens_an_alternative_it_cannot_express_to_everything() {
        assert_eq!(
            Query::parse("is:starred (has:attachment OR invoice)").for_server(),
            term(Term::Starred)
        );
    }

    #[test]
    fn server_query_drops_a_negated_attachment_filter() {
        assert_eq!(Query::parse("-has:attachment").for_server(), EVERYTHING);
    }

    #[test]
    fn server_query_widens_dates_by_a_day() {
        assert_eq!(
            Query::parse("after:2026-03-01 before:2026-03-15").for_server(),
            Query::And(vec![
                term(Term::After(day(2026, 2, 28))),
                term(Term::Before(day(2026, 3, 16)))
            ])
        );
    }

    fn at(seconds: u64) -> Option<SystemTime> {
        Some(UNIX_EPOCH + Duration::from_secs(seconds))
    }

    #[test]
    fn matches_words_by_prefix_in_any_field() {
        let message = Searchable {
            from: "Carol Jones <carol@corp.example>".to_owned(),
            subject: "Quarterly results".to_owned(),
            ..Searchable::default()
        };
        let hits: Vec<bool> = ["quart res", "jon", "corp.ex", "results quarterly x"]
            .iter()
            .map(|q| Query::parse(q).matches(&message))
            .collect();
        assert_eq!(hits, [true, true, true, false]);
    }

    #[test]
    fn matches_a_single_letter_only_as_a_whole_word() {
        let message = Searchable {
            subject: "Plan B budget".to_owned(),
            ..Searchable::default()
        };
        let hits = (
            Query::parse("b").matches(&message),
            Query::parse("from:b").matches(&message),
            Query::parse("p").matches(&message),
        );
        assert_eq!(hits, (true, false, false));
    }

    #[test]
    fn matches_flags_and_negation() {
        let message = Searchable {
            subject: "Lunch".to_owned(),
            unread: true,
            ..Searchable::default()
        };
        let hits = (
            Query::parse("is:unread lunch").matches(&message),
            Query::parse("-is:unread OR is:starred").matches(&message),
        );
        assert_eq!(hits, (true, false));
    }

    #[test]
    fn date_bounds_are_half_open_days() {
        let noon_15th = Searchable {
            date: at(day(2026, 3, 15).unix_seconds() as u64 + 12 * 3600),
            ..Searchable::default()
        };
        let hits: Vec<bool> = [
            "after:2026-03-15",
            "before:2026-03-16",
            "before:2026-03-15",
            "after:2026-03-16",
        ]
        .iter()
        .map(|q| Query::parse(q).matches(&noon_15th))
        .collect();
        assert_eq!(hits, [true, true, false, false]);
    }

    #[test]
    fn days_count_seconds_from_the_epoch() {
        assert_eq!(day(1970, 1, 2).unix_seconds(), 86_400);
    }
}
