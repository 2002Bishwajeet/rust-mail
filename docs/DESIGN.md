# Design direction

rust-mail should feel calm, fast and quiet: a reading tool, not a dashboard. Think of the restraint of Apple Mail and Mimestream with the keyboard speed of Superhuman, on GPUI Kit's shadcn-like base.

**Function first (owner, 2026-12-10).** Until the owner and Claude sit down for a UI design session, UI work is functional: GPUI Kit's default components and the theme tokens, correct layout, keyboard paths, states and copy. Don't spend effort on visual styling, custom components or motion beyond that; the visual design comes later.

**Style: shadcn, decided by the owner (2026-12-10).** Neutral, quiet, content-first, using GPUI Kit's own shadcn-style components and tokens. Not Material UI and not Material 3 Expressive: no Material shapes, elevation, ripples or tonal colour roles on desktop. A native Android app later may follow Material there.

This file sets product-level choices. Everything else follows GPUI Kit's Design Guides (`.claude/skills/gpui-kit-design-guides/`), which every UI change must read. Where they differ, this file wins. The taste skill (`~/.claude/skills/design-taste-frontend`, app-screens guidance) is the bar for avoiding a generic, template look: apply its principles, not its web specifics.

## Principles

1. **Content first.** Mail text is the loudest thing on screen. Chrome (toolbars, borders, badges) is low contrast and few. No decorative gradients, shadows only for overlays.
2. **One accent.** A single accent colour for selection, focus and the primary action. Unread is shown by weight and a small dot, not colour floods. Red only for destructive confirmation and errors.
3. **Quiet density.** Comfortable by default (list rows ~56 px with two lines: sender + subject, snippet muted), compact option (~36 px, one line). Never cramped.
4. **Keyboard everything.** Every action has a key and shows it in its tooltip and in the command palette (Ctrl/Cmd-K). The mouse is optional.
5. **Instant.** Every interaction responds within one frame from local state; the network catches up in the background. No spinners for local actions; a thin progress line for sync.
6. **Trust is visible.** Encryption and signature state are always shown in the reader header with a lock/seal glyph and a plain-language line ("Encrypted · Signed by Alice ✓"). Blocked remote content shows a quiet bar, not a warning.
7. **Agents are visible too.** Drafts or actions made through MCP carry a small "via agent" marker, and the activity log is one click away.

## Layout

- Three panes: sidebar (accounts, mailboxes, unread counts; collapsible), message list, reader. Below ~1000 px wide the reader replaces the list (back with Esc).
- The reader keeps a readable measure: body text max ~72 characters wide, centred in the pane.
- Compose opens as a pane over the reader, not a separate window, with To/Cc/Subject collapsed into one line until focused.
- Empty states are one short sentence and one action.

## Type, colour, spacing

- System UI font for chrome; body text 15 px with 1.5 line height in the reader; list 14 px.
- Use GPUI Kit's theme tokens and spacing scale (`cx.theme().spacing_tokens()`); never hard-code colours or pixel gaps outside the theme layer. Light and dark from day one, following the OS setting.
- Neutral greys with a slightly cool tint; accent default blue-violet, user-selectable later.

## Motion

Short and functional: 120–180 ms ease-out for panes and selection, none for list scrolling or typing. Respect reduced-motion. Archive/delete animate the row out so the user sees where it went, and show an Undo toast for 5 seconds.

## Copy

Plain, short, sentence case. "Archive", not "Move to archive folder". Errors say what happened and what to do ("Can't reach mail.example.com. Working offline; changes will sync when it's back.").

## Review checklist for UI PRs

Screenshots in light and dark at 1280×800 and 900×700; keyboard path works without the mouse; no hard-coded colours or gaps; text never clipped or overlapping; focus visible; reduced motion respected; idle RSS within budget.
