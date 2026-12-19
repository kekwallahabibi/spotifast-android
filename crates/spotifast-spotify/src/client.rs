//! Unified Spotify facade used by the UI.
//!
//! It owns the HTTP client, the tiered cache, optional OAuth tokens and an
//! optional Access Point session, and falls back to bundled demo content so
//! the app is fully usable offline.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use spotifast_net::http::HttpClient;
use spotifast_store::cache::TieredCache;
use spotifast_store::demo_data::{build_demo_home, build_demo_playlists};
use spotifast_store::model::{AppSettings, HomeFeed, Playlist};

use crate::ap::{self, ApEndpoint, ApSession, ApWelcome};
use crate::auth::{
    self, authorize_url, AuthTokens, OAuthConfig, PkceChallenge, DEFAULT_REDIRECT_URI,
    DEFAULT_SCOPES,
};
use crate::cdn::CdnChunkFetcher;
use crate::web_api::SpotifyWebApi;
use crate::SpotifyError;

const HOME_FEED_CACHE_KEY: &str = "spotify:home_feed";
const HOME_FEED_TTL_SECS: u64 = 300;

/// Unified Spotify client: instant cached reads, background refresh, live
/// search and audio source resolution.
pub struct SpotifyClient {
    /// Two-tier cache shared by the Web API, CDN and offline content.
    pub cache: Arc<TieredCache>,
    /// User settings (client id, quality, demo mode, ...).
    pub settings: AppSettings,
    /// Whether OAuth tokens are currently held.
    pub logged_in: bool,
    http: HttpClient,
    tokens: Mutex<Option<AuthTokens>>,
    pkce: Mutex<Option<PkceChallenge>>,
    access_points: Mutex<Vec<ApEndpoint>>,
    ap_session: Mutex<Option<ApSession>>,
    username: Mutex<Option<String>>,
    country_code: Mutex<Option<String>>,
}

impl SpotifyClient {
    /// Creates the client with a tiered cache rooted at `cache_dir`.
    pub fn new(cache_dir: PathBuf, settings: AppSettings) -> Self {
        let l2_bytes = u64::from(settings.disk_cache_mb.max(8)) * 1024 * 1024;
        let cache = Arc::new(TieredCache::new(cache_dir, 16 * 1024 * 1024, l2_bytes));
        Self {
            cache,
            settings,
            logged_in: false,
            http: HttpClient::new(),
            tokens: Mutex::new(None),
            pkce: Mutex::new(None),
            access_points: Mutex::new(Vec::new()),
            ap_session: Mutex::new(None),
            username: Mutex::new(None),
            country_code: Mutex::new(None),
        }
    }

    /// Home feed: live Web API when logged in, else cached TLV, else demo.
    pub fn load_home_feed(&self) -> HomeFeed {
        if self.logged_in && !self.settings.demo_mode {
            if let Ok(api) = self.web_api() {
                if let Ok(feed) = api.get_home_feed() {
                    self.cache.insert(
                        HOME_FEED_CACHE_KEY.into(),
                        feed.to_bytes(),
                        HOME_FEED_TTL_SECS,
                    );
                    return feed;
                }
            }
        }
        if let Some(bytes) = self.cache.get(HOME_FEED_CACHE_KEY) {
            if let Ok(feed) = HomeFeed::from_bytes(&bytes) {
                return feed;
            }
        }
        let demo = build_demo_home();
        self.cache.insert(
            HOME_FEED_CACHE_KEY.into(),
            demo.to_bytes(),
            HOME_FEED_TTL_SECS,
        );
        demo
    }

    /// User playlists: live Web API when logged in, else demo playlists.
    pub fn load_playlists(&self) -> Vec<Playlist> {
        if self.logged_in && !self.settings.demo_mode {
            if let Ok(api) = self.web_api() {
                if let Ok(playlists) = api.get_user_playlists(50, 0) {
                    return playlists;
                }
            }
        }
        build_demo_playlists()
    }

    /// Overall cache hit ratio in percent.
    pub fn cache_hit_pct(&self) -> f64 {
        self.cache.stats().hit_pct()
    }

