//! Scripted, headless runs of the real `Inbox` that end in screenshots (#11, #13).
//!
//! GPUI Kit's own driver (`gpui-kit/driver`) is not in the published 0.13.0, so this is the
//! subset the UI checks need, with the same command names. It renders offscreen through
//! GPUI's WGPU headless renderer (Mesa lavapipe works without a GPU). Commands come one per
//! line on stdin, each gets a one-line JSON reply, and the exit code is 1 if any failed:
//!
//! ```text
//! open gallery        open the component gallery (or `open inbox`) and drive that window
//! seed 10000          add a demo account: that many generated messages and five newsletters
//! key j 10            press a key, optionally repeated before the next frame
//! type from:ada       type text into whatever has focus
//! click add-account   click the element with that id
//! hover archive       move the pointer over the element with that id
//! drop compose a.png  drop that file, relative to the working directory, on the element with that id
//! wait 500            advance the clock 500 ms, so animations and timers run
//! wait-idle 60000     wait, in real time, until sync, downloads and rendering are done
//! appearance dark     switch the theme to light or dark
//! screenshot out.png  save the window as a PNG
//! notification-click 1  open UID 1 of the first account's Inbox, as a click on its notification does
//! ```
//!
//! `GPUI_KIT_DRIVER_SIZE=1280x800` sets the window size (the default) at scale factor 1. The
//! profile is `$RUST_MAIL_HOME`, or a temporary directory, with passwords kept in memory, the
//! local mail fixture's (`scripts/fixture/`) already among them, TLS that trusts the fixture, and
//! the fixture's accounts submitting mail to its SMTP server.

use std::io::BufRead as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use engine::{MailKey, MailboxRole, Uid};
use gpui_kit::base::Root;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, ExternalPaths, FileDropEvent, HeadlessAppContext,
    InputEvent as _, KeyUpEvent, Keystroke, Pixels, SharedString, Size, px, size,
};
use tempfile::TempDir;

use crate::gallery::Gallery;
use crate::profile::{HOME_VARIABLE, Profile};
use crate::{Inbox, Mail, demo};

/// Set to `stdin` to run the driver instead of the app.
pub const MODE_VARIABLE: &str = "GPUI_KIT_DRIVER";
const SIZE_VARIABLE: &str = "GPUI_KIT_DRIVER_SIZE";
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const IDLE_POLL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Inbox,
    Gallery,
}

#[derive(Debug, PartialEq)]
enum Command {
    Open(View),
    Seed(usize),
    Key { key: String, count: usize },
    Type(String),
    Click(String),
    Hover(String),
    Drop { target: String, path: PathBuf },
    Wait(Duration),
    WaitIdle(Duration),
    Appearance(ThemeMode),
    Screenshot(PathBuf),
    NotificationClick(u32),
}

