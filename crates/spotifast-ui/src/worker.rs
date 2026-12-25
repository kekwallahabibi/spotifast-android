//! Dedicated off-thread worker for Web API data and artwork decoding.
//!
//! `SpotifastApp` owns one [`DataWorker`] (a single named thread) and never
//! blocks the event loop on network I/O (R-UI-4). Requests carry the session
//! generation they were issued under; the worker skips requests of an older
//! generation and the app discards any result whose generation changed while
//! it was in flight (R-AUTH-7, R-AUTH-11).
//!
//! Every [`SpotifyError`] is mapped to a fixed, token-free UI message here
//! (R-UI-1): server-provided text never reaches the screen.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use spotifast_codec::image::{decode_auto, image_dimensions, resize_bilinear, RgbaImage};
use spotifast_spotify::client::SpotifyClient;
use spotifast_spotify::SpotifyError;
use spotifast_store::model::{
    Album, Artist, HomeFeed, PlaybackDevice, Playlist, RemotePlaybackState, RepeatMode,
    SearchResults, Track, UserProfile,
};

/// Edge length of decoded artwork textures handed to the renderers.
pub(crate) const ARTWORK_TEXTURE_SIZE: u32 = 128;
/// Largest artwork accepted before decoding (2048 x 2048 = 16 MiB RGBA).
///
/// The texture is 128 px; a 4 MiB compressed file must not be able to expand
/// into the codec's 8192 x 8192 worst case (256 MiB) on a phone.
const MAX_ARTWORK_PIXELS: u64 = 2048 * 2048;

/// Classification of a fixed worker error, so the UI never parses message
/// text to decide what happened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WorkErrorKind {
    /// Anything else: shown as one line of feedback.
    #[default]
    Other,
    /// The Web API rate-limited the request: remote polls pause until the
    /// shared cooldown expires.
    RateLimited,
    /// No Spotify device is active: the remote track is cleared.
    NoActiveDevice,
    /// The grant lacks a required scope: retrying cannot succeed.
    MissingScope,
}

/// A failed worker request, already reduced to safe UI text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkError {
    /// Fixed user-facing message; never contains server or callback text.
    pub message: String,
    /// The grant is gone: the UI must show the signed-out state.
    pub session_expired: bool,
    /// Machine-readable classification for UI decisions.
    pub kind: WorkErrorKind,
    /// Server-requested wait of a rate limit, when the response carried one.
    pub retry_after_secs: Option<u64>,
}

impl WorkError {
    fn fixed(message: impl Into<String>, session_expired: bool, kind: WorkErrorKind) -> Self {
        Self {
            message: message.into(),
            session_expired,
            kind,
            retry_after_secs: None,
        }
    }

    /// Maps a [`SpotifyError`] onto a fixed message (R-UI-1).
    pub fn from_spotify(err: &SpotifyError) -> Self {
        let (message, session_expired, kind) = match err {
            SpotifyError::InvalidGrant(_) => (
                "Session expired. Sign in again.".to_string(),
                true,
                WorkErrorKind::Other,
            ),
            SpotifyError::Auth(_) => ("Sign in required".to_string(), false, WorkErrorKind::Other),
            SpotifyError::RateLimited {
                retry_after_secs, ..
            } => (
                match retry_after_secs {
                    Some(secs) => format!("Rate limited. Wait {secs}s"),
                    None => "Rate limited. Please wait".to_string(),
                },
                false,
                WorkErrorKind::RateLimited,
            ),
            SpotifyError::Net(_) => (
                "Network unavailable".to_string(),
                false,
                WorkErrorKind::Other,
            ),
            SpotifyError::Api {
                status: 403,
                message,
            } if message.to_ascii_lowercase().contains("scope") => {
                // A grant saved before a scope was added cannot be widened by
                // a refresh: only a new login grants it. Other 403s (a
                // disallowed action) stay generic.
                (
                    "Missing Spotify permission. Sign in again.".to_string(),
                    false,
                    WorkErrorKind::MissingScope,
                )
            }
            SpotifyError::Api { .. } => (
                "Spotify API request failed".to_string(),
                false,
                WorkErrorKind::Other,
            ),
            SpotifyError::Codec(_) | SpotifyError::Protocol(_) | SpotifyError::Crypto(_) => (
                "Unexpected response from Spotify".to_string(),
                false,
                WorkErrorKind::Other,
            ),
        };
        let mut error = Self::fixed(message, session_expired, kind);
        if let SpotifyError::RateLimited {
            retry_after_secs, ..
        } = err
        {
            error.retry_after_secs = *retry_after_secs;
        }
        error
    }

