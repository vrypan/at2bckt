use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::uri::PostRef;

/// Public, unauthenticated AppView. Serves any post that is visible when
/// logged out, which is every post except those from accounts that have opted
/// out of logged-out visibility.
const DEFAULT_APPVIEW: &str = "https://public.api.bsky.app";

/// Blobs larger than this are refused rather than streamed into memory.
const MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

pub struct Client {
    appview: String,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(appview: Option<String>) -> Self {
        // Non-2xx responses are handled inline so the XRPC error body can be
        // surfaced; ureq would otherwise collapse them to "http status: 400".
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();

        Self {
            appview: appview.unwrap_or_else(|| DEFAULT_APPVIEW.to_string()),
            agent,
        }
    }

    /// Performs a GET, turning an XRPC error response into a readable message.
    fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str, what: &str) -> Result<T> {
        let mut response = self
            .agent
            .get(url)
            .call()
            .with_context(|| format!("{} failed", what))?;

        let status = response.status();
        let body = response
            .body_mut()
            .read_to_string()
            .with_context(|| format!("{}: could not read response", what))?;

        if !status.is_success() {
            if let Ok(err) = serde_json::from_str::<XrpcError>(&body) {
                bail!("{}: {}", what, err.message.unwrap_or(err.error));
            }
            bail!("{}: HTTP {}", what, status.as_u16());
        }

        serde_json::from_str(&body).with_context(|| format!("{}: malformed response", what))
    }

    /// Resolves a handle to a DID. DIDs are returned untouched.
    pub fn resolve_authority(&self, post: &PostRef) -> Result<String> {
        if post.is_did() {
            return Ok(post.authority.clone());
        }

        let url = format!(
            "{}/xrpc/com.atproto.identity.resolveHandle?handle={}",
            self.appview,
            urlencode(&post.authority)
        );
        let resolved: ResolveHandle =
            self.get_json(&url, &format!("resolving handle '{}'", post.authority))?;

        Ok(resolved.did)
    }

    /// Fetches a single post record view.
    pub fn get_post(&self, at_uri: &str) -> Result<PostView> {
        let url = format!(
            "{}/xrpc/app.bsky.feed.getPostThread?uri={}&depth=0&parentHeight=0",
            self.appview,
            urlencode(at_uri)
        );

        let thread: ThreadResponse = self.get_json(&url, &format!("fetching {}", at_uri))?;

        match thread.thread.kind.as_deref() {
            Some("app.bsky.feed.defs#notFoundPost") => {
                bail!("post {} does not exist (or was deleted)", at_uri)
            }
            Some("app.bsky.feed.defs#blockedPost") => {
                bail!("post {} is blocked", at_uri)
            }
            _ => {}
        }

        thread
            .thread
            .post
            .with_context(|| format!("response for {} contained no post", at_uri))
    }

    /// Asks the CDN what it would serve, without downloading the body. Used by
    /// `--dry-run` so the reported file names match a real import: the CDN
    /// often serves WebP from a URL that ends in `@jpeg`.
    pub fn probe_content_type(&self, url: &str) -> Option<String> {
        let response = self.agent.head(url).call().ok()?;
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_string())
    }

    /// Downloads a blob (image or thumbnail) and returns its bytes plus the
    /// server-reported content type.
    pub fn fetch_blob(&self, url: &str) -> Result<(Vec<u8>, Option<String>)> {
        let mut response = self
            .agent
            .get(url)
            .call()
            .with_context(|| format!("failed to download {}", url))?;

        if !response.status().is_success() {
            bail!("failed to download {}: HTTP {}", url, response.status());
        }

        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_string());

        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_BLOB_BYTES)
            .read_to_vec()
            .with_context(|| format!("failed to read body of {}", url))?;

        Ok((bytes, content_type))
    }
}

fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

