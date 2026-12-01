//! Reuse Markdown semantics and the existing renderers without constructing reading rows.
use super::{Snapshot, images::Images, note_icons::Icons};
use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use http_client::HttpClient;
use pecan_document::AlertKind;
use pecan_math::{MathFont, MathStyle, Presentation};
use pecan_mermaid::Appearance;
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fmt::Write as _,
    path::Path,
    sync::{Arc, LazyLock},
};

pub(super) const MAX_OUTPUT: usize = 128 * 1024 * 1024;
pub(super) const MAX_NOTE_DEPTH: usize = 32;

pub(super) fn options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_MATH
        | Options::ENABLE_HEADING_ATTRIBUTES
}

pub(super) enum NoteMarker {
    Open {
        kind: Option<AlertKind>,
        titled: bool,
    },
    Close,
}

/// Raw HTML tokens for the PDF and Word exports. Comments and `script`/`style` bodies
/// are matched whole, even across lines or left unterminated, so their text is dropped;
/// tags capture the closing slash and the name.
pub(super) static HTML_TOKEN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r#"(?is)<!--.*?(?:-->|\z)|<script\b.*?(?:</script\s*>|\z)|<style\b.*?(?:</style\s*>|\z)|<(/?)([a-z][a-z0-9]*)\b(?:[^>"']|"[^"]*"|'[^']*')*>"#,
    )
    .expect("valid pattern")
});

pub(super) fn highlight_edge(raw: &str) -> Option<NoteMarker> {
    let (_, tail) = raw.split_once("class=\"")?;
    let (classes, _) = tail.split_once('"')?;
    let has = |class| classes.split_ascii_whitespace().any(|token| token == class);
    if has("pecan-highlight-end") {
        Some(NoteMarker::Close)
    } else if has("pecan-highlight") {
        let kind = [
            AlertKind::Note,
            AlertKind::Info,
            AlertKind::Tip,
            AlertKind::Important,
            AlertKind::Warning,
            AlertKind::Caution,
            AlertKind::Error,
        ]
        .into_iter()
        .find(|kind| has(kind.class()));
        Some(NoteMarker::Open {
            kind,
            titled: kind.is_some() || has("pecan-highlight-titled"),
        })
    } else {
        None
    }
}

/// Only the first generated title prefix is replaced; body and source emoji stay literal.
pub(super) fn note_text<'a>(text: &'a str, pending: &mut Option<AlertKind>) -> &'a str {
    pending
        .take()
        .and_then(|kind| text.strip_prefix(kind.icon()))
        .map_or(text, |tail| tail.strip_prefix(' ').unwrap_or(tail))
}

#[cfg(test)]
pub(super) const NOTE_FIXTURE: &str = "> [!NOTE] 💡 自定义\n> 保留 ℹ️ 正文。\n\n> [!NOTE]\n> 第二条提示。\n\n:::\n💡 提示正文 `ℹ️`\n:::\n\n```text\n⚠️ 💡 ℹ️ ❗ 🚫 ❌\n```\n";

/// Markers are empty divs around the note. Open the first and close the second
/// so the paragraphs, including lists, sit inside the highlight.
fn wrap_highlights(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;
    while let Some(offset) = html[cursor..].find("<div class=\"pecan-highlight") {
        let start = cursor + offset;
        out.push_str(&html[cursor..start]);
        let tail = &html[start..];
        let Some(tag_end) = tail.find('>') else {
            out.push_str(tail);
            return out;
        };
        let opening = &tail[..=tag_end];
        if tail[tag_end + 1..].starts_with("</div>") {
            let marker_len = opening.len() + "</div>".len();
            let marker = &tail[..marker_len];
            match highlight_edge(marker) {
                Some(NoteMarker::Open { .. }) => out.push_str(opening),
                Some(NoteMarker::Close) => out.push_str("</div>"),
                None => out.push_str(marker),
            }
            cursor = start + marker_len;
        } else {
            out.push_str(opening);
            cursor = start + opening.len();
        }
    }
    out.push_str(&html[cursor..]);
    out
}

pub(super) fn export_markdown(source: &str) -> std::borrow::Cow<'_, str> {
    // A byte order mark would turn a first-line heading or fence into text.
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    // Front matter (`SKILL.md`) prints as a YAML code block, not a heading.
    match pecan_document::expand_front_matter(source) {
        std::borrow::Cow::Borrowed(source) => expand_containers(source),
        std::borrow::Cow::Owned(source) => {
            std::borrow::Cow::Owned(expand_containers(&source).into_owned())
        }
    }
}

fn expand_containers(source: &str) -> std::borrow::Cow<'_, str> {
    let alerts = pecan_document::expand_alerts(source);
    if !alerts.contains(":::") {
        return alerts;
    }
    std::borrow::Cow::Owned(pecan_document::expand_callouts(alerts.as_ref()).into_owned())
}

pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn highlighted_html(source: &str, language: &str) -> Result<String> {
    let mut output = String::with_capacity(source.len() * 2);
    for (range, ink) in super::code::spans(source, language) {
        let text = escape(&source[range]);
        if ink == super::code::Ink::default() {
            output.push_str(&text);
            continue;
        }
        output.push_str("<span style=\"");
        if let Some([red, green, blue]) = ink.rgb {
            write!(output, "color:#{red:02x}{green:02x}{blue:02x};")?;
        }
        if ink.bold {
            output.push_str("font-weight:600;");
        }
        if ink.italic {
            output.push_str("font-style:italic;");
        }
        write!(output, "\">{text}</span>")?;
    }
    Ok(output)
}

/// Inline code accepts emphasis only; block syntax, links and HTML remain literal.
/// Most identifiers take the allocation-light literal path.
pub(super) fn code_events(text: &str) -> Vec<Event<'_>> {
    let literal = || vec![Event::Text(text.into())];
    if !text.contains(['*', '_', '~']) {
        return literal();
    }
    let core = text.trim_matches(' ');
    let leading = text.len() - text.trim_start_matches(' ').len();
    let trailing = text.len() - text.trim_end_matches(' ').len();
    let mut events: Vec<_> = Parser::new_ext(core, Options::ENABLE_STRIKETHROUGH).collect();
    if !matches!(events.first(), Some(Event::Start(Tag::Paragraph)))
        || !matches!(events.last(), Some(Event::End(TagEnd::Paragraph)))
        || !events.iter().any(|event| {
            matches!(
                event,
                Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough)
            )
        })
        || events[1..events.len() - 1].iter().any(|event| {
            !matches!(
                event,
                Event::Text(_)
                    | Event::SoftBreak
                    | Event::HardBreak
                    | Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough)
                    | Event::End(TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough)
            )
        })
    {
        return literal();
    }
    events.pop();
    events.remove(0);
    if leading > 0 {
        events.insert(0, Event::Text(text[..leading].into()));
    }
    if trailing > 0 {
        events.push(Event::Text(text[text.len() - trailing..].into()));
    }
    events
}

