# Spike: HTML email rendered natively with Blitz (#12)

Question: can real HTML email be shown well inside GPUI without a webview (ADR-0004)?

Answer: yes. Blitz lays out the sanitised HTML, vello_cpu paints it into images, and the reader shows them with a clickable hotspot over each link. All five corpus newsletters keep their layout, colours, tables, buttons and fonts. A message takes 6–13 ms to render on the G14 (up to ~20 ms at scale factor 2) and holds 1.5–3.5 MB while it is open (4.5–11 MB at scale factor 2). No Blitz patches were needed. The Markdown fallback is readable but drops the layout, so it stays the fallback, used for "Simplified" and when Blitz fails. ADR-0004 is now accepted on this basis.

Measured on the G14 (Ryzen, 12 threads, 16 GB), Rust 1.100.0, release builds, Mesa lavapipe under Xvfb, as in the #11 spike.

## What was built

- **`crates/render` (`mail-render`)**: `render(html, width, scale, remote) -> Page`. It uses `blitz-dom`/`blitz-html`/`blitz-paint`/`blitz-traits` 0.3.0-beta.7 from crates.io, with `system-fonts` and `floats` and without SVG, WOFF or AccessKit. Painting goes through `anyrender_vello_cpu` 0.20.
  - The page is laid out at the reader's width and scale factor, then painted in bands of at most 2,048 physical rows. GPU textures have a maximum size and a long newsletter would exceed it as one image.
  - A `Page` holds its logical size, the bands (RGBA) and the links. Each link has its href, its text and one rectangle per line, from Blitz's `getClientRects`. Only http, https and mailto links are kept (`opens_externally`); the simplified view draws links with other schemes as plain text.
  - Pages are cut off at 64 MiB of pixels, so a hostile message can't allocate without bound at any width or scale factor. At 593 px that is about 28,000 px of page, or 7,000 px at scale factor 2; the page is marked `truncated` and the reader shows a notice under it that points to the simplified text. A panic inside Blitz or Stylo is caught and returned as an `Error`.
  - `to_markdown(html)` is the fallback. It uses `htmd` 0.7, drops images, turns layout tables into a run of blocks and keeps `<pre>` as a code block.
  - The approach (`render_page`, `paint_band`, the mail stylesheet, the width probe and the RGBA→BGRA image) follows Aviary's reader (Apache-2.0), with attribution in `THIRD_PARTY_NOTICES.md`.
