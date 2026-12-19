//! Loopback HTTP server used as the OAuth 2.0 PKCE redirect target.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use crate::url::percent_decode;
use crate::NetError;

const CONNECTED_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Spotifast</title>
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; }
  body {
    margin: 0; min-height: 100vh; display: flex; align-items: center; justify-content: center;
    background: radial-gradient(circle at 50% 0%, #12351f 0%, #0b0d10 55%);
    color: #f2f4f6; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif;
  }
  .card {
    padding: 48px 40px; border-radius: 24px; text-align: center; max-width: 420px; width: calc(100% - 48px);
    background: rgba(20, 24, 28, 0.92); border: 1px solid rgba(255, 255, 255, 0.07);
    box-shadow: 0 24px 80px rgba(0, 0, 0, 0.55);
  }
  .logo {
    width: 72px; height: 72px; margin: 0 auto 28px; border-radius: 50%;
    display: flex; align-items: center; justify-content: center;
    background: linear-gradient(135deg, #1ed760, #12a34a); color: #06210f; font-size: 36px; font-weight: 700;
  }
  h1 { margin: 0 0 12px; font-size: 24px; letter-spacing: -0.02em; }
  p { margin: 0; color: #9aa4ad; font-size: 15px; line-height: 1.5; }
  .check { color: #1ed760; font-size: 15px; margin-top: 20px; font-weight: 600; }
</style>
</head>
<body>
  <main class="card">
    <div class="logo">&#9835;</div>
    <h1>Connected to Spotifast!</h1>
    <p>Return to app.</p>
    <div class="check">&#10003; Authorization complete</div>
  </main>
</body>
</html>
"#;

const WAITING_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Spotifast</title>
<style>body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0b0d10;color:#f2f4f6;font-family:-apple-system,"Segoe UI",Roboto,sans-serif}main{padding:40px;border-radius:20px;background:#14181c;border:1px solid #232a30;text-align:center}h1{font-size:22px;margin:0 0 10px}p{color:#9aa4ad;margin:0}</style>
</head><body><main><h1>Waiting for authorization&hellip;</h1><p>Finish the login in Spotify, then return here.</p></main></body></html>
"#;

const ERROR_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Spotifast</title>
<style>body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0b0d10;color:#f2f4f6;font-family:-apple-system,"Segoe UI",Roboto,sans-serif}main{padding:40px;border-radius:20px;background:#14181c;border:1px solid #232a30;text-align:center}h1{font-size:22px;margin:0 0 10px;color:#ff6b6b}p{color:#9aa4ad;margin:0}</style>
</head><body><main><h1>Authorization failed</h1><p>Return to Spotifast and try again.</p></main></body></html>
"#;

const NOT_FOUND_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>Spotifast</title></head>
<body style="background:#0b0d10;color:#f2f4f6;font-family:sans-serif;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0">
<h1>404 &mdash; Not found</h1></body></html>
"#;

/// Loopback OAuth redirect server bound to `127.0.0.1:0`.
pub struct LoopbackOAuthServer {
    listener: TcpListener,
    redirect_uri: String,
}

enum Callback {
    Code(String, String),
    Error(String),
    Pending,
}

impl LoopbackOAuthServer {
    /// Binds an ephemeral loopback port.
    pub fn bind() -> Result<Self, NetError> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(NetError::from)?;
        let port = listener.local_addr().map_err(NetError::from)?.port();
        Ok(Self {
            listener,
            redirect_uri: format!("http://127.0.0.1:{port}/callback"),
        })
    }

    /// Redirect URI to hand to the authorization endpoint.
    pub fn redirect_uri(&self) -> String {
        self.redirect_uri.clone()
    }

    /// Local port the server listens on.
    pub fn port(&self) -> Result<u16, NetError> {
        Ok(self.listener.local_addr().map_err(NetError::from)?.port())
    }

    /// Waits for the OAuth redirect and returns `(code, state)`.
    pub fn wait_for_code(&self, timeout: Duration) -> Result<(String, String), NetError> {
        let deadline = Instant::now() + timeout;
        self.listener
            .set_nonblocking(true)
            .map_err(NetError::from)?;
        loop {
            match self.listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    match handle_connection(&mut stream) {
                        Some(Callback::Code(code, state)) => return Ok((code, state)),
                        Some(Callback::Error(message)) => {
                            return Err(NetError::Http(format!("authorization failed: {message}")));
                        }
                        Some(Callback::Pending) | None => {}
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(NetError::Timeout);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => return Err(NetError::from(err)),
            }
            if Instant::now() >= deadline {
                return Err(NetError::Timeout);
            }
        }
    }
}

fn handle_connection(stream: &mut TcpStream) -> Option<Callback> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 64 * 1024 {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let request = String::from_utf8_lossy(&buf);
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))?;
    let callback = parse_callback_target(target);
    match &callback {
        Some(Callback::Code(..)) => write_response(stream, 200, CONNECTED_HTML),
        Some(Callback::Error(_)) => write_response(stream, 200, ERROR_HTML),
        Some(Callback::Pending) => write_response(stream, 200, WAITING_HTML),
        None => write_response(stream, 404, NOT_FOUND_HTML),
    }
    callback
}

fn parse_callback_target(target: &str) -> Option<Callback> {
    let (path, query) = target.split_once('?')?;
    if path != "/callback" {
        return None;
    }
    let mut code = None;
    let mut state = None;
    let mut error = None;
    for pair in query.split('&') {
        let (key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let Ok(value) = percent_decode(raw_value) else {
            continue;
        };
        match key {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => error = Some(value),
            _ => {}
        }
    }
    if let Some(error) = error {
        return Some(Callback::Error(error));
    }
    match (code, state) {
        (Some(code), Some(state)) => Some(Callback::Code(code, state)),
        _ => Some(Callback::Pending),
    }
}

fn write_response(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = if status == 200 { "OK" } else { "Not Found" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn parses_callback_query() {
        match parse_callback_target("/callback?code=abc%20123&state=xyz").unwrap() {
            Callback::Code(code, state) => {
                assert_eq!(code, "abc 123");
                assert_eq!(state, "xyz");
            }
            _ => panic!("expected code"),
        }
        assert!(parse_callback_target("/other?code=a&state=b").is_none());
        match parse_callback_target("/callback?error=access_denied").unwrap() {
            Callback::Error(message) => assert_eq!(message, "access_denied"),
            _ => panic!("expected error"),
        }
        assert!(matches!(
            parse_callback_target("/callback?code=only-code").unwrap(),
            Callback::Pending
        ));
    }

    #[test]
    fn loopback_roundtrip() {
        let server = LoopbackOAuthServer::bind().unwrap();
        let redirect = server.redirect_uri();
        assert!(redirect.starts_with("http://127.0.0.1:"));
        assert!(redirect.ends_with("/callback"));
        let port = server.port().unwrap();
        let handle = std::thread::spawn(move || server.wait_for_code(Duration::from_secs(5)));

        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(
                b"GET /callback?code=test-code&state=test-state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
            )
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.contains("Connected to Spotifast"));

        let (code, state) = handle.join().unwrap().unwrap();
        assert_eq!(code, "test-code");
        assert_eq!(state, "test-state");
    }

    #[test]
    fn loopback_times_out() {
        let server = LoopbackOAuthServer::bind().unwrap();
        let started = Instant::now();
        let err = server
            .wait_for_code(Duration::from_millis(150))
            .unwrap_err();
        assert_eq!(err, NetError::Timeout);
        assert!(started.elapsed() >= Duration::from_millis(150));
    }
}
