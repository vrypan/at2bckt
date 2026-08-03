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
        let slice = &text[facet.index.byte_start..facet.index.byte_end];
        out.push_str(&render_facet(slice, facet));
        cursor = facet.index.byte_end;
    }

    out.push_str(&escape(&text[cursor..]));
    hard_breaks(&out)
}

fn render_facet(display: &str, facet: &Facet) -> String {
    match facet.primary_feature() {
        Some(FacetFeature::Link { uri }) => {
            format!("[{}]({})", escape(display), escape_url(uri))
        }
        Some(FacetFeature::Mention { did }) => {
            format!(
                "[{}](https://bsky.app/profile/{})",
                escape(display),
                escape_url(did)
            )
        }
        // Hashtags are lifted into front matter tags; the text stays literal.
        Some(FacetFeature::Tag { .. }) | Some(FacetFeature::Unknown) | None => escape(display),
    }
}

/// Escapes Markdown and HTML metacharacters in third-party text.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at_line_start = true;

    for ch in text.chars() {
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
            '\n' => {
                out.push('\n');
                at_line_start = true;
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
    fn parentheses_in_link_targets_are_encoded() {
        let text = "x";
        let facets = vec![link_facet(0, 1, "https://e.com/a(b)")];
        assert_eq!(to_markdown(text, &facets), "[x](https://e.com/a%28b%29)");
    }
}
