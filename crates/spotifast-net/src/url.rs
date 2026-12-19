//! URL parsing and percent/form encoding.

use std::fmt;

use crate::NetError;

fn url_err(msg: impl Into<String>) -> NetError {
    NetError::Url(msg.into())
}

/// A parsed absolute URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    /// Lower-case scheme, e.g. `https`.
    pub scheme: String,
    /// Lower-case host (IPv6 literals without brackets).
    pub host: String,
    /// Explicit port, if any.
    pub port: Option<u16>,
    /// Path, always starting with `/`.
    pub path: String,
    /// Query string without the leading `?`.
    pub query: Option<String>,
    /// Fragment without the leading `#`.
    pub fragment: Option<String>,
    /// Userinfo (`user:pass`) if present in the authority.
    pub userinfo: Option<String>,
}

impl Url {
    /// Parses an absolute URL such as `https://apresolve.spotify.com/?type=accesspoint`.
    pub fn parse(input: &str) -> Result<Url, NetError> {
        let input = input.trim();
        let (scheme, rest) = input
            .split_once("://")
            .ok_or_else(|| url_err("missing scheme separator '://'"))?;
        if scheme.is_empty()
            || !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            || !scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        {
            return Err(url_err(format!("invalid scheme '{scheme}'")));
        }
        let scheme = scheme.to_ascii_lowercase();

        let (rest, fragment) = match rest.split_once('#') {
            Some((head, frag)) => (head, Some(frag.to_string())),
            None => (rest, None),
        };
        let (rest, query) = match rest.split_once('?') {
            Some((head, q)) => (head, Some(q.to_string())),
            None => (rest, None),
        };
        let (authority, path) = match rest.find('/') {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(url_err("empty authority"));
        }
        let (userinfo, authority) = match authority.rsplit_once('@') {
            Some((user, host)) => (Some(user.to_string()), host),
            None => (None, authority),
        };

        let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
            let end = rest
                .find(']')
                .ok_or_else(|| url_err("unterminated IPv6 literal"))?;
            let host = &rest[..end];
            let tail = &rest[end + 1..];
            let port = match tail.strip_prefix(':') {
                Some(p) => Some(parse_port(p)?),
                None if tail.is_empty() => None,
                None => return Err(url_err("garbage after IPv6 literal")),
            };
            (host.to_string(), port)
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            (host.to_string(), Some(parse_port(port)?))
        } else {
            (authority.to_string(), None)
        };
        if host.is_empty() {
            return Err(url_err("empty host"));
        }
        let path = if path.is_empty() {
            "/".to_string()
        } else {
            path.to_string()
        };
        Ok(Url {
            scheme,
            host: host.to_ascii_lowercase(),
            port,
            path,
            query,
            fragment,
            userinfo,
        })
    }

    /// Port used for connections, falling back to the scheme default.
    pub fn effective_port(&self) -> u16 {
        self.port.unwrap_or(match self.scheme.as_str() {
            "https" => 443,
            "http" => 80,
            _ => 0,
        })
    }

    /// `host:port` pair for connecting.
    pub fn host_port(&self) -> (String, u16) {
        (self.host.clone(), self.effective_port())
    }

    /// Value for the HTTP request line (`/path?query`).
    pub fn request_target(&self) -> String {
        match &self.query {
            Some(q) => format!("{}?{q}", self.path),
            None => self.path.clone(),
        }
    }

    /// Value for the HTTP `Host` header.
    pub fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        match self.port {
            Some(port) => format!("{host}:{port}"),
            None => host,
        }
    }

    /// Resolves a (possibly relative) reference against this base URL.
    pub fn join(&self, reference: &str) -> Result<Url, NetError> {
        let reference = reference.trim();
        if reference.contains("://") {
            return Url::parse(reference);
        }
        if let Some(rest) = reference.strip_prefix("//") {
            return Url::parse(&format!("{}://{}", self.scheme, rest));
        }
        let base_origin = format!("{}://{}", self.scheme, self.host_header());
        if reference.starts_with('/') {
            return Url::parse(&format!("{base_origin}{reference}"));
        }
        if reference.starts_with('?') {
            return Url::parse(&format!("{base_origin}{}{}", self.path, reference));
        }
        if let Some(fragment) = reference.strip_prefix('#') {
            return Url::parse(&format!(
                "{base_origin}{}{}#{fragment}",
                self.path,
                match &self.query {
                    Some(q) => format!("?{q}"),
                    None => String::new(),
                }
            ));
        }
        if reference.is_empty() {
            return Ok(self.clone());
        }
        let dir = match self.path.rfind('/') {
            Some(idx) => &self.path[..=idx],
            None => "/",
        };
        Url::parse(&format!("{base_origin}{dir}{reference}"))
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.scheme, self.host_header())?;
        if let Some(q) = &self.query {
            write!(f, "{}?{}", self.path, q)?;
        } else {
            write!(f, "{}", self.path)?;
        }
        if let Some(frag) = &self.fragment {
            write!(f, "#{frag}")?;
        }
        Ok(())
    }
}

