//! OAuth 2.0 with PKCE for Spotify accounts.
//!
//! Only public clients are supported (no client secret): the app generates a
//! code verifier, sends its SHA-256 challenge to `/authorize` and redeems the
//! authorization code at `/api/token`.

use std::fmt;
use std::path::{Path, PathBuf};

use spotifast_codec::json::{self, JsonValue};
use spotifast_crypto::base64::encode_url_nopad;
use spotifast_crypto::crc32::crc32_ieee;
use spotifast_crypto::rand::fill_random;
use spotifast_crypto::sha256::sha256;
use spotifast_net::http::{HttpClient, HttpRequest, HttpResponse, Method};
use spotifast_net::url::{form_urlencode, percent_decode, percent_encode};
use spotifast_store::secure_file;

use crate::{unix_now, SpotifyError};

/// Spotify accounts origin.
pub const SPOTIFY_ACCOUNTS_BASE: &str = "https://accounts.spotify.com";
/// Token endpoint used for code exchange and refresh.
pub const SPOTIFY_TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
/// Redirect URI registered for the Android deep link.
pub const DEFAULT_REDIRECT_URI: &str = "spotifast://callback";
/// File name of the persisted OAuth tokens inside the data directory.
pub const TOKENS_FILE: &str = "tokens.bin";
/// File name of the persisted pending PKCE challenge inside the data directory.
pub const PKCE_FILE: &str = "pkce_pending.bin";

/// Scopes needed by the Web API features the app actually uses.
///
/// `streaming` is deliberately absent: it does not grant in-app playback, and
/// `user-read-email` is absent because the Personal tier withholds the email.
/// The playback-state scopes back the P2 remote control (`/me/player/*`):
/// every scope listed here has an endpoint behind it.
pub const DEFAULT_SCOPES: &[&str] = &[
    "user-read-private",
    "user-library-read",
    "user-library-modify",
    "playlist-read-private",
    "playlist-read-collaborative",
    "playlist-modify-private",
    "playlist-modify-public",
    "user-read-recently-played",
    "user-read-playback-state",
    "user-modify-playback-state",
];

/// 64 characters of the RFC 7636 unreserved set (a uniform 64-symbol subset).
const VERIFIER_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// A PKCE verifier/challenge pair plus the OAuth `state` nonce.
#[derive(Clone, PartialEq, Eq)]
pub struct PkceChallenge {
    /// Random 64 character code verifier.
    pub verifier: String,
    /// `BASE64URL-NOPAD(SHA256(verifier))`.
    pub challenge: String,
    /// Random anti-CSRF state value echoed back by the redirect.
    pub state: String,
}

impl fmt::Debug for PkceChallenge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The verifier is a bearer secret: it must never reach a log.
        f.debug_struct("PkceChallenge")
            .field("verifier", &"[REDACTED]")
            .field("challenge", &self.challenge)
            .field("state", &self.state)
            .finish()
    }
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
#[derive(Clone, PartialEq, Eq)]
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

impl fmt::Debug for AuthTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Both tokens are bearer secrets: redact them in every Debug format.
        f.debug_struct("AuthTokens")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at_unix", &self.expires_at_unix)
            .field("token_type", &self.token_type)
            .field("scope", &self.scope)
            .finish()
    }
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

