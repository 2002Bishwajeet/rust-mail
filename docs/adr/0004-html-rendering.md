# ADR-0004: HTML email rendering

Status: accepted (2026-12-10), decided by the spike in #12 (`docs/spikes/html-rendering.md`).

## Decision
1. **Blitz is the reader's renderer.** `crates/render` (`mail-render`) lays out the sanitised HTML with Blitz (`blitz-dom`/`blitz-html`/`blitz-paint` 0.3.0-beta.7: Stylo, Taffy, Parley) at the reader's width and scale factor, paints it with `vello_cpu` into bands of at most 2,048 rows, and the reader shows the bands as GPUI images with a hotspot over each line of each link (http, https and mailto open in the system browser). Rendering runs on a background thread. The approach is Aviary's (Apache-2.0), copied with attribution in `THIRD_PARTY_NOTICES.md`; no Blitz patches were needed, so Blitz comes from crates.io.
2. **Markdown is the fallback.** The sanitised HTML is converted with `htmd` (Apache-2.0) and shown with GPUI Kit's `TextView::markdown`. The reader uses it when the user picks "Simplified" (`v`) and whenever Blitz fails or panics. Previews and search text should come from the same conversion, not from Blitz.
3. **No webview.** wry or a Chromium child process stays rejected: 100 MB+ per process defeats the memory goal.

## Evidence
Five corpus newsletters were rendered with both renderers in the reader, and the screenshots were compared (`scripts/ui/reader.txt`). The five are a tables digest, an essay, a receipt with nested tables, release notes with a code block, and a promo with columns and a dark hero. Blitz kept the senders' layouts, colours, tables, buttons and typography. The Markdown fallback kept the text, headings, links and code blocks, and lost the layout.

At 593 px a render takes 6–13 ms in release, up to ~20 ms at scale factor 2, after one font scan of 30–55 ms per process. A message holds 1.5–3.5 MB while open, or 4.5–11 MB at scale factor 2, which is mostly its pixels. Idle RSS of the real window with a newsletter open went from 214–217 MB to 240–247 MB, mostly Blitz and Stylo code pages. Details and limits: `docs/spikes/html-rendering.md`.

## Rules regardless of option
Sanitise first. Remote content (images, CSS, fonts, tracking pixels) blocked by default; "load remote content" per message (`i`), reset when another message is opened. No JavaScript, ever.

## Consequences
- The page is pixels: its text can't be selected or read by a screen reader yet. Links are exposed as `Role::Link` hotspots with their text as the label; bridging Blitz's own AccessKit tree and text selection are follow-ups. Simplified view is the accessible path until then.
- The mime sanitiser strips `<style>`, `class` and body attributes, so senders' stylesheets never reach Blitz. Inline styles and table attributes carry most newsletters; loosening the sanitiser to keep scoped `<style>` is a follow-up.
- All bands are painted up front and kept while the message is open (width × height × 4 bytes at the scale factor), up to 64 MiB; longer pages are cut off, and the reader says so under the page. Painting only the visible bands, as Aviary does, is the next memory step for long messages.
