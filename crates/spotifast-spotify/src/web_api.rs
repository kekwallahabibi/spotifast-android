//! Typed Spotify Web API client with a stale-while-revalidate cache.
//!
//! Every successful JSON response is stored twice in the tiered cache: once
//! under a short "fresh" TTL and once under a long "stale" TTL. A fresh hit is
//! served directly; a stale hit is served immediately while a background
//! thread refreshes it (or synchronously, depending on [`RefreshMode`]).

use std::sync::Arc;

use spotifast_codec::json::{self, JsonValue};
use spotifast_net::http::{HttpClient, HttpRequest, HttpResponse, Method};
use spotifast_net::url::percent_encode;
use spotifast_store::cache::TieredCache;
use spotifast_store::model::{
    Album, Artist, HomeFeed, Playlist, SearchResults, Track, UserProfile,
};

use crate::{unix_now, SpotifyError};

/// Production Web API origin.
pub const SPOTIFY_API_BASE: &str = "https://api.spotify.com/v1";

/// Default lifetime of a fresh cache entry.
pub const DEFAULT_FRESH_TTL_SECS: u64 = 300;
/// Default lifetime of the stale copy (7 days).
pub const DEFAULT_STALE_TTL_SECS: u64 = 7 * 24 * 60 * 60;

/// What to do when only a stale cache entry exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RefreshMode {
    /// Return the stale value now and refresh in a background thread.
    #[default]
    Background,
    /// Refresh synchronously before returning.
    Blocking,
}

/// Spotify Web API facade backed by [`HttpClient`] and [`TieredCache`].
pub struct SpotifyWebApi {
    http: HttpClient,
    cache: Arc<TieredCache>,
    access_token: String,
    base_url: String,
    fresh_ttl_secs: u64,
    stale_ttl_secs: u64,
    refresh_mode: RefreshMode,
}