    /// Maps an OAuth completion error onto a fixed, token-free UI message
    /// (R-UI-1). Auth details (redirect URI, `error_description`, tokens)
    /// never reach the screen or a log (R-SEC-4).
    ///
    /// Classification matches the *structured prefix* of the messages this
    /// workspace generates, never a substring of the whole text: the OAuth
    /// error message embeds the server's `error_description`, which is
    /// attacker-chosen and must not be able to select another branch.
    pub fn from_login(err: &SpotifyError) -> Self {
        let fixed = |text: &str| Self::fixed(text, false, WorkErrorKind::Other);
        match err {
            SpotifyError::Auth(message) => {
                if message.starts_with("no pending PKCE")
                    || message.starts_with("pending login changed")
                {
                    fixed("Login session expired. Tap Log in again.")
                } else if message.starts_with("OAuth state mismatch") {
                    fixed("Login state mismatch. Tap Log in again.")
                } else if message.starts_with("OAuth redirect URI mismatch") {
                    fixed("Redirect URI mismatch. Use spotifast://callback.")
                } else if message.starts_with("OAuth redirect is missing the authorization code") {
                    fixed("Spotify returned no login code. Try again.")
                } else if message.starts_with("token endpoint rejected the login") {
                    fixed("Login failed. Check Client ID and redirect URI.")
                } else if message.starts_with("OAuth provider error: access_denied") {
                    fixed("Spotify login was cancelled. Tap Log in to retry.")
                } else {
                    // Token-endpoint payload problems and other auth
                    // failures: retrying the login is the only remedy.
                    fixed("Login failed. Tap Log in again.")
                }
            }
            // A dead code at the token endpoint is a failed login, not an
            // expired session: there was no session yet (R-AUTH-4 applies to
            // a stored grant, not to the login exchange).
            SpotifyError::InvalidGrant(_) => fixed("Login failed. Tap Log in again."),
            other => Self::from_spotify(other),
        }
    }

    /// Maps a remote-control error onto the P2 messages (R-UI-1).
    ///
    /// A `404` means no device is active, a `403` usually means the account
    /// lacks Premium, and a dead grant must sign the user out (R-UI-7).
    pub fn from_remote(err: &SpotifyError) -> Self {
        match err {
            SpotifyError::Api { status: 404, .. } => Self::fixed(
                "No active Spotify device — open Spotify on a device to remote control",
                false,
                WorkErrorKind::NoActiveDevice,
            ),
            // A 403 caused by a missing scope is not Premium: the scope
            // branch of `from_spotify` names the real remedy (sign in again).
            SpotifyError::Api {
                status: 403,
                message,
            } if !message.to_ascii_lowercase().contains("scope") => Self::fixed(
                "Spotify Premium required for remote control (or sign in again)",
                false,
                WorkErrorKind::Other,
            ),
            // Rate limits keep the generic mapping: it carries the server's
            // Retry-After and the RateLimited kind the poll pause keys on.
            SpotifyError::InvalidGrant(_) => Self::fixed(
                "Session expired — please sign in again",
                true,
                WorkErrorKind::Other,
            ),
            other => Self::from_spotify(other),
        }
    }

    /// Fixed message for artwork that could not be fetched or decoded.
    pub fn artwork() -> Self {
        Self::fixed("Artwork unavailable", false, WorkErrorKind::Other)
    }
}