#[derive(Debug, Deserialize)]
struct XrpcError {
    error: String,
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResolveHandle {
    did: String,
}

#[derive(Debug, Deserialize)]
struct ThreadResponse {
    thread: ThreadNode,
}

#[derive(Debug, Deserialize)]
struct ThreadNode {
    #[serde(rename = "$type")]
    kind: Option<String>,
    post: Option<PostView>,
}

#[derive(Debug, Deserialize)]
pub struct PostView {
    /// Canonical `at://<did>/app.bsky.feed.post/<rkey>` as reported by the API.
    pub uri: String,
    pub author: Author,
    pub record: Record,
    pub embed: Option<Embed>,
}

#[derive(Debug, Deserialize)]
pub struct Author {
    pub handle: String,
}

#[derive(Debug, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub text: String,
    #[serde(rename = "createdAt")]
    pub created_at: Option<String>,
    #[serde(default)]
    pub facets: Vec<Facet>,
    #[serde(default)]
    pub langs: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Facet {
    pub index: ByteSlice,
    #[serde(default)]
    pub features: Vec<FacetFeature>,
}

impl Facet {
    /// Facets may carry several features; the first recognised one wins.
    pub fn primary_feature(&self) -> Option<&FacetFeature> {
        self.features
            .iter()
            .find(|f| !matches!(f, FacetFeature::Unknown))
    }
}

#[derive(Debug, Deserialize)]
pub struct ByteSlice {
    #[serde(rename = "byteStart")]
    pub byte_start: usize,
    #[serde(rename = "byteEnd")]
    pub byte_end: usize,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "$type")]
pub enum FacetFeature {
    #[serde(rename = "app.bsky.richtext.facet#link")]
    Link { uri: String },
    #[serde(rename = "app.bsky.richtext.facet#mention")]
    Mention { did: String },
    #[serde(rename = "app.bsky.richtext.facet#tag")]
    Tag { tag: String },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "$type")]
pub enum Embed {
    #[serde(rename = "app.bsky.embed.images#view")]
    Images { images: Vec<ImageView> },
    #[serde(rename = "app.bsky.embed.video#view")]
    Video {
        thumbnail: Option<String>,
        alt: Option<String>,
    },
    #[serde(rename = "app.bsky.embed.external#view")]
    External { external: ExternalView },
    #[serde(rename = "app.bsky.embed.recordWithMedia#view")]
    RecordWithMedia { media: Box<Embed> },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub struct ImageView {
    pub fullsize: String,
    #[serde(default)]
    pub alt: String,
}

#[derive(Debug, Deserialize)]
pub struct ExternalView {
    pub uri: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub thumb: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urlencode_escapes_at_uri() {
        assert_eq!(
            urlencode("at://did:plc:abc/app.bsky.feed.post/3k2"),
            "at%3A%2F%2Fdid%3Aplc%3Aabc%2Fapp.bsky.feed.post%2F3k2"
        );
    }

    #[test]
    fn parses_images_embed() {
        let json = r#"{
            "$type": "app.bsky.embed.images#view",
            "images": [{"fullsize": "https://cdn/img.jpg", "alt": "a cat"}]
        }"#;
        match serde_json::from_str::<Embed>(json).unwrap() {
            Embed::Images { images } => {
                assert_eq!(images[0].fullsize, "https://cdn/img.jpg");
                assert_eq!(images[0].alt, "a cat");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn parses_record_with_media_embed() {
        let json = r#"{
            "$type": "app.bsky.embed.recordWithMedia#view",
            "record": {"$type": "app.bsky.embed.record#view"},
            "media": {
                "$type": "app.bsky.embed.images#view",
                "images": [{"fullsize": "https://cdn/img.jpg", "alt": ""}]
            }
        }"#;
        match serde_json::from_str::<Embed>(json).unwrap() {
            Embed::RecordWithMedia { media } => {
                assert!(matches!(*media, Embed::Images { .. }));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn unknown_embeds_do_not_fail_parsing() {
        let json = r#"{"$type": "app.bsky.embed.record#view", "record": {}}"#;
        assert!(matches!(
            serde_json::from_str::<Embed>(json).unwrap(),
            Embed::Other
        ));
    }

    #[test]
    fn unknown_facet_features_are_tolerated() {
        let json = r#"{
            "index": {"byteStart": 0, "byteEnd": 3},
            "features": [{"$type": "app.bsky.richtext.facet#somethingNew"}]
        }"#;
        let facet: Facet = serde_json::from_str(json).unwrap();
        assert!(facet.primary_feature().is_none());
    }

    #[test]
    fn record_tolerates_missing_optional_fields() {
        let record: Record = serde_json::from_str(r#"{"text": "hi"}"#).unwrap();
        assert_eq!(record.text, "hi");
        assert!(record.facets.is_empty());
        assert!(record.created_at.is_none());
    }
}
