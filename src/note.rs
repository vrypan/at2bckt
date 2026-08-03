use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use bckt::post::{
    FrontMatter, format_rfc3339, non_empty, parse_datetime, post_dir, post_file, slugify,
};
use time::OffsetDateTime;

use crate::bsky::{Client, Embed, ExternalView, FacetFeature, PostView};
use crate::markdown::to_markdown;
use crate::uri::PostRef;

/// Words of post text used to derive a slug when none is supplied.
const SLUG_WORDS: usize = 8;
const SLUG_MAX_LEN: usize = 60;

pub struct Options {
    pub slug: Option<String>,
    /// Value for the front matter `type` key; blank omits the key entirely.
    pub post_type: String,
    pub extra_tags: Vec<String>,
    pub posts_root: PathBuf,
    pub skip_attachments: bool,
}

pub struct Attachment {
    pub name: String,
    pub bytes: Vec<u8>,
}

pub struct Note {
    pub dir: PathBuf,
    pub file: PathBuf,
    pub contents: String,
    pub attachments: Vec<Attachment>,
    pub at_uri: String,
}

pub fn build(
    client: &Client,
    post_ref: &PostRef,
    view: &PostView,
    options: &Options,
) -> Result<Note> {
    let date = post_date(view);
    let mut body_text = to_markdown(&view.record.text, &view.record.facets);

    // A post with a link card usually carries the same URL in its text, where
    // Bluesky renders it as a truncated link. Rendering both leaves the same
    // destination twice, so the text copy goes and the card stays.
    if let Some(external) = external_of(view) {
        body_text = strip_trailing_link(&body_text, &external.uri);
    }

    let mut attachments = Vec::new();
    let media = collect_media(view);
    if !options.skip_attachments {
        for (idx, item) in media.iter().enumerate() {
            let (bytes, content_type) = client.fetch_blob(&item.url)?;
            let name = format!(
                "{}-{}.{}",
                item.prefix,
                idx + 1,
                extension(&item.url, content_type.as_deref())
            );
            attachments.push(Attachment { name, bytes });
        }
    } else {
        for (idx, item) in media.iter().enumerate() {
            let content_type = client.probe_content_type(&item.url);
            attachments.push(Attachment {
                name: format!(
                    "{}-{}.{}",
                    item.prefix,
                    idx + 1,
                    extension(&item.url, content_type.as_deref())
                ),
                bytes: Vec::new(),
            });
        }
    }

    let slug = resolve_slug(options.slug.as_deref(), &view.record.text, &post_ref.rkey);
    let dir = post_dir(&options.posts_root, &date, &slug);
    let file = post_file(&dir, &slug);

    let names: Vec<String> = attachments.iter().map(|a| a.name.clone()).collect();
    let alts: Vec<String> = media.iter().map(|m| m.alt.clone()).collect();
    let body = assemble_body(&body_text, &names, &alts, external_of(view));

    let mut front = FrontMatter::new(slug, format_rfc3339(&date));
    front.post_type = non_empty(&options.post_type);
    front.tags = merge_tags(view, &options.extra_tags);
    front.language = view.record.langs.first().cloned();
    front.attached = names;

    let at_uri = view.uri.clone();
    let front_matter = with_extra(
        &front.render(),
        &at_uri,
        &post_ref.authority,
        &post_ref.rkey,
    );
    let contents = format!("{front_matter}\n{body}");

    Ok(Note {
        dir,
        file,
        contents,
        attachments,
        at_uri,
    })
}

pub fn write(note: &Note, force: bool) -> Result<()> {
    if note.dir.exists() && !force {
        bail!(
            "destination '{}' already exists (pass --force to overwrite)",
            note.dir.display()
        );
    }
    std::fs::create_dir_all(&note.dir)
        .with_context(|| format!("failed to create {}", note.dir.display()))?;

    for attachment in &note.attachments {
        let path = note.dir.join(&attachment.name);
        std::fs::write(&path, &attachment.bytes)
            .with_context(|| format!("failed to write {}", path.display()))?;
    }

    std::fs::write(&note.file, &note.contents)
        .with_context(|| format!("failed to write {}", note.file.display()))?;

    Ok(())
}

struct MediaItem {
    url: String,
    alt: String,
    prefix: &'static str,
}

