//! OAuth 2.0 with PKCE for Spotify accounts.
//!
//! Only public clients are supported (no client secret): the app generates a
//! code verifier, sends its SHA-256 challenge to `/authorize` and redeems the
//! authorization code at `/api/token`.

use spotifast_codec::json::{self, JsonValue};
use spotifast_crypto::base64::encode_url_nopad;
use spotifast_crypto::rand::fill_random;
use spotifast_crypto::sha256::sha256;
use spotifast_net::http::{HttpClient, HttpRequest, HttpResponse, Method};
use spotifast_net::url::{form_urlencode, percent_encode};

use crate::{unix_now, SpotifyError};

/// Spotify accounts origin.
pub const SPOTIFY_ACCOUNTS_BASE: &str = "https://accounts.spotify.com";
/// Token endpoint used for code exchange and refresh.
pub const SPOTIFY_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
/// Redirect URI registered for the Android deep link.
pub const DEFAULT_REDIRECT_URI: &str = "spotifast://callback";

/// Scopes needed by the streaming client and the Web API.
pub const DEFAULT_SCOPES: &[&str] = &[
    "user-read-private",
    "user-read-email",
    "user-library-read",
    "user-library-modify",
    "playlist-read-private",
    "playlist-read-collaborative",
    "user-read-playback-state",
    "user-modify-playback-state",
    "streaming",
];

/// 64 characters of the RFC 7636 unreserved set (a uniform 64-symbol subset).
const VERIFIER_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// A PKCE verifier/challenge pair plus the OAuth `state` nonce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkceChallenge {
    /// Random 64 character code verifier.
    pub verifier: String,
    /// `BASE64URL-NOPAD(SHA256(verifier))`.
    pub challenge: String,
    /// Random anti-CSRF state value echoed back by the redirect.
    pub state: String,
}

impl PkceChallenge {
    /// Creates a fresh verifier, its S256 challenge and a state nonce.
    pub fn generate() -> Result<Self, SpotifyError> {
        let mut random = [0u8; 64];
        fill_random(&mut random)?;
        let verifier: String = random
            .iter()
            .map(|byte| char::from(VERIFIER_ALPHABET[usize::from(byte & 0x3f)]))
            .collect();
        let mut state_bytes = [0u8; 16];
        fill_random(&mut state_bytes)?;
        let state = state_bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        Ok(Self::from_verifier(verifier, state))
    }

    /// Builds a challenge from an existing verifier (test vectors, resumed
    /// login flows) instead of generating a new random one.
    pub fn from_verifier(verifier: String, state: String) -> Self {
        let challenge = encode_url_nopad(&sha256(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
            state,
        }
    }
}

/// OAuth tokens returned by the token endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthTokens {
    /// Bearer token for the Web API and the Access Point login.
    pub access_token: String,
    /// Token used to obtain a new access token, if the server issued one.
    pub refresh_token: Option<String>,
    /// Absolute expiry as a Unix timestamp.
    pub expires_at_unix: u64,
    /// Usually `Bearer`.
    pub token_type: String,
    /// Space separated granted scopes.
    pub scope: String,
}

impl AuthTokens {
    /// True when the access token is expired (30 s safety margin).
    pub fn is_expired(&self) -> bool {
        self.expires_at_unix <= unix_now().saturating_add(30)
    }

    /// Remaining lifetime in seconds (saturating).
    pub fn expires_in_secs(&self) -> u64 {
        self.expires_at_unix.saturating_sub(unix_now())
    }
}

/// Parameters needed to build the authorize URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthConfig {
    /// Spotify application client id.
    pub client_id: String,
    /// Redirect URI registered for the app.
    pub redirect_uri: String,
    /// Requested scopes.
    pub scopes: Vec<String>,
}

