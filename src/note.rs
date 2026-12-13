use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use bckt::post::{
    FrontMatter, format_rfc3339, non_empty, parse_datetime, post_dir, post_file, slugify,
};
use time::OffsetDateTime;

use crate::bsky::{Client, Embed, ExternalView, FacetFeature, PostView};
use crate::markdown::{escape_with_urls, link, safe_url, to_markdown};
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
    /// Parts of the post that could not be carried over.
    pub warnings: Vec<String>,
}

pub fn build(
    client: &Client,
    post_ref: &PostRef,
    view: &PostView,
    options: &Options,
) -> Result<Note> {
    let mut warnings = Vec::new();
    let date = post_date(view).unwrap_or_else(|| {
        warnings.push("the post has no valid creation date; using the current time".to_string());
        OffsetDateTime::now_utc()
    });
    if has_unknown_embed(view.embed.as_ref()) {
        warnings
            .push("the post has an embed of an unsupported type, which was skipped".to_string());
    }
    let body_text = to_markdown(&view.record.text, &view.record.facets);

    // Videos are not served by the AppView at all, so importing one means a
    // second hop: resolve the author's PDS and pull the original blob.
    let pds = if has_video(view.embed.as_ref()) {
        Some(client.resolve_pds(&post_ref.authority)?)
    } else {
        None
    };
    let video_source = pds.as_deref().map(|pds| VideoSource {
        pds,
        did: &post_ref.authority,
    });

    let mut attachments = Vec::new();
    let media = collect_media(view, video_source.as_ref());
    let mut counters: Vec<(&str, usize)> = Vec::new();
    for item in &media {
        let (bytes, content_type) = if options.skip_attachments {
            (Vec::new(), client.probe_content_type(&item.url))
        } else {
            client.fetch_blob(&item.url)?
        };

        let seq = match counters
            .iter_mut()
            .find(|(prefix, _)| *prefix == item.prefix)
        {
            Some((_, count)) => {
                *count += 1;
                *count
            }
            None => {
                counters.push((item.prefix, 1));
                1
            }
        };

        attachments.push(Attachment {
            name: format!(
                "{}-{}.{}",
                item.prefix,
                seq,
                extension(&item.url, content_type.as_deref(), item.kind)
            ),
            bytes,
        });
    }

    let slug = resolve_slug(options.slug.as_deref(), &view.record.text, &post_ref.rkey);
    let dir = post_dir(&options.posts_root, &date, &slug);
    let file = post_file(&dir, &slug);

    let names: Vec<String> = attachments.iter().map(|a| a.name.clone()).collect();
    let named = |wanted: MediaKind| -> Vec<String> {
        media
            .iter()
            .zip(&names)
            .filter(|(item, _)| item.kind == wanted)
            .map(|(_, name)| name.clone())
            .collect()
    };
    let images = named(MediaKind::Image);
    let image_alts: Vec<String> = media
        .iter()
        .filter(|item| item.kind == MediaKind::Image)
        .map(|item| item.alt.clone())
        .collect();
    let videos = named(MediaKind::Video);
    let og_image = named(MediaKind::Poster).first().cloned();
    let body = assemble_body(&body_text, external_of(view));

    let mut front = FrontMatter::new(slug, format_rfc3339(&date));
    front.post_type = non_empty(&options.post_type);
    front.language = view
        .record
        .langs
        .first()
        .filter(|lang| is_language_tag(lang))
        .cloned();
    front.attached = names;

    let tags = merge_tags(view, &options.extra_tags);
    let at_uri = view.uri.clone();
    let front_matter = with_extra(
        &front.render(),
        &Extra {
            tags: &tags,
            at_uri: &at_uri,
            did: &post_ref.authority,
            rkey: &post_ref.rkey,
            images: &images,
            image_alts: &image_alts,
            videos: &videos,
            og_image: og_image.as_deref(),
        },
    );
    let contents = format!("{front_matter}\n{body}");

    Ok(Note {
        dir,
        file,
        contents,
        attachments,
        at_uri,
        warnings,
    })
}