fn collect_media(view: &PostView) -> Vec<MediaItem> {
    let mut items = Vec::new();
    collect_from_embed(view.embed.as_ref(), &mut items);
    items
}

fn collect_from_embed(embed: Option<&Embed>, items: &mut Vec<MediaItem>) {
    match embed {
        Some(Embed::Images { images }) => {
            for image in images {
                items.push(MediaItem {
                    url: image.fullsize.clone(),
                    alt: image.alt.clone(),
                    prefix: "img",
                });
            }
        }
        Some(Embed::Video { thumbnail, alt }) => {
            if let Some(thumb) = thumbnail {
                items.push(MediaItem {
                    url: thumb.clone(),
                    alt: alt.clone().unwrap_or_default(),
                    prefix: "video-thumb",
                });
            }
        }
        Some(Embed::External { external }) => {
            if let Some(thumb) = &external.thumb {
                items.push(MediaItem {
                    url: thumb.clone(),
                    alt: external.title.clone(),
                    prefix: "link-thumb",
                });
            }
        }
        Some(Embed::RecordWithMedia { media }) => collect_from_embed(Some(media), items),
        Some(Embed::Other) | None => {}
    }
}

fn external_of(view: &PostView) -> Option<&ExternalView> {
    match view.embed.as_ref() {
        Some(Embed::External { external }) => Some(external),
        Some(Embed::RecordWithMedia { media }) => match media.as_ref() {
            Embed::External { external } => Some(external),
            _ => None,
        },
        _ => None,
    }
}

fn assemble_body(
    text: &str,
    attachment_names: &[String],
    alts: &[String],
    external: Option<&ExternalView>,
) -> String {
    let mut body = String::new();
    if !text.trim().is_empty() {
        body.push_str(text.trim_end());
        body.push('\n');
    }

    for (idx, name) in attachment_names.iter().enumerate() {
        let alt = alts.get(idx).map(String::as_str).unwrap_or_default();
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!("![{}]({})\n", escape_alt(alt), name));
    }

    if let Some(external) = external {
        let title = if external.title.trim().is_empty() {
            external.uri.clone()
        } else {
            external.title.clone()
        };
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(&format!("[{}]({})\n", escape_alt(&title), external.uri));
        if !external.description.trim().is_empty() {
            body.push_str(&format!("\n{}\n", escape_alt(external.description.trim())));
        }
    }

    body
}

/// Removes a Markdown link to `uri` sitting at the very end of `text`, along
/// with the whitespace and hard-break marker leading up to it.
fn strip_trailing_link(text: &str, uri: &str) -> String {
    let closing = format!("]({})", crate::markdown::escape_url(uri));
    let trimmed = text.trim_end();
    if !trimmed.ends_with(&closing) {
        return text.to_string();
    }

    let display_end = trimmed.len() - closing.len();
    let Some(open) = unescaped_bracket_before(trimmed, display_end) else {
        return text.to_string();
    };

    trimmed[..open]
        .trim_end()
        .trim_end_matches('\\')
        .trim_end()
        .to_string()
}

/// Finds the `[` that opens a link, skipping ones escaped as `\[`.
fn unescaped_bracket_before(text: &str, end: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut idx = end;
    while idx > 0 {
        idx -= 1;
        if bytes[idx] == b'[' {
            let escaped = idx > 0 && bytes[idx - 1] == b'\\';
            if !escaped {
                return Some(idx);
            }
        }
    }
    None
}

/// Alt text and card copy land inside Markdown constructs, so the characters
/// that would break out of them are escaped.
fn escape_alt(text: &str) -> String {
    text.replace('\\', r"\\")
        .replace('[', r"\[")
        .replace(']', r"\]")
        .replace('<', r"\<")
        .replace('\n', " ")
}

fn merge_tags(view: &PostView, extra: &[String]) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for facet in &view.record.facets {
        if let Some(FacetFeature::Tag { tag }) = facet.primary_feature() {
            let cleaned = tag.trim_start_matches('#').trim().to_string();
            if !cleaned.is_empty() && !tags.contains(&cleaned) {
                tags.push(cleaned);
            }
        }
    }
    for tag in extra {
        if !tags.contains(tag) {
            tags.push(tag.clone());
        }
    }
    tags
}

