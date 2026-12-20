//! Unified Spotify facade used by the UI.
//!
//! It owns the HTTP client, the tiered cache, optional OAuth tokens and an
//! optional Access Point session, and falls back to bundled demo content so
//! the app is fully usable offline.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use spotifast_net::http::HttpClient;
use spotifast_store::cache::TieredCache;
use spotifast_store::demo_data::{build_demo_home, build_demo_playlists};
use spotifast_store::model::{AppSettings, HomeFeed, Playlist, TlvCodec, UserProfile};
use spotifast_store::secure_file::{self, SettingsStore};
use spotifast_store::StoreError;

use crate::ap::{self, ApEndpoint, ApSession, ApWelcome};
use crate::auth::{
    self, authorize_url, AuthTokens, OAuthConfig, PkceChallenge, DEFAULT_REDIRECT_URI,
    DEFAULT_SCOPES,
};
use crate::cdn::CdnChunkFetcher;
use crate::web_api::{RefreshMode, SpotifyWebApi};
use crate::SpotifyError;

const HOME_FEED_CACHE_KEY: &str = "spotify:home_feed";
const HOME_FEED_TTL_SECS: u64 = 300;
/// File name of the cached [`UserProfile`] inside the data directory.
const PROFILE_FILE: &str = "profile.bin";
/// Marker written when a logout could not delete its credential files.
///
/// It is the durable sign-out decision: a restart must not resurrect the
/// grant the user signed out of.
const LOGOUT_MARKER: &str = "logout_pending.marker";

/// Unified Spotify client: instant cached reads, background refresh, live
/// search and audio source resolution.
pub struct SpotifyClient {
    /// Two-tier cache shared by the Web API, CDN and offline content.
    pub cache: Arc<TieredCache>,
    /// User settings (client id, demo mode, ...).
    pub settings: AppSettings,
    /// UI mirror of the login state. It cannot be updated by `&self` methods,
    /// so [`SpotifyClient::is_logged_in`] is the authoritative check.
    pub logged_in: bool,
    data_dir: PathBuf,
    http: HttpClient,
    tokens: Mutex<Option<AuthTokens>>,
    /// Serializes token refreshes so two callers can never rotate or clear
    /// each other's token concurrently.
    refresh_lock: Mutex<()>,
    pkce: Mutex<Option<PkceChallenge>>,
    profile: Mutex<Option<UserProfile>>,
    /// True when the in-memory grant is newer than the persisted one because
    /// its save failed: reconciliation must not replace it with the old disk grant.
    unpersisted_grant: std::sync::atomic::AtomicBool,
    access_points: Mutex<Vec<ApEndpoint>>,
    ap_session: Mutex<Option<ApSession>>,
    username: Mutex<Option<String>>,
    country_code: Mutex<Option<String>>,
}

impl SpotifyClient {
    /// Creates the client with its evictable cache under `<data_dir>/cache`.
    ///
    /// Credentials and settings live directly in `data_dir`, never inside the
    /// L2 cache, so cache eviction cannot destroy a login.
    pub fn new(data_dir: PathBuf, settings: AppSettings) -> Self {
        let l2_bytes = u64::from(settings.disk_cache_mb.max(8)) * 1024 * 1024;
        let cache = Arc::new(TieredCache::new(
            data_dir.join("cache"),
            16 * 1024 * 1024,
            l2_bytes,
        ));
        Self {
            cache,
            settings,
            logged_in: false,
            data_dir,
            http: HttpClient::new(),
            tokens: Mutex::new(None),
            refresh_lock: Mutex::new(()),
            pkce: Mutex::new(None),
            profile: Mutex::new(None),
            unpersisted_grant: std::sync::atomic::AtomicBool::new(false),
            access_points: Mutex::new(Vec::new()),
            ap_session: Mutex::new(None),
            username: Mutex::new(None),
            country_code: Mutex::new(None),
        }
    }