/// Complete HTML with only embedded resources, no scripts or external style sheets.
pub(super) async fn html(snapshot: &Snapshot, client: Arc<dyn HttpClient>) -> Result<String> {
    let mut images = Images::new(&snapshot.directory, client);
    let mut icons = Icons::default();
    let mut language_icons = super::language_icons::Icons::default();
    let mut formats = super::code::Formats::new(
        snapshot.codes.clone(),
        snapshot.preferences.code_tab_size.clone(),
    );
    let mut note_heading = None;
    let mut note_prefix = None;
    let mut note_title_open = false;
    let mut events = Vec::new();
    let mut inserts = Vec::new();
    let source = export_markdown(snapshot.document.source());
    // Cells with lists, tasks or breaks arrive as block events, as in Word and PDF.
    let mut parser = super::table::events(source.as_ref()).peekable();
    let mut insert_bytes = 0;
    let mut event_bytes = 0;
    // Raw HTML is cleaned as one fragment so nested tables/links remain well formed.
    // Trusted renderer output is inserted afterwards, keeping its SVG/CSS intact.
    // A per-export nonce keeps a document's own `data-pecan-export` spans from
    // selecting, repeating or reordering trusted fragments.
    let nonce = format!(
        "{:016x}",
        std::hash::BuildHasher::hash_one(&std::hash::RandomState::new(), ())
    );
    let insert = |html: String,
                  events: &mut Vec<Event<'_>>,
                  inserts: &mut Vec<String>,
                  bytes: &mut usize|
     -> Result<()> {
        *bytes += html.len();
        ensure!(*bytes <= MAX_OUTPUT, "HTML 超过 128 MiB 导出预算");
        events.push(Event::Html(
            format!(
                "<span data-pecan-export=\"{nonce}-{}\"></span>",
                inserts.len()
            )
            .into(),
        ));
        inserts.push(html);
        Ok(())
    };
    // An HTML block arrives one line per event; a tag or comment may span lines,
    // so its lines are rewritten as one fragment. Note markers stay separate events.
    let mut html_block = String::new();
    while let Some(event) = parser.next() {
        let block_line = matches!(&event, Event::Html(raw) if highlight_edge(raw).is_none());
        if !html_block.is_empty() && !block_line {
            let raw =
                rewrite_html_images(&std::mem::take(&mut html_block), &mut images, None).await?;
            event_bytes += raw.len();
            events.push(Event::Html(raw.into()));
        }
        if block_line {
            if let Event::Html(raw) = event {
                html_block.push_str(&raw);
            }
            continue;
        }
        match event {
            Event::Start(Tag::Paragraph) => {
                events.push(Event::Start(Tag::Paragraph));
                if let Some(kind) = note_heading.take() {
                    insert(
                        format!(
                            "<span class=\"note-heading\">{}<span class=\"note-heading-text\">",
                            icons.html(kind)?
                        ),
                        &mut events,
                        &mut inserts,
                        &mut insert_bytes,
                    )?;
                    note_title_open = true;
                }
            }
            Event::End(TagEnd::Paragraph) => {
                if note_title_open {
                    insert(
                        "</span></span>".into(),
                        &mut events,
                        &mut inserts,
                        &mut insert_bytes,
                    )?;
                    note_title_open = false;
                }
                events.push(Event::End(TagEnd::Paragraph));
            }
            Event::Code(text) => {
                let mut code = String::from("<code>");
                pulldown_cmark::html::push_html(&mut code, code_events(&text).into_iter());
                code.push_str("</code>");
                insert(code, &mut events, &mut inserts, &mut insert_bytes)?;
            }
            Event::Text(text) => {
                // Tight lists have no paragraph event, but keep a note mark in their first item.
                if let Some(kind) = note_heading.take() {
                    insert(
                        icons.html(kind)?,
                        &mut events,
                        &mut inserts,
                        &mut insert_bytes,
                    )?;
                    events.push(Event::Text(" ".into()));
                }
                let content = note_text(&text, &mut note_prefix);
                let text = if content.len() == text.len() {
                    text
                } else {
                    content.to_owned().into()
                };
                events.push(Event::Text(text));
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                let language = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                let mut code = String::new();
                for event in parser.by_ref() {
                    match event {
                        Event::End(TagEnd::CodeBlock) => break,
                        Event::Text(text) => code.push_str(&text),
                        _ => {}
                    }
                }
                let code = code.strip_suffix('\n').unwrap_or(&code);
                let diagram = if language.eq_ignore_ascii_case("mermaid") {
                    let _permit = snapshot.diagrams.slots.acquire().await;
                    // A diagram the renderer rejects is exported as its source, like any
                    // other code block, instead of failing the whole document.
                    snapshot
                        .diagrams
                        .renderer
                        .render_with_fonts(
                            code,
                            Appearance::Light,
                            &snapshot.preferences.diagram_fonts(),
                        )
                        .ok()
                } else {
                    None
                };
                let html = if let Some(diagram) = diagram {
                    let svg = STANDARD.encode(diagram.svg());
                    format!(
                        "<figure class=\"diagram\"><img alt=\"Mermaid 图表\" src=\"data:image/svg+xml;base64,{svg}\"></figure>"
                    )
                } else {
                    let formatted = formats.resolve(&language, code).await;
                    let code = formatted.as_ref().map_or(code, |output| output.text());
                    let code = highlighted_html(code, &language)?;
                    let logo = language_icons.html(&language);
                    format!(
                        "<section class=\"code-block\"><div class=\"code-language\">{logo}<span>{}</span></div><pre><code>{code}</code></pre></section>",
                        escape(if language.is_empty() {
                            "text"
                        } else {
                            &language
                        })
                    )
                };
                insert(html, &mut events, &mut inserts, &mut insert_bytes)?;
            }
            Event::InlineMath(ref source) | Event::DisplayMath(ref source) => {
                let style = if matches!(event, Event::DisplayMath(_)) {
                    MathStyle::Display
                } else {
                    MathStyle::Inline
                };
                let _permit = snapshot.math.slots.acquire().await;
                let formula = snapshot.math.renderer.render(
                    source,
                    Presentation {
                        font: if snapshot.preferences.math_font == "modern" {
                            MathFont::LatinModern
                        } else {
                            MathFont::StixTwo
                        },
                        style,
                        font_size: snapshot.preferences.math_size.round() as u8,
                        color: 0x242424,
                    },
                );
                let html = match formula {
                    Ok(formula) => {
                        let (width, height) = formula.dimensions();
                        let svg = STANDARD.encode(formula.svg());
                        let image = format!(
                            "<img class=\"formula\" alt=\"{}\" width=\"{width}\" height=\"{height}\" style=\"vertical-align:-{}px\" src=\"data:image/svg+xml;base64,{svg}\">",
                            escape(formula.speech()),
                            height - formula.baseline()
                        );
                        if style == MathStyle::Display {
                            format!("<div class=\"display-math\">{image}</div>")
                        } else {
                            image
                        }
                    }
                    // A formula the renderer rejects keeps its LaTeX source as inline code.
                    Err(_) => format!(
                        "<code>{}</code>",
                        escape(&math_source(source, style == MathStyle::Display))
                    ),
                };
                insert(html, &mut events, &mut inserts, &mut insert_bytes)?;
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let embedded = images.embed(&dest_url).await?;
                events.push(Event::Start(Tag::Image {
                    link_type,
                    dest_url: embedded.into(),
                    title,
                    id,
                }));
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                let mut generic_icon = false;
                if let Some(marker) = highlight_edge(&raw) {
                    match marker {
                        NoteMarker::Open { kind, titled } => {
                            note_heading = titled.then_some(kind);
                            note_prefix = kind;
                            generic_icon = kind.is_none() && !titled;
                        }
                        NoteMarker::Close => {
                            note_heading = None;
                            note_prefix = None;
                        }
                    }
                }
                let raw = rewrite_html_images(&raw, &mut images, None).await?;
                events.push(Event::Html(raw.into()));
                // Keep the generic gutter mark even when the body is only code or an image.
                if generic_icon {
                    insert(
                        icons.html(None)?,
                        &mut events,
                        &mut inserts,
                        &mut insert_bytes,
                    )?;
                }
            }
            other => events.push(other),
        }
        if let Some(event) = events.last() {
            event_bytes += match event {
                Event::Text(text)
                | Event::Html(text)
                | Event::InlineHtml(text)
                | Event::Code(text) => text.len(),
                Event::Start(
                    Tag::Image {
                        dest_url, title, ..
                    }
                    | Tag::Link {
                        dest_url, title, ..
                    },
                ) => dest_url.len() + title.len(),
                _ => 32,
            };
        }
        ensure!(
            event_bytes + insert_bytes <= MAX_OUTPUT,
            "HTML 超过 128 MiB 导出预算"
        );
    }
    if !html_block.is_empty() {
        let raw = rewrite_html_images(&html_block, &mut images, None).await?;
        events.push(Event::Html(raw.into()));
    }
    let mut body = String::new();
    pulldown_cmark::html::push_html(&mut body, events.into_iter());
    // The markers are empty divs around the note. Turn them into one wrapper so the
    // paragraphs sit inside the highlight instead of beside two empty tags.
    let body = wrap_highlights(&body);
    // pulldown-cmark writes column alignment as a style. The sanitizer drops
    // every style and already allows `align` on cells, so translate that one
    // attribute first. Any other declaration is left for the sanitizer.
    let body = cell_alignment(&body);
    ensure!(
        body.len() + insert_bytes <= MAX_OUTPUT,
        "HTML 超过 128 MiB 导出预算"
    );
    let mut clean = ammonia::Builder::default();
    clean
        .add_tags(["input"])
        .add_tag_attributes("input", ["type", "disabled", "checked"])
        .add_allowed_classes(
            "div",
            [
                "footnote-definition",
                "pecan-highlight",
                "pecan-highlight-titled",
                "pecan-note",
                "pecan-info",
                "pecan-tip",
                "pecan-important",
                "pecan-warning",
                "pecan-caution",
                "pecan-error",
            ],
        )
        .add_tag_attributes("span", ["data-pecan-export"])
        .add_tag_attributes("th", ["align"])
        .add_tag_attributes("td", ["align"])
        .add_generic_attributes(["id"])
        .url_schemes(HashSet::from(["http", "https", "mailto", "data"]))
        // `data:` exists for embedded images; a link or other URL attribute with it
        // could open document-supplied HTML.
        .attribute_filter(|element, attribute, value| {
            let data = value
                .chars()
                .filter(|c| !c.is_ascii_whitespace() && !c.is_ascii_control())
                .take(5)
                .collect::<String>()
                .eq_ignore_ascii_case("data:");
            (!data || (element == "img" && attribute == "src")).then_some(Cow::Borrowed(value))
        })
        .url_relative(ammonia::UrlRelative::Custom(Box::new(fragment_url)));
    let body = clean.clean(&bounded_nesting(&body)).to_string();
    // Replace in one pass; repeated String::replace would copy every image for each formula.
    static PLACEHOLDERS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"<span data-pecan-export="([0-9a-f]{16})-(\d+)"></span>"#)
            .expect("valid pattern")
    });
    let mut rendered = String::with_capacity(body.len() + insert_bytes);
    let mut end = 0;
    for capture in PLACEHOLDERS.captures_iter(&body) {
        let matched = capture.get(0).expect("regex has a full match");
        rendered.push_str(&body[end..matched.start()]);
        end = matched.end();
        if capture[1] != *nonce {
            // Written by the document itself: an inert empty span.
            rendered.push_str(matched.as_str());
            continue;
        }
        let index = capture[2].parse::<usize>()?;
        if let Some(html) = inserts.get(index) {
            rendered.push_str(html);
        }
        ensure!(rendered.len() <= MAX_OUTPUT, "HTML 超过 128 MiB 导出预算");
    }
    rendered.push_str(&body[end..]);
    let rendered = align_note_symbols(&rendered, &snapshot.preferences)?;
    let prefs = &snapshot.preferences;
    let families = super::typography::families(&prefs.english_font, &prefs.chinese_font);
    let code_families = super::typography::families(&prefs.code_font, &prefs.chinese_font);
    let english = css_font(families.english_family());
    let chinese = css_font(families.chinese_family());
    let code = css_font(code_families.english_family());
    let css = format!(
        " :root{{--code-body:#{:06x};--code-header:#{:06x}}}body{{font-family:{english},{chinese},system-ui; font-size:{}px;line-height:{};max-width:{}px}}pre,code{{font-family:{code},{chinese},ui-monospace,monospace}}pre{{font-size:{}px}}",
        pecan_assets::LIGHT_CODE_BODY,
        pecan_assets::LIGHT_CODE_HEADER,
        prefs.font_size,
        prefs.line_height,
        prefs.reading_width,
        prefs.code_size
    );
    let html = format!(
        "<!doctype html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\"><meta name=\"pecan-language-mark-license\" content=\"{}\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; font-src data:; base-uri 'none'; form-action 'none'\"><title>{}</title><style>{}\n{css}</style></head><body>{rendered}</body></html>",
        escape(&pecan_assets::language::license()),
        escape(&snapshot.title),
        include_str!("style.css")
    );
    ensure!(html.len() <= MAX_OUTPUT, "HTML 超过 128 MiB 导出预算");
    Ok(html)
}

