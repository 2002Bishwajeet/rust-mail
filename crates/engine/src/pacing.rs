use std::time::{Duration, Instant};

use crate::Error;

const NETWORK: Backoff = Backoff::new(1, 5 * 60);
const BUSY: Backoff = Backoff::new(60, 60 * 60);
const AUTH: Backoff = Backoff::new(5 * 60, 5 * 60 * 60);
/// Longer than any suspension a server names in practice; a larger figure is a server bug.
const LONGEST_NAMED_WAIT: Duration = Duration::from_secs(24 * 60 * 60);

/// When an account may next talk to a server, so that failures never hammer the server or get
/// the account locked. Keep one per account and server (IMAP, POP3 or SMTP), report every
/// connection's failures and successes to it, and ask [`Pacing::wait`] before connecting.
///
/// Each kind of failure backs off on its own, doubling from its first pause to its last, and
/// every pause gets up to a quarter more at random so accounts on one server don't align:
/// - network failures and unexplained errors: 1 s to 5 min;
/// - a busy server that names no wait: 1 min to 1 h;
/// - too many connections: 1 min to 1 h, and [`Pacing::connections`] allows one fewer;
/// - a refused password: 5 min to 5 h, and [`Pacing::needs_password`] turns on;
/// - a wait the server names: that wait, plus up to a tenth, but never less than a network
///   failure's pause, so a server naming no wait at all is not hammered.
///
/// No POP3 client uses it yet (#77), and no screen shows the password prompt yet (#13, #53).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pacing {
    failures: [u32; 4],
    hold: Option<Hold>,
    needs_password: bool,
    connections_refused: u32,
}

/// Who wants to talk to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Sync on its own: waits out every pause.
    Background,
    /// The user asked to check now, or queued an action: skips the pause after a network
    /// failure, but not one the server asked for (busy, too many connections, a named wait) or
    /// the pause after a refused password.
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Network,
    Busy,
    Connections,
    Auth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Hold {
    until: Instant,
    class: Class,
}

struct Backoff {
    first: Duration,
    last: Duration,
}

impl Backoff {
    const fn new(first_secs: u64, last_secs: u64) -> Self {
        Self {
            first: Duration::from_secs(first_secs),
            last: Duration::from_secs(last_secs),
        }
    }

    fn after(&self, failures: u32) -> Duration {
        self.first.saturating_mul(1 << failures.min(31)).min(self.last)
    }
}

impl Pacing {
    /// Records that talking to the server failed with `error` at `now`, and returns how long
    /// the account must now wait: never less than what is left of a pause the server asked for
    /// or of the pause after a refused password.
    pub fn failed(&mut self, error: &Error, now: Instant) -> Duration {
        let (class, backoff) = match error {
            Error::Auth(_) => (Class::Auth, AUTH),
            Error::TooManyConnections(_) => (Class::Connections, BUSY),
            _ if error.is_busy() => (Class::Busy, BUSY),
            _ => (Class::Network, NETWORK),
        };
        let failures = self.failures[class as usize];
        self.failures[class as usize] += 1;
        let pause = match error {
            Error::Busy { wait: Some(wait), .. } => {
                spread((*wait).min(LONGEST_NAMED_WAIT).max(NETWORK.after(failures)), 0.1)
            }
            _ => spread(backoff.after(failures), 0.25),
        };
        self.needs_password |= class == Class::Auth;
        self.connections_refused += u32::from(class == Class::Connections);
        let hold = match self.hold {
            Some(held) if held.class != Class::Network && held.until > now + pause => held,
            _ => Hold {
                until: now + pause,
                class,
            },
        };
        self.hold = Some(hold);
        hold.until - now
    }

    /// Records that the server accepted the password: the password prompt and the pause after a
    /// refusal go, and refusals start over.
    pub fn signed_in(&mut self) {
        self.failures[Class::Auth as usize] = 0;
        self.needs_password = false;
        self.hold = self.hold.filter(|hold| hold.class != Class::Auth);
    }

    /// Records that the server was reached and served a request: pauses start over, but a wait
    /// the server asked for still runs out and the connection limit stays.
    pub fn succeeded(&mut self) {
        *self = Self {
            hold: self
                .hold
                .filter(|hold| matches!(hold.class, Class::Busy | Class::Connections)),
            connections_refused: self.connections_refused,
            ..Self::default()
        };
    }

