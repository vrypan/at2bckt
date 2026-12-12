use crate::bsky::{Facet, FacetFeature};

/// Converts a post's plain text plus its richtext facets into Markdown.
///
/// Three things matter here, all of them driven by how bckt renders posts:
///
/// * Facet ranges are **byte** offsets into UTF-8 text, so slicing has to be
///   byte-based and validated — a facet from the network may be out of range
///   or land mid-character.
/// * bckt renders with `hardbreaks = false`, so a single newline would
///   collapse into a space. Newlines become explicit CommonMark hard breaks.
/// * bckt renders with `unsafe = true`, meaning raw HTML in a post would reach
///   the published page verbatim. Since this text comes from a third party, all
///   Markdown and HTML metacharacters are escaped.
pub fn to_markdown(text: &str, facets: &[Facet]) -> String {
    let mut spans: Vec<&Facet> = facets
        .iter()
        .filter(|f| f.index.byte_start < f.index.byte_end)
        .filter(|f| f.index.byte_end <= text.len())
        .filter(|f| text.is_char_boundary(f.index.byte_start))
        .filter(|f| text.is_char_boundary(f.index.byte_end))
        .collect();
    spans.sort_by_key(|f| f.index.byte_start);

    let mut out = String::new();
    let mut cursor = 0usize;

    for facet in spans {
        if facet.index.byte_start < cursor {
            continue; // overlaps something already emitted
        }
        out.push_str(&escape_with_urls(&text[cursor..facet.index.byte_start]));
        let rendered = render_facet(&text[facet.index.byte_start..facet.index.byte_end], facet);
        push_inline(&mut out, &rendered);
        cursor = facet.index.byte_end;
    }

    push_inline(&mut out, &escape_with_urls(&text[cursor..]));
    hard_breaks(&out)
}

/// Appends `rendered`, keeping a preceding "!" from turning a link it opens
/// with into an image.
fn push_inline(out: &mut String, rendered: &str) {
    if rendered.starts_with('[') && out.ends_with('!') {
        out.pop();
        out.push_str("\\!");
    }
    out.push_str(rendered);
}

/// Escapes text that may contain URLs no facet describes. bckt autolinks those
/// verbatim, so a backslash inside one would end up in its target. A URL that
/// needs escaping becomes an explicit link instead.
pub fn escape_with_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut plain_from = 0;
    let mut cursor = 0;

    while let Some((start, end)) = next_bare_url(text, cursor) {
        cursor = end;
        let url = &text[start..end];
        if escape(url) == url {
            continue; // autolinks correctly as it is
        }
        out.push_str(&escape(&text[plain_from..start]));
        let rendered = if url.starts_with("www.") {
            link(url, &format!("http://{url}"))
        } else {
            link(url, url)
        };
        push_inline(&mut out, &rendered);
        plain_from = end;
    }

    out.push_str(&escape(&text[plain_from..]));
    out
}

/// Byte range of the next bare URL at or after `from`, without the punctuation
/// that closes the sentence around it.
fn next_bare_url(text: &str, from: usize) -> Option<(usize, usize)> {
    for (offset, _) in text[from..].char_indices() {
        let start = from + offset;
        let rest = &text[start..];
        let Some(prefix) = ["https://", "http://", "www."]
            .into_iter()
            .find(|prefix| rest.starts_with(prefix))
        else {
            continue;
        };
        if text[..start].ends_with(|c: char| c.is_alphanumeric() || c == '/') {
            continue;
        }

        let len = rest
            .find(|c: char| c.is_whitespace() || c == '<')
            .unwrap_or(rest.len());
        let mut url = &rest[..len];
        while let Some(last) = url.chars().next_back() {
            let closes_sentence = match last {
                ')' => url.matches(')').count() > url.matches('(').count(),
                _ => ".,:;!?\"'*_~]".contains(last),
            };
            if !closes_sentence {
                break;
            }
            url = &url[..url.len() - last.len_utf8()];
        }
        if url.len() > prefix.len() {
            return Some((start, start + url.len()));
        }
    }
    None
}