/// `None` for blank lines and `#` comments.
fn parse(line: &str) -> Result<Option<Command>, String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (name, argument) = line.split_once(' ').unwrap_or((line, ""));
    let argument = argument.trim();
    let milliseconds = |name: &str| {
        argument
            .parse()
            .map(Duration::from_millis)
            .map_err(|_| format!("{name}: expected milliseconds, got {argument:?}"))
    };
    let command = match name {
        "key" => {
            let (key, count) = argument.split_once(' ').unwrap_or((argument, "1"));
            let count = count
                .trim()
                .parse()
                .map_err(|_| format!("key: bad count {count:?}"))?;
            if key.is_empty() {
                return Err("key: missing key".into());
            }
            Command::Key {
                key: key.into(),
                count,
            }
        }
        "seed" => Command::Seed(
            argument
                .parse()
                .map_err(|_| format!("seed: expected a message count, got {argument:?}"))?,
        ),
        "type" if !argument.is_empty() => Command::Type(argument.into()),
        "type" => return Err("type: missing text".into()),
        "click" if !argument.is_empty() => Command::Click(argument.into()),
        "click" => return Err("click: missing element id".into()),
        "hover" if !argument.is_empty() => Command::Hover(argument.into()),
        "hover" => return Err("hover: missing element id".into()),
        "drop" => match argument.split_once(' ') {
            Some((target, path)) if !path.trim().is_empty() => Command::Drop {
                target: target.into(),
                path: path.trim().into(),
            },
            _ => return Err("drop: expected an element id and a file".into()),
        },
        "open" => match argument {
            "inbox" => Command::Open(View::Inbox),
            "gallery" => Command::Open(View::Gallery),
            _ => return Err(format!("open: expected inbox or gallery, got {argument:?}")),
        },
        "wait" => Command::Wait(milliseconds("wait")?),
        "wait-idle" if argument.is_empty() => Command::WaitIdle(IDLE_TIMEOUT),
        "wait-idle" => Command::WaitIdle(milliseconds("wait-idle")?),
        "appearance" => match argument {
            "light" => Command::Appearance(ThemeMode::Light),
            "dark" => Command::Appearance(ThemeMode::Dark),
            _ => return Err(format!("appearance: expected light or dark, got {argument:?}")),
        },
        "screenshot" if !argument.is_empty() => Command::Screenshot(argument.into()),
        "screenshot" => return Err("screenshot: missing path".into()),
        "notification-click" => Command::NotificationClick(
            argument
                .parse()
                .map_err(|_| format!("notification-click: expected a UID, got {argument:?}"))?,
        ),
        _ => return Err(format!("unknown command {name:?}")),
    };
    Ok(Some(command))
}