impl OAuthConfig {
    /// Config with the Android deep-link redirect and the default scopes.
    pub fn new(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
            scopes: DEFAULT_SCOPES.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

/// Builds the Spotify `/authorize` URL for the PKCE flow.
pub fn authorize_url(config: &OAuthConfig, pkce: &PkceChallenge) -> String {
    let scope = config.scopes.join(" ");
    format!(
        "{SPOTIFY_ACCOUNTS_BASE}/authorize?client_id={}&response_type=code&redirect_uri={}\
         &code_challenge_method=S256&code_challenge={}&scope={}&state={}",
        percent_encode(&config.client_id),
        percent_encode(&config.redirect_uri),
        percent_encode(&pkce.challenge),
        percent_encode(&scope),
        percent_encode(&pkce.state),
    )
}

/// Exchanges an authorization code for tokens against the production endpoint.
pub fn exchange_code(
    http: &HttpClient,
    config: &OAuthConfig,
    code: &str,
    verifier: &str,
) -> Result<AuthTokens, SpotifyError> {
    exchange_code_at(http, SPOTIFY_TOKEN_URL, config, code, verifier)
}

/// [`exchange_code`] against an explicit token endpoint (tests, proxies).
pub fn exchange_code_at(
    http: &HttpClient,
    token_url: &str,
    config: &OAuthConfig,
    code: &str,
    verifier: &str,
) -> Result<AuthTokens, SpotifyError> {
    token_request(
        http,
        token_url,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &config.redirect_uri),
            ("client_id", &config.client_id),
            ("code_verifier", verifier),
        ],
        None,
    )
}

/// Refreshes an access token against the production endpoint.
pub fn refresh_token(
    http: &HttpClient,
    config: &OAuthConfig,
    refresh_token: &str,
) -> Result<AuthTokens, SpotifyError> {
    refresh_token_at(http, SPOTIFY_TOKEN_URL, config, refresh_token)
}

/// [`refresh_token`] against an explicit token endpoint (tests, proxies).
pub fn refresh_token_at(
    http: &HttpClient,
    token_url: &str,
    config: &OAuthConfig,
    refresh_token: &str,
) -> Result<AuthTokens, SpotifyError> {
    token_request(
        http,
        token_url,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &config.client_id),
        ],
        Some(refresh_token),
    )
}

fn token_request(
    http: &HttpClient,
    token_url: &str,
    form: &[(&str, &str)],
    fallback_refresh: Option<&str>,
) -> Result<AuthTokens, SpotifyError> {
    let body = form_urlencode(form);
    let request = HttpRequest::new(Method::Post, token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "application/json")
        .body(body.into_bytes());
    let response = http.send(request)?;
    parse_token_response(response, fallback_refresh)
}