/// Validates an OAuth redirect URI and returns the authorization code.
///
/// The base URI must equal `expected_redirect_uri` byte-for-byte (fragment
/// ignored), the `state` must match `expected_state` in constant time, and a
/// non-empty `code` is required. An `error` parameter is surfaced as
/// [`SpotifyError::Auth`] only after the state matched, so a spoofed error
/// callback cannot burn the pending login.
pub fn parse_oauth_redirect(
    uri: &str,
    expected_redirect_uri: &str,
    expected_state: &str,
) -> Result<String, SpotifyError> {
    let without_fragment = uri.split_once('#').map_or(uri, |(head, _)| head);
    let (base, query) = without_fragment.split_once('?').ok_or_else(|| {
        SpotifyError::Auth("OAuth redirect is missing its query component".to_string())
    })?;
    if base != expected_redirect_uri {
        return Err(SpotifyError::Auth(format!(
            "OAuth redirect URI mismatch: expected '{expected_redirect_uri}', got '{base}'"
        )));
    }

    let mut params: Vec<(String, String)> = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        params.push((percent_decode(key)?, percent_decode(value)?));
    }
    let param = |name: &str| {
        params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };

    let state = param("state")
        .ok_or_else(|| SpotifyError::Auth("OAuth redirect is missing state".to_string()))?;
    if !spotifast_crypto::constant_time_eq(state.as_bytes(), expected_state.as_bytes()) {
        return Err(SpotifyError::Auth("OAuth state mismatch".to_string()));
    }

    if let Some(error) = param("error") {
        // Prefix provider errors so the UI worker can distinguish them from
        // internally generated failure reasons carrying the same wording
        // (R-UI-1): the error value arrives from the callback query.
        let detail = match param("error_description") {
            Some(description) => format!(": {description}"),
            None => String::new(),
        };
        return Err(SpotifyError::Auth(format!(
            "OAuth provider error: {error}{detail}"
        )));
    }

    match param("code").filter(|code| !code.is_empty()) {
        Some(code) => Ok(code.to_string()),
        None => Err(SpotifyError::Auth(
            "OAuth redirect is missing the authorization code".to_string(),
        )),
    }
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
        let error = value.get("error").and_then(JsonValue::as_str).unwrap_or("");
        let description = value
            .get("error_description")
            .and_then(JsonValue::as_str)
            .unwrap_or(error);
        if response.status == 400 && error == "invalid_grant" {
            // Dead refresh token or reused code: the grant must be discarded,
            // never retried.
            return Err(SpotifyError::InvalidGrant(description.to_string()));
        }
        let message = if description.is_empty() {
            "token request failed"
        } else {
            description
        };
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

/// Credential file format version.
const CREDENTIAL_VERSION: u8 = 1;
/// Magic prefix of the persisted OAuth token file.
const TOKENS_MAGIC: &[u8; 4] = b"SFTK";
/// Magic prefix of the persisted pending-PKCE file.
const PKCE_MAGIC: &[u8; 4] = b"SFPK";

fn credential_path(data_dir: &Path, file: &str) -> PathBuf {
    data_dir.join(file)
}

/// Frames a payload as `[magic 4][version 1][payload ..][crc32 4 LE]`.
fn encode_credential(magic: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(magic.len() + 1 + payload.len() + 4);
    out.extend_from_slice(magic);
    out.push(CREDENTIAL_VERSION);
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

/// Validates magic, version and CRC, returning the payload.
fn decode_credential<'a>(data: &'a [u8], magic: &[u8; 4]) -> Result<&'a [u8], SpotifyError> {
    if data.len() < magic.len() + 1 + 4 {
        return Err(SpotifyError::Auth(
            "credential file is truncated".to_string(),
        ));
    }
    let (body, crc_bytes) = data.split_at(data.len() - 4);
    let (magic_bytes, rest) = body.split_at(magic.len());
    if magic_bytes != magic {
        return Err(SpotifyError::Auth(
            "credential file has an unexpected format marker".to_string(),
        ));
    }
    let Some((&version, payload)) = rest.split_first() else {
        return Err(SpotifyError::Auth(
            "credential file is missing its version".to_string(),
        ));
    };
    if version != CREDENTIAL_VERSION {
        return Err(SpotifyError::Auth(format!(
            "unsupported credential format version {version}"
        )));
    }
    let Ok(crc_bytes) = <[u8; 4]>::try_from(crc_bytes) else {
        return Err(SpotifyError::Auth(
            "credential file has a malformed checksum".to_string(),
        ));
    };
    if crc32_ieee(body) != u32::from_le_bytes(crc_bytes) {
        return Err(SpotifyError::Auth(
            "credential file checksum mismatch".to_string(),
        ));
    }
    Ok(payload)
}

fn write_len_prefixed(out: &mut Vec<u8>, value: &[u8]) {
    out.extend_from_slice(&(value.len() as u32).to_le_bytes());
    out.extend_from_slice(value);
}