/// Element nesting kept for the sanitizer. Its HTML parser checks element scope
/// by walking the open-element stack, so each tag costs time proportional to the
/// depth, and a deep document costs the square of it. Readers flatten far
/// earlier anyway; 256 levels is far beyond any document written by hand.
const MAX_HTML_DEPTH: usize = 256;

/// Drop the start and end tags of elements nested deeper than [`MAX_HTML_DEPTH`],
/// keeping their content in the innermost kept element. HTML within the limit is
/// returned unchanged.
///
/// Elements whose end tag is optional (`p`, `li`, table cells …) do not count, as
/// the parser closes them implicitly; neither do void and self-closed elements.
/// shortcut: a light tokenizer, not the HTML tree builder; it can only miscount
/// markup that already nests past the limit by its own count.
fn bounded_nesting(html: &str) -> Cow<'_, str> {
    const VOID: &[&str] = &[
        "area", "base", "br", "col", "embed", "hr", "img", "input", "keygen", "link", "meta",
        "param", "source", "track", "wbr",
    ];
    const OPTIONAL_END: &[&str] = &[
        "p", "li", "dt", "dd", "option", "optgroup", "tr", "td", "th", "thead", "tbody", "tfoot",
        "colgroup", "caption", "rb", "rt", "rtc", "rp",
    ];
    // Their content is text up to the matching end tag.
    const RAW_TEXT: &[&str] = &[
        "script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes",
    ];
    let bytes = html.as_bytes();
    let space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c');
    // Open elements: name and whether its start tag was dropped.
    let mut stack: Vec<(String, bool)> = Vec::new();
    let mut open: HashMap<String, usize> = HashMap::new();
    let mut kept = 0;
    let mut drops: Vec<std::ops::Range<usize>> = Vec::new();
    let mut at = 0;
    while let Some(offset) = html[at..].find('<') {
        let start = at + offset;
        let rest = &html[start..];
        if let Some(comment) = rest.strip_prefix("<!--") {
            at = comment
                .find("-->")
                .map_or(html.len(), |end| start + 4 + end + 3);
            continue;
        }
        let closing = rest.starts_with("</");
        let name_start = start + if closing { 2 } else { 1 };
        if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
            if matches!(bytes.get(start + 1), Some(b'!' | b'?' | b'/')) {
                // A doctype, processing instruction or bogus comment ends at `>`.
                at = html[start..]
                    .find('>')
                    .map_or(html.len(), |end| start + end + 1);
            } else {
                at = start + 1;
            }
            continue;
        }
        let mut end = name_start;
        while end < bytes.len() && !space(bytes[end]) && !matches!(bytes[end], b'/' | b'>') {
            end += 1;
        }
        let name = html[name_start..end].to_ascii_lowercase();
        // Find the tag's `>`, skipping quoted attribute values.
        let mut cursor = end;
        let mut self_closing = false;
        let close = loop {
            match bytes.get(cursor) {
                None => break None,
                Some(b'>') => break Some(cursor),
                Some(b'=') => {
                    cursor += 1;
                    while cursor < bytes.len() && space(bytes[cursor]) {
                        cursor += 1;
                    }
                    if let Some(&quote @ (b'"' | b'\'')) = bytes.get(cursor) {
                        match html[cursor + 1..].find(char::from(quote)) {
                            Some(offset) => cursor += offset + 2,
                            None => break None,
                        }
                    }
                    self_closing = false;
                }
                Some(&byte) => {
                    self_closing = byte == b'/';
                    cursor += 1;
                }
            }
        };
        // A tag cut off by the end of input is dropped by the parser itself.
        let Some(close) = close else {
            break;
        };
        let tag = start..close + 1;
        at = close + 1;
        if closing {
            if open.get(&name).copied().unwrap_or(0) == 0 {
                continue;
            }
            // Close every element above the match, like the parser's end-tag steps.
            while let Some((top, dropped)) = stack.pop() {
                if let Some(count) = open.get_mut(&top) {
                    *count -= 1;
                }
                if !dropped {
                    kept -= 1;
                }
                if top == name {
                    if dropped {
                        drops.push(tag);
                    }
                    break;
                }
            }
            continue;
        }
        if RAW_TEXT.contains(&name.as_str()) {
            if !self_closing {
                let mut search = at;
                at = loop {
                    let Some(offset) = html[search..].find("</") else {
                        break html.len();
                    };
                    let candidate = search + offset;
                    if html
                        .get(candidate + 2..candidate + 2 + name.len())
                        .is_some_and(|text| text.eq_ignore_ascii_case(&name))
                    {
                        break candidate;
                    }
                    search = candidate + 2;
                };
            }
            continue;
        }
        if self_closing || VOID.contains(&name.as_str()) || OPTIONAL_END.contains(&name.as_str()) {
            continue;
        }
        let dropped = kept >= MAX_HTML_DEPTH;
        if dropped {
            drops.push(tag);
        } else {
            kept += 1;
        }
        *open.entry(name.clone()).or_default() += 1;
        stack.push((name, dropped));
    }
    if drops.is_empty() {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut end = 0;
    for drop in drops {
        out.push_str(&html[end..drop.start]);
        end = drop.end;
    }
    out.push_str(&html[end..]);
    Cow::Owned(out)
}

