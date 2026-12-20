//! HTTP/1.1 client with a thread-safe persistent keep-alive connection pool.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::tls13::{TlsConfig, TlsStream};
use crate::url::Url;
use crate::NetError;

/// Default per-operation timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 5;
const MAX_BODY: usize = 64 * 1024 * 1024;
const IDLE_CONN_TTL: Duration = Duration::from_secs(60);
const MAX_IDLE_PER_KEY: usize = 4;

fn http_err(msg: impl Into<String>) -> NetError {
    NetError::Http(msg.into())
}

/// HTTP request methods supported by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
    Head,
}

impl Method {
    /// Canonical name used on the request line.
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Head => "HEAD",
        }
    }

    /// Whether replaying the request on a fresh connection is safe: a stale
    /// pooled socket may already have delivered a POST to the server.
    fn is_idempotent(self) -> bool {
        matches!(
            self,
            Method::Get | Method::Put | Method::Delete | Method::Head
        )
    }
}

/// An outgoing HTTP request.
#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Per-request response body cap; `None` uses [`MAX_BODY`].
    pub max_body_bytes: Option<usize>,
    /// Reject redirects that leave HTTPS.
    pub https_only_redirects: bool,
}

impl HttpRequest {
    /// Creates a request with no headers or body.
    pub fn new(method: Method, url: impl Into<String>) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Vec::new(),
            body: Vec::new(),
            max_body_bytes: None,
            https_only_redirects: false,
        }
    }

    /// Caps the response body for this request; a longer body fails while
    /// being read instead of being buffered in full.
    pub fn max_body_bytes(mut self, max: usize) -> Self {
        self.max_body_bytes = Some(max);
        self
    }

    /// Refuses any redirect whose target is not HTTPS.
    pub fn https_only_redirects(mut self, enabled: bool) -> Self {
        self.https_only_redirects = enabled;
        self
    }

    /// Adds a header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Sets the request body.
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }
}

/// A received HTTP response.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// First header with a case-insensitive name match.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// Body interpreted as UTF-8 text.
    pub fn text(&self) -> Result<&str, NetError> {
        std::str::from_utf8(&self.body)
            .map_err(|_| NetError::Http("response body is not valid UTF-8".into()))
    }
}

type PoolKey = (String, u16, bool);

/// Pool identity of a URL: host, port and whether the connection uses TLS.
fn pool_key(url: &Url) -> PoolKey {
    (
        url.host.clone(),
        url.effective_port(),
        url.scheme == "https",
    )
}

struct PooledConn {
    conn: Box<dyn Connection>,
    last_used: Instant,
}