fn take_bytes<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], SpotifyError> {
    if input.len() < len {
        return Err(SpotifyError::Auth(
            "credential payload is truncated".to_string(),
        ));
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

fn read_string(input: &mut &[u8]) -> Result<String, SpotifyError> {
    let len_bytes = take_bytes(input, 4)?;
    let Ok(len_bytes) = <[u8; 4]>::try_from(len_bytes) else {
        return Err(SpotifyError::Auth(
            "credential string length is malformed".to_string(),
        ));
    };
    let len = u32::from_le_bytes(len_bytes) as usize;
    let raw = take_bytes(input, len)?;
    String::from_utf8(raw.to_vec())
        .map_err(|_| SpotifyError::Auth("credential string is not valid UTF-8".to_string()))
}

impl AuthTokens {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_len_prefixed(&mut out, self.access_token.as_bytes());
        match &self.refresh_token {
            Some(token) => {
                out.push(1);
                write_len_prefixed(&mut out, token.as_bytes());
            }
            None => out.push(0),
        }
        out.extend_from_slice(&self.expires_at_unix.to_le_bytes());
        write_len_prefixed(&mut out, self.token_type.as_bytes());
        write_len_prefixed(&mut out, self.scope.as_bytes());
        out
    }

    fn decode(mut input: &[u8]) -> Result<Self, SpotifyError> {
        let access_token = read_string(&mut input)?;
        let refresh_token = match take_bytes(&mut input, 1)?[0] {
            0 => None,
            1 => Some(read_string(&mut input)?),
            other => {
                return Err(SpotifyError::Auth(format!(
                    "invalid refresh token flag {other}"
                )))
            }
        };
        let Ok(expires) = <[u8; 8]>::try_from(take_bytes(&mut input, 8)?) else {
            return Err(SpotifyError::Auth(
                "credential expiry is malformed".to_string(),
            ));
        };
        let token_type = read_string(&mut input)?;
        let scope = read_string(&mut input)?;
        if !input.is_empty() {
            return Err(SpotifyError::Auth(
                "trailing bytes in token payload".to_string(),
            ));
        }
        Ok(Self {
            access_token,
            refresh_token,
            expires_at_unix: u64::from_le_bytes(expires),
            token_type,
            scope,
        })
    }
}

impl PkceChallenge {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_len_prefixed(&mut out, self.verifier.as_bytes());
        write_len_prefixed(&mut out, self.challenge.as_bytes());
        write_len_prefixed(&mut out, self.state.as_bytes());
        out
    }

    fn decode(mut input: &[u8]) -> Result<Self, SpotifyError> {
        let verifier = read_string(&mut input)?;
        let challenge = read_string(&mut input)?;
        let state = read_string(&mut input)?;
        if !input.is_empty() {
            return Err(SpotifyError::Auth(
                "trailing bytes in PKCE payload".to_string(),
            ));
        }
        Ok(Self {
            verifier,
            challenge,
            state,
        })
    }
}

/// Persists `tokens` to `<data_dir>/tokens.bin` with private permissions.
pub fn save_tokens(data_dir: &Path, tokens: &AuthTokens) -> Result<(), SpotifyError> {
    let bytes = encode_credential(TOKENS_MAGIC, &tokens.encode());
    secure_file::write_atomic_private(&credential_path(data_dir, TOKENS_FILE), &bytes)?;
    Ok(())
}

/// Loads persisted tokens, if any.
pub fn load_tokens(data_dir: &Path) -> Result<Option<AuthTokens>, SpotifyError> {
    let Some(bytes) = secure_file::read_optional(&credential_path(data_dir, TOKENS_FILE))? else {
        return Ok(None);
    };
    AuthTokens::decode(decode_credential(&bytes, TOKENS_MAGIC)?).map(Some)
}

/// Deletes persisted tokens.
pub fn delete_tokens(data_dir: &Path) -> Result<(), SpotifyError> {
    secure_file::remove_if_exists(&credential_path(data_dir, TOKENS_FILE))?;
    Ok(())
}

/// Persists the pending PKCE challenge so an in-flight login survives a
/// process restart.
pub fn save_pending_pkce(data_dir: &Path, pkce: &PkceChallenge) -> Result<(), SpotifyError> {
    let bytes = encode_credential(PKCE_MAGIC, &pkce.encode());
    secure_file::write_atomic_private(&credential_path(data_dir, PKCE_FILE), &bytes)?;
    Ok(())
}

/// Reads the pending PKCE challenge without consuming it.
///
/// Used to validate the callback `state` before the one-shot claim.
pub fn load_pending_pkce(data_dir: &Path) -> Result<Option<PkceChallenge>, SpotifyError> {
    let Some(bytes) = secure_file::read_optional(&credential_path(data_dir, PKCE_FILE))? else {
        return Ok(None);
    };
    PkceChallenge::decode(decode_credential(&bytes, PKCE_MAGIC)?).map(Some)
}