    /// Home feed: demo content only in demo mode, else live or cached Web
    /// API data. Real account data is never returned as demo content and
    /// demo data is never cached as account data.
    pub fn load_home_feed(&self) -> HomeFeed {
        if self.settings.demo_mode {
            return build_demo_home();
        }
        if self.is_logged_in() {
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
        // Offline account data only: the cache is cleared on logout.
        if let Some(bytes) = self.cache.get(HOME_FEED_CACHE_KEY) {
            if let Ok(feed) = HomeFeed::from_bytes(&bytes) {
                return feed;
            }
        }
        HomeFeed::default()
    }

    /// User playlists: demo content only in demo mode, else live Web API
    /// data, else nothing (never demo playlists posing as the library).
    pub fn load_playlists(&self) -> Vec<Playlist> {
        if self.settings.demo_mode {
            return build_demo_playlists();
        }
        if self.is_logged_in() {
            if let Ok(api) = self.web_api() {
                if let Ok(playlists) = api.get_user_playlists(50, 0) {
                    return playlists;
                }
            }
        }
        Vec::new()
    }

    /// Overall cache hit ratio in percent.
    pub fn cache_hit_pct(&self) -> f64 {
        self.cache.stats().hit_pct()
    }

    /// Starts the OAuth PKCE flow, persisting the verifier so an in-flight
    /// login survives a process restart.
    pub fn try_begin_oauth_url(&self) -> Result<String, SpotifyError> {
        if self.settings.client_id.trim().is_empty() {
            return Err(SpotifyError::Auth(
                "Spotify client id is not configured".into(),
            ));
        }
        let pkce = PkceChallenge::generate()?;
        auth::save_pending_pkce(&self.data_dir, &pkce)?;
        let url = authorize_url(&self.oauth_config(), &pkce);
        *self.lock(&self.pkce) = Some(pkce);
        Ok(url)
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

    /// True iff OAuth tokens are currently held: the authoritative check.
    pub fn is_logged_in(&self) -> bool {
        self.lock(&self.tokens).is_some()
    }

    /// Cached profile of the signed-in account, if known.
    pub fn profile(&self) -> Option<UserProfile> {
        self.lock(&self.profile).clone()
    }

    /// Restores a persisted login (tokens plus cached profile) from disk.
    ///
    /// Returns whether tokens were found; a missing file is not an error.
    pub fn restore_persisted_session(&mut self) -> Result<bool, SpotifyError> {
        if retry_pending_logout(&self.data_dir) {
            // The user signed out but deletion keeps failing: never restore
            // the grant in the meantime.
            return Ok(false);
        }
        let Some(tokens) = auth::load_tokens(&self.data_dir)? else {
            return Ok(false);
        };
        // The profile is a cache: a corrupt copy must never fail a valid
        // login, but a real I/O failure is returned before any state changes.
        let profile = match load_profile(&self.data_dir) {
            Ok(profile) => profile,
            Err(StoreError::Corrupt(_)) => {
                let _ = delete_profile(&self.data_dir);
                None
            }
            Err(other) => return Err(other.into()),
        };
        *self.lock(&self.tokens) = Some(tokens);
        self.logged_in = true;
        self.unpersisted_grant
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(profile) = profile {
            self.set_username(&profile.id);
            *self.lock(&self.profile) = Some(profile);
        }
        Ok(true)
    }

    /// Injects tokens into the in-memory session without touching disk.
    pub fn restore_tokens(&mut self, tokens: AuthTokens) {
        self.logged_in = true;
        *self.lock(&self.tokens) = Some(tokens);
    }

    /// Re-synchronizes this client with the persisted session.
    ///
    /// Several activities can each own a `SpotifyClient` over the same data
    /// directory, so the files on disk are the shared source of truth: a
    /// grant written by a callback activity is adopted here, and a logout in
    /// another activity clears this one instead of leaving a stale token.
    pub fn reconcile_persisted_session(&mut self) -> Result<(), SpotifyError> {
        // Another activity may have retired the cache namespace.
        self.cache.refresh_namespace();
        if retry_pending_logout(&self.data_dir) {
            self.clear_account_state();
            self.unpersisted_grant
                .store(false, std::sync::atomic::Ordering::SeqCst);
            return Ok(());
        }
        match auth::load_tokens(&self.data_dir)? {
            Some(disk) => {
                let same = self
                    .tokens()
                    .as_ref()
                    .is_some_and(|memory| same_grant(memory, &disk));
                if same {
                    self.unpersisted_grant
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    if self.profile().is_none() {
                        // Same grant but the profile was never loaded or
                        // failed: retry the cached read instead of staying empty.
                        self.reload_profile()?;
                    }
                } else if self
                    .unpersisted_grant
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    // The in-memory grant is newer than disk because its save
                    // failed: never replace it with the older persisted one.
                } else {
                    // A different grant: the old account's identity, device
                    // session and cache must not survive the switch.
                    self.clear_account_state();
                    *self.lock(&self.tokens) = Some(disk);
                    self.logged_in = true;
                    self.reload_profile()?;
                }
            }
            None => {
                if self
                    .unpersisted_grant
                    .load(std::sync::atomic::Ordering::SeqCst)
                    && !logout_pending(&self.data_dir)
                {
                    // The grant was never saved (the first write failed):
                    // retry instead of discarding a redeemed login.
                    if let Some(grant) = self.tokens() {
                        if auth::save_tokens(&self.data_dir, &grant).is_ok() {
                            self.unpersisted_grant
                                .store(false, std::sync::atomic::Ordering::SeqCst);
                        }
                    }
                    return Ok(());
                }
                if self.is_logged_in() {
                    self.clear_account_state();
                }
                self.unpersisted_grant
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }
        }
        Ok(())
    }

    /// Drops the in-memory account state (the persisted files stay).
    fn clear_account_state(&mut self) {
        self.logged_in = false;
        *self.lock(&self.tokens) = None;
        *self.lock(&self.profile) = None;
        *self.lock(&self.username) = None;
        *self.lock(&self.country_code) = None;
        *self.lock(&self.ap_session) = None;
        self.cache.clear();
    }

    /// Replaces the cached profile from disk.
    ///
    /// A missing or corrupt cache is not an error (the profile is optional);
    /// real I/O failures are returned so the UI can warn.
    fn reload_profile(&self) -> Result<(), SpotifyError> {
        let profile = match load_profile(&self.data_dir) {
            Ok(profile) => profile,
            Err(StoreError::Corrupt(_)) => {
                let _ = delete_profile(&self.data_dir);
                None
            }
            Err(other) => return Err(other.into()),
        };
        *self.lock(&self.profile) = profile.clone();
        *self.lock(&self.username) = profile.map(|profile| profile.id);
        Ok(())
    }

    /// Drops the session, the cached data and every persisted credential.
    ///
    /// Only the shared credential files of the grant this instance actually
    /// holds are deleted: another activity may already have switched accounts.
    /// In-memory state is cleared first; a failure to delete the persisted
    /// files is returned and recorded durably so a restart does not log the
    /// user back in.
    pub fn logout(&mut self) -> Result<(), SpotifyError> {
        let memory = self.tokens();
        // Only a readable, different grant means another instance owns the
        // session now. An unreadable file cannot be verified, so the explicit
        // sign-out still attempts the deletion (and records its failure).
        let owns_persisted_grant = match auth::load_tokens(&self.data_dir) {
            Ok(Some(disk)) => memory.as_ref().is_some_and(|held| same_grant(held, &disk)),
            Ok(None) => true,
            Err(_) => true,
        };
        self.unpersisted_grant
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.clear_account_state();
        *self.lock(&self.pkce) = None;
        if !owns_persisted_grant {
            // Another instance owns a different grant now: retire only this
            // instance's view, never the shared files.
            return Ok(());
        }
        finish_logout(&self.data_dir)
    }

    /// Drops a pending PKCE attempt from memory and disk, but only when it
    /// still belongs to `expected_state`: a newer attempt is never canceled.
    pub fn cancel_pending_login(&self, expected_state: &str) {
        if matches!(
            auth::load_pending_pkce(&self.data_dir),
            Ok(Some(pending)) if pending.state == expected_state
        ) {
            let _ = secure_file::remove_if_exists(&self.data_dir.join(auth::PKCE_FILE));
        }
        let mut local = self.lock(&self.pkce);
        if local
            .as_ref()
            .is_some_and(|pending| pending.state == expected_state)
        {
            *local = None;
        }
    }

    /// Handles the OAuth redirect end to end against the production endpoints.
    pub fn handle_oauth_redirect(&mut self, uri: &str) -> Result<UserProfile, SpotifyError> {
        self.handle_oauth_redirect_at(
            auth::SPOTIFY_TOKEN_URL,
            crate::web_api::SPOTIFY_API_BASE,
            uri,
        )
    }

    /// [`SpotifyClient::handle_oauth_redirect`] against explicit endpoints.
    ///
    /// Validates the redirect (URI and `state`) before claiming the one-shot
    /// PKCE verifier, exchanges the code, persists the tokens (`0o600`),
    /// drops the previous account's identity and cache, then fetches
    /// `/v1/me`. When the profile fetch fails the tokens stay saved so the
    /// caller can retry without a new code; no other account's profile can
    /// survive the new grant.
    pub fn handle_oauth_redirect_at(
        &mut self,
        token_url: &str,
        api_base: &str,
        uri: &str,
    ) -> Result<UserProfile, SpotifyError> {
        let config = self.oauth_config();
        // 1. Validate against the newest pending attempt before consuming it.
        //    The persisted file is the shared newest attempt; a stale local
        //    copy must never let an older callback consume a newer verifier.
        let local = self.lock(&self.pkce).clone();
        let persisted_peek = auth::load_pending_pkce(&self.data_dir)?;
        let newest = persisted_peek
            .clone()
            .or(local)
            .ok_or_else(|| SpotifyError::Auth("no pending PKCE challenge".into()))?;
        let code = auth::parse_oauth_redirect(uri, &config.redirect_uri, &newest.state)?;

        // 2. Claim exactly once, then confirm the claim is the validated one.
        let persisted = auth::take_pending_pkce(&self.data_dir)?;
        let local = self.lock(&self.pkce).take();
        // Never fall back to an older in-memory verifier when the persisted
        // (newest) attempt was expected but lost the claim.
        let pkce = match persisted_peek {
            Some(_) => persisted,
            None => local,
        }
        .ok_or_else(|| SpotifyError::Auth("no pending PKCE challenge".into()))?;
        if pkce.state != newest.state {
            return Err(SpotifyError::Auth(
                "pending login changed while completing it".into(),
            ));
        }

        // 3. The grant must not change while the code is redeemed: a logout
        //    or another login in a second activity wins over this callback.
        //    Unreadable persisted credentials are treated as absent: a fresh
        //    explicit login retires them, and real I/O failures surface on save.
        let grant_before = auth::load_tokens(&self.data_dir).ok().flatten();
        let tokens = auth::exchange_code_at(&self.http, token_url, &config, &code, &pkce.verifier)?;
        let grant_after = auth::load_tokens(&self.data_dir).ok().flatten();
        if !same_optional_grant(grant_before.as_ref(), grant_after.as_ref()) {
            return Err(SpotifyError::Auth(
                "session changed during login; the new grant was discarded".into(),
            ));
        }

        // Retire the previous identity before the new grant becomes durable:
        // a stale profile must never be restored next to another account.
        delete_profile(&self.data_dir)?;
        // Keep the grant in memory even when persisting fails: the code is
        // already redeemed and the caller must see a usable session.
        let saved = auth::save_tokens(&self.data_dir, &tokens);
        self.unpersisted_grant
            .store(saved.is_err(), std::sync::atomic::Ordering::SeqCst);
        self.clear_account_state();
        *self.lock(&self.tokens) = Some(tokens);
        self.logged_in = true;
        saved?;
        // Only a durably saved grant may retire the sign-out marker.
        let _ = secure_file::remove_if_exists(&logout_marker_path(&self.data_dir));

        let profile = self.web_api_at(token_url, api_base)?.get_current_user()?;
        save_profile(&self.data_dir, &profile)?;
        self.set_username(&profile.id);
        *self.lock(&self.profile) = Some(profile.clone());
        Ok(profile)
    }

    /// Refreshes the access token if it is expired. Returns whether it did.
    pub fn refresh_if_needed(&self) -> Result<bool, SpotifyError> {
        self.refresh_if_needed_at(auth::SPOTIFY_TOKEN_URL)
    }

    /// [`SpotifyClient::refresh_if_needed`] against an explicit endpoint.
    ///
    /// Rotated tokens are persisted immediately. `InvalidGrant` means the
    /// refresh token is dead: the session and every credential are discarded
    /// and the error is returned once, never retried.
    pub fn refresh_if_needed_at(&self, token_url: &str) -> Result<bool, SpotifyError> {
        // One refresh at a time per client: a concurrent `InvalidGrant`
        // cleanup must never erase tokens another caller just rotated in.
        let _refresh_guard = self.lock(&self.refresh_lock);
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
        match auth::refresh_token_at(&self.http, token_url, &config, &refresh) {
            Ok(refreshed) => {
                // Several activities can share the persisted grant: if any of
                // them already moved on, this result is stale and must not be
                // written back.
                let memory_current = self
                    .tokens()
                    .as_ref()
                    .is_some_and(|memory| same_grant(memory, &tokens));
                let disk_current = match auth::load_tokens(&self.data_dir) {
                    Ok(Some(disk)) => same_grant(&disk, &tokens),
                    Ok(None) => false,
                    // Unreadable disk: keep the result in memory only.
                    Err(_) => true,
                };
                if !memory_current || !disk_current {
                    return Ok(false);
                }
                // The rotated grant is kept in memory even when persisting
                // fails: the refresh token may already be invalidated.
                let saved = auth::save_tokens(&self.data_dir, &refreshed);
                self.unpersisted_grant
                    .store(saved.is_err(), std::sync::atomic::Ordering::SeqCst);
                *self.lock(&self.tokens) = Some(refreshed);
                saved?;
                Ok(true)
            }
            Err(SpotifyError::InvalidGrant(message)) => {
                // Only a grant that is still the current one may be destroyed.
                let memory_current = self
                    .tokens()
                    .as_ref()
                    .is_some_and(|memory| same_grant(memory, &tokens));
                let disk_current = match auth::load_tokens(&self.data_dir) {
                    Ok(Some(disk)) => same_grant(&disk, &tokens),
                    Ok(None) => true,
                    Err(_) => false,
                };
                if !memory_current || !disk_current {
                    return Err(SpotifyError::InvalidGrant(message));
                }
                if logout_pending(&self.data_dir) {
                    // A sign-out won the race: clear this grant and never
                    // recreate its token file.
                    *self.lock(&self.tokens) = None;
                    *self.lock(&self.profile) = None;
                    return Err(SpotifyError::InvalidGrant(
                        "signed out while refreshing".into(),
                    ));
                }
                *self.lock(&self.tokens) = None;
                *self.lock(&self.profile) = None;
                *self.lock(&self.ap_session) = None;
                *self.lock(&self.username) = None;
                *self.lock(&self.country_code) = None;
                // Account-scoped responses must not outlive the grant.
                self.cache.clear();
                // `logged_in` is a `&mut self` mirror and cannot be updated
                // here; every consumer uses `is_logged_in()`.
                let cleanup = finish_logout(&self.data_dir);
                Err(match cleanup {
                    Ok(()) => SpotifyError::InvalidGrant(message),
                    Err(err) => SpotifyError::InvalidGrant(format!("{message} ({err})")),
                })
            }
            Err(other) => Err(other),
        }
    }

    /// Web API client using the current bearer token.
    pub fn web_api(&self) -> Result<SpotifyWebApi, SpotifyError> {
        self.refresh_if_needed()?;
        self.web_api_with_base(crate::web_api::SPOTIFY_API_BASE)
    }

    /// [`SpotifyClient::web_api`] against explicit token and API endpoints.
    pub fn web_api_at(
        &self,
        token_url: &str,
        api_base: &str,
    ) -> Result<SpotifyWebApi, SpotifyError> {
        self.refresh_if_needed_at(token_url)?;
        self.web_api_with_base(api_base)
    }

    /// Builds the API client from the current token without refreshing.
    fn web_api_with_base(&self, api_base: &str) -> Result<SpotifyWebApi, SpotifyError> {
        let token = self
            .lock(&self.tokens)
            .as_ref()
            .map(|tokens| tokens.access_token.clone())
            .ok_or_else(|| SpotifyError::Auth("not logged in".into()))?;
        Ok(
            SpotifyWebApi::new(self.http.clone(), Arc::clone(&self.cache), token)
                .with_base_url(api_base)
                // A detached background refresh would outlive a logout and
                // write the old account's data into the shared cache.
                .with_refresh_mode(RefreshMode::Blocking),
        )
    }

    /// Persists the current settings to `<data_dir>/settings.bin`.
    pub fn save_settings(&self) -> Result<(), StoreError> {
        SettingsStore::save(&self.data_dir, &self.settings)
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

fn profile_path(data_dir: &Path) -> PathBuf {
    data_dir.join(PROFILE_FILE)
}

fn save_profile(data_dir: &Path, profile: &UserProfile) -> Result<(), SpotifyError> {
    secure_file::write_atomic_private(&profile_path(data_dir), &profile.to_bytes())?;
    Ok(())
}

fn load_profile(data_dir: &Path) -> Result<Option<UserProfile>, StoreError> {
    let Some(bytes) = secure_file::read_optional(&profile_path(data_dir))? else {
        return Ok(None);
    };
    Ok(Some(UserProfile::from_bytes(&bytes)?))
}

fn delete_profile(data_dir: &Path) -> Result<(), SpotifyError> {
    secure_file::remove_if_exists(&profile_path(data_dir))?;
    Ok(())
}

/// Removes every persisted credential: tokens, pending PKCE and profile.
fn delete_credentials(data_dir: &Path) -> Result<(), SpotifyError> {
    let tokens = auth::delete_tokens(data_dir);
    let pkce = secure_file::remove_if_exists(&data_dir.join(auth::PKCE_FILE));
    let profile = delete_profile(data_dir);
    tokens?;
    pkce?;
    profile
}

/// True when a previous logout could not remove its credential files.
///
/// A token file newer than the marker means a later login superseded the
/// sign-out decision; the marker is then retired instead of blocking it.
fn logout_pending(data_dir: &Path) -> bool {
    let marker = logout_marker_path(data_dir);
    let Ok(marker_meta) = std::fs::metadata(&marker) else {
        return false;
    };
    let tokens = data_dir.join(auth::TOKENS_FILE);
    if let (Ok(marker_time), Ok(tokens_time)) = (
        marker_meta.modified(),
        std::fs::metadata(&tokens).and_then(|meta| meta.modified()),
    ) {
        if tokens_time > marker_time {
            let _ = std::fs::remove_file(&marker);
            return false;
        }
    }
    true
}

/// Retries the deletion behind a pending sign-out; returns whether it is
/// still pending. A login in progress owns the PKCE file and is never deleted.
fn retry_pending_logout(data_dir: &Path) -> bool {
    if !logout_pending(data_dir) {
        return false;
    }
    let pkce_pending = !matches!(auth::load_pending_pkce(data_dir), Ok(None));
    if !pkce_pending && delete_credentials(data_dir).is_ok() {
        let _ = secure_file::remove_if_exists(&logout_marker_path(data_dir));
    }
    logout_pending(data_dir)
}

fn logout_marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOGOUT_MARKER)
}

/// Deletes every credential, recording a durable sign-out on failure.
fn finish_logout(data_dir: &Path) -> Result<(), SpotifyError> {
    match delete_credentials(data_dir) {
        Ok(()) => {
            let _ = secure_file::remove_if_exists(&logout_marker_path(data_dir));
            // The unlink itself must reach durable storage: otherwise a crash
            // can roll it back and the next launch restores the grant.
            sync_data_dir(data_dir);
            Ok(())
        }
        Err(err) => {
            // The marker keeps a restart from restoring what the user just
            // signed out of, even though deletion failed.
            match secure_file::write_atomic_private(&logout_marker_path(data_dir), b"1") {
                Ok(()) => Err(SpotifyError::Auth(format!(
                    "credentials could not be deleted ({err}); sign-out is remembered, retry later"
                ))),
                Err(marker_err) => Err(SpotifyError::Auth(format!(
                    "credentials could not be deleted ({err}) or recorded ({marker_err})"
                ))),
            }
        }
    }
}

/// Two token records belong to the same grant.
fn same_grant(a: &AuthTokens, b: &AuthTokens) -> bool {
    a.access_token == b.access_token && a.refresh_token == b.refresh_token
}

/// Syncs the data directory so deletions are durable.
fn sync_data_dir(data_dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = std::fs::File::open(data_dir) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    let _ = data_dir;
}

/// [`same_grant`] for optional records (absent equals absent).
fn same_optional_grant(a: Option<&AuthTokens>, b: Option<&AuthTokens>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => same_grant(a, b),
        _ => false,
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

        let url = client.try_begin_oauth_url().expect("configured client id");
        assert!(url.starts_with("https://accounts.spotify.com/authorize?"));
        assert!(url.contains("client_id=my-client-id"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(client.pending_pkce().is_some());
    }

    #[test]
    fn load_home_feed_prefers_cached_tlv() {
        let dir = TempDir::new("client-cached-feed");
        let mut client = client(&dir);
        let mut feed = build_demo_home();
        feed.greeting = "Cached greeting".into();
        client
            .cache
            .insert(HOME_FEED_CACHE_KEY.into(), feed.to_bytes(), 60);
        // Demo mode never serves account data from the cache...
        assert_eq!(client.load_home_feed().greeting, build_demo_home().greeting);
        // ...but outside demo mode the cached account data is used.
        client.settings.demo_mode = false;
        assert_eq!(client.load_home_feed().greeting, "Cached greeting");
    }

    #[test]
    fn handle_oauth_redirect_at_stores_tokens_and_profile() {
        use crate::test_support::TestHttpServer;

        let server = TestHttpServer::spawn(|head| {
            let request_line = head.lines().next().unwrap_or("");
            if request_line.starts_with("POST /api/token") {
                (
                    200,
                    Vec::new(),
                    br#"{"access_token":"AT","token_type":"Bearer","expires_in":3600,"refresh_token":"RT"}"#
                        .to_vec(),
                )
            } else if request_line.starts_with("GET /v1/me") {
                (
                    200,
                    Vec::new(),
                    br#"{"id":"user-1","display_name":"User One"}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });

        let dir = TempDir::new("client-login");
        let settings = AppSettings {
            client_id: "client-1".into(),
            ..AppSettings::default()
        };
        let mut client = SpotifyClient::new(dir.path().to_path_buf(), settings);
        let _url = client.try_begin_oauth_url().expect("configured client id");
        let state = client.pending_pkce().expect("pending pkce").state;
        let redirect = format!("spotifast://callback?code=auth-code&state={state}");
        let profile = client
            .handle_oauth_redirect_at(&server.url("/api/token"), &server.url("/v1"), &redirect)
            .expect("redirect handled");
        assert_eq!(profile.id, "user-1");
        assert!(client.logged_in);
        assert!(client.is_logged_in());
        assert_eq!(
            client.tokens().unwrap().refresh_token.as_deref(),
            Some("RT")
        );
        // Tokens and profile are persisted for the next app start.
        assert!(auth::load_tokens(dir.path()).unwrap().is_some());
        assert_eq!(client.profile(), Some(profile));
        // The pending challenge is consumed.
        assert!(client.pending_pkce().is_none());
    }

    #[test]
    fn stale_callback_cannot_consume_a_newer_persisted_attempt() {
        let dir = TempDir::new("client-pkce-newest");
        let mut client = client(&dir);
        let older = PkceChallenge::generate().unwrap();
        let newer = PkceChallenge::generate().unwrap();
        *client.lock(&client.pkce) = Some(older.clone());
        auth::save_pending_pkce(dir.path(), &newer).unwrap();

        let redirect = format!("spotifast://callback?code=c&state={}", older.state);
        let err = client
            .handle_oauth_redirect_at(
                "http://127.0.0.1:9/api/token",
                "http://127.0.0.1:9/v1",
                &redirect,
            )
            .unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)), "{err}");
        // The newer attempt is untouched and can still complete.
        assert_eq!(auth::take_pending_pkce(dir.path()).unwrap(), Some(newer));
    }

    #[test]
    fn handle_oauth_redirect_requires_pending_challenge() {
        let dir = TempDir::new("client-login-missing");
        let mut client = client(&dir);
        let err = client
            .handle_oauth_redirect_at(
                "http://127.0.0.1:9/api/token",
                "http://127.0.0.1:9/v1",
                "spotifast://callback?code=code&state=state",
            )
            .unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)), "{err}");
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
        // The persisted grant is the shared source of truth for the refresh.
        auth::save_tokens(dir.path(), &client.tokens().unwrap()).unwrap();
        assert!(client.refresh_if_needed_at(&token_url).unwrap());
        assert_eq!(client.tokens().unwrap().access_token, "NEW");
        // Not expired any more -> no second refresh.
        assert!(!client.refresh_if_needed_at(&token_url).unwrap());
        server.join().unwrap();
    }

