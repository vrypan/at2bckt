use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::uri::PostRef;

/// Public, unauthenticated AppView. Serves any post that is visible when
/// logged out, which is every post except those from accounts that have opted
/// out of logged-out visibility.
const DEFAULT_APPVIEW: &str = "https://public.api.bsky.app";

/// Directory used to resolve `did:plc:` identifiers to their DID document.
const PLC_DIRECTORY: &str = "https://plc.directory";

/// No cap on blob size: videos routinely run to tens of megabytes and the
/// user decides what is worth downloading. ureq needs an explicit ceiling, so
/// the limit is raised out of the way rather than removed.
const MAX_BLOB_BYTES: u64 = u64::MAX;

/// How long a server may take to accept a connection or start responding.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound for one download. Generous, because videos have no size limit,
/// but it keeps a connection that stalls halfway from hanging forever.
const BODY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct Client {
    appview: String,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(appview: Option<String>) -> Self {
        Self::with_timeouts(appview, RESPONSE_TIMEOUT, BODY_TIMEOUT)
    }

    fn with_timeouts(appview: Option<String>, response: Duration, body: Duration) -> Self {
        // Non-2xx responses are handled inline so the XRPC error body can be
        // surfaced; ureq would otherwise collapse them to "http status: 400".
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_resolve(Some(response))
            .timeout_connect(Some(response))
            .timeout_recv_response(Some(response))
            .timeout_recv_body(Some(body))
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

    /// Finds the PDS that hosts a DID's repository and blobs.
    ///
    /// The AppView only ever hands out transcoded HLS for videos, so the
    /// original upload has to come from the author's own PDS.
    pub fn resolve_pds(&self, did: &str) -> Result<String> {
        let url = did_doc_url(did)?;
        let doc: DidDocument = self.get_json(&url, &format!("resolving PDS for {}", did))?;

        doc.service
            .into_iter()
            .find(|service| {
                service.id.ends_with("#atproto_pds") || service.kind == "AtprotoPersonalDataServer"
            })
            .map(|service| service.endpoint.trim_end_matches('/').to_string())
            .with_context(|| format!("DID document for {} lists no PDS", did))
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

/// URL of the DID document for a `did:plc:` or `did:web:` identifier.
fn did_doc_url(did: &str) -> Result<String> {
    if let Some(rest) = did.strip_prefix("did:plc:") {
        if rest.is_empty() {
            bail!("malformed DID '{}'", did);
        }
        return Ok(format!("{}/{}", PLC_DIRECTORY, did));
    }

    if let Some(rest) = did.strip_prefix("did:web:") {
        // did:web encodes path segments as colons; a bare host means the
        // document sits under /.well-known/.
        let mut parts = rest.split(':').map(percent_decode);
        let host = parts.next().filter(|h| !h.is_empty());
        let Some(host) = host else {
            bail!("malformed DID '{}'", did);
        };
        let path: Vec<String> = parts.collect();
        if path.is_empty() {
            return Ok(format!("https://{}/.well-known/did.json", host));
        }
        return Ok(format!("https://{}/{}/did.json", host, path.join("/")));
    }

    bail!("unsupported DID method in '{}'", did)
}

/// URL that serves a blob straight from the repository that holds it.
pub fn blob_url(pds: &str, did: &str, cid: &str) -> String {
    format!(
        "{}/xrpc/com.atproto.sync.getBlob?did={}&cid={}",
        pds.trim_end_matches('/'),
        urlencode(did),
        urlencode(cid)
    )
}

/// Minimal percent-decoding for the `%3A` that did:web uses for ports.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && let Some(hex) = value.get(idx + 1..idx + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
struct DidDocument {
    #[serde(default)]
    service: Vec<DidService>,
}

#[derive(Debug, Deserialize)]
struct DidService {
    #[serde(default)]
    id: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(rename = "serviceEndpoint")]
    endpoint: String,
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
        /// CID of the uploaded blob, which is what `getBlob` needs. The
        /// `playlist` URL alongside it only serves transcoded HLS segments.
        cid: Option<String>,
        thumbnail: Option<String>,
        alt: Option<String>,
    },
    #[serde(rename = "app.bsky.embed.external#view")]
    External { external: ExternalView },
    #[serde(rename = "app.bsky.embed.recordWithMedia#view")]
    RecordWithMedia { media: Box<Embed> },
    /// A quoted post. Deliberately not followed.
    #[serde(rename = "app.bsky.embed.record#view")]
    Record {},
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
    fn parses_video_embed_with_blob_cid() {
        let json = r#"{
            "$type": "app.bsky.embed.video#view",
            "cid": "bafkreivideo",
            "playlist": "https://video.bsky.app/watch/did/bafkreivideo/playlist.m3u8",
            "thumbnail": "https://video.bsky.app/watch/did/bafkreivideo/thumbnail.jpg"
        }"#;
        match serde_json::from_str::<Embed>(json).unwrap() {
            Embed::Video { cid, thumbnail, .. } => {
                assert_eq!(cid.as_deref(), Some("bafkreivideo"));
                assert!(thumbnail.is_some());
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn did_doc_url_covers_plc_and_web() {
        assert_eq!(
            did_doc_url("did:plc:abc").unwrap(),
            "https://plc.directory/did:plc:abc"
        );
        assert_eq!(
            did_doc_url("did:web:example.com").unwrap(),
            "https://example.com/.well-known/did.json"
        );
        assert_eq!(
            did_doc_url("did:web:example.com:user:alice").unwrap(),
            "https://example.com/user/alice/did.json"
        );
        assert!(did_doc_url("did:key:zabc").is_err());
    }

    #[test]
    fn blob_url_escapes_the_did() {
        assert_eq!(
            blob_url("https://pds.example/", "did:plc:abc", "bafkrei"),
            "https://pds.example/xrpc/com.atproto.sync.getBlob?did=did%3Aplc%3Aabc&cid=bafkrei"
        );
    }

    #[test]
    fn did_document_yields_the_pds_endpoint() {
        let doc: DidDocument = serde_json::from_str(
            r##"{"service": [
                {"id": "#atproto_pds", "type": "AtprotoPersonalDataServer",
                 "serviceEndpoint": "https://inkcap.example/"}
            ]}"##,
        )
        .unwrap();
        assert_eq!(doc.service[0].endpoint, "https://inkcap.example/");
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
        let json = r#"{"$type": "app.bsky.embed.somethingNew#view", "x": {}}"#;
        assert!(matches!(
            serde_json::from_str::<Embed>(json).unwrap(),
            Embed::Other
        ));
        let json = r#"{"$type": "app.bsky.embed.record#view", "record": {}}"#;
        assert!(matches!(
            serde_json::from_str::<Embed>(json).unwrap(),
            Embed::Record {}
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

    #[test]
    fn stalled_servers_time_out() {
        use std::io::{Read, Write};

        // One server never answers; the other stops halfway through the body.
        for reply in ["", "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc"] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/", listener.local_addr().unwrap());
            let (done, wait) = std::sync::mpsc::channel::<()>();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = stream.read(&mut [0; 1024]);
                stream.write_all(reply.as_bytes()).unwrap();
                let _ = wait.recv_timeout(Duration::from_secs(10));
            });

            let short = Duration::from_millis(200);
            let started = std::time::Instant::now();
            let client = Client::with_timeouts(None, short, short);
            assert!(client.fetch_blob(&url).is_err());
            assert!(started.elapsed() < Duration::from_secs(5));
            drop(done);
            server.join().unwrap();
        }
    }

    #[test]
    fn percent_decode_handles_malformed_and_multibyte_input() {
        assert_eq!(percent_decode("localhost%3A8080"), "localhost:8080");
        assert_eq!(percent_decode("%aé"), "%aé");
        assert_eq!(percent_decode("%C3%A9"), "é");
        assert_eq!(percent_decode("a%3"), "a%3");
    }
}