/// Loads and unconditionally consumes the pending PKCE challenge.
///
/// The claim is atomic ([`secure_file::take_atomic`]): two concurrent activity
/// instances can never both read the same verifier, and an older callback can
/// never unlink a newer `save_pending_pkce` file. The file is consumed even
/// when it cannot be decoded, so a replayed redirect can never redeem it twice.
pub fn take_pending_pkce(data_dir: &Path) -> Result<Option<PkceChallenge>, SpotifyError> {
    let path = credential_path(data_dir, PKCE_FILE);
    let Some(bytes) = secure_file::take_atomic(&path)? else {
        return Ok(None);
    };
    PkceChallenge::decode(decode_credential(&bytes, PKCE_MAGIC)?).map(Some)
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
    fn default_scopes_cover_only_the_wired_endpoints() {
        // Every scope has an endpoint behind it (P1 data reads plus P2 remote
        // control); asking for more would over-permission the login.
        assert_eq!(
            DEFAULT_SCOPES,
            &[
                "user-read-private",
                "user-library-read",
                "user-library-modify",
                "playlist-read-private",
                "playlist-read-collaborative",
                "playlist-modify-private",
                "playlist-modify-public",
                "user-read-recently-played",
                "user-read-playback-state",
                "user-modify-playback-state",
            ]
        );
        assert_eq!(DEFAULT_SCOPES.len(), 10);
        for scope in ["streaming", "user-read-email", "user-top-read"] {
            assert!(
                !DEFAULT_SCOPES.contains(&scope),
                "{scope} must not be requested before its feature exists"
            );
        }
        assert_eq!(
            OAuthConfig::new("client").scopes,
            DEFAULT_SCOPES
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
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
            r#"{"error":"invalid_client","error_description":"Invalid client id"}"#,
            400,
        );
        let http = HttpClient::new();
        let config = OAuthConfig::new("client-1");
        let err = exchange_code_at(&http, &url, &config, "bad", "v").unwrap_err();
        assert_eq!(
            err,
            SpotifyError::Api {
                status: 400,
                message: "Invalid client id".into()
            }
        );
        server.join().unwrap();
    }

    #[test]
    fn invalid_grant_maps_to_its_own_error() {
        let (url, server) = spawn_token_server(
            r#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#,
            400,
        );
        let http = HttpClient::new();
        let config = OAuthConfig::new("client-1");
        let err = refresh_token_at(&http, &url, &config, "dead").unwrap_err();
        assert_eq!(
            err,
            SpotifyError::InvalidGrant("Refresh token revoked".into())
        );
        assert!(err.to_string().contains("Refresh token revoked"));
        server.join().unwrap();
    }

    #[test]
    fn debug_never_prints_secrets() {
        let tokens = AuthTokens {
            access_token: "SECRET-ACCESS".into(),
            refresh_token: Some("SECRET-REFRESH".into()),
            expires_at_unix: 42,
            token_type: "Bearer".into(),
            scope: "user-read-private".into(),
        };
        let debug = format!("{tokens:?}");
        assert!(!debug.contains("SECRET-ACCESS"), "{debug}");
        assert!(!debug.contains("SECRET-REFRESH"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        assert!(debug.contains("expires_at_unix"), "{debug}");

        let pkce = PkceChallenge::from_verifier("SECRET-VERIFIER".into(), "st8".into());
        let debug = format!("{pkce:?}");
        assert!(!debug.contains("SECRET-VERIFIER"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        assert!(debug.contains("st8"), "state stays visible: {debug}");
    }

    #[test]
    fn parse_oauth_redirect_accepts_valid_callback() {
        let code = parse_oauth_redirect(
            "spotifast://callback?code=the-code&state=st8",
            "spotifast://callback",
            "st8",
        )
        .unwrap();
        assert_eq!(code, "the-code");

        // Percent-encoded values are decoded and the fragment is ignored.
        let code = parse_oauth_redirect(
            "spotifast://callback?code=abc%2Fdef%20g&state=st8#ignored",
            "spotifast://callback",
            "st8",
        )
        .unwrap();
        assert_eq!(code, "abc/def g");
    }

    #[test]
    fn parse_oauth_redirect_rejects_wrong_base_uri() {
        for uri in [
            "spotifast2://callback?code=c&state=st8",
            "spotifast://other?code=c&state=st8",
            "spotifast://callback/extra?code=c&state=st8",
            "spotifast://callback#code=c&state=st8",
            // Byte-for-byte contract: surrounding whitespace is a mismatch.
            " spotifast://callback?code=c&state=st8",
            "spotifast://callback?code=c&state=st8 ",
        ] {
            let err = parse_oauth_redirect(uri, "spotifast://callback", "st8").unwrap_err();
            assert!(matches!(err, SpotifyError::Auth(_)), "{uri}: {err}");
        }
    }

    #[test]
    fn parse_oauth_redirect_checks_state_before_error() {
        // A spoofed error callback without the pending state must not be
        // reported as the real OAuth error (and must not burn the login).
        let err = parse_oauth_redirect(
            "spotifast://callback?error=access_denied",
            "spotifast://callback",
            "st8",
        )
        .unwrap_err();
        assert!(err.to_string().contains("missing state"), "{err}");

        let err = parse_oauth_redirect(
            "spotifast://callback?error=access_denied&state=spoofed",
            "spotifast://callback",
            "st8",
        )
        .unwrap_err();
        assert!(err.to_string().contains("state mismatch"), "{err}");
    }

    #[test]
    fn parse_oauth_redirect_surfaces_error_parameter() {
        let err = parse_oauth_redirect(
            "spotifast://callback?error=access_denied&error_description=User%20denied&state=st8",
            "spotifast://callback",
            "st8",
        )
        .unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)));
        let message = err.to_string();
        assert!(
            message.starts_with("authentication error: OAuth provider error: "),
            "{message}"
        );
        assert!(message.contains("access_denied"), "{message}");
        assert!(message.contains("User denied"), "{message}");
    }

    #[test]
    fn parse_oauth_redirect_requires_matching_state_and_code() {
        let err = parse_oauth_redirect(
            "spotifast://callback?code=c&state=other",
            "spotifast://callback",
            "st8",
        )
        .unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)));

        let err = parse_oauth_redirect(
            "spotifast://callback?state=st8",
            "spotifast://callback",
            "st8",
        )
        .unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)));

        let err = parse_oauth_redirect(
            "spotifast://callback?code=&state=st8",
            "spotifast://callback",
            "st8",
        )
        .unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)));
    }

    #[test]
    fn tokens_and_pkce_persist_with_private_permissions() {
        let dir = crate::test_support::TempDir::new("auth-persist");
        assert_eq!(load_tokens(dir.path()).unwrap(), None);

        let tokens = AuthTokens {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: unix_now() + 3600,
            token_type: "Bearer".into(),
            scope: "user-read-private".into(),
        };
        save_tokens(dir.path(), &tokens).unwrap();
        assert_eq!(load_tokens(dir.path()).unwrap(), Some(tokens.clone()));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(TOKENS_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        delete_tokens(dir.path()).unwrap();
        assert_eq!(load_tokens(dir.path()).unwrap(), None);

        let pkce = PkceChallenge::from_verifier("verifier".into(), "state".into());
        save_pending_pkce(dir.path(), &pkce).unwrap();
        // Peeking does not consume the one-shot verifier.
        assert_eq!(load_pending_pkce(dir.path()).unwrap(), Some(pkce.clone()));
        assert_eq!(take_pending_pkce(dir.path()).unwrap(), Some(pkce));
        // Consumed exactly once.
        assert_eq!(take_pending_pkce(dir.path()).unwrap(), None);
    }

    #[test]
    fn corrupt_credential_files_are_rejected() {
        let dir = crate::test_support::TempDir::new("auth-corrupt");
        let tokens = AuthTokens {
            access_token: "AT".into(),
            refresh_token: None,
            expires_at_unix: 7,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        save_tokens(dir.path(), &tokens).unwrap();
        let path = dir.path().join(TOKENS_FILE);
        let mut bytes = std::fs::read(&path).unwrap();

        // Flip one payload byte: the CRC must catch it.
        let index = bytes.len() / 2;
        bytes[index] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();
        assert!(load_tokens(dir.path()).is_err());

        for cut in 0..bytes.len() {
            std::fs::write(&path, &bytes[..cut]).unwrap();
            assert!(load_tokens(dir.path()).is_err(), "cut {cut}");
        }
    }
}