    #[test]
    fn account_switch_reads_me_from_network_and_logout_clears_cache() {
        use crate::test_support::TestHttpServer;
        use std::sync::atomic::{AtomicU64, Ordering};

        let me_calls = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&me_calls);
        let server = TestHttpServer::spawn(move |head| {
            if head.lines().next().unwrap_or("").starts_with("GET /v1/me") {
                match counter.fetch_add(1, Ordering::Relaxed) {
                    0 => (
                        200,
                        Vec::new(),
                        br#"{"id":"user-a","display_name":"User A"}"#.to_vec(),
                    ),
                    _ => (
                        200,
                        Vec::new(),
                        br#"{"id":"user-b","display_name":"User B"}"#.to_vec(),
                    ),
                }
            } else {
                (404, Vec::new(), Vec::new())
            }
        });

        let dir = TempDir::new("client-account-switch");
        let mut client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default());
        let api_base = server.url("/v1");
        let token_url = server.url("/api/token");
        let tokens = |access: &str| AuthTokens {
            access_token: access.into(),
            refresh_token: None,
            expires_at_unix: 4_000_000_000,
            token_type: "Bearer".into(),
            scope: String::new(),
        };

        client.restore_tokens(tokens("AT-A"));
        auth::save_tokens(dir.path(), &tokens("AT-A")).unwrap();
        let api = client.web_api_at(&token_url, &api_base).unwrap();
        assert_eq!(api.get_current_user().unwrap().id, "user-a");

        // A cached /me body from account A must never be served for B.
        client.cache.insert(
            "webapi:fresh:/me".into(),
            br#"{"id":"user-a","display_name":"User A"}"#.to_vec(),
            3600,
        );

        client.logout().expect("logout deletes credentials");
        assert!(!client.is_logged_in());
        assert!(client.profile().is_none());
        assert_eq!(
            client.cache.get("webapi:fresh:/me"),
            None,
            "logout must clear cached account data"
        );
        assert!(!dir.path().join("tokens.bin").exists());

        // A failed credential deletion is surfaced, never swallowed.
        std::fs::create_dir_all(dir.path().join("tokens.bin")).unwrap();
        assert!(client.logout().is_err());
        std::fs::remove_dir_all(dir.path().join("tokens.bin")).unwrap();

        client.restore_tokens(tokens("AT-B"));
        let api = client.web_api_at(&token_url, &api_base).unwrap();
        let profile = api.get_current_user().unwrap();
        assert_eq!(profile.id, "user-b");
        assert_eq!(profile.display_name, "User B");
        assert_eq!(me_calls.load(Ordering::Relaxed), 2, "both reads hit /me");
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

    #[test]
    fn oauth_redirect_round_trip_survives_restart_and_refresh() {
        use crate::test_support::TestHttpServer;
        use std::sync::atomic::{AtomicU64, Ordering};

        // One loopback server: token endpoint (exchange, refresh, dead grant)
        // and `/v1/me`.
        let token_calls = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&token_calls);
        let server = TestHttpServer::spawn(move |head| {
            let request_line = head.lines().next().unwrap_or("");
            if request_line.starts_with("POST /api/token") {
                match counter.fetch_add(1, Ordering::Relaxed) {
                    0 => (
                        200,
                        Vec::new(),
                        br#"{"access_token":"AT1","token_type":"Bearer","expires_in":3600,"refresh_token":"RT1"}"#
                            .to_vec(),
                    ),
                    1 => (
                        200,
                        Vec::new(),
                        br#"{"access_token":"AT2","token_type":"Bearer","expires_in":3600}"#
                            .to_vec(),
                    ),
                    _ => (
                        400,
                        Vec::new(),
                        br#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#
                            .to_vec(),
                    ),
                }
            } else if request_line.starts_with("GET /v1/me") {
                (
                    200,
                    Vec::new(),
                    br#"{"id":"user-1","display_name":"User One","email":null}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });

        let dir = TempDir::new("client-oauth-e2e");
        let data_dir = dir.path().to_path_buf();
        SettingsStore::save(
            &data_dir,
            &AppSettings {
                client_id: "client-1".into(),
                ..AppSettings::default()
            },
        )
        .unwrap();
        let token_url = server.url("/api/token");
        let api_base = server.url("/v1");

        // 1. Begin the flow; the verifier goes to disk and memory.
        let first = SpotifyClient::new(data_dir.clone(), SettingsStore::load(&data_dir).unwrap());
        assert!(first.try_begin_oauth_url().unwrap().contains("state="));
        let state = first.pending_pkce().unwrap().state;
        assert!(data_dir.join("pkce_pending.bin").exists());

        // 2. Process restart: a fresh client on the same data dir finishes the
        //    redirect using the persisted verifier.
        let mut second =
            SpotifyClient::new(data_dir.clone(), SettingsStore::load(&data_dir).unwrap());
        let redirect = format!("spotifast://callback?code=the-code&state={state}");
        let profile = second
            .handle_oauth_redirect_at(&token_url, &api_base, &redirect)
            .expect("redirect handled");
        assert_eq!(profile.id, "user-1");
        assert_eq!(profile.display_name, "User One");
        assert!(second.logged_in);
        assert!(second.is_logged_in());
        assert_eq!(second.profile(), Some(profile));
        assert!(!data_dir.join("pkce_pending.bin").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in ["tokens.bin", "profile.bin"] {
                let mode = std::fs::metadata(data_dir.join(file))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "{file} must be owner-only");
            }
        }

        // 3. Replaying the same redirect fails: the verifier is consumed once.
        assert!(second
            .handle_oauth_redirect_at(&token_url, &api_base, &redirect)
            .is_err());
        assert_eq!(token_calls.load(Ordering::Relaxed), 1);

        // 4. Another restart restores the session from disk.
        let mut third =
            SpotifyClient::new(data_dir.clone(), SettingsStore::load(&data_dir).unwrap());
        assert!(third.restore_persisted_session().unwrap());
        assert!(third.is_logged_in());
        assert_eq!(third.profile().unwrap().display_name, "User One");

        // 5. Expired access token -> refresh rotates tokens.bin.
        third.restore_tokens(AuthTokens {
            access_token: "AT1".into(),
            refresh_token: Some("RT1".into()),
            expires_at_unix: 1,
            token_type: "Bearer".into(),
            scope: String::new(),
        });
        assert!(third.refresh_if_needed_at(&token_url).unwrap());
        // A refresh response without a refresh token keeps the old one, in
        // memory and on disk.
        assert_eq!(
            third.tokens().unwrap().refresh_token.as_deref(),
            Some("RT1")
        );
        assert_eq!(
            auth::load_tokens(&data_dir).unwrap().unwrap().access_token,
            "AT2"
        );
        assert_eq!(
            auth::load_tokens(&data_dir)
                .unwrap()
                .unwrap()
                .refresh_token
                .as_deref(),
            Some("RT1")
        );

        // 6. Expire the rotated grant (keeping its refresh token) -> dead
        //    refresh token -> InvalidGrant once, credentials discarded.
        let mut expired = third.tokens().unwrap();
        expired.expires_at_unix = 1;
        third.restore_tokens(expired);
        third
            .cache
            .insert("webapi:fresh:/me".into(), b"revoked".to_vec(), 3600);
        let err = third.refresh_if_needed_at(&token_url).unwrap_err();
        assert!(matches!(err, SpotifyError::InvalidGrant(_)), "{err}");
        assert!(third.tokens().is_none());
        assert!(!third.is_logged_in());
        assert!(third.profile().is_none());
        assert_eq!(third.cache.get("webapi:fresh:/me"), None);
        assert!(!data_dir.join("tokens.bin").exists());
        assert!(!data_dir.join("profile.bin").exists());
    }
}