fn render_facet(slice: &str, facet: &Facet) -> String {
    // Facet ranges are not always tight around the text they describe: bridged
    // posts routinely hand out a link facet whose range swallows the blank line
    // before it. Whitespace at either end is pushed outside the link so it
    // still reads as a paragraph break, and never lands inside the brackets.
    let display = slice.trim();
    if display.is_empty() {
        return escape(slice);
    }
    let lead = &slice[..slice.len() - slice.trim_start().len()];
    let trail = &slice[lead.len() + display.len()..];

    let linked = match facet.primary_feature() {
        Some(FacetFeature::Link { uri }) => link(display, uri),
        Some(FacetFeature::Mention { did }) => {
            link(display, &format!("https://bsky.app/profile/{did}"))
        }
        // Hashtags are lifted into front matter tags; the text stays literal.
        Some(FacetFeature::Tag { .. }) | Some(FacetFeature::Unknown) | None => escape(display),
    };

    format!("{}{}{}", escape(lead), linked, escape(trail))
}

/// Renders a Markdown link, or just the escaped text when the target is not a
/// web URL that is safe to publish.
pub fn link(display: &str, url: &str) -> String {
    match safe_url(url) {
        Some(target) => format!("[{}]({})", link_text(display), target),
        None => link_text(display),
    }
}

/// Escapes link text, flattening any newline left inside it. A hard break or
/// blank line between the brackets breaks the link apart, so a facet spanning
/// several lines is rendered as one line of link text.
fn link_text(display: &str) -> String {
    escape(display).replace('\n', " ")
}

/// Escapes Markdown and HTML metacharacters in third-party text. Carriage
/// returns count as line endings in CommonMark, so they are normalised first.
fn escape(text: &str) -> String {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&escape_line(line));
    }
    out
}

fn escape_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let content = line.trim_start_matches([' ', '\t']);
    let mut start = line.len() - content.len();
    out.push_str(&line[..start]);

    // "1." opening a line is an ordered-list marker. Escaping the delimiter
    // keeps the digits readable and stops the line becoming a list item —
    // which matters beyond looks, because a trailing hard-break backslash at
    // the end of a list item renders as a literal backslash.
    let mut at_line_start = true;
    if let Some(digits) = ordered_marker_digits(content) {
        out.push_str(&content[..digits]);
        out.push('\\');
        start += digits;
        at_line_start = false;
    }

    for (offset, ch) in line[start..].char_indices() {
        let idx = start + offset;
        let special = match ch {
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '&' => true,
            '#' | '>' | '-' | '+' | '=' | '|' if at_line_start => true,
            // bckt enables strikethrough and emoji shortcodes.
            '~' => true,
            ':' => at_line_start || opens_shortcode(&line[idx..]),
            _ => false,
        };
        if special {
            out.push('\\');
        }
        out.push(ch);
        at_line_start = false;
    }

    out
}

/// True when `text`, which starts with a colon, opens a `:shortcode:`.
fn opens_shortcode(text: &str) -> bool {
    text[1..].split_once(':').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
    })
}

/// Length of the digit run opening an ordered-list marker, if the line starts
/// with one. CommonMark allows up to nine digits, then `.` or `)`, then a
/// space, tab, or the end of the line.
fn ordered_marker_digits(line: &str) -> Option<usize> {
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 || digits > 9 {
        return None;
    }

    let mut after = line[digits..].chars();
    if !matches!(after.next(), Some('.') | Some(')')) {
        return None;
    }
    match after.next() {
        None | Some(' ') | Some('\t') => Some(digits),
        _ => None,
    }
}

