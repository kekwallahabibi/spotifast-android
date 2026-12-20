//! Typed Spotify Web API client with a stale-while-revalidate cache.
//!
//! Every successful JSON response is stored twice in the tiered cache: once
//! under a short "fresh" TTL and once under a long "stale" TTL. A fresh hit is
//! served directly; a stale hit is served immediately while a background
//! thread refreshes it (or synchronously, depending on [`RefreshMode`]).

use std::sync::{Arc, Mutex};

use spotifast_codec::json::{self, JsonValue};
use spotifast_codec::CodecError;
use spotifast_net::http::{HttpClient, HttpRequest, HttpResponse, Method};
use spotifast_net::url::{percent_encode, Url};
use spotifast_store::cache::TieredCache;
use spotifast_store::model::{
    Album, Artist, HomeFeed, PlaybackDevice, Playlist, RemotePlaybackState, RepeatMode,
    SearchResults, Track, UserProfile,
};

use crate::{unix_now, SpotifyError};

/// Production Web API origin.
pub const SPOTIFY_API_BASE: &str = "https://api.spotify.com/v1";

/// Default lifetime of a fresh cache entry.
pub const DEFAULT_FRESH_TTL_SECS: u64 = 300;
/// Default lifetime of the stale copy (7 days).
pub const DEFAULT_STALE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// Upper bound for one artwork download (4 MiB).
pub const MAX_ARTWORK_BYTES: usize = 4 * 1024 * 1024;
/// Artwork is immutable in practice: cache it for a day.
const ARTWORK_TTL_SECS: u64 = 24 * 60 * 60;

/// Shared Web API cooldown state.
///
/// One instance is shared by [`crate::SpotifyClient`] and every
/// [`SpotifyWebApi`] it builds, so a `429` seen by one caller stops all of
/// them. `epoch` is bumped when the account session is cleared: a handle
/// created before the clear can no longer arm the successor's cooldown.
#[derive(Debug, Default)]
pub struct RateLimitState {
    /// Unix time until which no request is sent.
    pub until: Option<u64>,
    /// Account-session epoch the cooldown belongs to.
    pub epoch: u64,
}

/// Shared handle to the [`RateLimitState`].
pub type RateLimitUntil = Arc<Mutex<RateLimitState>>;

/// What to do when only a stale cache entry exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefreshMode {
    /// Return the stale value now and refresh in a background thread.
    ///
    /// Explicit opt-in only: a detached thread holds the access token and the
    /// shared cache, which R-AUTH-11 forbids for an app session. The UI uses
    /// its joined data worker instead and the client forces [`Self::Blocking`].
    Background,
    /// Refresh synchronously before returning.
    #[default]
    Blocking,
}

/// Spotify Web API facade backed by [`HttpClient`] and [`TieredCache`].
pub struct SpotifyWebApi {
    http: HttpClient,
    cache: Arc<TieredCache>,
    /// Account namespace captured when this client (and its bearer) was
    /// created. Every write is pinned to it, so a subrequest that runs after
    /// a logout can never store the old account's data in the new namespace.
    namespace: String,
    access_token: String,
    base_url: String,
    fresh_ttl_secs: u64,
    stale_ttl_secs: u64,
    refresh_mode: RefreshMode,
    rate_limit_until: RateLimitUntil,
    /// Epoch of `rate_limit_until` when this handle was built.
    rate_limit_epoch: u64,
}

impl SpotifyWebApi {
    /// Creates an API client for the production endpoint.
    pub fn new(http: HttpClient, cache: Arc<TieredCache>, access_token: impl Into<String>) -> Self {
        let namespace = cache.namespace();
        Self {
            http,
            cache,
            namespace,
            access_token: access_token.into(),
            base_url: SPOTIFY_API_BASE.to_string(),
            fresh_ttl_secs: DEFAULT_FRESH_TTL_SECS,
            stale_ttl_secs: DEFAULT_STALE_TTL_SECS,
            refresh_mode: RefreshMode::default(),
            rate_limit_until: Arc::new(Mutex::new(RateLimitState::default())),
            rate_limit_epoch: 0,
        }
    }

    /// Shares a `429` cooldown with other API clients.
    pub fn with_rate_limiter(mut self, rate_limit_until: RateLimitUntil) -> Self {
        self.rate_limit_epoch = rate_limit_until
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .epoch;
        self.rate_limit_until = rate_limit_until;
        self
    }

    /// Sets the cooldown epoch captured with the account snapshot.
    ///
    /// A caller that reads the bearer after the epoch passes it here, so a
    /// logout in between cannot give an old-account handle the new epoch.
    pub fn with_rate_limit_epoch(mut self, epoch: u64) -> Self {
        self.rate_limit_epoch = epoch;
        self
    }