/// One unit of work for the worker thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkKind {
    /// `/me` profile recovery plus the home feed.
    LoadHome,
    /// Liked songs, playlists and saved albums.
    LoadLibrary,
    /// Tracks of one playlist.
    LoadPlaylistTracks(String),
    /// Debounced multi-type search.
    Search(String),
    /// Album with its tracks.
    LoadAlbum(String),
    /// Artist profile with its albums.
    LoadArtist(String),
    /// Save/remove one track, returning the new liked state.
    ToggleLike {
        track_id: String,
        currently_liked: bool,
    },
    /// Create a playlist on the signed-in account.
    CreatePlaylist(String),
    /// Append a track URI to a playlist.
    AddTrackToPlaylist {
        playlist_id: String,
        track_uri: String,
    },
    /// Download, decode and downscale one artwork image.
    FetchArtwork(String),
    /// Finish an OAuth redirect (token exchange + `/me`) off the UI thread.
    CompleteLogin(String),
    // -- Spotify Connect remote control (P2) -------------------------------
    /// `GET /me/player/devices` (never cached).
    LoadDevices,
    /// `GET /me/player` (never cached; `204` is "no active device").
    LoadPlaybackState,
    /// Start playback of `uris` on the active device.
    RemotePlay { uris: Option<Vec<String>> },
    /// Pause the active device.
    RemotePause,
    /// Skip to the next track.
    RemoteNext,
    /// Skip to the previous track.
    RemotePrevious,
    /// Seek the active device.
    RemoteSeek(u32),
    /// Enable or disable shuffle.
    RemoteSetShuffle(bool),
    /// Set the repeat mode.
    RemoteSetRepeat(RepeatMode),
    /// Set the volume (`0..=100`).
    RemoteSetVolume(u8),
    /// Transfer playback to a device id.
    RemoteTransfer(String),
    /// Stop the worker loop.
    Shutdown,
}

/// One remote-control command, so the app knows what a success refreshed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteCommand {
    Play,
    Pause,
    Next,
    Previous,
    Seek,
    SetShuffle,
    SetRepeat,
    SetVolume,
    Transfer,
}

/// A request tagged with the session generation that issued it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WorkRequest {
    gen: u64,
    kind: WorkKind,
}

/// Everything the Library tab shows, fetched in one worker pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryPage {
    pub tracks: Vec<Track>,
    pub playlists: Vec<Playlist>,
    pub albums: Vec<Album>,
}

/// Artist profile plus its discography.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArtistDetail {
    pub artist: Artist,
    pub albums: Vec<Album>,
}

/// A completed request. Every variant carries the issuing generation.
#[derive(Clone, Debug)]
pub enum WorkResult {
    Home {
        gen: u64,
        result: Result<HomeFeed, WorkError>,
    },
    Library {
        gen: u64,
        result: Result<LibraryPage, WorkError>,
    },
    PlaylistTracks {
        gen: u64,
        playlist_id: String,
        result: Result<Vec<Track>, WorkError>,
    },
    Search {
        gen: u64,
        query: String,
        result: Result<SearchResults, WorkError>,
    },
    Album {
        gen: u64,
        album_id: String,
        result: Result<Album, WorkError>,
    },
    Artist {
        gen: u64,
        artist_id: String,
        result: Result<ArtistDetail, WorkError>,
    },
    LikeToggled {
        gen: u64,
        track_id: String,
        /// Liked state before the optimistic flip: the revert value.
        previous: bool,
        result: Result<bool, WorkError>,
    },
    PlaylistCreated {
        gen: u64,
        result: Result<Playlist, WorkError>,
    },
    TrackAdded {
        gen: u64,
        result: Result<(), WorkError>,
    },
    Artwork {
        gen: u64,
        url: String,
        result: Result<RgbaImage, WorkError>,
    },
    LoginCompleted {
        gen: u64,
        result: Result<UserProfile, WorkError>,
    },
    /// Connect devices of the account.
    Devices {
        gen: u64,
        result: Result<Vec<PlaybackDevice>, WorkError>,
    },
    /// Playback state of the active device (`Ok(None)` = nothing active).
    PlaybackState {
        gen: u64,
        result: Result<Option<RemotePlaybackState>, WorkError>,
    },
    /// Outcome of one remote-control command.
    RemoteCommand {
        gen: u64,
        command: RemoteCommand,
        result: Result<(), WorkError>,
    },
}

impl WorkResult {
    /// Session generation this result was produced under.
    pub fn gen(&self) -> u64 {
        match self {
            Self::Home { gen, .. }
            | Self::Library { gen, .. }
            | Self::PlaylistTracks { gen, .. }
            | Self::Search { gen, .. }
            | Self::Album { gen, .. }
            | Self::Artist { gen, .. }
            | Self::LikeToggled { gen, .. }
            | Self::PlaylistCreated { gen, .. }
            | Self::TrackAdded { gen, .. }
            | Self::Artwork { gen, .. }
            | Self::LoginCompleted { gen, .. }
            | Self::Devices { gen, .. }
            | Self::PlaybackState { gen, .. }
            | Self::RemoteCommand { gen, .. } => *gen,
        }
    }