/// Rewrite `style="text-align: left|center|right"` on a table cell into the
/// `align` attribute. The value must be the whole style: an extra declaration
/// is not alignment and stays for the sanitizer to remove.
fn cell_alignment(html: &str) -> Cow<'_, str> {
    const MARKER: &str = "style=\"text-align: ";
    if !html.contains(MARKER) {
        return Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(MARKER) {
        let value_at = at + MARKER.len();
        let Some(end) = rest[value_at..].find('"') else {
            break;
        };
        let value = &rest[value_at..value_at + end];
        let aligned = matches!(value, "left" | "center" | "right") && cell_tag_open(&rest[..at]);
        out.push_str(&rest[..at]);
        if aligned {
            out.push_str("align=\"");
            out.push_str(value);
            out.push('"');
            rest = &rest[value_at + end + 1..];
        } else {
            out.push_str(MARKER);
            rest = &rest[value_at..];
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The text ending at `before` is inside an opening `td` or `th` tag.
fn cell_tag_open(before: &str) -> bool {
    let Some(start) = before.rfind('<') else {
        return false;
    };
    let inside = &before[start + 1..];
    if inside.contains('>') {
        return false;
    }
    let name = inside
        .split(|c: char| c.is_ascii_whitespace())
        .next()
        .unwrap_or("");
    name.eq_ignore_ascii_case("td") || name.eq_ignore_ascii_case("th")
}

/// Symbols share the text baseline, rather than the center of a CSS line box.
/// The fixed, generated symbol markup is handled after sanitization; arbitrary
/// document HTML is never granted trusted style attributes by this pass.
fn align_note_symbols(body: &str, prefs: &pecan_config::PreferencesData) -> Result<String> {
    use super::typography::{Fonts, Role, Style};
    static ICON: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"<img class="note-icon"[^>]*>"#).expect("generated icon pattern")
    });
    static TAG: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"<[^>]*>").expect("generated inline tags"));
    let families = super::typography::families(&prefs.english_font, &prefs.chinese_font);
    let mut fonts = Fonts::new(
        families.english_family(),
        families.chinese_family(),
        &prefs.code_font,
    );
    let mut out = String::with_capacity(body.len());
    let mut end = 0;
    for found in ICON.find_iter(body) {
        let after = &body[found.end()..];
        // A generated title already lives inside a paragraph. An untitled
        // symbol precedes its first paragraph and moves into its hanging gutter.
        let paragraph = after.trim_start().starts_with("<p>");
        let content_start = if paragraph {
            after.find("<p>").map_or(0, |at| at + 3)
        } else {
            0
        };
        let content = &after[content_start..];
        let limit = content
            .find("</p>")
            .or_else(|| content.find("</li>"))
            .unwrap_or(0);
        let lead = &content[..limit];
        let mut style = Style::new(Role::Body, 1., [0x24; 3]);
        let mut ink: Option<super::typography::Ink> = None;
        let mut cursor = 0;
        let (mut bold, mut italic) = (0u32, 0u32);
        for tag in TAG.find_iter(lead) {
            let text = super::word::decode_entities(&lead[cursor..tag.start()]);
            if let Some(measured) = fonts.text_ink(&text, &style) {
                ink = Some(ink.map_or(measured, |old| old.union(measured)));
            }
            match tag.as_str() {
                "<strong>" | "<b>" => bold += 1,
                "</strong>" | "</b>" => bold = bold.saturating_sub(1),
                "<em>" | "<i>" => italic += 1,
                "</em>" | "</i>" => italic = italic.saturating_sub(1),
                "<code>" => {
                    style.role = Role::Code;
                    style.size = 0.88;
                }
                "</code>" => {
                    style.role = Role::Body;
                    style.size = 1.;
                }
                "<br>" | "<br />" => {
                    cursor = lead.len();
                    break;
                }
                _ => {}
            }
            style.bold = bold > 0;
            style.italic = italic > 0;
            cursor = tag.end();
        }
        if let Some(measured) =
            fonts.text_ink(&super::word::decode_entities(&lead[cursor..]), &style)
        {
            ink = Some(ink.map_or(measured, |old| old.union(measured)));
        }
        let drop = ink.map_or(0.5, |ink| ink.object_drop(1.));
        // Both the symbol and its baseline follow the text size, including print.
        let icon = found.as_str().replacen(
            "class=\"note-icon\"",
            &format!("class=\"note-icon\" style=\"vertical-align:-{drop:.5}em\""),
            1,
        );
        out.push_str(&body[end..found.start()]);
        if paragraph {
            out.push_str("<p class=\"note-lead\">");
            out.push_str(&icon);
            end = found.end() + content_start;
        } else {
            out.push_str(&icon);
            end = found.end();
        }
        ensure!(out.len() <= MAX_OUTPUT, "HTML 超过 128 MiB 导出预算");
    }
    out.push_str(&body[end..]);
    Ok(out)
}

/// Exported documents have no base URL; only local anchors remain portable.
fn fragment_url(url: &str) -> Option<Cow<'_, str>> {
    url.starts_with('#').then_some(Cow::Borrowed(url))
}

fn css_font(font: &str) -> String {
    let escaped = font
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '\'' | '"' | '<' | '>' | '\n' | '\r') {
                ' '
            } else {
                c
            }
        })
        .collect::<String>();
    format!("'{escaped}'")
}

