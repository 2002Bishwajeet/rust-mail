//! Scripted, headless runs of the real `Inbox` that end in screenshots (#11).
//!
//! GPUI Kit's own driver (`gpui-kit/driver`) is not in the published 0.13.0, so this is the
//! subset the UI checks need, with the same command names. It renders offscreen through
//! GPUI's WGPU headless renderer (Mesa lavapipe works without a GPU). Commands come one per
//! line on stdin, each gets a one-line JSON reply, and the exit code is 1 if any failed:
//!
//! ```text
//! open gallery        open the component gallery (or `open inbox`) and drive that window
//! key j 10            press a key, optionally repeated before the next frame
//! type from:ada       type text into whatever has focus
//! hover archive       move the pointer over the element with that id
//! wait 500            advance the clock 500 ms, so animations and timers run
//! appearance dark     switch the theme to light or dark
//! screenshot out.png  save the window as a PNG
//! notification-click 1  open Inbox message UID 1, as a click on its notification does
//! ```
//!
//! `GPUI_KIT_DRIVER_SIZE=1280x800` sets the window size (the default) at scale factor 1.

use std::io::BufRead as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::base::Root;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, HeadlessAppContext, InputEvent as _, KeyUpEvent, Keystroke, Pixels,
    SharedString, Size, px, size,
};

use crate::Inbox;
use crate::gallery::Gallery;
use crate::messages::fake_key;

/// Set to `stdin` to run the driver instead of the app.
pub const MODE_VARIABLE: &str = "GPUI_KIT_DRIVER";
const SIZE_VARIABLE: &str = "GPUI_KIT_DRIVER_SIZE";

#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Inbox,
    Gallery,
}

#[derive(Debug, PartialEq)]
enum Command {
    Open(View),
    Key { key: String, count: usize },
    Type(String),
    Hover(String),
    Wait(Duration),
    Appearance(ThemeMode),
    Screenshot(PathBuf),
    NotificationClick(u64),
}

/// `None` for blank lines and `#` comments.
fn parse(line: &str) -> Result<Option<Command>, String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let (name, argument) = line.split_once(' ').unwrap_or((line, ""));
    let argument = argument.trim();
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
        "type" if !argument.is_empty() => Command::Type(argument.into()),
        "type" => return Err("type: missing text".into()),
        "hover" if !argument.is_empty() => Command::Hover(argument.into()),
        "hover" => return Err("hover: missing element id".into()),
        "open" => match argument {
            "inbox" => Command::Open(View::Inbox),
            "gallery" => Command::Open(View::Gallery),
            _ => return Err(format!("open: expected inbox or gallery, got {argument:?}")),
        },
        "wait" => Command::Wait(Duration::from_millis(
            argument
                .parse()
                .map_err(|_| format!("wait: expected milliseconds, got {argument:?}"))?,
        )),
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

/// Runs the commands on stdin against a headless `Inbox` window; returns the exit code.
pub fn run() -> i32 {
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
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::init(cx);
    });
    let mut window = match open(&mut cx, View::Inbox, window_size) {
        Ok(window) => window,
        Err(error) => {
            println!("{{\"ok\":false,\"error\":{error:?}}}");
            return 1;
        }
    };

    let mut failed = false;
    for line in std::io::stdin().lock().lines() {
        let result = line
            .map_err(|error| error.to_string())
            .and_then(|line| parse(&line))
            .and_then(|command| {
                command.map_or(Ok(None), |command| {
                    execute(&mut cx, &mut window, window_size, command).map(Some)
                })
            });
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

fn open(
    cx: &mut HeadlessAppContext,
    view: View,
    window_size: Size<Pixels>,
) -> Result<AnyWindowHandle, String> {
    let window = match view {
        View::Inbox => cx
            .open_window(window_size, |window, cx| {
                let inbox = cx.new(|cx| Inbox::new(window, cx));
                cx.new(|cx| Root::new(inbox, window, cx))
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
    Ok(window)
}

/// Extra reply fields, each starting with a comma.
fn execute(
    cx: &mut HeadlessAppContext,
    window: &mut AnyWindowHandle,
    window_size: Size<Pixels>,
    command: Command,
) -> Result<String, String> {
    match command {
        Command::Open(view) => {
            *window = open(cx, view, window_size)?;
            Ok(format!(",\"view\":\"{view:?}\""))
        }
        Command::Key { key, count } => {
            cx.update_window(*window, |_, window, cx| {
                let keystroke = Keystroke::parse_with_os(&key, cx.platform_info().os)
                    .map_err(|error| error.to_string())?;
                window.render_frame(cx);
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
                Ok::<_, String>(())
            })
            .map_err(|error| error.to_string())??;
            cx.run_until_parked();
            Ok(format!(",\"key\":{key:?},\"count\":{count}"))
        }
        Command::Type(text) => {
            cx.update_window(*window, |_, window, cx| window.input(&text, cx))
                .map_err(|error| error.to_string())?;
            cx.run_until_parked();
            Ok(format!(",\"type\":{text:?}"))
        }
        Command::Hover(id) => {
            cx.update_window(*window, |_, window, cx| {
                window.render_frame(cx);
                let id = SharedString::from(id.clone());
                if window.try_find(id.clone()).is_none() {
                    return Err(format!("hover: no element {id:?}"));
                }
                window.hover(id, cx);
                Ok(())
            })
            .map_err(|error| error.to_string())??;
            cx.run_until_parked();
            Ok(format!(",\"hover\":{id:?}"))
        }
        Command::Wait(duration) => {
            cx.advance_clock(duration);
            cx.run_until_parked();
            Ok(String::new())
        }
        Command::Appearance(mode) => {
            cx.update(|cx| Theme::change(mode, None, cx));
            cx.run_until_parked();
            Ok(String::new())
        }
        Command::NotificationClick(uid) => {
            let key = fake_key(uid).ok_or_else(|| format!("notification-click: bad UID {uid}"))?;
            cx.update_window(*window, |root, window, cx| {
                let inbox = root
                    .downcast::<Root>()
                    .ok()
                    .and_then(|root| root.read(cx).view().clone().downcast::<Inbox>().ok())
                    .ok_or("notification-click: the window shows no Inbox")?;
                inbox.update(cx, |inbox, cx| inbox.open_message(key, window, cx));
                Ok::<_, String>(())
            })
            .map_err(|error| error.to_string())??;
            cx.run_until_parked();
            Ok(format!(",\"uid\":{uid}"))
        }
        Command::Screenshot(path) => {
            cx.update_window(*window, |_, window, cx| window.render_frame(cx))
                .map_err(|error| error.to_string())?;
            let image = cx
                .capture_screenshot(*window)
                .map_err(|error| format!("screenshot failed: {error:#}"))?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blank_lines_and_comments_are_skipped() {
        assert_eq!(parse("  # scroll down"), Ok(None));
        assert_eq!(parse(""), Ok(None));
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
    fn notification_click_takes_a_uid() {
        assert_eq!(
            parse("notification-click 7"),
            Ok(Some(Command::NotificationClick(7)))
        );
        assert!(parse("notification-click latest").is_err());
    }

    #[test]
    fn unknown_commands_are_errors() {
        assert!(parse("click label:Save").is_err());
    }

    #[test]
    fn size_parses_width_by_height() {
        assert_eq!(parse_size("900x700"), Some((900., 700.)));
        assert_eq!(parse_size("900"), None);
    }
}
