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
        out.push_str(&escape(&text[cursor..facet.index.byte_start]));
        out.push_str(&render_facet(
            &text[facet.index.byte_start..facet.index.byte_end],
            facet,
        ));
        cursor = facet.index.byte_end;
    }

    out.push_str(&escape(&text[cursor..]));
    hard_breaks(&out)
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
        Some(FacetFeature::Link { uri }) => {
            format!("[{}]({})", link_text(display), escape_url(uri))
        }
        Some(FacetFeature::Mention { did }) => {
            format!(
                "[{}](https://bsky.app/profile/{})",
                link_text(display),
                escape_url(did)
            )
        }
        // Hashtags are lifted into front matter tags; the text stays literal.
        Some(FacetFeature::Tag { .. }) | Some(FacetFeature::Unknown) | None => escape(display),
    };

    format!("{}{}{}", escape(lead), linked, escape(trail))
}

/// Escapes link text, flattening any newline left inside it. A hard break or
/// blank line between the brackets breaks the link apart, so a facet spanning
/// several lines is rendered as one line of link text.
fn link_text(display: &str) -> String {
    escape(display).replace(['\r', '\n'], " ")
}

/// Escapes Markdown and HTML metacharacters in third-party text.
fn escape(text: &str) -> String {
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
    let mut rest = line;

    // "1." opening a line is an ordered-list marker. Escaping the delimiter
    // keeps the digits readable and stops the line becoming a list item —
    // which matters beyond looks, because a trailing hard-break backslash at
    // the end of a list item renders as a literal backslash.
    if let Some(digits) = ordered_marker_digits(line) {
        out.push_str(&line[..digits]);
        out.push('\\');
        rest = &line[digits..];
    }

    let mut at_line_start = out.is_empty();
    for ch in rest.chars() {
        match ch {
            '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '&' => {
                out.push('\\');
                out.push(ch);
                at_line_start = false;
            }
            '#' | '>' | '-' | '+' | '=' | '|' if at_line_start => {
                out.push('\\');
                out.push(ch);
                at_line_start = false;
            }
            ' ' | '\t' => {
                out.push(ch);
            }
            _ => {
                out.push(ch);
                at_line_start = false;
            }
        }
    }

    out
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

/// Parentheses would terminate a Markdown link target early.
pub fn escape_url(url: &str) -> String {
    url.replace('(', "%28").replace(')', "%29")
}

/// Turns single newlines into CommonMark hard breaks, leaving blank lines
/// (paragraph separators) alone.
fn hard_breaks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = String::with_capacity(text.len());

    for (idx, line) in lines.iter().enumerate() {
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
mod tests {
    use super::*;
    use crate::bsky::{ByteSlice, Facet, FacetFeature};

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
        assert_eq!(to_markdown(text, &facets), "a \\\n b");
    }

    #[test]
    fn parentheses_in_link_targets_are_encoded() {
        let text = "x";
        let facets = vec![link_facet(0, 1, "https://e.com/a(b)")];
        assert_eq!(to_markdown(text, &facets), "[x](https://e.com/a%28b%29)");
    }
}