/// Copy image assets to a fresh companion directory without modifying the source file.
///
/// With `keep_unavailable`, remote and `data:` images keep their links without being
/// downloaded, and a local image that cannot be copied keeps its original link instead of
/// failing the export. Returns how many local image links were kept that way.
pub(super) async fn markdown(
    snapshot: &Snapshot,
    path: &Path,
    client: Arc<dyn HttpClient>,
    keep_unavailable: bool,
) -> Result<usize> {
    let source = snapshot.document.source();
    let parent = path.parent().context("Markdown 导出路径没有父目录")?;
    let mut assets = tempfile::Builder::new();
    assets.prefix("pecan-assets-");
    #[cfg(unix)]
    assets.permissions(super::shared_permissions(true));
    let assets = assets.tempdir_in(parent)?;
    let mut images = Images::new(&snapshot.directory, client);
    if keep_unavailable {
        images.keep_unavailable();
    }
    let mut edits = Vec::new();
    let mut parser = Parser::new_ext(source, options()).into_offset_iter();
    // The lines of one HTML block, rewritten together so a tag may span lines.
    let mut block: Vec<(std::ops::Range<usize>, pulldown_cmark::CowStr<'_>)> = Vec::new();
    while let Some((event, range)) = parser.next() {
        if let Event::Html(raw) = event {
            block.push((range, raw));
            continue;
        }
        rewrite_markdown_html(source, &mut block, &mut images, assets.path(), &mut edits).await?;
        match event {
            Event::Start(Tag::Image {
                dest_url, title, ..
            }) => {
                let destination = images.copy(&dest_url, assets.path()).await?;
                // The alt text is copied as written, so its escapes (such as `\|` in a
                // table cell), emphasis and entities keep their meaning.
                let mut alt: Option<std::ops::Range<usize>> = None;
                for (event, inner) in parser.by_ref() {
                    if matches!(event, Event::End(TagEnd::Image)) {
                        break;
                    }
                    alt = Some(alt.map_or(inner.clone(), |alt| {
                        alt.start.min(inner.start)..alt.end.max(inner.end)
                    }));
                }
                if destination == *dest_url {
                    // A kept link stays exactly as written.
                    continue;
                }
                let alt = alt.map_or("", |alt| &source[alt]);
                let title = if title.is_empty() {
                    String::new()
                } else {
                    format!(" \"{}\"", title.replace('\\', "\\\\").replace('"', "\\\""))
                };
                edits.push((range, format!("![{alt}](<{destination}>{title})")));
            }
            Event::InlineHtml(raw) => {
                let replaced = rewrite_html_images(&raw, &mut images, Some(assets.path())).await?;
                if raw.as_ref() != replaced {
                    edits.push((range, replaced));
                }
            }
            _ => {}
        }
    }
    rewrite_markdown_html(source, &mut block, &mut images, assets.path(), &mut edits).await?;
    let mut output = String::with_capacity(source.len());
    let mut end = 0;
    for (range, replacement) in edits {
        ensure!(range.start >= end, "图片源范围重叠，无法保留原始 Markdown");
        output.push_str(&source[end..range.start]);
        output.push_str(&replacement);
        end = range.end;
    }
    output.push_str(&source[end..]);
    ensure!(output.len() <= MAX_OUTPUT, "Markdown 超过 128 MiB 导出预算");
    super::atomic_write(path, output.as_bytes())?;
    if std::fs::read_dir(assets.path())?.next().is_some() {
        let _ = assets.keep();
    }
    Ok(images.kept())
}

/// Rewrite the images of one buffered HTML block and record the edit.
async fn rewrite_markdown_html(
    source: &str,
    block: &mut Vec<(std::ops::Range<usize>, pulldown_cmark::CowStr<'_>)>,
    images: &mut Images,
    assets: &Path,
    edits: &mut Vec<(std::ops::Range<usize>, String)>,
) -> Result<()> {
    let (Some((first, _)), Some((last, _))) = (block.first(), block.last()) else {
        return Ok(());
    };
    let range = first.start..last.end;
    let lines: Vec<_> = std::mem::take(block);
    // Inside a quote or list the source interleaves container markers with the lines;
    // only a block that is its own source can be replaced as one range.
    let contiguous = source.get(range.clone()).is_some_and(|text| {
        text.len() == lines.iter().map(|(_, raw)| raw.len()).sum::<usize>()
            && lines
                .iter()
                .try_fold(text, |rest, (_, raw)| rest.strip_prefix(raw.as_ref()))
                .is_some_and(str::is_empty)
    });
    if contiguous {
        let raw = &source[range.clone()];
        let replaced = rewrite_html_images(raw, images, Some(assets)).await?;
        if raw != replaced {
            edits.push((range, replaced));
        }
        return Ok(());
    }
    for (range, raw) in lines {
        let replaced = rewrite_html_images(&raw, images, Some(assets)).await?;
        if raw.as_ref() != replaced {
            edits.push((range, replaced));
        }
    }
    Ok(())
}
async fn rewrite_html_images(
    raw: &str,
    images: &mut Images,
    assets: Option<&Path>,
) -> Result<String> {
    // Matching only tag boundaries; the existing HTML tokenizer decodes attributes
    // and entities. Code-fence text never reaches this function. Images inside
    // comments and `script`/`style` bodies are not displayed, so they stay untouched.
    static TAGS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?is)<!--.*?(?:-->|\z)|<script\b.*?(?:</script\s*>|\z)|<style\b.*?(?:</style\s*>|\z)|<img\b(?:[^>"']|"[^"]*"|'[^']*')*>"#,
        )
        .expect("valid pattern")
    });
    let mut output = String::new();
    let mut end = 0;
    for tag in TAGS.find_iter(raw) {
        output.push_str(&raw[end..tag.start()]);
        let image = tag
            .as_str()
            .get(..4)
            .is_some_and(|start| start.eq_ignore_ascii_case("<img"))
            .then(|| pecan_document::html_image(tag.as_str()))
            .flatten();
        if let Some(image) = image {
            let uri = match assets {
                Some(directory) => images.copy(&image.uri, directory).await?,
                None => images.embed(&image.uri).await?,
            };
            if assets.is_some() && uri == image.uri {
                // A kept Markdown link stays exactly as written, attributes included.
                output.push_str(tag.as_str());
                end = tag.end();
                continue;
            }
            // Markdown keeps the tag as written and changes only the `src` value.
            // HTML rebuilds it: the sanitizer would otherwise see new attributes.
            if assets.is_some()
                && let Some((value, quoted)) = src_value(tag.as_str())
            {
                let original = tag.as_str();
                output.push_str(&original[..value.start]);
                if quoted {
                    output.push_str(&escape(&uri));
                } else {
                    write!(output, "\"{}\"", escape(&uri))?;
                }
                output.push_str(&original[value.end..]);
                end = tag.end();
                ensure!(output.len() <= MAX_OUTPUT, "HTML 超过 128 MiB 导出预算");
                continue;
            }
            write!(
                output,
                "<img src=\"{}\" alt=\"{}\"",
                escape(&uri),
                escape(&image.alt)
            )?;
            if let Some(width) = image.width {
                write!(output, " width=\"{width}\"")?;
            }
            if let Some(height) = image.height {
                write!(output, " height=\"{height}\"")?;
            }
            output.push('>');
        } else {
            output.push_str(tag.as_str());
        }
        end = tag.end();
        ensure!(output.len() <= MAX_OUTPUT, "HTML 超过 128 MiB 导出预算");
    }
    output.push_str(&raw[end..]);
    ensure!(output.len() <= MAX_OUTPUT, "HTML 超过 128 MiB 导出预算");
    Ok(output)
}

/// Byte range of the first `src` value in one `<img …>` tag, and whether it is
/// quoted, following the HTML tokenizer's attribute states. The first of duplicate
/// attributes wins, as in the tokenizer that read the image.
fn src_value(tag: &str) -> Option<(std::ops::Range<usize>, bool)> {
    let bytes = tag.as_bytes();
    let space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0c');
    let skip = |mut at: usize, also: &dyn Fn(u8) -> bool| {
        while at < bytes.len() && (space(bytes[at]) || also(bytes[at])) {
            at += 1;
        }
        at
    };
    let mut at = 4;
    loop {
        at = skip(at, &|byte| byte == b'/');
        if at >= bytes.len() || bytes[at] == b'>' {
            return None;
        }
        let name = at;
        // A leading `=` belongs to the name.
        at += 1;
        while at < bytes.len() && !space(bytes[at]) && !matches!(bytes[at], b'/' | b'>' | b'=') {
            at += 1;
        }
        let is_src = tag[name..at].eq_ignore_ascii_case("src");
        let after_name = skip(at, &|_| false);
        if bytes.get(after_name) != Some(&b'=') {
            if is_src {
                return None;
            }
            continue;
        }
        at = skip(after_name + 1, &|_| false);
        let (value, quoted) = match bytes.get(at) {
            Some(&quote @ (b'"' | b'\'')) => {
                let close = tag[at + 1..].find(char::from(quote))? + at + 1;
                ((at + 1)..close, true)
            }
            _ => {
                let mut stop = at;
                while stop < bytes.len() && !space(bytes[stop]) && bytes[stop] != b'>' {
                    stop += 1;
                }
                (at..stop, false)
            }
        };
        if is_src {
            return Some((value, quoted));
        }
        at = value.end + usize::from(quoted);
    }
}

