# ADR-0001: All-Rust desktop app on GPUI Kit

Status: accepted (2026-12-10)

## Decision
The whole client, UI included, is Rust. The UI uses GPUI through **GPUI Kit** (`longbridge/gpui-component`, Apache-2.0), pinned to an exact version (`gpui-kit = "=0.13.0"` at the time of writing) with `Cargo.lock` committed. GPUI is used only through GPUI Kit's re-exports: GPUI Kit builds on `gpui-pre` (a snapshot of Zed's GPUI), which is a different crate from the official `gpui` 0.3.0, and the two cannot be mixed. Upgrades are deliberate, one GPUI Kit release at a time.

## Why
- No webview or JS runtime: the only route to a resident-memory figure well below Thunderbird's.
- GPUI Kit gives shadcn-style components (virtual list, table, input, dock, tabs, themes), AccessKit roles, a test harness and a scriptable driver for headless verification.
- Prior art on the same stack: Aviary (Apache-2.0, mail/calendar on GPUI Kit), Overlook, Spool, Nimbra (MIT).

## Rejected
- Tauri/React/shadcn: webview memory (~140 MB idle) defeats the pitch.
- Official `gpui` 0.3.0 directly: no component library; revisit when GPUI Kit moves to it.
- Slint/iced/Makepad: weaker component story for a dense desktop app.

## Consequences
Pre-1.0 churn; expect API breaks on upgrade. Rust toolchain ≥ 1.100. Linux needs `pkgconf fontconfig wayland libxkbcommon libxcb libxkbcommon-x11 vulkan-icd-loader`, plus `xorg-server-xvfb vulkan-swrast` for headless tests.
