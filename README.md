# at2bckt

> [!NOTE]
> at2bckt is designed to fit the very specific needs and design of blog.vrypan.net.
> 
> The resulting front matter, etc, may not be 100% used by your bckt template.

Import an [atproto](https://atproto.com) post into a [bckt](https://github.com/vrypan/bckt)
blog as a note.

```bash
cd myblog
at2bckt https://bsky.app/profile/alice.bsky.social/post/3k2abcxyz
```

```
Imported at://did:plc:.../app.bsky.feed.post/3k2abcxyz by @alice.bsky.social
Created myblog/posts/2026/260728-an-idea-you-havent-written-down/an-idea-you-havent-written-down.md
  img-1.webp (127646 bytes)
```

The post is written as a bckt note, its images are downloaded next to it, and
`bckt render` picks it up like any other post.

## Install

```bash
cargo install --path .
```

## Usage

```
at2bckt <URL> [OPTIONS]

Arguments:
  <URL>  Post to import: a bsky.app URL or an at:// URI

Options:
      --slug <SLUG>          Slug for the new post (defaults to the post's leading words)
      --tags <TAGS>          Comma-separated tags to add on top of the post's hashtags
      --type <TYPE>          Post type stored as `type` in front matter [default: note]
      --posts-dir <DIR>      Destination posts directory (defaults to <project>/posts)
      --dry-run              Show what would be written without downloading or writing
      --force                Overwrite an earlier import of the same post
      --appview <URL>        Alternative AppView host
```

Both URL forms work, and any front end host is accepted:

```
https://bsky.app/profile/alice.bsky.social/post/3k2abcxyz
https://deer.social/profile/did:plc:abc123/post/3k2abcxyz
at://did:plc:abc123/app.bsky.feed.post/3k2abcxyz
```

Run it from anywhere inside a bckt project; the project root is found by walking
up to `bckt.yaml`, exactly as `bckt-new` does.

## What you get

A post directory at `posts/<YYYY>/<YYMMDD>-<slug>/`, containing the note and its
images:

```yaml
---
slug: v1-127-is-live-we-re-rolling-out-improvements-to
date: "2026-07-09T19:50:16.599Z"
type: note
language: en
attached:
  - "img-1.webp"
atproto_did: "did:plc:z72i7hdynmk6r22z27h6tvur"
atproto_rkey: "3mqafridzgk2e"
atproto_uri: "at://did:plc:z72i7hdynmk6r22z27h6tvur/app.bsky.feed.post/3mqafridzgk2e"
images:
  - "img-1.webp"
image_alts:
  - "A rendering of the new \"Filters\" button and option fields…"
---

v1.127 is live! We're rolling out improvements to search over the coming weeks.
```

The body is the post's text and nothing else. Media never appears in it as
Markdown — images, videos, and the poster frame are all handed to the theme
through front matter keys, so the theme decides the layout.

| Post field | Becomes |
|---|---|
| `record.text` + facets | Markdown body, links and mentions resolved |
| `record.createdAt` | `date`, and the post directory's date |
| `record.langs[0]` | `language` |
| `#hashtag` facets | `tags` (plus anything from `--tags`) |
| image embeds | `img-N.<ext>`, listed in `attached` and `images`, with alt text in `image_alts` |
| external link card | thumbnail as `link-thumb-N.<ext>`, also listed in `images`, plus title and description in the body |
| video embeds | original upload as `video-N.mp4`, listed in `attached` and in `videos`, plus the poster frame as `video-thumb-N.<ext>`, recorded as `og_image` |
| — | `type`, from `--type` (default `note`) |
| author DID | `atproto_did` |
| record key | `atproto_rkey` |
| — | `atproto_uri`, recording where the note came from |

Imported posts have no title, matching how bckt's `micro` and `microx` themes
present notes.

`--type` sets the front matter `type`, which is what themes switch on to pick a
template (`post-note.html` for `note`). Pass `--type link` to file imports under
your own type, or `--type ""` to omit the key entirely and let the theme fall
back to its default post template.

### Reading the atproto fields in a template

bckt collects unknown front matter keys into each post's `extra` map and
flattens that map onto the post itself, so these read as `post.atproto_did`.
There is no `extra` object to reach through — `post.extra.atproto_did` fails
the build with an undefined-value error rather than rendering as blank.

`atproto_did` and `atproto_rkey` are together everything a link back to the
original post needs, with nothing to configure:

```jinja
{% if post.atproto_rkey %}
  <a href="https://bsky.app/profile/{{ post.atproto_did }}/post/{{ post.atproto_rkey }}">
    Discuss on Bluesky
  </a>
{% endif %}
```

The DID is always a DID, even when the URL you imported used a handle — handles
are resolved before the note is written. That matters for permalinks: a handle
can be reassigned, a DID cannot, so a link built from `atproto_did` keeps
working after the author renames themselves.

The three fields overlap on purpose. `atproto_uri` is the canonical identifier
as the API reports it; `atproto_did` and `atproto_rkey` are its two halves, kept
separately so templates can use them without string-slicing. The record key in
particular can be used the way bckt's own `atproto_tid(date, slug)` function is
— except here it is the real key the post already has upstream, not a derived
one.

### Rendering the media

`images`, `image_alts`, `videos`, and `og_image` reach templates the same way
the atproto fields do. Nothing is written into the Markdown body, so the
template owns the layout:

```jinja
{% for image in post.images %}
  <img src="{{ image }}" alt="{{ post.image_alts[loop.index0] }}">
{% endfor %}

{% for video in post.videos %}
  <video controls playsinline poster="{{ post.og_image }}" src="{{ video }}"></video>
{% endfor %}
```

`image_alts` is positional: `image_alts[i]` describes `images[i]`. Images posted
without a description keep a blank entry rather than being skipped, which is
what holds the indexes together. The key is omitted entirely when no image in
the post has alt text, so guard with `post.image_alts` if your theme cannot take
an undefined value.

The poster frame is downloaded and attached, but deliberately not listed in
`images` — a still sitting above the player it belongs to reads as a duplicate.
It goes to `og_image`, which is both the post's natural preview image and, as
above, the player's poster.

The slug is derived from the post's leading words, falling back to the record
key for posts with no text (an image on its own) or whose text is mostly
non-Latin, since bckt slugs are ASCII only. Override it with `--slug`.

## Scope

**One post.** Parents, replies, and quoted posts are not followed — importing
the URL you give it imports exactly that post. A thread comes in as separate
notes if you run the tool on each of its posts.

**Read-only and unauthenticated.** Posts are read from the public AppView
(`public.api.bsky.app`), so no credentials are stored or needed. Posts from
accounts that have disabled logged-out visibility cannot be fetched; use
`--appview` to point at a host that can serve them.

**Video comes from the author's PDS, not the AppView.** The AppView only serves
transcoded HLS segments, so the original upload is fetched with
`com.atproto.sync.getBlob` from the PDS named in the author's DID document
(resolved through `plc.directory` for `did:plc:`, or `/.well-known/did.json` for
`did:web:`). There is no size limit: a video is downloaded whole, however large,
as long as it arrives within 30 minutes.
If the author's repository has moved or the blob is gone, the import fails
rather than silently keeping only the poster frame.

## Text handling

Bluesky post text is plain text with separate richtext *facets*; bckt renders
Markdown. Converting between them is not a no-op:

- **Facets are byte ranges.** Links and mentions are restored from facet offsets
  rather than guessed from the text, so a link displayed as `example.com/a-…`
  still points at the full URL. Facets that are out of range or that split a
  UTF-8 character are ignored rather than trusted.
- **Newlines are preserved.** bckt renders with `hardbreaks = false`, so single
  newlines would otherwise collapse into spaces. They become explicit hard
  breaks; blank lines stay paragraph breaks.
- **The text is escaped.** bckt renders with `unsafe = true` and is designed for
  content you trust. A post you import is written by someone else, so Markdown
  and HTML metacharacters are escaped — a post containing `<script>` or `*text*`
  lands on your site as literal characters, not as markup.

When a post has a link card and its text ends with a link to the same URL —
the usual shape of a link post — only one of the two links is kept. If text leads
into the link on the same line, as in `→ example.com`, the card's title takes
the link's place there. Otherwise the link in the text is dropped and the card
follows as its own paragraph.

## Building on bckt

at2bckt writes posts through bckt's own `post` module rather than
reimplementing the format:

```toml
bckt = { version = "0.8", default-features = false }
```

`default-features = false` drops bckt's render pipeline, so this pulls in 9
crates instead of 170. Slug derivation, front matter, date parsing, and the
post directory layout all come from bckt itself and cannot drift from it.

One gap: bckt's `FrontMatter` has no escape hatch for custom keys, so
`atproto_did`, `atproto_rkey`, and `atproto_uri` are spliced in before the
closing delimiter. An `extra` field on `FrontMatter` would remove the need for
that.

## License

MIT