/// LaTeX source with the delimiters it was written with, for formulas that cannot render.
pub(crate) fn math_source(source: &str, display: bool) -> String {
    let delimiter = if display { "$$" } else { "$" };
    format!("{delimiter}{source}{delimiter}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use pecan_config::PreferencesData;
    use pecan_document::Document;
    use pecan_math::RenderQueue as MathQueue;
    use pecan_mermaid::RenderQueue;

    fn snapshot(source: &str, directory: &Path) -> Snapshot {
        Snapshot {
            document: Arc::new(Document::parse(source.to_owned()).unwrap()),
            directory: directory.into(),
            title: "验证文档.md".into(),
            preferences: Arc::new(PreferencesData::default()),
            diagrams: RenderQueue::new(),
            math: MathQueue::new(),
            codes: pecan_format::CodeSnapshot::default(),
            resources: None,
        }
    }

    #[test]
    fn code_emphasis_keeps_whitespace_and_unsupported_syntax_literal() {
        for source in [
            "snake_case",
            r"snake\_case",
            "snake_case &amp;",
            "# comment",
            "[link](url)",
            "<b>html</b>",
            "`literal` *strong*",
            "# _comment_",
            "[link](url) *strong*",
            "<b>html</b> *strong*",
            "    ",
        ] {
            let events = code_events(source);
            let text: String = events
                .iter()
                .filter_map(|event| match event {
                    Event::Text(text) => Some(text.as_ref()),
                    _ => None,
                })
                .collect();
            assert_eq!(text, source, "literal code {source:?}");
        }
        let events = code_events("  **version**  ");
        let text: String = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(text) => Some(text.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            text, "  version  ",
            "source whitespace must survive emphasis parsing"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Event::Start(Tag::Strong)))
        );
    }

    #[test]
    fn html_formats_all_code_containers_but_markdown_preserves_source() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let pattern = regex::Regex::new(r"(?s)<pre><code>(.*?)</code></pre>").unwrap();
            for width in [2, 4, 8] {
                let mut snapshot = snapshot(super::super::FORMAT_FIXTURE, directory.path());
                Arc::make_mut(&mut snapshot.preferences).code_tab_size = width.to_string();
                let output = html(&snapshot, crate::network::client()).await.unwrap();

                let actual: Vec<_> = pattern
                    .captures_iter(&output)
                    .map(|c| {
                        let fragment = format!("<code>{}</code>", &c[1]);
                        let doc = roxmltree::Document::parse(&fragment).unwrap();
                        doc.descendants()
                            .filter(|node| node.is_text())
                            .filter_map(|node| node.text())
                            .collect::<String>()
                    })
                    .collect();
                assert_eq!(actual, super::super::expected_code(width));
                let path = directory.path().join("source.md");
                markdown(&snapshot, &path, crate::network::client(), false)
                    .await
                    .unwrap();
                assert_eq!(
                    std::fs::read_to_string(path).unwrap(),
                    super::super::FORMAT_FIXTURE
                );
                assert_eq!(snapshot.document.source(), super::super::FORMAT_FIXTURE);
            }
        });
    }

    #[test]
    fn a_byte_order_mark_does_not_demote_the_first_heading() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let output = html(
                &snapshot("\u{feff}# 标题\n\n正文\n", directory.path()),
                crate::network::client(),
            )
            .await
            .unwrap();
            assert!(output.contains("<h1>标题</h1>"), "{output}");
            assert!(!output.contains('\u{feff}'));
        });
    }
    #[test]
    fn document_html_cannot_forge_trusted_fragments_or_data_links() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let source = "`first`\n\n<span data-pecan-export=\"0\"></span><span data-pecan-export=\"0000000000000000-0\"></span>\n\n[open](data:text/html;base64,PHNjcmlwdD4=) <a href=\" DATA:text/html,x\">raw</a>\n\n![dot](data:image/gif;base64,R0lGODlhAQABAAAAACw=)\n";
            let output = html(
                &snapshot(source, directory.path()),
                crate::network::client(),
            )
            .await
            .unwrap();
            assert_eq!(
                output.matches("<code>first</code>").count(),
                1,
                "a document span does not repeat a trusted fragment: {output}"
            );
            assert!(!output.contains("href=\"data:"), "{output}");
            assert!(!output.contains("DATA:text"), "{output}");
            assert!(
                output.contains("src=\"data:image/gif;base64,"),
                "images keep data URLs"
            );
        });
    }
    #[test]
    fn raw_html_spanning_lines_embeds_and_copies_only_displayed_images() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            image::DynamicImage::new_rgb8(2, 2)
                .save(directory.path().join("pixel.png"))
                .unwrap();
            let snapshot = snapshot(super::super::RAW_HTML_FIXTURE, directory.path());
            let output = html(&snapshot, crate::network::client()).await.unwrap();
            assert_eq!(
                output.matches("src=\"data:image/png;base64,").count(),
                1,
                "the multi-line image is embedded"
            );
            assert!(!output.contains("pixel.png") && !output.contains("secret"));

            let target = tempfile::tempdir().unwrap();
            let path = target.path().join("copy.md");
            markdown(&snapshot, &path, crate::network::client(), false)
                .await
                .unwrap();
            let exported = std::fs::read_to_string(&path).unwrap();
            assert!(
                exported.contains("<img src=\"missing.png\">"),
                "a commented image is left as written: {exported}"
            );
            assert!(exported.contains("secret note"));
            let copied: Vec<_> = std::fs::read_dir(target.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_dir())
                .flat_map(|entry| std::fs::read_dir(entry.path()).unwrap())
                .collect();
            assert_eq!(copied.len(), 1, "only the displayed image is copied");
            assert!(!exported.contains("\"pixel.png\""), "{exported}");
            assert!(exported.contains("pecan-assets-"), "{exported}");
        });
    }
    #[test]
    fn deeply_nested_notes_fail_with_a_budget_error() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let source = format!(
                "{}Body\n\n{}",
                "<div class=\"pecan-highlight\"></div>\n\n".repeat(MAX_NOTE_DEPTH + 1),
                "<div class=\"pecan-highlight-end\"></div>\n\n".repeat(MAX_NOTE_DEPTH + 1),
            );
            let snapshot = snapshot(&source, directory.path());
            for result in [
                super::super::pdf::pdf(&snapshot, crate::network::client()).await,
                super::super::word::docx(&snapshot, crate::network::client()).await,
            ] {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("提示块嵌套超过 32 层")
                );
            }
        });
    }
    #[test]
    fn typed_and_generic_notes_embed_flat_icons_without_replacing_user_emoji() {
        futures_lite::future::block_on(async {
            assert!(matches!(
                highlight_edge("<div class=\"pecan-highlight pecan-note\"></div>"),
                Some(NoteMarker::Open {
                    kind: Some(AlertKind::Note),
                    titled: true,
                })
            ));
            for (source, titled) in [
                ("::: 标题\n正文\n:::", true),
                ("::: **加粗** *italic* ~~旧版~~\n正文\n:::", true),
                ("::: \n正文\n:::", false),
            ] {
                let expanded = export_markdown(source);
                assert!(matches!(
                    highlight_edge(expanded.lines().next().unwrap()),
                    Some(NoteMarker::Open { kind: None, titled: actual }) if actual == titled
                ));
            }
            assert!(highlight_edge("<div class=\"pecan-highlighted\"></div>").is_none());
            let directory = tempfile::tempdir().unwrap();
            let source = format!("{NOTE_FIXTURE}\n:::\n```rust\nlet only_code = true;\n```\n:::\n");
            let html = html(
                &snapshot(&source, directory.path()),
                crate::network::client(),
            )
            .await
            .unwrap();
            assert_eq!(html.matches("class=\"note-icon\"").count(), 4);
            assert!(
                !html.contains("<div class=\"pecan-highlight\"></div>"),
                "a note after embedded code must wrap its icon and content"
            );
            assert!(
                html.contains("<div class=\"pecan-highlight\">\n<img class=\"note-icon\""),
                "generic marks sit in the gutter, outside any optional paragraph"
            );
            assert!(
                html.contains(
                    "<div class=\"pecan-highlight pecan-note\">\n<p><span class=\"note-heading\"><img class=\"note-icon\""
                ),
                "typed title marks stay inline"
            );
            assert!(html.contains("only_code"));
            for expected in [
                "💡 自定义",
                "保留 ℹ️ 正文。",
                "💡 提示正文",
                "⚠️ 💡 ℹ️ ❗ 🚫 ❌",
                "<code>ℹ️</code>",
            ] {
                assert!(
                    html.contains(expected),
                    "HTML lacks original content {expected}"
                );
            }
            assert!(
                !html.contains("ℹ️ <strong>"),
                "generated alert prefix became an SVG"
            );
            assert!(
                !html.contains("content: \"💡\""),
                "CSS does not draw emoji marks"
            );
            assert!(!html.contains("data-pecan-export"));
        });
    }
    #[test]
    fn html_tries_explicit_font_families_before_generic_fallbacks() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            for (english, chinese, code) in [
                (".SystemMonospace", ".SystemUIFont", ".SystemMonospace"),
                ("Latin Custom", "CJK Custom", "Code Custom"),
                ("Font'</style><script>", "CJK\\\nFont", "Code\"Font"),
            ] {
                let mut snapshot = snapshot("正文 `code`", directory.path());
                let prefs = Arc::make_mut(&mut snapshot.preferences);
                prefs.english_font = english.into();
                prefs.chinese_font = chinese.into();
                prefs.code_font = code.into();
                let body = super::super::typography::families(english, chinese);
                let code = super::super::typography::families(code, chinese);
                let output = html(&snapshot, crate::network::client()).await.unwrap();
                assert!(output.contains(&format!(
                    "body{{font-family:{},{},system-ui;",
                    css_font(body.english_family()),
                    css_font(body.chinese_family()),
                )));
                assert!(output.contains(&format!(
                    "pre,code{{font-family:{},{},ui-monospace,monospace}}",
                    css_font(code.english_family()),
                    css_font(body.chinese_family()),
                )));
                assert_eq!(output.matches("</style>").count(), 1);
                assert!(!output.contains("<script>"));
                assert!(!output.contains(".SystemUIFont"));
                assert!(!output.contains(".SystemMonospace"));
            }
        });
    }
    #[test]
    fn html_table_columns_keep_their_alignment() {
        futures_lite::future::block_on(async {
            let input = "\
| 左 | 中 | 右 |
| :--- | :---: | ---: |
| 甲 | 乙 | 丙 |
| - 一项 | 说明 | 12 |

<td style=\"text-align: center; color: red\">注入</td>
<div style=\"text-align: center\">旁路</div>
";
            let directory = tempfile::tempdir().unwrap();
            let html = html(&snapshot(input, directory.path()), crate::network::client())
                .await
                .unwrap()
                .replace('\n', "");
            for (tag, align, text) in [
                ("th", "left", "左"),
                ("th", "center", "中"),
                ("th", "right", "右"),
                ("td", "left", "甲"),
                ("td", "center", "乙"),
                ("td", "right", "丙"),
                ("td", "right", "12"),
            ] {
                let cell = format!("<{tag} align=\"{align}\">{text}</{tag}>");
                assert!(html.contains(&cell), "missing {cell}");
            }
            assert!(
                html.contains("<td align=\"left\"><ul><li>一项</li></ul></td>"),
                "a list keeps the column: {html}"
            );
            assert!(
                !html.contains("style=\"text-align"),
                "alignment is an attribute, and other styles stay stripped"
            );
            assert!(!html.contains("color: red"));
            assert!(html.contains("注入") && html.contains("旁路"));
            assert!(!html.contains("<div align="));
        });
    }

    #[test]
    fn html_table_cells_render_lists_and_tasks_like_the_document_body() {
        futures_lite::future::block_on(async {
            let input = "| 场景 | 内容 |\n| --- | --- |\n| 任务 | - [x] **已完成**<br>- [ ] 待办 |\n| 有序 | 3. 第三项<br>4. 第四项 |\n| 单项 | - 单个项目 |\n| 混合 | 说明<br><br>- 第一项<br>- 第二项<br><br>结尾 |\n| 星号 | * **第一项**<br>* `第二项` |\n| 嵌套 | <ul><li>父项<ul><li>子项</li></ul></li></ul> |\n| 原样 | `* literal<br>`与`<br>` |\n| 换行 | 第一行<br>第二行 |\n";
            let directory = tempfile::tempdir().unwrap();
            let html = html(&snapshot(input, directory.path()), crate::network::client())
                .await
                .unwrap()
                .replace('\n', "");
            let cell = |row: &str| {
                let label = format!("<td>{row}</td><td>");
                let start = html
                    .find(&label)
                    .unwrap_or_else(|| panic!("row {row} exists"))
                    + label.len();
                &html[start..start + html[start..].find("</td>").expect("cell end")]
            };
            let tasks = cell("任务");
            let boxes: Vec<&str> = tasks
                .match_indices("<input")
                .map(|(at, _)| &tasks[at..at + tasks[at..].find('>').expect("tag end")])
                .collect();
            assert_eq!(boxes.len(), 2, "both task markers are check boxes: {tasks}");
            assert!(
                boxes
                    .iter()
                    .all(|input| input.contains("type=\"checkbox\""))
            );
            assert!(boxes[0].contains("checked") && !boxes[1].contains("checked"));
            assert!(
                html.contains("li input[type=\"checkbox\"] { vertical-align: middle;"),
                "the checkbox shares the list marker's line"
            );
            assert!(tasks.contains("<strong>已完成</strong></li>") && tasks.contains("待办</li>"));
            assert!(!html.contains("[x]") && !html.contains("[ ]"));
            assert_eq!(
                cell("有序"),
                "<ol start=\"3\"><li>第三项</li><li>第四项</li></ol>"
            );
            assert_eq!(cell("单项"), "<ul><li>单个项目</li></ul>");
            assert_eq!(
                cell("混合"),
                "<p>说明</p><ul><li>第一项</li><li>第二项</li></ul><p>结尾</p>"
            );
            assert_eq!(
                cell("星号"),
                "<ul><li><strong>第一项</strong></li><li><code>第二项</code></li></ul>"
            );
            assert_eq!(
                cell("嵌套"),
                "<ul><li><p>父项</p><ul><li>子项</li></ul></li></ul>"
            );
            assert_eq!(
                cell("原样"),
                "<code>* literal&lt;br&gt;</code>与<code>&lt;br&gt;</code>"
            );
            assert_eq!(cell("换行"), "<p>第一行<br>第二行</p>");
        });
    }
    #[test]
    fn html_preserves_semantics_and_blocks_active_content() {
        futures_lite::future::block_on(async {
            let input = "# 标题 `code`\n\n正文 $x^2$ 与 $\\ce{H2O}$\n\n> 引用\n\n- [x] 已完成\n\n| 列 | 值 |\n|---|---|\n| **粗体** | `code`<br>下一行 |\n\n```rust\nfn main() { println!(\"你好\"); }\n```\n\n<script>alert(1)</script><p onclick=\"evil()\">安全正文</p>\n\n[恶意链接](javascript:alert(1))\n\n```mermaid\nflowchart LR\n  A[开始] --> B[结束]\n```";
            let directory = tempfile::tempdir().unwrap();
            let html = html(&snapshot(input, directory.path()), crate::network::client())
                .await
                .unwrap();
            assert!(
                html.contains("data:image/svg+xml;base64,"),
                "equations and diagrams are embedded vectors"
            );
            assert!(html.contains("code-language"));
            assert!(html.contains("<div class=\"code-language\"><img class=\"language-logo\""));
            assert!(
                html.contains("<span style="),
                "syntax highlight spans retained"
            );
            assert!(html.contains("<strong>粗体</strong>"));
            assert!(html.contains("<br>"));
            assert!(!html.contains("<script"));
            assert!(!html.contains("onclick"));
            assert!(!html.contains("href=\"javascript:"));
            assert!(
                !html.contains("data-pecan-export"),
                "all placeholders are expanded"
            );
        });
    }

    #[test]
    fn html_keeps_fragment_links_and_footnotes_but_denies_relative_resources() {
        futures_lite::future::block_on(async {
            let input = "# 标题 {#section}\n\n[跳转](#section) 与注释[^note]\n\n[^note]: 脚注正文 [返回标题](#section)\n\n[文件](other.md) [根路径](/relative) [协议相对](//example.com/file) [恶意](javascript:alert(1)) [外链](https://example.com)\n\n<a id=\"backlink\" href=\"#section\">返回</a>";
            let directory = tempfile::tempdir().unwrap();
            let html = html(&snapshot(input, directory.path()), crate::network::client())
                .await
                .unwrap();
            for expected in [
                "id=\"section\"",
                "href=\"#section\"",
                "id=\"note\"",
                "href=\"#note\"",
                "id=\"backlink\"",
                "href=\"https://example.com\"",
            ] {
                assert!(html.contains(expected), "HTML lacks {expected}");
            }
            for denied in ["other.md", "/relative", "//example.com/file", "javascript:"] {
                assert!(
                    !html.contains(&format!("href=\"{denied}")),
                    "HTML retains forbidden destination {denied}"
                );
            }
        });
    }
    #[test]
    fn markdown_copies_reference_and_html_images_without_touching_code() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let image = directory.path().join("图 片.png");
            let bytes = base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAusB9Y9ZcXcAAAAASUVORK5CYII=").unwrap();
            std::fs::write(&image, &bytes).unwrap();
            let input = "# Images\n\n![inline](<图 片.png> \"title\")\n\n![reference][img]\n\n[img]: <图 片.png>\n\n<img src=\"图%20片.png\" width=\"100\" alt=\"HTML 图\">\n\n```md\n![not an image](missing.png)\n```\n";
            let path = directory.path().join("saved.md");
            markdown(
                &snapshot(input, directory.path()),
                &path,
                crate::network::client(),
                false,
            )
            .await
            .unwrap();
            let output = std::fs::read_to_string(&path).unwrap();
            assert!(output.contains("```md\n![not an image](missing.png)\n```"));
            assert!(output.contains("![inline](<pecan-assets-"));
            assert!(output.contains("![reference](<pecan-assets-"));
            let parsed = Parser::new_ext(&output, options());
            let image_paths: Vec<_> = parsed
                .filter_map(|event| match event {
                    Event::Start(Tag::Image { dest_url, .. }) => Some(dest_url.to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(image_paths.len(), 2);
            for file in image_paths {
                assert_eq!(std::fs::read(directory.path().join(file)).unwrap(), bytes);
            }
            assert!(output.contains("width=\"100\""));
            let portable = html(
                &snapshot(&output, directory.path()),
                crate::network::client(),
            )
            .await
            .unwrap();
            assert!(portable.contains("data:image/png;base64,"));
        });
    }
    #[test]
    fn markdown_replaces_only_the_image_source_in_html_tags() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            image::DynamicImage::new_rgb8(1, 1)
                .save(directory.path().join("a.png"))
                .unwrap();
            let tags = [
                "<img src=\"a.png\" alt=\"图\" align=\"right\" title=\"标题 &amp; 说明\" class=\"hero\" style=\"border: 1px solid red\" width=\"120\">",
                "<img  class='a b'  SRC='a.png'   title='单引号'  data-x=\"1\"/>",
                "<img title=\"src=a.png\" data-src=\"x\" src = a.png height=40>",
                "<img alt=\"多行\" src=\"a.png\"\n     width=\"60\" style='opacity:.5'>",
            ];
            let input = format!("{}\n\n段落 {} 行内。\n", tags.join("\n\n"), tags[1]);
            let path = directory.path().join("saved.md");
            markdown(
                &snapshot(&input, directory.path()),
                &path,
                crate::network::client(),
                false,
            )
            .await
            .unwrap();
            let output = std::fs::read_to_string(&path).unwrap();
            let assets = std::fs::read_dir(directory.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .find(|name| name.starts_with("pecan-assets-"))
                .unwrap();
            let copied = format!("{assets}/image-1.png");
            let expected: Vec<_> = [
                format!("<img src=\"{copied}\" alt=\"图\" align=\"right\" title=\"标题 &amp; 说明\" class=\"hero\" style=\"border: 1px solid red\" width=\"120\">"),
                format!("<img  class='a b'  SRC='{copied}'   title='单引号'  data-x=\"1\"/>"),
                format!("<img title=\"src=a.png\" data-src=\"x\" src = \"{copied}\" height=40>"),
                format!("<img alt=\"多行\" src=\"{copied}\"\n     width=\"60\" style='opacity:.5'>"),
            ]
            .into_iter()
            .collect();
            assert_eq!(
                output,
                format!("{}\n\n段落 {} 行内。\n", expected.join("\n\n"), expected[1])
            );
            assert_eq!(
                src_value("<img src=\"a\" src='b'>"),
                Some((10..11, true)),
                "the first duplicate wins, as in the tokenizer"
            );
            assert_eq!(src_value("<img alt=\"src\">"), None);
        });
    }

    #[test]
    fn deeply_nested_raw_html_exports_quickly_and_keeps_its_text() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let depth = 200_000;
            let source = format!("{}{}\n", "<div>字".repeat(depth), "</div>".repeat(depth));
            let started = std::time::Instant::now();
            let output = html(
                &snapshot(&source, directory.path()),
                crate::network::client(),
            )
            .await
            .unwrap();
            assert!(
                started.elapsed() < std::time::Duration::from_secs(5),
                "nesting is bounded before sanitizing: {:?}",
                started.elapsed()
            );
            assert_eq!(output.matches('字').count(), depth);
            assert_eq!(output.matches("<div>").count(), MAX_HTML_DEPTH);
            assert_eq!(output.matches("</div>").count(), MAX_HTML_DEPTH);
        });
    }

    #[test]
    fn html_within_the_nesting_limit_is_untouched() {
        let within = format!(
            "{}<p>a<p>b<li>c<br><img src=x><svg><g/></svg><!-- <div> --><script><div></script>{}",
            "<div class=\"x\" title='>'>".repeat(MAX_HTML_DEPTH - 1),
            "</div>".repeat(MAX_HTML_DEPTH - 1)
        );
        assert!(matches!(bounded_nesting(&within), Cow::Borrowed(_)));
        // Siblings never add depth.
        let siblings = "<span>a</span>".repeat(10_000);
        assert!(matches!(bounded_nesting(&siblings), Cow::Borrowed(_)));
        let deep = format!(
            "{}x{}",
            "<b>".repeat(MAX_HTML_DEPTH + 2),
            "</b>".repeat(MAX_HTML_DEPTH + 2)
        );
        assert_eq!(
            bounded_nesting(&deep),
            format!(
                "{}x{}",
                "<b>".repeat(MAX_HTML_DEPTH),
                "</b>".repeat(MAX_HTML_DEPTH)
            )
        );
    }

    #[test]
    fn markdown_keeps_image_alt_text_as_written_inside_tables() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            image::DynamicImage::new_rgb8(1, 1)
                .save(directory.path().join("p.png"))
                .unwrap();
            let input = "| 图 | 说明 |\n| --- | --- |\n| ![a\\|b *c* \\[d\\]](p.png) | 二 |\n";
            let path = directory.path().join("saved.md");
            markdown(
                &snapshot(input, directory.path()),
                &path,
                crate::network::client(),
                false,
            )
            .await
            .unwrap();
            let output = std::fs::read_to_string(&path).unwrap();
            assert!(
                output.contains("| ![a\\|b *c* \\[d\\]](<pecan-assets-"),
                "{output}"
            );
            let cells = Parser::new_ext(&output, options())
                .filter(|event| matches!(event, Event::Start(Tag::TableCell)))
                .count();
            assert_eq!(cells, 4, "the row keeps two cells: {output}");
        });
    }
    #[test]
    fn failed_resource_export_preserves_destination_and_removes_temporary_assets() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("existing.md");
            std::fs::write(&path, "old").unwrap();
            let result = markdown(
                &snapshot("![missing](missing.png)", directory.path()),
                &path,
                crate::network::client(),
                false,
            )
            .await;
            assert!(result.is_err());
            assert_eq!(std::fs::read_to_string(path).unwrap(), "old");
            assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
        });
    }
    #[test]
    fn kept_links_survive_missing_and_remote_images() {
        futures_lite::future::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            image::DynamicImage::new_rgb8(1, 1)
                .save(directory.path().join("present.png"))
                .unwrap();
            let kept = "![missing](missing.png)\n\n![remote](https://example.invalid/remote.png \"t\")\n\n<p align=\"center\"><img class=\"wide\" src=\"gone.png\"></p>\n";
            let source = format!("{kept}\n![present](present.png)\n");
            let target = tempfile::tempdir().unwrap();
            let path = target.path().join("copy.md");
            // The address cannot resolve, so a download attempt would fail the export.
            let count = markdown(
                &snapshot(&source, directory.path()),
                &path,
                crate::network::client(),
                true,
            )
            .await
            .unwrap();
            assert_eq!(count, 2);
            let output = std::fs::read_to_string(&path).unwrap();
            assert!(output.starts_with(kept), "{output}");
            assert!(output.contains("![present](<pecan-assets-"), "{output}");
        });
    }
    #[test]
    fn invalid_formulas_and_diagrams_export_as_their_source() {
        let source = "公式 $\\foo$ 与 $x^2$\n\n$$\\unknowncommand$$\n\n```mermaid\nnot a diagram at all\n```\n";
        let directory = tempfile::tempdir().unwrap();
        let html = futures_lite::future::block_on(html(
            &snapshot(source, directory.path()),
            crate::network::client(),
        ))
        .unwrap();
        assert!(html.contains("<code>$\\foo$</code>"), "{html}");
        assert!(html.contains("<code>$$\\unknowncommand$$</code>"), "{html}");
        assert!(html.contains("not a diagram at all"), "{html}");
        assert!(
            html.contains("class=\"formula\""),
            "valid formulas still render"
        );
        for format in [
            super::super::DocumentFormat::Word,
            super::super::DocumentFormat::Pdf,
        ] {
            let path = directory.path().join(format!("out.{}", format.extension()));
            futures_lite::future::block_on(super::super::write_document(
                snapshot(source, directory.path()),
                format,
                &path,
                crate::network::client(),
            ))
            .unwrap_or_else(|error| panic!("{format:?}: {error:#}"));
            assert!(path.metadata().unwrap().len() > 0);
        }
    }

    #[test]
    #[ignore = "Exports an external local regression document through the Rust exporters"]
    fn real_document_exports() {
        let input = std::env::var_os("PECAN_EXPORT_VERIFY")
            .map(std::path::PathBuf::from)
            .expect("set PECAN_EXPORT_VERIFY");
        let output = std::env::var_os("PECAN_EXPORT_OUTPUT")
            .map(std::path::PathBuf::from)
            .expect("set PECAN_EXPORT_OUTPUT");
        std::fs::create_dir_all(&output).unwrap();
        let source = std::fs::read_to_string(&input).unwrap();
        let client = crate::network::client();
        let directory = input.parent().unwrap();
        for format in [
            super::super::DocumentFormat::Html,
            super::super::DocumentFormat::Markdown,
            super::super::DocumentFormat::Word,
            super::super::DocumentFormat::Pdf,
        ] {
            if matches!(format, super::super::DocumentFormat::Pdf)
                && std::env::var_os("PECAN_EXPORT_SKIP_PDF").is_some()
            {
                continue;
            }
            let started = std::time::Instant::now();
            let snapshot = snapshot(&source, directory);
            let path = output.join(format!("export.{}", format.extension()));
            futures_lite::future::block_on(super::super::write_document(
                snapshot,
                format,
                &path,
                client.clone(),
            ))
            .unwrap();
            eprintln!(
                "{format:?}: {:?}, {} bytes",
                started.elapsed(),
                path.metadata().unwrap().len()
            );
        }
    }
}