    /// Overrides the namespace captured at construction.
    ///
    /// For a caller that must snapshot the namespace *before* reading the
    /// bearer: if a logout runs between the two reads it then sees no token
    /// instead of pairing an old bearer with the new namespace.
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = namespace.into();
        self
    }

    /// Points the client at another origin (tests, proxies).
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// Selects the stale-entry refresh strategy.
    pub fn with_refresh_mode(mut self, mode: RefreshMode) -> Self {
        self.refresh_mode = mode;
        self
    }

    /// Overrides the fresh/stale TTLs.
    pub fn with_ttls(mut self, fresh_ttl_secs: u64, stale_ttl_secs: u64) -> Self {
        self.fresh_ttl_secs = fresh_ttl_secs;
        self.stale_ttl_secs = stale_ttl_secs;
        self
    }

    /// Replaces the bearer token.
    pub fn set_access_token(&mut self, access_token: impl Into<String>) {
        self.access_token = access_token.into();
    }

    /// Base URL in use.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    // -- transport ---------------------------------------------------------

    fn rate_limit(&self) -> std::sync::MutexGuard<'_, RateLimitState> {
        self.rate_limit_until
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Refuses to send while a `429` cooldown is active: no network request is
    /// made, so callers cannot retry-storm the Web API (Rule 5).
    fn check_rate_limit(&self) -> Result<(), SpotifyError> {
        let now = unix_now();
        if let Some(until) = self.rate_limit().until {
            if now < until {
                return Err(SpotifyError::RateLimited {
                    retry_after_secs: Some(until - now),
                    quota_exceeded: false,
                });
            }
        }
        Ok(())
    }

    /// Arms the shared cooldown after a `429` and maps it to the error.
    ///
    /// `Retry-After` wins and is kept in full; `QUOTA_EXCEEDED` defaults to a
    /// minute because the call rate itself must be redesigned, everything else
    /// to five seconds. An active longer cooldown is never shortened.
    fn rate_limited(&self, response: &HttpResponse) -> SpotifyError {
        let retry_after_secs = response
            .header("retry-after")
            .and_then(|value| value.trim().parse::<u64>().ok());
        let text = String::from_utf8_lossy(&response.body);
        let quota_exceeded = json::parse(&text)
            .map(|value| reports_quota_exceeded(&value))
            .unwrap_or(false);
        // A valid server interval is kept in full; bounded defaults apply only
        // when the header is absent (QUOTA_EXCEEDED needs a redesign anyway).
        let cooldown = retry_after_secs
            .unwrap_or(if quota_exceeded { 60 } else { 5 })
            .max(1);
        let until = unix_now().saturating_add(cooldown);
        {
            let mut guard = self.rate_limit();
            // A handle from a retired account session must not re-arm the
            // successor's cooldown; within one session, never shorten an
            // active cooldown that another 429 already set longer.
            if guard.epoch == self.rate_limit_epoch {
                guard.until = Some(guard.until.map_or(until, |current| current.max(until)));
            }
        }
        SpotifyError::RateLimited {
            retry_after_secs,
            quota_exceeded,
        }
    }

    fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, SpotifyError> {
        self.check_rate_limit()?;
        let url = format!("{}{}", self.base_url, path);
        let mut request = HttpRequest::new(method, url)
            .header("Authorization", format!("Bearer {}", self.access_token))
            .header("Accept", "application/json")
            // A token-bearing request is never redirected to cleartext.
            .https_only_redirects(!self.is_loopback_origin());
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body.to_vec());
        }
        let response = self.http.send(request)?;
        match response.status {
            200..=299 => Ok(response),
            429 => Err(self.rate_limited(&response)),
            status => Err(SpotifyError::Api {
                status,
                message: response_error_message(&response),
            }),
        }
    }

    fn fetch_and_store(&self, path: &str) -> Result<JsonValue, SpotifyError> {
        // Capture the invalidation generation before the request: a mutation
        // while it is in flight must drop the write (the response may predate
        // it). The namespace is fixed at client creation and pins every write
        // to the account that owns the bearer (R-AUTH-7).
        let generation = self.cache.invalidation_generation();
        self.fetch_and_store_checked(path, generation)
    }

    fn fetch_and_store_checked(
        &self,
        path: &str,
        generation: u64,
    ) -> Result<JsonValue, SpotifyError> {
        let response = self.send(Method::Get, path, None)?;
        let text = String::from_utf8_lossy(&response.body).into_owned();
        let value = json::parse(&text)?;
        if self.cache.invalidation_generation() != generation {
            // A mutation invalidated this resource while the request ran: the
            // response may predate it, so it is returned but not cached.
            return Ok(value);
        }
        self.cache.insert_if_namespace(
            &self.namespace,
            format!("webapi:fresh:{path}"),
            text.clone().into_bytes(),
            self.fresh_ttl_secs,
        );
        self.cache.insert_if_namespace(
            &self.namespace,
            format!("webapi:stale:{path}"),
            text.into_bytes(),
            self.stale_ttl_secs,
        );
        // A mutation that ran between the check above and these writes purged
        // the prefix and then the writes restored the pre-mutation body:
        // purge it again so it can never be served as fresh.
        if self.cache.invalidation_generation() != generation {
            self.invalidate_cached(path);
        }
        Ok(value)
    }

    fn spawn_refresh(&self, path: &str) {
        let http = self.http.clone();
        let cache = Arc::clone(&self.cache);
        let namespace = self.namespace.clone();
        let access_token = self.access_token.clone();
        let base_url = self.base_url.clone();
        let fresh_ttl_secs = self.fresh_ttl_secs;
        let stale_ttl_secs = self.stale_ttl_secs;
        let rate_limit_until = Arc::clone(&self.rate_limit_until);
        let rate_limit_epoch = self.rate_limit_epoch;
        let generation = self.cache.invalidation_generation();
        let path = path.to_string();
        std::thread::spawn(move || {
            let api = SpotifyWebApi {
                http,
                cache,
                namespace,
                access_token,
                base_url,
                fresh_ttl_secs,
                stale_ttl_secs,
                refresh_mode: RefreshMode::Blocking,
                rate_limit_until,
                rate_limit_epoch,
            };
            // The generation is the one captured when the refresh was queued,
            // not when this thread happens to start.
            let _ = api.fetch_and_store_checked(&path, generation);
        });
    }

    /// Cached GET implementing stale-while-revalidate.
    fn cached_json(&self, path: &str) -> Result<JsonValue, SpotifyError> {
        let fresh_key = format!("webapi:fresh:{path}");
        let stale_key = format!("webapi:stale:{path}");
        if let Some(value) = self
            .cache
            .get(&fresh_key)
            .and_then(|bytes| parse_cached(&bytes))
        {
            return Ok(value);
        }
        if let Some(value) = self
            .cache
            .get(&stale_key)
            .and_then(|bytes| parse_cached(&bytes))
        {
            return match self.refresh_mode {
                RefreshMode::Blocking => self.fetch_and_store(path),
                RefreshMode::Background => {
                    self.spawn_refresh(path);
                    Ok(value)
                }
            };
        }
        self.fetch_and_store(path)
    }

    /// Drops every cached page of one Web API resource (both TTL classes).
    fn invalidate_cached(&self, path_prefix: &str) {
        for kind in ["fresh", "stale"] {
            self.cache
                .invalidate_prefix(&format!("webapi:{kind}:{path_prefix}"));
        }
    }

    // -- endpoints ---------------------------------------------------------

    /// Everything the home screen needs: recently played tracks, the user's
    /// playlists and saved albums.
    ///
    /// Only Personal-tier-safe endpoints are used: no editorial browse,
    /// category or featured-playlist calls (removed 2024-11-27).
    pub fn get_home_feed(&self) -> Result<HomeFeed, SpotifyError> {
        // Recently played needs its own scope: a 403 degrades the section to
        // empty, while an expired token or a rate limit must still surface.
        let recently_played = match self.get_recently_played(20) {
            Ok(tracks) => tracks,
            Err(SpotifyError::Api { status: 403, .. }) => Vec::new(),
            Err(err) => return Err(err),
        };
        let playlists = self.get_user_playlists(20, 0)?;
        let saved_albums = self.get_saved_albums(20, 0)?;

        let split = playlists.len() / 2;
        let quick_picks = playlists[..split].to_vec();
        let made_for_you = playlists[split..].to_vec();
        Ok(HomeFeed {
            greeting: greeting(),
            quick_picks,
            recently_played,
            new_releases: saved_albums,
            made_for_you,
        })
    }

    /// The signed-in user's profile (`/v1/me`).
    ///
    /// Always hits the network: `/me` identifies the *current account*, so a
    /// cached answer could show another user's profile after an account
    /// switch. `id` is required; `display_name` is optional and falls back to
    /// the id because the Personal tier withholds email, country and product.
    pub fn get_current_user(&self) -> Result<UserProfile, SpotifyError> {
        let response = self.send(Method::Get, "/me", None)?;
        let text = String::from_utf8_lossy(&response.body);
        let value = json::parse(&text)?;
        let id = string_field(&value, "id")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                SpotifyError::Auth("profile response is missing the user id".to_string())
            })?;
        let display_name = string_field(&value, "display_name")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| id.clone());
        Ok(UserProfile { id, display_name })
    }

    /// Liked songs (`/me/tracks`).
    pub fn get_saved_tracks(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Track>, SpotifyError> {
        let path = format!("/me/tracks?limit={}&offset={}", clamp_limit(limit), offset);
        let value = self.cached_json(&path)?;
        Ok(paging_items(Some(&value))
            .iter()
            .map(|item| item.get("track").unwrap_or(item))
            .filter_map(parse_track)
            // Everything in /me/tracks is a liked song: without this flag the
            // Library heart starts empty and the first tap would PUT the
            // already-saved track instead of removing it (Rule 1).
            .map(|mut track| {
                track.liked = true;
                track
            })
            .collect())
    }

    /// Recently played tracks (`/me/player/recently-played`).
    pub fn get_recently_played(&self, limit: usize) -> Result<Vec<Track>, SpotifyError> {
        let path = format!(
            "/me/player/recently-played?limit={}",
            // The endpoint caps at 50 like every paging object.
            clamp_limit(limit)
        );
        let value = self.cached_json(&path)?;
        Ok(paging_items(Some(&value))
            .iter()
            .map(|item| item.get("track").unwrap_or(item))
            .filter_map(parse_track)
            .collect())
    }

    /// The user's playlists (`/me/playlists`).
    pub fn get_user_playlists(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Playlist>, SpotifyError> {
        let path = format!(
            "/me/playlists?limit={}&offset={}",
            clamp_limit(limit),
            offset
        );
        let value = self.cached_json(&path)?;
        Ok(paging_items(Some(&value))
            .iter()
            .filter_map(parse_playlist)
            .collect())
    }

    /// Saved albums of the user's library (`/me/albums`).
    pub fn get_saved_albums(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Album>, SpotifyError> {
        let path = format!("/me/albums?limit={}&offset={}", clamp_limit(limit), offset);
        let value = self.cached_json(&path)?;
        Ok(paging_items(Some(&value))
            .iter()
            .map(|item| item.get("album").unwrap_or(item))
            .filter_map(parse_album_with_tracks)
            .collect())
    }

    /// One album with its tracks (`/albums/{id}`).
    pub fn get_album(&self, album_id: &str) -> Result<Album, SpotifyError> {
        let path = format!("/albums/{}", percent_encode(album_id));
        let value = self.cached_json(&path)?;
        let mut album = parse_album(&value).ok_or_else(|| missing_id("album"))?;
        album.tracks = parse_album_tracks(&value);
        inherit_album_metadata(&mut album);
        Ok(album)
    }

    /// One artist profile (`/artists/{id}`).
    pub fn get_artist(&self, artist_id: &str) -> Result<Artist, SpotifyError> {
        let path = format!("/artists/{}", percent_encode(artist_id));
        let value = self.cached_json(&path)?;
        parse_artist(&value).ok_or_else(|| missing_id("artist"))
    }

    /// Albums and singles of an artist (`/artists/{id}/albums`).
    ///
    /// `/artists/{id}/related-artists` was removed for new apps on
    /// 2024-11-27 and is deliberately not used.
    pub fn get_artist_albums(
        &self,
        artist_id: &str,
        limit: usize,
    ) -> Result<Vec<Album>, SpotifyError> {
        let path = format!(
            "/artists/{}/albums?include_groups=album,single&limit={}",
            percent_encode(artist_id),
            clamp_limit(limit)
        );
        let value = self.cached_json(&path)?;
        Ok(paging_items(Some(&value))
            .iter()
            .filter_map(parse_album)
            .collect())
    }

    /// Tracks of one playlist (`/playlists/{id}/items`).
    ///
    /// The Web API renamed the route from `/tracks` to `/items`; each entry
    /// names its track `item` (`track` is the deprecated alias).
    pub fn get_playlist_tracks(
        &self,
        playlist_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Track>, SpotifyError> {
        let path = format!(
            "/playlists/{}/items?limit={}&offset={}",
            percent_encode(playlist_id),
            clamp_limit(limit),
            offset
        );
        let value = self.cached_json(&path)?;
        Ok(paging_items(Some(&value))
            .iter()
            .map(|item| {
                item.get("item")
                    .or_else(|| item.get("track"))
                    .unwrap_or(item)
            })
            .filter_map(parse_track)
            .collect())
    }

    /// Multi-type search.
    pub fn search(&self, query: &str, limit: usize) -> Result<SearchResults, SpotifyError> {
        let path = format!(
            "/search?q={}&type=track,album,artist,playlist&limit={}",
            percent_encode(query),
            clamp_limit(limit)
        );
        let value = self.cached_json(&path)?;
        let tracks = paging_items(value.get("tracks"))
            .iter()
            .filter_map(parse_track)
            .collect();
        let albums = paging_items(value.get("albums"))
            .iter()
            .filter_map(parse_album)
            .collect();
        let artists = paging_items(value.get("artists"))
            .iter()
            .filter_map(parse_artist)
            .collect();
        let playlists = paging_items(value.get("playlists"))
            .iter()
            .filter_map(parse_playlist)
            .collect();
        Ok(SearchResults {
            query: query.to_string(),
            tracks,
            albums,
            artists,
            playlists,
        })
    }

    /// Saves or removes a track. Returns the new liked state.
    pub fn toggle_like(&self, track_id: &str, currently_liked: bool) -> Result<bool, SpotifyError> {
        let method = if currently_liked {
            Method::Delete
        } else {
            Method::Put
        };
        let path = format!("/me/tracks?ids={}", percent_encode(track_id));
        self.send(method, &path, None)?;
        // The library changed: every cached /me/tracks page is now stale.
        self.invalidate_cached("/me/tracks");
        Ok(!currently_liked)
    }

    /// Creates a playlist for the signed-in user (`POST /me/playlists`).
    ///
    /// The old `POST /users/{id}/playlists` route was removed from the Web API.
    pub fn create_playlist(
        &self,
        name: &str,
        description: &str,
        public: bool,
    ) -> Result<Playlist, SpotifyError> {
        let body = format!(
            "{{\"name\":{},\"description\":{},\"public\":{public}}}",
            json_string(name),
            json_string(description)
        );
        let response = self.send(Method::Post, "/me/playlists", Some(body.as_bytes()))?;
        // The playlist list changed even if the response is malformed.
        self.invalidate_cached("/me/playlists");
        let text = String::from_utf8_lossy(&response.body);
        let value = json::parse(&text)?;
        parse_playlist(&value).ok_or_else(|| missing_id("playlist"))
    }

    /// Appends one track to a playlist (`POST /playlists/{id}/items`).
    pub fn add_track_to_playlist(
        &self,
        playlist_id: &str,
        track_uri: &str,
    ) -> Result<(), SpotifyError> {
        let body = format!("{{\"uris\":[{}]}}", json_string(track_uri));
        let path = format!("/playlists/{}/items", percent_encode(playlist_id));
        self.send(Method::Post, &path, Some(body.as_bytes()))?;
        self.invalidate_cached(&format!("/playlists/{}/items", percent_encode(playlist_id)));
        // The playlist list caches its item count: refresh it too.
        self.invalidate_cached("/me/playlists");
        Ok(())
    }

    /// Starts or resumes playback, optionally on a specific device.
    pub fn player_play(
        &self,
        context_uri: Option<&str>,
        uris: Option<&[String]>,
        position_ms: Option<u32>,
        device_id: Option<&str>,
    ) -> Result<(), SpotifyError> {
        let mut fields = Vec::new();
        if let Some(context) = context_uri {
            fields.push(format!("\"context_uri\":{}", json_string(context)));
        }
        if let Some(uris) = uris {
            let list = uris
                .iter()
                .map(|uri| json_string(uri))
                .collect::<Vec<_>>()
                .join(",");
            fields.push(format!("\"uris\":[{list}]"));
        }
        if let Some(position) = position_ms {
            fields.push(format!("\"position_ms\":{position}"));
        }
        let body = format!("{{{}}}", fields.join(","));
        let path = with_device("/me/player/play", device_id);
        self.send(Method::Put, &path, Some(body.as_bytes()))?;
        Ok(())
    }

    /// Pauses playback (`PUT /me/player/pause`).
    pub fn player_pause(&self, device_id: Option<&str>) -> Result<(), SpotifyError> {
        let path = with_device("/me/player/pause", device_id);
        self.send(Method::Put, &path, None)?;
        Ok(())
    }

    /// Skips to the next track.
    pub fn player_next(&self, device_id: Option<&str>) -> Result<(), SpotifyError> {
        let path = with_device("/me/player/next", device_id);
        self.send(Method::Post, &path, None)?;
        Ok(())
    }

    /// Skips to the previous track.
    pub fn player_previous(&self, device_id: Option<&str>) -> Result<(), SpotifyError> {
        let path = with_device("/me/player/previous", device_id);
        self.send(Method::Post, &path, None)?;
        Ok(())
    }

    /// Seeks within the current track.
    pub fn player_seek(
        &self,
        position_ms: u32,
        device_id: Option<&str>,
    ) -> Result<(), SpotifyError> {
        let path = with_device(
            &format!("/me/player/seek?position_ms={position_ms}"),
            device_id,
        );
        self.send(Method::Put, &path, None)?;
        Ok(())
    }

    /// Enables or disables shuffle on the active device.
    pub fn player_set_shuffle(&self, enabled: bool) -> Result<(), SpotifyError> {
        let path = format!("/me/player/shuffle?state={enabled}");
        self.send(Method::Put, &path, None)?;
        Ok(())
    }

    /// Sets the repeat mode of the active device.
    pub fn player_set_repeat(&self, mode: RepeatMode) -> Result<(), SpotifyError> {
        let path = format!("/me/player/repeat?state={}", mode.as_spotify_param());
        self.send(Method::Put, &path, None)?;
        Ok(())
    }

    /// Sets the volume of the active device (`0..=100`).
    pub fn player_set_volume(&self, volume_percent: u8) -> Result<(), SpotifyError> {
        let percent = volume_percent.min(100);
        let path = format!("/me/player/volume?volume_percent={percent}");
        self.send(Method::Put, &path, None)?;
        Ok(())
    }

    /// Transfers playback to another device.
    pub fn player_transfer(&self, device_id: &str) -> Result<(), SpotifyError> {
        let body = format!(
            "{{\"device_ids\":[{}],\"play\":true}}",
            json_string(device_id)
        );
        self.send(Method::Put, "/me/player", Some(body.as_bytes()))?;
        Ok(())
    }

    /// Spotify Connect devices of the account (`GET /me/player/devices`).
    ///
    /// Never cached: the device list changes with every app launch or network
    /// change, and a stale entry would target a device that no longer exists.
    pub fn get_devices(&self) -> Result<Vec<PlaybackDevice>, SpotifyError> {
        let response = self.send(Method::Get, "/me/player/devices", None)?;
        let text = String::from_utf8_lossy(&response.body);
        let value = json::parse(&text)?;
        // A 2xx body without the array is malformed, not an empty account:
        // reporting it as "no devices" would hide a broken response.
        let devices = value
            .get("devices")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| {
                SpotifyError::Codec(CodecError::Json(
                    "devices response is missing its devices array".to_string(),
                ))
            })?;
        Ok(devices.iter().filter_map(parse_device).collect())
    }

    /// Playback state of the active device (`GET /me/player`).
    ///
    /// `204 No Content` (nothing active) maps to `Ok(None)`. Never cached: the
    /// position and track change with every remote command.
    pub fn get_playback_state(&self) -> Result<Option<RemotePlaybackState>, SpotifyError> {
        let response = self.send(Method::Get, "/me/player", None)?;
        if response.body.is_empty() {
            return Ok(None);
        }
        let text = String::from_utf8_lossy(&response.body);
        let value = json::parse(&text)?;
        // A 2xx body that is not an object is malformed, not "nothing playing".
        if value.as_object().is_none() {
            return Err(SpotifyError::Codec(CodecError::Json(
                "playback response is not an object".to_string(),
            )));
        }
        Ok(Some(RemotePlaybackState {
            device: value.get("device").and_then(parse_active_device),
            track: value.get("item").and_then(parse_track),
            is_playing: value
                .get("is_playing")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            progress_ms: value
                .get("progress_ms")
                .and_then(JsonValue::as_u64)
                .unwrap_or(0)
                .min(u64::from(u32::MAX)) as u32,
            shuffle: value
                .get("shuffle_state")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            repeat: RepeatMode::from_spotify_param(
                value
                    .get("repeat_state")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("off"),
            ),
        }))
    }

    /// Downloads artwork bytes, cache first (`art:{url}`, 24 h TTL).
    ///
    /// Security boundary: only `https://` is accepted in production. Cleartext
    /// `http://` is allowed solely for loopback hosts while this client itself
    /// talks to a loopback origin (tests, local E2E servers), never for
    /// arbitrary hosts. The payload is capped at [`MAX_ARTWORK_BYTES`] before it
    /// is cached or returned; decoding happens in `spotifast_codec::image`.
    pub fn fetch_artwork(&self, url: &str) -> Result<Vec<u8>, SpotifyError> {
        check_artwork_url(&self.base_url, url)?;
        let cache_key = format!("art:{url}");
        if let Some(bytes) = self.cache.get(&cache_key) {
            return Ok(bytes);
        }
        self.check_rate_limit()?;
        let request = HttpRequest::new(Method::Get, url)
            // The transport enforces the cap while reading: an oversized
            // image fails instead of being buffered in full (Rule 5).
            .max_body_bytes(MAX_ARTWORK_BYTES)
            // Production artwork must never be redirected to cleartext; the
            // loopback test origin is the only exception.
            .https_only_redirects(!self.is_loopback_origin());
        let response = self.http.send(request)?;
        match response.status {
            200..=299 => {}
            // An artwork origin's 429 must not defer account operations: the
            // shared cooldown is armed only by the Spotify API itself.
            429 => {
                let retry_after_secs = response
                    .header("retry-after")
                    .and_then(|value| value.trim().parse::<u64>().ok());
                return Err(SpotifyError::RateLimited {
                    retry_after_secs,
                    quota_exceeded: false,
                });
            }
            status => {
                return Err(SpotifyError::Api {
                    status,
                    message: response_error_message(&response),
                })
            }
        }
        if response.body.len() > MAX_ARTWORK_BYTES {
            return Err(SpotifyError::Protocol(format!(
                "artwork exceeds the {MAX_ARTWORK_BYTES} byte limit"
            )));
        }
        if !response.body.is_empty() {
            self.cache.insert_if_namespace(
                &self.namespace,
                cache_key,
                response.body.clone(),
                ARTWORK_TTL_SECS,
            );
        }
        Ok(response.body)
    }

    /// True when the configured API origin is a loopback test server.
    fn is_loopback_origin(&self) -> bool {
        is_loopback_url(&self.base_url)
    }
}

fn clamp_limit(limit: usize) -> usize {
    limit.clamp(1, 50)
}

/// Appends a `device_id` query parameter when the caller targets a device.
fn with_device(path: &str, device_id: Option<&str>) -> String {
    match device_id.filter(|id| !id.is_empty()) {
        Some(id) => {
            let separator = if path.contains('?') { '&' } else { '?' };
            format!("{path}{separator}device_id={}", percent_encode(id))
        }
        None => path.to_string(),
    }
}

/// A 2xx body that lacks the entity id is a malformed payload, not a network
/// error: report it as a JSON codec error instead of inventing an empty row.
fn missing_id(entity: &str) -> SpotifyError {
    SpotifyError::Codec(CodecError::Json(format!(
        "{entity} response is missing its id"
    )))
}

/// Artwork URL policy: HTTPS everywhere; cleartext HTTP only for loopback
/// hosts while the API origin itself is loopback (local tests).
fn check_artwork_url(base_url: &str, url: &str) -> Result<(), SpotifyError> {
    let parsed = Url::parse(url)?;
    let loopback_target = parsed.scheme == "http" && is_loopback_host(&parsed.host);
    if parsed.scheme == "https" || (loopback_target && is_loopback_url(base_url)) {
        return Ok(());
    }
    Err(SpotifyError::Protocol(format!(
        "artwork URL rejected: only https is allowed (got '{url}')"
    )))
}

fn is_loopback_url(url: &str) -> bool {
    Url::parse(url).is_ok_and(|parsed| is_loopback_host(&parsed.host))
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "::1" | "localhost")
}

fn json_string(text: &str) -> String {
    json::stringify(&JsonValue::String(text.to_string()))
}

fn parse_cached(bytes: &[u8]) -> Option<JsonValue> {
    let text = std::str::from_utf8(bytes).ok()?;
    json::parse(text).ok()
}

fn json_reason(value: &JsonValue) -> Option<&str> {
    value.get("reason").and_then(JsonValue::as_str)
}

fn reports_quota_exceeded(value: &JsonValue) -> bool {
    json_reason(value) == Some("QUOTA_EXCEEDED")
        || value
            .get("error")
            .is_some_and(|error| json_reason(error) == Some("QUOTA_EXCEEDED"))
}

fn response_error_message(response: &HttpResponse) -> String {
    let text = String::from_utf8_lossy(&response.body);
    if let Ok(value) = json::parse(&text) {
        if let Some(message) = value.get("error_description").and_then(JsonValue::as_str) {
            return message.to_string();
        }
        if let Some(error) = value.get("error") {
            if let Some(message) = error.get("message").and_then(JsonValue::as_str) {
                return message.to_string();
            }
            if let Some(message) = error.as_str() {
                return message.to_string();
            }
        }
    }
    let trimmed = text.trim();
    if trimmed.is_empty() {
        format!("HTTP {}", response.status)
    } else {
        trimmed.chars().take(200).collect()
    }
}

fn greeting() -> String {
    let hour = (unix_now() / 3600) % 24;
    let phrase = match hour {
        5..=11 => "Good morning",
        12..=17 => "Good afternoon",
        _ => "Good evening",
    };
    format!("{phrase}, welcome back")
}

fn paging_items(value: Option<&JsonValue>) -> &[JsonValue] {
    value
        .and_then(|value| value.get("items"))
        .and_then(JsonValue::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn string_field(value: &JsonValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

fn first_image(value: &JsonValue) -> Option<String> {
    value
        .get("images")?
        .as_array()?
        .first()?
        .get("url")?
        .as_str()
        .map(str::to_string)
}

fn artists(value: &JsonValue) -> String {
    value
        .get("artists")
        .and_then(JsonValue::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|artist| artist.get("name").and_then(JsonValue::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

fn first_artist_id(value: &JsonValue) -> String {
    value
        .get("artists")
        .and_then(JsonValue::as_array)
        .and_then(|list| list.first())
        .and_then(|artist| string_field(artist, "id"))
        .unwrap_or_default()
}

/// One Connect device; entries without an id cannot be targeted and are
/// skipped rather than rendered as dead rows.
fn parse_device(value: &JsonValue) -> Option<PlaybackDevice> {
    let device = parse_device_fields(value);
    if device.id.is_empty() {
        None
    } else {
        Some(device)
    }
}

/// The active device of `GET /me/player`: unlike a picker row it may omit its
/// id and still be worth naming, so only a fully empty object is dropped.
fn parse_active_device(value: &JsonValue) -> Option<PlaybackDevice> {
    let device = parse_device_fields(value);
    if device.id.is_empty() && device.name.is_empty() && device.device_type.is_empty() {
        None
    } else {
        Some(device)
    }
}

fn parse_device_fields(value: &JsonValue) -> PlaybackDevice {
    PlaybackDevice {
        id: string_field(value, "id").unwrap_or_default(),
        name: string_field(value, "name").unwrap_or_default(),
        device_type: string_field(value, "type").unwrap_or_default(),
        is_active: value
            .get("is_active")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        is_restricted: value
            .get("is_restricted")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        volume_percent: value
            .get("volume_percent")
            .and_then(JsonValue::as_u64)
            .map(|percent| percent.min(100) as u8),
    }
}

fn parse_track(value: &JsonValue) -> Option<Track> {
    let id = string_field(value, "id")?;
    Some(Track {
        id,
        uri: string_field(value, "uri").unwrap_or_default(),
        title: string_field(value, "name").unwrap_or_default(),
        artist: artists(value),
        artist_id: first_artist_id(value),
        album: value
            .get("album")
            .and_then(|album| string_field(album, "name"))
            .unwrap_or_default(),
        album_id: value
            .get("album")
            .and_then(|album| string_field(album, "id"))
            .unwrap_or_default(),
        duration_ms: value
            .get("duration_ms")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            .min(u64::from(u32::MAX)) as u32,
        artwork_url: value.get("album").and_then(first_image),
        liked: false,
        explicit: value
            .get("explicit")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        track_number: value
            .get("track_number")
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            .min(u64::from(u16::MAX)) as u16,
    })
}

/// Tracks embedded in an album object (`tracks.items`).
fn parse_album_tracks(value: &JsonValue) -> Vec<Track> {
    paging_items(value.get("tracks"))
        .iter()
        .filter_map(parse_track)
        .collect()
}

fn parse_playlist(value: &JsonValue) -> Option<Playlist> {
    let id = string_field(value, "id")?;
    Some(Playlist {
        id,
        name: string_field(value, "name").unwrap_or_else(|| "Playlist".into()),
        description: string_field(value, "description").unwrap_or_default(),
        owner: value
            .get("owner")
            .and_then(|owner| string_field(owner, "display_name"))
            .unwrap_or_default(),
        track_count: value
            .get("items")
            .or_else(|| value.get("tracks"))
            .and_then(|paging| paging.get("total"))
            .and_then(JsonValue::as_u64)
            .unwrap_or(0)
            .min(u64::from(u32::MAX)) as u32,
        artwork_url: first_image(value),
        accent_color: 0,
        tracks: Vec::new(),
    })
}

fn parse_album(value: &JsonValue) -> Option<Album> {
    let id = string_field(value, "id")?;
    let year = string_field(value, "release_date")
        .and_then(|date| date.get(..4).and_then(|year| year.parse::<u16>().ok()))
        .unwrap_or(0);
    Some(Album {
        id,
        name: string_field(value, "name").unwrap_or_default(),
        artist: artists(value),
        year,
        artwork_url: first_image(value),
        accent_color: 0,
        tracks: Vec::new(),
    })
}

/// [`parse_album`] plus the tracks embedded in the album object.
fn parse_album_with_tracks(value: &JsonValue) -> Option<Album> {
    let mut album = parse_album(value)?;
    album.tracks = parse_album_tracks(value);
    inherit_album_metadata(&mut album);
    Some(album)
}

/// Copies the parent album's identity onto its embedded simplified tracks.
///
/// `tracks.items` carry no nested `album` object, so without this every album
/// row would lose its album id and artwork and render a placeholder.
fn inherit_album_metadata(album: &mut Album) {
    for track in &mut album.tracks {
        if track.album.is_empty() {
            track.album = album.name.clone();
        }
        if track.album_id.is_empty() {
            track.album_id = album.id.clone();
        }
        if track.artwork_url.is_none() {
            track.artwork_url = album.artwork_url.clone();
        }
    }
}

fn parse_artist(value: &JsonValue) -> Option<Artist> {
    let id = string_field(value, "id")?;
    Some(Artist {
        id,
        name: string_field(value, "name").unwrap_or_default(),
        genres: value
            .get("genres")
            .and_then(JsonValue::as_array)
            .map(|genres| {
                genres
                    .iter()
                    .filter_map(|genre| genre.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        followers: value
            .get("followers")
            .and_then(|followers| followers.get("total"))
            .and_then(JsonValue::as_u64)
            .unwrap_or(0),
        artwork_url: first_image(value),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{header_value, TempDir, TestHttpServer};
    use std::sync::{Arc, Mutex};

    const TRACK_JSON: &str = r#"{
        "id": "4uLU6hMCjMI75M1A2tKUQC",
        "uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
        "name": "Never Gonna Give You Up",
        "artists": [{"id": "artist-1", "name": "Rick Astley"}],
        "album": {"id": "album-1", "name": "Whenever You Need Somebody", "images": [{"url": "https://img/1.jpg"}]},
        "duration_ms": 213573,
        "preview_url": null,
        "explicit": false,
        "track_number": 1
    }"#;

    fn cache(dir: &TempDir) -> Arc<TieredCache> {
        Arc::new(TieredCache::new(dir.path().to_path_buf(), 1 << 20, 8 << 20))
    }

    fn request_path(head: &str) -> &str {
        head.lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
    }

    #[test]
    fn parses_track_playlist_album_and_artist() {
        let track = json::parse(TRACK_JSON).unwrap();
        let track = parse_track(&track).unwrap();
        assert_eq!(track.id, "4uLU6hMCjMI75M1A2tKUQC");
        assert_eq!(track.title, "Never Gonna Give You Up");
        assert_eq!(track.artist, "Rick Astley");
        assert_eq!(track.artist_id, "artist-1");
        assert_eq!(track.album, "Whenever You Need Somebody");
        assert_eq!(track.album_id, "album-1");
        assert_eq!(track.duration_ms, 213573);
        assert_eq!(track.artwork_url.as_deref(), Some("https://img/1.jpg"));

        let playlist = json::parse(
            r#"{"id":"p1","name":"Focus","description":"deep","owner":{"display_name":"bob"},"tracks":{"total":42},"images":[{"url":"https://img/p.jpg"}]}"#,
        )
        .unwrap();
        let playlist = parse_playlist(&playlist).unwrap();
        assert_eq!(playlist.name, "Focus");
        assert_eq!(playlist.owner, "bob");
        // `tracks.total` is the legacy count; `items.total` is the current one.
        assert_eq!(playlist.track_count, 42);
        let current = json::parse(r#"{"id":"p2","name":"New","items":{"total":7}}"#).unwrap();
        assert_eq!(parse_playlist(&current).unwrap().track_count, 7);

        let album = json::parse(
            r#"{"id":"a1","name":"Album","artists":[{"name":"A"}],"release_date":"1999-05-01","images":[{"url":"u"}]}"#,
        )
        .unwrap();
        let album = parse_album(&album).unwrap();
        assert_eq!(album.year, 1999);
        assert_eq!(album.artist, "A");

        let artist = json::parse(
            r#"{"id":"ar1","name":"Artist","genres":["rock","pop"],"followers":{"total":1234},"images":[{"url":"i"}]}"#,
        )
        .unwrap();
        let artist = parse_artist(&artist).unwrap();
        assert_eq!(artist.genres, vec!["rock", "pop"]);
        assert_eq!(artist.followers, 1234);

        // Tracks without an id are skipped rather than producing empty rows.
        assert!(parse_track(&json::parse(r#"{"name":"local file"}"#).unwrap()).is_none());
    }

    #[test]
    fn search_parses_all_entity_types() {
        let body = format!(
            r#"{{"tracks":{{"items":[{TRACK_JSON}]}},"albums":{{"items":[{{"id":"a1","name":"A","artists":[{{"name":"X"}}]}}]}},"artists":{{"items":[{{"id":"ar1","name":"X"}}]}},"playlists":{{"items":[{{"id":"p1","name":"P"}}]}}}}"#
        );
        let server = TestHttpServer::spawn(move |head| {
            assert!(request_path(head).starts_with("/v1/search?q=daft%20punk"));
            (200, Vec::new(), body.clone().into_bytes())
        });
        let dir = TempDir::new("webapi-search");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let results = api.search("daft punk", 10).unwrap();
        assert_eq!(results.query, "daft punk");
        assert_eq!(results.tracks.len(), 1);
        assert_eq!(results.albums.len(), 1);
        assert_eq!(results.artists.len(), 1);
        assert_eq!(results.playlists.len(), 1);
    }

    #[test]
    fn fresh_cache_entry_avoids_second_request() {
        let body = format!(r#"{{"items":[{{"track":{TRACK_JSON}}}]}}"#);
        let server = TestHttpServer::spawn(move |head| {
            assert!(request_path(head).starts_with("/v1/me/tracks?limit=10&offset=0"));
            (200, Vec::new(), body.clone().into_bytes())
        });
        let dir = TempDir::new("webapi-fresh");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let first = api.get_saved_tracks(10, 0).unwrap();
        let second = api.get_saved_tracks(10, 0).unwrap();
        assert_eq!(first, second);
        assert_eq!(first[0].title, "Never Gonna Give You Up");
        assert!(first[0].liked, "saved tracks are liked songs");
        assert_eq!(server.requests(), 1);
    }

    #[test]
    fn stale_entry_is_served_then_refreshed_in_blocking_mode() {
        let server = TestHttpServer::spawn(move |_head| {
            let body = br#"{"items":[{"track":{"id":"t","name":"Fresh"}}]}"#;
            (200, Vec::new(), body.to_vec())
        });
        let dir = TempDir::new("webapi-stale");
        let shared = cache(&dir);
        // Only a stale entry exists.
        shared.insert(
            "webapi:stale:/me/tracks?limit=10&offset=0".to_string(),
            br#"{"items":[{"track":{"id":"t","name":"Stale"}}]}"#.to_vec(),
            3600,
        );
        let api = SpotifyWebApi::new(HttpClient::new(), shared, "token")
            .with_base_url(server.url("/v1"))
            .with_refresh_mode(RefreshMode::Blocking);
        let tracks = api.get_saved_tracks(10, 0).unwrap();
        assert_eq!(tracks[0].title, "Fresh");
        assert_eq!(server.requests(), 1);
        // The refresh populated the fresh key: the next read is cache-only.
        let again = api.get_saved_tracks(10, 0).unwrap();
        assert_eq!(again[0].title, "Fresh");
        assert_eq!(server.requests(), 1);
    }

    #[test]
    fn stale_entry_returns_immediately_in_background_mode() {
        let server = TestHttpServer::spawn(move |_head| {
            let body = br#"{"items":[{"track":{"id":"t","name":"Fresh"}}]}"#;
            (200, Vec::new(), body.to_vec())
        });
        let dir = TempDir::new("webapi-bg");
        let shared = cache(&dir);
        shared.insert(
            "webapi:stale:/me/tracks?limit=10&offset=0".to_string(),
            br#"{"items":[{"track":{"id":"t","name":"Stale"}}]}"#.to_vec(),
            3600,
        );
        let api = SpotifyWebApi::new(HttpClient::new(), shared, "token")
            .with_base_url(server.url("/v1"))
            // Detached refresh is an explicit opt-in now; the app uses its
            // joined worker and the client forces Blocking.
            .with_refresh_mode(RefreshMode::Background);
        let tracks = api.get_saved_tracks(10, 0).unwrap();
        assert_eq!(tracks[0].title, "Stale");
        // The background refresh eventually reaches the server.
        let mut waited_ms = 0u32;
        while server.requests() == 0 && waited_ms < 2_000 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            waited_ms += 10;
        }
        assert_eq!(server.requests(), 1);
    }

    #[test]
    fn toggle_like_uses_put_then_delete() {
        let methods = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&methods);
        let server = TestHttpServer::spawn(move |head| {
            recorder
                .lock()
                .unwrap()
                .push(head.lines().next().unwrap().to_string());
            (204, Vec::new(), Vec::new())
        });
        let dir = TempDir::new("webapi-like");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        assert!(api.toggle_like("abc", false).unwrap());
        assert!(!api.toggle_like("abc", true).unwrap());
        let recorded = methods.lock().unwrap();
        assert!(recorded[0].starts_with("PUT /v1/me/tracks?ids=abc"));
        assert!(recorded[1].starts_with("DELETE /v1/me/tracks?ids=abc"));
    }

    #[test]
    fn player_methods_hit_expected_endpoints() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&requests);
        let server = TestHttpServer::spawn(move |head| {
            recorder.lock().unwrap().push(head.to_string());
            (204, Vec::new(), Vec::new())
        });
        let dir = TempDir::new("webapi-player");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        api.player_play(Some("spotify:playlist:1"), None, Some(1000), None)
            .unwrap();
        api.player_pause(None).unwrap();
        api.player_next(None).unwrap();
        api.player_previous(None).unwrap();
        api.player_seek(500, None).unwrap();
        api.player_transfer("device-9").unwrap();

        let recorded = requests.lock().unwrap();
        assert!(recorded[0].starts_with("PUT /v1/me/player/play"));
        assert!(recorded[0].contains(r#""context_uri":"spotify:playlist:1""#));
        assert!(recorded[0].contains(r#""position_ms":1000"#));
        // Pause is a PUT on the Web API; a POST is rejected with 405.
        assert!(recorded[1].starts_with("PUT /v1/me/player/pause"));
        assert!(recorded[2].starts_with("POST /v1/me/player/next"));
        assert!(recorded[3].starts_with("POST /v1/me/player/previous"));
        assert!(recorded[4].starts_with("PUT /v1/me/player/seek?position_ms=500"));
        assert!(recorded[5].starts_with("PUT /v1/me/player"));
        assert!(recorded[5].contains(r#""device_ids":["device-9"]"#));
        assert!(header_value(&recorded[0], "authorization").is_some());
    }

    #[test]
    fn remote_player_commands_hit_the_expected_endpoints() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&requests);
        let server = TestHttpServer::spawn(move |head| {
            recorder.lock().unwrap().push(head.to_string());
            (204, Vec::new(), Vec::new())
        });
        let dir = TempDir::new("webapi-remote-cmds");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let uris = vec!["spotify:track:t1".to_string()];
        api.player_play(None, Some(&uris), None, Some("dev-1"))
            .unwrap();
        api.player_pause(Some("dev-1")).unwrap();
        api.player_next(Some("dev-1")).unwrap();
        api.player_previous(None).unwrap();
        api.player_seek(1_500, Some("dev-1")).unwrap();
        api.player_set_shuffle(true).unwrap();
        api.player_set_shuffle(false).unwrap();
        api.player_set_repeat(RepeatMode::Context).unwrap();
        // Out-of-range volume is clamped to the API's 0..=100.
        api.player_set_volume(130).unwrap();
        api.player_transfer("dev-2").unwrap();

        let recorded = requests.lock().unwrap();
        assert!(
            recorded[0].starts_with("PUT /v1/me/player/play?device_id=dev-1"),
            "{}",
            recorded[0]
        );
        assert!(
            recorded[0].contains(r#""uris":["spotify:track:t1"]"#),
            "{}",
            recorded[0]
        );
        assert!(recorded[1].starts_with("PUT /v1/me/player/pause?device_id=dev-1"));
        assert!(recorded[2].starts_with("POST /v1/me/player/next?device_id=dev-1"));
        assert!(recorded[3].starts_with("POST /v1/me/player/previous"));
        assert!(
            recorded[4].starts_with("PUT /v1/me/player/seek?position_ms=1500&device_id=dev-1"),
            "{}",
            recorded[4]
        );
        assert!(recorded[5].starts_with("PUT /v1/me/player/shuffle?state=true"));
        assert!(recorded[6].starts_with("PUT /v1/me/player/shuffle?state=false"));
        assert!(recorded[7].starts_with("PUT /v1/me/player/repeat?state=context"));
        assert!(recorded[8].starts_with("PUT /v1/me/player/volume?volume_percent=100"));
        assert!(recorded[9].starts_with("PUT /v1/me/player"));
        assert!(recorded[9].contains(r#""device_ids":["dev-2"]"#));
    }

    #[test]
    fn devices_and_playback_state_parse_fresh_and_are_never_cached() {
        let server = TestHttpServer::spawn(move |head| {
            let path = request_path(head);
            if path == "/v1/me/player/devices" {
                (
                    200,
                    Vec::new(),
                    br#"{"devices":[{"id":"d1","name":"Kitchen","type":"Speaker","is_active":false,"is_restricted":false,"volume_percent":40},{"id":"d2","name":"Phone","type":"Smartphone","is_active":true,"is_restricted":true,"volume_percent":null},{"name":"No id"}]}"#.to_vec(),
                )
            } else if path == "/v1/me/player" {
                (
                    200,
                    Vec::new(),
                    br#"{"device":{"id":"d2","name":"Phone","type":"Smartphone","is_active":true,"is_restricted":false,"volume_percent":55},"item":{"id":"t1","uri":"spotify:track:t1","name":"Song","artists":[{"id":"ar1","name":"Artist"}],"album":{"id":"al1","name":"Album"},"duration_ms":180000},"is_playing":true,"progress_ms":42000,"shuffle_state":true,"repeat_state":"track"}"#.to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let dir = TempDir::new("webapi-remote-state");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));

        let devices = api.get_devices().unwrap();
        // A device without an id cannot be targeted: it is skipped.
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "Kitchen");
        assert_eq!(devices[0].volume_percent, Some(40));
        assert!(!devices[0].is_active);
        assert!(devices[1].is_active);
        assert!(devices[1].is_restricted);
        assert_eq!(devices[1].volume_percent, None);

        let state = api.get_playback_state().unwrap().expect("active device");
        assert_eq!(state.device.as_ref().unwrap().id, "d2");
        assert_eq!(state.track.as_ref().unwrap().title, "Song");
        assert_eq!(state.track.as_ref().unwrap().artist, "Artist");
        assert!(state.is_playing);
        assert_eq!(state.progress_ms, 42_000);
        assert!(state.shuffle);
        assert_eq!(state.repeat, RepeatMode::Track);

        // Neither response is cached: each call hits the network again.
        api.get_devices().unwrap();
        api.get_playback_state().unwrap();
        assert_eq!(server.requests(), 4);
    }

    #[test]
    fn devices_body_without_the_array_is_a_codec_error_not_an_empty_list() {
        let server = TestHttpServer::spawn(move |_head| (200, Vec::new(), br#"{}"#.to_vec()));
        let dir = TempDir::new("webapi-devices-malformed");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        assert!(matches!(
            api.get_devices().unwrap_err(),
            SpotifyError::Codec(_)
        ));
    }

    #[test]
    fn active_device_without_an_id_is_still_named_or_dropped_when_empty() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let calls = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&calls);
        let server = TestHttpServer::spawn(move |_head| {
            match counter.fetch_add(1, Ordering::Relaxed)
        {
            0 => (
                200,
                Vec::new(),
                br#"{"device":{"name":"Phone","type":"Smartphone","is_active":true},"is_playing":true}"#
                    .to_vec(),
            ),
            _ => (
                200,
                Vec::new(),
                br#"{"device":{"is_active":true},"is_playing":false}"#.to_vec(),
            ),
        }
        });
        let dir = TempDir::new("webapi-active-device");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));

        // A device without an id can still be named: it is kept with an
        // empty id so the label matches the live track.
        let state = api.get_playback_state().unwrap().unwrap();
        let device = state.device.expect("named device kept");
        assert_eq!(device.id, "");
        assert_eq!(device.label(), "Phone");

        // Nothing worth naming: no device at all.
        let state = api.get_playback_state().unwrap().unwrap();
        assert!(state.device.is_none());
    }

    #[test]
    fn playback_body_that_is_not_an_object_is_a_codec_error() {
        let server = TestHttpServer::spawn(move |_head| (200, Vec::new(), br#"[]"#.to_vec()));
        let dir = TempDir::new("webapi-playback-malformed");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        assert!(matches!(
            api.get_playback_state().unwrap_err(),
            SpotifyError::Codec(_)
        ));
    }

    #[test]
    fn playback_state_204_or_empty_body_means_no_active_device() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let calls = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&calls);
        let server =
            TestHttpServer::spawn(move |_head| match counter.fetch_add(1, Ordering::Relaxed) {
                0 => (204, Vec::new(), Vec::new()),
                _ => (200, Vec::new(), Vec::new()),
            });
        let dir = TempDir::new("webapi-remote-204");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        assert_eq!(api.get_playback_state().unwrap(), None);
        assert_eq!(api.get_playback_state().unwrap(), None);
    }

    #[test]
    fn remote_404_maps_to_api_error_and_429_arms_the_shared_cooldown() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                404,
                Vec::new(),
                br#"{"error":{"status":404,"message":"NO_ACTIVE_DEVICE"}}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-remote-404");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        assert_eq!(
            api.player_pause(None).unwrap_err(),
            SpotifyError::Api {
                status: 404,
                message: "NO_ACTIVE_DEVICE".into()
            }
        );

        let server = TestHttpServer::spawn(move |_head| {
            (
                429,
                vec![("Retry-After".to_string(), "30".to_string())],
                br#"{"error":{"status":429}}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-remote-429");
        let limiter: RateLimitUntil = Arc::new(Mutex::new(RateLimitState::default()));
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"))
            .with_rate_limiter(Arc::clone(&limiter));
        assert_eq!(
            api.get_devices().unwrap_err(),
            SpotifyError::RateLimited {
                retry_after_secs: Some(30),
                quota_exceeded: false
            }
        );
        // The next remote call is refused by the shared cooldown, no network.
        assert!(matches!(
            api.get_playback_state().unwrap_err(),
            SpotifyError::RateLimited { .. }
        ));
        assert_eq!(server.requests(), 1);
    }

    #[test]
    fn api_error_maps_status_and_message() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                404,
                Vec::new(),
                br#"{"error":{"status":404,"message":"Not found"}}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-error");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let err = api.get_user_playlists(10, 0).unwrap_err();
        assert_eq!(
            err,
            SpotifyError::Api {
                status: 404,
                message: "Not found".into()
            }
        );
    }

    #[test]
    fn home_feed_assembles_all_sections() {
        let server = TestHttpServer::spawn(move |head| {
            let path = request_path(head);
            if path.starts_with("/v1/me/player/recently-played") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"track":{"id":"t1","name":"Recent"}}]}"#.to_vec(),
                )
            } else if path.starts_with("/v1/me/playlists") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"id":"p1","name":"One"},{"id":"p2","name":"Two"}]}"#.to_vec(),
                )
            } else if path.starts_with("/v1/me/albums") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"album":{"id":"a1","name":"Saved","artists":[{"name":"X"}]}}]}"#
                        .to_vec(),
                )
            } else {
                (404, Vec::new(), Vec::new())
            }
        });
        let dir = TempDir::new("webapi-home");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let feed = api.get_home_feed().unwrap();
        assert!(feed.greeting.starts_with("Good"));
        // Saved albums populate the release rail; recently played is real
        // listening history, never relabelled saved tracks.
        assert_eq!(feed.new_releases.len(), 1);
        assert_eq!(feed.recently_played.len(), 1);
        assert_eq!(feed.recently_played[0].title, "Recent");
        assert_eq!(feed.quick_picks.len(), 1);
        assert_eq!(feed.made_for_you.len(), 1);
        assert_eq!(server.requests(), 3);
    }

    #[test]
    fn home_feed_degrades_to_empty_history_on_missing_scope() {
        let server = TestHttpServer::spawn(move |head| {
            let path = request_path(head);
            if path.starts_with("/v1/me/player/recently-played") {
                (
                    403,
                    Vec::new(),
                    br#"{"error":{"status":403,"message":"Insufficient client scope"}}"#.to_vec(),
                )
            } else {
                (200, Vec::new(), br#"{"items":[]}"#.to_vec())
            }
        });
        let dir = TempDir::new("webapi-home-403");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let feed = api.get_home_feed().unwrap();
        assert!(feed.recently_played.is_empty());
    }

    #[test]
    fn home_feed_propagates_rate_limit() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                429,
                vec![("Retry-After".to_string(), "30".to_string())],
                br#"{"error":{"status":429}}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-home-429");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        assert!(matches!(
            api.get_home_feed().unwrap_err(),
            SpotifyError::RateLimited { .. }
        ));
    }

    #[test]
    fn current_user_parses_id_and_optional_display_name() {
        let server = TestHttpServer::spawn(move |head| {
            assert!(request_path(head).starts_with("/v1/me"));
            (
                200,
                Vec::new(),
                br#"{"id":"user-1","display_name":"User One","country":"DE","product":"premium"}"#
                    .to_vec(),
            )
        });
        let dir = TempDir::new("webapi-me");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let profile = api.get_current_user().unwrap();
        assert_eq!(profile.id, "user-1");
        assert_eq!(profile.display_name, "User One");
    }

    #[test]
    fn current_user_falls_back_to_id_when_display_name_is_withheld() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                200,
                Vec::new(),
                br#"{"id":"user-2","display_name":null,"email":null}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-me-null");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let profile = api.get_current_user().unwrap();
        assert_eq!(profile.id, "user-2");
        assert_eq!(profile.display_name, "user-2");
    }

    #[test]
    fn rate_limit_maps_retry_after_and_quota_exceeded() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                429,
                vec![("Retry-After".to_string(), "7".to_string())],
                br#"{"error":{"status":429,"message":"API rate limit exceeded"},"reason":"QUOTA_EXCEEDED"}"#
                    .to_vec(),
            )
        });
        let dir = TempDir::new("webapi-429");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let err = api.get_user_playlists(10, 0).unwrap_err();
        assert_eq!(
            err,
            SpotifyError::RateLimited {
                retry_after_secs: Some(7),
                quota_exceeded: true
            }
        );
        assert!(err.to_string().contains("retry after 7 s"));
        assert!(err.to_string().contains("quota exceeded"));
    }

    #[test]
    fn plain_rate_limit_without_headers_still_maps() {
        let server = TestHttpServer::spawn(move |_head| {
            (429, Vec::new(), br#"{"error":{"status":429}}"#.to_vec())
        });
        let dir = TempDir::new("webapi-429-plain");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        assert_eq!(
            api.get_user_playlists(10, 0).unwrap_err(),
            SpotifyError::RateLimited {
                retry_after_secs: None,
                quota_exceeded: false
            }
        );
    }

    #[test]
    fn default_base_url_is_the_production_api() {
        let dir = TempDir::new("webapi-default");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token");
        assert_eq!(api.base_url(), "https://api.spotify.com/v1");
    }

    #[test]
    fn recently_played_parses_items_track() {
        let server = TestHttpServer::spawn(move |head| {
            assert!(request_path(head).starts_with("/v1/me/player/recently-played?limit=20"));
            (
                200,
                Vec::new(),
                br#"{"items":[{"track":{"id":"t1","name":"Song","artists":[{"id":"ar1","name":"A"}]}},{"track":{"id":"t2","name":"Other"}}]}"#
                    .to_vec(),
            )
        });
        let dir = TempDir::new("webapi-recent");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let tracks = api.get_recently_played(20).unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "t1");
        assert_eq!(tracks[0].artist_id, "ar1");
        assert_eq!(tracks[1].title, "Other");
    }

    #[test]
    fn saved_albums_parse_items_album_with_tracks() {
        let server = TestHttpServer::spawn(move |head| {
            assert!(request_path(head).starts_with("/v1/me/albums?limit=10&offset=0"));
            (
                200,
                Vec::new(),
                br#"{"items":[{"album":{"id":"a1","name":"Album","artists":[{"name":"X"}],"release_date":"2001-02-03","tracks":{"items":[{"id":"t1","name":"One"}]}}}]}"#
                    .to_vec(),
            )
        });
        let dir = TempDir::new("webapi-albums");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let albums = api.get_saved_albums(10, 0).unwrap();
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].year, 2001);
        assert_eq!(albums[0].tracks.len(), 1);
        assert_eq!(albums[0].tracks[0].id, "t1");
    }

    #[test]
    fn album_detail_includes_embedded_tracks() {
        let server = TestHttpServer::spawn(move |head| {
            match request_path(head) {
                "/v1/albums/good" => (
                    200,
                    Vec::new(),
                    br#"{"id":"good","name":"Album","artists":[{"name":"X"}],"release_date":"1999-05-01","images":[{"url":"https://img/a.jpg"}],"tracks":{"items":[{"id":"t1","name":"One","artists":[{"id":"ar1","name":"X"}]}]}}"#
                        .to_vec(),
                ),
                // A 2xx payload without an id is a malformed answer.
                "/v1/albums/bad" => (200, Vec::new(), br#"{"name":"No id"}"#.to_vec()),
                other => panic!("unexpected request {other}"),
            }
        });
        let dir = TempDir::new("webapi-album-detail");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let album = api.get_album("good").unwrap();
        assert_eq!(album.id, "good");
        assert_eq!(album.tracks.len(), 1);
        // Embedded tracks inherit the parent album's identity and artwork.
        assert_eq!(album.tracks[0].album_id, "good");
        assert_eq!(album.tracks[0].album, "Album");
        assert_eq!(
            album.tracks[0].artwork_url.as_deref(),
            Some("https://img/a.jpg")
        );
        assert_eq!(album.artwork_url.as_deref(), Some("https://img/a.jpg"));
        assert!(matches!(
            api.get_album("bad").unwrap_err(),
            SpotifyError::Codec(_)
        ));
    }

    #[test]
    fn artist_detail_and_albums_use_supported_endpoints() {
        let server = TestHttpServer::spawn(move |head| {
            let path = request_path(head);
            if path == "/v1/artists/ar1" {
                (
                    200,
                    Vec::new(),
                    br#"{"id":"ar1","name":"Artist","genres":["rock"],"followers":{"total":5}}"#
                        .to_vec(),
                )
            } else if path
                .starts_with("/v1/artists/ar1/albums?include_groups=album,single&limit=10")
            {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"id":"a1","name":"A"},{"id":"a2","name":"B"}]}"#.to_vec(),
                )
            } else {
                panic!("unexpected request {path}");
            }
        });
        let dir = TempDir::new("webapi-artist");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));
        let artist = api.get_artist("ar1").unwrap();
        assert_eq!(artist.name, "Artist");
        assert_eq!(artist.followers, 5);
        let albums = api.get_artist_albums("ar1", 10).unwrap();
        assert_eq!(albums.len(), 2);
    }

    #[test]
    fn create_playlist_posts_body_and_invalidates_playlist_cache() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&requests);
        let server = TestHttpServer::spawn(move |head| {
            recorder.lock().unwrap().push(head.to_string());
            if head.starts_with("POST /v1/me/playlists") {
                (
                    201,
                    Vec::new(),
                    br#"{"id":"p1","name":"New","description":"desc","items":{"total":0}}"#
                        .to_vec(),
                )
            } else {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"id":"p0","name":"Before"}]}"#.to_vec(),
                )
            }
        });
        let dir = TempDir::new("webapi-create-playlist");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));

        assert_eq!(api.get_user_playlists(10, 0).unwrap().len(), 1);
        assert_eq!(api.get_user_playlists(10, 0).unwrap().len(), 1);
        assert_eq!(server.requests(), 1, "second read is cached");

        let playlist = api.create_playlist("New", "desc", false).unwrap();
        assert_eq!(playlist.id, "p1");
        assert_eq!(server.requests(), 2);

        // The cached /me/playlists page was dropped: the next read refetches.
        assert_eq!(api.get_user_playlists(10, 0).unwrap().len(), 1);
        assert_eq!(server.requests(), 3);

        let recorded = requests.lock().unwrap();
        let post = recorded
            .iter()
            .find(|head| head.starts_with("POST /v1/me/playlists"))
            .expect("POST recorded");
        assert!(post.contains(r#""name":"New""#), "{post}");
        assert!(post.contains(r#""description":"desc""#), "{post}");
        assert!(post.contains(r#""public":false"#), "{post}");
    }

    #[test]
    fn add_track_to_playlist_posts_uri_and_invalidates_track_cache() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorder = Arc::clone(&requests);
        let server = TestHttpServer::spawn(move |head| {
            recorder.lock().unwrap().push(head.to_string());
            if head.starts_with("POST /v1/playlists/p1/items") {
                (201, Vec::new(), br#"{"snapshot_id":"s1"}"#.to_vec())
            } else {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"item":{"id":"t1","name":"Song"}}]}"#.to_vec(),
                )
            }
        });
        let dir = TempDir::new("webapi-add-track");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));

        assert_eq!(api.get_playlist_tracks("p1", 10, 0).unwrap().len(), 1);
        assert_eq!(api.get_playlist_tracks("p1", 10, 0).unwrap().len(), 1);
        assert_eq!(server.requests(), 1);

        api.add_track_to_playlist("p1", "spotify:track:t1").unwrap();
        assert_eq!(server.requests(), 2);
        assert_eq!(api.get_playlist_tracks("p1", 10, 0).unwrap().len(), 1);
        assert_eq!(server.requests(), 3);

        let recorded = requests.lock().unwrap();
        let post = recorded
            .iter()
            .find(|head| head.starts_with("POST /v1/playlists/p1/items"))
            .expect("POST recorded");
        assert!(post.contains(r#""uris":["spotify:track:t1"]"#), "{post}");
    }

    #[test]
    fn toggle_like_invalidates_saved_track_cache() {
        let server = TestHttpServer::spawn(move |head| {
            if head.starts_with("PUT /v1/me/tracks?ids=t1") {
                (204, Vec::new(), Vec::new())
            } else {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"track":{"id":"t1","name":"Song"}}]}"#.to_vec(),
                )
            }
        });
        let dir = TempDir::new("webapi-like-invalidate");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"));

        assert_eq!(api.get_saved_tracks(10, 0).unwrap().len(), 1);
        assert_eq!(api.get_saved_tracks(10, 0).unwrap().len(), 1);
        assert_eq!(server.requests(), 1);

        assert!(api.toggle_like("t1", false).unwrap());
        assert_eq!(server.requests(), 2);
        assert_eq!(api.get_saved_tracks(10, 0).unwrap().len(), 1);
        assert_eq!(server.requests(), 3);
    }

    /// Real baseline JPEG bytes (4:2:0) from the codec fixtures.
    const JPEG_FIXTURE: &[u8] = include_bytes!("../../spotifast-codec/tests/fixtures/jpeg_420.jpg");

    #[test]
    fn artwork_fetch_caches_real_jpeg_bytes() {
        let server = TestHttpServer::spawn(move |head| {
            assert_eq!(request_path(head), "/art/cover.jpg");
            (200, Vec::new(), JPEG_FIXTURE.to_vec())
        });
        let dir = TempDir::new("webapi-artwork");
        let shared = cache(&dir);
        let api =
            SpotifyWebApi::new(HttpClient::new(), shared, "token").with_base_url(server.url("/v1"));
        let url = server.url("/art/cover.jpg");

        let first = api.fetch_artwork(&url).unwrap();
        assert_eq!(first, JPEG_FIXTURE);
        // The bytes really are a decodable JPEG, not an opaque blob.
        spotifast_codec::image::decode_auto(&first).expect("valid JPEG fixture");
        assert_eq!(server.requests(), 1);

        let second = api.fetch_artwork(&url).unwrap();
        assert_eq!(second, first);
        assert_eq!(server.requests(), 1, "second fetch is served from cache");
    }

    #[test]
    fn artwork_rejects_cleartext_outside_loopback_origins() {
        // HTTPS is always allowed.
        assert!(check_artwork_url(SPOTIFY_API_BASE, "https://i.scdn.co/image/x.jpg").is_ok());
        // Cleartext HTTP is rejected against the production origin...
        assert!(check_artwork_url(SPOTIFY_API_BASE, "http://127.0.0.1:8080/x.jpg").is_err());
        assert!(check_artwork_url(SPOTIFY_API_BASE, "http://example.com/x.jpg").is_err());
        // ...even for loopback targets, and non-loopback hosts stay rejected
        // even when the API origin itself is loopback.
        assert!(check_artwork_url("http://127.0.0.1:8080/v1", "http://example.com/x.jpg").is_err());
        assert!(check_artwork_url("http://127.0.0.1:8080/v1", "http://127.0.0.1:9/x.jpg").is_ok());
        assert!(check_artwork_url("http://127.0.0.1:8080/v1", "http://[::1]:9/x.jpg").is_ok());

        let dir = TempDir::new("webapi-artwork-http");
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token");
        assert!(
            !api.is_loopback_origin(),
            "production origin is not loopback"
        );
        assert!(matches!(
            api.fetch_artwork("http://127.0.0.1:9/x.jpg").unwrap_err(),
            SpotifyError::Protocol(_)
        ));
        // A loopback API origin allows cleartext artwork there (tests only).
        let local = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url("http://127.0.0.1:8080/v1");
        assert!(local.is_loopback_origin());
    }

    #[test]
    fn artwork_rejects_oversized_payload_and_does_not_cache_it() {
        let server = TestHttpServer::spawn(move |_head| {
            (200, Vec::new(), vec![0xFFu8; MAX_ARTWORK_BYTES + 1])
        });
        let dir = TempDir::new("webapi-artwork-big");
        let shared = cache(&dir);
        let api = SpotifyWebApi::new(HttpClient::new(), shared.clone(), "token")
            .with_base_url(server.url("/v1"));
        let url = server.url("/art/huge.jpg");
        // The transport cap rejects the body while reading it.
        assert!(matches!(
            api.fetch_artwork(&url).unwrap_err(),
            SpotifyError::Net(_)
        ));
        assert_eq!(shared.get(&format!("art:{url}")), None);
    }

    #[test]
    fn in_flight_json_response_from_a_retired_namespace_is_not_cached() {
        use std::sync::mpsc;
        let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let server = TestHttpServer::spawn(move |head| {
            assert!(request_path(head).starts_with("/v1/me/tracks"));
            arrived_tx.send(()).expect("test still waiting");
            release_rx.lock().unwrap().recv().expect("test releases");
            (
                200,
                Vec::new(),
                br#"{"items":[{"track":{"id":"t1","name":"Account A"}}]}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-namespace");
        let shared = cache(&dir);
        let api = SpotifyWebApi::new(HttpClient::new(), Arc::clone(&shared), "token")
            .with_base_url(server.url("/v1"));
        let fetch = std::thread::spawn(move || api.get_saved_tracks(10, 0));
        arrived_rx.recv().expect("request reached the server");

        let old_namespace = shared.namespace();
        // Logout/account switch retires the namespace mid-flight.
        shared.clear();
        release_tx.send(()).expect("server still blocked");

        assert_eq!(fetch.join().unwrap().unwrap().len(), 1);
        assert_eq!(
            shared.get("webapi:fresh:/me/tracks?limit=10&offset=0"),
            None,
            "account A's response must not land in account B's cache"
        );
        assert_eq!(
            shared.l2().get(&format!(
                "{old_namespace}:webapi:fresh:/me/tracks?limit=10&offset=0"
            )),
            None,
            "the retired write must not reach L2 either"
        );
    }

    #[test]
    fn in_flight_artwork_from_a_retired_namespace_is_not_cached() {
        use std::sync::mpsc;
        let (arrived_tx, arrived_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let server = TestHttpServer::spawn(move |head| {
            assert_eq!(request_path(head), "/art/cover.jpg");
            arrived_tx.send(()).expect("test still waiting");
            release_rx.lock().unwrap().recv().expect("test releases");
            (200, Vec::new(), vec![1, 2, 3, 4])
        });
        let dir = TempDir::new("webapi-namespace-art");
        let shared = cache(&dir);
        let api = SpotifyWebApi::new(HttpClient::new(), Arc::clone(&shared), "token")
            .with_base_url(server.url("/v1"));
        let url = server.url("/art/cover.jpg");
        let fetch_url = url.clone();
        let fetch = std::thread::spawn(move || api.fetch_artwork(&fetch_url));
        arrived_rx.recv().expect("request reached the server");

        let old_namespace = shared.namespace();
        shared.clear();
        release_tx.send(()).expect("server still blocked");

        assert_eq!(fetch.join().unwrap().unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(shared.get(&format!("art:{url}")), None);
        assert_eq!(
            shared.l2().get(&format!("{old_namespace}:art:{url}")),
            None,
            "the retired artwork write must not reach L2"
        );
    }

    #[test]
    fn rate_limit_cooldown_blocks_further_requests() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                429,
                vec![("Retry-After".to_string(), "30".to_string())],
                br#"{"error":{"status":429}}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-cooldown");
        let limiter: RateLimitUntil = Arc::new(Mutex::new(RateLimitState::default()));
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"))
            .with_rate_limiter(Arc::clone(&limiter));

        assert_eq!(
            api.get_user_playlists(10, 0).unwrap_err(),
            SpotifyError::RateLimited {
                retry_after_secs: Some(30),
                quota_exceeded: false
            }
        );
        assert_eq!(server.requests(), 1);
        assert!(limiter.lock().unwrap().until.is_some());

        // Another client sharing the limiter is blocked, without any network.
        let other = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"))
            .with_rate_limiter(Arc::clone(&limiter));
        match other.get_saved_tracks(10, 0).unwrap_err() {
            SpotifyError::RateLimited {
                retry_after_secs: Some(secs),
                quota_exceeded: false,
            } => assert!((1..=30).contains(&secs), "remaining cooldown {secs}"),
            other => panic!("expected RateLimited, got {other:?}"),
        }
        assert_eq!(server.requests(), 1, "cooldown must not touch the network");
    }

    #[test]
    fn quota_exceeded_without_retry_after_defaults_to_a_minute() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                429,
                Vec::new(),
                br#"{"error":{"status":429,"message":"API rate limit exceeded"},"reason":"QUOTA_EXCEEDED"}"#
                    .to_vec(),
            )
        });
        let dir = TempDir::new("webapi-quota");
        let limiter: RateLimitUntil = Arc::new(Mutex::new(RateLimitState::default()));
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"))
            .with_rate_limiter(Arc::clone(&limiter));
        assert_eq!(
            api.get_user_playlists(10, 0).unwrap_err(),
            SpotifyError::RateLimited {
                retry_after_secs: None,
                quota_exceeded: true
            }
        );
        let until = limiter.lock().unwrap().until.expect("cooldown armed");
        assert!(until > unix_now() + 50, "quota default is one minute");
    }

    #[test]
    fn a_retired_session_handle_cannot_rearm_the_cooldown() {
        let server = TestHttpServer::spawn(move |_head| {
            (
                429,
                vec![("Retry-After".to_string(), "30".to_string())],
                br#"{"error":{"status":429}}"#.to_vec(),
            )
        });
        let dir = TempDir::new("webapi-retired-cooldown");
        let limiter: RateLimitUntil = Arc::new(Mutex::new(RateLimitState::default()));
        let api = SpotifyWebApi::new(HttpClient::new(), cache(&dir), "token")
            .with_base_url(server.url("/v1"))
            .with_rate_limiter(Arc::clone(&limiter));
        // Account clear bumps the epoch (as SpotifyClient does on logout).
        limiter.lock().unwrap().epoch += 1;

        assert!(matches!(
            api.get_user_playlists(10, 0).unwrap_err(),
            SpotifyError::RateLimited { .. }
        ));
        assert!(
            limiter.lock().unwrap().until.is_none(),
            "a handle from the retired session must not arm the successor's cooldown"
        );
    }
}