- **The reader in `crates/app`** (`src/reader.rs`) shows the selected message's header, the remote content bar and the body.
  - An absolutely positioned `canvas` measures the body's width and scale factor. A render runs on the background executor whenever the message, width, scale or remote setting changes; at most one runs at a time, and when it finishes the next starts if the target moved on.
  - Bands are shown as `img(Arc<RenderImage>)`, and the previous page's images are dropped from GPUI's atlas when it is replaced. Link hotspots are `div`s with `Role::Link`, the link text as their accessible label, a tooltip with the URL and `cx.open_url` on click.
  - `v` or the "Simplified" button switch to the Markdown in GPUI Kit's `TextView::markdown`. If Blitz fails, the reader falls back to it with a note.
  - `i` or the bar's button loads or blocks remote content. Opening another message blocks it again. When some of it fails, the bar says why (unreachable, refused by the server, or over the message's limits) and `shift-i` or Retry fetches it again (#90).
  - Scrolling uses the kit's `overflow_y_scrollbar`, keyed by message so each message opens at the top.
- **Five newsletters** were added to the mime corpus (`crates/mime/tests/corpus/`), with snapshots:
  - `01` (tables, existing)
  - `29` an essay newsletter
  - `30` a shipping receipt with nested tables
  - `31` a forge release notification with a code block and a bordered table
  - `32` an MJML-style promo with a dark hero and inline-block columns

  They are the first rows of the inbox.

## Screenshots

`scripts/ui/reader.txt` renders each newsletter in the reader at 1280×800, laid out by Blitz and then as simplified text, plus two in the dark theme. All screenshots were opened and compared; they are in `evidence/12/` locally and in the CI `ui` job's artefacts. Shots at 900×700 were taken too. Remote content stays blocked throughout.

| Newsletter | Blitz | Markdown fallback |
|---|---|---|
| 01 tables | The grey outer strips, the heading, the two stories side by side, the orange "Read more" button and the small grey footer are all there. The blocked logo leaves an empty box at its `width`/`height`. | The heading, paragraphs and links are kept. The two stories become two paragraphs. |
| 29 essay | Close to a browser: Georgia falls back to Noto Serif here, with real bold and italic, the coloured blockquote rule and the `hr` are drawn, and the measure is set by the sender. | All the text, the blockquote and the links. The serif typography and colours are lost. |
| 30 receipt | The grey frame, the white card with rounded corners, the right-aligned order number, the blue "Track your package" button with its padding, the item table's columns and the totals. Grey squares stand where the product images are blocked. | Readable but long: each table cell becomes its own paragraph ("Item", "Qty", "Price", "Mechanical keyboard", "1", "€129.00", …). |
| 31 release notes | Looks like the forge's own page: inline code, the grey code block with its indentation, bullets, and the bordered asset table with rounded corners. | Headings, the list and links. The code block is a fenced code block. The asset table becomes one paragraph per cell. |
| 32 promo | The dark hero with the centred serif headline and the pill-shaped button, then the three product columns. They wrap 2 + 1 at this width because the sanitiser drops the MJML `<style>` media query. | The text and links in order. The hero and columns are gone. |

In the dark theme the page stays on white paper (`32`, `31`): email is written for a white page. At 900×700 the reader pane is only 213 px wide, because the list keeps its width. Blitz reflows each message to that width. The header and the remote content bar wrap rather than clip.

## Render time and memory per message

`crates/render/examples/measure.rs` runs one message per process at 593 px, the reader body's width in a 1280×800 window. It reports:

- the first render;
- the median of five more renders;
- the RGBA bytes of the bands;
- `VmRSS` growth while the page is held;
- peak growth (`VmHWM` after resetting it through `/proc/self/clear_refs`);
- the Markdown conversion.

```
cargo run --release -p mail-render --example measure -- 30-newsletter-receipt.eml 593 1
```

| Message | Page (CSS px) | First render | Median | Pixels | RSS held | RSS peak | Markdown |
|---|---|---|---|---|---|---|---|
| 01 tables | 593×426 | 7 ms | 6 ms | 1.0 MB | 1.5 MB | 1.6 MB | 0.16 ms |
| 29 essay | 593×1019 | 29 ms | 13 ms | 2.3 MB | 3.5 MB | 5.0 MB | 0.16 ms |
| 30 receipt | 593×783 | 13 ms | 12 ms | 1.8 MB | 3.4 MB | 3.9 MB | 0.24 ms |
| 31 release notes | 593×641 | 21 ms | 11 ms | 1.4 MB | 2.9 MB | 3.5 MB | 0.19 ms |
| 32 promo | 593×739 | 12 ms | 10 ms | 1.7 MB | 3.1 MB | 3.9 MB | 0.22 ms |
| 01, scale 2 | 593×423 | 8 ms | 7 ms | 3.8 MB | 4.5 MB | 5.0 MB | |
| 29, scale 2 | 593×1018 | 20 ms | 17 ms | 9.2 MB | 10.7 MB | 12.3 MB | |
| 30, scale 2 | 593×782 | 18 ms | 16–23 ms | 7.1 MB | 8.7 MB | 9.1 MB | |
| 31, scale 2 | 593×641 | 16 ms | 14 ms | 5.8 MB | 7.6 MB | 8.4 MB | |
| 32, scale 2 | 593×740 | 18 ms | 13 ms | 6.7 MB | 8.4 MB | 9.2 MB | |

Other agents' builds were running on the machine at the same time, so allow a few milliseconds of noise; three more runs of `30` at scale 2 gave medians of 16–19 ms.

- The first render in a process also scans the system fonts, which takes 30–55 ms once. "First render" above is a message's first render after that. It is higher for `29` and `31` because they are the first to use serif and monospace faces.
- Before the documents shared one font collection, every render rescanned the fonts and took 40–70 ms (`blitz-dom` builds a new `fontique::Collection` per document unless it is given one). Sharing it cut renders to the times above; Aviary does the same. Each document gets an unshared clone: it shares the scan but not the fonts registered later, so web fonts one message loads don't stay around for the next.
- What a message holds is its pixels plus about 1.5 MB. The pixels are width × height × 4 × scale². In the app GPUI also keeps a copy in its texture atlas: system memory on lavapipe, VRAM on a real GPU.
- The Markdown conversion is 100× cheaper than a render, which is why previews and search text should use it.

**In the app.** `scripts/rss.sh` on the real window under Xvfb, with newsletter `01` open and rendered:

| | Idle RSS |
|---|---|
| #11 baseline (no reader), 3 runs | 214–217 MB |
| This branch, 3 runs | 240–247 MB |

`smaps_rollup` puts most of the +25–30 MB in file-backed code, not in data:

- **App code:** 29 → 45 MB resident. These are the Blitz, Stylo, Parley and vello_cpu pages touched by the first render.
- **Anonymous memory:** 57 → 62.5 MB. That covers one page of pixels, the font collection and Stylo's caches.
- **Driver libraries:** `libnvidia-gpucomp` varies by itself (23 → 30 MB). GPUI's GL backend loads it even with Vulkan forced to lavapipe (see #11).

The CI runners have no NVIDIA libraries, so the 250 MB budget in `scripts/ui-check.sh` keeps its margin there. Locally it is now close (247 MB at worst).

To check that switching messages frees the old page, the headless driver went through the five newsletters 80 times. RSS went from 182 MB with the first message to 185–187 MB and stayed there.

**Binary size:** release with the driver, unstripped, went from 64.9 MB (#11) to 92.7 MB (+27.8 MB). Stripped, it is 68.2 MB. Stylo is most of the growth. The change adds 55 crates to `Cargo.lock`.

## What worked

- **No Blitz patches.** The crates.io releases did everything needed through public API:
  - `HtmlDocument::from_html` with a viewport and user-agent sheets;
  - `resolve_at_time_origin`;
  - `paint_scene` into an `anyrender` scene, with `set_viewport_scroll` to pick each band;
  - `query_selector_all("a[href]")` with `node_client_rects` for the links.
- **Remote content.** Blocking is free: the sanitiser rewrites every remote URL to `remote:N`, and Blitz gets no net provider. With remote content allowed, `RemoteNet` maps `remote:N` back to the URL (`//host` becomes `https://host`) and fetches it with `ureq`, with an 8 s timeout and a 10 MB limit per resource. A small file can declare a huge image, so each image's header is read before Blitz decodes it, and a page's images may take 128 MiB together to decode, each charged at its peak: the pixels in the file's own colour type (a 16-bit PNG needs twice an 8-bit one's) plus the RGBA8 copy unless it is RGBA8 already. The charge follows the colour type of whatever decoders the build enables (the app build enables more than PNG, JPEG, GIF and WebP, for example EXR and TIFF, through feature unification). Past the budget images are refused. Four worker threads share the queue, and fetches still waiting when the page is painted are dropped. Blitz is re-resolved until nothing is in flight or 10 s have passed. Unit tests serve a PNG from a local socket: the pixel is painted, nothing is requested while blocked, no more than four requests are open at once, waiting fetches are dropped with the page, and PNGs whose headers declare more pixels than the budget, or the same pixels at 16 bits, are refused.
- **Fonts.** Blitz uses system fonts through fontique and renders real bold and italic. GPUI's chrome doesn't, because of the variable-font issue from #11.
- **Links, scroll and the fallback are tested in the real view.** GPUI UI tests cover:
  - the page is as wide as the body's content box, and is rendered again when the window is resized;
  - clicking a link opens its URL;
  - scrolling moves the links with the page;
  - `v` switches to the simplified text and back;
  - `i` toggles remote content;
  - the next message is blocked again.

  Reader unit tests check that a failed render falls back to the Markdown, that `i` in the original view renders the page again and fetches its images, that the next message's render doesn't wait for the last one's, that a page with remote content isn't shown once it is blocked again, and that a click in the simplified text opens an https link but not an `ssh:` one.

## What didn't, and the workarounds

1. **The sanitiser removes `<style>`, `class` and `<body>`.** Senders' stylesheets never reach Blitz, so media queries and class-based rules are lost (`32`'s three-column layout), and so are styles set on `<body>`. Inline styles and table attributes carry most newsletters. Keeping scoped `<style>` blocks would need the sanitiser to parse CSS; that is a follow-up.
2. **Blitz gaps fixed with user-agent CSS** (`MAIL_CSS`; each layout rule has a test):
   - `body { margin: 0 }` and `sans-serif`, since `<body>` and its styles are dropped;
   - `table { max-width: 100% }`, so 600 px layouts fit a narrower pane;
   - `td, th { min-width: 0 }`. Blitz lays tables out as CSS grids, where a cell's minimum is its content's width, so a 600 px table inside a padded cell (`30`) overflowed the page by its padding;
   - `table[align="center"]` gets auto margins. Browsers centre it; Blitz has no presentational hint for it (`32`'s button).
3. **Inline padding isn't painted.** `01`'s "Read more" link has `padding: 10px 20px` on an inline `<a>`. Browsers paint the background over the padding; Blitz paints it tight to the text. Buttons built as `inline-block` or table cells (`30`, `32`) are fine. This needs a fix in Blitz.
4. **Blitz matches images by the URL it asked for.** `RemoteNet` must answer `remote:3` with the bytes for `remote:3`, not with the real URL, or the image never appears. As a result, relative URLs inside a remote stylesheet don't resolve.
5. **Images need the embedder's decoders.** `blitz-dom` depends on `image` without formats, so `mail-render` turns on PNG, JPEG, GIF and WebP. SVG and WOFF fonts are off to keep the binary smaller.
6. **Test observation.** GPUI Kit's test queries only see elements registered with `.test_support()`, so the link hotspots and the simplified text register themselves. The call is a no-op without `test-support`.

## Limitations and follow-ups

- **Accessibility.** The page is pixels. Links are exposed as `Role::Link` with their text, but the rest of the text can't be read by a screen reader or selected. Blitz builds its own AccessKit tree (the `accessibility` feature); bridging it into GPUI's is the follow-up. Until then "Simplified" is the accessible view. Links can't be reached with Tab yet.
- **Memory for long messages.** Every band is painted up front and kept while the message is open. Aviary paints only the bands near the viewport; that is the next step if long newsletters matter. Until then pages are cut off at 64 MiB of pixels, which a long newsletter on a HiDPI screen can reach.
- **Content wider than the pane is clipped.** The page is laid out at the pane's width and never scrolls sideways. Tables shrink to fit, but a fixed-width `div`, an image or an unbreakable string wider than the pane is cut off at the right edge (tested). Horizontal scrolling would need the band images and link boxes to scroll together; "Simplified" shows the text meanwhile.
- **Dark theme.** Messages are shown on white paper. A message without its own background sits flush against the paper's edge. Adapting colours, as Aviary does, is a design decision for later.
- **Narrow windows.** DESIGN.md says the reader replaces the list below ~1000 px. That isn't built yet (#11), which is why the 900×700 shots have a 213 px pane.
- **Fetched resources are kept per message** (#90). A `Session` shares what a message's renders fetched, so a resize fetches nothing new; it is cancelled when the message changes, which stops a running render while it waits on the network or between bands and drops its waiting fetches. A page makes at most 64 requests, repeats of a URL included, and a message fetches at most 64 distinct URLs and 16 MiB.
- **The Markdown fallback flattens data tables** into a paragraph per cell. Joining a row's cells into one line, or emitting GFM tables for small non-layout tables, would read better.
- Previews and search text should come from `to_markdown` (or `mail_mime::html_to_text`), never from Blitz.

## Licences

Most of the new crates are MIT, Apache-2.0 or both (`ego-tree` is ISC). The exceptions are Servo's style crates, which are MPL-2.0: `stylo`, `stylo_atoms`, `stylo_derive`, `stylo_dom`, `stylo_static_prefs`, `stylo_traits`, `selectors`, `to_shmem`, `to_shmem_derive`, `app_units`, `cssparser-macros` and `uluru`. All of these are on `deny.toml`'s allow-list, and `cargo deny check` passes with no change to it. `htmd` is Apache-2.0. No code was copied from copyleft projects. The code adapted from Aviary is listed in `THIRD_PARTY_NOTICES.md`.

## Verification

- `scripts/gate.sh --changed`. Cargo.lock changed, so it checks the whole workspace: fmt, clippy, tests, deny and the diff guard. The tests include 27 in `mail-render` (render, links, bands, CSS rules, remote fetch against a local server, Markdown) and the reader's unit and UI tests in `app`.
- `scripts/ui-check.sh` runs `scripts/ui/reader.txt` with the other flows, then the idle RSS check.