    /// The session-expired error this result carries, if any.
    ///
    /// Extracted before screen/query filtering: a dead grant must be reported
    /// even when the result belongs to a screen the user already left.
    pub fn session_expired_error(&self) -> Option<WorkError> {
        let error = match self {
            Self::Home {
                result: Err(err), ..
            }
            | Self::Library {
                result: Err(err), ..
            }
            | Self::PlaylistTracks {
                result: Err(err), ..
            }
            | Self::Search {
                result: Err(err), ..
            }
            | Self::Album {
                result: Err(err), ..
            }
            | Self::Artist {
                result: Err(err), ..
            }
            | Self::LikeToggled {
                result: Err(err), ..
            }
            | Self::PlaylistCreated {
                result: Err(err), ..
            }
            | Self::TrackAdded {
                result: Err(err), ..
            }
            | Self::Artwork {
                result: Err(err), ..
            }
            | Self::Devices {
                result: Err(err), ..
            }
            | Self::PlaybackState {
                result: Err(err), ..
            }
            | Self::RemoteCommand {
                result: Err(err), ..
            } => err,
            // A failed login is resolved by `apply_login_result`, which also
            // clears the pending-attempt state.
            _ => return None,
        };
        error.session_expired.then(|| error.clone())
    }
}

/// Handle to the single `spotifast-worker` thread.
///
/// Dropping it stops and joins the thread: no detached work outlives the app
/// (R-AUTH-11). The shutdown flag and generation bump make queued requests
/// skip immediately instead of running their HTTP calls during teardown.
pub struct DataWorker {
    requests: Sender<WorkRequest>,
    results: Receiver<WorkResult>,
    handle: Option<JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
    session_gen: Arc<AtomicU64>,
}

