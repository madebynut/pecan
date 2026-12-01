# Pecan rich text refinements

Upstream: gpui-base 0.12.0, Apache-2.0. LICENSE-APACHE is preserved. The workspace uses a local crates.io patch. Cargo.toml is the published manifest. `PECAN-PATCH.diff` is the whole difference from the registry release; applying it with `patch -p1` reproduces this directory.

Inline code explicitly configured with self_center is vertically centered with its glyphs. The compact background and padding retain the native selection and copying paths.

Read-only task markers use 16px neutral checkboxes with a 1px subdued border, 3px corners and a soft checked fill. The check is a native SVG mask tinted by the reading foreground and rasterized at the window's actual scale. Both states center on the first text line without affecting selection, copying or Markdown task syntax.

Markdown strong text uses FontWeight::SEMIBOLD instead of BOLD. PingFang SC, the default Chinese face, has no heavier weight than Semibold, so Chinese and Latin strong text keep the same weight. The upstream tests that check the strong weight expect SEMIBOLD.

TextViewStyle has opt-in paragraph justification. Body paragraphs use the patched GPUI TextLayout for shared painting, selection, and link coordinates. Headings and ordinary table cells retain their alignment; nowrap tables do not stretch. Mixed inline flows distribute available width among text fragments, keeping code and math atoms intact. Their width/typography cache includes alignment, so unchanged frames reuse wrapping and positioning. A justified row's measured width includes the space it was stretched by; trailing whitespace stays outside the measured width as upstream.

Scrollable nested CodeBlock also scrolls horizontally when `overflow.x` is Scroll, and uses a native div border outside its scroll track, with fixed actions and masks/scrollbars only on opted-in axes. Link hover submits one cursor request, choosing PointingHand for actual link glyphs and IBeam for selectable plain text in views that show a text cursor. Existing table and text-selection behavior is preserved.

The editor intersects its text bounds with the ancestor content mask, so a fully expanded read-only Editor inside a scrolled document shapes only its visible rows. The editor viewport, scroll range and the content-space coordinates used for selection are unchanged.

The fold gutter is reserved only when the editor has fold candidates (DisplayMap::has_fold_candidates), so code with nothing to fold starts at the normal left padding; the upstream gutter test expects no fold lane for its text, which has nothing to fold. Where a gutter exists, upstream clips text to its side of the gutter, so horizontally scrolled code does not run under the fold chevrons.

TextViewStyle has with_heading_bottom_gap (default 0.35, relative to the heading size). Pecan uses 0.65 to match its HTML and PDF exports.

PECAN-PATCH.diff contains the text changes against the registry source. Application tests cover capsule centering, paragraph endings and copying, table vertical centering/explicit breaks/horizontal scrolling, and native code-border paint/clipping at 1x and 2x. These geometric tests do not substitute for actual desktop pixel verification.

MarkdownExtensions has opt-in inline_code_emphasis. It uses the existing Markdown parser at document preparation, retains a single selectable native code capsule, and composes rendered/source ranges. Code fences and unsupported inline code syntax remain literal. Native tests cover nested marks, whitespace, nonzero source offsets, selection and literal fences.

TextView has an opt-in on_first_line_ink observation during prepaint. Text and mixed inline fragments report their visible glyph extent in window coordinates after native shaping and wrapping. Pecan places note symbols in a gutter around that first row's ink center rather than shifting all text or using fixed font offsets. Views without observers do not query glyph bounds. The callback shares the existing layout and does not alter source indices, hit testing, line height or selection. Native layout and real Metal pixel tests cover Chinese/English, mixed marks, enlarged titles, inline code and wrapping.

Without an on_link_click handler, a clicked link reaches the system opener only when `is_web_link` accepts it: http and https URLs with an authority, and non-empty mailto URLs. Document text is untrusted, and the opener launches whatever the OS associates with a URL, so `file:`, `smb:`, registered app protocols and relative paths are not opened. Pecan installs no handler, so every document view gets this check; its tests in crates/pecan-app/src/reading.rs cover allowed and refused URLs.