trait Connection: Read + Write + Send {
    fn set_timeouts(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl Connection for TcpStream {
    fn set_timeouts(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.set_read_timeout(timeout)?;
        self.set_write_timeout(timeout)
    }
}

impl Connection for TlsStream {
    fn set_timeouts(&self, timeout: Option<Duration>) -> io::Result<()> {
        TlsStream::set_timeouts(self, timeout, timeout)
    }
}

/// Thread-safe HTTP client with a persistent keep-alive pool.
pub struct HttpClient {
    pool: Arc<Mutex<HashMap<PoolKey, Vec<PooledConn>>>>,
    hits: Arc<AtomicU64>,
    misses: Arc<AtomicU64>,
    timeout: Duration,
}

impl Clone for HttpClient {
    fn clone(&self) -> Self {
        Self {
            pool: Arc::clone(&self.pool),
            hits: Arc::clone(&self.hits),
            misses: Arc::clone(&self.misses),
            timeout: self.timeout,
        }
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpClient {
    /// Creates a client with the default 15 s timeout.
    pub fn new() -> Self {
        Self::with_timeout(DEFAULT_TIMEOUT)
    }

    /// Creates a client with a custom per-operation timeout.
    pub fn with_timeout(timeout: Duration) -> Self {
        Self {
            pool: Arc::new(Mutex::new(HashMap::new())),
            hits: Arc::new(AtomicU64::new(0)),
            misses: Arc::new(AtomicU64::new(0)),
            timeout,
        }
    }

    /// Number of requests served by a pooled connection.
    pub fn pool_hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    /// Number of requests that had to open a new connection.
    pub fn pool_misses(&self) -> u64 {
        self.misses.load(Ordering::Relaxed)
    }

    /// Convenience GET.
    pub fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpResponse, NetError> {
        let mut request = HttpRequest::new(Method::Get, url);
        request.headers = headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        self.send(request)
    }

    /// GET with an inclusive byte range (`Range: bytes=start-end`).
    pub fn get_range(
        &self,
        url: &str,
        start: u64,
        end_inclusive: u64,
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse, NetError> {
        let mut request = HttpRequest::new(Method::Get, url);
        request.headers = headers
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        request.headers.push((
            "Range".to_string(),
            format!("bytes={start}-{end_inclusive}"),
        ));
        self.send(request)
    }

    /// Sends a request, following up to five redirects.
    pub fn send(&self, request: HttpRequest) -> Result<HttpResponse, NetError> {
        let HttpRequest {
            method,
            url,
            headers,
            body,
            max_body_bytes,
            https_only_redirects,
        } = request;
        let mut url = Url::parse(&url)?;
        let mut method = method;
        let mut headers = headers;
        let mut body = body;
        for _hop in 0..=MAX_REDIRECTS {
            let response = self.execute(method, &url, &headers, &body, max_body_bytes)?;
            if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                if let Some(location) = response.header("location").map(str::to_string) {
                    let next = redirect_target(&url, &location, https_only_redirects)?;
                    if matches!(response.status, 301..=303) && method != Method::Head {
                        method = Method::Get;
                        body.clear();
                        headers.retain(|(name, _)| {
                            !name.eq_ignore_ascii_case("content-type")
                                && !name.eq_ignore_ascii_case("content-length")
                        });
                    }
                    if next.host != url.host {
                        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("authorization"));
                    }
                    url = next;
                    continue;
                }
            }
            return Ok(response);
        }
        Err(http_err("too many redirects"))
    }

    fn execute(
        &self,
        method: Method,
        url: &Url,
        headers: &[(String, String)],
        body: &[u8],
        max_body_bytes: Option<usize>,
    ) -> Result<HttpResponse, NetError> {
        match url.scheme.as_str() {
            "https" | "http" => {}
            other => return Err(NetError::Url(format!("unsupported scheme '{other}'"))),
        }
        let key = pool_key(url);
        let pooled = self.take_pooled(&key);
        let reused = pooled.is_some();
        if reused {
            self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
            self.misses.fetch_add(1, Ordering::Relaxed);
        }
        match self.exchange(pooled, method, url, headers, body, max_body_bytes) {
            Ok((response, keep)) => {
                if let Some(conn) = keep {
                    self.recycle(key, conn);
                }
                Ok(response)
            }
            Err(first_err) => {
                if !reused || !method.is_idempotent() {
                    // A stale pooled socket may have delivered a non-idempotent
                    // request already; replaying it could duplicate the effect.
                    return Err(first_err);
                }
                // The pooled socket was stale: retry once on a fresh connection.
                let (response, keep) =
                    self.exchange(None, method, url, headers, body, max_body_bytes)?;
                if let Some(conn) = keep {
                    self.recycle(key, conn);
                }
                Ok(response)
            }
        }
    }

    fn take_pooled(&self, key: &PoolKey) -> Option<Box<dyn Connection>> {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        pool.get_mut(key).and_then(|list| {
            while let Some(entry) = list.pop() {
                if entry.last_used.elapsed() < IDLE_CONN_TTL {
                    return Some(entry.conn);
                }
            }
            None
        })
    }

    fn recycle(&self, key: PoolKey, conn: Box<dyn Connection>) {
        let mut pool = self
            .pool
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let list = pool.entry(key).or_default();
        list.retain(|entry| entry.last_used.elapsed() < IDLE_CONN_TTL);
        if list.len() < MAX_IDLE_PER_KEY {
            list.push(PooledConn {
                conn,
                last_used: Instant::now(),
            });
        }
    }

    fn exchange(
        &self,
        pooled: Option<Box<dyn Connection>>,
        method: Method,
        url: &Url,
        headers: &[(String, String)],
        body: &[u8],
        max_body_bytes: Option<usize>,
    ) -> Result<(HttpResponse, Option<Box<dyn Connection>>), NetError> {
        let mut conn = match pooled {
            Some(conn) => conn,
            None => self.open(&pool_key(url))?,
        };
        conn.set_timeouts(Some(self.timeout))
            .map_err(NetError::from)?;
        write_request(conn.as_mut(), method, url, headers, body)?;
        let (response, keep_alive) = read_response(conn.as_mut(), method, max_body_bytes)?;
        Ok((response, if keep_alive { Some(conn) } else { None }))
    }

    fn open(&self, key: &PoolKey) -> Result<Box<dyn Connection>, NetError> {
        let addrs = (key.0.as_str(), key.1).to_socket_addrs()?;
        let mut last_err = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, self.timeout) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    if key.2 {
                        let config = TlsConfig {
                            alpn: vec!["http/1.1".to_string()],
                            ..TlsConfig::default()
                        };
                        let tls = TlsStream::connect_with_stream(stream, &key.0, &config)?;
                        return Ok(Box::new(tls));
                    }
                    return Ok(Box::new(stream));
                }
                Err(err) => last_err = Some(NetError::from(err)),
            }
        }
        Err(last_err.unwrap_or_else(|| NetError::Io(format!("could not resolve {}", key.0))))
    }
}