fn post_date(view: &PostView) -> OffsetDateTime {
    view.record
        .created_at
        .as_deref()
        .and_then(parse_datetime)
        .unwrap_or_else(OffsetDateTime::now_utc)
}

fn resolve_slug(explicit: Option<&str>, text: &str, rkey: &str) -> String {
    if let Some(slug) = explicit {
        let cleaned = slugify(slug);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }

    let from_text = slug_from_text(text);
    if !from_text.is_empty() {
        return from_text;
    }

    slugify(rkey)
}

fn slug_from_text(text: &str) -> String {
    let words: Vec<&str> = text
        .split_whitespace()
        .filter(|word| !word.starts_with("http"))
        .take(SLUG_WORDS)
        .collect();

    let slug = slugify(&words.join(" "));
    if slug.len() <= SLUG_MAX_LEN {
        return slug;
    }

    match slug[..SLUG_MAX_LEN].rfind('-') {
        Some(cut) if cut > 0 => slug[..cut].to_string(),
        _ => slug[..SLUG_MAX_LEN].to_string(),
    }
}

/// bckt's `FrontMatter` has no escape hatch for custom keys, so the provenance
/// fields are spliced in ahead of the closing delimiter. bckt collects unknown
/// keys into each post's `extra` map and flattens that map onto the post
/// itself, so templates read them as `post.atproto_rkey`. There is no `extra`
/// object to reach through: `post.extra.atproto_rkey` is an undefined-value
/// error, not a blank.
fn with_extra(rendered: &str, at_uri: &str, did: &str, rkey: &str) -> String {
    let mut lines = String::new();
    lines.push_str(&format!("atproto_did: \"{}\"\n", yaml_escape(did)));
    lines.push_str(&format!("atproto_rkey: \"{}\"\n", yaml_escape(rkey)));
    lines.push_str(&format!("atproto_uri: \"{}\"\n", yaml_escape(at_uri)));

    match rendered.rfind("---\n") {
        Some(idx) if idx > 0 => {
            let mut out = String::with_capacity(rendered.len() + lines.len());
            out.push_str(&rendered[..idx]);
            out.push_str(&lines);
            out.push_str(&rendered[idx..]);
            out
        }
        _ => format!("{}{}", rendered, lines),
    }
}