pub fn write(note: &Note, force: bool) -> Result<()> {
    if note.dir.exists() {
        if let Some(other) = find_other_post(&note.dir, &note.at_uri)? {
            bail!(
                "'{}' belongs to a different post (pass --slug to choose another name)",
                other.display()
            );
        }
        if !force {
            bail!(
                "destination '{}' already exists (pass --force to overwrite)",
                note.dir.display()
            );
        }
    }

    let parent = note.dir.parent().unwrap_or(Path::new("."));
    let name = note.dir.file_name().unwrap_or_default().to_string_lossy();
    let staging = parent.join(format!(".{}.{}.tmp", name, std::process::id()));
    std::fs::create_dir_all(&staging)
        .with_context(|| format!("failed to create {}", staging.display()))?;

    let result = write_files(note, &staging).and_then(|()| publish(note, &staging));
    if staging.exists() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

fn write_files(note: &Note, dir: &Path) -> Result<()> {
    for attachment in &note.attachments {
        let path = dir.join(&attachment.name);
        std::fs::write(&path, &attachment.bytes)
            .with_context(|| format!("failed to write {}", path.display()))?;
    }

    let path = dir.join(note.file.file_name().unwrap_or_default());
    std::fs::write(&path, &note.contents)
        .with_context(|| format!("failed to write {}", path.display()))
}

/// Moves the staged files into place. An existing directory is updated rather
/// than replaced, so files the user added next to the note survive.
fn publish(note: &Note, staging: &Path) -> Result<()> {
    if !note.dir.exists() {
        return std::fs::rename(staging, &note.dir)
            .with_context(|| format!("failed to create {}", note.dir.display()));
    }

    let note_name = note.file.file_name().unwrap_or_default();
    let names = note.attachments.iter().map(|a| a.name.as_ref());
    for name in names.chain([note_name]) {
        let path = note.dir.join(name);
        std::fs::rename(staging.join(name), &path)
            .with_context(|| format!("failed to write {}", path.display()))?;
    }

    let entries = std::fs::read_dir(&note.dir)
        .with_context(|| format!("failed to read {}", note.dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("failed to read {}", note.dir.display()))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_attachment_name(&name) && note.attachments.iter().all(|a| a.name != name) {
            std::fs::remove_file(entry.path())
                .with_context(|| format!("failed to remove {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// True for names this tool generates, such as `img-1.webp`.
fn is_attachment_name(name: &str) -> bool {
    let Some((stem, _)) = name.split_once('.') else {
        return false;
    };
    stem.rsplit_once('-').is_some_and(|(prefix, seq)| {
        ["img", "link-thumb", "video", "video-thumb"].contains(&prefix)
            && !seq.is_empty()
            && seq.chars().all(|c| c.is_ascii_digit())
    })
}

/// Finds a Markdown file in `dir` that was not imported from `at_uri`, so that
/// `--force` only ever replaces an earlier import of the same post.
fn find_other_post(dir: &Path, at_uri: &str) -> Result<Option<PathBuf>> {
    let entries =
        std::fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))?;
    for entry in entries {
        let path = entry
            .with_context(|| format!("failed to read {}", dir.display()))?
            .path();
        if path.extension().is_none_or(|ext| ext != "md") {
            continue;
        }
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if recorded_uri(&contents) != Some(at_uri) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The `atproto_uri` in a post's front matter, if it has one.
fn recorded_uri(contents: &str) -> Option<&str> {
    contents
        .lines()
        .skip(1)
        .take_while(|line| line.trim_end() != "---")
        .find_map(|line| line.strip_prefix("atproto_uri:"))
        .map(|value| value.trim().trim_matches(['"', '\'']))
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum MediaKind {
    /// Listed under `images`, with its alt text in `image_alts` at the same
    /// index. Covers post images and link-card thumbnails alike.
    Image,
    /// Listed under the `videos` front matter key; templates decide how to
    /// present it, so nothing is written into the body.
    Video,
    /// A video's poster frame. Downloaded and attached, but kept out of the
    /// body: showing a still above the player it belongs to reads as a
    /// duplicate. It becomes `og_image` instead.
    Poster,
}

struct MediaItem {
    url: String,
    alt: String,
    prefix: &'static str,
    kind: MediaKind,
}

/// Where the author's original video blobs can be fetched from.
struct VideoSource<'a> {
    pds: &'a str,
    did: &'a str,
}

fn collect_media(view: &PostView, video: Option<&VideoSource<'_>>) -> Vec<MediaItem> {
    let mut items = Vec::new();
    collect_from_embed(view.embed.as_ref(), video, &mut items);
    items
}

fn collect_from_embed(
    embed: Option<&Embed>,
    video: Option<&VideoSource<'_>>,
    items: &mut Vec<MediaItem>,
) {
    match embed {
        Some(Embed::Images { images }) => {
            for image in images {
                items.push(MediaItem {
                    url: image.fullsize.clone(),
                    alt: image.alt.clone(),
                    prefix: "img",
                    kind: MediaKind::Image,
                });
            }
        }
        Some(Embed::Video {
            cid,
            thumbnail,
            alt,
        }) => {
            if let Some(thumb) = thumbnail {
                items.push(MediaItem {
                    url: thumb.clone(),
                    alt: alt.clone().unwrap_or_default(),
                    prefix: "video-thumb",
                    kind: MediaKind::Poster,
                });
            }
            if let (Some(cid), Some(source)) = (cid, video) {
                items.push(MediaItem {
                    url: crate::bsky::blob_url(source.pds, source.did, cid),
                    alt: alt.clone().unwrap_or_default(),
                    prefix: "video",
                    kind: MediaKind::Video,
                });
            }
        }
        Some(Embed::External { external }) => {
            if let Some(thumb) = &external.thumb {
                items.push(MediaItem {
                    url: thumb.clone(),
                    alt: external.title.clone(),
                    prefix: "link-thumb",
                    kind: MediaKind::Image,
                });
            }
        }
        Some(Embed::RecordWithMedia { media }) => collect_from_embed(Some(media), video, items),
        Some(Embed::Record {}) | Some(Embed::Other) | None => {}
    }
}

/// True when the post carries a video the AppView will not serve as a file.
fn has_video(embed: Option<&Embed>) -> bool {
    match embed {
        Some(Embed::Video { cid, .. }) => cid.is_some(),
        Some(Embed::RecordWithMedia { media }) => has_video(Some(media)),
        _ => false,
    }
}

fn has_unknown_embed(embed: Option<&Embed>) -> bool {
    match embed {
        Some(Embed::Other) => true,
        Some(Embed::RecordWithMedia { media }) => has_unknown_embed(Some(media)),
        _ => false,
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

/// No media reaches the body: images, videos, and the poster frame are all
/// carried by front matter keys so the theme decides how they are laid out.
/// Only the post's own text and its link card end up here.
///
/// A post with a link card usually ends with the same URL, where Bluesky
/// renders it as a truncated link. Rendering both leaves the same destination
/// twice, so only the card's link is kept. When text leads into the link on
/// its line, as in "→ example.com", the card's link takes that place;
/// otherwise it follows the text as a paragraph of its own.
fn assemble_body(text: &str, external: Option<&ExternalView>) -> String {
    let Some(external) = external else {
        return match text.trim_end() {
            "" => String::new(),
            text => format!("{text}\n"),
        };
    };

    let title = match external.title.trim() {
        "" => external.uri.as_str(),
        title => title,
    };
    let card = link(title, &external.uri);

    let mut body = match trailing_link_start(text, &external.uri) {
        Some(start) if has_lead_in(&text[..start]) => format!("{}{card}\n", &text[..start]),
        start => {
            let text = match start {
                Some(start) => text[..start].trim_end().trim_end_matches('\\'),
                None => text,
            };
            match text.trim_end() {
                "" => format!("{card}\n"),
                text => format!("{text}\n\n{card}\n"),
            }
        }
    };

    let description = escape_with_urls(external.description.trim()).replace('\n', " ");
    if !description.is_empty() {
        body.push_str(&format!("\n{description}\n"));
    }
    body
}

/// True when the last line of `before` has text on it.
fn has_lead_in(before: &str) -> bool {
    before
        .rsplit('\n')
        .next()
        .is_some_and(|line| !line.trim().is_empty())
}

/// Finds where a Markdown link to `uri` starts, if `text` ends with one.
fn trailing_link_start(text: &str, uri: &str) -> Option<usize> {
    let closing = format!("]({})", safe_url(uri)?);
    let display = text.trim_end().strip_suffix(&closing)?;
    unescaped_bracket_before(text, display.len())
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

/// bckt writes `language` unquoted, so only plain BCP 47 shaped values pass.
fn is_language_tag(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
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

fn post_date(view: &PostView) -> Option<OffsetDateTime> {
    view.record.created_at.as_deref().and_then(parse_datetime)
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

    let joined = words.join(" ");

    // bckt slugs are ASCII only. When most of the text would be dropped, as in
    // "Νέα έκδοση v2", what is left says little and collides easily.
    let letters = joined.chars().filter(|c| c.is_alphanumeric()).count();
    let kept = joined.chars().filter(char::is_ascii_alphanumeric).count();
    if kept * 2 < letters {
        return String::new();
    }

    let slug = slugify(&joined);
    if slug.len() <= SLUG_MAX_LEN {
        return slug;
    }

    match slug[..SLUG_MAX_LEN].rfind('-') {
        Some(cut) if cut > 0 => slug[..cut].to_string(),
        _ => slug[..SLUG_MAX_LEN].to_string(),
    }
}

/// Front matter keys bckt's own `FrontMatter` does not know about.
struct Extra<'a> {
    /// Emitted here rather than through bckt's `FrontMatter`, which joins tags
    /// with commas and does not quote them.
    tags: &'a [String],
    at_uri: &'a str,
    did: &'a str,
    rkey: &'a str,
    images: &'a [String],
    /// Alt text positionally matching `images`, so `image_alts[i]` describes
    /// `images[i]`. Entries are blank for images posted without a description
    /// rather than omitted, which is what keeps the indexes lined up.
    image_alts: &'a [String],
    videos: &'a [String],
    og_image: Option<&'a str>,
}

/// Emits `key:` with one quoted item per line, or nothing when empty.
fn push_list(out: &mut String, key: &str, values: &[String]) {
    if values.is_empty() {
        return;
    }
    out.push_str(&format!("{}:\n", key));
    for value in values {
        out.push_str(&format!("  - \"{}\"\n", yaml_escape(value)));
    }
}

/// bckt's `FrontMatter` has no escape hatch for custom keys, so the provenance
/// fields are spliced in ahead of the closing delimiter. bckt collects unknown
/// keys into each post's `extra` map and flattens that map onto the post
/// itself, so templates read them as `post.atproto_rkey`. There is no `extra`
/// object to reach through: `post.extra.atproto_rkey` is an undefined-value
/// error, not a blank.
fn with_extra(rendered: &str, extra: &Extra<'_>) -> String {
    let mut lines = String::new();
    push_list(&mut lines, "tags", extra.tags);
    lines.push_str(&format!("atproto_did: \"{}\"\n", yaml_escape(extra.did)));
    lines.push_str(&format!("atproto_rkey: \"{}\"\n", yaml_escape(extra.rkey)));
    lines.push_str(&format!("atproto_uri: \"{}\"\n", yaml_escape(extra.at_uri)));
    if let Some(image) = extra.og_image {
        lines.push_str(&format!("og_image: \"{}\"\n", yaml_escape(image)));
    }
    push_list(&mut lines, "images", extra.images);
    if extra.image_alts.iter().any(|alt| !alt.trim().is_empty()) {
        push_list(&mut lines, "image_alts", extra.image_alts);
    }
    push_list(&mut lines, "videos", extra.videos);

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

/// Escapes for a double-quoted YAML scalar. Alt text is user-written and
/// routinely spans lines, which a literal newline inside the quotes would not
/// survive; other control characters are not allowed in YAML at all.
fn yaml_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                out.push_str(&format!("\\u{:04X}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

fn extension(url: &str, content_type: Option<&str>, kind: MediaKind) -> String {
    if let Some(ct) = content_type {
        match ct {
            "image/jpeg" => return "jpg".to_string(),
            "image/png" => return "png".to_string(),
            "image/webp" => return "webp".to_string(),
            "image/gif" => return "gif".to_string(),
            "image/avif" => return "avif".to_string(),
            "video/mp4" => return "mp4".to_string(),
            "video/webm" => return "webm".to_string(),
            "video/quicktime" => return "mov".to_string(),
            _ => {}
        }
    }

    // A `getBlob` URL carries no file name, so only image URLs are worth
    // inspecting for an extension.
    let path = url.split(['?', '#']).next().unwrap_or(url);
    if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str())
        && ext.len() <= 5
        && ext.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return ext.to_ascii_lowercase();
    }

    match kind {
        MediaKind::Image | MediaKind::Poster => "jpg".to_string(),
        MediaKind::Video => "mp4".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_extra() -> Extra<'static> {
        Extra {
            tags: &[],
            at_uri: "at://did:plc:abc/app.bsky.feed.post/3k2",
            did: "did:plc:abc",
            rkey: "3k2",
            images: &[],
            image_alts: &[],
            videos: &[],
            og_image: None,
        }
    }

    #[test]
    fn extension_prefers_content_type() {
        assert_eq!(
            extension("https://cdn/x@jpeg", Some("image/png"), MediaKind::Image),
            "png"
        );
        assert_eq!(
            extension(
                "https://pds/xrpc/com.atproto.sync.getBlob?did=did:plc:abc&cid=bafy",
                Some("video/mp4"),
                MediaKind::Video
            ),
            "mp4"
        );
    }

    #[test]
    fn extension_falls_back_to_url_then_default() {
        assert_eq!(
            extension("https://cdn/photo.WEBP", None, MediaKind::Image),
            "webp"
        );
        assert_eq!(
            extension("https://cdn/blob@jpeg", None, MediaKind::Image),
            "jpg"
        );
        assert_eq!(
            extension(
                "https://pds/xrpc/com.atproto.sync.getBlob",
                None,
                MediaKind::Video
            ),
            "mp4"
        );
    }

    #[test]
    fn extension_ignores_query_strings() {
        assert_eq!(
            extension("https://cdn/a.png?v=2", None, MediaKind::Image),
            "png"
        );
    }

    #[test]
    fn video_embed_yields_a_thumbnail_and_the_original_blob() {
        let embed = Embed::Video {
            cid: Some("bafkreivideo".to_string()),
            thumbnail: Some("https://video.bsky.app/watch/did/bafkreivideo/thumbnail.jpg".into()),
            alt: Some("a clip".to_string()),
        };
        let source = VideoSource {
            pds: "https://pds.example",
            did: "did:plc:abc",
        };
        let mut items = Vec::new();
        collect_from_embed(Some(&embed), Some(&source), &mut items);

        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, MediaKind::Poster);
        assert_eq!(items[1].kind, MediaKind::Video);
        assert!(items[1].url.contains("com.atproto.sync.getBlob"));
        assert!(items[1].url.contains("cid=bafkreivideo"));
    }

    #[test]
    fn video_is_skipped_when_the_pds_is_unknown() {
        let embed = Embed::Video {
            cid: Some("bafkreivideo".to_string()),
            thumbnail: None,
            alt: None,
        };
        let mut items = Vec::new();
        collect_from_embed(Some(&embed), None, &mut items);
        assert!(items.is_empty());
    }

    #[test]
    fn record_with_media_video_is_detected() {
        let embed = Embed::RecordWithMedia {
            media: Box::new(Embed::Video {
                cid: Some("bafkreivideo".to_string()),
                thumbnail: None,
                alt: None,
            }),
        };
        assert!(has_video(Some(&embed)));
        assert!(!has_video(Some(&Embed::Other)));
    }

    #[test]
    fn with_extra_lists_images_with_their_alts() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            &Extra {
                images: &["img-1.jpg".to_string(), "img-2.jpg".to_string()],
                image_alts: &["a cat".to_string(), String::new()],
                ..sample_extra()
            },
        );

        let body = out.trim_start_matches("---\n").trim_end_matches("---\n");
        let parsed: serde_json::Value = serde_yaml::from_str(body).expect("front matter is YAML");
        assert_eq!(parsed["images"][1], "img-2.jpg");
        assert_eq!(parsed["image_alts"][0], "a cat");
        // Blank entries are kept so the two lists stay index-aligned.
        assert_eq!(parsed["image_alts"][1], "");
    }

    #[test]
    fn alt_text_key_is_omitted_when_no_image_is_described() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            &Extra {
                images: &["img-1.jpg".to_string()],
                image_alts: &[String::new()],
                ..sample_extra()
            },
        );
        assert!(out.contains("images:\n"), "{out}");
        assert!(!out.contains("image_alts:"), "{out}");
    }

    #[test]
    fn multiline_alt_text_stays_valid_yaml() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            &Extra {
                images: &["img-1.jpg".to_string()],
                image_alts: &["line one\nline \"two\"".to_string()],
                ..sample_extra()
            },
        );

        let body = out.trim_start_matches("---\n").trim_end_matches("---\n");
        let parsed: serde_json::Value = serde_yaml::from_str(body).expect("front matter is YAML");
        assert_eq!(parsed["image_alts"][0], "line one\nline \"two\"");
    }

    #[test]
    fn with_extra_lists_videos() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            &Extra {
                videos: &["video-1.mp4".to_string()],
                og_image: Some("video-thumb-1.jpg"),
                ..sample_extra()
            },
        );
        assert!(out.contains("videos:\n  - \"video-1.mp4\"\n"), "{out}");
        assert!(out.contains("og_image: \"video-thumb-1.jpg\"\n"), "{out}");

        let body = out.trim_start_matches("---\n").trim_end_matches("---\n");
        let parsed: serde_json::Value = serde_yaml::from_str(body).expect("front matter is YAML");
        assert_eq!(parsed["videos"][0], "video-1.mp4");
        assert_eq!(parsed["og_image"], "video-thumb-1.jpg");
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
        let out = with_extra(&front, &sample_extra());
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
            &Extra {
                rkey: "3k2abcxyz",
                ..sample_extra()
            },
        );
        assert!(out.contains("atproto_rkey: \"3k2abcxyz\"\n"), "{out}");
    }

    #[test]
    fn extra_fields_parse_as_yaml_with_the_expected_keys() {
        let front = FrontMatter::new("s", "2024-01-01T00:00:00Z").render();
        let out = with_extra(
            &front,
            &Extra {
                rkey: "3k2abcxyz",
                ..sample_extra()
            },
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

    fn body_with_card(text: &str, uri: &str) -> String {
        let external = ExternalView {
            uri: uri.to_string(),
            title: "Card".to_string(),
            description: String::new(),
            thumb: None,
        };
        assemble_body(text, Some(&external))
    }

    #[test]
    fn a_trailing_link_on_its_own_line_gives_way_to_the_card() {
        let uri = "https://e.com/x";
        let expected = "read this\n\n[Card](https://e.com/x)\n";
        for text in [
            "read this\\\n[e.com/...](https://e.com/x)",
            "read this\n\n[e.com/...](https://e.com/x)",
        ] {
            assert_eq!(body_with_card(text, uri), expected);
        }
        assert_eq!(
            body_with_card("[e.com](https://e.com/x)", uri),
            "[Card](https://e.com/x)\n"
        );
    }

    #[test]
    fn a_trailing_link_with_a_lead_in_is_replaced_by_the_card_link() {
        let uri = "https://e.com/x";
        for (text, expected) in [
            (
                "intro\n\n→ [e.com](https://e.com/x)",
                "intro\n\n→ [Card](https://e.com/x)\n",
            ),
            (
                "intro\\\nsee [e.com](https://e.com/x) ",
                "intro\\\nsee [Card](https://e.com/x)\n",
            ),
            (
                r"a \[b\] [c](https://e.com/x)",
                "a \\[b\\] [Card](https://e.com/x)\n",
            ),
        ] {
            assert_eq!(body_with_card(text, uri), expected);
        }

        let wiki = "https://en.wikipedia.org/wiki/Foo_(bar)";
        assert_eq!(
            body_with_card(&format!("read {}", link("wiki", wiki)), wiki),
            "read [Card](https://en.wikipedia.org/wiki/Foo_%28bar%29)\n"
        );
    }

    #[test]
    fn links_that_do_not_match_the_card_are_left_alone() {
        let uri = "https://e.com/x";
        for text in [
            "see [other](https://elsewhere.example)",
            "see [x](https://e.com/x) and more",
        ] {
            assert_eq!(
                body_with_card(text, uri),
                format!("{text}\n\n[Card](https://e.com/x)\n")
            );
        }
    }

    #[test]
    fn body_is_just_the_text() {
        assert_eq!(assemble_body("hello", None), "hello\n");
    }

    #[test]
    fn body_of_a_media_only_post_is_empty() {
        assert_eq!(assemble_body("", None), "");
    }

    #[test]
    fn body_renders_external_card() {
        let external = ExternalView {
            uri: "https://example.com".to_string(),
            title: "A Title".to_string(),
            description: "Some words".to_string(),
            thumb: None,
        };
        let body = assemble_body("look", Some(&external));
        assert_eq!(
            body,
            "look\n\n[A Title](https://example.com)\n\nSome words\n"
        );
    }

    #[test]
    fn card_title_cannot_break_out_of_the_link() {
        let external = ExternalView {
            uri: "https://example.com".to_string(),
            title: "a](x) b".to_string(),
            description: String::new(),
            thumb: None,
        };
        let body = assemble_body("", Some(&external));
        assert!(body.contains(r"\]"), "{body}");
        assert!(body.ends_with("(https://example.com)\n"), "{body}");
    }

    #[test]
    fn hostile_tags_and_languages_cannot_alter_the_front_matter() {
        let tags = [
            "a: b",
            "[x",
            "@foo",
            "C, D",
            "a #b",
            "2026",
            "x\ndate: \"1999\"",
        ];
        let facets: Vec<_> = tags
            .iter()
            .map(|tag| {
                serde_json::json!({
                    "index": {"byteStart": 0, "byteEnd": 1},
                    "features": [{"$type": "app.bsky.richtext.facet#tag", "tag": tag}]
                })
            })
            .collect();
        let view: PostView = serde_json::from_value(serde_json::json!({
            "uri": "at://did:plc:abc/app.bsky.feed.post/3k2",
            "author": {"handle": "alice.example"},
            "record": {
                "text": "hello",
                "createdAt": "2026-01-01T00:00:00Z",
                "langs": ["en\ntitle: injected"],
                "facets": facets
            }
        }))
        .unwrap();
        let post_ref = PostRef {
            authority: "did:plc:abc".to_string(),
            rkey: "3k2".to_string(),
        };
        let options = Options {
            slug: None,
            post_type: "note".to_string(),
            extra_tags: Vec::new(),
            posts_root: PathBuf::from("posts"),
            skip_attachments: true,
        };

        // No media, so nothing is fetched.
        let note = build(&Client::new(None), &post_ref, &view, &options).unwrap();
        let yaml = note.contents.split("---\n").nth(1).unwrap();
        let parsed: serde_json::Value = serde_yaml::from_str(yaml).expect("front matter is YAML");
        assert_eq!(parsed["tags"], serde_json::json!(tags));
        assert_eq!(parsed["date"], "2026-01-01T00:00:00Z");
        assert!(parsed.get("title").is_none(), "{yaml}");
        assert!(parsed.get("language").is_none(), "{yaml}");
    }

    fn card_html(uri: &str, title: &str, description: &str) -> String {
        let external = ExternalView {
            uri: uri.to_string(),
            title: title.to_string(),
            description: description.to_string(),
            thumb: None,
        };
        crate::markdown::tests::render_like_bckt(&assemble_body("", Some(&external)))
    }

    #[test]
    fn hostile_card_urls_stay_inert() {
        let html = card_html("https://e.com/x)<script>alert(1)</script>", "T", "");
        assert!(!html.contains("<script"), "{html}");
        assert_eq!(card_html("javascript:alert(1)", "T", ""), "<p>T</p>\n");
    }

    #[test]
    fn card_copy_renders_literally() {
        assert_eq!(
            card_html("https://e.com", "*x* `a", "# d *b* ~~c~~"),
            "<p><a href=\"https://e.com\">*x* `a</a></p>\n<p># d *b* ~~c~~</p>\n"
        );
        assert_eq!(
            card_html("https://e.com", "T", "1. foo\n\n- bar"),
            "<p><a href=\"https://e.com\">T</a></p>\n<p>1. foo  - bar</p>\n"
        );
    }

    #[test]
    fn slug_falls_back_to_rkey_when_little_of_the_text_survives() {
        assert_eq!(resolve_slug(None, "Νέα έκδοση v2", "3k2abc"), "3k2abc");
        assert_eq!(resolve_slug(None, "日本語", "3k2abc"), "3k2abc");
        assert_eq!(resolve_slug(None, "Café au lait", "3k2abc"), "caf-au-lait");
    }

    fn sample_note(root: &Path, at_uri: &str, attachments: &[&str]) -> Note {
        let dir = root.join("2026/260101-hello");
        Note {
            file: dir.join("hello.md"),
            dir,
            contents: format!("---\nslug: hello\natproto_uri: \"{at_uri}\"\n---\n\nhi\n"),
            attachments: attachments
                .iter()
                .map(|name| Attachment {
                    name: name.to_string(),
                    bytes: b"new".to_vec(),
                })
                .collect(),
            at_uri: at_uri.to_string(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn force_replaces_only_the_same_post() {
        let root = tempfile::tempdir().unwrap();
        let first = sample_note(root.path(), "at://a/app.bsky.feed.post/1", &[]);
        write(&first, false).unwrap();

        let err = write(&first, false).unwrap_err().to_string();
        assert!(err.contains("--force"), "{err}");
        write(&first, true).unwrap();

        let second = sample_note(root.path(), "at://a/app.bsky.feed.post/2", &[]);
        for force in [false, true] {
            let err = write(&second, force).unwrap_err().to_string();
            assert!(err.contains("--slug"), "{err}");
        }
        assert_eq!(
            std::fs::read_to_string(&first.file).unwrap(),
            first.contents
        );

        // A post written by hand has no atproto_uri and is protected too.
        std::fs::write(&first.file, "---\nslug: hello\n---\n").unwrap();
        assert!(write(&first, true).is_err());
    }

    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        // The missing subdirectory makes the second attachment fail.
        let note = sample_note(
            root.path(),
            "at://a/p/1",
            &["img-1.jpg", "missing/img-2.jpg"],
        );
        assert!(write(&note, false).is_err());
        let year = root.path().join("2026");
        assert_eq!(std::fs::read_dir(year).unwrap().count(), 0);
    }

    #[test]
    fn force_removes_stale_attachments_but_keeps_other_files() {
        let root = tempfile::tempdir().unwrap();
        let uri = "at://a/p/1";
        let old = sample_note(root.path(), uri, &["img-1.jpg", "img-2.jpg"]);
        write(&old, false).unwrap();
        std::fs::write(old.dir.join("my-own.jpg"), "mine").unwrap();

        write(&sample_note(root.path(), uri, &["img-1.webp"]), true).unwrap();
        let mut names: Vec<_> = std::fs::read_dir(&old.dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["hello.md", "img-1.webp", "my-own.jpg"]);
        assert_eq!(
            std::fs::read_dir(root.path().join("2026")).unwrap().count(),
            1
        );
    }

    #[test]
    fn losses_are_reported_as_warnings() {
        let warnings = |created_at: &str, embed: &str| {
            let view: PostView = serde_json::from_value(serde_json::json!({
                "uri": "at://did:plc:abc/app.bsky.feed.post/3k2",
                "author": {"handle": "alice.example"},
                "record": {"text": "hello", "createdAt": created_at},
                "embed": {"$type": embed, "record": {}}
            }))
            .unwrap();
            let post_ref = PostRef {
                authority: "did:plc:abc".to_string(),
                rkey: "3k2".to_string(),
            };
            let options = Options {
                slug: None,
                post_type: "note".to_string(),
                extra_tags: Vec::new(),
                posts_root: PathBuf::from("posts"),
                skip_attachments: true,
            };
            build(&Client::new(None), &post_ref, &view, &options)
                .unwrap()
                .warnings
                .len()
        };
        let (date, quote) = ("2026-01-01T00:00:00Z", "app.bsky.embed.record#view");
        assert_eq!(warnings(date, quote), 0);
        assert_eq!(warnings("garbage", quote), 1);
        assert_eq!(warnings(date, "app.bsky.embed.somethingNew#view"), 1);
    }
}