/// Resolves a `Location` header, enforcing the HTTPS-only redirect policy.
fn redirect_target(current: &Url, location: &str, https_only: bool) -> Result<Url, NetError> {
    let next = current.join(location)?;
    if https_only && next.scheme != "https" {
        return Err(http_err(format!(
            "refusing redirect to non-https scheme '{}'",
            next.scheme
        )));
    }
    Ok(next)
}

fn write_request(
    conn: &mut dyn Connection,
    method: Method,
    url: &Url,
    extra: &[(String, String)],
    body: &[u8],
) -> Result<(), NetError> {
    let has = |name: &str| extra.iter().any(|(key, _)| key.eq_ignore_ascii_case(name));
    let mut head = format!("{} {} HTTP/1.1\r\n", method.as_str(), url.request_target());
    if !has("host") {
        head.push_str(&format!("Host: {}\r\n", url.host_header()));
    }
    if !has("user-agent") {
        head.push_str("User-Agent: Spotifast/0.1\r\n");
    }
    if !has("accept") {
        head.push_str("Accept: */*\r\n");
    }
    if !has("accept-encoding") {
        head.push_str("Accept-Encoding: gzip, deflate\r\n");
    }
    if !has("connection") {
        head.push_str("Connection: keep-alive\r\n");
    }
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let needs_length = !body.is_empty() || matches!(method, Method::Post | Method::Put);
    if needs_length && !has("content-length") {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    conn.write_all(head.as_bytes()).map_err(NetError::from)?;
    if !body.is_empty() {
        conn.write_all(body).map_err(NetError::from)?;
    }
    conn.flush().map_err(NetError::from)
}

fn read_line(conn: &mut dyn Connection) -> Result<String, NetError> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        conn.read_exact(&mut byte).map_err(NetError::from)?;
        match byte[0] {
            b'\n' => break,
            b'\r' => {}
            b => {
                line.push(b);
                if line.len() > 64 * 1024 {
                    return Err(http_err("header line too long"));
                }
            }
        }
    }
    String::from_utf8(line).map_err(|_| http_err("header line is not valid UTF-8"))
}

fn read_chunked(conn: &mut dyn Connection, limit: usize) -> Result<Vec<u8>, NetError> {
    let mut body = Vec::new();
    loop {
        let line = read_line(conn)?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| http_err(format!("invalid chunk size '{size_text}'")))?;
        if size == 0 {
            // Trailer section ends with an empty line.
            loop {
                if read_line(conn)?.is_empty() {
                    break;
                }
            }
            return Ok(body);
        }
        if size > limit.saturating_sub(body.len()) {
            return Err(http_err(format!(
                "response body exceeds the {limit} byte limit"
            )));
        }
        let start = body.len();
        body.resize(start + size, 0);
        conn.read_exact(&mut body[start..])
            .map_err(NetError::from)?;
        if !read_line(conn)?.is_empty() {
            return Err(http_err("missing CRLF after chunk"));
        }
    }
}

/// Appends the rest of `conn` to `body`, refusing to buffer past `limit`.
///
/// Used for close-delimited bodies: reading is incremental and stops as soon
/// as one read would cross the cap, so a hostile peer cannot exhaust memory by
/// never sending EOF.
fn read_body_to_end_bounded(
    conn: &mut dyn Connection,
    body: &mut Vec<u8>,
    limit: usize,
) -> Result<(), NetError> {
    let mut chunk = [0u8; 8 * 1024];
    loop {
        let read = conn.read(&mut chunk).map_err(NetError::from)?;
        if read == 0 {
            return Ok(());
        }
        if read > limit.saturating_sub(body.len()) {
            return Err(http_err(format!(
                "response body exceeds the {limit} byte limit"
            )));
        }
        body.extend_from_slice(&chunk[..read]);
    }
}