    /// Starts the OAuth PKCE flow and returns the browser URL.
    ///
    /// The generated challenge is remembered so [`SpotifyClient::complete_login`]
    /// can redeem the returned code.
    pub fn begin_oauth_url(&self) -> String {
        let config = self.oauth_config();
        match PkceChallenge::generate() {
            Ok(pkce) => {
                let url = authorize_url(&config, &pkce);
                *self.lock(&self.pkce) = Some(pkce);
                url
            }
            Err(_) => format!(
                "https://accounts.spotify.com/authorize?client_id={}&response_type=code&redirect_uri={}",
                config.client_id, config.redirect_uri
            ),
        }
    }

    /// OAuth configuration derived from the current settings.
    pub fn oauth_config(&self) -> OAuthConfig {
        OAuthConfig {
            client_id: self.settings.client_id.clone(),
            redirect_uri: DEFAULT_REDIRECT_URI.to_string(),
            scopes: DEFAULT_SCOPES
                .iter()
                .map(|scope| (*scope).to_string())
                .collect(),
        }
    }

    /// Pending PKCE challenge of an in-flight login, if any.
    pub fn pending_pkce(&self) -> Option<PkceChallenge> {
        self.lock(&self.pkce).clone()
    }

    /// Current tokens, if logged in.
    pub fn tokens(&self) -> Option<AuthTokens> {
        self.lock(&self.tokens).clone()
    }

    /// Restores previously persisted tokens.
    pub fn restore_tokens(&mut self, tokens: AuthTokens) {
        self.logged_in = true;
        *self.lock(&self.tokens) = Some(tokens);
    }

    /// Drops tokens and the AP session.
    pub fn logout(&mut self) {
        self.logged_in = false;
        *self.lock(&self.tokens) = None;
        *self.lock(&self.ap_session) = None;
    }

    /// Completes the PKCE flow against the production token endpoint.
    pub fn complete_login(&mut self, code: &str) -> Result<AuthTokens, SpotifyError> {
        self.complete_login_at(auth::SPOTIFY_TOKEN_URL, code)
    }

    /// [`SpotifyClient::complete_login`] against an explicit token endpoint.
    pub fn complete_login_at(
        &mut self,
        token_url: &str,
        code: &str,
    ) -> Result<AuthTokens, SpotifyError> {
        let pkce = self
            .lock(&self.pkce)
            .take()
            .ok_or_else(|| SpotifyError::Auth("no pending PKCE challenge".into()))?;
        let config = self.oauth_config();
        let tokens = auth::exchange_code_at(&self.http, token_url, &config, code, &pkce.verifier)?;
        self.logged_in = true;
        *self.lock(&self.tokens) = Some(tokens.clone());
        Ok(tokens)
    }

    /// Refreshes the access token if it is expired. Returns whether it did.
    pub fn refresh_if_needed(&self) -> Result<bool, SpotifyError> {
        self.refresh_if_needed_at(auth::SPOTIFY_TOKEN_URL)
    }

    /// [`SpotifyClient::refresh_if_needed`] against an explicit endpoint.
    pub fn refresh_if_needed_at(&self, token_url: &str) -> Result<bool, SpotifyError> {
        let current = self.lock(&self.tokens).clone();
        let Some(tokens) = current else {
            return Ok(false);
        };
        if !tokens.is_expired() {
            return Ok(false);
        }
        let Some(refresh) = tokens.refresh_token.clone() else {
            return Ok(false);
        };
        let config = self.oauth_config();
        let refreshed = auth::refresh_token_at(&self.http, token_url, &config, &refresh)?;
        *self.lock(&self.tokens) = Some(refreshed);
        Ok(true)
    }

    /// Web API client using the current bearer token.
    pub fn web_api(&self) -> Result<SpotifyWebApi, SpotifyError> {
        let token = self
            .lock(&self.tokens)
            .as_ref()
            .map(|tokens| tokens.access_token.clone())
            .ok_or_else(|| SpotifyError::Auth("not logged in".into()))?;
        Ok(SpotifyWebApi::new(
            self.http.clone(),
            Arc::clone(&self.cache),
            token,
        ))
    }

