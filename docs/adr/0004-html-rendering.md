# ADR-0004: HTML email rendering

Status: proposed — decided by spike RM-010

## Options
1. **Blitz** (`blitz-dom`/`blitz-html`/`blitz-paint`, MIT/Apache, Stylo + Taffy + Parley) rasterised with `vello_cpu` to an image shown in GPUI, plus a hit-test layer for links and selection. Aviary (Apache-2.0) does exactly this with small patches to Blitz; copy its approach with attribution.
2. **Fallback:** `ammonia` sanitise → `html-to-markdown`/`html2text` → GPUI Kit `TextView::markdown`. Always available, and used for previews, search text and when Blitz fails.
3. Webview (wry) or a Chromium child process: rejected — 100 MB+ per process, defeats the memory goal.

## Rules regardless of option
Sanitise first. Remote content (images, CSS, fonts, tracking pixels) blocked by default; "load remote content" per message. No JavaScript, ever.