    /// Records that the user entered a new password: the next sign-in may go at once, unless
    /// the server asked to be left alone.
    pub fn password_changed(&mut self) {
        self.signed_in();
    }

    /// How long a `check` must still wait at `now`; `None` when it may talk to the server.
    pub fn wait(&self, now: Instant, check: Check) -> Option<Duration> {
        let hold = self
            .hold
            .filter(|h| check == Check::Background || h.class != Class::Network)?;
        hold.until
            .checked_duration_since(now)
            .filter(|left| !left.is_zero())
    }

    /// How many of the `wanted` connections the account may open at once: one fewer for each
    /// connection the server refused as one too many, but always one.
    pub fn connections(&self, wanted: u32) -> u32 {
        wanted.saturating_sub(self.connections_refused).max(1)
    }

    /// The server refused the password: ask the user to enter it again.
    pub fn needs_password(&self) -> bool {
        self.needs_password
    }
}

fn spread(pause: Duration, at_most: f64) -> Duration {
    pause.mul_f64(1.0 + fastrand::f64() * at_most)
}

/// Reads a server's refusal as a request to come back later, when it is one: an RFC 5530
/// `UNAVAILABLE`, `LIMIT` or `INUSE` code, an RFC 2449/3206 POP3 `IN-USE`, `LOGIN-DELAY` or
/// `SYS/TEMP` code, a connection limit in words, Gmail's "exceeded command or bandwidth limits"
/// or "too many login attempts", or Exchange's "Suggested Backoff Time: N milliseconds".
/// Protocol crates call it on a server's refusal or goodbye, and on a refused sign-in before
/// deciding the password was wrong.
pub fn server_busy(reply: &str) -> Option<Error> {
    const CONNECTION_LIMITS: [&str; 5] = [
        "too many connections",
        "too many simultaneous",
        "too many concurrent",
        "maximum number of connections",
        "connection limit",
    ];
    const TRY_LATER: [&str; 8] = [
        "[unavailable]",
        "[limit]",
        "[inuse]",
        "[in-use]",
        "[login-delay]",
        "[sys/temp]",
        "exceeded command or bandwidth limits",
        "too many login attempts",
    ];
    let lower = reply.to_ascii_lowercase();
    if CONNECTION_LIMITS.iter().any(|words| lower.contains(words)) {
        return Some(Error::TooManyConnections(reply.to_owned()));
    }
    let wait = suggested_backoff(&lower);
    (wait.is_some() || TRY_LATER.iter().any(|code| lower.contains(code))).then(|| Error::Busy {
        reason: reply.to_owned(),
        wait,
    })
}

