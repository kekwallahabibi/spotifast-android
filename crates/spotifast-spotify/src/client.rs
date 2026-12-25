//! Unified Spotify facade used by the UI.
//!
//! It owns the HTTP client, the tiered cache, optional OAuth tokens and an
//! optional Access Point session. Cached responses keep the app usable
//! offline; nothing is synthesized when the cache has no entry.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use spotifast_net::http::HttpClient;
use spotifast_store::cache::TieredCache;
use spotifast_store::model::{
    Album, AppSettings, Artist, HomeFeed, PlaybackDevice, Playlist, RemotePlaybackState,
    RepeatMode, TlvCodec, Track, UserProfile,
};
use spotifast_store::secure_file::{self, SettingsStore};
use spotifast_store::StoreError;

use crate::ap::{self, ApEndpoint, ApSession, ApWelcome};
use crate::auth::{
    self, authorize_url, AuthTokens, OAuthConfig, PkceChallenge, DEFAULT_REDIRECT_URI,
    DEFAULT_SCOPES, SPOTIFY_TOKEN_URL,
};
use crate::cdn::CdnChunkFetcher;
use crate::web_api::{
    RateLimitState, RateLimitUntil, RefreshMode, SpotifyWebApi, SPOTIFY_API_BASE,
};
use crate::SpotifyError;

/// File name of the cached [`UserProfile`] inside the data directory.
const PROFILE_FILE: &str = "profile.bin";
/// Marker written when a logout could not delete its credential files.
///
/// It is the durable sign-out decision: a restart must not resurrect the
/// grant the user signed out of.
const LOGOUT_MARKER: &str = "logout_pending.marker";
/// Marker value for a full sign-out (tokens, PKCE, profile).
const LOGOUT_MARKER_FULL: &[u8] = b"1";
/// Marker value for automatic cleanup of a rejected grant (tokens, profile
/// only): a pending authorization owned by another client must survive.
const LOGOUT_MARKER_GRANT_ONLY: &[u8] = b"grant";