    /// Live search through the Web API.
    pub fn search_live(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<spotifast_store::model::SearchResults, SpotifyError> {
        self.web_api()?.search(query, limit)
    }

    /// Resolves AP endpoints against apresolve and remembers them.
    pub fn resolve_access_points_live(&self) -> Result<Vec<ApEndpoint>, SpotifyError> {
        let endpoints = ap::resolve_access_points(&self.http)?;
        *self.lock(&self.access_points) = endpoints.clone();
        Ok(endpoints)
    }

    /// Opened AP session, if [`SpotifyClient::authenticate_ap`] ran.
    pub fn country_code(&self) -> Option<String> {
        self.lock(&self.country_code).clone()
    }

    /// Username used for the AP login.
    pub fn set_username(&mut self, username: impl Into<String>) {
        *self.lock(&self.username) = Some(username.into());
    }

    /// Opens a TCP session to the first reachable access point.
    pub fn connect_ap(&self) -> Result<ApSession, SpotifyError> {
        let endpoints = {
            let known = self.lock(&self.access_points).clone();
            if known.is_empty() {
                self.resolve_access_points_live()?
            } else {
                known
            }
        };
        let mut last_error = None;
        for endpoint in &endpoints {
            match ApSession::connect(endpoint) {
                Ok(session) => return Ok(session),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.unwrap_or_else(|| SpotifyError::Auth("no access points".into())))
    }

    /// Logs into the Access Point with the current OAuth token.
    pub fn authenticate_ap(&mut self) -> Result<ApWelcome, SpotifyError> {
        let token = self
            .lock(&self.tokens)
            .as_ref()
            .map(|tokens| tokens.access_token.clone())
            .ok_or_else(|| SpotifyError::Auth("not logged in".into()))?;
        let username = self
            .lock(&self.username)
            .clone()
            .ok_or_else(|| SpotifyError::Auth("username required for AP login".into()))?;
        let mut session = self.connect_ap()?;
        let welcome = session.authenticate_token(&username, &token)?;
        *self.lock(&self.country_code) = session.country_code().map(str::to_string);
        *self.lock(&self.ap_session) = Some(session);
        Ok(welcome)
    }

    /// Requests an audio key for a 20-byte Spotify file id over the AP.
    pub fn request_audio_key(&mut self, file_id: [u8; 20]) -> Result<[u8; 16], SpotifyError> {
        let mut track_gid = [0u8; 16];
        track_gid.copy_from_slice(&file_id[..16]);
        let mut guard = self.lock(&self.ap_session);
        let session = guard
            .as_mut()
            .ok_or_else(|| SpotifyError::Auth("no access point session".into()))?;
        session.request_audio_key(track_gid, file_id)
    }

    /// CDN fetcher sharing this client's HTTP pool and cache.
    pub fn cdn_fetcher(&self) -> CdnChunkFetcher {
        CdnChunkFetcher::new(self.http.clone(), Arc::clone(&self.cache))
    }

    /// Downloads and decrypts a complete track from the CDN.
    pub fn fetch_track_audio(
        &self,
        cdn_url: &str,
        audio_key: &[u8; 16],
    ) -> Result<Vec<u8>, SpotifyError> {
        self.cdn_fetcher().fetch_track(cdn_url, audio_key)
    }

    fn lock<'a, T>(&self, mutex: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
        mutex.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;
    use std::thread;

    fn client(dir: &TempDir) -> SpotifyClient {
        SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default())
    }

    fn spawn_token_server(body: &str) -> (String, thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let body = body.to_string();
        let handle = thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 2048];
            let mut request = Vec::new();
            loop {
                let n = stream.read(&mut buffer).unwrap();
                request.extend_from_slice(&buffer[..n]);
                if request.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        (format!("http://{address}/api/token"), handle)
    }

    #[test]
    fn keeps_required_facade_fields_and_methods() {
        let dir = TempDir::new("client-facade");
        let settings = AppSettings {
            client_id: "my-client-id".into(),
            ..AppSettings::default()
        };
        let client = SpotifyClient::new(dir.path().to_path_buf(), settings);
        assert!(!client.logged_in);
        assert_eq!(client.settings.client_id, "my-client-id");
        let _cache: &Arc<TieredCache> = &client.cache;

        let home = client.load_home_feed();
        assert!(!home.greeting.is_empty());
        let playlists = client.load_playlists();
        assert!(!playlists.is_empty());
        let hit_pct = client.cache_hit_pct();
        assert!((0.0..=100.0).contains(&hit_pct));

        let url = client.begin_oauth_url();
        assert!(url.starts_with("https://accounts.spotify.com/authorize?"));
        assert!(url.contains("client_id=my-client-id"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(client.pending_pkce().is_some());
    }

    #[test]
    fn load_home_feed_prefers_cached_tlv() {
        let dir = TempDir::new("client-cached-feed");
        let client = client(&dir);
        let mut feed = build_demo_home();
        feed.greeting = "Cached greeting".into();
        client
            .cache
            .insert(HOME_FEED_CACHE_KEY.into(), feed.to_bytes(), 60);
        assert_eq!(client.load_home_feed().greeting, "Cached greeting");
    }

    #[test]
    fn complete_login_at_stores_tokens() {
        let dir = TempDir::new("client-login");
        let mut client = client(&dir);
        let _url = client.begin_oauth_url();
        let (token_url, server) = spawn_token_server(
            r#"{"access_token":"AT","token_type":"Bearer","expires_in":3600,"refresh_token":"RT","scope":"streaming"}"#,
        );
        let tokens = client.complete_login_at(&token_url, "auth-code").unwrap();
        assert_eq!(tokens.access_token, "AT");
        assert!(client.logged_in);
        assert_eq!(
            client.tokens().unwrap().refresh_token.as_deref(),
            Some("RT")
        );
        // The pending challenge is consumed.
        assert!(client.pending_pkce().is_none());
        server.join().unwrap();
    }

    #[test]
    fn complete_login_requires_pending_challenge() {
        let dir = TempDir::new("client-login-missing");
        let mut client = client(&dir);
        let err = client.complete_login("code").unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)));
    }