fn yaml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn extension(url: &str, content_type: Option<&str>) -> String {
    if let Some(ct) = content_type {
        match ct {
            "image/jpeg" => return "jpg".to_string(),
            "image/png" => return "png".to_string(),
            "image/webp" => return "webp".to_string(),
            "image/gif" => return "gif".to_string(),
            "image/avif" => return "avif".to_string(),
            _ => {}
        }
    }

    let path = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str())
        && ext.len() <= 5
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return ext.to_ascii_lowercase();
    }

    "jpg".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_prefers_content_type() {
        assert_eq!(extension("https://cdn/x@jpeg", Some("image/png")), "png");
    }

    #[test]
    fn extension_falls_back_to_url_then_default() {
        assert_eq!(extension("https://cdn/photo.WEBP", None), "webp");
        assert_eq!(extension("https://cdn/blob@jpeg", None), "jpg");
    }

    #[test]
    fn extension_ignores_query_strings() {
        assert_eq!(extension("https://cdn/a.png?v=2", None), "png");
    }

    #[test]
    fn slug_comes_from_leading_words() {
        assert_eq!(
            slug_from_text("An idea you haven't written down isn't an idea yet"),
            "an-idea-you-haven-t-written-down-isn-t-an"
        );
    }

    #[test]
    fn slug_skips_urls() {
        assert_eq!(
            slug_from_text("https://example.com look at this"),
            "look-at-this"
        );
    }

    #[test]
    fn slug_is_truncated_at_a_word_boundary() {
        let long = "supercalifragilistic expialidocious antidisestablishmentarianism pneumonoultramicroscopic";
        let slug = slug_from_text(long);
        assert!(slug.len() <= SLUG_MAX_LEN, "{slug}");
        assert!(!slug.ends_with('-'), "{slug}");
    }

    #[test]
    fn slug_falls_back_to_rkey_for_imageonly_posts() {
        assert_eq!(resolve_slug(None, "", "3k2abcxyz"), "3k2abcxyz");
    }

    #[test]
    fn explicit_slug_wins_and_is_sanitised() {
        assert_eq!(
            resolve_slug(Some("My Slug!"), "text here", "rkey"),
            "my-slug"
        );
    }

    #[test]
    fn with_extra_inserts_before_closing_delimiter() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            "at://did:plc:abc/app.bsky.feed.post/3k2",
            "did:plc:abc",
            "3k2",
        );
        assert!(
            out.contains("atproto_uri: \"at://did:plc:abc/app.bsky.feed.post/3k2\"\n---\n"),
            "{out}"
        );
        assert_eq!(out.matches("---").count(), 2, "{out}");
    }

    #[test]
    fn with_extra_records_the_record_key() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            "at://did:plc:abc/app.bsky.feed.post/3k2",
            "did:plc:abc",
            "3k2abcxyz",
        );
        assert!(out.contains("atproto_rkey: \"3k2abcxyz\"\n"), "{out}");
    }

    #[test]
    fn extra_fields_parse_as_yaml_with_the_expected_keys() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            "at://did:plc:abc/app.bsky.feed.post/3k2",
            "did:plc:abc",
            "3k2abcxyz",
        );
        let body = out.trim_start_matches("---\n").trim_end_matches("---\n");

        let parsed: serde_json::Value = serde_yaml::from_str(body).expect("front matter is YAML");
        assert_eq!(parsed["atproto_did"], "did:plc:abc");
        assert_eq!(parsed["atproto_rkey"], "3k2abcxyz");
        assert_eq!(
            parsed["atproto_uri"],
            "at://did:plc:abc/app.bsky.feed.post/3k2"
        );
    }

    #[test]
    fn trailing_card_link_is_removed_from_text() {
        let text = "read this\\\n[example.com/a-...](https://example.com/article)";
        assert_eq!(
            strip_trailing_link(text, "https://example.com/article"),
            "read this"
        );
    }

    #[test]
    fn link_only_text_collapses_to_empty() {
        let text = "[example.com](https://example.com/article)";
        assert_eq!(strip_trailing_link(text, "https://example.com/article"), "");
    }

    #[test]
    fn a_different_url_is_left_alone() {
        let text = "see [other](https://elsewhere.example)";
        assert_eq!(
            strip_trailing_link(text, "https://example.com/article"),
            text
        );
    }

    #[test]
    fn a_link_that_is_not_trailing_is_left_alone() {
        let text = "see [x](https://example.com/article) and more";
        assert_eq!(
            strip_trailing_link(text, "https://example.com/article"),
            text
        );
    }

    #[test]
    fn escaped_brackets_in_display_text_are_skipped() {
        let text = r"a \[b\] [c](https://example.com/x)";
        assert_eq!(
            strip_trailing_link(text, "https://example.com/x"),
            r"a \[b\]"
        );
    }

    #[test]
    fn body_places_images_after_text() {
        let body = assemble_body(
            "hello",
            &["img-1.jpg".to_string()],
            &["a cat".to_string()],
            None,
        );
        assert_eq!(body, "hello\n\n![a cat](img-1.jpg)\n");
    }

    #[test]
    fn body_handles_image_only_posts() {
        let body = assemble_body("", &["img-1.jpg".to_string()], &[String::new()], None);
        assert_eq!(body, "![](img-1.jpg)\n");
    }

    #[test]
    fn body_renders_external_card() {
        let external = ExternalView {
            uri: "https://example.com".to_string(),
            title: "A Title".to_string(),
            description: "Some words".to_string(),
            thumb: None,
        };
        let body = assemble_body("look", &[], &[], Some(&external));
        assert_eq!(
            body,
            "look\n\n[A Title](https://example.com)\n\nSome words\n"
        );
    }

    #[test]
    fn alt_text_cannot_break_out_of_the_image() {
        let body = assemble_body(
            "",
            &["img-1.jpg".to_string()],
            &["a](x) b".to_string()],
            None,
        );
        assert!(
            body.starts_with(r"![a\]\(x) b]") || body.contains(r"\]"),
            "{body}"
        );
        assert!(body.ends_with("(img-1.jpg)\n"), "{body}");
    }
}