fn decode_content(response: &mut HttpResponse, limit: usize) -> Result<(), NetError> {
    let encoding = match response.header("content-encoding") {
        Some(value) if !response.body.is_empty() => value.to_ascii_lowercase(),
        _ => return Ok(()),
    };
    if encoding == "identity" || encoding.is_empty() {
        return Ok(());
    }
    // The decompressed output is capped by the same per-request limit as the
    // wire body: a compressed bomb cannot allocate past it.
    let decoded = if encoding.contains("gzip") {
        spotifast_codec::deflate::gunzip_limited(&response.body, limit)?
    } else if encoding.contains("deflate") {
        match spotifast_codec::deflate::inflate_zlib_limited(&response.body, limit) {
            Ok(data) => data,
            Err(_) => spotifast_codec::deflate::inflate_limited(&response.body, limit)?,
        }
    } else {
        return Ok(());
    };
    response.body = decoded;
    response.headers.retain(|(name, _)| {
        !name.eq_ignore_ascii_case("content-encoding")
            && !name.eq_ignore_ascii_case("content-length")
    });
    Ok(())
}

fn read_response(
    conn: &mut dyn Connection,
    method: Method,
    max_body_bytes: Option<usize>,
) -> Result<(HttpResponse, bool), NetError> {
    let limit = max_body_bytes.unwrap_or(MAX_BODY);
    loop {
        let status_line = read_line(conn)?;
        if status_line.is_empty() {
            return Err(http_err("empty status line"));
        }
        let mut parts = status_line.split_whitespace();
        let version = parts.next().unwrap_or("").to_string();
        if !version.starts_with("HTTP/") {
            return Err(http_err(format!("malformed status line '{status_line}'")));
        }
        let status: u16 = parts
            .next()
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| http_err("missing HTTP status code"))?;
        let mut headers = Vec::new();
        loop {
            let line = read_line(conn)?;
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_string(), value.trim().to_string()));
            }
        }
        if (100..200).contains(&status) && status != 101 {
            continue; // interim response, keep reading the final one
        }
        let header = |name: &str| {
            headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let no_body = method == Method::Head || status == 101 || status == 204 || status == 304;
        let (body, body_complete) = if no_body {
            (Vec::new(), true)
        } else if header("transfer-encoding")
            .map(|value| value.to_ascii_lowercase().contains("chunked"))
            .unwrap_or(false)
        {
            (read_chunked(conn, limit)?, true)
        } else if let Some(length) = header("content-length") {
            let length: usize = length
                .parse()
                .map_err(|_| http_err("invalid Content-Length"))?;
            if length > limit {
                return Err(http_err(format!(
                    "response body exceeds the {limit} byte limit"
                )));
            }
            let mut body = vec![0u8; length];
            conn.read_exact(&mut body).map_err(NetError::from)?;
            (body, true)
        } else {
            let mut body = Vec::new();
            read_body_to_end_bounded(conn, &mut body, limit)?;
            (body, false)
        };
        let connection_header = header("connection").map(|value| value.to_ascii_lowercase());
        let keep_alive = body_complete
            && match connection_header.as_deref() {
                Some(value) if value.contains("close") => false,
                Some(value) if value.contains("keep-alive") => true,
                _ => version == "HTTP/1.1",
            };
        let mut response = HttpResponse {
            status,
            headers,
            body,
        };
        decode_content(&mut response, limit)?;
        return Ok((response, keep_alive));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeConn {
        input: std::io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl FakeConn {
        fn new(input: &[u8]) -> Self {
            Self {
                input: std::io::Cursor::new(input.to_vec()),
                output: Vec::new(),
            }
        }
    }

    impl Read for FakeConn {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }

    impl Write for FakeConn {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Connection for FakeConn {
        fn set_timeouts(&self, _timeout: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn parses_chunked_response() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: text/plain\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n";
        let mut conn = FakeConn::new(raw);
        let (response, keep_alive) = read_response(&mut conn, Method::Get, None).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"Wikipedia");
        assert_eq!(response.header("content-type"), Some("text/plain"));
        assert!(keep_alive);
    }

    #[test]
    fn parses_content_length_and_connection_close() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";
        let mut conn = FakeConn::new(raw);
        let (response, keep_alive) = read_response(&mut conn, Method::Get, None).unwrap();
        assert_eq!(response.body, b"hello");
        assert!(!keep_alive);
        assert_eq!(response.text().unwrap(), "hello");
    }

    #[test]
    fn skips_interim_100_continue() {
        let raw =
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok";
        let mut conn = FakeConn::new(raw);
        let (response, _) = read_response(&mut conn, Method::Post, None).unwrap();
        assert_eq!(response.status, 201);
        assert_eq!(response.body, b"ok");
    }

    #[test]
    fn head_response_has_no_body() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n";
        let mut conn = FakeConn::new(raw);
        let (response, _) = read_response(&mut conn, Method::Head, None).unwrap();
        assert!(response.body.is_empty());
    }

    #[test]
    fn decodes_gzip_body() {
        use spotifast_crypto::crc32::crc32_ieee;
        let payload = b"compressed payload data";
        let mut gz = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0xff];
        gz.extend_from_slice(&spotifast_codec::deflate::deflate_store(payload));
        gz.extend_from_slice(&crc32_ieee(payload).to_le_bytes());
        gz.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            gz.len()
        )
        .into_bytes();
        raw.extend_from_slice(&gz);
        let mut conn = FakeConn::new(&raw);
        let (response, _) = read_response(&mut conn, Method::Get, None).unwrap();
        assert_eq!(response.body, payload);
        assert!(response.header("content-encoding").is_none());
    }

    #[test]
    fn gzip_expansion_is_capped_by_the_request_limit() {
        // Real compressed data: the wire body fits under the limit, but its
        // decompressed form does not, so inflation must stop at the cap.
        let gz: &[u8] = include_bytes!("../../spotifast-codec/tests/fixtures/dynamic.gz");
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            gz.len()
        )
        .into_bytes();
        raw.extend_from_slice(gz);
        let mut conn = FakeConn::new(&raw);
        let err = read_response(&mut conn, Method::Get, Some(gz.len())).unwrap_err();
        assert!(matches!(err, NetError::Http(_)), "{err}");
    }

    #[test]
    fn decodes_zlib_deflate_body() {
        let payload = b"deflate payload";
        let zlib = spotifast_codec::deflate::deflate_zlib_store(payload);
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: deflate\r\nContent-Length: {}\r\n\r\n",
            zlib.len()
        )
        .into_bytes();
        raw.extend_from_slice(&zlib);
        let mut conn = FakeConn::new(&raw);
        let (response, _) = read_response(&mut conn, Method::Get, None).unwrap();
        assert_eq!(response.body, payload);
    }

    #[test]
    fn writes_request_with_host_and_length() {
        let url = Url::parse("https://api.spotify.com/v1/me?x=1").unwrap();
        let mut conn = FakeConn::new(b"");
        write_request(&mut conn, Method::Post, &url, &[], b"body").unwrap();
        let text = String::from_utf8(conn.output).unwrap();
        assert!(text.starts_with("POST /v1/me?x=1 HTTP/1.1\r\n"));
        assert!(text.contains("Host: api.spotify.com\r\n"));
        assert!(text.contains("Content-Length: 4\r\n"));
        assert!(text.ends_with("\r\n\r\nbody"));
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let response = HttpResponse {
            status: 200,
            headers: vec![("Content-Type".into(), "text/html".into())],
            body: Vec::new(),
        };
        assert_eq!(response.header("content-type"), Some("text/html"));
        assert_eq!(response.header("missing"), None);
    }

    #[test]
    fn content_length_body_over_the_cap_is_rejected_before_reading() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n";
        let mut conn = FakeConn::new(raw);
        let err = read_response(&mut conn, Method::Get, Some(64)).unwrap_err();
        assert!(matches!(err, NetError::Http(_)), "{err}");
    }

    #[test]
    fn chunked_body_over_the_cap_is_rejected_before_resizing() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n100000\r\n";
        let mut conn = FakeConn::new(raw);
        let err = read_response(&mut conn, Method::Get, Some(64)).unwrap_err();
        assert!(matches!(err, NetError::Http(_)), "{err}");
    }

    #[test]
    fn close_delimited_body_is_capped_while_reading() {
        let mut raw = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        raw.extend_from_slice(&vec![b'x'; 1 << 20]);
        let mut conn = FakeConn::new(&raw);
        // Without the cap this 1 MiB body would be returned in full.
        let err = read_response(&mut conn, Method::Get, Some(64)).unwrap_err();
        assert!(matches!(err, NetError::Http(_)), "{err}");
    }

    #[test]
    fn https_only_redirects_reject_cleartext_targets() {
        let https = Url::parse("https://api.spotify.com/v1/me").unwrap();
        let err = redirect_target(&https, "http://evil.example/x", true).unwrap_err();
        assert!(matches!(err, NetError::Http(_)), "{err}");
        // The same hop is followed when the policy is off...
        let downgrade = redirect_target(&https, "http://127.0.0.1:9/x", false).unwrap();
        assert_eq!(downgrade.scheme, "http");
        // ...and HTTPS targets are always allowed.
        let secure = redirect_target(&https, "https://i.scdn.co/a.jpg", true).unwrap();
        assert_eq!(secure.host, "i.scdn.co");
    }
}
