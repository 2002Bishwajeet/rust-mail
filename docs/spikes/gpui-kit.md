# Spike: GPUI Kit app shell (#11)

Question: does the UI stack from ADR-0001 build on the G14, can it be verified without a person, and what does it cost in build time, binary size and memory?

Answer: yes. `crates/app` is a GPUI Kit window with a sidebar and a virtualised list of 10,000 fake messages, j/k and arrow navigation, light and dark themes. It has interaction tests, scripted screenshot flows and an RSS check (`scripts/ui-check.sh`). One piece of the plan didn't exist yet: the GPUI Kit driver isn't in the published crate, so the app has a small one of its own (see below).

Measured on the G14 (Ryzen, 12 threads, 16 GB), Rust 1.100.0, `gpui-kit =0.13.0` (gpui-pre 0.3.16), one shared target dir, builds run one at a time through `scripts/harness/serial.sh`.

## Build time

| Build | Time |
|---|---|
| Cold debug, `cargo build -p app` (empty target dir) | ~3 min (168 s dependencies + 13 s app) |
| Then `--features driver` (turns on GPUI `test-support`, rebuilds the GPUI crates) | +84 s |
| Cold release, `--release --features driver` (non-GPUI deps already built in debug) | 5 min 47 s |
| Then release without `driver` | 2 min 21 s |
| Warm, after touching `inbox.rs` | debug 12 s, release 10 s |
| `cargo nextest run -p app --features driver` after a change | 17 s compile, 0.3 s for 18 tests |

The largest rustc process peaked at 3.5 GB, so the 8 GB `heavy` cap is enough. Debug and release builds, and builds with and without `test-support`, each compile GPUI separately. Clippy, tests and the driver all turn on `test-support`, so they share one build. The plain `cargo build` doesn't.

## Binary size

| Binary | Size |
|---|---|
| Release | 62.5 MB |
| Release, stripped | 45.2 MB |
| Release with `driver` | 64.9 MB |
| Debug (debug info) | 816 MB |

## Idle RSS with 10k rows

`scripts/rss.sh` started the release binary in a real X11 window under Xvfb (1280×800) with Mesa lavapipe as the Vulkan driver. It read the RSS after 5 s.

| Case | RSS |
|---|---|
| Release, 10,000 rows (3 runs) | 214–217 MB |
| Release, 1 row | 212 MB |
| Debug, 10,000 rows | 260 MB |

The 10,000 rows cost about 3 MB. `/proc/<pid>/smaps_rollup` for the release binary with 10,000 rows:

- Anonymous: 57 MB. About 40 MB of that is heap; another 22 MB is wgpu buffers shared through memfd.
- File-backed: 123 MB. Most of it is code from shared libraries:
  - `libLLVM`: 48 MB. Lavapipe uses LLVM to compile shaders on the CPU; a GPU driver wouldn't load it.
  - The app's own code: 29 MB.
  - `libnvidia-gpucomp`: 23 MB. GPUI creates its wgpu instance with `VULKAN | GL`. The GL backend opens EGL, and glvnd loads NVIDIA's EGL even though Vulkan is forced to lavapipe.
  - `libgallium`: 7 MB.

So the SPEC bar (idle RSS < 100 MB with 10k messages) can't be judged under lavapipe. The memory the app allocates itself (anonymous, 57 MB) is within that bar. Most of the rest is graphics-driver code.

`scripts/ui-check.sh` uses a budget of 250 MB, about 15% above this baseline. It catches regressions; it doesn't prove the SPEC bar. Measuring on the real GPU and compositor needs a desktop session and is a follow-up.

Since #13, `scripts/ui-check.sh` measures the real window with the 10,000-message demo Inbox open and alice's fixture account synced and in IDLE: 253 MB, of which 100 MB is graphics-driver code (lavapipe's LLVM, NVIDIA's EGL). Its budget is 290 MB, about 15% above. Even without the driver's code the app is at about 150 MB, so the SPEC bar of 100 MB is not met; #107 brings it down and makes `scripts/ui-check.sh` enforce 100 MB. `scripts/rss.sh` reads RSS from `/proc/<pid>/smaps_rollup`: on this machine's kernel `VmRSS` in `/proc/<pid>/status`, an estimate from per-CPU counters, read anywhere from 94 MB to 219 MB for the same window.

## What worked

- `gpui-kit = "=0.13.0"` with default features builds and runs on Linux. The defaults include `x11`, and `gpui-pre-platform` always builds with Wayland on Linux. Everything is reached through `gpui_kit::*` re-exports; nothing depends on `gpui` directly.
- Components from the kit itself:
  - `Sidebar` and `SidebarMenu` for the mailboxes.
  - `List` and `ListItem` for the messages. The list is virtualised, has AccessKit list, list-item and selected roles, handles up and down, and scrolls the selection into view. Rows also get an accessible label ("Unread, Ada Lovelace, Invoice 10000 for your account, 18:00").
  - The light and dark themes. The window follows the OS appearance through `observe_window_appearance`.