/// Makes a third-party URL safe to use as a Markdown link target. Only web
/// URLs are accepted, which rules out `javascript:` and the like, and every
/// character that could end the target early is percent-encoded.
pub fn safe_url(url: &str) -> Option<String> {
    let url = url.trim();
    let (scheme, _) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }

    let mut out = String::with_capacity(url.len());
    for ch in url.chars() {
        if ch.is_whitespace() || ch.is_control() || matches!(ch, '<' | '>' | '(' | ')' | '\\') {
            for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                out.push_str(&format!("%{byte:02X}"));
            }
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Turns single newlines into CommonMark hard breaks, leaving blank lines
/// (paragraph separators) alone. Indentation is dropped: HTML would collapse
/// it anyway, and four spaces would open a code block.
fn hard_breaks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::with_capacity(text.len());

    for (idx, line) in lines.iter().enumerate() {
        let line = line.trim_start_matches([' ', '\t']);
        let is_last = idx + 1 == lines.len();
        out.push_str(line);
        if is_last {
            continue;
        }
        let next_blank = lines[idx + 1].trim().is_empty();
        if !line.trim().is_empty() && !next_blank {
            out.push('\\');
        }
        out.push('\n');
    }

    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::bsky::{ByteSlice, Facet, FacetFeature};

    /// Mirrors the options in bckt's `markdown.rs`.
    pub(crate) fn render_like_bckt(markdown: &str) -> String {
        let mut options = comrak::Options::default();
        options.extension.table = true;
        options.extension.autolink = true;
        options.extension.tasklist = true;
        options.extension.strikethrough = true;
        options.extension.footnotes = true;
        options.extension.alerts = true;
        options.extension.shortcodes = true;
        options.render.github_pre_lang = true;
        options.render.r#unsafe = true;
        options.render.figure_with_caption = true;
        options.render.width = 0;
        comrak::markdown_to_html(markdown, &options)
    }

    fn link_facet(start: usize, end: usize, uri: &str) -> Facet {
        Facet {
            index: ByteSlice {
                byte_start: start,
                byte_end: end,
            },
            features: vec![FacetFeature::Link {
                uri: uri.to_string(),
            }],
        }
    }

    #[test]
    fn plain_text_passes_through() {
        assert_eq!(to_markdown("hello world", &[]), "hello world");
    }

    #[test]
    fn link_facet_becomes_markdown_link() {
        let text = "see example.com now";
        let facets = vec![link_facet(4, 15, "https://example.com/full/path")];
        assert_eq!(
            to_markdown(text, &facets),
            "see [example.com](https://example.com/full/path) now"
        );
    }

    #[test]
    fn facet_offsets_are_byte_based() {
        // "héllo " is 7 bytes: h(1) é(2) l l o space
        let text = "héllo example.com";
        let facets = vec![link_facet(7, 18, "https://example.com")];
        assert_eq!(
            to_markdown(text, &facets),
            "héllo [example.com](https://example.com)"
        );
    }

    #[test]
    fn out_of_range_facets_are_ignored() {
        let text = "short";
        let facets = vec![link_facet(2, 999, "https://example.com")];
        assert_eq!(to_markdown(text, &facets), "short");
    }

    #[test]
    fn facets_splitting_a_character_are_ignored() {
        let text = "héllo";
        // byte 2 is inside the 2-byte 'é'
        let facets = vec![link_facet(1, 2, "https://example.com")];
        assert_eq!(to_markdown(text, &facets), "héllo");
    }

    #[test]
    fn overlapping_facets_do_not_duplicate_text() {
        let text = "one two three";
        let facets = vec![
            link_facet(0, 7, "https://a.example"),
            link_facet(4, 13, "https://b.example"),
        ];
        // The second facet overlaps the first and is dropped; its text is
        // still emitted once, as plain text.
        assert_eq!(
            to_markdown(text, &facets),
            "[one two](https://a.example) three"
        );
    }

    #[test]
    fn mention_links_to_profile() {
        let text = "hi @alice.bsky.social";
        let facets = vec![Facet {
            index: ByteSlice {
                byte_start: 3,
                byte_end: 21,
            },
            features: vec![FacetFeature::Mention {
                did: "did:plc:abc".to_string(),
            }],
        }];
        assert_eq!(
            to_markdown(text, &facets),
            r"hi [@alice.bsky.social](https://bsky.app/profile/did:plc:abc)"
        );
    }

    #[test]
    fn markdown_metacharacters_are_escaped() {
        assert_eq!(to_markdown("a *b* _c_ [d]", &[]), r"a \*b\* \_c\_ \[d\]");
    }

    #[test]
    fn html_is_neutralised() {
        let out = to_markdown("<img src=x onerror=alert(1)>", &[]);
        // Every `<` must be backslash-escaped, so no tag survives as markup.
        assert!(out.starts_with(r"\<img"), "{out}");
        assert!(!out.replace(r"\<", "").contains('<'), "{out}");
    }

    #[test]
    fn line_leading_markers_are_escaped() {
        assert_eq!(to_markdown("# not a heading", &[]), r"\# not a heading");
        assert_eq!(to_markdown("- not a list", &[]), r"\- not a list");
    }

    #[test]
    fn numbered_lines_do_not_become_an_ordered_list() {
        // Without this the hard break lands at the end of a list item, where
        // CommonMark renders the backslash literally instead of as a break.
        assert_eq!(
            to_markdown("1. first\n2. second", &[]),
            "1\\. first\\\n2\\. second"
        );
        assert_eq!(to_markdown("42) go", &[]), "42\\) go");
    }

    #[test]
    fn a_number_that_is_not_a_list_marker_is_left_alone() {
        assert_eq!(to_markdown("3.14 is pi", &[]), "3.14 is pi");
        assert_eq!(to_markdown("in 2026. later", &[]), "in 2026. later");
        // More than nine digits cannot open a list.
        assert_eq!(to_markdown("1234567890. x", &[]), "1234567890. x");
    }

    #[test]
    fn dash_inside_a_line_is_left_alone() {
        assert_eq!(to_markdown("well-known", &[]), "well-known");
    }

    #[test]
    fn single_newlines_become_hard_breaks() {
        assert_eq!(to_markdown("one\ntwo", &[]), "one\\\ntwo");
    }

    #[test]
    fn blank_lines_stay_paragraph_breaks() {
        assert_eq!(to_markdown("one\n\ntwo", &[]), "one\n\ntwo");
    }

    #[test]
    fn whitespace_inside_a_facet_range_stays_outside_the_link() {
        // Bridgy's link facets start at the blank line before the link text.
        let text = "done \n\n[Original post]";
        let facets = vec![link_facet(5, text.len(), "https://woof.tech/@a/1")];
        assert_eq!(
            to_markdown(text, &facets),
            "done \n\n[\\[Original post\\]](https://woof.tech/@a/1)"
        );
    }

    #[test]
    fn a_link_spanning_lines_becomes_one_line_of_link_text() {
        let text = "see one\ntwo now";
        let facets = vec![link_facet(4, 11, "https://example.com")];
        let out = to_markdown(text, &facets);
        assert_eq!(out, "see [one two](https://example.com) now");
        // No hard break may survive between the brackets.
        assert!(!out.contains("\\\n"), "{out}");
    }

    #[test]
    fn an_all_whitespace_facet_is_not_turned_into_a_link() {
        let text = "a \n b";
        let facets = vec![link_facet(1, 4, "https://example.com")];
        assert_eq!(to_markdown(text, &facets), "a \\\nb");
    }

    #[test]
    fn parentheses_in_link_targets_are_encoded() {
        let text = "x";
        let facets = vec![link_facet(0, 1, "https://e.com/a(b)")];
        assert_eq!(to_markdown(text, &facets), "[x](https://e.com/a%28b%29)");
    }

    fn link_html(uri: &str) -> String {
        render_like_bckt(&to_markdown("x", &[link_facet(0, 1, uri)]))
    }

    #[test]
    fn hostile_link_targets_stay_inert() {
        for uri in [
            "https://e.com/x)<script>alert(1)</script>",
            "https://e.com/a <script>alert(1)</script>",
            "https://e.com/a\n\n<script>alert(1)</script>",
            "https://e.com/\\",
        ] {
            let html = link_html(uri);
            assert!(html.starts_with("<p><a href=\"https://e.com/"), "{html}");
            assert!(html.ends_with("\">x</a></p>\n"), "{html}");
            assert!(!html.contains("<script"), "{html}");
        }
        for uri in ["javascript:alert(1)", "JavaScript://%0aalert(1)", "data:x"] {
            assert_eq!(link_html(uri), "<p>x</p>\n");
        }
    }

    #[test]
    fn post_text_renders_literally() {
        for (text, expected) in [
            ("~~gone~~ ~a~", "<p>~~gone~~ ~a~</p>\n"),
            ("~~~\ncode", "<p>~~~<br />\ncode</p>\n"),
            ("I :heart: this", "<p>I :heart: this</p>\n"),
            ("a\n\n    b *c*", "<p>a</p>\n<p>b *c*</p>\n"),
            ("\tb", "<p>b</p>\n"),
            ("  1. item\nb", "<p>1. item<br />\nb</p>\n"),
            ("a\r# b", "<p>a<br />\n# b</p>\n"),
            (
                "a | b\n:-- | --:\nc | d",
                "<p>a | b<br />\n:-- | --:<br />\nc | d</p>\n",
            ),
            (
                "https://e.com/~user",
                "<p><a href=\"https://e.com/~user\">https://e.com/~user</a></p>\n",
            ),
        ] {
            assert_eq!(render_like_bckt(&to_markdown(text, &[])), expected);
        }
    }

    #[test]
    fn an_exclamation_mark_before_a_link_does_not_make_an_image() {
        let html = render_like_bckt(&to_markdown("wow!x", &[link_facet(4, 5, "https://e.com")]));
        assert_eq!(html, "<p>wow!<a href=\"https://e.com\">x</a></p>\n");
    }

    #[test]
    fn bare_urls_keep_their_target() {
        for (text, before, url, after) in [
            ("https://e.com/a_b", "", "https://e.com/a_b", ""),
            (
                "see https://e.com/~u/:x:/y.",
                "see ",
                "https://e.com/~u/:x:/y",
                ".",
            ),
            ("(https://e.com/a_(b))", "(", "https://e.com/a_(b)", ")"),
            (
                "wow!https://e.com/a_b *x*",
                "wow!",
                "https://e.com/a_b",
                " *x*",
            ),
            ("https://example.com", "", "https://example.com", ""),
        ] {
            let html = render_like_bckt(&to_markdown(text, &[]));
            let target = url.replace('(', "%28").replace(')', "%29");
            assert_eq!(
                html,
                format!("<p>{before}<a href=\"{target}\">{url}</a>{after}</p>\n")
            );
        }
        assert_eq!(
            render_like_bckt(&to_markdown("https://e.com/?a=1&b=2", &[])),
            "<p><a href=\"https://e.com/?a=1&amp;b=2\">https://e.com/?a=1&amp;b=2</a></p>\n"
        );
        assert_eq!(
            render_like_bckt(&to_markdown("www.e.com/a_b", &[])),
            "<p><a href=\"http://www.e.com/a_b\">www.e.com/a_b</a></p>\n"
        );
        assert_eq!(
            to_markdown("https://example.com", &[]),
            "https://example.com"
        );
    }

    #[test]
    fn a_url_shown_as_link_text_is_not_linked_twice() {
        let text = "https://e.com/a_b";
        let facets = [link_facet(0, text.len(), text)];
        assert_eq!(
            render_like_bckt(&to_markdown(text, &facets)),
            "<p><a href=\"https://e.com/a_b\">https://e.com/a_b</a></p>\n"
        );
    }
}