fn parse_size(value: &str) -> Option<(f32, f32)> {
    let (width, height) = value.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

/// The profile scripted runs and driver builds use: `$RUST_MAIL_HOME`, or a temporary directory
/// that lasts as long as the returned guard; passwords in memory, starting with the local
/// fixture's, so a later run on the same directory syncs the fixture accounts an earlier one
/// added; TLS that accepts the fixture's self-signed certificate.
pub fn profile() -> Result<(Profile, Option<TempDir>), String> {
    let (directory, scratch) = match std::env::var_os(HOME_VARIABLE) {
        Some(home) => (PathBuf::from(home), None),
        None => {
            let scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
            (scratch.path().to_owned(), Some(scratch))
        }
    };
    std::fs::create_dir_all(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let mut profile = Profile::scratch(&directory);
    profile.tls = fixture::tls_config();
    profile.smtp_server = |account| {
        let server = crate::profile::submission_server(account);
        if account.host == fixture::HOST && account.port == fixture::IMAPS_PORT {
            mail_smtp::SmtpServer {
                port: fixture::SMTPS_PORT,
                ..server
            }
        } else {
            server
        }
    };
    profile.smtp = mail_smtp::Smtp::accepting_any_certificate;
    for account in [fixture::ALICE, fixture::BOB] {
        profile
            .passwords
            .set(fixture::HOST, account.email, account.password)?;
    }
    Ok((profile, scratch))
}

struct Driver {
    cx: HeadlessAppContext,
    mail: Entity<Mail>,
    window: AnyWindowHandle,
    inbox: Option<Entity<Inbox>>,
    size: Size<Pixels>,
}

/// Runs the commands on stdin against a headless `Inbox` window; returns the exit code.
pub fn run() -> i32 {
    match start() {
        Ok((mut driver, _scratch)) => driver.run(),
        Err(error) => {
            println!("{{\"ok\":false,\"error\":{error:?}}}");
            1
        }
    }
}

fn start() -> Result<(Driver, Option<TempDir>), String> {
    let window_size = std::env::var(SIZE_VARIABLE)
        .ok()
        .and_then(|value| parse_size(&value))
        .map_or_else(crate::theme::window_size, |(width, height)| {
            size(px(width), px(height))
        });
    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(crate::AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::init(cx);
    });
    let (profile, scratch) = profile()?;
    let mail = cx.update(|cx| Mail::open(profile, cx))?;
    let (window, inbox) = open(&mut cx, &mail, View::Inbox, window_size)?;
    let driver = Driver {
        cx,
        mail,
        window,
        inbox,
        size: window_size,
    };
    Ok((driver, scratch))
}

fn open(
    cx: &mut HeadlessAppContext,
    mail: &Entity<Mail>,
    view: View,
    window_size: Size<Pixels>,
) -> Result<(AnyWindowHandle, Option<Entity<Inbox>>), String> {
    let mut inbox = None;
    let window = match view {
        View::Inbox => cx
            .open_window(window_size, |window, cx| {
                let view = cx.new(|cx| Inbox::new(mail.clone(), window, cx));
                inbox = Some(view.clone());
                cx.new(|cx| Root::new(view, window, cx))
            })
            .map(AnyWindowHandle::from),
        View::Gallery => cx
            .open_window(window_size, |window, cx| {
                let gallery = cx.new(|cx| Gallery::new(window, cx));
                cx.new(|cx| Root::new(gallery, window, cx))
            })
            .map(AnyWindowHandle::from),
    }
    .map_err(|error| format!("cannot open window: {error:#}"))?;
    cx.simulate_window_scale_factor_change(window, 1.);
    cx.run_until_parked();
    Ok((window, inbox))
}

impl Driver {
    fn run(&mut self) -> i32 {
        let mut failed = false;
        for line in std::io::stdin().lock().lines() {
            let result = line
                .map_err(|error| error.to_string())
                .and_then(|line| parse(&line))
                .and_then(|command| command.map_or(Ok(None), |command| self.execute(command).map(Some)));
            match result {
                Ok(None) => {}
                Ok(Some(reply)) => println!("{{\"ok\":true{reply}}}"),
                Err(error) => {
                    failed = true;
                    println!("{{\"ok\":false,\"error\":{error:?}}}");
                }
            }
        }
        i32::from(failed)
    }

    fn on_window<R>(
        &mut self,
        f: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App) -> Result<R, String>,
    ) -> Result<R, String> {
        let result = self
            .cx
            .update_window(self.window, |_, window, cx| {
                window.render_frame(cx);
                f(window, cx)
            })
            .map_err(|error| error.to_string())?;
        self.cx.run_until_parked();
        result
    }

    fn execute(&mut self, command: Command) -> Result<String, String> {
        match command {
            Command::Open(view) => {
                (self.window, self.inbox) = open(&mut self.cx, &self.mail, view, self.size)?;
                Ok(format!(",\"view\":\"{view:?}\""))
            }
            Command::Seed(count) => {
                let started = Instant::now();
                let mail = self.mail.clone();
                self.cx.update(|cx| {
                    mail.update(cx, |mail, cx| {
                        demo::seed(mail.store_mut(), count).map_err(|error| error.to_string())?;
                        mail.reload(cx);
                        Ok::<_, String>(())
                    })
                })?;
                self.cx.run_until_parked();
                Ok(format!(
                    ",\"seeded\":{count},\"ms\":{}",
                    started.elapsed().as_millis()
                ))
            }
            Command::Key { key, count } => {
                self.on_window(|window, cx| {
                    let keystroke = Keystroke::parse_with_os(&key, cx.platform_info().os)
                        .map_err(|error| error.to_string())?;
                    for _ in 0..count {
                        window.dispatch_keystroke(keystroke.clone(), cx);
                        window.dispatch_event(
                            KeyUpEvent {
                                keystroke: keystroke.clone(),
                            }
                            .to_platform_input(),
                            cx,
                        );
                    }
                    Ok(())
                })?;
                Ok(format!(",\"key\":{key:?},\"count\":{count}"))
            }
            Command::Type(text) => {
                self.on_window(|window, cx| {
                    for character in text.chars() {
                        if character == ' ' {
                            let mut space = Keystroke::parse("space").map_err(|error| error.to_string())?;
                            space.key_char = Some(" ".into());
                            window.dispatch_keystroke(space, cx);
                            window.render_frame(cx);
                        } else {
                            window.input(&character.to_string(), cx);
                        }
                    }
                    Ok(())
                })?;
                Ok(format!(",\"typed\":{text:?}"))
            }
            Command::Click(id) => {
                self.on_window(|window, cx| {
                    let id = SharedString::from(id.clone());
                    if window.try_find(id.clone()).is_none() {
                        return Err(format!("click: no element {id:?}"));
                    }
                    window.click(id, cx);
                    Ok(())
                })?;
                Ok(format!(",\"click\":{id:?}"))
            }
            Command::Hover(id) => {
                self.on_window(|window, cx| {
                    let id = SharedString::from(id.clone());
                    if window.try_find(id.clone()).is_none() {
                        return Err(format!("hover: no element {id:?}"));
                    }
                    window.hover(id, cx);
                    Ok(())
                })?;
                Ok(format!(",\"hover\":{id:?}"))
            }
            Command::Drop { target, path } => {
                let file = std::fs::canonicalize(&path)
                    .map_err(|error| format!("drop: {}: {error}", path.display()))?;
                self.on_window(|window, cx| {
                    let id = SharedString::from(target.clone());
                    let position = window
                        .try_find(id.clone())
                        .ok_or_else(|| format!("drop: no element {id:?}"))?
                        .bounds()
                        .center();
                    let paths = ExternalPaths(vec![file].into());
                    window.dispatch_event(FileDropEvent::Entered { position, paths }.to_platform_input(), cx);
                    window.render_frame(cx);
                    window.dispatch_event(FileDropEvent::Submit { position }.to_platform_input(), cx);
                    Ok(())
                })?;
                Ok(format!(",\"drop\":{:?}", path.display().to_string()))
            }
            Command::Wait(duration) => {
                self.cx.advance_clock(duration);
                self.cx.run_until_parked();
                Ok(String::new())
            }
            Command::WaitIdle(timeout) => {
                let started = Instant::now();
                loop {
                    self.on_window(|_, _| Ok(()))?;
                    let inbox = self.inbox.clone();
                    if self
                        .cx
                        .update(|cx| inbox.is_none_or(|inbox| inbox.read(cx).settled(cx)))
                    {
                        return Ok(format!(",\"ms\":{}", started.elapsed().as_millis()));
                    }
                    if started.elapsed() > timeout {
                        return Err(format!("wait-idle: still busy after {timeout:?}"));
                    }
                    std::thread::sleep(IDLE_POLL);
                    self.cx.advance_clock(IDLE_POLL);
                }
            }
            Command::NotificationClick(uid) => {
                let key = self.first_inbox_key(uid)?;
                let inbox = self
                    .inbox
                    .clone()
                    .ok_or("notification-click: the window shows no Inbox")?;
                self.on_window(|window, cx| {
                    inbox.update(cx, |inbox, cx| inbox.open_message(key, window, cx));
                    Ok(())
                })?;
                Ok(format!(",\"uid\":{uid}"))
            }
            Command::Appearance(mode) => {
                self.cx.update(|cx| Theme::change(mode, None, cx));
                self.cx.run_until_parked();
                Ok(String::new())
            }
            Command::Screenshot(path) => {
                self.on_window(|_, _| Ok(()))?;
                let image = self
                    .cx
                    .capture_screenshot(self.window)
                    .map_err(|error| format!("screenshot failed: {error:#}"))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| format!("{}: {error}", parent.display()))?;
                }
                image
                    .save(&path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                Ok(format!(
                    ",\"path\":{:?},\"width\":{},\"height\":{}",
                    path.display().to_string(),
                    image.width(),
                    image.height()
                ))
            }
        }
    }

    fn first_inbox_key(&mut self, uid: u32) -> Result<MailKey, String> {
        let mail = self.mail.clone();
        let account = self
            .cx
            .update(|cx| mail.read(cx).accounts().first().map(|state| state.account.id))
            .ok_or("notification-click: there is no account")?;
        let mailboxes = self.cx.update(|cx| mail.read(cx).store().mailboxes(account));
        let (mailbox, _) = mailboxes
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|(_, mailbox)| mailbox.role == Some(MailboxRole::Inbox))
            .ok_or("notification-click: the account has no Inbox")?;
        let uid = Uid::new(uid).ok_or("notification-click: UIDs start at 1")?;
        Ok(MailKey {
            account,
            mailbox,
            uid,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_lines_and_comments_are_skipped() {
        assert_eq!(parse("  # scroll down"), Ok(None));
        assert_eq!(parse(""), Ok(None));
    }

    #[test]
    fn drop_takes_an_element_and_a_file() {
        assert_eq!(
            parse("drop compose notes from Tuesday.txt"),
            Ok(Some(Command::Drop {
                target: "compose".into(),
                path: "notes from Tuesday.txt".into()
            }))
        );
        assert!(parse("drop compose").is_err());
    }

    #[test]
    fn key_defaults_to_one_press() {
        assert_eq!(
            parse("key j"),
            Ok(Some(Command::Key {
                key: "j".into(),
                count: 1
            }))
        );
    }

    #[test]
    fn key_takes_a_repeat_count() {
        assert_eq!(
            parse("key down 4999"),
            Ok(Some(Command::Key {
                key: "down".into(),
                count: 4999
            }))
        );
    }

    #[test]
    fn type_keeps_the_text_after_the_command() {
        assert_eq!(
            parse("type from:ada  invoice"),
            Ok(Some(Command::Type("from:ada  invoice".into())))
        );
        assert!(parse("type").is_err());
    }

    #[test]
    fn hover_names_an_element() {
        assert_eq!(parse("hover archive"), Ok(Some(Command::Hover("archive".into()))));
        assert!(parse("hover").is_err());
    }

    #[test]
    fn click_names_an_element() {
        assert_eq!(
            parse("click alice@rust-mail.test/Archive"),
            Ok(Some(Command::Click("alice@rust-mail.test/Archive".into())))
        );
        assert!(parse("click").is_err());
    }

    #[test]
    fn seed_takes_a_message_count() {
        assert_eq!(parse("seed 10000"), Ok(Some(Command::Seed(10_000))));
        assert!(parse("seed lots").is_err());
    }

    #[test]
    fn appearance_accepts_light_and_dark_only() {
        assert_eq!(
            parse("appearance dark"),
            Ok(Some(Command::Appearance(ThemeMode::Dark)))
        );
        assert!(parse("appearance sepia").is_err());
    }

    #[test]
    fn screenshot_needs_a_path() {
        assert_eq!(
            parse("screenshot evidence/11/a.png"),
            Ok(Some(Command::Screenshot("evidence/11/a.png".into())))
        );
        assert!(parse("screenshot").is_err());
    }

    #[test]
    fn open_names_a_window() {
        assert_eq!(parse("open gallery"), Ok(Some(Command::Open(View::Gallery))));
        assert!(parse("open settings").is_err());
    }

    #[test]
    fn wait_takes_milliseconds() {
        assert_eq!(
            parse("wait 500"),
            Ok(Some(Command::Wait(Duration::from_millis(500))))
        );
        assert!(parse("wait soon").is_err());
    }

    #[test]
    fn wait_idle_has_a_default_limit() {
        assert_eq!(parse("wait-idle"), Ok(Some(Command::WaitIdle(IDLE_TIMEOUT))));
        assert_eq!(
            parse("wait-idle 5000"),
            Ok(Some(Command::WaitIdle(Duration::from_secs(5))))
        );
    }

    #[test]
    fn notification_click_takes_a_uid() {
        assert_eq!(
            parse("notification-click 7"),
            Ok(Some(Command::NotificationClick(7)))
        );
        assert!(parse("notification-click latest").is_err());
    }

    #[test]
    fn unknown_commands_are_errors() {
        assert!(parse("drag label:Save").is_err());
    }

    #[test]
    fn size_parses_width_by_height() {
        assert_eq!(parse_size("900x700"), Some((900., 700.)));
        assert_eq!(parse_size("900"), None);
    }
}
