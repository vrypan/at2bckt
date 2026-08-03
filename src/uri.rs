use anyhow::{Result, bail};

/// A reference to a single `app.bsky.feed.post` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostRef {
    /// A DID or a handle. Resolved to a DID before the record is fetched.
    pub authority: String,
    /// The record key, typically a TID.
    pub rkey: String,
}

impl PostRef {
    pub fn at_uri(&self) -> String {
        format!("at://{}/app.bsky.feed.post/{}", self.authority, self.rkey)
    }

    pub fn is_did(&self) -> bool {
        self.authority.starts_with("did:")
    }
}

/// Parses either an `at://` URI or a web profile URL into a post reference.
///
/// Any host is accepted for the web form, so alternative front ends
/// (`deer.social`, self-hosted app views) work the same as `bsky.app`.
pub fn parse(input: &str) -> Result<PostRef> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("empty post URL");
    }

    if let Some(rest) = trimmed.strip_prefix("at://") {
        return parse_at_uri(rest, trimmed);
    }

    parse_web_url(trimmed)
}

fn parse_at_uri(rest: &str, original: &str) -> Result<PostRef> {
    let parts: Vec<&str> = rest.split('/').collect();
    if parts.len() != 3 {
        bail!(
            "'{}' is not a post AT-URI (expected at://<did-or-handle>/app.bsky.feed.post/<rkey>)",
            original
        );
    }
    if parts[1] != "app.bsky.feed.post" {
        bail!(
            "'{}' points at collection '{}', not app.bsky.feed.post",
            original,
            parts[1]
        );
    }
    build(parts[0], parts[2], original)
}

fn parse_web_url(input: &str) -> Result<PostRef> {
    let after_scheme = input
        .strip_prefix("https://")
        .or_else(|| input.strip_prefix("http://"))
        .unwrap_or(input);

    let mut segments = after_scheme.split('/');
    let host = segments.next().unwrap_or_default();
    if host.is_empty() || !host.contains('.') {
        bail!("'{}' is not a recognised post URL", input);
    }

    let path: Vec<&str> = segments.filter(|s| !s.is_empty()).collect();
    // /profile/<handle-or-did>/post/<rkey>
    if path.len() == 4 && path[0] == "profile" && path[2] == "post" {
        return build(path[1], path[3], input);
    }

    bail!(
        "'{}' is not a post URL (expected https://<host>/profile/<handle>/post/<rkey>)",
        input
    );
}

fn build(authority: &str, rkey: &str, original: &str) -> Result<PostRef> {
    let authority = strip_query(authority);
    let rkey = strip_query(rkey);

    if authority.is_empty() {
        bail!("'{}' has no author", original);
    }
    if rkey.is_empty() {
        bail!("'{}' has no record key", original);
    }
    if !rkey
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' || c == '~')
    {
        bail!("record key '{}' contains unexpected characters", rkey);
    }

    Ok(PostRef {
        authority: authority.to_string(),
        rkey: rkey.to_string(),
    })
}

fn strip_query(value: &str) -> &str {
    value
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bsky_app_url() {
        let parsed = parse("https://bsky.app/profile/vrypan.net/post/3k2abcxyz").unwrap();
        assert_eq!(parsed.authority, "vrypan.net");
        assert_eq!(parsed.rkey, "3k2abcxyz");
        assert!(!parsed.is_did());
    }

    #[test]
    fn parses_url_with_did_authority() {
        let parsed = parse("https://bsky.app/profile/did:plc:abc123/post/3k2abcxyz").unwrap();
        assert_eq!(parsed.authority, "did:plc:abc123");
        assert!(parsed.is_did());
        assert_eq!(
            parsed.at_uri(),
            "at://did:plc:abc123/app.bsky.feed.post/3k2abcxyz"
        );
    }

    #[test]
    fn parses_at_uri() {
        let parsed = parse("at://did:plc:abc123/app.bsky.feed.post/3k2abcxyz").unwrap();
        assert_eq!(parsed.authority, "did:plc:abc123");
        assert_eq!(parsed.rkey, "3k2abcxyz");
    }

    #[test]
    fn accepts_alternative_front_ends() {
        let parsed = parse("https://deer.social/profile/vrypan.net/post/3k2abcxyz").unwrap();
        assert_eq!(parsed.rkey, "3k2abcxyz");
    }

    #[test]
    fn ignores_query_and_fragment() {
        let parsed = parse("https://bsky.app/profile/vrypan.net/post/3k2abcxyz?ref=x").unwrap();
        assert_eq!(parsed.rkey, "3k2abcxyz");
    }

    #[test]
    fn rejects_non_post_collection() {
        let err = parse("at://did:plc:abc/app.bsky.actor.profile/self").unwrap_err();
        assert!(err.to_string().contains("app.bsky.feed.post"), "{err}");
    }

    #[test]
    fn rejects_profile_url_without_post() {
        assert!(parse("https://bsky.app/profile/vrypan.net").is_err());
    }

    #[test]
    fn rejects_empty_and_garbage() {
        assert!(parse("").is_err());
        assert!(parse("not a url").is_err());
    }
}