fn parse_port(text: &str) -> Result<u16, NetError> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(url_err(format!("invalid port '{text}'")));
    }
    text.parse::<u16>()
        .map_err(|_| url_err(format!("port out of range '{text}'")))
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set.
pub fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Decodes `%XX` escapes, requiring the result to be valid UTF-8.
pub fn percent_decode(text: &str) -> Result<String, NetError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err(url_err("truncated percent escape"));
            }
            let hi = hex_value(bytes[idx + 1]).ok_or_else(|| url_err("invalid percent escape"))?;
            let lo = hex_value(bytes[idx + 2]).ok_or_else(|| url_err("invalid percent escape"))?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|_| url_err("percent-decoded bytes are not valid UTF-8"))
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn form_encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                out.push(char::from(b));
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Encodes key/value pairs as `application/x-www-form-urlencoded`.
pub fn form_urlencode(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (key, value)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&form_encode_component(key));
        out.push('=');
        out.push_str(&form_encode_component(value));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_https_url() {
        let url = Url::parse("https://apresolve.spotify.com/?type=accesspoint").unwrap();
        assert_eq!(url.scheme, "https");
        assert_eq!(url.host, "apresolve.spotify.com");
        assert_eq!(url.port, None);
        assert_eq!(url.effective_port(), 443);
        assert_eq!(url.path, "/");
        assert_eq!(url.query.as_deref(), Some("type=accesspoint"));
        assert_eq!(url.request_target(), "/?type=accesspoint");
        assert_eq!(
            url.to_string(),
            "https://apresolve.spotify.com/?type=accesspoint"
        );
    }

    #[test]
    fn parses_explicit_port_and_path() {
        let url = Url::parse("http://127.0.0.1:8080/callback?code=x#frag").unwrap();
        assert_eq!(url.host, "127.0.0.1");
        assert_eq!(url.port, Some(8080));
        assert_eq!(url.path, "/callback");
        assert_eq!(url.query.as_deref(), Some("code=x"));
        assert_eq!(url.fragment.as_deref(), Some("frag"));
        assert_eq!(url.host_header(), "127.0.0.1:8080");
    }

    #[test]
    fn parses_ipv6_literal() {
        let url = Url::parse("http://[::1]:9000/x").unwrap();
        assert_eq!(url.host, "::1");
        assert_eq!(url.port, Some(9000));
        assert_eq!(url.host_header(), "[::1]:9000");
        assert_eq!(url.to_string(), "http://[::1]:9000/x");
    }

    #[test]
    fn rejects_invalid_urls() {
        assert!(Url::parse("no-scheme").is_err());
        assert!(Url::parse("https://").is_err());
        assert!(Url::parse("https://host:notaport/").is_err());
        assert!(Url::parse("://host").is_err());
    }

    #[test]
    fn joins_relative_references() {
        let base = Url::parse("https://api.spotify.com/v1/me/tracks").unwrap();
        assert_eq!(
            base.join("/v1/search?q=x").unwrap().to_string(),
            "https://api.spotify.com/v1/search?q=x"
        );
        assert_eq!(
            base.join("next?offset=50").unwrap().to_string(),
            "https://api.spotify.com/v1/me/next?offset=50"
        );
        assert_eq!(
            base.join("https://accounts.spotify.com/api/token")
                .unwrap()
                .to_string(),
            "https://accounts.spotify.com/api/token"
        );
        assert_eq!(
            base.join("//cdn.example.com/file").unwrap().to_string(),
            "https://cdn.example.com/file"
        );
    }

    #[test]
    fn percent_roundtrip() {
        let original = "a b/c?d=e&f#g ♫";
        let encoded = percent_encode(original);
        assert!(!encoded.contains(' '));
        assert_eq!(percent_decode(&encoded).unwrap(), original);
        assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
    }

    #[test]
    fn percent_decode_rejects_bad_input() {
        assert!(percent_decode("%2").is_err());
        assert!(percent_decode("%zz").is_err());
        assert!(percent_decode("%ff").is_err()); // not valid UTF-8
    }

    #[test]
    fn form_encoding() {
        assert_eq!(
            form_urlencode(&[
                ("grant_type", "authorization_code"),
                ("code", "a b+c"),
                ("redirect_uri", "http://127.0.0.1:8080/callback"),
            ]),
            "grant_type=authorization_code&code=a+b%2Bc&redirect_uri=http%3A%2F%2F127.0.0.1%3A8080%2Fcallback"
        );
    }
}