impl DataWorker {
    /// Starts the worker thread owning a shared [`SpotifyClient`].
    pub fn spawn(client: Arc<SpotifyClient>, session_gen: Arc<AtomicU64>) -> Self {
        let (request_tx, request_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let worker_shutdown = Arc::clone(&shutdown);
        let worker_gen = Arc::clone(&session_gen);
        // A failed spawn (resource exhaustion) degrades to "no live data":
        // both channels lose their far end, requests are dropped silently and
        // the UI stays responsive instead of aborting the app.
        let handle = std::thread::Builder::new()
            .name("spotifast-worker".to_string())
            .spawn(move || worker_loop(client, worker_gen, worker_shutdown, request_rx, result_tx))
            .ok();
        Self {
            requests: request_tx,
            results: result_rx,
            handle,
            shutdown,
            session_gen,
        }
    }

    /// Queues a request for `gen`; the worker skips it if the session moved on.
    ///
    /// Returns false when the worker is gone (a failed spawn or teardown):
    /// the caller must not leave optimistic UI state waiting for a result.
    pub fn request(&self, gen: u64, kind: WorkKind) -> bool {
        self.requests.send(WorkRequest { gen, kind }).is_ok()
    }

    /// Non-blocking drain of one completed result.
    pub fn try_recv(&self) -> Option<WorkResult> {
        self.results.try_recv().ok()
    }

    /// False when the worker thread could not be spawned: requests are
    /// dropped, so the UI must say that live data is unavailable.
    pub fn is_available(&self) -> bool {
        self.handle.is_some()
    }
}

#[cfg(test)]
impl DataWorker {
    /// Worker whose thread is gone: both channel ends are closed.
    pub(crate) fn disconnected_for_tests() -> Self {
        let (requests, request_rx) = mpsc::channel();
        drop(request_rx);
        let (result_tx, results) = mpsc::channel();
        drop(result_tx);
        Self {
            requests,
            results,
            handle: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            session_gen: Arc::new(AtomicU64::new(1)),
        }
    }
}

impl Drop for DataWorker {
    fn drop(&mut self) {
        // Publish the shutdown before queueing it: pending requests ahead of
        // the Shutdown message are skipped instead of running their HTTP
        // calls, and the generation bump discards any in-flight result.
        self.shutdown.store(true, Ordering::Release);
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        let _ = self.requests.send(WorkRequest {
            gen: u64::MAX,
            kind: WorkKind::Shutdown,
        });
        if let Some(handle) = self.handle.take() {
            // A panicked worker must not panic the app during teardown.
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    client: Arc<SpotifyClient>,
    session_gen: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    requests: Receiver<WorkRequest>,
    results: Sender<WorkResult>,
) {
    while let Ok(request) = requests.recv() {
        if shutdown.load(Ordering::Acquire) || matches!(&request.kind, WorkKind::Shutdown) {
            break;
        }
        if request.gen != session_gen.load(Ordering::SeqCst) {
            continue;
        }
        let result = execute(&client, request.gen, request.kind);
        // A logout/login while the request ran invalidates its result: never
        // hand another session's data to the app.
        if result.gen() != session_gen.load(Ordering::SeqCst) {
            continue;
        }
        if results.send(result).is_err() {
            break;
        }
    }
}

fn execute(client: &SpotifyClient, gen: u64, kind: WorkKind) -> WorkResult {
    match kind {
        WorkKind::LoadHome => {
            let result = client
                .recover_profile_if_missing()
                .and_then(|_| client.fetch_home_feed_live())
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::Home { gen, result }
        }
        WorkKind::LoadLibrary => {
            let result = load_library(client);
            WorkResult::Library { gen, result }
        }
        WorkKind::LoadPlaylistTracks(playlist_id) => {
            let result = client
                .fetch_playlist_tracks_live(&playlist_id, 50, 0)
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::PlaylistTracks {
                gen,
                playlist_id,
                result,
            }
        }
        WorkKind::Search(query) => {
            let result = client
                .search_live(&query, 20)
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::Search { gen, query, result }
        }
        WorkKind::LoadAlbum(album_id) => {
            let result = client
                .fetch_album_live(&album_id)
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::Album {
                gen,
                album_id,
                result,
            }
        }
        WorkKind::LoadArtist(artist_id) => {
            let result = client
                .fetch_artist_detail_live(&artist_id)
                .map(|(artist, albums)| ArtistDetail { artist, albums })
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::Artist {
                gen,
                artist_id,
                result,
            }
        }
        WorkKind::ToggleLike {
            track_id,
            currently_liked,
        } => {
            let result = client
                .toggle_like_live(&track_id, currently_liked)
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::LikeToggled {
                gen,
                track_id,
                previous: currently_liked,
                result,
            }
        }
        WorkKind::CreatePlaylist(name) => {
            let result = client
                .create_playlist_live(&name, "Created with Spotifast", false)
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::PlaylistCreated { gen, result }
        }
        WorkKind::AddTrackToPlaylist {
            playlist_id,
            track_uri,
        } => {
            let result = client
                .add_track_to_playlist_live(&playlist_id, &track_uri)
                .map_err(|err| WorkError::from_spotify(&err));
            WorkResult::TrackAdded { gen, result }
        }
        WorkKind::FetchArtwork(url) => {
            let result = fetch_artwork(client, &url);
            WorkResult::Artwork { gen, url, result }
        }
        WorkKind::CompleteLogin(uri) => {
            let result = client
                .handle_oauth_redirect(&uri)
                .map_err(|err| WorkError::from_login(&err));
            WorkResult::LoginCompleted { gen, result }
        }
        WorkKind::LoadDevices => {
            let result = client
                .fetch_devices_live()
                .map_err(|err| WorkError::from_remote(&err));
            WorkResult::Devices { gen, result }
        }
        WorkKind::LoadPlaybackState => {
            let result = client
                .fetch_playback_state_live()
                .map_err(|err| WorkError::from_remote(&err));
            WorkResult::PlaybackState { gen, result }
        }
        WorkKind::RemotePlay { uris } => remote_result(
            gen,
            RemoteCommand::Play,
            client.remote_play_live(uris.as_deref()),
        ),
        WorkKind::RemotePause => {
            remote_result(gen, RemoteCommand::Pause, client.remote_pause_live())
        }
        WorkKind::RemoteNext => remote_result(gen, RemoteCommand::Next, client.remote_next_live()),
        WorkKind::RemotePrevious => {
            remote_result(gen, RemoteCommand::Previous, client.remote_previous_live())
        }
        WorkKind::RemoteSeek(position_ms) => remote_result(
            gen,
            RemoteCommand::Seek,
            client.remote_seek_live(position_ms),
        ),
        WorkKind::RemoteSetShuffle(enabled) => remote_result(
            gen,
            RemoteCommand::SetShuffle,
            client.remote_set_shuffle_live(enabled),
        ),
        WorkKind::RemoteSetRepeat(mode) => remote_result(
            gen,
            RemoteCommand::SetRepeat,
            client.remote_set_repeat_live(mode),
        ),
        WorkKind::RemoteSetVolume(percent) => remote_result(
            gen,
            RemoteCommand::SetVolume,
            client.remote_set_volume_live(percent),
        ),
        WorkKind::RemoteTransfer(device_id) => remote_result(
            gen,
            RemoteCommand::Transfer,
            client.remote_transfer_live(&device_id),
        ),
        WorkKind::Shutdown => {
            unreachable!("shutdown is handled by the worker loop")
        }
    }
}

/// Wraps one remote command outcome with its fixed, token-free error text.
fn remote_result(gen: u64, command: RemoteCommand, result: Result<(), SpotifyError>) -> WorkResult {
    WorkResult::RemoteCommand {
        gen,
        command,
        result: result.map_err(|err| WorkError::from_remote(&err)),
    }
}

fn load_library(client: &SpotifyClient) -> Result<LibraryPage, WorkError> {
    let tracks = client
        .fetch_saved_tracks_live(50, 0)
        .map_err(|err| WorkError::from_spotify(&err))?;
    let playlists = client
        .fetch_playlists_live(50, 0)
        .map_err(|err| WorkError::from_spotify(&err))?;
    let albums = client
        .fetch_saved_albums_live(20, 0)
        .map_err(|err| WorkError::from_spotify(&err))?;
    Ok(LibraryPage {
        tracks,
        playlists,
        albums,
    })
}

/// Fetches, decodes and downscales one artwork image for texture upload.
fn fetch_artwork(client: &SpotifyClient, url: &str) -> Result<RgbaImage, WorkError> {
    let bytes = client
        .fetch_artwork_live(url)
        .map_err(|err| WorkError::from_spotify(&err))?;
    decode_artwork(&bytes)
}

/// Decodes and downscales artwork bytes under a fail-closed pixel budget.
///
/// An image whose header cannot be sized is rejected, so the budget always
/// holds: a 4 MiB file can never expand into the codec's 8192 x 8192 worst
/// case (256 MiB) on a phone.
fn decode_artwork(bytes: &[u8]) -> Result<RgbaImage, WorkError> {
    let (width, height) = image_dimensions(bytes).ok_or_else(WorkError::artwork)?;
    if u64::from(width) * u64::from(height) > MAX_ARTWORK_PIXELS {
        return Err(WorkError::artwork());
    }
    let image = decode_auto(bytes).map_err(|_| WorkError::artwork())?;
    Ok(resize_bilinear(
        &image,
        ARTWORK_TEXTURE_SIZE,
        ARTWORK_TEXTURE_SIZE,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_of(err: SpotifyError) -> WorkError {
        WorkError::from_spotify(&err)
    }

    #[test]
    fn errors_map_to_fixed_safe_messages() {
        let cases = [
            (
                error_of(SpotifyError::InvalidGrant("refresh token reused".into())),
                "Session expired. Sign in again.",
                true,
            ),
            (
                error_of(SpotifyError::Auth("missing token".into())),
                "Sign in required",
                false,
            ),
            (
                error_of(SpotifyError::RateLimited {
                    retry_after_secs: Some(30),
                    quota_exceeded: true,
                }),
                "Rate limited. Wait 30s",
                false,
            ),
            (
                error_of(SpotifyError::RateLimited {
                    retry_after_secs: None,
                    quota_exceeded: false,
                }),
                "Rate limited. Please wait",
                false,
            ),
            (
                error_of(SpotifyError::Api {
                    status: 500,
                    message: "<script>attack</script>".into(),
                }),
                "Spotify API request failed",
                false,
            ),
            (
                // A 403 that names the missing scope asks for a new login...
                error_of(SpotifyError::Api {
                    status: 403,
                    message: "Insufficient client scope".into(),
                }),
                "Missing Spotify permission. Sign in again.",
                false,
            ),
            (
                // ...any other 403 stays a generic API failure.
                error_of(SpotifyError::Api {
                    status: 403,
                    message: "Player command failed".into(),
                }),
                "Spotify API request failed",
                false,
            ),
        ];
        for (error, message, session_expired) in cases {
            assert_eq!(error.message, message);
            assert_eq!(error.session_expired, session_expired);
        }
        // Server-provided text never reaches the UI.
        assert!(!error_of(SpotifyError::Api {
            status: 500,
            message: "secret-token-leak".into(),
        })
        .message
        .contains("secret"));
    }

    #[test]
    fn login_errors_map_to_actionable_fixed_messages() {
        let cases = [
            (
                SpotifyError::Auth("no pending PKCE challenge".into()),
                "Login session expired. Tap Log in again.",
            ),
            (
                SpotifyError::Auth("OAuth state mismatch".into()),
                "Login state mismatch. Tap Log in again.",
            ),
            (
                // The raw message embeds the received URI: it must never
                // reach the screen (R-UI-1).
                SpotifyError::Auth(
                    "OAuth redirect URI mismatch: expected 'spotifast://callback', \
                     got 'spotifast://callbackevil'"
                        .into(),
                ),
                "Redirect URI mismatch. Use spotifast://callback.",
            ),
            (
                SpotifyError::Auth("OAuth redirect is missing the authorization code".into()),
                "Spotify returned no login code. Try again.",
            ),
            (
                // `error_description` is attacker-chosen text.
                SpotifyError::Auth(
                    "OAuth provider error: access_denied: User denied access".into(),
                ),
                "Spotify login was cancelled. Tap Log in to retry.",
            ),
            (
                // A provider error value cannot impersonate an internal
                // troubleshooting prefix (R-UI-1).
                SpotifyError::Auth(
                    "OAuth provider error: token endpoint rejected the login (400)".into(),
                ),
                "Login failed. Tap Log in again.",
            ),
            (
                // A description cannot select another branch: only the
                // structured prefix does.
                SpotifyError::Auth("server_error: state mismatch".into()),
                "Login failed. Tap Log in again.",
            ),
            (
                // A dead code is a failed login, not an expired session.
                SpotifyError::InvalidGrant("code already used".into()),
                "Login failed. Tap Log in again.",
            ),
            (
                // A token-endpoint rejection is the only stage that warrants
                // Client ID / redirect advice.
                SpotifyError::Auth("token endpoint rejected the login (400)".into()),
                "Login failed. Check Client ID and redirect URI.",
            ),
            (
                // The same status from a later stage (the /me fetch) keeps
                // the generic API message: the exchange already succeeded.
                SpotifyError::Api {
                    status: 401,
                    message: "The access token expired".into(),
                },
                "Spotify API request failed",
            ),
        ];
        for (error, message) in cases {
            let mapped = WorkError::from_login(&error);
            assert_eq!(mapped.message, message);
            assert!(!mapped.message.contains("callbackevil"));
            assert!(!mapped.message.contains("User denied"));
            assert!(!mapped.session_expired);
        }
        // Non-auth failures keep the generic mapping (rate-limit data etc.).
        let limited = WorkError::from_login(&SpotifyError::RateLimited {
            retry_after_secs: Some(5),
            quota_exceeded: false,
        });
        assert_eq!(limited.message, "Rate limited. Wait 5s");
        assert_eq!(limited.retry_after_secs, Some(5));
    }

    #[test]
    fn remote_errors_map_to_fixed_messages() {
        let not_found = WorkError::from_remote(&SpotifyError::Api {
            status: 404,
            message: "NO_ACTIVE_DEVICE".into(),
        });
        assert_eq!(
            not_found.message,
            "No active Spotify device — open Spotify on a device to remote control"
        );
        assert_eq!(not_found.kind, WorkErrorKind::NoActiveDevice);
        assert!(!not_found.session_expired);

        let premium = WorkError::from_remote(&SpotifyError::Api {
            status: 403,
            message: "Player command failed: Premium required".into(),
        });
        assert_eq!(
            premium.message,
            "Spotify Premium required for remote control (or sign in again)"
        );
        // A scope 403 keeps the scope-specific message of the generic mapping.
        let scope = WorkError::from_remote(&SpotifyError::Api {
            status: 403,
            message: "Insufficient client scope".into(),
        });
        assert_eq!(scope.message, "Missing Spotify permission. Sign in again.");
        // The classification is what pauses remote polling.
        assert_eq!(scope.kind, WorkErrorKind::MissingScope);

        let limited = WorkError::from_remote(&SpotifyError::RateLimited {
            retry_after_secs: Some(30),
            quota_exceeded: false,
        });
        assert_eq!(limited.message, "Rate limited. Wait 30s");
        assert_eq!(limited.kind, WorkErrorKind::RateLimited);
        // The pause interval travels as typed data, not just as text.
        assert_eq!(limited.retry_after_secs, Some(30));
        let limited_without_header = WorkError::from_remote(&SpotifyError::RateLimited {
            retry_after_secs: None,
            quota_exceeded: false,
        });
        assert_eq!(limited_without_header.retry_after_secs, None);

        let expired = WorkError::from_remote(&SpotifyError::InvalidGrant("revoked".into()));
        assert_eq!(expired.message, "Session expired — please sign in again");
        assert!(expired.session_expired);

        // Errors without a remote-specific meaning keep the generic mapping.
        let auth = WorkError::from_remote(&SpotifyError::Auth("missing".into()));
        assert_eq!(auth.message, "Sign in required");
    }

    #[test]
    fn artwork_decoding_fails_closed_on_unsizable_or_oversized_images() {
        // No sizable header: rejected before any decode.
        assert_eq!(
            decode_artwork(b"not an image").unwrap_err().message,
            "Artwork unavailable"
        );
        // A valid PNG header whose pixel area exceeds the cap is rejected too.
        let mut oversized = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        oversized.extend_from_slice(&13u32.to_be_bytes());
        oversized.extend_from_slice(b"IHDR");
        oversized.extend_from_slice(&8192u32.to_be_bytes());
        oversized.extend_from_slice(&8192u32.to_be_bytes());
        oversized.extend_from_slice(&[8, 6, 0, 0, 0]);
        oversized.extend_from_slice(&[0; 4]); // CRC: the size check runs first
        assert_eq!(
            decode_artwork(&oversized).unwrap_err().message,
            "Artwork unavailable"
        );
    }

    #[test]
    fn result_generation_round_trips() {
        let result = WorkResult::Search {
            gen: 7,
            query: "night".into(),
            result: Err(WorkError::artwork()),
        };
        assert_eq!(result.gen(), 7);
    }

    /// Unique temp directory removed on drop.
    struct TestDir(std::path::PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "spotifast-worker-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_nanos())
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> std::path::PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn drop_skips_queued_requests_immediately() {
        use spotifast_spotify::auth::AuthTokens;
        use spotifast_store::model::AppSettings;
        use std::net::TcpListener;
        use std::time::Duration;

        // Loopback origin that answers slowly: the first request keeps the
        // worker busy while the next two are already queued.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        listener.set_nonblocking(true).expect("nonblocking");
        let address = listener.local_addr().expect("address");
        let served = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = mpsc::channel();
        let served_count = Arc::clone(&served);
        let stop_flag = Arc::clone(&stop);
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let mut head = Vec::new();
                        let mut buf = [0u8; 1024];
                        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
                            match stream.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => head.extend_from_slice(&buf[..n]),
                            }
                        }
                        served_count.fetch_add(1, Ordering::SeqCst);
                        let _ = started_tx.send(());
                        std::thread::sleep(Duration::from_millis(150));
                        let body = b"{}";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(body);
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        let dir = TestDir::new("shutdown");
        let client = SpotifyClient::new(dir.path(), AppSettings::default()).with_endpoints(
            format!("http://{address}/api/token"),
            format!("http://{address}/v1"),
        );
        client.restore_tokens(AuthTokens {
            access_token: "AT".into(),
            refresh_token: None,
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        });
        let session_gen = Arc::new(AtomicU64::new(1));
        let worker = DataWorker::spawn(Arc::new(client), Arc::clone(&session_gen));

        worker.request(1, WorkKind::Search("one".into()));
        worker.request(1, WorkKind::Search("two".into()));
        worker.request(1, WorkKind::Search("three".into()));
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first request started");

        drop(worker);
        stop.store(true, Ordering::Relaxed);
        server.join().expect("server thread");
        assert_eq!(
            served.load(Ordering::SeqCst),
            1,
            "queued requests are skipped once the worker is dropped"
        );
    }
}