/// Unified Spotify client: instant cached reads, background refresh, live
/// search and audio source resolution.
///
/// Every method takes `&self` so one instance can be shared as
/// `Arc<SpotifyClient>` between the UI and its data worker. Mutable state sits
/// behind short-lived locks; none is held across network I/O.
pub struct SpotifyClient {
    /// Two-tier cache shared by the Web API, CDN and offline content.
    pub cache: Arc<TieredCache>,
    /// User settings (client id, perf HUD, disk cache size) behind a short lock.
    settings: Mutex<AppSettings>,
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
    /// Shared Web API `429` cooldown across every client built from this one.
    rate_limit_until: RateLimitUntil,
    /// Serializes grant transitions (logout/account clear) with commits that
    /// write account-scoped identity (profile recovery), so a logout cannot
    /// land between a "grant unchanged" check and its write.
    session_lock: Mutex<()>,
    /// Token endpoint (production unless overridden for loopback tests).
    token_url: String,
    /// Web API origin (production unless overridden for loopback tests).
    api_base: String,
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
            settings: Mutex::new(settings),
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
            rate_limit_until: Arc::new(Mutex::new(RateLimitState::default())),
            session_lock: Mutex::new(()),
            token_url: SPOTIFY_TOKEN_URL.to_string(),
            api_base: SPOTIFY_API_BASE.to_string(),
        }
    }

    /// Points OAuth and Web API traffic at another origin (loopback tests).
    ///
    /// This keeps the exact production code path (`SpotifyClient` +
    /// [`SpotifyWebApi`]) while `spotifast-ui`'s E2E tests run against a local
    /// server; no `_at` duplicate of each endpoint is needed.
    pub fn with_endpoints(
        mut self,
        token_url: impl Into<String>,
        api_base: impl Into<String>,
    ) -> Self {
        self.token_url = token_url.into();
        self.api_base = api_base.into();
        self
    }

    /// Snapshot of the persisted settings.
    pub fn settings(&self) -> AppSettings {
        self.lock(&self.settings).clone()
    }

    /// Applies `update` to the settings under one short critical section.
    pub fn update_settings(&self, update: impl FnOnce(&mut AppSettings)) {
        update(&mut self.lock(&self.settings));
    }

    /// Configured Spotify client id (public PKCE config, not a secret).
    pub fn client_id(&self) -> String {
        self.lock(&self.settings).client_id.clone()
    }

    /// Whether the performance HUD is enabled.
    pub fn show_perf_hud(&self) -> bool {
        self.lock(&self.settings).show_perf_hud
    }

    /// Configured disk cache size in MiB.
    pub fn disk_cache_mb(&self) -> u32 {
        self.lock(&self.settings).disk_cache_mb
    }

    /// Overall cache hit ratio in percent.
    pub fn cache_hit_pct(&self) -> f64 {
        self.cache.stats().hit_pct()
    }

    /// Starts the OAuth PKCE flow, persisting the verifier so an in-flight
    /// login survives a process restart.
    pub fn try_begin_oauth_url(&self) -> Result<String, SpotifyError> {
        if self.client_id().trim().is_empty() {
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
            client_id: self.client_id(),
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

    /// Whether the held grant includes `scope`.
    ///
    /// No grant means no scope. An empty stored scope means the token
    /// response omitted it (unknown), so it is treated as granted; only a
    /// known-missing scope is refused.
    pub fn has_scope(&self, scope: &str) -> bool {
        let tokens = self.lock(&self.tokens);
        tokens.as_ref().is_some_and(|tokens| {
            tokens.scope.is_empty()
                || tokens
                    .scope
                    .split_whitespace()
                    .any(|granted| granted == scope)
        })
    }

    /// Stable fingerprint of the held grant, for change detection.
    ///
    /// FNV-1a over the refresh token (or access token). It is a non-secret,
    /// in-memory comparison value only: never logged, rendered or persisted.
    /// (FNV is not a cryptographic hash; it is used because it only has to
    /// distinguish grants within one process.)
    pub fn grant_fingerprint(&self) -> Option<u64> {
        self.tokens().map(|tokens| {
            let source = tokens
                .refresh_token
                .as_deref()
                .unwrap_or(&tokens.access_token);
            let mut hash = 0xcbf2_9ce4_8422_2325u64;
            for byte in source.bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash
        })
    }

    /// Cached profile of the signed-in account, if known.
    pub fn profile(&self) -> Option<UserProfile> {
        self.lock(&self.profile).clone()
    }

    /// Restores a persisted login (tokens plus cached profile) from disk.
    ///
    /// Returns whether tokens were found; a missing file is not an error.
    pub fn restore_persisted_session(&self) -> Result<bool, SpotifyError> {
        if self.retry_pending_logout() {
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
        self.unpersisted_grant
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(profile) = profile {
            self.set_username(&profile.id);
            *self.lock(&self.profile) = Some(profile);
        }
        Ok(true)
    }

    /// Injects tokens into the in-memory session without touching disk.
    pub fn restore_tokens(&self, tokens: AuthTokens) {
        *self.lock(&self.tokens) = Some(tokens);
    }

    /// Re-synchronizes this client with the persisted session.
    ///
    /// Several activities can each own a `SpotifyClient` over the same data
    /// directory, so the files on disk are the shared source of truth: a
    /// grant written by a callback activity is adopted here, and a logout in
    /// another activity clears this one instead of leaving a stale token.
    pub fn reconcile_persisted_session(&self) -> Result<(), SpotifyError> {
        // Another activity may have retired the cache namespace.
        self.cache.refresh_namespace();
        if self.retry_pending_logout() {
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
    fn clear_account_state(&self) {
        // Serialized with commits that write account-scoped identity, so one
        // cannot recreate what this just cleared.
        let _session = self.lock(&self.session_lock);
        self.clear_account_state_locked();
    }

    /// [`SpotifyClient::clear_account_state`] for a caller already holding the
    /// session lock.
    fn clear_account_state_locked(&self) {
        *self.lock(&self.tokens) = None;
        *self.lock(&self.profile) = None;
        *self.lock(&self.username) = None;
        *self.lock(&self.country_code) = None;
        *self.lock(&self.ap_session) = None;
        {
            let mut cooldown = self.lock(&self.rate_limit_until);
            cooldown.until = None;
            // A handle from the retired session can no longer arm it.
            cooldown.epoch += 1;
        }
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
    pub fn logout(&self) -> Result<(), SpotifyError> {
        // Held across the ownership decision, the clear and the file deletion:
        // a refresh committing in between can no longer leave a usable grant
        // on disk after sign-out.
        let _session = self.lock(&self.session_lock);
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
        self.clear_account_state_locked();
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

    /// Handles the OAuth redirect end to end against this client's endpoints.
    pub fn handle_oauth_redirect(&self, uri: &str) -> Result<UserProfile, SpotifyError> {
        let token_url = self.token_url.clone();
        let api_base = self.api_base.clone();
        self.handle_oauth_redirect_at(&token_url, &api_base, uri)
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
        &self,
        token_url: &str,
        api_base: &str,
        uri: &str,
    ) -> Result<UserProfile, SpotifyError> {
        let config = self.oauth_config();
        // 1. Validate against the newest pending attempt before consuming it.
        //    The persisted file is the shared newest attempt; a local copy
        //    without its persisted record was already consumed (or deleted)
        //    by another instance and must never be replayed (R-AUTH-3).
        let persisted_peek = auth::load_pending_pkce(&self.data_dir)?;
        let newest = match persisted_peek {
            Some(newest) => newest,
            None => {
                let _ = self.lock(&self.pkce).take();
                return Err(SpotifyError::Auth("no pending PKCE challenge".into()));
            }
        };
        let code = auth::parse_oauth_redirect(uri, &config.redirect_uri, &newest.state)?;

        // 2. Claim exactly once, then confirm the claim is the validated one.
        let persisted = auth::take_pending_pkce(&self.data_dir)?;
        let _ = self.lock(&self.pkce).take();
        let pkce =
            persisted.ok_or_else(|| SpotifyError::Auth("no pending PKCE challenge".into()))?;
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
        let tokens = auth::exchange_code_at(&self.http, token_url, &config, &code, &pkce.verifier)
            .map_err(|err| match err {
                // The token endpoint rejecting the exchange is the one stage
                // where Client ID / redirect advice is correct. Later stages
                // (the /me fetch) keep their own error.
                SpotifyError::Api { status, .. } if status == 400 || status == 401 => {
                    SpotifyError::Auth(format!("token endpoint rejected the login ({status})"))
                }
                other => other,
            })?;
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
        saved?;
        // Only a durably saved grant may retire the sign-out marker.
        let _ = secure_file::remove_if_exists(&logout_marker_path(&self.data_dir));

        // The grant snapshot and the API bearer are captured together under
        // the session lock: reconciliation cannot switch accounts between
        // them, so the /me response is validated against exactly the grant
        // that authenticated it.
        self.refresh_if_needed_at(token_url)?;
        let (api, grant_used) = {
            let _session = self.lock(&self.session_lock);
            let namespace = self.cache.namespace();
            let epoch = self.lock(&self.rate_limit_until).epoch;
            let grant = self
                .tokens()
                .ok_or_else(|| SpotifyError::Auth("not logged in".into()))?;
            let api = self.web_api_with_token(api_base, &grant.access_token, namespace, epoch)?;
            (api, grant)
        };
        let profile = api.get_current_user()?;
        // The callback is not the only writer of account identity: a logout
        // or a second activity's login can land while /me is in flight. The
        // profile is committed only while the same grant still owns memory
        // and disk, and no sign-out is pending.
        let _session = self.lock(&self.session_lock);
        let memory_owned = self
            .tokens()
            .as_ref()
            .is_some_and(|now| same_grant(now, &grant_used));
        let disk_owned = match auth::load_tokens(&self.data_dir) {
            Ok(Some(disk)) => same_grant(&disk, &grant_used),
            Ok(None) => false,
            Err(_) => false,
        };
        if !memory_owned || !disk_owned || logout_pending(&self.data_dir) {
            return Err(SpotifyError::Auth(
                "session changed during login; the profile was discarded".into(),
            ));
        }
        save_profile(&self.data_dir, &profile)?;
        self.set_username(&profile.id);
        *self.lock(&self.profile) = Some(profile.clone());
        Ok(profile)
    }

    /// Refreshes the access token if it is expired. Returns whether it did.
    pub fn refresh_if_needed(&self) -> Result<bool, SpotifyError> {
        self.refresh_if_needed_at(&self.token_url)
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
            Ok(mut refreshed) => {
                if refreshed.scope.is_empty() {
                    // A refresh response may omit `scope`: keep the known
                    // grant scopes instead of replacing them with "unknown".
                    refreshed.scope = tokens.scope.clone();
                }
                // Serialize the commit with a sign-out: `clear_account_state`
                // takes the same lock, so a completed logout can never be
                // reversed by this install (and the event thread never waits
                // on the token HTTP call, which holds only `refresh_lock`).
                let _session = self.lock(&self.session_lock);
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
                let _session = self.lock(&self.session_lock);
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
                {
                    let mut cooldown = self.lock(&self.rate_limit_until);
                    cooldown.until = None;
                    cooldown.epoch += 1;
                }
                // Account-scoped responses must not outlive the grant, but a
                // pending authorization another client started is not part of
                // this grant and must survive (R-AUTH-4).
                self.cache.clear();
                let cleanup = finish_grant_cleanup(&self.data_dir);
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
        self.web_api_with_base(&self.api_base)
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
        // Namespace, cooldown epoch and bearer are read under one session
        // lock: a logout between the reads then leaves no token (an error)
        // instead of pairing an old bearer with the successor's namespace or
        // epoch (R-AUTH-14). The lock is released before any network I/O.
        let (namespace, epoch, token) = {
            let _session = self.lock(&self.session_lock);
            let namespace = self.cache.namespace();
            let epoch = self.lock(&self.rate_limit_until).epoch;
            let token = self
                .lock(&self.tokens)
                .as_ref()
                .map(|tokens| tokens.access_token.clone())
                .ok_or_else(|| SpotifyError::Auth("not logged in".into()))?;
            (namespace, epoch, token)
        };
        self.web_api_with_token(api_base, &token, namespace, epoch)
    }

    /// Builds an API client around one explicit bearer token and the account
    /// snapshot (namespace, cooldown epoch) captured before that token was read.
    fn web_api_with_token(
        &self,
        api_base: &str,
        token: &str,
        namespace: String,
        epoch: u64,
    ) -> Result<SpotifyWebApi, SpotifyError> {
        Ok(
            SpotifyWebApi::new(self.http.clone(), Arc::clone(&self.cache), token)
                .with_namespace(namespace)
                .with_base_url(api_base)
                .with_rate_limiter(Arc::clone(&self.rate_limit_until))
                .with_rate_limit_epoch(epoch)
                // A detached background refresh would outlive a logout and
                // write the old account's data into the shared cache.
                .with_refresh_mode(RefreshMode::Blocking),
        )
    }

    /// Persists the current settings to `<data_dir>/settings.bin`.
    pub fn save_settings(&self) -> Result<(), StoreError> {
        SettingsStore::save(&self.data_dir, &self.settings())
    }

    /// Persists a caller-provided settings snapshot without touching shared
    /// runtime configuration (the snapshot is saved as given, atomically
    /// under the store's own serialization).
    pub fn save_settings_snapshot(&self, settings: &AppSettings) -> Result<(), StoreError> {
        SettingsStore::save(&self.data_dir, settings)
    }

    /// Live search through the Web API.
    pub fn search_live(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<spotifast_store::model::SearchResults, SpotifyError> {
        self.web_api()?.search(query, limit)
    }

    /// Home feed (recently played, playlists, saved albums) through the Web API.
    pub fn fetch_home_feed_live(&self) -> Result<HomeFeed, SpotifyError> {
        self.web_api()?.get_home_feed()
    }

    /// One page of liked songs.
    pub fn fetch_saved_tracks_live(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Track>, SpotifyError> {
        self.web_api()?.get_saved_tracks(limit, offset)
    }

    /// One page of the user's playlists.
    pub fn fetch_playlists_live(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Playlist>, SpotifyError> {
        self.web_api()?.get_user_playlists(limit, offset)
    }

    /// One page of saved albums.
    pub fn fetch_saved_albums_live(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Album>, SpotifyError> {
        self.web_api()?.get_saved_albums(limit, offset)
    }

    /// One page of tracks of a playlist.
    pub fn fetch_playlist_tracks_live(
        &self,
        playlist_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Track>, SpotifyError> {
        self.web_api()?
            .get_playlist_tracks(playlist_id, limit, offset)
    }

    /// One album including its embedded tracks.
    pub fn fetch_album_live(&self, album_id: &str) -> Result<Album, SpotifyError> {
        self.web_api()?.get_album(album_id)
    }

    /// Artist profile plus its albums/singles.
    pub fn fetch_artist_detail_live(
        &self,
        artist_id: &str,
    ) -> Result<(Artist, Vec<Album>), SpotifyError> {
        let api = self.web_api()?;
        let artist = api.get_artist(artist_id)?;
        let albums = api.get_artist_albums(artist_id, 20)?;
        Ok((artist, albums))
    }

    // -- Spotify Connect remote control (P2) -------------------------------
    //
    // Every method goes through `web_api()`, so it inherits the token
    // snapshot binding (R-AUTH-14), the serialized refresh (R-AUTH-5) and the
    // shared 429 cooldown. Nothing here plays audio in the app: the Web API
    // only controls an already-active device (Rule 1).

    /// Connect devices of the account (never cached).
    pub fn fetch_devices_live(&self) -> Result<Vec<PlaybackDevice>, SpotifyError> {
        self.web_api()?.get_devices()
    }

    /// Playback state of the active device; `Ok(None)` when nothing is active.
    pub fn fetch_playback_state_live(&self) -> Result<Option<RemotePlaybackState>, SpotifyError> {
        self.web_api()?.get_playback_state()
    }

    /// Starts or resumes remote playback of `uris` on the active device.
    pub fn remote_play_live(&self, uris: Option<&[String]>) -> Result<(), SpotifyError> {
        self.web_api()?.player_play(None, uris, None, None)
    }

    /// Pauses remote playback on the active device.
    pub fn remote_pause_live(&self) -> Result<(), SpotifyError> {
        self.web_api()?.player_pause(None)
    }

    /// Skips to the next track on the active device.
    pub fn remote_next_live(&self) -> Result<(), SpotifyError> {
        self.web_api()?.player_next(None)
    }

    /// Skips to the previous track on the active device.
    pub fn remote_previous_live(&self) -> Result<(), SpotifyError> {
        self.web_api()?.player_previous(None)
    }

    /// Seeks the active device to `position_ms`.
    pub fn remote_seek_live(&self, position_ms: u32) -> Result<(), SpotifyError> {
        self.web_api()?.player_seek(position_ms, None)
    }

    /// Enables or disables shuffle on the active device.
    pub fn remote_set_shuffle_live(&self, enabled: bool) -> Result<(), SpotifyError> {
        self.web_api()?.player_set_shuffle(enabled)
    }

    /// Sets the repeat mode of the active device.
    pub fn remote_set_repeat_live(&self, mode: RepeatMode) -> Result<(), SpotifyError> {
        self.web_api()?.player_set_repeat(mode)
    }

    /// Sets the volume of the active device (`0..=100`).
    pub fn remote_set_volume_live(&self, volume_percent: u8) -> Result<(), SpotifyError> {
        self.web_api()?.player_set_volume(volume_percent)
    }

    /// Transfers playback to `device_id`.
    pub fn remote_transfer_live(&self, device_id: &str) -> Result<(), SpotifyError> {
        self.web_api()?.player_transfer(device_id)
    }

    /// Saves or removes a liked track; returns the new liked state.
    pub fn toggle_like_live(
        &self,
        track_id: &str,
        currently_liked: bool,
    ) -> Result<bool, SpotifyError> {
        self.web_api()?.toggle_like(track_id, currently_liked)
    }

    /// Appends one track URI to a playlist.
    pub fn add_track_to_playlist_live(
        &self,
        playlist_id: &str,
        track_uri: &str,
    ) -> Result<(), SpotifyError> {
        self.web_api()?
            .add_track_to_playlist(playlist_id, track_uri)
    }

    /// Creates a playlist on the signed-in account.
    pub fn create_playlist_live(
        &self,
        name: &str,
        description: &str,
        public: bool,
    ) -> Result<Playlist, SpotifyError> {
        self.web_api()?.create_playlist(name, description, public)
    }

    /// Artwork bytes through the live Web API client (cached, HTTPS-only).
    pub fn fetch_artwork_live(&self, url: &str) -> Result<Vec<u8>, SpotifyError> {
        self.fetch_artwork_bytes(url)
    }

    /// Cache-backed artwork fetch behind [`SpotifyClient::fetch_artwork_live`].
    fn fetch_artwork_bytes(&self, url: &str) -> Result<Vec<u8>, SpotifyError> {
        self.web_api()?.fetch_artwork(url)
    }

    /// Fetches `/me` and persists `profile.bin` when no profile is known yet.
    ///
    /// Closes the P0 gap where a grant-only login stayed profile-less until the
    /// next login. Compare-before-commit (R-AUTH-9): the result is discarded
    /// when the grant changed or a sign-out is pending while `/me` was in
    /// flight, so a cached profile is never paired with another account
    /// (R-AUTH-10).
    pub fn recover_profile_if_missing(&self) -> Result<Option<UserProfile>, SpotifyError> {
        if let Some(profile) = self.profile() {
            return Ok(Some(profile));
        }
        if !self.is_logged_in() {
            return Ok(None);
        }
        self.refresh_if_needed()?;
        // One snapshot binds the bearer to the grant it is validated against:
        // reading the grant afterwards could describe a later account. The
        // snapshot is taken under the session lock so reconciliation cannot
        // replace the account between the reads (released before network I/O).
        let (namespace, epoch, grant_before) = {
            let _session = self.lock(&self.session_lock);
            let namespace = self.cache.namespace();
            let epoch = self.lock(&self.rate_limit_until).epoch;
            let grant = self
                .tokens()
                .ok_or_else(|| SpotifyError::Auth("not logged in".into()))?;
            (namespace, epoch, grant)
        };
        let api =
            self.web_api_with_token(&self.api_base, &grant_before.access_token, namespace, epoch)?;
        let profile = api.get_current_user()?;
        // The commit is serialized with logout/account clearing: the checks
        // and the write below cannot be split by a sign-out in between.
        let _session = self.lock(&self.session_lock);
        let memory_owned = self
            .tokens()
            .as_ref()
            .is_some_and(|now| same_grant(now, &grant_before));
        // Another activity can replace the disk grant without touching this
        // instance's memory, so the persisted identity is checked too: only an
        // absent file is tolerated (a not-yet-persisted grant).
        let disk_owned = match auth::load_tokens(&self.data_dir) {
            Ok(Some(disk)) => same_grant(&disk, &grant_before),
            Ok(None) => true,
            Err(_) => false,
        };
        if !memory_owned || !disk_owned || logout_pending(&self.data_dir) {
            return Ok(None);
        }
        // Disk first: memory and the persisted copy never disagree.
        save_profile(&self.data_dir, &profile)?;
        *self.lock(&self.username) = Some(profile.id.clone());
        *self.lock(&self.profile) = Some(profile.clone());
        Ok(Some(profile))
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
    pub fn set_username(&self, username: impl Into<String>) {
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
    pub fn authenticate_ap(&self) -> Result<ApWelcome, SpotifyError> {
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
    pub fn request_audio_key(&self, file_id: [u8; 20]) -> Result<[u8; 16], SpotifyError> {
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

    /// Serializes a pending sign-out cleanup with this client's commits.
    fn retry_pending_logout(&self) -> bool {
        let _session = self.lock(&self.session_lock);
        retry_pending_logout_at(&self.data_dir)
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

/// Removes the rejected grant's account-scoped files, leaving any pending
/// authorization (another client's PKCE attempt) untouched.
fn delete_grant_credentials(data_dir: &Path) -> Result<(), SpotifyError> {
    let tokens = auth::delete_tokens(data_dir);
    let profile = delete_profile(data_dir);
    tokens?;
    profile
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
/// still pending. A login in progress owns the PKCE file and is never deleted
/// by a full sign-out retry, while a grant-only cleanup retry runs regardless
/// of that pending authorization and never touches it.
fn retry_pending_logout_at(data_dir: &Path) -> bool {
    if !logout_pending(data_dir) {
        return false;
    }
    let grant_only = matches!(
        std::fs::read(logout_marker_path(data_dir)).as_deref(),
        Ok(LOGOUT_MARKER_GRANT_ONLY)
    );
    if grant_only {
        // Revalidate immediately before deleting: a callback may have saved a
        // fresh grant after the marker was written (a newer tokens.bin retires
        // the marker in logout_pending).
        if logout_pending(data_dir) {
            let _ = finish_grant_cleanup(data_dir);
        }
    } else {
        let pkce_pending = !matches!(auth::load_pending_pkce(data_dir), Ok(None));
        if !pkce_pending && logout_pending(data_dir) {
            let _ = finish_logout(data_dir);
        }
    }
    logout_pending(data_dir)
}

fn logout_marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOGOUT_MARKER)
}

/// Deletes every credential, recording a durable sign-out on failure.
fn finish_logout(data_dir: &Path) -> Result<(), SpotifyError> {
    finish_cleanup(data_dir, delete_credentials, LOGOUT_MARKER_FULL)
}

/// Deletes the rejected grant's credentials, recording the durable sign-out
/// marker on failure. A pending PKCE attempt owned by another client survives.
fn finish_grant_cleanup(data_dir: &Path) -> Result<(), SpotifyError> {
    finish_cleanup(data_dir, delete_grant_credentials, LOGOUT_MARKER_GRANT_ONLY)
}

fn finish_cleanup(
    data_dir: &Path,
    delete: impl FnOnce(&Path) -> Result<(), SpotifyError>,
    marker_value: &'static [u8],
) -> Result<(), SpotifyError> {
    match delete(data_dir) {
        Ok(()) => {
            let _ = secure_file::remove_if_exists(&logout_marker_path(data_dir));
            // The unlink itself must reach durable storage: otherwise a crash
            // can roll it back and the next launch restores the grant.
            sync_data_dir(data_dir);
            Ok(())
        }
        Err(err) => {
            // The marker keeps a restart from restoring what the user just
            // signed out of, even though deletion failed. Its value preserves
            // whether the pending PKCE file belongs to this cleanup.
            match secure_file::write_atomic_private(&logout_marker_path(data_dir), marker_value) {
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

    #[test]
    fn client_is_send_and_sync_for_the_data_worker() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SpotifyClient>();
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
        assert!(!client.is_logged_in());
        assert_eq!(client.client_id(), "my-client-id");
        assert!(!client.show_perf_hud());
        let _cache: &Arc<TieredCache> = &client.cache;

        // Settings are interior-mutable so an `Arc<SpotifyClient>` can be
        // shared with the data worker.
        client.update_settings(|settings| settings.show_perf_hud = true);
        assert!(client.show_perf_hud());
        assert_eq!(client.settings().client_id, "my-client-id");
        let hit_pct = client.cache_hit_pct();
        assert!((0.0..=100.0).contains(&hit_pct));

        let url = client.try_begin_oauth_url().expect("configured client id");
        assert!(url.starts_with("https://accounts.spotify.com/authorize?"));
        assert!(url.contains("client_id=my-client-id"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(client.pending_pkce().is_some());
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
        let client = SpotifyClient::new(dir.path().to_path_buf(), settings);
        let _url = client.try_begin_oauth_url().expect("configured client id");
        let state = client.pending_pkce().expect("pending pkce").state;
        let redirect = format!("spotifast://callback?code=auth-code&state={state}");
        let profile = client
            .handle_oauth_redirect_at(&server.url("/api/token"), &server.url("/v1"), &redirect)
            .expect("redirect handled");
        assert_eq!(profile.id, "user-1");
        assert!(client.is_logged_in());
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
        let client = client(&dir);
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
    fn consumed_persisted_attempt_cannot_be_replayed_from_a_stale_local_copy() {
        let dir = TempDir::new("client-pkce-replay");
        let first = client(&dir);
        let attempt = PkceChallenge::generate().unwrap();
        *first.lock(&first.pkce) = Some(attempt.clone());
        auth::save_pending_pkce(dir.path(), &attempt).unwrap();
        // Another instance claims the shared attempt first.
        assert_eq!(
            auth::take_pending_pkce(dir.path()).unwrap(),
            Some(attempt.clone())
        );

        // The stale local copy must not redeem the same code again.
        let redirect = format!("spotifast://callback?code=c&state={}", attempt.state);
        let err = first
            .handle_oauth_redirect_at(
                "http://127.0.0.1:9/api/token",
                "http://127.0.0.1:9/v1",
                &redirect,
            )
            .unwrap_err();
        assert!(matches!(err, SpotifyError::Auth(_)), "{err}");
        // The unusable local verifier is dropped, not kept for a later try.
        assert!(first.lock(&first.pkce).is_none());
    }

    #[test]
    fn handle_oauth_redirect_requires_pending_challenge() {
        let dir = TempDir::new("client-login-missing");
        let client = client(&dir);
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
            scope: "user-read-private user-read-playback-state".into(),
        });
        // The persisted grant is the shared source of truth for the refresh.
        auth::save_tokens(dir.path(), &client.tokens().unwrap()).unwrap();
        assert!(client.refresh_if_needed_at(&token_url).unwrap());
        let refreshed = client.tokens().unwrap();
        assert_eq!(refreshed.access_token, "NEW");
        // The response omitted `scope`: the known scopes survive the refresh.
        assert_eq!(
            refreshed.scope,
            "user-read-private user-read-playback-state"
        );
        assert!(client.has_scope("user-read-playback-state"));
        assert!(!client.has_scope("user-modify-playback-state"));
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
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default());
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
        let client = client(&dir);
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
        let second = SpotifyClient::new(data_dir.clone(), SettingsStore::load(&data_dir).unwrap());
        let redirect = format!("spotifast://callback?code=the-code&state={state}");
        let profile = second
            .handle_oauth_redirect_at(&token_url, &api_base, &redirect)
            .expect("redirect handled");
        assert_eq!(profile.id, "user-1");
        assert_eq!(profile.display_name, "User One");
        assert!(second.is_logged_in());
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
        let third = SpotifyClient::new(data_dir.clone(), SettingsStore::load(&data_dir).unwrap());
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

    #[test]
    fn invalid_grant_cleanup_keeps_another_clients_pending_authorization() {
        use crate::test_support::TestHttpServer;

        let server = TestHttpServer::spawn(|head| {
            if head
                .lines()
                .next()
                .unwrap_or("")
                .starts_with("POST /api/token")
            {
                (
                    400,
                    Vec::new(),
                    br#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#
                        .to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let dir = TempDir::new("client-invalid-grant-pkce");
        let data_dir = dir.path().to_path_buf();
        let stale = client(&dir);
        let mut expired = AuthTokens {
            access_token: "OLD".into(),
            refresh_token: Some("REVOKED".into()),
            expires_at_unix: 1,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        expired.expires_at_unix = 1;
        stale.restore_tokens(expired);
        auth::save_tokens(dir.path(), &stale.tokens().unwrap()).unwrap();

        // A second client sharing the directory starts an independent login.
        let other = client(&dir);
        let attempt = PkceChallenge::generate().unwrap();
        *other.lock(&other.pkce) = Some(attempt.clone());
        auth::save_pending_pkce(dir.path(), &attempt).unwrap();

        let err = stale
            .refresh_if_needed_at(&server.url("/api/token"))
            .unwrap_err();
        assert!(matches!(err, SpotifyError::InvalidGrant(_)), "{err}");
        assert!(!data_dir.join("tokens.bin").exists());
        // The other client's pending login survives and can still be claimed.
        assert_eq!(
            auth::load_pending_pkce(dir.path()).unwrap(),
            Some(attempt.clone())
        );
        let redirect = format!("spotifast://callback?code=c&state={}", attempt.state);
        let err = other
            .handle_oauth_redirect_at(
                &server.url("/api/token"),
                "http://127.0.0.1:9/v1",
                &redirect,
            )
            .unwrap_err();
        // The exchange reached the token endpoint (invalid_grant), not a
        // missing PKCE record: the attempt was not erased by the cleanup.
        assert!(matches!(err, SpotifyError::InvalidGrant(_)), "{err}");
    }

    fn never_expiring_tokens(access: &str) -> AuthTokens {
        AuthTokens {
            access_token: access.into(),
            refresh_token: None,
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        }
    }

    #[test]
    fn has_scope_reads_the_stored_grant_and_treats_empty_as_unknown() {
        let dir = TempDir::new("client-scope");
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default());
        // No grant: no scope is held.
        assert!(!client.has_scope("user-read-playback-state"));
        let mut tokens = never_expiring_tokens("AT");
        tokens.scope = "user-read-private user-read-playback-state".into();
        client.restore_tokens(tokens);
        assert!(client.has_scope("user-read-playback-state"));
        assert!(!client.has_scope("user-modify-playback-state"));
        // An empty stored scope is unknown, not a denial.
        client.restore_tokens(never_expiring_tokens("AT2"));
        assert!(client.has_scope("user-modify-playback-state"));
    }

    #[test]
    fn with_endpoints_runs_the_production_redirect_path() {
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

        let dir = TempDir::new("client-endpoints");
        let client = SpotifyClient::new(
            dir.path().to_path_buf(),
            AppSettings {
                client_id: "client-1".into(),
                ..AppSettings::default()
            },
        )
        .with_endpoints(server.url("/api/token"), server.url("/v1"));

        client.try_begin_oauth_url().expect("configured client id");
        let state = client.pending_pkce().expect("pending pkce").state;
        let redirect = format!("spotifast://callback?code=code-1&state={state}");
        let profile = client
            .handle_oauth_redirect(&redirect)
            .expect("configured endpoints complete the production path");
        assert_eq!(profile.id, "user-1");
    }

    #[test]
    fn recover_profile_fetches_persists_and_then_stays_cached() {
        use crate::test_support::TestHttpServer;

        let me_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counter = Arc::clone(&me_calls);
        let server = TestHttpServer::spawn(move |head| {
            if head.starts_with("GET /v1/me") {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                (
                    200,
                    Vec::new(),
                    br#"{"id":"user-9","display_name":"User Nine"}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let dir = TempDir::new("client-recover-profile");
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default())
            .with_endpoints(server.url("/api/token"), server.url("/v1"));
        client.restore_tokens(never_expiring_tokens("AT"));

        let profile = client
            .recover_profile_if_missing()
            .expect("profile recovered")
            .expect("logged in");
        assert_eq!(profile.id, "user-9");
        assert_eq!(client.profile(), Some(profile.clone()));
        // Persisted for the next start, with the same bytes the model encodes.
        assert_eq!(load_profile(dir.path()).unwrap(), Some(profile));
        assert!(dir.path().join("profile.bin").exists());

        // Already known: no second /me request.
        assert!(client.recover_profile_if_missing().unwrap().is_some());
        assert_eq!(me_calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn grant_only_sign_out_marker_retries_without_deleting_pending_pkce() {
        let dir = TempDir::new("client-grant-only-retry");
        let data_dir = dir.path();
        let profile = UserProfile {
            id: "user-1".into(),
            display_name: "User One".into(),
        };
        save_profile(data_dir, &profile).unwrap();
        let attempt = PkceChallenge::generate().unwrap();
        auth::save_pending_pkce(data_dir, &attempt).unwrap();
        // A previous grant-only cleanup failed after deleting the tokens:
        // its durable marker carries the scope and the profile remains.
        secure_file::write_atomic_private(&logout_marker_path(data_dir), LOGOUT_MARKER_GRANT_ONLY)
            .unwrap();
        assert!(logout_pending(data_dir));

        assert!(!retry_pending_logout_at(data_dir));
        assert!(!data_dir.join("profile.bin").exists());
        assert!(!logout_marker_path(data_dir).exists());
        assert_eq!(auth::load_pending_pkce(data_dir).unwrap(), Some(attempt));
    }

    #[test]
    fn grant_only_retry_does_not_delete_a_newly_committed_grant() {
        let dir = TempDir::new("client-grant-only-new-grant");
        let data_dir = dir.path();
        let attempt = PkceChallenge::generate().unwrap();
        auth::save_pending_pkce(data_dir, &attempt).unwrap();
        secure_file::write_atomic_private(&logout_marker_path(data_dir), LOGOUT_MARKER_GRANT_ONLY)
            .unwrap();
        // The callback commits a fresh grant after the marker was written.
        let fresh = AuthTokens {
            access_token: "FRESH".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        auth::save_tokens(data_dir, &fresh).unwrap();
        let profile = UserProfile {
            id: "user-1".into(),
            display_name: "User One".into(),
        };
        save_profile(data_dir, &profile).unwrap();

        assert!(!retry_pending_logout_at(data_dir));
        assert_eq!(auth::load_tokens(data_dir).unwrap(), Some(fresh));
        assert_eq!(load_profile(data_dir).unwrap(), Some(profile));
        assert_eq!(auth::load_pending_pkce(data_dir).unwrap(), Some(attempt));
        assert!(!logout_marker_path(data_dir).exists());
    }

    #[test]
    fn recover_profile_discards_result_when_sign_out_is_pending() {
        use crate::test_support::TestHttpServer;

        let data_dir = TempDir::new("client-recover-signout");
        let marker_dir = data_dir.path().to_path_buf();
        let server = TestHttpServer::spawn(move |head| {
            if head.starts_with("GET /v1/me") {
                // A sign-out lands while /me is in flight.
                std::fs::write(marker_dir.join("logout_pending.marker"), b"1").unwrap();
                (
                    200,
                    Vec::new(),
                    br#"{"id":"user-1","display_name":"User One"}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let client = SpotifyClient::new(data_dir.path().to_path_buf(), AppSettings::default())
            .with_endpoints(server.url("/api/token"), server.url("/v1"));
        client.restore_tokens(never_expiring_tokens("AT"));

        assert_eq!(client.recover_profile_if_missing().unwrap(), None);
        assert_eq!(client.profile(), None);
        assert!(!data_dir.path().join("profile.bin").exists());
    }

    #[test]
    fn rate_limit_cooldown_is_shared_and_cleared_by_logout() {
        use crate::test_support::TestHttpServer;

        let server = TestHttpServer::spawn(move |_head| {
            (
                429,
                vec![("Retry-After".to_string(), "30".to_string())],
                br#"{"error":{"status":429}}"#.to_vec(),
            )
        });
        let dir = TempDir::new("client-cooldown");
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default())
            .with_endpoints(server.url("/api/token"), server.url("/v1"));
        client.restore_tokens(never_expiring_tokens("AT"));

        assert!(matches!(
            client.fetch_saved_tracks_live(10, 0).unwrap_err(),
            SpotifyError::RateLimited { .. }
        ));
        assert_eq!(server.requests(), 1);

        // A freshly built API client shares the cooldown: no network request.
        let api = client.web_api().unwrap();
        assert!(matches!(
            api.get_user_playlists(10, 0).unwrap_err(),
            SpotifyError::RateLimited { .. }
        ));
        assert_eq!(server.requests(), 1);

        // Signing out clears the cooldown for the next account.
        client.logout().unwrap();
        client.restore_tokens(never_expiring_tokens("AT2"));
        assert!(matches!(
            client.fetch_saved_tracks_live(10, 0).unwrap_err(),
            SpotifyError::RateLimited { .. }
        ));
        assert_eq!(server.requests(), 2, "logout must clear the cooldown");
    }

    #[test]
    fn create_playlist_live_posts_to_me_playlists() {
        use crate::test_support::TestHttpServer;

        let server = TestHttpServer::spawn(move |head| {
            let request_line = head.lines().next().unwrap_or("");
            if request_line.starts_with("POST /v1/me/playlists") {
                (
                    201,
                    Vec::new(),
                    br#"{"id":"p9","name":"Roadtrip","items":{"total":0}}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let dir = TempDir::new("client-create-playlist");
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default())
            .with_endpoints(server.url("/api/token"), server.url("/v1"));
        client.restore_tokens(never_expiring_tokens("AT"));

        let playlist = client
            .create_playlist_live("Roadtrip", "for the car", false)
            .expect("playlist created");
        assert_eq!(playlist.id, "p9");
        assert_eq!(playlist.name, "Roadtrip");
        assert_eq!(server.requests(), 1, "no profile round-trip is needed");
    }

    #[test]
    fn live_facade_reads_route_through_the_web_api() {
        use crate::test_support::TestHttpServer;

        let server = TestHttpServer::spawn(move |head| {
            let request_line = head.lines().next().unwrap_or("");
            if request_line.starts_with("PUT /v1/me/tracks?ids=t1") {
                (204, Vec::new(), Vec::new())
            } else if request_line.starts_with("GET /v1/me/tracks") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"track":{"id":"t1","name":"Song","artists":[{"id":"ar1","name":"A"}],"album":{"id":"al1","name":"Album"}}}]}"#
                        .to_vec(),
                )
            } else if request_line.starts_with("GET /v1/me/albums") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"album":{"id":"al1","name":"Saved"}}]}"#.to_vec(),
                )
            } else if request_line.starts_with("GET /v1/me/playlists") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"id":"p1","name":"Mix"}]}"#.to_vec(),
                )
            } else if request_line.starts_with("GET /v1/playlists/p1/items") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"track":{"id":"t2","name":"Inside"}}]}"#.to_vec(),
                )
            } else if request_line.starts_with("GET /v1/me/player/recently-played") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"track":{"id":"t3","name":"Last"}}]}"#.to_vec(),
                )
            } else if request_line.starts_with("GET /v1/albums/al1") {
                (
                    200,
                    Vec::new(),
                    br#"{"id":"al1","name":"Album","artists":[{"name":"A"}],"tracks":{"items":[{"id":"t1","name":"Song"}]}}"#
                        .to_vec(),
                )
            } else if request_line.starts_with("GET /v1/artists/ar1/albums") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"id":"al2","name":"Two"}]}"#.to_vec(),
                )
            } else if request_line.starts_with("GET /v1/artists/ar1") {
                (
                    200,
                    Vec::new(),
                    br#"{"id":"ar1","name":"Artist","genres":["rock"]}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let dir = TempDir::new("client-live-facade");
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default())
            .with_endpoints(server.url("/api/token"), server.url("/v1"));
        client.restore_tokens(never_expiring_tokens("AT"));

        let tracks = client.fetch_saved_tracks_live(10, 0).unwrap();
        assert_eq!(tracks[0].artist_id, "ar1");
        assert_eq!(tracks[0].album_id, "al1");
        assert_eq!(client.fetch_playlists_live(10, 0).unwrap()[0].id, "p1");
        assert_eq!(client.fetch_saved_albums_live(10, 0).unwrap()[0].id, "al1");
        assert_eq!(
            client.fetch_playlist_tracks_live("p1", 10, 0).unwrap()[0].id,
            "t2"
        );
        assert_eq!(client.fetch_album_live("al1").unwrap().tracks.len(), 1);
        let (artist, albums) = client.fetch_artist_detail_live("ar1").unwrap();
        assert_eq!(artist.name, "Artist");
        assert_eq!(albums[0].id, "al2");
        assert!(client.toggle_like_live("t1", false).unwrap());

        let home = client.fetch_home_feed_live().unwrap();
        assert_eq!(home.recently_played[0].id, "t3");
        assert_eq!(home.quick_picks.len(), 0);
        assert_eq!(home.made_for_you.len(), 1);
        assert_eq!(home.new_releases[0].id, "al1");
    }

    #[test]
    fn remote_control_facade_hits_player_endpoints() {
        use crate::test_support::TestHttpServer;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&requests);
        let server = TestHttpServer::spawn(move |head| {
            let request_line = head.lines().next().unwrap_or("").to_string();
            recorder.lock().unwrap().push(head.to_string());
            if request_line.starts_with("GET /v1/me/player/devices") {
                (
                    200,
                    Vec::new(),
                    br#"{"devices":[{"id":"d1","name":"Phone","type":"Smartphone","is_active":true,"is_restricted":false,"volume_percent":50}]}"#
                        .to_vec(),
                )
            } else if request_line.starts_with("GET /v1/me/player") {
                (
                    200,
                    Vec::new(),
                    br#"{"device":{"id":"d1","name":"Phone","type":"Smartphone","is_active":true},"item":{"id":"t1","name":"Song","artists":[{"name":"A"}]},"is_playing":true,"progress_ms":1000,"shuffle_state":false,"repeat_state":"off"}"#
                        .to_vec(),
                )
            } else if request_line.starts_with("PUT /v1/me/player")
                || request_line.starts_with("POST /v1/me/player")
            {
                (204, Vec::new(), Vec::new())
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let dir = TempDir::new("client-remote");
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default())
            .with_endpoints(server.url("/api/token"), server.url("/v1"));
        client.restore_tokens(never_expiring_tokens("AT"));

        assert_eq!(client.fetch_devices_live().unwrap()[0].name, "Phone");
        let state = client
            .fetch_playback_state_live()
            .unwrap()
            .expect("active device");
        assert_eq!(state.track.unwrap().title, "Song");
        let uris = vec!["spotify:track:t1".to_string()];
        client.remote_play_live(Some(&uris)).unwrap();
        client.remote_pause_live().unwrap();
        client.remote_next_live().unwrap();
        client.remote_previous_live().unwrap();
        client.remote_seek_live(5_000).unwrap();
        client.remote_set_shuffle_live(true).unwrap();
        client.remote_set_repeat_live(RepeatMode::Track).unwrap();
        client.remote_set_volume_live(30).unwrap();
        client.remote_transfer_live("d1").unwrap();

        let recorded = requests.lock().unwrap();
        let expected = [
            "GET /v1/me/player/devices",
            "GET /v1/me/player",
            "PUT /v1/me/player/play",
            "PUT /v1/me/player/pause",
            "POST /v1/me/player/next",
            "POST /v1/me/player/previous",
            "PUT /v1/me/player/seek?position_ms=5000",
            "PUT /v1/me/player/shuffle?state=true",
            "PUT /v1/me/player/repeat?state=track",
            "PUT /v1/me/player/volume?volume_percent=30",
            "PUT /v1/me/player",
        ];
        assert_eq!(recorded.len(), expected.len());
        for (line, prefix) in recorded.iter().zip(expected) {
            assert!(
                line.starts_with(prefix),
                "{line} does not start with {prefix}"
            );
        }
        assert!(recorded[2].contains(r#""uris":["spotify:track:t1"]"#));
        assert!(recorded[10].contains(r#""device_ids":["d1"]"#));
    }

    #[test]
    fn fetch_artwork_live_is_cache_backed() {
        use crate::test_support::TestHttpServer;

        const JPEG: &[u8] = include_bytes!("../../spotifast-codec/tests/fixtures/jpeg_420.jpg");
        let server = TestHttpServer::spawn(move |head| {
            assert_eq!(
                head.lines().next().unwrap_or(""),
                "GET /art/cover.jpg HTTP/1.1"
            );
            (200, Vec::new(), JPEG.to_vec())
        });
        let dir = TempDir::new("client-artwork");
        let client = SpotifyClient::new(dir.path().to_path_buf(), AppSettings::default())
            .with_endpoints(server.url("/api/token"), server.url("/v1"));
        client.restore_tokens(never_expiring_tokens("AT"));

        let url = server.url("/art/cover.jpg");
        assert_eq!(client.fetch_artwork_live(&url).unwrap(), JPEG);
        assert_eq!(client.fetch_artwork_bytes(&url).unwrap(), JPEG);
        assert_eq!(server.requests(), 1, "second fetch is cache-backed");
    }
}