fn suggested_backoff(lower: &str) -> Option<Duration> {
    let rest = lower.split_once("suggested backoff time:")?.1.trim_start();
    let digits = &rest[..rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len())];
    if !rest[digits.len()..].trim_start().starts_with("millisecond") {
        return None;
    }
    digits.parse().ok().map(Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);
    const MINUTE: Duration = Duration::from_secs(60);
    const HOUR: Duration = Duration::from_secs(60 * 60);

    fn network() -> Error {
        Error::Network("connection refused".into())
    }

    fn auth() -> Error {
        Error::Auth("NO [AUTHENTICATIONFAILED] invalid credentials".into())
    }

    fn busy(wait: Option<Duration>) -> Error {
        Error::Busy {
            reason: "NO [UNAVAILABLE] try later".into(),
            wait,
        }
    }

    fn too_many() -> Error {
        Error::TooManyConnections("NO too many connections".into())
    }

    fn pauses_failing_in_turn(pacing: &mut Pacing, errors: &[Error]) -> Vec<Duration> {
        let mut now = Instant::now();
        errors
            .iter()
            .map(|error| {
                let pause = pacing.failed(error, now);
                now += pause;
                pause
            })
            .collect()
    }

    fn pauses(error: &Error, failures: usize) -> Vec<Duration> {
        pauses_failing_in_turn(&mut Pacing::default(), &vec![error.clone(); failures])
    }

    fn within_jitter(pauses: &[Duration], bases: &[Duration], spread: f64) -> bool {
        pauses.len() == bases.len()
            && pauses
                .iter()
                .zip(bases)
                .all(|(pause, base)| pause >= base && *pause <= base.mul_f64(1.0 + spread))
    }

    #[test]
    fn network_failures_back_off_from_one_second_to_five_minutes() {
        let bases = [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300].map(|s| s * SECOND);
        let pauses = pauses(&network(), bases.len());
        assert!(within_jitter(&pauses, &bases, 0.25), "{pauses:?}");
    }

    #[test]
    fn unexplained_errors_back_off_like_network_failures() {
        let pauses = pauses(&Error::Protocol("unexpected reply".into()), 3);
        assert!(
            within_jitter(&pauses, &[1, 2, 4].map(|s| s * SECOND), 0.25),
            "{pauses:?}"
        );
    }

    #[test]
    fn a_busy_server_is_left_alone_from_one_minute_to_one_hour() {
        let bases = [1, 2, 4, 8, 16, 32, 60, 60].map(|m| m * MINUTE);
        let pauses = pauses(&busy(None), bases.len());
        assert!(within_jitter(&pauses, &bases, 0.25), "{pauses:?}");
    }

    #[test]
    fn a_named_wait_is_honoured_with_a_little_jitter() {
        let pauses = pauses(&busy(Some(30 * MINUTE)), 2);
        assert!(within_jitter(&pauses, &[30 * MINUTE; 2], 0.1), "{pauses:?}");
    }

    #[test]
    fn a_named_wait_stops_at_a_day() {
        let pauses = pauses(&busy(Some(1000 * HOUR)), 1);
        assert!(within_jitter(&pauses, &[24 * HOUR], 0.1), "{pauses:?}");
    }

    #[test]
    fn a_named_wait_too_short_to_matter_still_backs_off() {
        let bases = [1, 2, 4, 8].map(|s| s * SECOND);
        let pauses = pauses(&busy(Some(Duration::ZERO)), bases.len());
        assert!(within_jitter(&pauses, &bases, 0.1), "{pauses:?}");
    }

    #[test]
    fn refused_passwords_back_off_from_five_minutes_to_five_hours() {
        let bases = [5, 10, 20, 40, 80, 160, 300, 300].map(|m| m * MINUTE);
        let pauses = pauses(&auth(), bases.len());
        assert!(within_jitter(&pauses, &bases, 0.25), "{pauses:?}");
    }

    #[test]
    fn a_refused_password_asks_for_it_again() {
        let mut pacing = Pacing::default();
        pacing.failed(&auth(), Instant::now());
        assert!(pacing.needs_password());
    }

    #[test]
    fn too_many_connections_waits_like_a_busy_server() {
        let pauses = pauses(&too_many(), 2);
        assert!(within_jitter(&pauses, &[MINUTE, 2 * MINUTE], 0.25), "{pauses:?}");
    }

    #[test]
    fn too_many_connections_backs_off_apart_from_a_busy_server() {
        let errors = [busy(None), too_many(), busy(None), too_many()];
        let pauses = pauses_failing_in_turn(&mut Pacing::default(), &errors);
        let bases = [MINUTE, MINUTE, 2 * MINUTE, 2 * MINUTE];
        assert!(within_jitter(&pauses, &bases, 0.25), "{pauses:?}");
    }

    #[test]
    fn each_connection_refused_as_too_many_allows_one_fewer() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let allowed: Vec<u32> = (0..4)
            .map(|_| {
                let allowed = pacing.connections(3);
                pacing.failed(&too_many(), now);
                allowed
            })
            .collect();
        assert_eq!(allowed, [3, 2, 1, 1]);
    }

    #[test]
    fn other_failures_leave_the_connection_count_alone() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        for error in [network(), busy(None), auth()] {
            pacing.failed(&error, now);
        }
        assert_eq!(pacing.connections(3), 3);
    }

    #[test]
    fn success_keeps_the_connection_limit_and_its_pause() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&too_many(), now);
        pacing.succeeded();
        assert_eq!(
            (pacing.connections(3), pacing.wait(now, Check::Manual)),
            (2, Some(pause))
        );
    }

    #[test]
    fn jitter_keeps_accounts_from_retrying_together() {
        let firsts: Vec<Duration> = (0..20).map(|_| pauses(&network(), 1)[0]).collect();
        assert!(firsts.iter().any(|pause| *pause != firsts[0]), "{firsts:?}");
    }

    #[test]
    fn another_kind_of_failure_starts_its_own_backoff() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        for _ in 0..4 {
            pacing.failed(&network(), now);
        }
        let pause = pacing.failed(&busy(None), now);
        assert!(within_jitter(&[pause], &[MINUTE], 0.25), "{pause:?}");
    }

    #[test]
    fn a_failure_of_another_kind_does_not_reset_a_backoff() {
        let pauses = pauses_failing_in_turn(&mut Pacing::default(), &[auth(), network(), auth()]);
        assert!(
            within_jitter(&pauses, &[5 * MINUTE, SECOND, 10 * MINUTE], 0.25),
            "{pauses:?}"
        );
    }

    #[test]
    fn a_busy_server_that_also_drops_connections_still_backs_off() {
        let errors = [busy(None), network(), busy(None), network(), busy(None)];
        let pauses = pauses_failing_in_turn(&mut Pacing::default(), &errors);
        let bases = [MINUTE, SECOND, 2 * MINUTE, 2 * SECOND, 4 * MINUTE];
        assert!(within_jitter(&pauses, &bases, 0.25), "{pauses:?}");
    }

    #[test]
    fn success_starts_the_backoff_over() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        for _ in 0..4 {
            pacing.failed(&network(), now);
        }
        pacing.succeeded();
        let pause = pacing.failed(&network(), now);
        assert!(within_jitter(&[pause], &[SECOND], 0.25), "{pause:?}");
    }

    #[test]
    fn a_background_check_waits_out_the_pause() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&network(), now);
        let waits = [now, now + pause / 2, now + pause].map(|at| pacing.wait(at, Check::Background));
        assert_eq!(waits, [Some(pause), Some(pause - pause / 2), None]);
    }

    #[test]
    fn a_fresh_account_may_connect_at_once() {
        assert_eq!(Pacing::default().wait(Instant::now(), Check::Background), None);
    }

    #[test]
    fn a_manual_check_skips_a_network_backoff() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        pacing.failed(&network(), now);
        assert_eq!(pacing.wait(now, Check::Manual), None);
    }

    #[test]
    fn a_network_failure_during_a_named_wait_does_not_cut_it_short() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&busy(Some(30 * MINUTE)), now);
        let after = pacing.failed(&network(), now + MINUTE);
        let waits = [Check::Manual, Check::Background].map(|check| pacing.wait(now + MINUTE, check));
        assert_eq!((after, waits), (pause - MINUTE, [Some(pause - MINUTE); 2]));
    }

    #[test]
    fn a_network_failure_during_a_password_pause_does_not_cut_it_short() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&auth(), now);
        pacing.failed(&network(), now);
        assert_eq!(pacing.wait(now, Check::Manual), Some(pause));
    }

    #[test]
    fn a_network_failure_after_a_named_wait_backs_off_as_usual() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&busy(Some(MINUTE)), now);
        let after = pacing.failed(&network(), now + pause);
        assert!(within_jitter(&[after], &[SECOND], 0.25), "{after:?}");
    }

    #[test]
    fn a_success_elsewhere_does_not_cut_a_named_wait_short() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&busy(Some(30 * MINUTE)), now);
        pacing.succeeded();
        assert_eq!(pacing.wait(now, Check::Manual), Some(pause));
    }

    #[test]
    fn a_manual_check_leaves_a_busy_server_alone() {
        let waits = [busy(None), too_many()].map(|error| {
            let mut pacing = Pacing::default();
            let now = Instant::now();
            let pause = pacing.failed(&error, now);
            pacing.wait(now, Check::Manual) == Some(pause)
        });
        assert_eq!(waits, [true; 2]);
    }

    #[test]
    fn a_manual_check_respects_a_wait_the_server_named() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&busy(Some(10 * MINUTE)), now);
        assert_eq!(pacing.wait(now + MINUTE, Check::Manual), Some(pause - MINUTE));
    }

    #[test]
    fn a_manual_check_does_not_retry_a_refused_password() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&auth(), now);
        assert_eq!(pacing.wait(now, Check::Manual), Some(pause));
    }

    #[test]
    fn a_new_password_may_be_tried_at_once() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        pacing.failed(&auth(), now);
        pacing.password_changed();
        assert_eq!(
            (pacing.wait(now, Check::Background), pacing.needs_password()),
            (None, false)
        );
    }

    #[test]
    fn signing_in_clears_the_password_prompt_and_its_backoff() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        pacing.failed(&auth(), now);
        pacing.signed_in();
        let prompt = pacing.needs_password();
        let pause = pacing.failed(&auth(), now);
        assert!(
            !prompt && within_jitter(&[pause], &[5 * MINUTE], 0.25),
            "{pause:?}"
        );
    }

    #[test]
    fn signing_in_ends_the_pause_after_a_refused_password() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        pacing.failed(&auth(), now);
        pacing.signed_in();
        let pause = pacing.failed(&network(), now);
        assert!(within_jitter(&[pause], &[SECOND], 0.25), "{pause:?}");
    }

    #[test]
    fn a_new_password_after_a_refusal_does_not_cut_a_named_wait_short() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        pacing.failed(&auth(), now);
        let pause = pacing.failed(&busy(Some(30 * MINUTE)), now);
        pacing.password_changed();
        assert_eq!(
            (pacing.wait(now, Check::Background), pacing.needs_password()),
            (Some(pause), false)
        );
    }

    #[test]
    fn a_new_password_does_not_cut_a_named_wait_short() {
        let mut pacing = Pacing::default();
        let now = Instant::now();
        let pause = pacing.failed(&busy(Some(HOUR)), now);
        pacing.password_changed();
        assert_eq!(pacing.wait(now, Check::Background), Some(pause));
    }

    #[test]
    fn rfc_5530_codes_ask_to_come_back_later() {
        let replies = [
            "a1 NO [UNAVAILABLE] Mailbox store offline",
            "a1 NO [LIMIT] At maximum number of sessions",
            "a1 NO [INUSE] Mailbox in use",
        ];
        let busy = replies.map(|reply| matches!(server_busy(reply), Some(Error::Busy { wait: None, .. })));
        assert_eq!(busy, [true; 3]);
    }

    #[test]
    fn gmail_throttling_asks_to_come_back_later() {
        let replies = [
            "a1 NO [ALERT] Account exceeded command or bandwidth limits. (Failure)",
            "454 4.7.0 Too many login attempts, please try again later.",
        ];
        let busy = replies.map(|reply| matches!(server_busy(reply), Some(Error::Busy { wait: None, .. })));
        assert_eq!(busy, [true; 2]);
    }

    #[test]
    fn pop3_codes_ask_to_come_back_later() {
        let replies = [
            "-ERR [IN-USE] maildrop locked",
            "-ERR [LOGIN-DELAY] wait before signing in again",
            "-ERR [SYS/TEMP] try again later",
        ];
        let busy = replies.map(|reply| matches!(server_busy(reply), Some(Error::Busy { wait: None, .. })));
        assert_eq!(busy, [true; 3]);
    }

    #[test]
    fn connection_limits_in_words_are_too_many_connections() {
        let replies = [
            "* BYE Maximum number of connections from user+IP exceeded (mail_max_userip_connections=10)",
            "a1 NO [ALERT] Too many simultaneous connections. (Failure)",
            "421 4.7.0 Too many concurrent SMTP connections; please try again later",
        ];
        let limited = replies.map(|reply| matches!(server_busy(reply), Some(Error::TooManyConnections(_))));
        assert_eq!(limited, [true; 3]);
    }

    #[test]
    fn exchange_names_its_wait_in_milliseconds() {
        let reply = "a1 NO Request is throttled. Suggested Backoff Time: 298742 milliseconds";
        assert_eq!(
            server_busy(reply),
            Some(Error::Busy {
                reason: reply.into(),
                wait: Some(Duration::from_millis(298_742)),
            })
        );
    }

    #[test]
    fn a_plain_refusal_is_not_a_busy_server() {
        let replies = [
            "a1 NO [AUTHENTICATIONFAILED] Authentication failed.",
            "a1 NO LOGIN failed",
            "-ERR [AUTH] invalid password",
        ];
        assert_eq!(replies.map(server_busy), [None, None, None]);
    }
}