    #[test]
    fn refresh_if_needed_renews_expired_tokens() {
        let dir = TempDir::new("client-refresh");
        let client = client(&dir);
        let (token_url, server) =
            spawn_token_server(r#"{"access_token":"NEW","token_type":"Bearer","expires_in":3600}"#);
        *client.lock(&client.tokens) = Some(AuthTokens {
            access_token: "OLD".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: 1,
            token_type: "Bearer".into(),
            scope: String::new(),
        });
        assert!(client.refresh_if_needed_at(&token_url).unwrap());
        assert_eq!(client.tokens().unwrap().access_token, "NEW");
        // Not expired any more -> no second refresh.
        assert!(!client.refresh_if_needed_at(&token_url).unwrap());
        server.join().unwrap();
    }

    #[test]
    fn web_api_and_audio_key_require_login_or_session() {
        let dir = TempDir::new("client-requires");
        let mut client = client(&dir);
        assert!(matches!(client.web_api(), Err(SpotifyError::Auth(_))));
        assert!(matches!(
            client.search_live("x", 5),
            Err(SpotifyError::Auth(_))
        ));
        assert!(matches!(
            client.request_audio_key([0u8; 20]),
            Err(SpotifyError::Auth(_))
        ));
        assert!(matches!(
            client.authenticate_ap(),
            Err(SpotifyError::Auth(_))
        ));
    }

    #[test]
    fn connect_ap_uses_resolved_endpoints() {
        let dir = TempDir::new("client-ap");
        let client = client(&dir);
        // Reserve a port and close it so the connection is refused.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        *client.lock(&client.access_points) = vec![ApEndpoint::new("127.0.0.1", port)];
        let err = client.connect_ap().unwrap_err();
        assert!(matches!(err, SpotifyError::Net(_)));
    }
}