impl SpotifyWebApi {
    /// Creates an API client for the production endpoint.
    pub fn new(http: HttpClient, cache: Arc<TieredCache>, access_token: impl Into<String>) -> Self {
        Self {
            http,
            cache,
            access_token: access_token.into(),
            base_url: SPOTIFY_API_BASE.to_string(),
            fresh_ttl_secs: DEFAULT_FRESH_TTL_SECS,
            stale_ttl_secs: DEFAULT_STALE_TTL_SECS,
            refresh_mode: RefreshMode::default(),
        }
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

    fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, SpotifyError> {
        let url = format!("{}{}", self.base_url, path);
        let mut request = HttpRequest::new(method, url)
            .header("Authorization", format!("Bearer {}", self.access_token))
            .header("Accept", "application/json");
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body.to_vec());
        }
        let response = self.http.send(request)?;
        match response.status {
            200..=299 => Ok(response),
            429 => {
                let retry_after_secs = response
                    .header("retry-after")
                    .and_then(|value| value.trim().parse::<u64>().ok());
                let text = String::from_utf8_lossy(&response.body);
                let quota_exceeded = json::parse(&text)
                    .map(|value| reports_quota_exceeded(&value))
                    .unwrap_or(false);
                Err(SpotifyError::RateLimited {
                    retry_after_secs,
                    quota_exceeded,
                })
            }
            status => Err(SpotifyError::Api {
                status,
                message: response_error_message(&response),
            }),
        }
    }

    fn fetch_and_store(&self, path: &str) -> Result<JsonValue, SpotifyError> {
        let response = self.send(Method::Get, path, None)?;
        let text = String::from_utf8_lossy(&response.body).into_owned();
        let value = json::parse(&text)?;
        self.cache.insert(
            format!("webapi:fresh:{path}"),
            text.clone().into_bytes(),
            self.fresh_ttl_secs,
        );
        self.cache.insert(
            format!("webapi:stale:{path}"),
            text.into_bytes(),
            self.stale_ttl_secs,
        );
        Ok(value)
    }

    fn spawn_refresh(&self, path: &str) {
        let http = self.http.clone();
        let cache = Arc::clone(&self.cache);
        let access_token = self.access_token.clone();
        let base_url = self.base_url.clone();
        let fresh_ttl_secs = self.fresh_ttl_secs;
        let stale_ttl_secs = self.stale_ttl_secs;
        let path = path.to_string();
        std::thread::spawn(move || {
            let api = SpotifyWebApi {
                http,
                cache,
                access_token,
                base_url,
                fresh_ttl_secs,
                stale_ttl_secs,
                refresh_mode: RefreshMode::Blocking,
            };
            let _ = api.fetch_and_store(&path);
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

    // -- endpoints ---------------------------------------------------------

    /// Everything the home screen needs (new releases, playlists, saved tracks).
    pub fn get_home_feed(&self) -> Result<HomeFeed, SpotifyError> {
        let releases = self.cached_json("/browse/new-releases?limit=20")?;
        let new_releases: Vec<Album> = paging_items(releases.get("albums"))
            .iter()
            .filter_map(parse_album)
            .collect();

        let playlists = self.get_user_playlists(20, 0)?;
        let saved_tracks = self.get_saved_tracks(20, 0)?;

        let split = playlists.len() / 2;
        let quick_picks = playlists[..split].to_vec();
        let made_for_you = playlists[split..].to_vec();
        Ok(HomeFeed {
            greeting: greeting(),
            quick_picks,
            recently_played: saved_tracks,
            new_releases,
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

    /// Tracks of one playlist (`/playlists/{id}/tracks`).
    pub fn get_playlist_tracks(
        &self,
        playlist_id: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Track>, SpotifyError> {
        let path = format!(
            "/playlists/{}/tracks?limit={}&offset={}",
            percent_encode(playlist_id),
            clamp_limit(limit),
            offset
        );
        let value = self.cached_json(&path)?;
        Ok(paging_items(Some(&value))
            .iter()
            .map(|item| item.get("track").unwrap_or(item))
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
        Ok(!currently_liked)
    }

    /// Starts or resumes playback.
    pub fn player_play(
        &self,
        context_uri: Option<&str>,
        uris: Option<&[String]>,
        position_ms: Option<u32>,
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
        self.send(Method::Put, "/me/player/play", Some(body.as_bytes()))?;
        Ok(())
    }

    /// Pauses playback.
    pub fn player_pause(&self) -> Result<(), SpotifyError> {
        self.send(Method::Post, "/me/player/pause", None)?;
        Ok(())
    }

    /// Skips to the next track.
    pub fn player_next(&self) -> Result<(), SpotifyError> {
        self.send(Method::Post, "/me/player/next", None)?;
        Ok(())
    }

    /// Skips to the previous track.
    pub fn player_previous(&self) -> Result<(), SpotifyError> {
        self.send(Method::Post, "/me/player/previous", None)?;
        Ok(())
    }

    /// Seeks within the current track.
    pub fn player_seek(&self, position_ms: u32) -> Result<(), SpotifyError> {
        let path = format!("/me/player/seek?position_ms={position_ms}");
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
}

fn clamp_limit(limit: usize) -> usize {
    limit.clamp(1, 50)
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

fn parse_track(value: &JsonValue) -> Option<Track> {
    let id = string_field(value, "id")?;
    Some(Track {
        id,
        uri: string_field(value, "uri").unwrap_or_default(),
        title: string_field(value, "name").unwrap_or_default(),
        artist: artists(value),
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
            .get("tracks")
            .and_then(|tracks| tracks.get("total"))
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
        "artists": [{"name": "Rick Astley"}],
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
        assert_eq!(playlist.track_count, 42);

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
        let api =
            SpotifyWebApi::new(HttpClient::new(), shared, "token").with_base_url(server.url("/v1"));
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
        api.player_play(Some("spotify:playlist:1"), None, Some(1000))
            .unwrap();
        api.player_pause().unwrap();
        api.player_next().unwrap();
        api.player_previous().unwrap();
        api.player_seek(500).unwrap();
        api.player_transfer("device-9").unwrap();

        let recorded = requests.lock().unwrap();
        assert!(recorded[0].starts_with("PUT /v1/me/player/play"));
        assert!(recorded[0].contains(r#""context_uri":"spotify:playlist:1""#));
        assert!(recorded[0].contains(r#""position_ms":1000"#));
        assert!(recorded[1].starts_with("POST /v1/me/player/pause"));
        assert!(recorded[2].starts_with("POST /v1/me/player/next"));
        assert!(recorded[3].starts_with("POST /v1/me/player/previous"));
        assert!(recorded[4].starts_with("PUT /v1/me/player/seek?position_ms=500"));
        assert!(recorded[5].starts_with("PUT /v1/me/player"));
        assert!(recorded[5].contains(r#""device_ids":["device-9"]"#));
        assert!(header_value(&recorded[0], "authorization").is_some());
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
            if path.starts_with("/v1/browse/new-releases") {
                (
                    200,
                    Vec::new(),
                    br#"{"albums":{"items":[{"id":"a1","name":"New","artists":[{"name":"X"}]}]}}"#
                        .to_vec(),
                )
            } else if path.starts_with("/v1/me/playlists") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"id":"p1","name":"One"},{"id":"p2","name":"Two"}]}"#.to_vec(),
                )
            } else if path.starts_with("/v1/me/tracks") {
                (
                    200,
                    Vec::new(),
                    br#"{"items":[{"track":{"id":"t1","name":"Recent"}}]}"#.to_vec(),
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
        assert_eq!(feed.new_releases.len(), 1);
        assert_eq!(feed.recently_played.len(), 1);
        assert_eq!(feed.quick_picks.len(), 1);
        assert_eq!(feed.made_for_you.len(), 1);
        assert_eq!(server.requests(), 3);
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
}