fn parse_token_response(
    response: HttpResponse,
    fallback_refresh: Option<&str>,
) -> Result<AuthTokens, SpotifyError> {
    let text = String::from_utf8_lossy(&response.body);
    let value = json::parse(&text).map_err(|err| {
        SpotifyError::Auth(format!("token endpoint returned invalid JSON: {err}"))
    })?;
    if !(200..300).contains(&response.status) {
        let message = value
            .get("error_description")
            .and_then(JsonValue::as_str)
            .or_else(|| value.get("error").and_then(JsonValue::as_str))
            .unwrap_or("token request failed");
        return Err(SpotifyError::Api {
            status: response.status,
            message: message.to_string(),
        });
    }
    let access_token = value
        .get("access_token")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| SpotifyError::Auth("token response is missing access_token".into()))?
        .to_string();
    let expires_in = value
        .get("expires_in")
        .and_then(JsonValue::as_u64)
        .unwrap_or(3600);
    let refresh_token = value
        .get("refresh_token")
        .and_then(JsonValue::as_str)
        .map(str::to_string)
        .or_else(|| fallback_refresh.map(str::to_string));
    Ok(AuthTokens {
        access_token,
        refresh_token,
        expires_at_unix: unix_now().saturating_add(expires_in),
        token_type: value
            .get("token_type")
            .and_then(JsonValue::as_str)
            .unwrap_or("Bearer")
            .to_string(),
        scope: value
            .get("scope")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use spotifast_crypto::base64::encode_url_nopad;
    use spotifast_crypto::sha256::sha256;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    /// RFC 7636 appendix B test vector.
    #[test]
    fn pkce_matches_rfc7636_vector() {
        let pkce = PkceChallenge::from_verifier(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".to_string(),
            "state".to_string(),
        );
        assert_eq!(
            pkce.challenge,
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_pkce_is_well_formed_s256() {
        let pkce = PkceChallenge::generate().expect("urandom available");
        assert_eq!(pkce.verifier.len(), 64);
        assert!(pkce
            .verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_eq!(
            pkce.challenge,
            encode_url_nopad(&sha256(pkce.verifier.as_bytes()))
        );
        assert_eq!(pkce.state.len(), 32);
        assert!(pkce.state.bytes().all(|b| b.is_ascii_hexdigit()));
        // Two generations must differ.
        assert_ne!(pkce.verifier, PkceChallenge::generate().unwrap().verifier);
    }

    #[test]
    fn authorize_url_contains_encoded_parameters() {
        let config = OAuthConfig {
            client_id: "abc123".into(),
            redirect_uri: "spotifast://callback".into(),
            scopes: vec!["user-read-private".into(), "streaming".into()],
        };
        let pkce = PkceChallenge::from_verifier("verifier".into(), "st8".into());
        let url = authorize_url(&config, &pkce);
        assert!(url.starts_with("https://accounts.spotify.com/authorize?client_id=abc123"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("redirect_uri=spotifast%3A%2F%2Fcallback"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&format!("code_challenge={}", pkce.challenge)));
        assert!(url.contains("scope=user-read-private%20streaming"));
        assert!(url.contains("state=st8"));
    }

    #[test]
    fn expiry_uses_absolute_timestamp() {
        let mut tokens = AuthTokens {
            access_token: "a".into(),
            refresh_token: None,
            expires_at_unix: unix_now() + 3600,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        assert!(!tokens.is_expired());
        tokens.expires_at_unix = unix_now().saturating_sub(1);
        assert!(tokens.is_expired());
        assert_eq!(tokens.expires_in_secs(), 0);
    }

    fn spawn_token_server(body: &'static str, status: u16) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let complete = request
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|header_end| {
                        let header_len = header_end + 4;
                        let head = String::from_utf8_lossy(&request[..header_len]);
                        let content_length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                if name.eq_ignore_ascii_case("content-length") {
                                    value.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        request.len() >= header_len + content_length
                    })
                    .unwrap_or(false);
                if complete {
                    break;
                }
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let request_text = String::from_utf8_lossy(&request).to_string();
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            request_text
        });
        (format!("http://{addr}/api/token"), handle)
    }

    #[test]
    fn exchange_code_posts_form_and_parses_tokens() {
        let (url, server) = spawn_token_server(
            r#"{"access_token":"AT","token_type":"Bearer","scope":"streaming","expires_in":3600,"refresh_token":"RT"}"#,
            200,
        );
        let http = HttpClient::new();
        let config = OAuthConfig::new("client-1");
        let tokens = exchange_code_at(&http, &url, &config, "the-code", "the-verifier").unwrap();
        assert_eq!(tokens.access_token, "AT");
        assert_eq!(tokens.refresh_token.as_deref(), Some("RT"));
        assert_eq!(tokens.token_type, "Bearer");
        assert_eq!(tokens.scope, "streaming");
        assert!(!tokens.is_expired());
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /api/token HTTP/1.1"));
        assert!(request.contains("grant_type=authorization_code"));
        assert!(request.contains("code=the-code"));
        assert!(request.contains("code_verifier=the-verifier"));
        assert!(request.contains("redirect_uri=spotifast%3A%2F%2Fcallback"));
        assert!(request.contains("client_id=client-1"));
        assert!(request.contains("Content-Type: application/x-www-form-urlencoded"));
    }

    #[test]
    fn refresh_keeps_old_refresh_token_when_omitted() {
        let (url, server) = spawn_token_server(
            r#"{"access_token":"AT2","token_type":"Bearer","expires_in":120}"#,
            200,
        );
        let http = HttpClient::new();
        let config = OAuthConfig::new("client-1");
        let tokens = refresh_token_at(&http, &url, &config, "RT-old").unwrap();
        assert_eq!(tokens.access_token, "AT2");
        assert_eq!(tokens.refresh_token.as_deref(), Some("RT-old"));
        let request = server.join().unwrap();
        assert!(request.contains("grant_type=refresh_token"));
        assert!(request.contains("refresh_token=RT-old"));
    }

    #[test]
    fn token_error_payload_becomes_api_error() {
        let (url, server) = spawn_token_server(
            r#"{"error":"invalid_grant","error_description":"Invalid authorization code"}"#,
            400,
        );
        let http = HttpClient::new();
        let config = OAuthConfig::new("client-1");
        let err = exchange_code_at(&http, &url, &config, "bad", "v").unwrap_err();
        assert_eq!(
            err,
            SpotifyError::Api {
                status: 400,
                message: "Invalid authorization code".into()
            }
        );
        server.join().unwrap();
    }
}