- j and k are two key bindings onto the list's own `SelectDown` and `SelectUp` actions. The bindings use a `MessageList` key context, so other lists keep j and k for typing.
- Interaction tests (`crates/app/tests/ui.rs`) use `#[gpui_kit::test]`, `TestAppContext` and `TestWindowExt::press`. They drive the production `Inbox` with real key events and need no GPU or display.
- `HeadlessAppContext` with `gpui_kit::platform::current_headless_renderer` (WGPU) renders the real view offscreen. On lavapipe the screenshots are deterministic. The flow in `scripts/ui/inbox.txt` (light, dark, then 5,000 rows down) runs in 12 s in release.
- The real X11 window renders correctly under Xvfb with lavapipe. Captured with `import -window root`, it looks the same as the driver screenshots.

## What didn't

- **No `gpui-kit/driver` in 0.13.0.** The stdin driver the issue asks for exists on GPUI Kit's `main` but isn't published, and ADR-0001 pins releases. `crates/app/src/driver.rs` (~150 lines, behind the `driver` feature) implements the commands we need with the same names: `key <k> [count]`, `appearance light|dark` and `screenshot <path>`. It renders the real `Inbox` with GPUI's headless renderer. Delete it when a GPUI Kit release ships the driver.
- **No screenshots of real windows.** In gpui-pre 0.3.16, `Window::render_to_image` isn't implemented for X11 or Wayland windows. Screenshots therefore come from the offscreen renderer. `scripts/ui-check.sh` still runs the flows under `xvfb-run`, and it runs the RSS check against the real window.
- **Font weights don't render.** On Linux, GPUI maps `.SystemUIFont` to "IBM Plex Sans". Plex isn't installed here and GPUI doesn't register it for apps, so fontconfig picks a fallback. In the headless driver that was Adwaita Sans, a variable font, and cosmic-text draws variable fonts at their default weight. In the X11 window, semibold didn't render either. As a result, unread rows are marked by the dot and full-contrast subjects, and the bold weight from DESIGN.md is missing. Follow-up: bundle a UI font with static weights under OFL-1.1, which `deny.toml` allows, and set it in the theme.
- **Icons beyond the default set render blank.** `gpui_kit::assets::Assets` embeds only the 101 component icons, and Send, FilePen, Archive and Trash aren't among them. `src/assets.rs` adds them with `icon_assets!`, which costs a few KB.
- **Moving the selection in `List` costs O(n).** `RowsCache::position_of` scans every row on each move. Near row 5,000 that's about 2 ms per keypress in release and 17 ms in debug. That's fine for 10k rows but not for 100k. The ids GPUI Kit generates for list items also depend on the index (`list-item-{ix}`). When the store-backed list arrives, it should probably keep selection by message id over `v_virtual_list`.
- Debug builds are slow to drive: the same flow takes 90 s in debug against 12 s in release. That's why the UI check builds in release.

## Blocked on an owner decision: `cargo deny`

GPUI Kit's dependency tree fails `cargo deny` as `deny.toml` stands:

- **Licences.** `enum-iterator` 2.3.0 and `enum-iterator-derive` 1.5.0 are 0BSD. `gpui-component` requires them, so they can't be turned off with a feature. 0BSD has no conditions at all, but it isn't on the allow-list, and adding it is the owner's call (CLAUDE.md, Licensing).
- **Unmaintained advisories, all transitive through GPUI:** `instant` (RUSTSEC-2024-0384), `paste` (RUSTSEC-2024-0436), `rustls-pemfile` (RUSTSEC-2025-0134), `ttf-parser` (RUSTSEC-2026-0192), `zbus_names` (RUSTSEC-2026-0371), `zvariant` (RUSTSEC-2026-0370) and `zvariant_derive` (RUSTSEC-2026-0372). None are vulnerabilities. One option is `unmaintained = "workspace"` under `[advisories]`, which reports only unmaintained crates we depend on directly. Another is an ignore entry per ID, with a reason.

## Verification

- `scripts/gate.sh --changed`: fmt, clippy, the 11 tests in `app` (7 unit tests and 4 UI tests; the driver parser's 7 tests run with `--features driver`), deny and the diff guard.
- `scripts/ui-check.sh`: the release build, `scripts/ui/inbox.txt` under `xvfb-run` with screenshots in `evidence/`, and idle RSS against 250 MB.
