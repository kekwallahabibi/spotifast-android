//! The Spotifast application: screen state, input handling, kinetic scrolling,
//! audio playback integration and draw-list layout for a sleek, Spotify
//! inspired dark UI.
//!
//! The app owns a virtualized 10,000-track library: only rows intersecting the
//! viewport are laid out, so frame cost stays `O(visible)` regardless of the
//! dataset size. Frames are produced as a platform-agnostic [`DrawList`] that
//! either the Android GLES renderer or the Linux [`SoftwareRenderer`] consumes.
//!
//! [`SoftwareRenderer`]: crate::sw_render::SoftwareRenderer

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use spotifast_audio::engine::{AudioEngine, PlaybackSnapshot};
use spotifast_codec::image::RgbaImage;
use spotifast_spotify::client::SpotifyClient;
use spotifast_spotify::SpotifyError;
use spotifast_store::demo_data::{
    build_demo_home, build_demo_playlists, build_stress_liked_tracks, generate_procedural_album_art,
};
use spotifast_store::model::{
    Album, AppSettings, HomeFeed, PlaybackDevice, Playlist, RemotePlaybackState, RepeatMode,
    SearchResults, Track, UserProfile,
};
use spotifast_store::secure_file::SettingsStore;

use crate::draw_list::{ClipRect, DrawCmd, DrawKind, DrawList};
use crate::font;
use crate::worker::{
    ArtistDetail, DataWorker, RemoteCommand, WorkError, WorkErrorKind, WorkKind, WorkResult,
};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Spotify-style near-black app background (`#121212`).
pub const COLOR_BG: u32 = 0xFF12_1212;
/// Slightly raised surface (`#181818`).
pub const COLOR_SURFACE: u32 = 0xFF18_1818;
/// Card / elevated surface (`#242424`).
pub const COLOR_CARD: u32 = 0xFF24_2424;
/// Spotify emerald accent (`#1DB954`).
pub const COLOR_ACCENT: u32 = 0xFF1D_B954;
/// Primary text (`#FFFFFF`).
pub const COLOR_TEXT: u32 = 0xFFFF_FFFF;
/// Secondary text (`#B3B3B3`).
pub const COLOR_TEXT_DIM: u32 = 0xFFB3_B3B3;
/// Tertiary text / inactive icons (`#727272`).
pub const COLOR_TEXT_FAINT: u32 = 0xFF72_7272;
/// Hairline divider.
pub const COLOR_DIVIDER: u32 = 0x1AFF_FFFF;
/// Playback bar background.
pub const COLOR_TRACK_BG: u32 = 0x33FF_FFFF;
/// Demo-mode badge: amber marks content that is not the real account.
pub const COLOR_DEMO_BADGE: u32 = 0xFFE9_A23B;
/// Error feedback (auth failures, unreadable session).
pub const COLOR_ERROR: u32 = 0xFFE0_507A;

// ---------------------------------------------------------------------------
// Public event types
// ---------------------------------------------------------------------------

/// A top-level screen. `PlaylistDetail` carries an index into the active
/// playlist list (demo or live, never mixed); album and artist screens carry
/// the Spotify id they show.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Screen {
    Home,
    Search,
    Library,
    PlaylistDetail(usize),
    NowPlaying,
    Settings,
    AlbumDetail(String),
    ArtistDetail(String),
    /// Picker for "add to playlist": the chosen row receives `track_uri`.
    AddToPlaylist(String),
}

impl Screen {
    fn is_tab(&self) -> bool {
        matches!(
            self,
            Screen::Home | Screen::Search | Screen::Library | Screen::Settings
        )
    }

    fn scroll_slot(&self) -> usize {
        match self {
            Screen::Home => 0,
            Screen::Search => 1,
            Screen::Library => 2,
            Screen::PlaylistDetail(_) => 3,
            Screen::NowPlaying => 4,
            Screen::Settings => 5,
            Screen::AlbumDetail(_) => 6,
            Screen::ArtistDetail(_) => 7,
            Screen::AddToPlaylist(_) => 8,
        }
    }
}

/// One scroll slot per [`Screen`] variant.
const SCROLL_SLOTS: usize = 9;

/// Selected filter of the live Library tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LibraryFilter {
    #[default]
    Liked,
    Playlists,
    Albums,
}

/// Live list a row action refers to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveSource {
    HomeRecent,
    LibraryLiked,
    PlaylistTracks,
    AlbumTracks,
    SearchTracks,
}

/// Where an opened playlist was listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaylistOrigin {
    Home,
    Search,
    Library,
}

/// Input events delivered by the platform layer.
///
/// Pointer coordinates are in physical surface pixels; the app converts them
/// to logical units using the DPI scale passed to
/// [`SpotifastApp::resize`].
#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    PointerDown {
        x: f32,
        y: f32,
        time_ms: u64,
    },
    PointerMove {
        x: f32,
        y: f32,
        time_ms: u64,
    },
    PointerUp {
        x: f32,
        y: f32,
        time_ms: u64,
    },
    Scroll {
        delta_y: f32,
    },
    TextInput(char),
    Backspace,
    BackKey,
    /// OAuth redirect URI delivered by an Android intent.
    DeepLink(String),
    /// The platform could not open the browser for an OAuth login.
    BrowserOpenFailed,
}

/// Login state of the Spotify account backing the UI.
///
/// Explicit states instead of booleans: a pending browser flow and a failed
/// one are visibly different, and only [`AccountStatus::LoggedIn`] carries a
/// profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountStatus {
    LoggedOut,
    AuthInProgress,
    LoggedIn(UserProfile),
    AuthError(String),
}

/// Requests the platform layer must fulfill after an input event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlatformAction {
    OpenBrowser(String),
    ShowSoftKeyboard,
    HideSoftKeyboard,
    RequestExit,
}

// ---------------------------------------------------------------------------
// Geometry helpers
// ---------------------------------------------------------------------------

/// Axis-aligned rectangle in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
struct Rect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl Rect {
    fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x,
            y,
            w: w.max(0.0),
            h: h.max(0.0),
        }
    }

    fn right(&self) -> f32 {
        self.x + self.w
    }

    fn bottom(&self) -> f32 {
        self.y + self.h
    }

    fn center(&self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    fn intersects(&self, other: &Rect) -> bool {
        self.x < other.right()
            && self.right() > other.x
            && self.y < other.bottom()
            && self.bottom() > other.y
    }
}

// ---------------------------------------------------------------------------
// Private interaction state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct ScrollState {
    offset: f32,
    velocity: f32,
}

#[derive(Clone, Copy, Default)]
struct PointerState {
    down: bool,
    last_x: f32,
    last_y: f32,
    last_time_ms: u64,
    travel: f32,
}

#[derive(Clone, Debug, PartialEq)]
enum TapAction {
    Tab(Screen),
    PlayLiked(usize),
    PlayHome(usize),
    PlayPlaylist(usize, usize),
    OpenPlaylist(usize),
    PlayPause,
    NextTrack,
    PrevTrack,
    SeekBar,
    ToggleLikeRow(usize),
    ToggleLikeCurrent,
    ToggleDemoMode,
    TogglePerfHud,
    ToggleShuffle,
    ToggleRepeat,
    AccountAction,
    FocusClientId,
    Back,
    FocusSearch,
    ClearSearch,
    /// Opens the album detail screen for the given album id.
    OpenAlbum(String),
    /// Opens the artist detail screen for the given artist id.
    OpenArtist(String),
    /// Opens a live playlist listed on Home, Search or Library.
    OpenLivePlaylist {
        origin: PlaylistOrigin,
        index: usize,
    },
    /// Plays (or, in live mode, refuses to play) one live row.
    LivePlay(LiveSource, usize),
    /// Optimistically toggles the like flag of one live row.
    LiveLike(LiveSource, usize),
    /// Creates a playlist on the signed-in account.
    NewPlaylist,
    /// Appends a track URI to a playlist (picker row).
    AddTrackToPlaylist {
        playlist_id: String,
        track_uri: String,
    },
    /// Opens the playlist picker for a track URI.
    ChoosePlaylistFor(String),
    /// Switches the live Library filter.
    LibraryFilter(LibraryFilter),
    /// Lowers the remote device volume by one step.
    VolumeDown,
    /// Raises the remote device volume by one step.
    VolumeUp,
    /// Reloads the Connect device list.
    RefreshDevices,
    /// Transfers playback to the device with this id.
    TransferDevice(String),
}

/// Tap actions of one song row.
#[derive(Clone, Debug)]
struct RowActions {
    play: TapAction,
    like: Option<TapAction>,
    /// Secondary button (add to playlist) drawn left of the heart.
    add: Option<TapAction>,
    /// Opens the artist page when the artist name is tapped.
    artist: Option<TapAction>,
}

impl RowActions {
    fn play(play: TapAction) -> Self {
        Self {
            play,
            like: None,
            add: None,
            artist: None,
        }
    }

    fn with_like(mut self, like: TapAction) -> Self {
        self.like = Some(like);
        self
    }

    fn with_add(mut self, add: TapAction) -> Self {
        self.add = Some(add);
        self
    }

    fn with_artist(mut self, artist: TapAction) -> Self {
        self.artist = Some(artist);
        self
    }
}

#[derive(Clone, Debug)]
struct TapTarget {
    rect: Rect,
    action: TapAction,
}

/// Live performance telemetry exposed to the UI overlay and benchmarks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PerfSummary {
    pub cold_start_ms: f64,
    pub last_frame_us: f64,
    pub avg_frame_us: f64,
    pub draw_cmd_count: usize,
    pub visible_rows: usize,
    pub cache_hit_pct: f64,
    pub fps: f64,
}

// ---------------------------------------------------------------------------
// Texture registry
// ---------------------------------------------------------------------------

/// Edge length of procedural demo artwork.
const ART_SIZE: u32 = 96;
/// Maximum number of live (URL-keyed) artwork textures kept decoded.
const MAX_ART_TEXTURES: usize = 96;

/// Album-art texture pool with two strictly separated sources.
///
/// * Demo mode: procedural art keyed by a 32-bit seed.
/// * Live account: decoded artwork keyed by URL, LRU-bounded to
///   [`MAX_ART_TEXTURES`] entries so memory never grows with the session.
///
/// Texture ids are reused after eviction: both renderers replace a texture by
/// id, so the GPU/software registry stays bounded too.
struct TextureRegistry {
    /// Procedural demo art keyed by `seed % MAX_ART_TEXTURES`.
    demo_by_seed: HashMap<u32, u32>,
    /// Live artwork keyed by its (immutable) CDN URL.
    live_by_url: HashMap<String, u32>,
    /// LRU order of `live_by_url` keys, oldest first.
    live_order: VecDeque<String>,
    /// URLs whose download/decode is already queued.
    in_flight: HashSet<String>,
    /// URLs that failed: no retry storm for the rest of the session.
    failed: HashSet<String>,
    /// Texture ids free for reuse.
    free_ids: Vec<u32>,
    pending: Vec<(u32, RgbaImage)>,
    next_id: u32,
}

impl TextureRegistry {
    fn new() -> Self {
        Self {
            demo_by_seed: HashMap::new(),
            live_by_url: HashMap::new(),
            live_order: VecDeque::new(),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            free_ids: Vec::new(),
            pending: vec![(font::ATLAS_TEXTURE_ID, font::atlas_image().clone())],
            next_id: 2,
        }
    }

    fn allocate_id(&mut self) -> u32 {
        if let Some(id) = self.free_ids.pop() {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Returns the texture id for a demo seed, generating the art on first
    /// use. Only called in Demo mode (Rule 1).
    fn demo_texture(&mut self, seed: u32) -> u32 {
        let key = seed % MAX_ART_TEXTURES as u32;
        if let Some(&id) = self.demo_by_seed.get(&key) {
            return id;
        }
        let id = self.allocate_id();
        let art = generate_procedural_album_art(seed, ART_SIZE);
        self.pending.push((id, art));
        self.demo_by_seed.insert(key, id);
        id
    }

    /// Texture id of already decoded live artwork, touching its LRU slot.
    fn live_texture(&mut self, url: &str) -> Option<u32> {
        let id = *self.live_by_url.get(url)?;
        if let Some(position) = self.live_order.iter().position(|key| key == url) {
            if let Some(key) = self.live_order.remove(position) {
                self.live_order.push_back(key);
            }
        }
        Some(id)
    }

    /// Claims one artwork request for `url`; false when it is already queued,
    /// decoded or known to fail.
    fn wants_artwork(&mut self, url: &str) -> bool {
        if self.live_by_url.contains_key(url)
            || self.in_flight.contains(url)
            || self.failed.contains(url)
        {
            return false;
        }
        self.in_flight.insert(url.to_string());
        true
    }

    /// Stores decoded artwork, evicting the least recently used URL when the
    /// pool is full.
    fn insert_artwork(&mut self, url: &str, image: RgbaImage) {
        self.in_flight.remove(url);
        self.failed.remove(url);
        let id = self.allocate_id();
        if let Some(replaced) = self.live_by_url.insert(url.to_string(), id) {
            // Defensive: a duplicate result must not leak its slot.
            self.free_ids.push(replaced);
        }
        self.live_order.retain(|key| key != url);
        self.live_order.push_back(url.to_string());
        while self.live_order.len() > MAX_ART_TEXTURES {
            if let Some(oldest) = self.live_order.pop_front() {
                if let Some(evicted) = self.live_by_url.remove(&oldest) {
                    self.free_ids.push(evicted);
                }
            }
        }
        self.pending.push((id, image));
    }

    /// Marks a failed artwork request so it is not retried every frame.
    fn artwork_failed(&mut self, url: &str) {
        self.in_flight.remove(url);
        self.failed.insert(url.to_string());
    }

    /// Drops every artwork texture (mode switch, logout, account switch).
    fn clear_artwork(&mut self) {
        let ids = self
            .demo_by_seed
            .drain()
            .map(|(_, id)| id)
            .chain(self.live_by_url.drain().map(|(_, id)| id))
            .collect::<Vec<_>>();
        self.free_ids.extend(ids);
        self.live_order.clear();
        self.in_flight.clear();
        self.failed.clear();
    }

    /// Re-seeds GPU state after the renderer lost its GL objects (window
    /// recreate, context loss): queues the glyph atlas again and forgets every
    /// cached artwork id so demo art regenerates and live art re-fetches.
    /// Pending artwork uploads are dropped too: their ids are being forgotten,
    /// so uploading them would orphan textures nothing can evict later.
    fn reseed_all(&mut self) {
        self.demo_by_seed.clear();
        self.live_by_url.clear();
        self.live_order.clear();
        self.in_flight.clear();
        self.failed.clear();
        self.free_ids.clear();
        self.next_id = 2;
        self.pending.clear();
        self.pending
            .push((font::ATLAS_TEXTURE_ID, font::atlas_image().clone()));
    }

    fn take_pending(&mut self) -> Vec<(u32, RgbaImage)> {
        std::mem::take(&mut self.pending)
    }

    /// Forgets queued artwork requests: results of a retired session are
    /// discarded, so their URLs must be requestable again by the new one.
    fn clear_in_flight(&mut self) {
        self.in_flight.clear();
    }
}

/// Stable FNV-1a hash for turning ids/names into texture seeds.
fn seed_for(text: &str) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// ASCII case-insensitive substring search without allocating.
fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    let hay = haystack.as_bytes();
    let needle = needle_lower.as_bytes();
    if needle.len() > hay.len() {
        return false;
    }
    for start in 0..=hay.len() - needle.len() {
        if hay[start..start + needle.len()]
            .iter()
            .zip(needle)
            .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            return true;
        }
    }
    false
}

fn lerp_color(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let channel = |shift: u32| -> u32 {
        let ca = ((a >> shift) & 0xFF) as f32;
        let cb = ((b >> shift) & 0xFF) as f32;
        ((ca + (cb - ca) * t).round() as u32).min(255) << shift
    };
    channel(24) | channel(16) | channel(8) | channel(0)
}

fn with_alpha(color: u32, alpha: u8) -> u32 {
    (color & 0x00FF_FFFF) | (u32::from(alpha) << 24)
}

fn format_time(ms: u32) -> String {
    let total = ms as u64 / 1000;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Greedy two-line wrap of a status message for the notice strip.
///
/// The first line fills up to `max_w`; the remainder becomes the second line
/// (which `text_max` clips if it still does not fit).
fn wrap_notice(text: &str, max_w: f32) -> (String, String) {
    let mut first = String::new();
    let mut rest = String::new();
    for word in text.split_whitespace() {
        if !rest.is_empty() {
            rest.push(' ');
            rest.push_str(word);
            continue;
        }
        let candidate = if first.is_empty() {
            word.to_string()
        } else {
            format!("{first} {word}")
        };
        if !first.is_empty() && font::measure_text(&candidate, 1.0) > max_w {
            rest.push_str(word);
        } else {
            first = candidate;
        }
    }
    (first, rest)
}

/// Short, token-free user-facing text for an auth failure.
///
/// Redirect URIs carry `code`/`state` and token responses carry credentials,
/// so the raw error is never rendered: each case maps to a fixed message.
fn auth_error_text(err: &SpotifyError) -> String {
    match err {
        SpotifyError::InvalidGrant(_) => "Session expired. Log in again.".to_string(),
        // The Auth message can contain callback-controlled text
        // (`error_description`): render a fixed message instead.
        SpotifyError::Auth(_) => "Login failed. Check the Client ID and redirect URI.".to_string(),
        SpotifyError::Net(_) => "Login failed: network error".to_string(),
        SpotifyError::RateLimited { .. } => "Login failed: Spotify rate limit".to_string(),
        SpotifyError::Api { status, .. } => format!("Login failed: Spotify API error {status}"),
        SpotifyError::Codec(_) | SpotifyError::Crypto(_) | SpotifyError::Protocol(_) => {
            "Login failed: invalid response from Spotify".to_string()
        }
    }
}

fn empty_snapshot() -> PlaybackSnapshot {
    PlaybackSnapshot {
        playing: false,
        position_ms: 0,
        duration_ms: 0,
        volume: 0.85,
        rms_left: 0.0,
        rms_right: 0.0,
        buffered_pct: 0.0,
        xruns: 0,
        track_id: String::new(),
    }
}

// ---------------------------------------------------------------------------
// Layout constants (logical pixels at dpi-independent scale)
// ---------------------------------------------------------------------------

const HEADER_H: f32 = 52.0;
const TAB_H: f32 = 56.0;
const MINI_H: f32 = 58.0;
const ROW_H: f32 = 56.0;
const PAD: f32 = 16.0;
const TAB_BAR_BG: u32 = 0xFF0A_0A0A;
const MINI_BG: u32 = 0xFF1F_1F1F;
const LIB_BANNER_H: f32 = 104.0;
const SETTINGS_ROW_H: f32 = 62.0;
const SEARCH_FIELD_H: f32 = 48.0;
const HOME_CONTENT_H: f32 = 1_180.0;
const SEARCH_BROWSE_H: f32 = 560.0;
/// Caps of the live Home sections (height and drawing share them).
const HOME_RECENT_MAX: usize = 6;
const HOME_PLAYLIST_MAX: usize = 8;
const HOME_ALBUM_MAX: usize = 8;
/// Filter pills, create button and paddings of the live Library.
const LIB_LIVE_HEADER_H: f32 = 100.0;
// Six settings rows (two toggles, client id, account, feedback, disk cache)
// plus the telemetry block and footer.
const SETTINGS_CONTENT_H: f32 = 6.0 * SETTINGS_ROW_H + 150.0;

/// System-bar / cutout insets in logical pixels (dp), supplied by the
/// platform host. Zero means the full surface is usable (host/devices
/// without edge-to-edge).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Insets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

// ---------------------------------------------------------------------------
// Playback model
// ---------------------------------------------------------------------------

/// Where playback lives: the local demo synth or Spotify Connect remote
/// control of another device.
///
/// One explicit enum instead of booleans: a frame is exactly one of the two,
/// and remote state (device, track, progress) exists only in the remote mode.
enum PlaybackMode {
    /// Local procedural synth: the only audio the app itself plays.
    DemoSynth,
    /// Spotify Connect: commands go to another device, nothing plays here.
    Remote(Box<RemoteControlState>),
}

/// Everything the remote-control screens know about the active device.
#[derive(Debug)]
struct RemoteControlState {
    /// Devices of `GET /me/player/devices`.
    devices: Vec<PlaybackDevice>,
    /// Last `GET /me/player` answer (`None` = no active device).
    playback: Option<RemotePlaybackState>,
    /// Position the local interpolation starts from, and when it started.
    progress_base_ms: u32,
    progress_at: Option<Instant>,
    shuffle: bool,
    repeat: RepeatMode,
    /// Volume shown by the remote controls (`0..=100`).
    volume_percent: u8,
    /// Last playback-state poll dispatch, for the 4 s cadence.
    last_poll: Option<Instant>,
    /// A playback-state request is queued or running: never stack them.
    state_in_flight: bool,
    /// A device-list request is queued or running.
    devices_in_flight: bool,
    /// Cooldown armed by a `429`: poll start and full wait, kept apart so an
    /// oversized `Retry-After` can never overflow `Instant`.
    rate_limit: Option<(Instant, Duration)>,
    /// A permission error stopped polling: retrying cannot succeed until a
    /// new grant arrives.
    poll_blocked: bool,
    /// True once the device list arrived (distinguishes loading from empty).
    devices_loaded: bool,
    /// The last device-list load failed: the list is empty for a reason.
    devices_error: bool,
    /// A command landed while a state load was in flight: reload afterwards,
    /// because that answer may predate the command.
    reload_pending: bool,
    /// The notice this screen put in `live_status`, so a recovered poll can
    /// clear it without touching unrelated feedback.
    owned_notice: Option<String>,
    /// Rollback records of optimistic controls, one per pending command.
    revert: Vec<(RemoteCommand, RemoteControls)>,
}

/// Displayed control values captured before an optimistic change.
#[derive(Clone, Copy, Debug)]
struct RemoteControls {
    shuffle: bool,
    repeat: RepeatMode,
    volume_percent: u8,
    progress_base_ms: u32,
    progress_at: Option<Instant>,
}

impl RemoteControlState {
    /// Whether a `429` cooldown is still running, without overflow.
    fn rate_limited(&self, now: Instant) -> bool {
        self.rate_limit
            .is_some_and(|(start, wait)| now.saturating_duration_since(start) < wait)
    }
}

impl Default for RemoteControlState {
    fn default() -> Self {
        Self {
            devices: Vec::new(),
            playback: None,
            progress_base_ms: 0,
            progress_at: None,
            shuffle: false,
            repeat: RepeatMode::Off,
            volume_percent: 50,
            last_poll: None,
            state_in_flight: false,
            devices_in_flight: false,
            rate_limit: None,
            poll_blocked: false,
            devices_loaded: false,
            devices_error: false,
            reload_pending: false,
            owned_notice: None,
            revert: Vec::new(),
        }
    }
}

/// Interval of the playback-state poll while Now Playing is visible.
const REMOTE_POLL_INTERVAL: Duration = Duration::from_secs(4);
/// Step of the remote volume buttons.
const REMOTE_VOLUME_STEP: u8 = 10;

// ---------------------------------------------------------------------------
// The application
// ---------------------------------------------------------------------------

/// The whole UI: state, input handling, audio and frame building.
pub struct SpotifastApp {
    width: u32,
    height: u32,
    dpi: f32,
    insets: Insets,
    screen: Screen,
    history: Vec<Screen>,
    home: HomeFeed,
    playlists: Vec<Playlist>,
    liked_tracks: Vec<Track>,
    now_playing: Option<Track>,
    search_query: String,
    search_filtered: Vec<usize>,
    search_focused: bool,
    scroll: [ScrollState; SCROLL_SLOTS],
    pointer: PointerState,
    repeat_mode: RepeatMode,
    shuffle: bool,
    client_id_focused: bool,
    account_status: AccountStatus,
    settings_error: Option<String>,
    /// Warning about the account session itself (profile or disk check),
    /// kept apart from settings-save errors so a successful check clears it.
    session_warning: Option<String>,
    /// True when `session_warning` is about a missing profile rather than a
    /// failed disk check.
    profile_warning: bool,
    /// Set after a demo/account mode change: the content lists are reloaded
    /// when a screen that shows them is next opened.
    content_stale: bool,
    /// State of the PKCE attempt whose browser launch is outstanding, so a
    /// launch failure cancels exactly that attempt.
    pending_login_state: Option<String>,
    /// A `CompleteLogin` request is queued or running on the worker: resume
    /// must not downgrade its `AuthInProgress` state to a failure.
    login_in_flight: bool,
    audio: Arc<AudioEngine>,
    /// Single owner of the playback source: local synth or remote control.
    playback_mode: PlaybackMode,
    spotify: Arc<SpotifyClient>,
    /// Session generation: requests and results of an older generation are
    /// discarded after logout, login, demo toggle or account switch.
    session_gen: Arc<AtomicU64>,
    worker: DataWorker,
    // -- live account data, structurally separate from the demo lists ------
    live_home: HomeFeed,
    live_playlists: Vec<Playlist>,
    live_liked_tracks: Vec<Track>,
    live_albums: Vec<Album>,
    /// Last applied live search results.
    live_search: Option<SearchResults>,
    live_playlist_tracks: Vec<Track>,
    /// Playlist id whose tracks `live_playlist_tracks` holds.
    live_playlist_open: Option<String>,
    live_album_detail: Option<Album>,
    live_artist_detail: Option<ArtistDetail>,
    /// The Library worker result arrived at least once (the picker uses it to
    /// tell "loading" from "no playlists").
    library_loaded: bool,
    /// Fixed one-line feedback for live actions (never server text).
    live_status: Option<String>,
    library_filter: LibraryFilter,
    /// Track ids with an in-flight like toggle: a second tap is ignored until
    /// the answer arrives, so the optimistic flip can always be reverted.
    pending_likes: HashSet<String>,
    /// Debounce deadline of the live search.
    search_due: Option<Instant>,
    /// Query of the newest dispatched live search.
    search_requested: String,
    snapshot: PlaybackSnapshot,
    textures: TextureRegistry,
    draw_list: DrawList,
    tap_targets: Vec<TapTarget>,
    clip: u32,
    visible_rows: usize,
    dirty: bool,
    time_s: f32,
    cold_start_ms: f64,
    last_frame_us: f64,
    avg_frame_us: f64,
    frame_count: u64,
    draw_cmd_count: usize,
    cache_hit_pct: f64,
}

impl SpotifastApp {
    /// Creates the app from the persistent data directory: loads the saved
    /// settings, restores a persisted login, then loads content and warms the
    /// initial texture pool. Target cold start: well under 50 ms.
    pub fn new(data_dir: PathBuf) -> Self {
        Self::build(data_dir, None)
    }

    /// Test seam: same app against explicit OAuth/Web API endpoints so the
    /// whole worker pipeline runs on a loopback server.
    #[cfg(test)]
    pub(crate) fn new_with_endpoints(
        data_dir: PathBuf,
        token_url: String,
        api_base: String,
    ) -> Self {
        Self::build(data_dir, Some((token_url, api_base)))
    }

    fn build(data_dir: PathBuf, endpoints: Option<(String, String)>) -> Self {
        let started = Instant::now();
        // A real I/O failure is surfaced in Settings; corruption falls back to
        // defaults inside `SettingsStore::load`.
        let (settings, settings_error) = match SettingsStore::load(&data_dir) {
            Ok(settings) => (settings, None),
            Err(err) => (
                AppSettings::default(),
                Some(format!("Could not load settings: {err}")),
            ),
        };
        let mut client = SpotifyClient::new(data_dir, settings);
        if let Some((token_url, api_base)) = endpoints {
            client = client.with_endpoints(token_url, api_base);
        }
        let spotify = Arc::new(client);
        // Corruption must never panic the app: it becomes a visible status.
        let account_status = match spotify.restore_persisted_session() {
            Ok(true) => AccountStatus::LoggedIn(spotify.profile().unwrap_or_default()),
            Ok(false) => AccountStatus::LoggedOut,
            Err(err) => {
                AccountStatus::AuthError(format!("Saved session could not be loaded: {err}"))
            }
        };
        let mut textures = TextureRegistry::new();
        let (home, playlists) = if spotify.demo_mode() {
            // Warm the cover-art pool so the very first frame is already rich.
            let playlists = build_demo_playlists();
            for playlist in &playlists {
                textures.demo_texture(seed_for(&playlist.id));
            }
            textures.demo_texture(seed_for("hero-discover"));
            for album_index in 0..8u32 {
                textures.demo_texture(seed_for(&format!("album-{album_index}")));
            }
            (build_demo_home(), playlists)
        } else {
            (HomeFeed::default(), Vec::new())
        };
        let liked_tracks = if spotify.demo_mode() {
            build_stress_liked_tracks(10_000)
        } else {
            // The synthetic library is demo-only; live lists come from the
            // worker (built on demand when demo mode is switched back on).
            Vec::new()
        };
        let audio = Arc::new(AudioEngine::new());
        let width = 1080u32;
        let height = 1920u32;
        let mut draw_list = DrawList::new(width, height);
        draw_list.clear_color = COLOR_BG;
        let session_gen = Arc::new(AtomicU64::new(1));
        let worker = DataWorker::spawn(Arc::clone(&spotify), Arc::clone(&session_gen));
        // The playback source follows the saved mode from the first frame:
        // demo synth, or remote control of the account's device.
        let playback_mode = if spotify.demo_mode() {
            PlaybackMode::DemoSynth
        } else {
            PlaybackMode::Remote(Box::default())
        };
        let mut app = Self {
            width,
            height,
            dpi: 1.0,
            insets: Insets::default(),
            screen: Screen::Home,
            history: Vec::new(),
            home,
            playlists,
            liked_tracks,
            now_playing: None,
            search_query: String::new(),
            search_filtered: Vec::new(),
            search_focused: false,
            scroll: [ScrollState::default(); SCROLL_SLOTS],
            pointer: PointerState::default(),
            repeat_mode: RepeatMode::Off,
            shuffle: false,
            client_id_focused: false,
            account_status,
            settings_error,
            session_warning: None,
            profile_warning: false,
            content_stale: false,
            pending_login_state: None,
            login_in_flight: false,
            audio,
            playback_mode,
            spotify,
            session_gen,
            worker,
            live_home: HomeFeed::default(),
            live_playlists: Vec::new(),
            live_liked_tracks: Vec::new(),
            live_albums: Vec::new(),
            live_search: None,
            live_playlist_tracks: Vec::new(),
            live_playlist_open: None,
            live_album_detail: None,
            live_artist_detail: None,
            library_loaded: false,
            live_status: None,
            library_filter: LibraryFilter::default(),
            pending_likes: HashSet::new(),
            search_due: None,
            search_requested: String::new(),
            snapshot: empty_snapshot(),
            textures,
            draw_list,
            tap_targets: Vec::new(),
            clip: 0,
            visible_rows: 0,
            dirty: true,
            time_s: 0.0,
            cold_start_ms: 0.0,
            last_frame_us: 0.0,
            avg_frame_us: 0.0,
            frame_count: 0,
            draw_cmd_count: 0,
            cache_hit_pct: 0.0,
        };
        app.cold_start_ms = started.elapsed().as_secs_f64() * 1_000.0;
        app.request_screen_data();
        app
    }

    // -- public API --------------------------------------------------------

    /// Returns a shared handle to the app's audio engine so platform sinks
    /// (e.g. Android AAudio) can pull directly from the real-time callback.
    pub fn audio_engine(&self) -> Arc<AudioEngine> {
        Arc::clone(&self.audio)
    }

    /// Updates the surface size (physical pixels) and DPI scale.
    pub fn resize(&mut self, width: u32, height: u32, dpi_scale: f32) {
        self.width = width.max(1);
        self.height = height.max(1);
        self.dpi = dpi_scale.clamp(0.5, 4.0);
        self.draw_list.reset(self.width, self.height);
        self.draw_list.clear_color = COLOR_BG;
        self.clip = 0;
        for screen in 0..SCROLL_SLOTS {
            let max = self.max_scroll_for_slot(screen);
            self.scroll[screen].offset = self.scroll[screen].offset.clamp(0.0, max);
        }
        self.dirty = true;
    }

    /// Stores platform insets (dp). Non-finite or negative sides become 0;
    /// an axis whose sides would consume the whole viewport is zeroed by
    /// [`Self::effective_insets`], so layout never inverts.
    pub fn set_insets(&mut self, insets: Insets) {
        let side = |value: f32| {
            if value.is_finite() && value > 0.0 {
                value
            } else {
                0.0
            }
        };
        self.insets = Insets {
            left: side(insets.left),
            top: side(insets.top),
            right: side(insets.right),
            bottom: side(insets.bottom),
        };
        for screen in 0..SCROLL_SLOTS {
            let max = self.max_scroll_for_slot(screen);
            self.scroll[screen].offset = self.scroll[screen].offset.clamp(0.0, max);
        }
        self.dirty = true;
    }

    /// Stored insets clamped to the viewport: each axis is zeroed when its
    /// sides would leave no room (`left+right < vw`, `top+bottom < vh`).
    fn effective_insets(&self) -> Insets {
        let mut insets = self.insets;
        if insets.left + insets.right >= self.vw() {
            insets.left = 0.0;
            insets.right = 0.0;
        }
        if insets.top + insets.bottom >= self.vh() {
            insets.top = 0.0;
            insets.bottom = 0.0;
        }
        insets
    }

    /// Handles one input event, returning platform actions to perform.
    pub fn handle_input(&mut self, ev: InputEvent) -> Vec<PlatformAction> {
        let mut actions = Vec::new();
        match ev {
            InputEvent::PointerDown { x, y, time_ms } => {
                let (x, y) = self.to_logical(x, y);
                self.pointer = PointerState {
                    down: true,
                    last_x: x,
                    last_y: y,
                    last_time_ms: time_ms,
                    travel: 0.0,
                };
                self.scroll_mut().velocity = 0.0;
                self.dirty = true;
            }
            InputEvent::PointerMove { x, y, time_ms } => {
                if !self.pointer.down {
                    return actions;
                }
                let (x, y) = self.to_logical(x, y);
                let dx = x - self.pointer.last_x;
                let dy = y - self.pointer.last_y;
                self.pointer.travel += (dx * dx + dy * dy).sqrt();
                let dt =
                    ((time_ms.saturating_sub(self.pointer.last_time_ms)).max(1)) as f32 / 1_000.0;
                if self.pointer.travel > 4.0 && self.is_scrollable() {
                    let max = self.max_scroll();
                    let state = self.scroll_mut();
                    state.offset = (state.offset - dy).clamp(0.0, max);
                    state.velocity = (-dy / dt).clamp(-4_000.0, 4_000.0);
                }
                self.pointer.last_x = x;
                self.pointer.last_y = y;
                self.pointer.last_time_ms = time_ms;
                self.dirty = true;
            }
            InputEvent::PointerUp { x, y, .. } => {
                let (x, y) = self.to_logical(x, y);
                if self.pointer.down && self.pointer.travel < 8.0 {
                    actions = self.tap_at(x, y);
                }
                self.pointer.down = false;
                self.pointer.travel = 0.0;
                self.dirty = true;
            }
            InputEvent::Scroll { delta_y } => {
                if self.is_scrollable() {
                    let max = self.max_scroll();
                    let state = self.scroll_mut();
                    state.offset = (state.offset - delta_y * 48.0).clamp(0.0, max);
                    state.velocity = 0.0;
                }
                self.dirty = true;
            }
            InputEvent::TextInput(ch) => {
                if self.client_id_focused && ch.is_ascii_graphic() {
                    // Persisted on focus loss, not per keystroke: an fsync per
                    // character would block the event loop.
                    self.spotify
                        .update_settings(|settings| settings.client_id.push(ch));
                    self.dirty = true;
                } else if self.screen == Screen::Search {
                    self.search_focused = true;
                    if ch == '\n' || ch == '\r' {
                        // Enter searches immediately instead of debouncing.
                        self.dispatch_live_search();
                    } else {
                        self.search_query.push(ch);
                        self.search_changed();
                    }
                    self.dirty = true;
                }
            }
            InputEvent::Backspace => {
                if self.client_id_focused {
                    let mut popped = false;
                    self.spotify
                        .update_settings(|settings| popped = settings.client_id.pop().is_some());
                    if popped {
                        self.dirty = true;
                    }
                } else if self.screen == Screen::Search && self.search_focused {
                    self.search_query.pop();
                    self.search_changed();
                    self.dirty = true;
                }
            }
            InputEvent::BackKey => {
                if self.client_id_focused {
                    self.client_id_focused = false;
                    self.persist_settings();
                    actions.push(PlatformAction::HideSoftKeyboard);
                } else if self.search_focused {
                    self.search_focused = false;
                    actions.push(PlatformAction::HideSoftKeyboard);
                } else if let Some(previous) = self.history.pop() {
                    self.screen = previous;
                    // The restored screen's data may have been replaced while
                    // another screen owned the shared detail slots.
                    self.request_screen_data();
                } else {
                    actions.push(PlatformAction::RequestExit);
                }
                self.dirty = true;
            }
            InputEvent::DeepLink(uri) => {
                // The token exchange and the `/me` fetch run on the worker:
                // no network I/O on the event loop (R-UI-4).
                self.bump_session_gen();
                // Pending remote results of the old generation are dropped
                // without an answer, so their in-flight flags would stick.
                self.reset_remote_in_flight();
                self.account_status = AccountStatus::AuthInProgress;
                self.login_in_flight = true;
                if !self
                    .worker
                    .request(self.current_gen(), WorkKind::CompleteLogin(uri))
                {
                    // The worker is gone: never leave the UI waiting forever.
                    self.login_in_flight = false;
                    self.pending_login_state = None;
                    self.account_status = AccountStatus::AuthError(
                        "Login could not be completed. Try again.".to_string(),
                    );
                }
                self.dirty = true;
            }
            InputEvent::BrowserOpenFailed => {
                if matches!(self.account_status, AccountStatus::AuthInProgress) {
                    if let Some(state) = self.pending_login_state.take() {
                        self.spotify.cancel_pending_login(&state);
                    }
                    self.account_status = AccountStatus::AuthError(
                        "Could not open the browser. Check that one is installed.".to_string(),
                    );
                    self.dirty = true;
                }
            }
        }
        actions
    }

    /// Advances animation/kinetic physics and lays out one frame.
    ///
    /// Returns the frame's draw list and whether another redraw is needed.
    pub fn tick_and_build_frame(&mut self, dt_secs: f32) -> (&DrawList, bool) {
        let started = Instant::now();
        let dt = dt_secs.clamp(0.0, 0.1);
        self.time_s += dt;

        // Worker results and the debounced search run before layout so the
        // frame already renders the new data.
        if self.drain_worker_results() {
            self.dirty = true;
            // New content can shrink the page under a stationary offset
            // (album A -> shorter album B share one scroll slot).
            let slot = self.screen.scroll_slot();
            let max = self.max_scroll();
            self.scroll[slot].offset = self.scroll[slot].offset.clamp(0.0, max);
        }
        self.maybe_dispatch_debounced_search();
        // Remote playback state is polled gently while Now Playing is open.
        self.maybe_poll_remote();

        // Kinetic fling decay.
        let slot = self.screen.scroll_slot();
        let max = self.max_scroll();
        {
            let state = &mut self.scroll[slot];
            if state.velocity.abs() > 1.0 {
                state.offset = (state.offset + state.velocity * dt).clamp(0.0, max);
                state.velocity *= (-6.0 * dt).exp();
                if state.offset <= 0.0 || state.offset >= max {
                    state.velocity = 0.0;
                }
            } else {
                state.velocity = 0.0;
            }
        }

        self.snapshot = self.audio.snapshot();
        let playing = self.playback_is_playing();
        let flinging = self.scroll[slot].velocity.abs() > 1.0;
        let needs_redraw = self.dirty || playing || flinging || self.pointer.down;
        self.dirty = false;

        self.build_ui();
        self.scale_to_physical();

        self.last_frame_us = started.elapsed().as_secs_f64() * 1_000_000.0;
        self.avg_frame_us = if self.frame_count == 0 {
            self.last_frame_us
        } else {
            self.avg_frame_us * 0.9 + self.last_frame_us * 0.1
        };
        self.frame_count += 1;
        self.draw_cmd_count = self.draw_list.cmds.len();
        self.cache_hit_pct = self.spotify.cache_hit_pct();

        (&self.draw_list, needs_redraw)
    }

    /// Drains textures created since the last call (glyph atlas first, then
    /// album art with ids >= 2).
    pub fn take_pending_texture_uploads(&mut self) -> Vec<(u32, RgbaImage)> {
        self.textures.take_pending()
    }

    /// Re-queues GPU textures after the renderer was rebuilt: the glyph atlas
    /// is uploaded again and artwork ids are forgotten so they regenerate or
    /// re-fetch on the next layout.
    pub fn reseed_gpu_textures(&mut self) {
        self.textures.reseed_all();
    }

    /// Switches the active screen (used by tests and screenshot tooling).
    pub fn set_screen(&mut self, screen: Screen) {
        let previous = self.screen.clone();
        if let Screen::PlaylistDetail(index) = &screen {
            if *index >= self.current_playlists().len() {
                return;
            }
        }
        if screen != Screen::Settings && self.client_id_focused {
            self.client_id_focused = false;
            self.persist_settings();
        }
        let is_tab = screen.is_tab();
        let is_search = screen == Screen::Search;
        self.screen = screen;
        if self.content_stale
            && matches!(
                &self.screen,
                Screen::Home | Screen::Library | Screen::Search | Screen::PlaylistDetail(_)
            )
        {
            // Deferred reload: never do content work while a non-content
            // screen (Settings) is visible.
            self.reload_content();
            self.content_stale = false;
        }
        if is_tab {
            self.history.clear();
            if !is_search {
                self.search_focused = false;
            }
        } else if previous != self.screen {
            self.history.push(previous);
        }
        self.request_screen_data();
        self.dirty = true;
    }

    /// Current performance telemetry snapshot.
    pub fn perf_summary(&self) -> PerfSummary {
        PerfSummary {
            cold_start_ms: self.cold_start_ms,
            last_frame_us: self.last_frame_us,
            avg_frame_us: self.avg_frame_us,
            draw_cmd_count: self.draw_cmd_count,
            visible_rows: self.visible_rows,
            cache_hit_pct: self.cache_hit_pct,
            fps: if self.avg_frame_us > 0.0 {
                1_000_000.0 / self.avg_frame_us
            } else {
                0.0
            },
        }
    }

    /// Currently selected screen.
    pub fn screen(&self) -> Screen {
        self.screen.clone()
    }

    /// Current playback snapshot (position, RMS, playing state).
    pub fn playback_snapshot(&self) -> PlaybackSnapshot {
        self.snapshot.clone()
    }

    /// Records the outcome of an OAuth redirect in the account UI state.
    ///
    /// The message is already fixed and token-free ([`WorkError`]): raw
    /// callback or token text never reaches the screen (R-UI-1).
    fn apply_login_result(&mut self, result: Result<UserProfile, WorkError>) {
        self.pending_login_state = None;
        self.login_in_flight = false;
        match result {
            Ok(profile) => {
                self.account_status = AccountStatus::LoggedIn(profile);
                self.settings_error = None;
                self.session_warning = None;
                self.profile_warning = false;
                // A successful login switches to the account's real data:
                // stop demo playback and let the next content screen replace
                // the demo lists instead of relabelling them (R-UI-3).
                let left_demo = self.spotify.demo_mode();
                if left_demo {
                    self.spotify
                        .update_settings(|settings| settings.demo_mode = false);
                    self.audio.stop();
                    self.now_playing = None;
                    self.snapshot = self.audio.snapshot();
                    self.persist_settings();
                    self.content_stale = true;
                }
                // A new grant starts a new data session (R-AUTH-7).
                self.clear_live_data();
                if left_demo {
                    // Outside demo mode playback is remote control only.
                    self.enter_remote_playback();
                }
                self.request_screen_data();
            }
            Err(err) => {
                if self.spotify.is_logged_in() {
                    // The grant is saved; only the identity is unverified.
                    // Never claim the login failed while the token is live.
                    self.account_status =
                        AccountStatus::LoggedIn(self.spotify.profile().unwrap_or_default());
                    self.session_warning =
                        Some(format!("{} Profile unavailable, retry later.", err.message));
                    self.profile_warning = true;
                    self.request_screen_data();
                } else {
                    self.account_status = AccountStatus::AuthError(err.message);
                }
            }
        }
        self.dirty = true;
    }

    /// Reloads the demo content lists; live content is requested through the
    /// worker instead so the event loop never blocks (R-UI-4).
    fn reload_content(&mut self) {
        self.textures.clear_artwork();
        if self.spotify.demo_mode() {
            self.home = build_demo_home();
            self.playlists = build_demo_playlists();
            if self.liked_tracks.is_empty() {
                // Built lazily: a live session never pays for the synthetic
                // demo library, and switching back to demo restores it.
                self.liked_tracks = build_stress_liked_tracks(10_000);
            }
            for playlist in &self.playlists {
                self.textures.demo_texture(seed_for(&playlist.id));
            }
            self.refilter_search();
        } else {
            self.home = HomeFeed::default();
            self.playlists.clear();
            self.liked_tracks.clear();
            self.search_filtered.clear();
        }
    }

    /// Mirrors the current settings into the client and persists them.
    ///
    /// Failure is surfaced in the settings feedback row, never swallowed.
    fn persist_settings(&mut self) {
        match self.spotify.save_settings() {
            Ok(()) => self.settings_error = None,
            Err(err) => self.settings_error = Some(format!("Could not save settings: {err}")),
        }
    }

    /// Re-syncs the account state when the activity resumes.
    ///
    /// With `launchMode="standard"` an OAuth callback runs in a new activity
    /// instance; the instance underneath must pick up the tokens the callback
    /// persisted instead of keeping stale logged-out state.
    pub fn on_resume(&mut self) {
        let before = self.account_identity();
        // Disk is the shared source of truth: another activity may have
        // logged in or out while this one was stopped.
        match self.spotify.reconcile_persisted_session() {
            Ok(()) => {
                // A disk-check warning clears now; a profile warning only
                // once the profile is actually available again.
                if !(self.profile_warning && self.spotify.profile().is_none()) {
                    self.session_warning = None;
                    self.profile_warning = false;
                }
                // Another activity may have re-authorized with the playback
                // scopes: a block is only valid while the grant lacks them.
                if self.playback_scopes_granted() {
                    if let Some(state) = self.remote_mut() {
                        state.poll_blocked = false;
                    }
                }
                if self.spotify.is_logged_in() {
                    self.account_status =
                        AccountStatus::LoggedIn(self.spotify.profile().unwrap_or_default());
                } else if matches!(self.account_status, AccountStatus::AuthInProgress)
                    && !self.login_in_flight
                {
                    // A browser round-trip that produced no session (denied
                    // or malformed callback) must not leave the UI waiting.
                    // While the worker is still exchanging the code, the
                    // in-progress state is correct and its result resolves it.
                    self.account_status =
                        AccountStatus::AuthError("Login was not completed. Try again.".to_string());
                } else if matches!(self.account_status, AccountStatus::LoggedIn(_)) {
                    self.account_status = AccountStatus::LoggedOut;
                }
                self.dirty = true;
            }
            Err(err) => {
                if self.spotify.is_logged_in() {
                    // The grant in memory is usable; only the disk check
                    // failed. Report a warning, never a login error.
                    self.account_status =
                        AccountStatus::LoggedIn(self.spotify.profile().unwrap_or_default());
                    self.session_warning =
                        Some(format!("Could not verify the saved session: {err}"));
                    self.profile_warning = false;
                } else {
                    self.account_status = AccountStatus::AuthError(format!(
                        "Saved session could not be loaded: {err}"
                    ));
                }
                self.dirty = true;
            }
        }
        if self.login_in_flight {
            // The queued LoginCompleted owns the outcome (success or error).
            // Bumping the generation here would discard it and could show a
            // success for a login whose `/me` actually failed. Results from
            // before the login were already retired by the DeepLink bump.
        } else if self.account_identity() != before {
            // The account changed underneath this instance: results of the
            // old session must never be applied to the new one.
            self.bump_session_gen();
            self.clear_live_data();
            self.request_screen_data();
        }
    }

    /// `(logged in, profile id, grant fingerprint)` used to detect an account
    /// switch on resume. The fingerprint matters when two grants have no
    /// profile yet: the profile id alone cannot tell them apart.
    fn account_identity(&self) -> (bool, Option<String>, Option<u64>) {
        let profile_id = self.spotify.profile().map(|profile| profile.id);
        // The fingerprint is only a tie-breaker for two grants that both lack
        // a profile; a token refresh also changes it, so it must not make a
        // profiled session look switched.
        let fingerprint = if profile_id.is_none() {
            self.spotify.grant_fingerprint()
        } else {
            None
        };
        (self.spotify.is_logged_in(), profile_id, fingerprint)
    }

    // -- live data pipeline ------------------------------------------------

    /// Current session generation.
    fn current_gen(&self) -> u64 {
        self.session_gen.load(Ordering::SeqCst)
    }

    /// Starts a new data session: queued and in-flight worker results of the
    /// old one are skipped (R-AUTH-7, R-AUTH-11).
    fn bump_session_gen(&mut self) {
        self.session_gen.fetch_add(1, Ordering::SeqCst);
        self.search_due = None;
        self.search_requested.clear();
        self.pending_likes.clear();
        self.textures.clear_in_flight();
        // A pending login belongs to the retired generation: its result will
        // be discarded, so the UI must stop waiting for it.
        self.login_in_flight = false;
    }

    /// Applies every completed worker result of the current generation.
    ///
    /// Results of an older generation (logout, login, demo toggle, account
    /// switch happened while the request ran) are discarded, never applied.
    fn drain_worker_results(&mut self) -> bool {
        let mut changed = false;
        while let Some(result) = self.worker.try_recv() {
            if result.gen() != self.current_gen() {
                continue;
            }
            // A dead grant must be handled even when the result belongs to a
            // screen the user already left: otherwise the session error is
            // silently filtered away with the obsolete content.
            if let Some(err) = result.session_expired_error() {
                self.report_work_error(err);
                changed = true;
                continue;
            }
            changed |= self.apply_work_result(result);
        }
        changed
    }

    fn apply_work_result(&mut self, result: WorkResult) -> bool {
        match result {
            WorkResult::Home { result, .. } => match result {
                Ok(feed) => {
                    self.live_home = feed;
                    true
                }
                Err(err) => {
                    self.report_work_error(err);
                    false
                }
            },
            WorkResult::Library { result, .. } => {
                self.library_loaded = true;
                match result {
                    Ok(page) => {
                        self.live_liked_tracks = page.tracks;
                        self.live_playlists = page.playlists;
                        self.live_albums = page.albums;
                        true
                    }
                    Err(err) => {
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::PlaylistTracks {
                playlist_id,
                result,
                ..
            } => {
                if self.live_playlist_open.as_deref() != Some(playlist_id.as_str()) {
                    return false;
                }
                match result {
                    Ok(tracks) => {
                        self.live_playlist_tracks = tracks;
                        true
                    }
                    Err(err) => {
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::Search { query, result, .. } => {
                if query != self.search_requested {
                    return false;
                }
                match result {
                    Ok(found) => {
                        self.live_search = Some(found);
                        true
                    }
                    Err(err) => {
                        // Allow Enter to retry the same query after a failure,
                        // and never render the previous query's rows under the
                        // new query text.
                        self.search_requested.clear();
                        self.live_search = None;
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::Album {
                album_id, result, ..
            } => {
                if self.screen != Screen::AlbumDetail(album_id) {
                    return false;
                }
                match result {
                    Ok(album) => {
                        self.live_album_detail = Some(album);
                        true
                    }
                    Err(err) => {
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::Artist {
                artist_id, result, ..
            } => {
                if self.screen != Screen::ArtistDetail(artist_id) {
                    return false;
                }
                match result {
                    Ok(detail) => {
                        self.live_artist_detail = Some(detail);
                        true
                    }
                    Err(err) => {
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::LikeToggled {
                track_id,
                previous,
                result,
                ..
            } => {
                self.pending_likes.remove(&track_id);
                match result {
                    Ok(liked) => {
                        self.set_track_liked(&track_id, liked);
                    }
                    Err(err) => {
                        // Revert the optimistic flip: the UI never claims a
                        // like that the API rejected.
                        self.set_track_liked(&track_id, previous);
                        self.report_work_error(err);
                    }
                }
                true
            }
            WorkResult::PlaylistCreated { result, .. } => match result {
                Ok(playlist) => {
                    if !self
                        .live_playlists
                        .iter()
                        .any(|known| known.id == playlist.id)
                    {
                        self.live_playlists.push(playlist);
                    }
                    self.library_filter = LibraryFilter::Playlists;
                    self.live_status = Some("Playlist created".to_string());
                    true
                }
                Err(err) => {
                    self.report_work_error(err);
                    false
                }
            },
            WorkResult::TrackAdded { result, .. } => match result {
                Ok(()) => {
                    self.live_status = Some("Added to playlist".to_string());
                    true
                }
                Err(err) => {
                    self.report_work_error(err);
                    false
                }
            },
            WorkResult::Artwork { url, result, .. } => match result {
                Ok(image) => {
                    self.textures.insert_artwork(&url, image);
                    true
                }
                Err(_) => {
                    self.textures.artwork_failed(&url);
                    false
                }
            },
            WorkResult::Devices { result, .. } => {
                if let Some(state) = self.remote_mut() {
                    state.devices_in_flight = false;
                }
                match result {
                    Ok(devices) => {
                        if let Some(state) = self.remote_mut() {
                            state.devices = devices;
                            state.devices_loaded = true;
                            state.devices_error = false;
                        }
                        true
                    }
                    Err(err) => {
                        if let Some(state) = self.remote_mut() {
                            // The load answered with an error: the list area
                            // must stop claiming to be loading.
                            state.devices_error = true;
                        }
                        self.note_remote_error(&err);
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::PlaybackState { result, .. } => {
                if let Some(state) = self.remote_mut() {
                    state.state_in_flight = false;
                }
                match result {
                    Ok(playback) => {
                        self.apply_remote_playback(playback);
                        // A command landed while this load was in flight: its
                        // answer may predate the command, so reload now.
                        let reload = self
                            .remote_mut()
                            .is_some_and(|state| std::mem::take(&mut state.reload_pending));
                        if reload {
                            self.dispatch_playback_state();
                        }
                        true
                    }
                    Err(err) => {
                        // The reload is moot once the load failed; the next
                        // poll or command starts a fresh one.
                        if let Some(state) = self.remote_mut() {
                            state.reload_pending = false;
                        }
                        self.note_remote_error(&err);
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::RemoteCommand {
                command, result, ..
            } => match result {
                Ok(()) => {
                    // The command landed: the displayed state is reloaded and
                    // the optimistic value is now confirmed.
                    self.live_status = None;
                    self.confirm_remote_controls(command);
                    self.refresh_after_remote_command(command);
                    true
                }
                Err(err) => {
                    // A rejected command must not leave its optimistic
                    // value on screen until the next poll.
                    self.reconcile_remote_controls(command);
                    self.note_remote_error(&err);
                    self.report_work_error(err);
                    false
                }
            },
            WorkResult::LoginCompleted { result, .. } => {
                self.apply_login_result(result);
                true
            }
        }
    }

    /// Surfaces a worker error as fixed text and handles a dead session.
    fn report_work_error(&mut self, err: WorkError) {
        // The error is new UI content: a frame must be presented even when
        // nothing else changed (the caller usually returns `false`).
        self.dirty = true;
        if err.session_expired {
            // The client already discarded the grant; the UI must stop
            // showing account data and ask for a new login (R-AUTH-4).
            self.account_status = AccountStatus::AuthError(err.message);
            self.clear_live_data();
            self.bump_session_gen();
        } else {
            self.live_status = Some(err.message);
        }
    }

    /// Sets the like flag of `track_id` in every live list that holds it.
    fn set_track_liked(&mut self, track_id: &str, liked: bool) {
        let set = |track: &mut Track| {
            if track.id == track_id {
                track.liked = liked;
            }
        };
        for track in &mut self.live_liked_tracks {
            set(track);
        }
        for track in &mut self.live_playlist_tracks {
            set(track);
        }
        if let Some(results) = self.live_search.as_mut() {
            for track in &mut results.tracks {
                set(track);
            }
        }
        if let Some(album) = self.live_album_detail.as_mut() {
            for track in &mut album.tracks {
                set(track);
            }
        }
        if let Some(track) = self.now_playing.as_mut() {
            set(track);
        }
        if let Some(track) = self
            .remote_mut()
            .and_then(|state| state.playback.as_mut())
            .and_then(|playback| playback.track.as_mut())
        {
            set(track);
        }
    }

    /// Drops every account-scoped live list and decoded artwork.
    fn clear_live_data(&mut self) {
        self.live_home = HomeFeed::default();
        self.live_playlists.clear();
        self.live_liked_tracks.clear();
        self.live_albums.clear();
        self.live_search = None;
        self.live_playlist_tracks.clear();
        self.live_playlist_open = None;
        self.live_album_detail = None;
        self.live_artist_detail = None;
        self.live_status = None;
        self.library_loaded = false;
        self.pending_likes.clear();
        self.search_due = None;
        self.search_requested.clear();
        self.textures.clear_artwork();
        // Devices, active device and remote track are account-scoped too
        // (R-AUTH-7): a new session never inherits the old account's targets.
        self.clear_remote_control();
        // The laid-out controls belong to the previous session or mode.
        self.tap_targets.clear();
    }

    /// Queues `kind` for the worker; reports a dead worker instead of
    /// dropping the request silently.
    fn request_work(&mut self, kind: WorkKind) -> bool {
        if self.worker.request(self.current_gen(), kind) {
            true
        } else {
            self.live_status = Some("Live data unavailable".to_string());
            // A notice is new UI content: render it even when nothing else
            // changed (a debounced search fails inside the frame tick).
            self.dirty = true;
            false
        }
    }

    /// Asks the worker for the data of the current screen.
    ///
    /// Only content the current screen displays is requested (R-UI-4).
    fn request_screen_data(&mut self) {
        if self.spotify.demo_mode() || !self.spotify.is_logged_in() {
            return;
        }
        if !self.worker.is_available() {
            // Thread creation failed: say so instead of showing empty screens.
            self.live_status = Some("Live data unavailable".to_string());
            return;
        }
        match self.screen.clone() {
            Screen::Home => {
                self.request_work(WorkKind::LoadHome);
            }
            Screen::Library => {
                self.request_work(WorkKind::LoadLibrary);
            }
            Screen::PlaylistDetail(index) => {
                // Back navigation restores an index that a late refresh may
                // have reordered: the already-open id wins over the index.
                let playlist_id = self
                    .live_playlist_open
                    .clone()
                    .filter(|open| self.live_playlists.iter().any(|pl| pl.id == *open))
                    .or_else(|| {
                        self.live_playlists
                            .get(index)
                            .map(|playlist| playlist.id.clone())
                    });
                if let Some(playlist_id) = playlist_id {
                    self.live_playlist_open = Some(playlist_id.clone());
                    self.live_playlist_tracks.clear();
                    self.request_work(WorkKind::LoadPlaylistTracks(playlist_id));
                }
            }
            Screen::AlbumDetail(album_id) => {
                self.live_album_detail = None;
                self.request_work(WorkKind::LoadAlbum(album_id));
            }
            Screen::ArtistDetail(artist_id) => {
                self.live_artist_detail = None;
                self.request_work(WorkKind::LoadArtist(artist_id));
            }
            Screen::Search | Screen::Settings | Screen::AddToPlaylist(_) => {}
            Screen::NowPlaying => {
                // Entering or restoring Now Playing always reloads the device
                // and playback state (R-UI-8).
                self.request_remote_state();
            }
        }
    }

    /// Playlists of the active content mode. Demo and live lists are never
    /// mixed: the mode selects exactly one source.
    fn current_playlists(&self) -> &[Playlist] {
        if self.spotify.demo_mode() {
            &self.playlists
        } else {
            &self.live_playlists
        }
    }

    /// Playlist the detail screen shows.
    ///
    /// Demo content is addressed by list index; live content is matched by the
    /// open id, so a late Library refresh that reorders `live_playlists` can
    /// never pair one playlist's header with another playlist's tracks.
    fn detail_playlist(&self, index: usize) -> Option<&Playlist> {
        if self.spotify.demo_mode() {
            self.playlists.get(index)
        } else {
            self.opened_live_playlist()
        }
    }

    /// The live playlist currently open in `PlaylistDetail`, by id.
    fn opened_live_playlist(&self) -> Option<&Playlist> {
        let open = self.live_playlist_open.as_deref()?;
        self.live_playlists
            .iter()
            .find(|playlist| playlist.id == open)
    }

    /// Opens a live playlist that was listed on Home/Search/Library.
    fn open_live_playlist(&mut self, playlist: Playlist) {
        let index = match self
            .live_playlists
            .iter()
            .position(|known| known.id == playlist.id)
        {
            Some(index) => index,
            None => {
                self.live_playlists.push(playlist.clone());
                self.live_playlists.len() - 1
            }
        };
        // The open id, not the list index, identifies the detail screen: a
        // late Library refresh may reorder the list.
        self.live_playlist_open = Some(playlist.id);
        self.set_screen(Screen::PlaylistDetail(index));
    }

    /// One live track by source list and index.
    fn live_track(&self, source: LiveSource, index: usize) -> Option<Track> {
        match source {
            LiveSource::HomeRecent => self.live_home.recently_played.get(index).cloned(),
            LiveSource::LibraryLiked => self.live_liked_tracks.get(index).cloned(),
            LiveSource::PlaylistTracks => self.live_playlist_tracks.get(index).cloned(),
            LiveSource::AlbumTracks => self
                .live_album_detail
                .as_ref()
                .and_then(|album| album.tracks.get(index))
                .cloned(),
            LiveSource::SearchTracks => self
                .live_search
                .as_ref()
                .and_then(|results| results.tracks.get(index))
                .cloned(),
        }
    }

    /// Re-runs instant demo filtering or schedules the debounced live search.
    fn search_changed(&mut self) {
        if self.spotify.demo_mode() {
            self.refilter_search();
        } else {
            // 250 ms debounce: one request per pause, not per keystroke.
            self.search_due = Some(Instant::now() + Duration::from_millis(250));
        }
    }

    /// Fires the debounced live search once its deadline passed.
    fn maybe_dispatch_debounced_search(&mut self) {
        // Never load search results the current screen does not display.
        if self.screen != Screen::Search {
            self.search_due = None;
            return;
        }
        match self.search_due {
            Some(due) if Instant::now() >= due => {
                self.search_due = None;
                self.dispatch_live_search();
            }
            _ => {}
        }
    }

    /// Sends the current query to the worker (Enter or debounce expiry).
    fn dispatch_live_search(&mut self) {
        self.search_due = None;
        if self.spotify.demo_mode() || !self.spotify.is_logged_in() {
            return;
        }
        let query = self.search_query.trim().to_string();
        if query.is_empty() || query == self.search_requested {
            return;
        }
        self.search_requested = query.clone();
        if !self.request_work(WorkKind::Search(query)) {
            // Clear it so the next Enter or edit resends the query; the old
            // results no longer match the visible query text.
            self.search_requested.clear();
            self.live_search = None;
        }
    }

    // -- Spotify Connect remote control ------------------------------------

    /// Remote state, when the app is in remote mode.
    fn remote(&self) -> Option<&RemoteControlState> {
        match &self.playback_mode {
            PlaybackMode::Remote(state) => Some(state.as_ref()),
            PlaybackMode::DemoSynth => None,
        }
    }

    /// Mutable remote state, when the app is in remote mode.
    fn remote_mut(&mut self) -> Option<&mut RemoteControlState> {
        match &mut self.playback_mode {
            PlaybackMode::Remote(state) => Some(state.as_mut()),
            PlaybackMode::DemoSynth => None,
        }
    }

    /// Switches to the local synth and drops every remote field.
    fn enter_demo_playback(&mut self) {
        self.playback_mode = PlaybackMode::DemoSynth;
    }

    /// Switches to remote control with a fresh, empty state.
    fn enter_remote_playback(&mut self) {
        self.playback_mode = PlaybackMode::Remote(Box::default());
    }

    /// Drops devices, active device and the remote track with the session.
    fn clear_remote_control(&mut self) {
        if matches!(self.playback_mode, PlaybackMode::Remote(_)) {
            self.enter_remote_playback();
        }
    }

    /// Clears the in-flight flags after a generation bump.
    ///
    /// A stale worker result is discarded before it is applied, so it can
    /// never clear the flag it set; the flags are reset with the bump.
    fn reset_remote_in_flight(&mut self) {
        if let Some(state) = self.remote_mut() {
            state.devices_in_flight = false;
            state.state_in_flight = false;
            state.reload_pending = false;
        }
    }

    /// Track the playback UI shows: the demo track or the remote device's.
    fn current_track(&self) -> Option<Track> {
        match &self.playback_mode {
            PlaybackMode::DemoSynth => self.now_playing.clone(),
            PlaybackMode::Remote(state) => state
                .playback
                .as_ref()
                .and_then(|playback| playback.track.clone()),
        }
    }

    /// Whether the active source is playing.
    fn playback_is_playing(&self) -> bool {
        match &self.playback_mode {
            PlaybackMode::DemoSynth => self.snapshot.playing,
            PlaybackMode::Remote(state) => state
                .playback
                .as_ref()
                .is_some_and(|playback| playback.is_playing),
        }
    }

    /// Current position: the engine's for the synth, interpolated for remote.
    fn playback_position_ms(&self) -> u32 {
        match &self.playback_mode {
            PlaybackMode::DemoSynth => self.snapshot.position_ms,
            PlaybackMode::Remote(_) => self.remote_position_ms(),
        }
    }

    /// Duration of the current item, 0 when unknown.
    fn playback_duration_ms(&self) -> u32 {
        match &self.playback_mode {
            PlaybackMode::DemoSynth => self.snapshot.duration_ms.max(
                self.now_playing
                    .as_ref()
                    .map_or(0, |track| track.duration_ms),
            ),
            PlaybackMode::Remote(state) => state
                .playback
                .as_ref()
                .and_then(|playback| playback.track.as_ref())
                .map_or(0, |track| track.duration_ms),
        }
    }

    /// Remote position, interpolated locally while the device plays.
    ///
    /// The 4 s poll corrects drift; between polls the bar moves smoothly
    /// without a request per frame.
    fn remote_position_ms(&self) -> u32 {
        let Some(state) = self.remote() else {
            return 0;
        };
        let duration = state
            .playback
            .as_ref()
            .and_then(|playback| playback.track.as_ref())
            .map_or(0, |track| track.duration_ms);
        let playing = state
            .playback
            .as_ref()
            .is_some_and(|playback| playback.is_playing);
        let elapsed = if playing {
            state.progress_at.map_or(0, |at| {
                at.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
            })
        } else {
            0
        };
        let position = state.progress_base_ms.saturating_add(elapsed);
        if duration > 0 {
            position.min(duration)
        } else {
            position
        }
    }

    /// Explicit remote label: `REMOTE CONTROL · <device>` or no-device text.
    fn remote_device_label(&self) -> String {
        match self
            .remote()
            .and_then(|state| state.playback.as_ref()?.device.as_ref())
        {
            Some(device) => format!("REMOTE CONTROL · {}", device.label()),
            None => "REMOTE · No active device".to_string(),
        }
    }

    /// Queues a device-list and playback-state load (screen entry, refresh).
    fn request_remote_state(&mut self) {
        if !self.spotify.is_logged_in() {
            return;
        }
        let (wants_devices, wants_state) = {
            let Some(state) = self.remote_mut() else {
                return;
            };
            let wants_devices = !state.devices_in_flight;
            let wants_state = !state.state_in_flight;
            // OR, never assign: a false `wants_*` means "already outstanding",
            // and clearing that flag would let a second request stack.
            state.devices_in_flight |= wants_devices;
            state.state_in_flight |= wants_state;
            if wants_devices {
                // A retry is in flight: show loading, not the old error.
                state.devices_error = false;
            }
            if wants_devices || wants_state {
                state.last_poll = Some(Instant::now());
            }
            (wants_devices, wants_state)
        };
        if wants_devices && !self.send_remote_command(WorkKind::LoadDevices) {
            if let Some(state) = self.remote_mut() {
                state.devices_in_flight = false;
            }
        }
        if wants_state && !self.send_remote_command(WorkKind::LoadPlaybackState) {
            if let Some(state) = self.remote_mut() {
                state.state_in_flight = false;
            }
        }
    }

    /// Queues a remote command only while a live remote session exists.
    ///
    /// A tap target laid out before a mode switch or logout must not act now
    /// (R-UI-6): the guard re-checks the current mode and grant.
    fn send_remote_command(&mut self, kind: WorkKind) -> bool {
        if self.remote().is_none() || !self.spotify.is_logged_in() {
            return false;
        }
        if !self.playback_scopes_granted() {
            // A saved grant from before P2 cannot be widened by a refresh:
            // only a new login grants the playback scopes.
            self.live_status = Some("Sign in again to grant Spotify playback control".to_string());
            self.dirty = true;
            return false;
        }
        self.request_work(kind)
    }

    /// Whether the held grant carries both playback scopes.
    fn playback_scopes_granted(&self) -> bool {
        self.spotify.has_scope("user-read-playback-state")
            && self.spotify.has_scope("user-modify-playback-state")
    }

    /// Gentle 4 s playback-state poll while Now Playing is visible.
    fn maybe_poll_remote(&mut self) {
        if self.screen != Screen::NowPlaying || !self.spotify.is_logged_in() {
            return;
        }
        let now = Instant::now();
        let due = {
            let Some(state) = self.remote_mut() else {
                return;
            };
            !state.state_in_flight
                && !state.poll_blocked
                && !state.rate_limited(now)
                && !state
                    .last_poll
                    .is_some_and(|last| now.duration_since(last) < REMOTE_POLL_INTERVAL)
        };
        if due {
            self.dispatch_playback_state();
        }
    }

    /// Queues one playback-state load unless one is already in flight.
    fn dispatch_playback_state(&mut self) {
        if !self.playback_scopes_granted() {
            // Same gate as every other remote request: an old grant would
            // only earn a 403 every poll interval.
            return;
        }
        {
            let Some(state) = self.remote_mut() else {
                return;
            };
            if state.state_in_flight {
                return;
            }
            state.state_in_flight = true;
            state.last_poll = Some(Instant::now());
        }
        if !self.request_work(WorkKind::LoadPlaybackState) {
            if let Some(state) = self.remote_mut() {
                state.state_in_flight = false;
            }
        }
    }

    /// Starts remote playback of one track URI (track tap in live mode).
    ///
    /// The demo synth is never started from a live list (Rule 1): the Web API
    /// only controls another device.
    fn remote_play_track(&mut self, track: &Track) {
        if track.uri.is_empty() {
            self.live_status = Some("This track cannot be played remotely".to_string());
            return;
        }
        self.send_remote_command(WorkKind::RemotePlay {
            uris: Some(vec![track.uri.clone()]),
        });
    }

    /// Sends the volume of the remote device, updating the shown value first.
    fn send_remote_volume(&mut self, volume: u8) {
        let created = self.remember_remote_controls(RemoteCommand::SetVolume);
        let (previous, percent) = {
            let Some(state) = self.remote_mut() else {
                return;
            };
            let previous = state.volume_percent;
            state.volume_percent = volume.min(100);
            (previous, state.volume_percent)
        };
        if !self.send_remote_command(WorkKind::RemoteSetVolume(percent)) {
            if let Some(state) = self.remote_mut() {
                state.volume_percent = previous;
            }
            if created {
                // Nothing is pending for this dispatch: its record would only
                // mislead a later revert. An earlier command keeps its own.
                self.confirm_remote_controls(RemoteCommand::SetVolume);
            }
        }
    }

    /// Remembers the shown controls before an optimistic change of `command`.
    ///
    /// The earliest record wins: a burst of taps on one control reverts to
    /// the values displayed before the burst, not to an intermediate one.
    /// Returns whether this call created the record, so a refused dispatch
    /// retires only its own record and never an earlier command's.
    fn remember_remote_controls(&mut self, command: RemoteCommand) -> bool {
        let current = self.remote().map(|state| RemoteControls {
            shuffle: state.shuffle,
            repeat: state.repeat,
            volume_percent: state.volume_percent,
            progress_base_ms: state.progress_base_ms,
            progress_at: state.progress_at,
        });
        if let (Some(current), Some(state)) = (current, self.remote_mut()) {
            // One record per command kind: a burst of taps shares the values
            // from before the burst instead of an intermediate optimistic one.
            if !state.revert.iter().any(|(pending, _)| *pending == command) {
                state.revert.push((command, current));
                return true;
            }
        }
        false
    }

    /// Retires the rollback record of a command that landed.
    fn confirm_remote_controls(&mut self, command: RemoteCommand) {
        if let Some(state) = self.remote_mut() {
            state.revert.retain(|(pending, _)| *pending != command);
        }
    }

    /// Restores the controls shown before a rejected command.
    ///
    /// Works without a playback snapshot, and restores the seek position
    /// together with its observation time so the interpolation stays honest.
    /// Other pending records survive: a playback answer without control
    /// values must not discard them.
    fn reconcile_remote_controls(&mut self, command: RemoteCommand) {
        let Some(state) = self.remote_mut() else {
            return;
        };
        let Some(index) = state
            .revert
            .iter()
            .position(|(pending, _)| *pending == command)
        else {
            return;
        };
        let (_, revert) = state.revert.remove(index);
        state.shuffle = revert.shuffle;
        state.repeat = revert.repeat;
        state.volume_percent = revert.volume_percent;
        state.progress_base_ms = revert.progress_base_ms;
        state.progress_at = revert.progress_at;
    }

    /// Installs a new `GET /me/player` answer and restarts interpolation.
    fn apply_remote_playback(&mut self, playback: Option<RemotePlaybackState>) {
        let owned_notice = {
            let Some(state) = self.remote_mut() else {
                return;
            };
            state.progress_base_ms = playback.as_ref().map_or(0, |playback| playback.progress_ms);
            state.progress_at = Some(Instant::now());
            // A successful answer proves the cooldown passed.
            state.rate_limit = None;
            let recovered = playback.is_some();
            if let Some(playback) = &playback {
                state.shuffle = playback.shuffle;
                state.repeat = playback.repeat;
                if let Some(volume) = playback
                    .device
                    .as_ref()
                    .and_then(|device| device.volume_percent)
                {
                    state.volume_percent = volume;
                }
                // Pending rollback records are baselines too: a newer answer
                // is more accurate than the values captured before the
                // command, so refresh them instead of restoring stale ones.
                let observed_at = state.progress_at;
                for (_, record) in &mut state.revert {
                    record.shuffle = playback.shuffle;
                    record.repeat = playback.repeat;
                    if let Some(volume) = playback
                        .device
                        .as_ref()
                        .and_then(|device| device.volume_percent)
                    {
                        record.volume_percent = volume;
                    }
                    record.progress_base_ms = playback.progress_ms;
                    record.progress_at = observed_at;
                }
            }
            state.playback = playback;
            // The no-device notice is superseded once a device answers.
            if recovered {
                state.owned_notice.take()
            } else {
                None
            }
        };
        if let Some(notice) = owned_notice {
            if self.live_status.as_deref() == Some(notice.as_str()) {
                self.live_status = None;
            }
        }
    }

    /// Reacts to a failed remote request without rendering its raw text.
    fn note_remote_error(&mut self, err: &WorkError) {
        let Some(state) = self.remote_mut() else {
            return;
        };
        if err.kind == WorkErrorKind::RateLimited {
            // The shared cooldown refuses further calls; stop polling for the
            // full server interval instead of retrying into it.
            let wait = Duration::from_secs(err.retry_after_secs.unwrap_or(5));
            state.rate_limit = Some((Instant::now(), wait));
        }
        if err.kind == WorkErrorKind::MissingScope {
            // A 403 will repeat every poll: only a new grant can fix it.
            state.poll_blocked = true;
        }
        if err.kind == WorkErrorKind::NoActiveDevice {
            state.playback = None;
            state.progress_base_ms = 0;
            state.progress_at = None;
            state.owned_notice = Some(err.message.clone());
        }
    }

    /// Reloads the state (and devices after a transfer) once a command landed.
    fn refresh_after_remote_command(&mut self, command: RemoteCommand) {
        if matches!(command, RemoteCommand::Transfer) {
            let dispatch = {
                let Some(state) = self.remote_mut() else {
                    return;
                };
                if state.devices_in_flight {
                    false
                } else {
                    state.devices_in_flight = true;
                    true
                }
            };
            if dispatch && !self.send_remote_command(WorkKind::LoadDevices) {
                if let Some(state) = self.remote_mut() {
                    state.devices_in_flight = false;
                }
            }
        }
        let reload_now = {
            let Some(state) = self.remote_mut() else {
                return;
            };
            if state.state_in_flight {
                // The in-flight answer may predate the command: reload when
                // it returns instead of stacking a second request.
                state.reload_pending = true;
                false
            } else {
                true
            }
        };
        if reload_now {
            self.dispatch_playback_state();
        }
    }

    // -- geometry ----------------------------------------------------------

    fn vw(&self) -> f32 {
        self.width as f32 / self.dpi
    }

    fn vh(&self) -> f32 {
        self.height as f32 / self.dpi
    }

    fn to_logical(&self, x: f32, y: f32) -> (f32, f32) {
        (x / self.dpi, y / self.dpi)
    }

    fn tab_height(&self) -> f32 {
        if self.screen == Screen::NowPlaying {
            0.0
        } else {
            TAB_H
        }
    }

    fn mini_height(&self) -> f32 {
        if self.current_track().is_some() && self.screen != Screen::NowPlaying {
            MINI_H
        } else {
            0.0
        }
    }

    fn content_rect(&self) -> Rect {
        let insets = self.effective_insets();
        Rect::new(
            insets.left,
            HEADER_H + insets.top,
            (self.vw() - insets.left - insets.right).max(0.0),
            (self.vh()
                - HEADER_H
                - insets.top
                - self.tab_height()
                - self.mini_height()
                - insets.bottom)
                .max(0.0),
        )
    }

    fn is_scrollable(&self) -> bool {
        self.max_scroll() > 0.5
    }

    fn scroll_mut(&mut self) -> &mut ScrollState {
        let slot = self.screen.scroll_slot();
        &mut self.scroll[slot]
    }

    fn max_scroll(&self) -> f32 {
        self.max_scroll_for_slot(self.screen.scroll_slot())
    }

    fn max_scroll_for_slot(&self, slot: usize) -> f32 {
        let viewport = self.content_rect().h;
        let content = match slot {
            0 => {
                if self.spotify.demo_mode() {
                    HOME_CONTENT_H
                } else {
                    self.live_home_height()
                }
            }
            1 => self.search_content_height(),
            2 => self.library_content_height(),
            3 => self.playlist_detail_height(),
            4 => self.now_playing_height(),
            5 => SETTINGS_CONTENT_H,
            6 => self.album_detail_height(),
            7 => self.artist_detail_height(),
            8 => self.add_to_playlist_height(),
            _ => 0.0,
        };
        (content - viewport).max(0.0)
    }

    /// Artwork edge length of the remote Now Playing screen.
    fn remote_art_size(&self, content_height: f32) -> f32 {
        (self.vw() - 128.0)
            .min(content_height * 0.30)
            .clamp(72.0, 280.0)
    }

    /// Scrollable height of the remote Now Playing screen.
    ///
    /// The demo screen is fixed (0); the remote screen adds the device list,
    /// so it mirrors exactly what [`SpotifastApp::draw_now_playing_remote`]
    /// lays out.
    fn now_playing_height(&self) -> f32 {
        let Some(state) = self.remote() else {
            return 0.0;
        };
        let art = self.remote_art_size(self.content_rect().h);
        let has_track = state
            .playback
            .as_ref()
            .is_some_and(|playback| playback.track.is_some());
        let devices = state.devices.len() as f32;
        8.0 // top inset, same as the draw
            + 26.0 // remote label
            + art
            + 14.0
            + if has_track { 58.0 } else { 34.0 } // title + artist
            + 20.0 + 30.0 // seek bar + timestamps
            + 76.0 // transport
            + 48.0 // volume
            + 34.0 // Connect devices header
            + devices * ROW_H
            // The empty-state message is drawn 8 px below the header.
            + if devices > 0.0 { 20.0 } else { 28.0 }
    }

    fn playlist_detail_height(&self) -> f32 {
        let tracks = if self.spotify.demo_mode() {
            match &self.screen {
                Screen::PlaylistDetail(index) => self
                    .playlists
                    .get(*index)
                    .map_or(0, |playlist| playlist.tracks.len()),
                _ => 0,
            }
        } else {
            self.live_playlist_tracks.len()
        };
        188.0 + tracks as f32 * ROW_H
    }

    /// Height of the live Home feed; the drawing code uses the same caps.
    fn live_home_height(&self) -> f32 {
        let recent = self.live_home.recently_played.len().min(HOME_RECENT_MAX);
        let playlists = self.live_home.made_for_you.len().min(HOME_PLAYLIST_MAX);
        let albums = self.live_home.new_releases.len().min(HOME_ALBUM_MAX);
        let release_w = (self.vw() - PAD * 2.0 - 30.0) / 4.0;
        12.0 + 38.0
            + 26.0
            + recent as f32 * ROW_H
            + 14.0
            + 26.0
            + playlists.div_ceil(2) as f32 * 66.0
            + 14.0
            + 26.0
            + albums.div_ceil(4) as f32 * (release_w + 26.0)
            + 16.0
    }

    fn library_content_height(&self) -> f32 {
        if self.spotify.demo_mode() {
            LIB_BANNER_H + self.liked_tracks.len() as f32 * ROW_H
        } else {
            LIB_LIVE_HEADER_H + self.library_row_count() as f32 * ROW_H
        }
    }

    /// Rows of the selected live Library filter.
    fn library_row_count(&self) -> usize {
        match self.library_filter {
            LibraryFilter::Liked => self.live_liked_tracks.len(),
            LibraryFilter::Playlists => self.live_playlists.len(),
            LibraryFilter::Albums => self.live_albums.len(),
        }
    }

    fn search_content_height(&self) -> f32 {
        if self.spotify.demo_mode() {
            if self.search_query.is_empty() {
                SEARCH_BROWSE_H
            } else {
                64.0 + self.search_filtered.len() as f32 * ROW_H
            }
        } else {
            let mut height = SEARCH_FIELD_H + 12.0;
            match &self.live_search {
                Some(results) if !self.search_query.trim().is_empty() => {
                    for section in [
                        results.tracks.len(),
                        results.albums.len(),
                        results.artists.len(),
                        results.playlists.len(),
                    ] {
                        if section > 0 {
                            height += 24.0 + section as f32 * ROW_H;
                        }
                    }
                }
                _ => height += 60.0,
            }
            height
        }
    }

    fn album_detail_height(&self) -> f32 {
        let tracks = self
            .live_album_detail
            .as_ref()
            .map_or(0, |album| album.tracks.len());
        12.0 + 132.0 + tracks as f32 * ROW_H + 20.0
    }

    fn artist_detail_height(&self) -> f32 {
        let albums = self
            .live_artist_detail
            .as_ref()
            .map_or(0, |detail| detail.albums.len());
        12.0 + 116.0 + 26.0 + albums as f32 * ROW_H + 20.0
    }

    fn add_to_playlist_height(&self) -> f32 {
        38.0 + self.live_playlists.len() as f32 * ROW_H + 20.0
    }

    // -- input resolution --------------------------------------------------

    fn tap_at(&mut self, x: f32, y: f32) -> Vec<PlatformAction> {
        let hit = self
            .tap_targets
            .iter()
            .rev()
            .find(|target| target.rect.contains(x, y))
            .map(|target| (target.rect, target.action.clone()));
        match hit {
            Some((rect, action)) => self.perform_action(action, rect, x),
            None => Vec::new(),
        }
    }

    fn perform_action(&mut self, action: TapAction, rect: Rect, x: f32) -> Vec<PlatformAction> {
        let mut actions = Vec::new();
        match action {
            TapAction::Tab(screen) => self.set_screen(screen),
            TapAction::PlayLiked(index) => {
                // A target laid out before a mode switch must not act now.
                if self.spotify.demo_mode() {
                    if let Some(track) = self.liked_tracks.get(index).cloned() {
                        self.play_track(track);
                    }
                }
            }
            TapAction::PlayHome(index) => {
                if self.spotify.demo_mode() {
                    if let Some(track) = self.home.recently_played.get(index).cloned() {
                        self.play_track(track);
                    }
                }
            }
            TapAction::PlayPlaylist(playlist, position) => {
                if self.spotify.demo_mode() {
                    if let Some(track) = self
                        .playlists
                        .get(playlist)
                        .and_then(|pl| pl.tracks.get(position))
                        .cloned()
                    {
                        self.play_track(track);
                    }
                }
            }
            TapAction::OpenPlaylist(index) => {
                if self.spotify.demo_mode() {
                    self.set_screen(Screen::PlaylistDetail(index));
                }
            }
            TapAction::PlayPause => {
                if matches!(self.playback_mode, PlaybackMode::Remote(_)) {
                    let playing = self.playback_is_playing();
                    self.send_remote_command(if playing {
                        WorkKind::RemotePause
                    } else {
                        WorkKind::RemotePlay { uris: None }
                    });
                } else {
                    self.audio.toggle_play_pause();
                }
            }
            TapAction::NextTrack => {
                if matches!(self.playback_mode, PlaybackMode::Remote(_)) {
                    self.send_remote_command(WorkKind::RemoteNext);
                } else {
                    self.next_track();
                }
            }
            TapAction::PrevTrack => {
                if matches!(self.playback_mode, PlaybackMode::Remote(_)) {
                    self.send_remote_command(WorkKind::RemotePrevious);
                } else {
                    self.prev_track();
                }
            }
            TapAction::SeekBar => {
                let fraction = if rect.w > 0.0 {
                    ((x - rect.x) / rect.w).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                if matches!(self.playback_mode, PlaybackMode::Remote(_)) {
                    let duration = self.playback_duration_ms();
                    if duration > 0 {
                        let target = (fraction * duration as f32) as u32;
                        // Optimistic only once the command was actually
                        // queued: the bar follows the finger, the next state
                        // load corrects it. A refused dispatch moves nothing.
                        let created = self.remember_remote_controls(RemoteCommand::Seek);
                        if self.send_remote_command(WorkKind::RemoteSeek(target)) {
                            if let Some(state) = self.remote_mut() {
                                state.progress_base_ms = target;
                                state.progress_at = Some(Instant::now());
                            }
                        } else if created {
                            self.confirm_remote_controls(RemoteCommand::Seek);
                        }
                    }
                } else {
                    let duration = self
                        .now_playing
                        .as_ref()
                        .map_or(0, |track| track.duration_ms);
                    if duration > 0 {
                        self.audio.seek_ms((fraction * duration as f32) as u32);
                    }
                }
            }
            TapAction::ToggleLikeRow(index) => {
                if self.spotify.demo_mode() {
                    if let Some(track) = self.liked_tracks.get_mut(index) {
                        track.liked = !track.liked;
                    }
                    self.sync_now_playing_like();
                }
            }
            TapAction::ToggleLikeCurrent => {
                if let Some(track) = self.now_playing.as_mut() {
                    track.liked = !track.liked;
                    let id = track.id.clone();
                    let liked = track.liked;
                    if let Some(row) = self.liked_tracks.iter_mut().find(|t| t.id == id) {
                        row.liked = liked;
                    }
                }
            }
            TapAction::ToggleDemoMode => {
                let demo = !self.spotify.demo_mode();
                self.spotify
                    .update_settings(|settings| settings.demo_mode = demo);
                // A mode change is a session change: everything in flight
                // belongs to the previous mode (R-UI-3, R-UI-6).
                self.bump_session_gen();
                self.clear_live_data();
                // Controls laid out for the old mode must not act now (R-UI-6).
                self.tap_targets.clear();
                if demo {
                    self.enter_demo_playback();
                } else {
                    // Demo playback must never keep running (or stay on the
                    // now-playing bar) once the DEMO badge is gone.
                    self.enter_remote_playback();
                    self.audio.stop();
                    self.now_playing = None;
                    self.snapshot = self.audio.snapshot();
                }
                // Demo and account content never share a list: the matching
                // source is reloaded lazily when a content screen opens.
                self.content_stale = true;
                self.search_changed();
                self.persist_settings();
            }
            TapAction::TogglePerfHud => {
                self.spotify
                    .update_settings(|settings| settings.show_perf_hud = !settings.show_perf_hud);
                self.persist_settings();
            }
            TapAction::ToggleShuffle => {
                let created = self.remember_remote_controls(RemoteCommand::SetShuffle);
                let remote = self.remote_mut().map(|state| {
                    state.shuffle = !state.shuffle;
                    state.shuffle
                });
                match remote {
                    Some(enabled) => {
                        if !self.send_remote_command(WorkKind::RemoteSetShuffle(enabled)) {
                            if let Some(state) = self.remote_mut() {
                                state.shuffle = !enabled;
                            }
                            if created {
                                self.confirm_remote_controls(RemoteCommand::SetShuffle);
                            }
                        }
                    }
                    None => self.shuffle = !self.shuffle,
                }
            }
            TapAction::ToggleRepeat => {
                let created = self.remember_remote_controls(RemoteCommand::SetRepeat);
                let remote = self.remote_mut().map(|state| {
                    let previous = state.repeat;
                    state.repeat = previous.toggled();
                    (previous, state.repeat)
                });
                match remote {
                    Some((previous, mode)) => {
                        if !self.send_remote_command(WorkKind::RemoteSetRepeat(mode)) {
                            // Restore the exact previous mode: the three-state
                            // cycle is not its own inverse.
                            if let Some(state) = self.remote_mut() {
                                state.repeat = previous;
                            }
                            if created {
                                self.confirm_remote_controls(RemoteCommand::SetRepeat);
                            }
                        }
                    }
                    None => self.repeat_mode = self.repeat_mode.toggled(),
                }
            }
            TapAction::VolumeDown => {
                let volume = self.remote().map_or(0, |state| {
                    state.volume_percent.saturating_sub(REMOTE_VOLUME_STEP)
                });
                self.send_remote_volume(volume);
            }
            TapAction::VolumeUp => {
                let volume = self.remote().map_or(100, |state| {
                    state
                        .volume_percent
                        .saturating_add(REMOTE_VOLUME_STEP)
                        .min(100)
                });
                self.send_remote_volume(volume);
            }
            TapAction::RefreshDevices => self.request_remote_state(),
            TapAction::TransferDevice(device_id) => {
                // Re-resolve by id: a refreshed list may have reordered rows.
                let device = self.remote().and_then(|state| {
                    state
                        .devices
                        .iter()
                        .find(|device| device.id == device_id)
                        .cloned()
                });
                if let Some(device) = device {
                    if !device.is_restricted {
                        self.send_remote_command(WorkKind::RemoteTransfer(device.id));
                    }
                }
            }
            TapAction::AccountAction => {
                if self.spotify.is_logged_in() {
                    // The account may change: results of the old session must
                    // never be applied afterwards (R-AUTH-7).
                    self.bump_session_gen();
                    self.clear_live_data();
                    match self.spotify.logout() {
                        Ok(()) => self.account_status = AccountStatus::LoggedOut,
                        Err(err) => {
                            // The in-memory session is gone; the durable
                            // sign-out marker keeps the leftover files from
                            // being reloaded on the next resume.
                            self.account_status =
                                AccountStatus::AuthError(format!("Log out incomplete: {err}"));
                        }
                    }
                } else if self.spotify.client_id().trim().is_empty() {
                    self.client_id_focused = true;
                    actions.push(PlatformAction::ShowSoftKeyboard);
                } else {
                    // The browser leaves the app: persist the client id first
                    // and never start a login whose client id is not saved.
                    self.persist_settings();
                    if let Some(err) = self.settings_error.clone() {
                        self.account_status = AccountStatus::AuthError(err);
                    } else {
                        match self.spotify.try_begin_oauth_url() {
                            Ok(url) => {
                                self.account_status = AccountStatus::AuthInProgress;
                                self.pending_login_state =
                                    self.spotify.pending_pkce().map(|pending| pending.state);
                                actions.push(PlatformAction::OpenBrowser(url));
                            }
                            Err(err) => {
                                self.account_status =
                                    AccountStatus::AuthError(auth_error_text(&err));
                            }
                        }
                    }
                }
            }
            TapAction::FocusClientId => {
                self.client_id_focused = true;
                actions.push(PlatformAction::ShowSoftKeyboard);
            }
            TapAction::Back => {
                if let Some(previous) = self.history.pop() {
                    self.screen = previous;
                    // Reload the restored screen: the detail slots are shared.
                    self.request_screen_data();
                }
            }
            TapAction::FocusSearch => {
                self.search_focused = true;
                actions.push(PlatformAction::ShowSoftKeyboard);
            }
            TapAction::ClearSearch => {
                self.search_query.clear();
                self.refilter_search();
                self.live_search = None;
                self.search_requested.clear();
                self.search_due = None;
            }
            TapAction::OpenAlbum(album_id) => self.set_screen(Screen::AlbumDetail(album_id)),
            TapAction::OpenArtist(artist_id) => self.set_screen(Screen::ArtistDetail(artist_id)),
            TapAction::OpenLivePlaylist { origin, index } => {
                if self.spotify.demo_mode() {
                    // Stale target from a previous live frame: never mix.
                    return actions;
                }
                let playlist = match origin {
                    PlaylistOrigin::Home => self.live_home.made_for_you.get(index).cloned(),
                    PlaylistOrigin::Search => self
                        .live_search
                        .as_ref()
                        .and_then(|results| results.playlists.get(index))
                        .cloned(),
                    PlaylistOrigin::Library => self.live_playlists.get(index).cloned(),
                };
                if let Some(playlist) = playlist {
                    self.open_live_playlist(playlist);
                }
            }
            TapAction::LivePlay(source, index) => {
                // Live rows only exist in live mode; a stale target must never
                // start the demo synth (Rule 1).
                if !self.spotify.demo_mode() {
                    if let Some(track) = self.live_track(source, index) {
                        self.remote_play_track(&track);
                    }
                }
            }
            TapAction::LiveLike(source, index) => {
                if self.spotify.demo_mode() {
                    return actions;
                }
                if let Some(track) = self.live_track(source, index) {
                    if !self.pending_likes.contains(&track.id) {
                        let previous = track.liked;
                        // Optimistic flip; the worker result confirms or reverts.
                        self.set_track_liked(&track.id, !previous);
                        self.pending_likes.insert(track.id.clone());
                        if !self.request_work(WorkKind::ToggleLike {
                            track_id: track.id.clone(),
                            currently_liked: previous,
                        }) {
                            // No result will arrive: revert the optimistic flip.
                            self.set_track_liked(&track.id, previous);
                            self.pending_likes.remove(&track.id);
                        }
                    }
                }
            }
            TapAction::NewPlaylist => {
                if self.spotify.is_logged_in() {
                    let name = format!("Spotifast Mix {}", self.live_playlists.len() + 1);
                    self.request_work(WorkKind::CreatePlaylist(name));
                } else {
                    self.live_status = Some("Sign in to create playlists".to_string());
                }
            }
            TapAction::AddTrackToPlaylist {
                playlist_id,
                track_uri,
            } => {
                let sent = self.request_work(WorkKind::AddTrackToPlaylist {
                    playlist_id,
                    track_uri,
                });
                if sent {
                    // Back to the screen that opened the picker (its data is
                    // still loaded; requesting it again would refetch).
                    if let Some(previous) = self.history.pop() {
                        self.screen = previous;
                    }
                }
            }
            TapAction::ChoosePlaylistFor(track_uri) => {
                if self.live_playlists.is_empty() {
                    // Home keeps its playlists in `live_home`; the picker
                    // needs the library's list, so load it on open.
                    self.request_work(WorkKind::LoadLibrary);
                }
                self.set_screen(Screen::AddToPlaylist(track_uri));
            }
            TapAction::LibraryFilter(filter) => self.library_filter = filter,
        }
        self.dirty = true;
        actions
    }

    fn refilter_search(&mut self) {
        let needle = self.search_query.to_ascii_lowercase();
        self.search_filtered.clear();
        // The synthetic demo library is searchable only in Demo mode; with it
        // off it must not be filtered or offered for playback.
        if needle.is_empty() || !self.spotify.demo_mode() {
            return;
        }
        for (index, track) in self.liked_tracks.iter().enumerate() {
            if contains_ignore_ascii_case(&track.title, &needle)
                || contains_ignore_ascii_case(&track.artist, &needle)
                || contains_ignore_ascii_case(&track.album, &needle)
            {
                self.search_filtered.push(index);
            }
        }
    }

    fn sync_now_playing_like(&mut self) {
        let Some(current) = self.now_playing.clone() else {
            return;
        };
        if let Some(row) = self.liked_tracks.iter().find(|t| t.id == current.id) {
            if let Some(np) = self.now_playing.as_mut() {
                np.liked = row.liked;
            }
        }
    }

    // -- playback ----------------------------------------------------------

    fn play_track(&mut self, track: Track) {
        // The only in-app audio source is the demo synth: never start it once
        // demo mode is off, even from a tap target laid out before the change.
        // Outside demo mode playback is remote control (Spotify Connect).
        if !self.spotify.demo_mode() {
            self.live_status = Some("Enable Demo mode for local playback".to_string());
            self.dirty = true;
            return;
        }
        let seed = seed_for(&track.id);
        let duration = track.duration_ms.max(1_000);
        self.audio.play_demo_synth(track.id.clone(), seed, duration);
        self.textures.demo_texture(seed_for(&track.album_id));
        self.now_playing = Some(track);
        self.dirty = true;
    }

    fn current_liked_position(&self) -> Option<usize> {
        let current = self.now_playing.as_ref()?;
        self.liked_tracks.iter().position(|t| t.id == current.id)
    }

    fn next_track(&mut self) {
        let count = self.liked_tracks.len();
        if count == 0 {
            return;
        }
        let next = match self.current_liked_position() {
            Some(position) => (position + 1) % count,
            None => 0,
        };
        if let Some(track) = self.liked_tracks.get(next).cloned() {
            self.play_track(track);
        }
    }

    fn prev_track(&mut self) {
        let count = self.liked_tracks.len();
        if count == 0 {
            return;
        }
        let previous = match self.current_liked_position() {
            Some(position) => (position + count - 1) % count,
            None => 0,
        };
        if let Some(track) = self.liked_tracks.get(previous).cloned() {
            self.play_track(track);
        }
    }

    // -- draw helpers ------------------------------------------------------

    fn set_clip(&mut self, rect: Rect) {
        self.clip = self
            .draw_list
            .push_clip(ClipRect::new(rect.x, rect.y, rect.w, rect.h));
    }

    fn full_rect(&self) -> Rect {
        Rect::new(0.0, 0.0, self.vw(), self.vh())
    }

    fn rect(&mut self, rect: Rect, color: u32, radius: f32) {
        let clip = self.clip;
        self.draw_list.push(
            DrawCmd::solid_rect(rect.x, rect.y, rect.w, rect.h, radius, color).with_clip(clip),
        );
    }

    fn gradient(&mut self, rect: Rect, color0: u32, color1: u32, radius: f32) {
        let clip = self.clip;
        self.draw_list.push(
            DrawCmd::gradient_rect(rect.x, rect.y, rect.w, rect.h, radius, color0, color1)
                .with_clip(clip),
        );
    }

    fn circle_center(&mut self, cx: f32, cy: f32, diameter: f32, color: u32) {
        let clip = self.clip;
        self.draw_list.push(
            DrawCmd::circle(cx - diameter * 0.5, cy - diameter * 0.5, diameter, color)
                .with_clip(clip),
        );
    }

    fn icon(&mut self, kind: DrawKind, rect: Rect, color: u32) {
        let clip = self.clip;
        self.draw_list
            .push(DrawCmd::icon(kind, rect.x, rect.y, rect.w, rect.h, color).with_clip(clip));
    }

    fn art(&mut self, texture_id: u32, rect: Rect, radius: f32) {
        let clip = self.clip;
        self.draw_list.push(
            DrawCmd::textured_rect(
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                radius,
                texture_id,
                (0.0, 0.0, 1.0, 1.0),
                COLOR_TEXT,
            )
            .with_clip(clip),
        );
    }

    fn text(&mut self, x: f32, y: f32, text: &str, scale: f32, color: u32) {
        font::push_text(&mut self.draw_list, x, y, text, scale, color, 0.0);
    }

    fn text_max(&mut self, x: f32, y: f32, text: &str, scale: f32, color: u32, max_w: f32) {
        font::push_text(&mut self.draw_list, x, y, text, scale, color, max_w);
    }

    fn text_bold(&mut self, x: f32, y: f32, text: &str, scale: f32, color: u32) {
        font::push_text_bold(&mut self.draw_list, x, y, text, scale, color, 0.0);
    }

    fn text_max_bold(&mut self, x: f32, y: f32, text: &str, scale: f32, color: u32, max_w: f32) {
        font::push_text_bold(&mut self.draw_list, x, y, text, scale, color, max_w);
    }

    fn text_center_bold(&mut self, cx: f32, y: f32, text: &str, scale: f32, color: u32) {
        let width = font::measure_text_bold(text, scale);
        self.text_bold(cx - width * 0.5, y, text, scale, color);
    }

    fn text_center(&mut self, cx: f32, y: f32, text: &str, scale: f32, color: u32) {
        let width = font::measure_text(text, scale);
        self.text(cx - width * 0.5, y, text, scale, color);
    }

    fn tap(&mut self, rect: Rect, action: TapAction) {
        self.tap_targets.push(TapTarget { rect, action });
    }

    // -- frame assembly ----------------------------------------------------

    fn build_ui(&mut self) {
        self.tap_targets.clear();
        self.visible_rows = 0;
        self.draw_list.reset(self.width, self.height);
        self.draw_list.clear_color = COLOR_BG;
        self.clip = 0;
        let content = self.content_rect();
        self.set_clip(content);
        let screen = self.screen.clone();
        match screen {
            Screen::Home => self.draw_home(),
            Screen::Search => self.draw_search(),
            Screen::Library => self.draw_library(),
            Screen::PlaylistDetail(index) => self.draw_playlist_detail(index),
            Screen::NowPlaying => self.draw_now_playing(),
            Screen::Settings => self.draw_settings(),
            Screen::AlbumDetail(album_id) => self.draw_album_detail(&album_id),
            Screen::ArtistDetail(artist_id) => self.draw_artist_detail(&artist_id),
            Screen::AddToPlaylist(track_uri) => self.draw_add_to_playlist(&track_uri),
        }
        // Chrome draws unclipped (new append-only clip = full viewport).
        let full = self.full_rect();
        self.set_clip(full);
        self.draw_live_notice();
        self.draw_header();
        if self.screen != Screen::NowPlaying {
            self.draw_mini_player();
            self.draw_tab_bar();
        }
        if self.spotify.show_perf_hud() {
            self.draw_perf_hud();
        }
    }

    /// Fixed one-line feedback for live actions, above the tab bar.
    fn draw_live_notice(&mut self) {
        if self.spotify.demo_mode() {
            return;
        }
        let Some(status) = self.live_status.clone() else {
            return;
        };
        let insets = self.effective_insets();
        let width = (self.vw() - insets.left - insets.right - PAD * 2.0).max(0.0);
        let (first, second) = wrap_notice(&status, width - 24.0);
        let notice_h = if second.is_empty() { 40.0 } else { 56.0 };
        let notice = Rect::new(
            PAD + insets.left,
            self.vh() - insets.bottom - self.tab_height() - self.mini_height() - notice_h - 12.0,
            width,
            notice_h,
        );
        self.rect(notice, 0xE624_2424, 10.0);
        self.text_max(
            notice.x + 12.0,
            notice.y + 12.0,
            &first,
            1.0,
            COLOR_TEXT_DIM,
            notice.w - 24.0,
        );
        if !second.is_empty() {
            self.text_max(
                notice.x + 12.0,
                notice.y + 31.0,
                &second,
                1.0,
                COLOR_TEXT_DIM,
                notice.w - 24.0,
            );
        }
    }

    /// Converts logical layout units to physical surface pixels in one pass.
    fn scale_to_physical(&mut self) {
        let dpi = self.dpi;
        if (dpi - 1.0).abs() < f32::EPSILON {
            return;
        }
        for cmd in &mut self.draw_list.cmds {
            cmd.x *= dpi;
            cmd.y *= dpi;
            cmd.w *= dpi;
            cmd.h *= dpi;
            cmd.radius *= dpi;
        }
        for clip in &mut self.draw_list.clips {
            clip.x *= dpi;
            clip.y *= dpi;
            clip.w *= dpi;
            clip.h *= dpi;
        }
    }

    // -- chrome ------------------------------------------------------------

    fn draw_header(&mut self) {
        let insets = self.effective_insets();
        let width = self.vw();
        self.gradient(
            Rect::new(0.0, 0.0, width, HEADER_H + insets.top),
            0xFF18_1818,
            COLOR_BG,
            0.0,
        );
        let back = !matches!(
            &self.screen,
            Screen::Home | Screen::Search | Screen::Library | Screen::Settings
        );
        if back {
            let button = Rect::new(8.0 + insets.left, 12.0 + insets.top, 32.0, 32.0);
            self.icon(DrawKind::IconBack, button, COLOR_TEXT);
            self.tap(button, TapAction::Back);
        }
        let title = match &self.screen {
            Screen::Home => "Spotifast".to_string(),
            Screen::Search => "Search".to_string(),
            Screen::Library => "Your Library".to_string(),
            Screen::PlaylistDetail(index) => self
                .detail_playlist(*index)
                .map_or_else(|| "Playlist".to_string(), |playlist| playlist.name.clone()),
            Screen::NowPlaying => "Now Playing".to_string(),
            Screen::Settings => "Settings".to_string(),
            Screen::AlbumDetail(_) => "Album".to_string(),
            Screen::ArtistDetail(_) => "Artist".to_string(),
            Screen::AddToPlaylist(_) => "Add to playlist".to_string(),
        };
        let title_x = if back { 48.0 } else { PAD } + insets.left;
        self.text_bold(title_x, 18.0 + insets.top, &title, 1.9, COLOR_TEXT);
        if self.spotify.demo_mode() {
            let badge = Rect::new(
                title_x + font::measure_text_bold(&title, 1.9) + 10.0,
                17.0 + insets.top,
                50.0,
                21.0,
            );
            self.rect(badge, COLOR_DEMO_BADGE, 6.0);
            self.text_center_bold(badge.center().0, badge.y + 4.0, "DEMO", 1.0, 0xFF00_0000);
        }
        if matches!(&self.screen, Screen::Home) {
            let gear = Rect::new(width - 44.0 - insets.right, 12.0 + insets.top, 28.0, 28.0);
            self.icon(DrawKind::IconSettings, gear, COLOR_TEXT_DIM);
            self.tap(gear, TapAction::Tab(Screen::Settings));
        }
    }

    fn draw_tab_bar(&mut self) {
        let insets = self.effective_insets();
        let width = self.vw();
        let top = self.vh() - insets.bottom - TAB_H;
        self.rect(
            Rect::new(0.0, top, width, TAB_H + insets.bottom),
            TAB_BAR_BG,
            0.0,
        );
        self.rect(Rect::new(0.0, top, width, 1.0), COLOR_DIVIDER, 0.0);
        let tabs = [
            (Screen::Home, DrawKind::IconHome, "Home"),
            (Screen::Search, DrawKind::IconSearch, "Search"),
            (Screen::Library, DrawKind::IconLibrary, "Library"),
            (Screen::NowPlaying, DrawKind::IconPlay, "Playing"),
            (Screen::Settings, DrawKind::IconSettings, "Settings"),
        ];
        let usable = (width - insets.left - insets.right).max(0.0);
        let cell = usable / tabs.len() as f32;
        for (index, (screen, icon, label)) in tabs.iter().enumerate() {
            let x = insets.left + index as f32 * cell;
            let active = self.screen == *screen;
            let color = if active {
                COLOR_ACCENT
            } else {
                COLOR_TEXT_FAINT
            };
            let icon_rect = Rect::new(x + cell * 0.5 - 11.0, top + 9.0, 22.0, 22.0);
            self.icon(*icon, icon_rect, color);
            self.text_center(x + cell * 0.5, top + 35.0, label, 1.0, color);
            self.tap(
                Rect::new(x, top, cell, TAB_H),
                TapAction::Tab(screen.clone()),
            );
        }
    }

    fn draw_mini_player(&mut self) {
        let Some(track) = self.current_track() else {
            return;
        };
        let insets = self.effective_insets();
        let width = self.vw();
        let usable = (width - insets.left - insets.right).max(0.0);
        let top = self.vh() - insets.bottom - TAB_H - MINI_H;
        self.rect(Rect::new(0.0, top, width, MINI_H), MINI_BG, 0.0);
        let position = self.playback_position_ms();
        let duration = self.playback_duration_ms();
        let progress = if duration > 0 {
            (position as f32 / duration as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.rect(
            Rect::new(insets.left, top, usable * progress, 2.0),
            COLOR_ACCENT,
            0.0,
        );
        let art = Rect::new(10.0 + insets.left, top + 9.0, 40.0, 40.0);
        self.track_art(&track, art, 6.0);
        let text_x = art.right() + 10.0;
        let text_w = (width - insets.right - text_x - 92.0).max(0.0);
        self.text_max_bold(text_x, top + 12.0, &track.title, 1.2, COLOR_TEXT, text_w);
        // Live mode is remote control of another device: say so instead of
        // implying the app plays this track itself (Rule 1).
        let subtitle = match &self.playback_mode {
            PlaybackMode::DemoSynth => track.artist.clone(),
            PlaybackMode::Remote(_) => self.remote_device_label(),
        };
        self.text_max(text_x, top + 29.0, &subtitle, 1.0, COLOR_TEXT_DIM, text_w);
        let play = Rect::new(width - insets.right - 66.0, top + 17.0, 24.0, 24.0);
        let pause_kind = if self.playback_is_playing() {
            DrawKind::IconPause
        } else {
            DrawKind::IconPlay
        };
        self.icon(pause_kind, play, COLOR_TEXT);
        self.tap(play, TapAction::PlayPause);
        let next = Rect::new(width - insets.right - 34.0, top + 17.0, 24.0, 24.0);
        self.icon(DrawKind::IconNext, next, COLOR_TEXT);
        self.tap(next, TapAction::NextTrack);
        let info = Rect::new(insets.left, top, (usable - 92.0).max(0.0), MINI_H);
        self.tap(info, TapAction::Tab(Screen::NowPlaying));
    }

    // -- shared list pieces ------------------------------------------------

    fn rect_visible(&self, rect: Rect) -> bool {
        rect.intersects(&self.content_rect())
    }

    /// Renders one song row: body tap plus optional heart, add-to-playlist
    /// button and an artist-page target on the artist line.
    fn song_row(&mut self, track: &Track, position: Option<usize>, y: f32, actions: RowActions) {
        let width = self.vw();
        let row = Rect::new(PAD, y, width - PAD * 2.0, ROW_H - 4.0);
        let is_current = self
            .current_track()
            .is_some_and(|current| current.id == track.id);
        if is_current {
            self.rect(row, 0x1A1D_B954, 8.0);
        }
        let art = Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0);
        self.track_art(track, art, 6.0);
        let text_x = art.right() + 10.0;
        let buttons = u32::from(actions.like.is_some()) + u32::from(actions.add.is_some());
        let reserved = if buttons > 0 {
            buttons as f32 * 30.0 + 8.0
        } else if position.is_some() {
            36.0
        } else {
            8.0
        };
        let text_w = (row.right() - text_x - reserved).max(24.0);
        self.text_max_bold(
            text_x,
            row.y + 9.0,
            &track.title,
            1.3,
            if is_current { COLOR_ACCENT } else { COLOR_TEXT },
            text_w,
        );
        self.text_max(
            text_x,
            row.y + 28.0,
            &track.artist,
            1.0,
            COLOR_TEXT_DIM,
            text_w,
        );
        let artist_rect = Rect::new(text_x, row.y + 28.0, text_w, 18.0);
        if buttons == 0 {
            if let Some(number) = position {
                let index = format!("{}", number + 1);
                self.text_center(
                    row.right() - 26.0,
                    row.y + 18.0,
                    &index,
                    1.0,
                    COLOR_TEXT_FAINT,
                );
            }
        }
        // Row body first: the button targets below are added later and win
        // the reverse hit test where they overlap the row.
        self.tap(row, actions.play);
        let mut button_x = row.right() - 6.0;
        if let Some(like) = actions.like {
            let heart = Rect::new(button_x - 22.0, row.y + 12.0, 22.0, 22.0);
            let (kind, color) = if track.liked {
                (DrawKind::IconHeartFilled, COLOR_ACCENT)
            } else {
                (DrawKind::IconHeart, COLOR_TEXT_FAINT)
            };
            self.icon(kind, heart, color);
            self.tap(heart, like);
            button_x -= 30.0;
        }
        if let Some(add) = actions.add {
            let button = Rect::new(button_x - 22.0, row.y + 12.0, 22.0, 22.0);
            let center = button.center();
            self.circle_center(center.0, center.1, 20.0, 0x2233_3333);
            self.text_center(center.0, button.y + 3.0, "+", 1.4, COLOR_TEXT_DIM);
            self.tap(button, add);
        }
        if let Some(artist) = actions.artist {
            self.tap(artist_rect, artist);
        }
    }

    /// Album art of one track: procedural in Demo mode, decoded CDN artwork
    /// (or a neutral placeholder) for a live account. Never mixed (Rule 1).
    fn track_art(&mut self, track: &Track, rect: Rect, radius: f32) {
        if self.spotify.demo_mode() {
            let texture = self.textures.demo_texture(seed_for(&track.album_id));
            self.art(texture, rect, radius);
        } else {
            self.artwork_for(track.artwork_url.as_deref(), rect, radius);
        }
    }

    /// Live artwork tile by URL with in-flight dedupe and a neutral placeholder.
    fn artwork_for(&mut self, url: Option<&str>, rect: Rect, radius: f32) {
        let Some(url) = url else {
            self.placeholder_art(rect, radius);
            return;
        };
        if let Some(texture) = self.textures.live_texture(url) {
            self.art(texture, rect, radius);
            return;
        }
        self.placeholder_art(rect, radius);
        if self.textures.wants_artwork(url)
            && !self.request_work(WorkKind::FetchArtwork(url.to_string()))
        {
            // The URL is claimed as in flight: release it so a later session
            // can retry instead of showing a placeholder forever.
            self.textures.artwork_failed(url);
        }
    }

    /// Neutral dark tile shown while live artwork loads (never demo art).
    fn placeholder_art(&mut self, rect: Rect, radius: f32) {
        self.rect(rect, COLOR_CARD, radius);
        let icon = Rect::new(
            rect.x + rect.w * 0.28,
            rect.y + rect.h * 0.28,
            rect.w * 0.44,
            rect.h * 0.44,
        );
        self.icon(DrawKind::IconLibrary, icon, COLOR_TEXT_FAINT);
    }

    /// Emits a virtualized slice of rows for `count` items starting at `top`.
    ///
    /// Returns the `(first, last)` row range that was laid out.
    fn visible_range(&self, top: f32, count: usize) -> (usize, usize) {
        if count == 0 {
            return (0, 0);
        }
        let content = self.content_rect();
        let start = ((content.y - top) / ROW_H).floor().max(0.0) as usize;
        let end = ((content.bottom() - top) / ROW_H).ceil().max(0.0) as usize + 1;
        let start = start.saturating_sub(1).min(count);
        let end = (end + 1).min(count);
        (start, end.max(start))
    }

    // -- screens -----------------------------------------------------------

    /// Honest empty state for live screens without a signed-in account.
    ///
    /// Without Web API data there is nothing truthful to show: demo tracks
    /// must never masquerade as the user's library.
    fn draw_content_placeholder(&mut self) {
        self.draw_empty_state(
            "Sign in to Spotify",
            "Sign in under Settings or enable Demo mode",
        );
    }

    /// Centered empty state with a Settings shortcut.
    fn draw_empty_state(&mut self, title: &str, subtitle: &str) {
        let content = self.content_rect();
        let cx = self.vw() * 0.5;
        let mut y = content.y + content.h * 0.30;
        self.icon(
            DrawKind::IconLibrary,
            Rect::new(cx - 18.0, y, 36.0, 36.0),
            COLOR_TEXT_FAINT,
        );
        y += 52.0;
        self.text_center_bold(cx, y, title, 1.8, COLOR_TEXT);
        y += 28.0;
        self.text_center(cx, y, subtitle, 1.1, COLOR_TEXT_DIM);
        let button = Rect::new(cx - 90.0, y + 24.0, 180.0, 40.0);
        self.rect(button, COLOR_ACCENT, 20.0);
        self.text_center_bold(cx, button.y + 12.0, "Open Settings", 1.2, 0xFF00_0000);
        self.tap(button, TapAction::Tab(Screen::Settings));
    }

    fn draw_home(&mut self) {
        if !self.spotify.demo_mode() {
            self.draw_live_home();
            return;
        }
        let content = self.content_rect();
        let offset = self.scroll[0].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 12.0 - offset;
        let greeting = self.home.greeting.clone();
        self.text_bold(x, y, &greeting, 2.2, COLOR_TEXT);
        y += 38.0;

        let hero = Rect::new(x, y, width, 128.0);
        if self.rect_visible(hero) {
            self.gradient(hero, 0xFF1D_B954, 0xFF0C_3A1D, 16.0);
            let texture = self.textures.demo_texture(seed_for("hero-discover"));
            self.art(
                texture,
                Rect::new(hero.right() - 112.0, y + 14.0, 100.0, 100.0),
                10.0,
            );
            self.text_bold(x + 16.0, y + 22.0, "Discover Weekly", 1.9, COLOR_TEXT);
            self.text(x + 16.0, y + 50.0, "Your weekly mixtape", 1.0, 0xCCFF_FFFF);
            self.text(x + 16.0, y + 88.0, "Tap to open", 1.0, 0xAAFF_FFFF);
            self.tap(hero, TapAction::OpenPlaylist(6));
        }
        y += 128.0 + 20.0;

        self.text_bold(x, y, "Made for you", 1.8, COLOR_TEXT);
        y += 26.0;
        let tile_w = (width - 10.0) * 0.5;
        for index in 0..6 {
            let col = index % 2;
            let row = index / 2;
            let tile = Rect::new(
                x + col as f32 * (tile_w + 10.0),
                y + row as f32 * 66.0,
                tile_w,
                56.0,
            );
            if !self.rect_visible(tile) {
                continue;
            }
            let Some(playlist) = self.playlists.get(index) else {
                continue;
            };
            let (name, seed) = (playlist.name.clone(), seed_for(&playlist.id));
            self.rect(tile, COLOR_CARD, 10.0);
            let texture = self.textures.demo_texture(seed);
            self.art(
                texture,
                Rect::new(tile.x + 4.0, tile.y + 4.0, 48.0, 48.0),
                6.0,
            );
            self.text_max_bold(
                tile.x + 58.0,
                tile.y + 21.0,
                &name,
                1.05,
                COLOR_TEXT,
                tile_w - 64.0,
            );
            self.tap(tile, TapAction::OpenPlaylist(index));
        }
        y += 3.0 * 66.0 + 14.0;

        self.text_bold(x, y, "Recently played", 1.8, COLOR_TEXT);
        y += 26.0;
        for index in 0..4 {
            let row = Rect::new(x, y + index as f32 * ROW_H, width, ROW_H - 4.0);
            if !self.rect_visible(row) {
                continue;
            }
            let Some(track) = self.home.recently_played.get(index).cloned() else {
                continue;
            };
            self.song_row(
                &track,
                None,
                row.y,
                RowActions::play(TapAction::PlayHome(index)),
            );
        }
        y += 4.0 * ROW_H + 14.0;

        self.text_bold(x, y, "New releases", 1.8, COLOR_TEXT);
        y += 26.0;
        let release_w = (width - 30.0) / 4.0;
        for index in 0..4 {
            let tile = Rect::new(
                x + index as f32 * (release_w + 10.0),
                y,
                release_w,
                release_w + 26.0,
            );
            if !self.rect_visible(tile) {
                continue;
            }
            let (name, seed) = self
                .home
                .new_releases
                .get(index)
                .map(|album| (album.name.clone(), seed_for(&album.id)))
                .unwrap_or_else(|| ("Album".to_string(), index as u32));
            let texture = self.textures.demo_texture(seed);
            self.art(
                texture,
                Rect::new(tile.x, tile.y, release_w, release_w),
                8.0,
            );
            self.text_max(
                tile.x,
                tile.y + release_w + 4.0,
                &name,
                1.0,
                COLOR_TEXT_DIM,
                release_w,
            );
            let playlist_index = index % self.playlists.len().max(1);
            self.tap(tile, TapAction::OpenPlaylist(playlist_index));
        }
    }

    fn draw_library(&mut self) {
        if !self.spotify.demo_mode() {
            self.draw_live_library();
            return;
        }
        let content = self.content_rect();
        let offset = self.scroll[2].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let top = content.y + 8.0 - offset;
        if top + LIB_BANNER_H > content.y && top < content.bottom() {
            let banner = Rect::new(x, top, width, 88.0);
            self.gradient(banner, 0xFF4B7BE5, 0xFF2B3E8C, 14.0);
            self.icon(
                DrawKind::IconHeartFilled,
                Rect::new(banner.x + 18.0, banner.y + 26.0, 36.0, 36.0),
                COLOR_TEXT,
            );
            self.text_bold(
                banner.x + 68.0,
                banner.y + 20.0,
                "Liked Songs",
                1.8,
                COLOR_TEXT,
            );
            let count = format!("{} tracks", self.liked_tracks.len());
            self.text(banner.x + 68.0, banner.y + 48.0, &count, 1.0, 0xCCFF_FFFF);
        }

        let list_top = content.y + LIB_BANNER_H - offset;
        let (first, last) = self.visible_range(list_top, self.liked_tracks.len());
        for index in first..last {
            let y = list_top + index as f32 * ROW_H;
            if y + ROW_H < content.y || y > content.bottom() {
                continue;
            }
            let track = self.liked_tracks[index].clone();
            self.song_row(
                &track,
                Some(index),
                y,
                RowActions::play(TapAction::PlayLiked(index))
                    .with_like(TapAction::ToggleLikeRow(index)),
            );
            self.visible_rows += 1;
        }
    }

    fn draw_search(&mut self) {
        let content = self.content_rect();
        let offset = self.scroll[1].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 8.0 - offset;

        self.draw_search_field(x, y, width);
        y += SEARCH_FIELD_H + 12.0;

        if !self.spotify.demo_mode() {
            self.draw_live_search();
            return;
        }

        if self.search_query.is_empty() {
            self.text_bold(x, y, "Browse all", 1.8, COLOR_TEXT);
            y += 26.0;
            let tile_w = (width - 10.0) * 0.5;
            let palette = [
                0xFFE0_507A,
                0xFF18_B7A0,
                0xFFE9_A23B,
                0xFF5C_7CE0,
                0xFF9B_6BE0,
                0xFF1D_B954,
            ];
            let labels = ["Pop", "Chill", "Focus", "Indie", "Jazz", "Fresh"];
            for index in 0..6 {
                let col = index % 2;
                let row = index / 2;
                let tile = Rect::new(
                    x + col as f32 * (tile_w + 10.0),
                    y + row as f32 * 84.0,
                    tile_w,
                    74.0,
                );
                self.gradient(
                    tile,
                    palette[index],
                    lerp_color(palette[index], 0xFF00_0000, 0.45),
                    10.0,
                );
                self.text_bold(tile.x + 12.0, tile.y + 12.0, labels[index], 1.6, COLOR_TEXT);
                self.tap(tile, TapAction::Tab(Screen::Library));
            }
        } else if self.search_filtered.is_empty() {
            self.text(x, y + 20.0, "No results found", 1.4, COLOR_TEXT_DIM);
        } else {
            let count = format!("{} results", self.search_filtered.len());
            self.text(x, y, &count, 1.0, COLOR_TEXT_FAINT);
            y += 18.0;
            let list_top = y;
            let (first, last) = self.visible_range(list_top, self.search_filtered.len());
            for position in first..last {
                let Some(&track_index) = self.search_filtered.get(position) else {
                    continue;
                };
                let row_y = list_top + position as f32 * ROW_H;
                if row_y + ROW_H < content.y || row_y > content.bottom() {
                    continue;
                }
                let track = self.liked_tracks[track_index].clone();
                self.song_row(
                    &track,
                    None,
                    row_y,
                    RowActions::play(TapAction::PlayLiked(track_index))
                        .with_like(TapAction::ToggleLikeRow(track_index)),
                );
                self.visible_rows += 1;
            }
        }
    }

    fn draw_playlist_detail(&mut self, index: usize) {
        if !self.spotify.demo_mode() {
            self.draw_live_playlist_detail(index);
            return;
        }
        let Some(playlist) = self.detail_playlist(index) else {
            return;
        };
        let (name, description, owner, count, seed, tracks) = (
            playlist.name.clone(),
            playlist.description.clone(),
            playlist.owner.clone(),
            playlist.track_count as usize,
            seed_for(&playlist.id),
            playlist.tracks.clone(),
        );
        let content = self.content_rect();
        let offset = self.scroll[3].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let top = content.y + 12.0 - offset;

        if top + 130.0 > content.y && top < content.bottom() {
            let texture = self.textures.demo_texture(seed);
            self.art(texture, Rect::new(x, top, 110.0, 110.0), 12.0);
            self.text_max_bold(x + 122.0, top + 8.0, &name, 1.9, COLOR_TEXT, width - 122.0);
            self.text_max(
                x + 122.0,
                top + 38.0,
                &description,
                1.0,
                COLOR_TEXT_DIM,
                width - 122.0,
            );
            let meta = format!("{} · {count} songs", owner);
            self.text_max(
                x + 122.0,
                top + 82.0,
                &meta,
                1.0,
                COLOR_TEXT_FAINT,
                width - 122.0,
            );
        }

        let play_y = content.y + 132.0 - offset;
        let play_button = Rect::new(x, play_y, 112.0, 40.0);
        if self.rect_visible(play_button) {
            self.rect(play_button, COLOR_ACCENT, 20.0);
            self.icon(
                DrawKind::IconPlay,
                Rect::new(play_button.x + 12.0, play_button.y + 10.0, 20.0, 20.0),
                0xFF00_0000,
            );
            self.text_bold(
                play_button.x + 40.0,
                play_button.y + 12.0,
                "Play",
                1.2,
                0xFF00_0000,
            );
            self.tap(play_button, TapAction::PlayPlaylist(index, 0));
        }

        let list_top = content.y + 188.0 - offset;
        let (first, last) = self.visible_range(list_top, tracks.len());
        for (position, track) in tracks.iter().enumerate().take(last).skip(first) {
            let y = list_top + position as f32 * ROW_H;
            if y + ROW_H < content.y || y > content.bottom() {
                continue;
            }
            let track = track.clone();
            self.song_row(
                &track,
                Some(position),
                y,
                RowActions::play(TapAction::PlayPlaylist(index, position)),
            );
            self.visible_rows += 1;
        }
    }

    // -- live screens ------------------------------------------------------

    /// Small centered hint without a navigation button (loading states).
    fn draw_hint(&mut self, title: &str, subtitle: &str) {
        let content = self.content_rect();
        let cx = self.vw() * 0.5;
        let mut y = content.y + content.h * 0.30;
        self.text_center_bold(cx, y, title, 1.8, COLOR_TEXT);
        y += 28.0;
        self.text_center(cx, y, subtitle, 1.1, COLOR_TEXT_DIM);
    }

    fn artist_action(&self, artist_id: &str) -> Option<TapAction> {
        (!artist_id.is_empty()).then(|| TapAction::OpenArtist(artist_id.to_string()))
    }

    fn draw_live_home(&mut self) {
        if !self.spotify.is_logged_in() {
            self.draw_content_placeholder();
            return;
        }
        let content = self.content_rect();
        let offset = self.scroll[0].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 12.0 - offset;

        let greeting = if self.live_home.greeting.is_empty() {
            "Your music".to_string()
        } else {
            self.live_home.greeting.clone()
        };
        self.text_bold(x, y, &greeting, 2.2, COLOR_TEXT);
        y += 38.0;

        self.text_bold(x, y, "Recently played", 1.8, COLOR_TEXT);
        y += 26.0;
        let recent = self.live_home.recently_played.len().min(HOME_RECENT_MAX);
        for index in 0..recent {
            let row_y = y + index as f32 * ROW_H;
            if row_y + ROW_H < content.y || row_y > content.bottom() {
                continue;
            }
            let Some(track) = self.live_home.recently_played.get(index).cloned() else {
                continue;
            };
            let mut actions = RowActions::play(TapAction::LivePlay(LiveSource::HomeRecent, index));
            if let Some(artist) = self.artist_action(&track.artist_id) {
                actions = actions.with_artist(artist);
            }
            self.song_row(&track, None, row_y, actions);
            self.visible_rows += 1;
        }
        y += recent as f32 * ROW_H + 14.0;

        self.text_bold(x, y, "Your playlists", 1.8, COLOR_TEXT);
        y += 26.0;
        let playlists = self.live_home.made_for_you.len().min(HOME_PLAYLIST_MAX);
        let tile_w = (width - 10.0) * 0.5;
        for index in 0..playlists {
            let tile = Rect::new(
                x + (index % 2) as f32 * (tile_w + 10.0),
                y + (index / 2) as f32 * 66.0,
                tile_w,
                56.0,
            );
            if !self.rect_visible(tile) {
                continue;
            }
            let Some((name, artwork)) = self
                .live_home
                .made_for_you
                .get(index)
                .map(|playlist| (playlist.name.clone(), playlist.artwork_url.clone()))
            else {
                continue;
            };
            self.rect(tile, COLOR_CARD, 10.0);
            self.artwork_for(
                artwork.as_deref(),
                Rect::new(tile.x + 4.0, tile.y + 4.0, 48.0, 48.0),
                6.0,
            );
            self.text_max_bold(
                tile.x + 58.0,
                tile.y + 21.0,
                &name,
                1.05,
                COLOR_TEXT,
                tile_w - 64.0,
            );
            self.tap(
                tile,
                TapAction::OpenLivePlaylist {
                    origin: PlaylistOrigin::Home,
                    index,
                },
            );
        }
        y += playlists.div_ceil(2) as f32 * 66.0 + 14.0;

        self.text_bold(x, y, "Saved albums", 1.8, COLOR_TEXT);
        y += 26.0;
        let albums = self.live_home.new_releases.len().min(HOME_ALBUM_MAX);
        let release_w = (width - 30.0) / 4.0;
        for index in 0..albums {
            let tile = Rect::new(
                x + (index % 4) as f32 * (release_w + 10.0),
                y + (index / 4) as f32 * (release_w + 26.0),
                release_w,
                release_w + 26.0,
            );
            if !self.rect_visible(tile) {
                continue;
            }
            let Some((name, id, artwork)) = self.live_home.new_releases.get(index).map(|album| {
                (
                    album.name.clone(),
                    album.id.clone(),
                    album.artwork_url.clone(),
                )
            }) else {
                continue;
            };
            self.artwork_for(
                artwork.as_deref(),
                Rect::new(tile.x, tile.y, release_w, release_w),
                8.0,
            );
            self.text_max(
                tile.x,
                tile.y + release_w + 4.0,
                &name,
                1.0,
                COLOR_TEXT_DIM,
                release_w,
            );
            self.tap(tile, TapAction::OpenAlbum(id));
        }
    }

    fn draw_live_library(&mut self) {
        if !self.spotify.is_logged_in() {
            self.draw_content_placeholder();
            return;
        }
        let content = self.content_rect();
        let offset = self.scroll[2].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 8.0 - offset;

        let pills = [
            ("Liked", LibraryFilter::Liked),
            ("Playlists", LibraryFilter::Playlists),
            ("Albums", LibraryFilter::Albums),
        ];
        let mut pill_x = x;
        for (label, filter) in pills {
            let pill_w = font::measure_text_bold(label, 1.1) + 28.0;
            let pill = Rect::new(pill_x, y, pill_w, 32.0);
            let active = self.library_filter == filter;
            self.rect(pill, if active { COLOR_ACCENT } else { COLOR_CARD }, 16.0);
            self.text_bold(
                pill_x + 14.0,
                y + 9.0,
                label,
                1.1,
                if active { 0xFF00_0000 } else { COLOR_TEXT },
            );
            self.tap(pill, TapAction::LibraryFilter(filter));
            pill_x += pill_w + 8.0;
        }
        y += 44.0;

        let button = Rect::new(x, y, 150.0, 36.0);
        self.rect(button, COLOR_CARD, 18.0);
        self.text_bold(x + 14.0, y + 10.0, "+ New Playlist", 1.1, COLOR_ACCENT);
        self.tap(button, TapAction::NewPlaylist);
        y += 48.0;

        let list_top = y;
        match self.library_filter {
            LibraryFilter::Liked => {
                let (first, last) = self.visible_range(list_top, self.live_liked_tracks.len());
                for index in first..last {
                    let row_y = list_top + index as f32 * ROW_H;
                    if row_y + ROW_H < content.y || row_y > content.bottom() {
                        continue;
                    }
                    let Some(track) = self.live_liked_tracks.get(index).cloned() else {
                        continue;
                    };
                    let mut actions =
                        RowActions::play(TapAction::LivePlay(LiveSource::LibraryLiked, index))
                            .with_like(TapAction::LiveLike(LiveSource::LibraryLiked, index));
                    if let Some(artist) = self.artist_action(&track.artist_id) {
                        actions = actions.with_artist(artist);
                    }
                    self.song_row(&track, Some(index), row_y, actions);
                    self.visible_rows += 1;
                }
            }
            LibraryFilter::Playlists => {
                let (first, last) = self.visible_range(list_top, self.live_playlists.len());
                for index in first..last {
                    let row_y = list_top + index as f32 * ROW_H;
                    if row_y + ROW_H < content.y || row_y > content.bottom() {
                        continue;
                    }
                    let Some((name, owner, count, artwork)) =
                        self.live_playlists.get(index).map(|playlist| {
                            (
                                playlist.name.clone(),
                                playlist.owner.clone(),
                                playlist.track_count,
                                playlist.artwork_url.clone(),
                            )
                        })
                    else {
                        continue;
                    };
                    let row = Rect::new(x, row_y, width, ROW_H - 4.0);
                    self.artwork_for(
                        artwork.as_deref(),
                        Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0),
                        6.0,
                    );
                    self.text_max_bold(
                        row.x + 52.0,
                        row.y + 9.0,
                        &name,
                        1.3,
                        COLOR_TEXT,
                        row.w - 60.0,
                    );
                    let meta = format!("{owner} · {count} songs");
                    self.text_max(
                        row.x + 52.0,
                        row.y + 28.0,
                        &meta,
                        1.0,
                        COLOR_TEXT_DIM,
                        row.w - 60.0,
                    );
                    self.tap(
                        row,
                        TapAction::OpenLivePlaylist {
                            origin: PlaylistOrigin::Library,
                            index,
                        },
                    );
                    self.visible_rows += 1;
                }
            }
            LibraryFilter::Albums => {
                let (first, last) = self.visible_range(list_top, self.live_albums.len());
                for index in first..last {
                    let row_y = list_top + index as f32 * ROW_H;
                    if row_y + ROW_H < content.y || row_y > content.bottom() {
                        continue;
                    }
                    let Some((name, artist, id, artwork)) =
                        self.live_albums.get(index).map(|album| {
                            (
                                album.name.clone(),
                                album.artist.clone(),
                                album.id.clone(),
                                album.artwork_url.clone(),
                            )
                        })
                    else {
                        continue;
                    };
                    let row = Rect::new(x, row_y, width, ROW_H - 4.0);
                    self.artwork_for(
                        artwork.as_deref(),
                        Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0),
                        6.0,
                    );
                    self.text_max_bold(
                        row.x + 52.0,
                        row.y + 9.0,
                        &name,
                        1.3,
                        COLOR_TEXT,
                        row.w - 60.0,
                    );
                    self.text_max(
                        row.x + 52.0,
                        row.y + 28.0,
                        &artist,
                        1.0,
                        COLOR_TEXT_DIM,
                        row.w - 60.0,
                    );
                    self.tap(row, TapAction::OpenAlbum(id));
                    self.visible_rows += 1;
                }
            }
        }
    }

    /// Search field shared by the demo and live search screens.
    fn draw_search_field(&mut self, x: f32, y: f32, width: f32) {
        let field = Rect::new(x, y, width, SEARCH_FIELD_H);
        self.rect(field, COLOR_CARD, 12.0);
        self.icon(
            DrawKind::IconSearch,
            Rect::new(field.x + 12.0, field.y + 12.0, 24.0, 24.0),
            COLOR_TEXT_DIM,
        );
        if self.search_query.is_empty() {
            self.text(
                field.x + 46.0,
                field.y + 16.0,
                "Artists, songs, albums",
                1.2,
                COLOR_TEXT_FAINT,
            );
        } else {
            let query = self.search_query.clone();
            self.text_max(
                field.x + 46.0,
                field.y + 16.0,
                &query,
                1.2,
                COLOR_TEXT,
                field.w - 70.0,
            );
            let clear = Rect::new(field.right() - 36.0, field.y + 12.0, 24.0, 24.0);
            self.circle_center(clear.center().0, clear.center().1, 22.0, 0x33FF_FFFF);
            self.text_center(clear.center().0, clear.y + 7.0, "x", 1.0, COLOR_TEXT_DIM);
            self.tap(clear, TapAction::ClearSearch);
        }
        self.tap(field, TapAction::FocusSearch);
    }

    fn draw_live_search(&mut self) {
        let content = self.content_rect();
        let offset = self.scroll[1].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 8.0 - offset;
        self.draw_search_field(x, y, width);
        y += SEARCH_FIELD_H + 12.0;

        if !self.spotify.is_logged_in() {
            self.draw_content_placeholder();
            return;
        }
        if self.search_query.trim().is_empty() {
            self.text(
                x,
                y + 8.0,
                "Search songs, albums, artists and playlists",
                1.2,
                COLOR_TEXT_FAINT,
            );
            return;
        }
        let Some(results) = self.live_search.clone() else {
            self.text(x, y + 8.0, "Searching...", 1.2, COLOR_TEXT_DIM);
            return;
        };
        if results.tracks.is_empty()
            && results.albums.is_empty()
            && results.artists.is_empty()
            && results.playlists.is_empty()
        {
            self.text(x, y + 20.0, "No results found", 1.4, COLOR_TEXT_DIM);
            return;
        }

        if !results.tracks.is_empty() {
            self.text_bold(x, y, "Tracks", 1.6, COLOR_TEXT);
            y += 24.0;
            for index in 0..results.tracks.len() {
                let row_y = y + index as f32 * ROW_H;
                if row_y + ROW_H < content.y || row_y > content.bottom() {
                    continue;
                }
                let Some(track) = self
                    .live_search
                    .as_ref()
                    .and_then(|results| results.tracks.get(index))
                    .cloned()
                else {
                    continue;
                };
                let mut actions =
                    RowActions::play(TapAction::LivePlay(LiveSource::SearchTracks, index))
                        .with_like(TapAction::LiveLike(LiveSource::SearchTracks, index));
                if let Some(artist) = self.artist_action(&track.artist_id) {
                    actions = actions.with_artist(artist);
                }
                self.song_row(&track, None, row_y, actions);
                self.visible_rows += 1;
            }
            y += results.tracks.len() as f32 * ROW_H;
        }

        if !results.albums.is_empty() {
            self.text_bold(x, y, "Albums", 1.6, COLOR_TEXT);
            y += 24.0;
            for index in 0..results.albums.len() {
                let row_y = y + index as f32 * ROW_H;
                if row_y + ROW_H < content.y || row_y > content.bottom() {
                    continue;
                }
                let Some((name, artist, id, artwork)) =
                    self.live_search.as_ref().and_then(|results| {
                        results.albums.get(index).map(|album| {
                            (
                                album.name.clone(),
                                album.artist.clone(),
                                album.id.clone(),
                                album.artwork_url.clone(),
                            )
                        })
                    })
                else {
                    continue;
                };
                let row = Rect::new(x, row_y, width, ROW_H - 4.0);
                self.artwork_for(
                    artwork.as_deref(),
                    Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0),
                    6.0,
                );
                self.text_max_bold(
                    row.x + 52.0,
                    row.y + 9.0,
                    &name,
                    1.3,
                    COLOR_TEXT,
                    row.w - 60.0,
                );
                self.text_max(
                    row.x + 52.0,
                    row.y + 28.0,
                    &artist,
                    1.0,
                    COLOR_TEXT_DIM,
                    row.w - 60.0,
                );
                self.tap(row, TapAction::OpenAlbum(id));
                self.visible_rows += 1;
            }
            y += results.albums.len() as f32 * ROW_H;
        }

        if !results.artists.is_empty() {
            self.text_bold(x, y, "Artists", 1.6, COLOR_TEXT);
            y += 24.0;
            for index in 0..results.artists.len() {
                let row_y = y + index as f32 * ROW_H;
                if row_y + ROW_H < content.y || row_y > content.bottom() {
                    continue;
                }
                let Some((name, genres, id, artwork)) =
                    self.live_search.as_ref().and_then(|results| {
                        results.artists.get(index).map(|artist| {
                            (
                                artist.name.clone(),
                                artist.genres.join(", "),
                                artist.id.clone(),
                                artist.artwork_url.clone(),
                            )
                        })
                    })
                else {
                    continue;
                };
                let row = Rect::new(x, row_y, width, ROW_H - 4.0);
                self.artwork_for(
                    artwork.as_deref(),
                    Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0),
                    20.0,
                );
                self.text_max_bold(
                    row.x + 52.0,
                    row.y + 9.0,
                    &name,
                    1.3,
                    COLOR_TEXT,
                    row.w - 60.0,
                );
                self.text_max(
                    row.x + 52.0,
                    row.y + 28.0,
                    &genres,
                    1.0,
                    COLOR_TEXT_DIM,
                    row.w - 60.0,
                );
                self.tap(row, TapAction::OpenArtist(id));
                self.visible_rows += 1;
            }
            y += results.artists.len() as f32 * ROW_H;
        }

        if !results.playlists.is_empty() {
            self.text_bold(x, y, "Playlists", 1.6, COLOR_TEXT);
            y += 24.0;
            for index in 0..results.playlists.len() {
                let row_y = y + index as f32 * ROW_H;
                if row_y + ROW_H < content.y || row_y > content.bottom() {
                    continue;
                }
                let Some((name, owner, artwork)) = self.live_search.as_ref().and_then(|results| {
                    results.playlists.get(index).map(|playlist| {
                        (
                            playlist.name.clone(),
                            playlist.owner.clone(),
                            playlist.artwork_url.clone(),
                        )
                    })
                }) else {
                    continue;
                };
                let row = Rect::new(x, row_y, width, ROW_H - 4.0);
                self.artwork_for(
                    artwork.as_deref(),
                    Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0),
                    6.0,
                );
                self.text_max_bold(
                    row.x + 52.0,
                    row.y + 9.0,
                    &name,
                    1.3,
                    COLOR_TEXT,
                    row.w - 60.0,
                );
                self.text_max(
                    row.x + 52.0,
                    row.y + 28.0,
                    &owner,
                    1.0,
                    COLOR_TEXT_DIM,
                    row.w - 60.0,
                );
                self.tap(
                    row,
                    TapAction::OpenLivePlaylist {
                        origin: PlaylistOrigin::Search,
                        index,
                    },
                );
                self.visible_rows += 1;
            }
        }
    }

    fn draw_live_playlist_detail(&mut self, _index: usize) {
        let Some((name, description, owner, count, artwork)) =
            self.opened_live_playlist().map(|playlist| {
                (
                    playlist.name.clone(),
                    playlist.description.clone(),
                    playlist.owner.clone(),
                    playlist.track_count as usize,
                    playlist.artwork_url.clone(),
                )
            })
        else {
            self.draw_hint("Playlist unavailable", "Sign in and open a playlist");
            return;
        };
        let content = self.content_rect();
        let offset = self.scroll[3].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let top = content.y + 12.0 - offset;

        if top + 130.0 > content.y && top < content.bottom() {
            self.artwork_for(artwork.as_deref(), Rect::new(x, top, 110.0, 110.0), 12.0);
            self.text_max_bold(x + 122.0, top + 8.0, &name, 1.9, COLOR_TEXT, width - 122.0);
            self.text_max(
                x + 122.0,
                top + 38.0,
                &description,
                1.0,
                COLOR_TEXT_DIM,
                width - 122.0,
            );
            let meta = format!("{owner} · {count} songs");
            self.text_max(
                x + 122.0,
                top + 82.0,
                &meta,
                1.0,
                COLOR_TEXT_FAINT,
                width - 122.0,
            );
        }

        let play_y = content.y + 132.0 - offset;
        let play_button = Rect::new(x, play_y, 112.0, 40.0);
        if self.rect_visible(play_button) {
            self.rect(play_button, COLOR_ACCENT, 20.0);
            self.icon(
                DrawKind::IconPlay,
                Rect::new(play_button.x + 12.0, play_button.y + 10.0, 20.0, 20.0),
                0xFF00_0000,
            );
            self.text_bold(
                play_button.x + 40.0,
                play_button.y + 12.0,
                "Play",
                1.2,
                0xFF00_0000,
            );
            self.tap(
                play_button,
                TapAction::LivePlay(LiveSource::PlaylistTracks, 0),
            );
        }

        let list_top = content.y + 188.0 - offset;
        let (first, last) = self.visible_range(list_top, self.live_playlist_tracks.len());
        for position in first..last {
            let row_y = list_top + position as f32 * ROW_H;
            if row_y + ROW_H < content.y || row_y > content.bottom() {
                continue;
            }
            let Some(track) = self.live_playlist_tracks.get(position).cloned() else {
                continue;
            };
            let mut actions =
                RowActions::play(TapAction::LivePlay(LiveSource::PlaylistTracks, position))
                    .with_like(TapAction::LiveLike(LiveSource::PlaylistTracks, position));
            if let Some(artist) = self.artist_action(&track.artist_id) {
                actions = actions.with_artist(artist);
            }
            self.song_row(&track, Some(position), row_y, actions);
            self.visible_rows += 1;
        }
    }

    fn draw_album_detail(&mut self, album_id: &str) {
        let content = self.content_rect();
        let Some(album) = self.live_album_detail.clone() else {
            self.draw_hint("Loading album", "Fetching the album from Spotify");
            return;
        };
        if album.id != album_id {
            // A result for a previously opened album is never rendered as
            // this one.
            self.draw_hint("Loading album", "Fetching the album from Spotify");
            return;
        }
        let offset = self.scroll[6].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let top = content.y + 12.0 - offset;

        if top + 132.0 > content.y && top < content.bottom() {
            self.artwork_for(
                album.artwork_url.as_deref(),
                Rect::new(x, top, 120.0, 120.0),
                12.0,
            );
            self.text_max_bold(
                x + 132.0,
                top + 4.0,
                &album.name,
                1.8,
                COLOR_TEXT,
                width - 132.0,
            );
            self.text_max(
                x + 132.0,
                top + 36.0,
                &album.artist,
                1.1,
                COLOR_ACCENT,
                width - 132.0,
            );
            let artist_id = album
                .tracks
                .iter()
                .find_map(|track| (!track.artist_id.is_empty()).then(|| track.artist_id.clone()));
            if let Some(artist_id) = artist_id {
                self.tap(
                    Rect::new(x + 132.0, top + 34.0, width - 132.0, 22.0),
                    TapAction::OpenArtist(artist_id),
                );
            }
            if album.year > 0 {
                self.text(
                    x + 132.0,
                    top + 64.0,
                    &album.year.to_string(),
                    1.0,
                    COLOR_TEXT_FAINT,
                );
            }
            let count = format!("{} songs", album.tracks.len());
            self.text(x + 132.0, top + 86.0, &count, 1.0, COLOR_TEXT_FAINT);
        }

        let list_top = content.y + 144.0 - offset;
        let (first, last) = self.visible_range(list_top, album.tracks.len());
        for index in first..last {
            let row_y = list_top + index as f32 * ROW_H;
            if row_y + ROW_H < content.y || row_y > content.bottom() {
                continue;
            }
            let Some(track) = album.tracks.get(index).cloned() else {
                continue;
            };
            let mut actions = RowActions::play(TapAction::LivePlay(LiveSource::AlbumTracks, index))
                .with_like(TapAction::LiveLike(LiveSource::AlbumTracks, index));
            if let Some(artist) = self.artist_action(&track.artist_id) {
                actions = actions.with_artist(artist);
            }
            if !track.uri.is_empty() {
                // The picker chooses the target playlist: never write to an
                // arbitrary one the user cannot see.
                actions = actions.with_add(TapAction::ChoosePlaylistFor(track.uri.clone()));
            }
            self.song_row(&track, Some(index), row_y, actions);
            self.visible_rows += 1;
        }
        if album.tracks.is_empty() {
            self.text(
                x,
                list_top + 8.0,
                "No tracks in this album",
                1.1,
                COLOR_TEXT_DIM,
            );
        }
    }

    fn draw_artist_detail(&mut self, artist_id: &str) {
        let content = self.content_rect();
        let Some(detail) = self.live_artist_detail.clone() else {
            self.draw_hint("Loading artist", "Fetching the artist from Spotify");
            return;
        };
        if detail.artist.id != artist_id {
            self.draw_hint("Loading artist", "Fetching the artist from Spotify");
            return;
        }
        let offset = self.scroll[7].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let top = content.y + 12.0 - offset;

        if top + 116.0 > content.y && top < content.bottom() {
            self.artwork_for(
                detail.artist.artwork_url.as_deref(),
                Rect::new(x, top, 100.0, 100.0),
                50.0,
            );
            self.text_max_bold(
                x + 112.0,
                top + 4.0,
                &detail.artist.name,
                2.0,
                COLOR_TEXT,
                width - 112.0,
            );
            let genres = detail.artist.genres.join(", ");
            self.text_max(
                x + 112.0,
                top + 36.0,
                &genres,
                1.0,
                COLOR_TEXT_DIM,
                width - 112.0,
            );
            let followers = format!("{} followers", detail.artist.followers);
            self.text(x + 112.0, top + 66.0, &followers, 1.0, COLOR_TEXT_FAINT);
        }

        let mut y = content.y + 116.0 + 12.0 - offset;
        self.text_bold(x, y, "Discography", 1.6, COLOR_TEXT);
        y += 26.0;
        for index in 0..detail.albums.len() {
            let row_y = y + index as f32 * ROW_H;
            if row_y + ROW_H < content.y || row_y > content.bottom() {
                continue;
            }
            let Some((name, id, artwork, year)) = detail.albums.get(index).map(|album| {
                (
                    album.name.clone(),
                    album.id.clone(),
                    album.artwork_url.clone(),
                    album.year,
                )
            }) else {
                continue;
            };
            let row = Rect::new(x, row_y, width, ROW_H - 4.0);
            self.artwork_for(
                artwork.as_deref(),
                Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0),
                6.0,
            );
            self.text_max_bold(
                row.x + 52.0,
                row.y + 9.0,
                &name,
                1.3,
                COLOR_TEXT,
                row.w - 60.0,
            );
            let meta = if year > 0 {
                year.to_string()
            } else {
                "Album".to_string()
            };
            self.text_max(
                row.x + 52.0,
                row.y + 28.0,
                &meta,
                1.0,
                COLOR_TEXT_DIM,
                row.w - 60.0,
            );
            self.tap(row, TapAction::OpenAlbum(id));
            self.visible_rows += 1;
        }
    }

    /// Playlist picker for "add to playlist": every row names its target.
    fn draw_add_to_playlist(&mut self, track_uri: &str) {
        let content = self.content_rect();
        let offset = self.scroll[8].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 8.0 - offset;
        self.text(x, y, "Choose where the track goes", 1.1, COLOR_TEXT_DIM);
        y += 30.0;
        if self.live_playlists.is_empty() {
            let message = if self.library_loaded {
                "No playlist available. Create one in Library."
            } else {
                "Loading your playlists..."
            };
            self.text(x, y, message, 1.1, COLOR_TEXT_DIM);
            return;
        }
        for index in 0..self.live_playlists.len() {
            let row_y = y + index as f32 * ROW_H;
            if row_y + ROW_H < content.y || row_y > content.bottom() {
                continue;
            }
            let Some((id, name, owner, count)) = self.live_playlists.get(index).map(|playlist| {
                (
                    playlist.id.clone(),
                    playlist.name.clone(),
                    playlist.owner.clone(),
                    playlist.track_count,
                )
            }) else {
                continue;
            };
            let row = Rect::new(x, row_y, width, ROW_H - 4.0);
            self.rect(row, COLOR_CARD, 8.0);
            self.text_max_bold(
                row.x + 12.0,
                row.y + 9.0,
                &name,
                1.3,
                COLOR_TEXT,
                row.w - 24.0,
            );
            let meta = format!("{owner} · {count} songs");
            self.text_max(
                row.x + 12.0,
                row.y + 28.0,
                &meta,
                1.0,
                COLOR_TEXT_DIM,
                row.w - 24.0,
            );
            self.tap(
                row,
                TapAction::AddTrackToPlaylist {
                    playlist_id: id,
                    track_uri: track_uri.to_string(),
                },
            );
            self.visible_rows += 1;
        }
    }

    fn draw_now_playing(&mut self) {
        if matches!(self.playback_mode, PlaybackMode::Remote(_)) {
            self.draw_now_playing_remote();
            return;
        }
        let content = self.content_rect();
        let width = self.vw();
        let Some(track) = self.now_playing.clone() else {
            self.text_center_bold(
                width * 0.5,
                content.y + 60.0,
                "Nothing playing",
                1.6,
                COLOR_TEXT_DIM,
            );
            return;
        };
        let art_size = (width - 96.0).min(content.h * 0.36).clamp(96.0, 320.0);
        let art_x = (width - art_size) * 0.5;
        let art = Rect::new(art_x, content.y + 18.0, art_size, art_size);
        self.track_art(&track, art, 14.0);
        let mut y = art.bottom() + 18.0;

        let title_w = width - 64.0;
        let title = &track.title;
        let title_scale = 2.0;
        let title_x = (width - font::measure_text_bold(title, title_scale).min(title_w)) * 0.5;
        self.text_max_bold(
            title_x.max(32.0),
            y,
            title,
            title_scale,
            COLOR_TEXT,
            title_w,
        );
        y += 30.0;
        self.text_center(width * 0.5, y, &track.artist, 1.2, COLOR_TEXT_DIM);
        y += 34.0;

        // Seek bar.
        let bar = Rect::new(PAD + 8.0, y, width - (PAD + 8.0) * 2.0, 18.0);
        let progress = if self.snapshot.duration_ms > 0 {
            (self.snapshot.position_ms as f32 / self.snapshot.duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.rect(
            Rect::new(bar.x, bar.y + 7.0, bar.w, 4.0),
            COLOR_TRACK_BG,
            2.0,
        );
        self.rect(
            Rect::new(bar.x, bar.y + 7.0, bar.w * progress, 4.0),
            COLOR_ACCENT,
            2.0,
        );
        self.circle_center(bar.x + bar.w * progress, bar.y + 9.0, 12.0, COLOR_TEXT);
        self.tap(bar, TapAction::SeekBar);
        y += 20.0;
        let elapsed = format_time(self.snapshot.position_ms);
        let total = format_time(self.snapshot.duration_ms.max(track.duration_ms));
        self.text(bar.x, y, &elapsed, 1.0, COLOR_TEXT_FAINT);
        let total_w = font::measure_text(&total, 1.0);
        self.text(bar.right() - total_w, y, &total, 1.0, COLOR_TEXT_FAINT);
        y += 26.0;

        // Live RMS visualizer.
        let bars = 24usize;
        let spacing = 4.0;
        let bar_w = ((width - PAD * 2.0) - spacing * (bars - 1) as f32) / bars as f32;
        let rms = ((self.snapshot.rms_left + self.snapshot.rms_right) * 0.5).sqrt();
        let wave_y = y;
        for index in 0..bars {
            let phase = self.time_s * 6.0 + index as f32 * 0.55;
            let wobble = 0.55 + 0.45 * phase.sin().abs();
            let height = (3.0 + rms * 46.0 * wobble).clamp(3.0, 46.0);
            let bx = PAD + index as f32 * (bar_w + spacing);
            self.rect(
                Rect::new(bx, wave_y + (46.0 - height), bar_w, height),
                with_alpha(COLOR_ACCENT, (110.0 + 145.0 * wobble) as u8),
                2.0,
            );
        }
        y += 66.0;

        // Transport controls.
        let center = width * 0.5;
        let controls_y = y + 8.0;
        let shuffle = Rect::new(center - 148.0, controls_y, 28.0, 28.0);
        let prev = Rect::new(center - 98.0, controls_y, 34.0, 34.0);
        let play = Rect::new(center - 36.0, controls_y - 14.0, 72.0, 72.0);
        let next = Rect::new(center + 64.0, controls_y, 34.0, 34.0);
        let repeat = Rect::new(center + 120.0, controls_y, 28.0, 28.0);
        self.icon(
            DrawKind::IconShuffle,
            shuffle,
            if self.shuffle {
                COLOR_ACCENT
            } else {
                COLOR_TEXT_DIM
            },
        );
        self.tap(shuffle, TapAction::ToggleShuffle);
        self.icon(DrawKind::IconPrev, prev, COLOR_TEXT);
        self.tap(prev, TapAction::PrevTrack);
        self.circle_center(play.center().0, play.center().1, play.w, COLOR_ACCENT);
        let kind = if self.snapshot.playing {
            DrawKind::IconPause
        } else {
            DrawKind::IconPlay
        };
        self.icon(
            kind,
            Rect::new(play.x + 20.0, play.y + 20.0, 32.0, 32.0),
            0xFF00_0000,
        );
        self.tap(play, TapAction::PlayPause);
        self.icon(DrawKind::IconNext, next, COLOR_TEXT);
        self.tap(next, TapAction::NextTrack);
        let (repeat_kind, repeat_color) = match self.repeat_mode {
            RepeatMode::Off => (DrawKind::IconRepeat, COLOR_TEXT_DIM),
            _ => (DrawKind::IconRepeat, COLOR_ACCENT),
        };
        self.icon(repeat_kind, repeat, repeat_color);
        self.tap(repeat, TapAction::ToggleRepeat);
        y += 84.0;

        let like = Rect::new(center - 16.0, y, 32.0, 32.0);
        let (heart, heart_color) = if track.liked {
            (DrawKind::IconHeartFilled, COLOR_ACCENT)
        } else {
            (DrawKind::IconHeart, COLOR_TEXT_DIM)
        };
        self.icon(heart, like, heart_color);
        self.tap(like, TapAction::ToggleLikeCurrent);
    }

    /// Now Playing in live mode: Spotify Connect remote control, never
    /// in-app playback (Rule 1).
    fn draw_now_playing_remote(&mut self) {
        let content = self.content_rect();
        let width = self.vw();
        let offset = self.scroll[4].offset;
        let (
            track,
            device,
            is_playing,
            position,
            shuffle,
            repeat,
            volume,
            devices,
            devices_loaded,
            devices_error,
        ) = {
            let Some(state) = self.remote() else {
                return;
            };
            (
                state
                    .playback
                    .as_ref()
                    .and_then(|playback| playback.track.clone()),
                state
                    .playback
                    .as_ref()
                    .and_then(|playback| playback.device.clone()),
                state
                    .playback
                    .as_ref()
                    .is_some_and(|playback| playback.is_playing),
                self.remote_position_ms(),
                state.shuffle,
                state.repeat,
                state.volume_percent,
                state.devices.clone(),
                state.devices_loaded,
                state.devices_error,
            )
        };
        let duration = self.playback_duration_ms();
        let mut y = content.y + 8.0 - offset;

        let label = match &device {
            Some(device) => format!("REMOTE CONTROL · {}", device.label()),
            None => "REMOTE · No active device".to_string(),
        };
        self.text_center_bold(width * 0.5, y, &label, 1.2, COLOR_ACCENT);
        y += 26.0;

        let art_size = self.remote_art_size(content.h);
        let art = Rect::new((width - art_size) * 0.5, y, art_size, art_size);
        match &track {
            Some(track) => self.artwork_for(track.artwork_url.as_deref(), art, 14.0),
            None => self.placeholder_art(art, 14.0),
        }
        y = art.bottom() + 14.0;

        if let Some(track) = &track {
            let title_w = width - 64.0;
            let title = track.title.clone();
            let title_scale = 1.8;
            let title_x = (width - font::measure_text_bold(&title, title_scale).min(title_w)) * 0.5;
            self.text_max_bold(
                title_x.max(32.0),
                y,
                &title,
                title_scale,
                COLOR_TEXT,
                title_w,
            );
            y += 28.0;
            let artist = track.artist.clone();
            self.text_center(width * 0.5, y, &artist, 1.2, COLOR_TEXT_DIM);
            y += 30.0;
        } else {
            self.text_center(width * 0.5, y, "Nothing playing", 1.4, COLOR_TEXT_DIM);
            y += 34.0;
        }

        // Seek bar over the interpolated remote position.
        let bar = Rect::new(PAD + 8.0, y, width - (PAD + 8.0) * 2.0, 18.0);
        let progress = if duration > 0 {
            (position as f32 / duration as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.rect(
            Rect::new(bar.x, bar.y + 7.0, bar.w, 4.0),
            COLOR_TRACK_BG,
            2.0,
        );
        self.rect(
            Rect::new(bar.x, bar.y + 7.0, bar.w * progress, 4.0),
            COLOR_ACCENT,
            2.0,
        );
        self.circle_center(bar.x + bar.w * progress, bar.y + 9.0, 12.0, COLOR_TEXT);
        if duration > 0 {
            self.tap(bar, TapAction::SeekBar);
        }
        y += 20.0;
        let elapsed = format_time(position);
        let total = format_time(duration);
        self.text(bar.x, y, &elapsed, 1.0, COLOR_TEXT_FAINT);
        let total_w = font::measure_text(&total, 1.0);
        self.text(bar.right() - total_w, y, &total, 1.0, COLOR_TEXT_FAINT);
        y += 30.0;

        // Transport controls of the remote device.
        let center = width * 0.5;
        let shuffle_rect = Rect::new(center - 148.0, y + 4.0, 28.0, 28.0);
        let prev = Rect::new(center - 98.0, y, 34.0, 34.0);
        let play = Rect::new(center - 36.0, y - 14.0, 72.0, 72.0);
        let next = Rect::new(center + 64.0, y, 34.0, 34.0);
        let repeat_rect = Rect::new(center + 120.0, y + 4.0, 28.0, 28.0);
        self.icon(
            DrawKind::IconShuffle,
            shuffle_rect,
            if shuffle {
                COLOR_ACCENT
            } else {
                COLOR_TEXT_DIM
            },
        );
        self.tap(shuffle_rect, TapAction::ToggleShuffle);
        self.icon(DrawKind::IconPrev, prev, COLOR_TEXT);
        self.tap(prev, TapAction::PrevTrack);
        self.circle_center(play.center().0, play.center().1, play.w, COLOR_ACCENT);
        let kind = if is_playing {
            DrawKind::IconPause
        } else {
            DrawKind::IconPlay
        };
        self.icon(
            kind,
            Rect::new(play.x + 20.0, play.y + 20.0, 32.0, 32.0),
            0xFF00_0000,
        );
        self.tap(play, TapAction::PlayPause);
        self.icon(DrawKind::IconNext, next, COLOR_TEXT);
        self.tap(next, TapAction::NextTrack);
        self.icon(
            DrawKind::IconRepeat,
            repeat_rect,
            if repeat == RepeatMode::Off {
                COLOR_TEXT_DIM
            } else {
                COLOR_ACCENT
            },
        );
        self.tap(repeat_rect, TapAction::ToggleRepeat);
        y += 76.0;

        // Volume row, disabled on a restricted device.
        let restricted = device.as_ref().is_some_and(|device| device.is_restricted);
        let volume_row = Rect::new(PAD, y, width - PAD * 2.0, 36.0);
        self.rect(volume_row, COLOR_SURFACE, 10.0);
        let minus = Rect::new(volume_row.x + 8.0, volume_row.y + 4.0, 28.0, 28.0);
        self.text_center_bold(
            minus.center().0,
            minus.y + 4.0,
            "-",
            1.6,
            if restricted {
                COLOR_TEXT_FAINT
            } else {
                COLOR_TEXT
            },
        );
        if !restricted {
            self.tap(minus, TapAction::VolumeDown);
        }
        let plus = Rect::new(volume_row.right() - 36.0, volume_row.y + 4.0, 28.0, 28.0);
        self.text_center_bold(
            plus.center().0,
            plus.y + 4.0,
            "+",
            1.6,
            if restricted {
                COLOR_TEXT_FAINT
            } else {
                COLOR_TEXT
            },
        );
        if !restricted {
            self.tap(plus, TapAction::VolumeUp);
        }
        if restricted {
            self.text_center(
                volume_row.center().0,
                volume_row.y + 11.0,
                "Restricted device",
                1.0,
                COLOR_TEXT_FAINT,
            );
        } else {
            let volume_label = format!("Volume {volume}%");
            self.text_center(
                volume_row.center().0,
                volume_row.y + 11.0,
                &volume_label,
                1.1,
                COLOR_TEXT_DIM,
            );
        }
        y += 48.0;

        // Connect devices: every row names its device and transfers on tap.
        self.text_bold(PAD, y, "Connect devices", 1.6, COLOR_TEXT);
        let refresh = Rect::new(width - PAD - 120.0, y - 6.0, 120.0, 30.0);
        self.rect(refresh, COLOR_CARD, 15.0);
        self.text_center_bold(
            refresh.center().0,
            refresh.y + 8.0,
            "Refresh devices",
            1.0,
            COLOR_ACCENT,
        );
        if self.rect_visible(refresh) {
            self.tap(refresh, TapAction::RefreshDevices);
        }
        y += 34.0;

        if devices.is_empty() {
            // Distinguish the three empty cases: signed out, a failed load
            // and a genuinely empty account. Only a pending load says so.
            let message = if !self.spotify.is_logged_in() {
                "Sign in to control devices"
            } else if !self.playback_scopes_granted() {
                "Sign in again to grant playback control"
            } else if devices_error {
                "Devices unavailable"
            } else if devices_loaded {
                "No devices available"
            } else {
                "Loading devices..."
            };
            self.text_center(width * 0.5, y + 8.0, message, 1.1, COLOR_TEXT_DIM);
            return;
        }
        for (index, device) in devices.iter().enumerate() {
            let row = Rect::new(
                PAD,
                y + index as f32 * ROW_H,
                width - PAD * 2.0,
                ROW_H - 6.0,
            );
            if !self.rect_visible(row) {
                continue;
            }
            self.rect(
                row,
                if device.is_active {
                    0x1A1D_B954
                } else {
                    COLOR_CARD
                },
                10.0,
            );
            let name = device.label();
            self.text_max_bold(
                row.x + 12.0,
                row.y + 8.0,
                name,
                1.2,
                COLOR_TEXT,
                row.w - 110.0,
            );
            let mut meta = device.device_type.clone();
            if let Some(volume) = device.volume_percent {
                if !meta.is_empty() {
                    meta.push_str(" · ");
                }
                meta.push_str(&format!("{volume}%"));
            }
            if device.is_restricted {
                if !meta.is_empty() {
                    meta.push_str(" · ");
                }
                meta.push_str("restricted");
            }
            self.text_max(
                row.x + 12.0,
                row.y + 26.0,
                &meta,
                1.0,
                COLOR_TEXT_DIM,
                row.w - 110.0,
            );
            if device.is_active {
                self.text_bold(row.right() - 64.0, row.y + 8.0, "ACTIVE", 0.9, COLOR_ACCENT);
            }
            if !device.is_restricted {
                self.tap(row, TapAction::TransferDevice(device.id.clone()));
            }
            self.visible_rows += 1;
        }
    }

    fn draw_settings(&mut self) {
        let content = self.content_rect();
        let offset = self.scroll[5].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 10.0 - offset;

        let demo_mode = self.spotify.demo_mode();
        self.settings_toggle_row(
            x,
            y,
            width,
            "Demo mode",
            demo_mode,
            TapAction::ToggleDemoMode,
        );
        y += SETTINGS_ROW_H;

        let perf_hud = self.spotify.show_perf_hud();
        self.settings_toggle_row(
            x,
            y,
            width,
            "Performance HUD",
            perf_hud,
            TapAction::TogglePerfHud,
        );
        y += SETTINGS_ROW_H;

        self.client_id_settings_row(x, y, width);
        y += SETTINGS_ROW_H;

        self.account_settings_row(x, y, width);
        y += SETTINGS_ROW_H;

        if let Some((message, color)) = self.settings_feedback() {
            let row = Rect::new(x, y, width, SETTINGS_ROW_H - 6.0);
            self.rect(row, COLOR_SURFACE, 10.0);
            self.text_max(
                row.x + 14.0,
                row.y + 20.0,
                &message,
                1.0,
                color,
                row.w - 28.0,
            );
            y += SETTINGS_ROW_H;
        }

        let row = Rect::new(x, y, width, SETTINGS_ROW_H - 6.0);
        self.rect(row, COLOR_SURFACE, 10.0);
        self.text(row.x + 14.0, row.y + 18.0, "Disk cache", 1.3, COLOR_TEXT);
        let value = format!("{} MB", self.spotify.disk_cache_mb());
        let value_w = font::measure_text(&value, 1.1);
        self.text(
            row.right() - 14.0 - value_w,
            row.y + 20.0,
            &value,
            1.1,
            COLOR_TEXT_DIM,
        );
        y += SETTINGS_ROW_H;

        // Live cache + telemetry block.
        let stats = Rect::new(x, y + 4.0, width, 96.0);
        self.rect(stats, COLOR_SURFACE, 10.0);
        self.text_bold(stats.x + 14.0, stats.y + 12.0, "Telemetry", 1.3, COLOR_TEXT);
        let lines = [
            format!(
                "frame {:.0} us · avg {:.0} us",
                self.last_frame_us, self.avg_frame_us
            ),
            format!(
                "draw cmds {} · rows {}",
                self.draw_cmd_count, self.visible_rows
            ),
            format!("cache hit {:.1}%", self.cache_hit_pct),
        ];
        for (line_index, line) in lines.iter().enumerate() {
            self.text(
                stats.x + 14.0,
                stats.y + 32.0 + line_index as f32 * 18.0,
                line,
                1.0,
                COLOR_TEXT_DIM,
            );
        }
        y += 108.0;

        self.text_center(
            self.vw() * 0.5,
            y + 12.0,
            "Spotifast v0.1 · 100% pure Rust",
            1.0,
            COLOR_TEXT_FAINT,
        );
    }

    fn settings_toggle_row(
        &mut self,
        x: f32,
        y: f32,
        width: f32,
        label: &str,
        on: bool,
        action: TapAction,
    ) {
        let row = Rect::new(x, y, width, SETTINGS_ROW_H - 6.0);
        self.rect(row, COLOR_SURFACE, 10.0);
        self.text(row.x + 14.0, row.y + 18.0, label, 1.3, COLOR_TEXT);
        let toggle = Rect::new(row.right() - 62.0, row.y + 16.0, 48.0, 24.0);
        self.draw_toggle(toggle, on);
        self.tap(row, action);
    }

    fn client_id_settings_row(&mut self, x: f32, y: f32, width: f32) {
        let client_id = self.spotify.client_id();
        let focused = self.client_id_focused;
        let row = Rect::new(x, y, width, SETTINGS_ROW_H - 6.0);
        self.rect(row, COLOR_SURFACE, 10.0);
        self.text(
            row.x + 14.0,
            row.y + 9.0,
            "Client ID (config, not login)",
            1.1,
            COLOR_TEXT,
        );
        let (shown, color) = if client_id.is_empty() {
            (
                "Tap to enter Spotify Client ID".to_string(),
                COLOR_TEXT_FAINT,
            )
        } else {
            (client_id, COLOR_TEXT)
        };
        self.text_max(row.x + 14.0, row.y + 31.0, &shown, 1.0, color, row.w - 28.0);
        if focused {
            self.rect(
                Rect::new(row.x + 14.0, row.bottom() - 7.0, row.w - 28.0, 2.0),
                COLOR_ACCENT,
                1.0,
            );
        }
        self.tap(row, TapAction::FocusClientId);
    }

    fn account_settings_row(&mut self, x: f32, y: f32, width: f32) {
        let (value, action_label, action) = self.account_row();
        let logged_in = self.spotify.is_logged_in();
        let row = Rect::new(x, y, width, SETTINGS_ROW_H - 6.0);
        self.rect(row, COLOR_SURFACE, 10.0);
        self.text(
            row.x + 14.0,
            row.y + 9.0,
            "Spotify account",
            1.1,
            COLOR_TEXT,
        );
        let action_w = font::measure_text(action_label, 1.0);
        self.text(
            row.right() - 14.0 - action_w,
            row.y + 9.0,
            action_label,
            1.0,
            COLOR_ACCENT,
        );
        self.text_max(
            row.x + 14.0,
            row.y + 31.0,
            &value,
            1.0,
            if logged_in {
                COLOR_ACCENT
            } else {
                COLOR_TEXT_DIM
            },
            row.w - 28.0,
        );
        self.tap(row, action);
    }

    /// Primary account row: `(value, action label, tap action)`.
    fn account_row(&self) -> (String, &'static str, TapAction) {
        if self.spotify.is_logged_in() {
            let profile = self
                .spotify
                .profile()
                .or_else(|| match &self.account_status {
                    AccountStatus::LoggedIn(profile) => Some(profile.clone()),
                    _ => None,
                })
                .unwrap_or_default();
            let name = if profile.display_name.is_empty() {
                profile.id.clone()
            } else {
                profile.display_name
            };
            let value = if profile.id.is_empty() {
                "Connected".to_string()
            } else {
                format!("{name} (@{})", profile.id)
            };
            (value, "Log out", TapAction::AccountAction)
        } else if self.spotify.client_id().trim().is_empty() {
            (
                "Set Client ID first".to_string(),
                "Set",
                TapAction::AccountAction,
            )
        } else {
            (
                "Log in with Spotify".to_string(),
                "Log in",
                TapAction::AccountAction,
            )
        }
    }

    /// Feedback row text: login progress/errors first, then settings errors.
    fn settings_feedback(&self) -> Option<(String, u32)> {
        match &self.account_status {
            AccountStatus::AuthInProgress => Some((
                "Waiting for browser callback...".to_string(),
                COLOR_TEXT_DIM,
            )),
            AccountStatus::AuthError(message) => Some((message.clone(), COLOR_ERROR)),
            AccountStatus::LoggedOut | AccountStatus::LoggedIn(_) => self
                .session_warning
                .clone()
                .or_else(|| self.settings_error.clone())
                .map(|message| (message, COLOR_ERROR)),
        }
    }

    fn draw_toggle(&mut self, rect: Rect, on: bool) {
        self.rect(
            rect,
            if on { COLOR_ACCENT } else { 0xFF3E_3E3E },
            rect.h * 0.5,
        );
        let knob = rect.h - 6.0;
        let kx = if on {
            rect.right() - knob - 3.0
        } else {
            rect.x + 3.0
        };
        self.circle_center(kx + knob * 0.5, rect.y + rect.h * 0.5, knob, COLOR_TEXT);
    }

    fn draw_perf_hud(&mut self) {
        let lines = [
            format!("cold {:.1} ms", self.cold_start_ms),
            format!("frame {:.0} us", self.last_frame_us),
            format!("avg {:.0} us", self.avg_frame_us),
            format!("cmds {}", self.draw_cmd_count),
            format!("rows {}", self.visible_rows),
            format!("cache {:.1}%", self.cache_hit_pct),
        ];
        let insets = self.effective_insets();
        let width = 132.0;
        let x = self.vw() - width - 10.0 - insets.right;
        let panel = Rect::new(
            x,
            HEADER_H + insets.top + 8.0,
            width,
            16.0 + lines.len() as f32 * 16.0,
        );
        self.rect(panel, 0xE600_0000, 8.0);
        for (index, line) in lines.iter().enumerate() {
            self.text(
                panel.x + 8.0,
                panel.y + 8.0 + index as f32 * 16.0,
                line,
                1.0,
                if index == 4 {
                    COLOR_ACCENT
                } else {
                    COLOR_TEXT_DIM
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sw_render::SoftwareRenderer;

    /// Unique temp directory removed on drop.
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("spotifast-ui-{label}-{}-{seq}", std::process::id()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_app() -> (TestDir, SpotifastApp) {
        let dir = TestDir::new("app");
        let app = SpotifastApp::new(dir.path());
        (dir, app)
    }

    fn tap_rect(app: &mut SpotifastApp, rect: Rect) -> Vec<PlatformAction> {
        let (x, y) = rect.center();
        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        app.handle_input(InputEvent::PointerUp { x, y, time_ms: 1 })
    }

    fn find_target(app: &SpotifastApp, action: &TapAction) -> Rect {
        app.tap_targets
            .iter()
            .find(|target| &target.action == action)
            .map(|target| target.rect)
            .unwrap_or_else(|| panic!("missing tap target {action:?}"))
    }

    /// Runs frames until `done` or a 5 s deadline: the worker is a real thread.
    fn pump_until(
        app: &mut SpotifastApp,
        label: &str,
        mut done: impl FnMut(&SpotifastApp) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let _ = app.tick_and_build_frame(0.016);
            if done(app) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {label}"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// One loopback HTTP response: status, headers, body.
    type LoopbackResponse = (u16, Vec<(String, String)>, Vec<u8>);

    /// Loopback HTTP server with a pluggable route handler.
    ///
    /// Serves requests one at a time with `Connection: close`; every request
    /// line is recorded so tests can assert which endpoints were hit.
    struct LoopbackServer {
        address: std::net::SocketAddr,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl LoopbackServer {
        fn spawn<F>(handler: F) -> Self
        where
            F: Fn(&str) -> LoopbackResponse + Send + 'static,
        {
            use std::io::{Read, Write};
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{Arc, Mutex};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            listener.set_nonblocking(true).expect("nonblocking");
            let address = listener.local_addr().expect("address");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&requests);
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream
                                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                                .expect("read timeout");
                            let mut request = Vec::new();
                            let mut buf = [0u8; 4096];
                            let mut header_len = None;
                            let mut body_len = 0usize;
                            loop {
                                let n = stream.read(&mut buf).unwrap_or(0);
                                request.extend_from_slice(&buf[..n]);
                                if header_len.is_none() {
                                    if let Some(end) =
                                        request.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_len = Some(end + 4);
                                        let head = String::from_utf8_lossy(&request[..end + 4]);
                                        body_len = head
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
                                    }
                                }
                                if n == 0
                                    || header_len.is_some_and(|len| request.len() >= len + body_len)
                                {
                                    break;
                                }
                            }
                            let request_text = String::from_utf8_lossy(&request).into_owned();
                            recorded
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner())
                                .push(request_text.clone());
                            let (status, mut headers, body) = handler(&request_text);
                            headers.push(("Content-Length".to_string(), body.len().to_string()));
                            headers.push(("Connection".to_string(), "close".to_string()));
                            let reason = match status {
                                200 => "OK",
                                201 => "Created",
                                204 => "No Content",
                                400 => "Bad Request",
                                404 => "Not Found",
                                429 => "Too Many Requests",
                                500 => "Internal Server Error",
                                _ => "Status",
                            };
                            let mut response = format!("HTTP/1.1 {status} {reason}\r\n");
                            for (name, value) in headers {
                                response.push_str(&format!("{name}: {value}\r\n"));
                            }
                            response.push_str("\r\n");
                            let mut bytes = response.into_bytes();
                            bytes.extend_from_slice(&body);
                            let _ = stream.write_all(&bytes);
                        }
                        Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                stop,
                handle: Some(handle),
                requests,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.address, path)
        }

        fn requests(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn request_count(&self, prefix: &str) -> usize {
            self.requests()
                .iter()
                .filter(|line| line.starts_with(prefix))
                .count()
        }
    }

    impl Drop for LoopbackServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn json_headers() -> Vec<(String, String)> {
        vec![("Content-Type".to_string(), "application/json".to_string())]
    }

    /// OAuth token exchange plus `/v1/me` for the login round-trip tests.
    fn login_routes(head: &str) -> LoopbackResponse {
        let line = head.lines().next().unwrap_or("");
        if line.starts_with("POST /api/token") {
            (
                200,
                json_headers(),
                br#"{"access_token":"AT","token_type":"Bearer","expires_in":3600,"refresh_token":"RT"}"#
                    .to_vec(),
            )
        } else if line.starts_with("GET /v1/me") {
            (
                200,
                json_headers(),
                br#"{"id":"user-1","display_name":"User One","email":null}"#.to_vec(),
            )
        } else {
            (404, Vec::new(), Vec::new())
        }
    }

    #[test]
    fn library_10k_scroll_stays_o_visible_under_120_structural_cmds() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        // Warm-up frame creates the texture pool.
        let _ = app.tick_and_build_frame(1.0 / 60.0);
        let (dl, _) = app.tick_and_build_frame(1.0 / 60.0);
        // Every non-text command (backgrounds, art, icons, dividers) stays
        // under 120: 10,000 tracks never produce 10,000 quads.
        let structural = dl
            .cmds
            .iter()
            .filter(|cmd| cmd.kind != DrawKind::GlyphRect.as_u32())
            .count();
        let total_10k = dl.cmds.len();
        let perf = app.perf_summary();
        assert!(
            perf.visible_rows > 0 && perf.visible_rows <= 20,
            "visible rows {}",
            perf.visible_rows
        );
        assert!(structural < 120, "structural cmds {structural}");
        assert!(total_10k < 1_500, "total cmds {total_10k}");

        // O(visible): doubling the dataset to 20,000 tracks changes nothing.
        let doubled: Vec<Track> = app.liked_tracks.clone();
        app.liked_tracks.extend(doubled);
        let (dl_big, _) = app.tick_and_build_frame(1.0 / 60.0);
        assert_eq!(dl_big.cmds.len(), total_10k);

        // Frame-build timing: well under 2 ms even in debug builds.
        let mut best = f64::MAX;
        for _ in 0..10 {
            let _ = app.tick_and_build_frame(1.0 / 60.0);
            best = best.min(app.perf_summary().last_frame_us);
        }
        assert!(best < 2_000.0, "best frame build {best} us");
    }

    #[test]
    fn touch_tap_plays_track_and_toggle_pauses() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::PlayLiked(0));
        tap_rect(&mut app, row);
        assert!(app.now_playing.is_some(), "row tap must start playback");

        let _ = app.tick_and_build_frame(0.016);
        assert!(app.playback_snapshot().playing);

        let play = find_target(&app, &TapAction::PlayPause);
        tap_rect(&mut app, play);
        let _ = app.tick_and_build_frame(0.016);
        assert!(!app.playback_snapshot().playing, "pause toggle must stop");

        // Heart toggle flips the like flag of the row.
        let heart = find_target(&app, &TapAction::ToggleLikeRow(0));
        let before = app.liked_tracks[0].liked;
        tap_rect(&mut app, heart);
        assert_eq!(app.liked_tracks[0].liked, !before);
    }

    #[test]
    fn drag_and_fling_scrolls_library() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        let _ = app.tick_and_build_frame(0.016);

        app.handle_input(InputEvent::PointerDown {
            x: 270.0,
            y: 700.0,
            time_ms: 0,
        });
        app.handle_input(InputEvent::PointerMove {
            x: 270.0,
            y: 500.0,
            time_ms: 16,
        });
        app.handle_input(InputEvent::PointerUp {
            x: 270.0,
            y: 500.0,
            time_ms: 20,
        });
        let after_drag = app.scroll[2].offset;
        assert!(after_drag > 150.0, "drag offset {after_drag}");

        // Kinetic fling keeps scrolling after the finger lifts.
        for _ in 0..5 {
            let _ = app.tick_and_build_frame(0.016);
        }
        assert!(app.scroll[2].offset > after_drag, "fling must continue");

        // Wheel scrolling clamps at the top.
        app.handle_input(InputEvent::Scroll { delta_y: 10_000.0 });
        assert_eq!(app.scroll[2].offset, 0.0);
    }

    #[test]
    fn tab_and_back_navigation() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        let _ = app.tick_and_build_frame(0.016);

        let search_tab = find_target(&app, &TapAction::Tab(Screen::Search));
        tap_rect(&mut app, search_tab);
        assert_eq!(app.screen(), Screen::Search);

        app.handle_input(InputEvent::TextInput('a'));
        assert_eq!(app.search_query, "a");
        let actions = app.handle_input(InputEvent::BackKey);
        assert_eq!(actions, vec![PlatformAction::HideSoftKeyboard]);
        let actions = app.handle_input(InputEvent::BackKey);
        assert_eq!(actions, vec![PlatformAction::RequestExit]);

        // Now Playing is a stack screen: mini-player opens it, back returns.
        app.set_screen(Screen::Library);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::PlayLiked(3));
        tap_rect(&mut app, row);
        let _ = app.tick_and_build_frame(0.016);
        let info = find_target(&app, &TapAction::Tab(Screen::NowPlaying));
        tap_rect(&mut app, info);
        assert_eq!(app.screen(), Screen::NowPlaying);
        app.handle_input(InputEvent::BackKey);
        assert_eq!(app.screen(), Screen::Library);
    }

    #[test]
    fn search_filters_instantly_and_backspace_clears() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let needle: String = app.liked_tracks[0]
            .title
            .chars()
            .take(3)
            .collect::<String>()
            .to_ascii_lowercase();
        for ch in needle.chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert_eq!(app.search_query, needle);
        assert!(!app.search_filtered.is_empty());
        assert!(app.search_filtered.contains(&0));
        assert!(app.search_filtered.len() <= app.liked_tracks.len());
        for &index in &app.search_filtered {
            let track = &app.liked_tracks[index];
            let haystack =
                format!("{} {} {}", track.title, track.artist, track.album).to_ascii_lowercase();
            assert!(haystack.contains(&needle), "{index} does not match");
        }
        let _ = app.tick_and_build_frame(0.016);
        assert!(app.visible_rows > 0);

        for _ in 0..needle.chars().count() {
            app.handle_input(InputEvent::Backspace);
        }
        assert!(app.search_query.is_empty());
        assert!(app.search_filtered.is_empty());
    }

    #[test]
    fn search_with_demo_mode_off_lists_nothing_and_cannot_play() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.spotify
            .update_settings(|settings| settings.demo_mode = false);
        app.set_screen(Screen::Search);

        let needle: String = app.liked_tracks[0].title.chars().take(3).collect();
        for ch in needle.chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert_eq!(app.search_query, needle);
        // The synthetic demo library is neither filtered nor offered.
        assert!(app.search_filtered.is_empty());
        let _ = app.tick_and_build_frame(0.016);
        assert_eq!(app.visible_rows, 0);
        assert!(!app.tap_targets.iter().any(|target| matches!(
            target.action,
            TapAction::PlayLiked(_) | TapAction::ToggleLikeRow(_)
        )));
        assert!(app.now_playing.is_none());
        assert!(!app.playback_snapshot().playing);
    }

    #[test]
    fn texture_uploads_start_with_glyph_atlas_then_album_art() {
        let (_dir, mut app) = test_app();
        let uploads = app.take_pending_texture_uploads();
        assert_eq!(uploads[0].0, font::ATLAS_TEXTURE_ID);
        assert_eq!(
            (uploads[0].1.width, uploads[0].1.height),
            (font::atlas_image().width, font::atlas_image().height)
        );
        assert!(uploads.iter().any(|(id, _)| *id >= 2));
        assert!(app.take_pending_texture_uploads().is_empty());

        // New screens generate more procedural art on demand.
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Home);
        let _ = app.tick_and_build_frame(0.016);
        let uploads = app.take_pending_texture_uploads();
        assert!(!uploads.is_empty());
        assert!(uploads.iter().all(|(id, img)| *id >= 2 && img.width == 96));
    }

    #[test]
    fn reseed_all_requeues_atlas_for_an_empty_renderer() {
        let mut registry = TextureRegistry::new();
        let _ = registry.demo_texture(42);
        registry.insert_artwork("https://example.com/cover.jpg", RgbaImage::new(2, 2));
        assert!(!registry.take_pending().is_empty());
        assert!(registry.take_pending().is_empty());

        registry.reseed_all();

        assert!(registry.demo_by_seed.is_empty());
        assert!(registry.live_by_url.is_empty());
        assert!(registry.live_order.is_empty());
        assert!(registry.in_flight.is_empty());
        assert!(registry.failed.is_empty());
        assert!(registry.free_ids.is_empty());
        let pending = registry.take_pending();
        assert!(
            pending.iter().any(|(id, _)| *id == font::ATLAS_TEXTURE_ID),
            "fresh renderer must receive the glyph atlas again"
        );
        // Cleared on reseed, so the same URLs are requestable again and
        // demo art regenerates with a fresh upload queued.
        assert!(registry.wants_artwork("https://example.com/cover.jpg"));
        let demo_id = registry.demo_texture(42);
        assert!(registry.take_pending().iter().any(|(id, _)| *id == demo_id));
    }

    #[test]
    fn software_renderer_outputs_valid_rgba_frames_for_all_screens() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        let track = app.liked_tracks[5].clone();
        app.play_track(track);

        let mut renderer = SoftwareRenderer::new(540, 960);
        let screens = [
            Screen::Home,
            Screen::Search,
            Screen::Library,
            Screen::PlaylistDetail(0),
            Screen::NowPlaying,
            Screen::Settings,
        ];
        for screen in &screens {
            app.set_screen(screen.clone());
            let _ = app.tick_and_build_frame(0.016);
            for (id, image) in app.take_pending_texture_uploads() {
                renderer.upload_texture(id, &image);
            }
            let (dl, _) = app.tick_and_build_frame(0.016);
            let frame = renderer.render(dl);
            assert_eq!((frame.width, frame.height), (540, 960));
            assert_eq!(frame.pixels.len(), 540 * 960 * 4);
            assert!(frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 255));
            let lit = frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] > 12 || px[1] > 12 || px[2] > 12)
                .count();
            assert!(lit > 1_000, "screen {screen:?} only lit {lit} pixels");
            let png = spotifast_codec::image::encode_png(&frame);
            assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        }
    }

    #[test]
    fn dpi_scaling_maps_physical_taps_to_logical_targets() {
        let (_dir, mut app) = test_app();
        app.resize(1080, 2400, 2.75);
        let _ = app.tick_and_build_frame(0.016);
        let tab = find_target(&app, &TapAction::Tab(Screen::Settings));
        let (cx, cy) = tab.center();
        let (px, py) = (cx * 2.75, cy * 2.75);
        app.handle_input(InputEvent::PointerDown {
            x: px,
            y: py,
            time_ms: 0,
        });
        app.handle_input(InputEvent::PointerUp {
            x: px,
            y: py,
            time_ms: 1,
        });
        assert_eq!(app.screen(), Screen::Settings);

        let (dl, _) = app.tick_and_build_frame(0.016);
        assert_eq!((dl.width, dl.height), (1080, 2400));
        // Commands are emitted in physical pixels after the DPI transform.
        assert!(dl.cmds.iter().any(|cmd| cmd.x > 540.0));
    }

    #[test]
    fn zero_insets_keep_current_layout() {
        let (_dir, mut app) = test_app();
        app.resize(1080, 1920, 1.0);
        app.set_insets(Insets::default());
        let _ = app.tick_and_build_frame(0.016);
        let content = app.content_rect();
        assert_eq!(content.x, 0.0);
        assert_eq!(content.y, HEADER_H);
        assert_eq!(content.w, app.vw());
        assert_eq!(content.h, app.vh() - HEADER_H - TAB_H);
        // The tab-bar target sits at the very bottom with zero insets
        // (find_target would return the header gear, also Tab(Settings)).
        assert!(app.tap_targets.iter().any(|target| {
            target.action == TapAction::Tab(Screen::Settings) && target.rect.bottom() == app.vh()
        }));
    }

    #[test]
    fn non_zero_insets_shift_chrome_and_taps_clear_of_system_bars() {
        let (_dir, mut app) = test_app();
        app.resize(1080, 1920, 1.0);
        let insets = Insets {
            left: 20.0,
            top: 24.0,
            right: 12.0,
            bottom: 30.0,
        };
        app.set_insets(insets);
        let content = app.content_rect();
        assert_eq!(content.x, insets.left);
        assert_eq!(content.y, HEADER_H + insets.top);
        assert_eq!(content.w, app.vw() - insets.left - insets.right);
        assert_eq!(
            content.h,
            app.vh() - HEADER_H - insets.top - TAB_H - insets.bottom
        );

        let _ = app.tick_and_build_frame(0.016);
        // Header gear tap sits below the status band, clear of the right edge.
        let gear = app
            .tap_targets
            .iter()
            .find(|target| {
                target.action == TapAction::Tab(Screen::Settings)
                    && target.rect.y > insets.top
                    && target.rect.bottom() < HEADER_H + insets.top + 8.0
            })
            .expect("header gear tap target");
        assert_eq!(gear.rect.y, 12.0 + insets.top);
        assert!(gear.rect.right() <= app.vw() - insets.right);
        // Tab-bar taps end above the gesture/nav inset.
        let tabs: Vec<_> = app
            .tap_targets
            .iter()
            .filter(|target| {
                matches!(target.action, TapAction::Tab(_))
                    && target.rect.bottom() > app.vh() - TAB_H - insets.bottom - 1.0
            })
            .collect();
        assert_eq!(tabs.len(), 5);
        for tab in tabs {
            assert_eq!(tab.rect.bottom(), app.vh() - insets.bottom);
            assert!(tab.rect.x >= insets.left);
            assert!(tab.rect.right() <= app.vw() - insets.right);
        }
        // No tap target reaches into the top status band.
        assert!(app
            .tap_targets
            .iter()
            .all(|target| target.rect.y >= insets.top));
    }

    #[test]
    fn excessive_insets_zero_the_axis_instead_of_inverting_layout() {
        let (_dir, mut app) = test_app();
        app.resize(1080, 1920, 1.0);
        app.set_insets(Insets {
            left: 5_000.0,
            top: 5_000.0,
            right: 5_000.0,
            bottom: 5_000.0,
        });
        let content = app.content_rect();
        assert_eq!(content.x, 0.0);
        assert_eq!(content.y, HEADER_H);
        assert_eq!(content.w, app.vw());
        assert_eq!(content.h, app.vh() - HEADER_H - TAB_H);

        // Non-finite and negative sides are sanitized at the seam.
        app.set_insets(Insets {
            left: -5.0,
            top: f32::NAN,
            right: 3.0,
            bottom: f32::INFINITY,
        });
        assert_eq!(
            app.insets,
            Insets {
                left: 0.0,
                top: 0.0,
                right: 3.0,
                bottom: 0.0
            }
        );
        // A shrink re-clamps kept insets at use instead of trusting them.
        app.set_insets(Insets {
            left: 100.0,
            top: 200.0,
            right: 100.0,
            bottom: 200.0,
        });
        app.resize(120, 300, 1.0);
        assert_eq!(app.effective_insets(), Insets::default());
    }

    #[test]
    fn mini_player_and_notice_stay_above_the_navigation_inset() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        let track = app.liked_tracks[5].clone();
        app.play_track(track);
        // The live notice is suppressed in demo mode; this test is about
        // its inset-aware position.
        app.spotify
            .update_settings(|settings| settings.demo_mode = false);
        app.live_status = Some("Playlist created".to_string());
        let insets = Insets {
            left: 24.0,
            top: 30.0,
            right: 20.0,
            bottom: 40.0,
        };
        app.set_insets(insets);
        let _ = app.tick_and_build_frame(0.016);

        let tab_top = app.vh() - insets.bottom - TAB_H;
        let mini_top = tab_top - MINI_H;
        let play = app
            .tap_targets
            .iter()
            .find(|target| target.action == TapAction::PlayPause)
            .expect("mini player play button");
        assert!(play.rect.y >= mini_top);
        assert!(play.rect.bottom() <= tab_top);
        assert!(play.rect.x >= insets.left);
        assert!(play.rect.right() <= app.vw() - insets.right);

        // The live notice is the strip drawn just above the mini player.
        let notice = app
            .draw_list
            .cmds
            .iter()
            .find(|cmd| cmd.color0 == 0xE624_2424)
            .expect("live notice background");
        assert_eq!(notice.y, mini_top - 40.0 - 12.0);
        assert_eq!(notice.x, insets.left + PAD);
        assert_eq!(notice.w, app.vw() - insets.left - insets.right - PAD * 2.0);
    }

    #[test]
    fn client_id_edits_persist_across_restart_without_login() {
        let dir = TestDir::new("client-id");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);

        let row = find_target(&app, &TapAction::FocusClientId);
        let actions = tap_rect(&mut app, row);
        assert_eq!(actions, vec![PlatformAction::ShowSoftKeyboard]);
        assert!(app.client_id_focused);

        for ch in "client-abc".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        // Non-ASCII input is rejected: client ids are ASCII.
        app.handle_input(InputEvent::TextInput('é'));
        assert_eq!(app.spotify.client_id(), "client-abc");
        app.handle_input(InputEvent::Backspace);
        assert_eq!(app.spotify.client_id(), "client-ab");

        let actions = app.handle_input(InputEvent::BackKey);
        assert_eq!(actions, vec![PlatformAction::HideSoftKeyboard]);
        assert!(!app.client_id_focused);
        // Unfocused text input no longer edits the field.
        app.handle_input(InputEvent::TextInput('x'));
        assert_eq!(app.spotify.client_id(), "client-ab");

        // A restart on the same data directory restores the client id but
        // never invents a login.
        let restarted = SpotifastApp::new(dir.path());
        assert_eq!(restarted.spotify.client_id(), "client-ab");
        assert!(!restarted.spotify.is_logged_in());
        assert!(matches!(
            &restarted.account_status,
            AccountStatus::LoggedOut
        ));
    }

    #[test]
    fn resume_picks_up_session_persisted_by_another_activity_instance() {
        let dir = TestDir::new("resume");
        let mut app = SpotifastApp::new(dir.path());
        assert!(!app.spotify.is_logged_in());

        // The OAuth callback runs in a second activity instance which
        // persists the tokens; the instance underneath only sees them on
        // resume.
        let tokens = spotifast_spotify::auth::AuthTokens {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        spotifast_spotify::auth::save_tokens(&dir.path(), &tokens).unwrap();

        app.on_resume();
        assert!(app.spotify.is_logged_in());
        assert!(matches!(app.account_status, AccountStatus::LoggedIn(_)));

        // A successful check clears the session warning again.
        app.session_warning = Some("stale".to_string());
        app.on_resume();
        assert!(app.session_warning.is_none());

        // A resume with no persisted session changes nothing.
        let empty = TestDir::new("resume-empty");
        let mut app = SpotifastApp::new(empty.path());
        app.on_resume();
        assert!(!app.spotify.is_logged_in());
        assert!(matches!(app.account_status, AccountStatus::LoggedOut));

        // A browser round-trip that produced no session must not leave the
        // UI waiting forever.
        app.account_status = AccountStatus::AuthInProgress;
        app.on_resume();
        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
    }

    #[test]
    fn browser_open_failure_resolves_a_pending_login() {
        let (_dir, mut app) = test_app();
        app.spotify
            .update_settings(|settings| settings.client_id = "client-abc".into());
        let _ = app.spotify.try_begin_oauth_url().expect("configured");
        app.pending_login_state = app.spotify.pending_pkce().map(|pending| pending.state);
        app.account_status = AccountStatus::AuthInProgress;

        app.handle_input(InputEvent::BrowserOpenFailed);

        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
        // The dead attempt is not left on disk for a later callback.
        assert!(app.spotify.pending_pkce().is_none());
    }

    #[test]
    fn resume_does_not_fail_an_in_flight_login() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        // The callback activity queues the token exchange, then on_resume runs
        // before the worker result arrives: the pending state must survive.
        app.account_status = AccountStatus::AuthInProgress;
        app.login_in_flight = true;
        app.on_resume();
        assert!(matches!(app.account_status, AccountStatus::AuthInProgress));
        app.login_in_flight = false;
        app.on_resume();
        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
    }

    #[test]
    fn resume_does_not_undo_a_failed_logout() {
        let dir = TestDir::new("resume-logout");
        let tokens = spotifast_spotify::auth::AuthTokens {
            access_token: "AT".into(),
            refresh_token: None,
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        spotifast_spotify::auth::save_tokens(&dir.path(), &tokens).unwrap();
        let mut app = SpotifastApp::new(dir.path());
        assert!(app.spotify.is_logged_in());

        // Make credential deletion fail: the leftover file must not be
        // reloaded by the next resume.
        std::fs::remove_file(dir.path().join("tokens.bin")).unwrap();
        std::fs::create_dir_all(dir.path().join("tokens.bin")).unwrap();
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::AccountAction);
        tap_rect(&mut app, row);
        assert!(!app.spotify.is_logged_in());

        // The sign-out decision is durable: a restart does not restore it.
        assert!(dir.path().join("logout_pending.marker").exists());
        let restarted = SpotifastApp::new(dir.path());
        assert!(!restarted.spotify.is_logged_in());

        // Resume retries the cleanup and still does not restore the grant.
        app.on_resume();
        assert!(!app.spotify.is_logged_in());
    }

    #[test]
    fn disabling_demo_mode_stops_demo_playback() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        let track = app.liked_tracks[0].clone();
        app.play_track(track);
        assert!(app.now_playing.is_some());

        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::ToggleDemoMode);
        tap_rect(&mut app, row);

        assert!(!app.spotify.demo_mode());
        // No demo track stays visible or audible without the DEMO badge.
        assert!(app.now_playing.is_none());
        assert!(!app.playback_snapshot().playing);
    }

    #[test]
    fn login_tap_requires_client_id_and_never_fakes_login() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);

        // Empty client id: the account row focuses the field instead of
        // opening a broken browser URL.
        let account = find_target(&app, &TapAction::AccountAction);
        let actions = tap_rect(&mut app, account);
        assert!(app.client_id_focused);
        assert_eq!(actions, vec![PlatformAction::ShowSoftKeyboard]);
        assert!(!actions
            .iter()
            .any(|action| matches!(action, PlatformAction::OpenBrowser(_))));

        // Configured client id: the browser opens the PKCE authorize URL.
        for ch in "client-abc".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        let _ = app.tick_and_build_frame(0.016);
        let account = find_target(&app, &TapAction::AccountAction);
        let actions = tap_rect(&mut app, account);
        let url = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::OpenBrowser(url) => Some(url.clone()),
                _ => None,
            })
            .expect("login must open the browser");
        assert!(url.contains("code_challenge="), "{url}");
        assert!(url.contains("state="), "{url}");
        assert!(!app.spotify.is_logged_in());
        assert!(matches!(&app.account_status, AccountStatus::AuthInProgress));
    }

    #[test]
    fn oauth_loopback_login_persists_profile_and_logout_clears_session() {
        let server = LoopbackServer::spawn(login_routes);
        let token_url = server.url("/api/token");
        let api_base = server.url("/v1");

        let dir = TestDir::new("oauth-e2e");
        let mut app =
            SpotifastApp::new_with_endpoints(dir.path(), token_url.clone(), api_base.clone());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        tap_rect(&mut app, row);
        for ch in "client-abc".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        let _ = app.tick_and_build_frame(0.016);
        let account = find_target(&app, &TapAction::AccountAction);
        let actions = tap_rect(&mut app, account);
        assert!(actions
            .iter()
            .any(|action| matches!(action, PlatformAction::OpenBrowser(_))));

        // Deep link -> worker: token exchange + /v1/me off the event loop,
        // exactly as the Android intent path does it.
        let state = app.spotify.pending_pkce().expect("pending pkce").state;
        let redirect = format!("spotifast://callback?code=the-code&state={state}");
        app.handle_input(InputEvent::DeepLink(redirect));
        pump_until(&mut app, "login", |app| {
            matches!(app.account_status, AccountStatus::LoggedIn(_))
        });
        let profile = app.spotify.profile().expect("profile stored");
        assert_eq!(profile.id, "user-1");
        assert_eq!(profile.display_name, "User One");
        assert!(app.spotify.is_logged_in());
        // Logging in leaves demo mode: the screens show the account's data,
        // never a relabelled demo list (R-UI-3).
        assert!(!app.spotify.demo_mode());
        assert!(matches!(
            &app.account_status,
            AccountStatus::LoggedIn(profile) if profile.display_name == "User One"
        ));

        // Settings shows the account, not a fake generic "Connected".
        let (label, action_label, action) = app.account_row();
        assert!(label.contains("User One (@user-1)"), "{label}");
        assert_eq!(action_label, "Log out");
        assert_eq!(action, TapAction::AccountAction);
        assert!(dir.path().join("tokens.bin").exists());

        // Restart: session and profile come back from disk.
        let mut restarted = SpotifastApp::new_with_endpoints(dir.path(), token_url, api_base);
        assert!(restarted.spotify.is_logged_in());
        assert_eq!(
            restarted
                .spotify
                .profile()
                .expect("profile restored from disk")
                .display_name,
            "User One"
        );
        assert!(matches!(
            &restarted.account_status,
            AccountStatus::LoggedIn(profile) if profile.id == "user-1"
        ));

        // Log out from Settings: session gone, tokens.bin removed.
        restarted.resize(540, 960, 1.0);
        restarted.set_screen(Screen::Settings);
        let _ = restarted.tick_and_build_frame(0.016);
        let account = find_target(&restarted, &TapAction::AccountAction);
        tap_rect(&mut restarted, account);
        assert!(!restarted.spotify.is_logged_in());
        assert!(matches!(
            &restarted.account_status,
            AccountStatus::LoggedOut
        ));
        assert!(!dir.path().join("tokens.bin").exists());
    }

    #[test]
    fn demo_mode_off_and_logged_out_hides_demo_content() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        let (dl, _) = app.tick_and_build_frame(0.016);
        assert!(
            dl.cmds.iter().any(|cmd| cmd.color0 == COLOR_DEMO_BADGE),
            "demo content must carry the DEMO badge"
        );

        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let toggle = find_target(&app, &TapAction::ToggleDemoMode);
        tap_rect(&mut app, toggle);
        assert!(!app.spotify.demo_mode());

        // Library: no demo rows dressed up as the user's liked songs.
        app.set_screen(Screen::Library);
        let (dl, _) = app.tick_and_build_frame(0.016);
        assert!(!dl.cmds.iter().any(|cmd| cmd.color0 == COLOR_DEMO_BADGE));
        assert!(!app
            .tap_targets
            .iter()
            .any(|target| matches!(target.action, TapAction::PlayLiked(_))));
        assert_eq!(app.visible_rows, 0);
        assert!(
            app.tap_targets
                .iter()
                .any(|target| target.action == TapAction::Tab(Screen::Settings)
                    && target.rect.y > HEADER_H
                    && target.rect.bottom() < app.vh() - TAB_H),
            "empty state must offer a Settings button"
        );

        // Home: no demo playlists or tracks either.
        app.set_screen(Screen::Home);
        let _ = app.tick_and_build_frame(0.016);
        assert!(!app
            .tap_targets
            .iter()
            .any(|target| matches!(target.action, TapAction::PlayHome(_))));
        assert!(!app
            .tap_targets
            .iter()
            .any(|target| matches!(target.action, TapAction::OpenPlaylist(_))));

        // Playlist detail: no demo tracks without Demo mode.
        app.set_screen(Screen::PlaylistDetail(0));
        let _ = app.tick_and_build_frame(0.016);
        assert_eq!(app.visible_rows, 0);
        assert!(!app
            .tap_targets
            .iter()
            .any(|target| matches!(target.action, TapAction::PlayPlaylist(..))));
    }

    // -- live worker end-to-end tests ---------------------------------------

    const COVER_JPEG: &[u8] = include_bytes!("../../spotifast-codec/tests/fixtures/jpeg_420.jpg");

    fn json_response(body: &str) -> LoopbackResponse {
        (200, json_headers(), body.as_bytes().to_vec())
    }

    /// `Host` header of a request, so served artwork URLs point back here.
    fn host_of(head: &str) -> String {
        head.lines()
            .find_map(|line| line.strip_prefix("Host: "))
            .unwrap_or("127.0.0.1:1")
            .trim()
            .to_string()
    }

    /// Every Web API route the live screens use, including real JPEG artwork.
    fn live_routes(head: &str) -> LoopbackResponse {
        let line = head.lines().next().unwrap_or("");
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");
        let art = format!("http://{}/art/cover.jpg", host_of(head));
        let track = |id: &str, title: &str| {
            format!(
                r#"{{"id":"{id}","uri":"spotify:track:{id}","name":"{title}","artists":[{{"id":"artist-1","name":"Artist One"}}],"album":{{"id":"album-1","name":"Album One","images":[{{"url":"{art}"}}]}},"duration_ms":180000}}"#
            )
        };
        match (method, path) {
            ("GET", "/v1/me") => json_response(r#"{"id":"user-1","display_name":"User One"}"#),
            ("GET", "/v1/me/player/recently-played") => json_response(&format!(
                r#"{{"items":[{{"track":{}}},{{"track":{}}}]}}"#,
                track("t1", "Night Drive"),
                track("t2", "Second Song")
            )),
            ("GET", "/v1/me/playlists") => json_response(&format!(
                r#"{{"items":[
                    {{"id":"p1","name":"Mix One","description":"first","owner":{{"display_name":"User One"}},"tracks":{{"total":2}},"images":[{{"url":"{art}"}}]}},
                    {{"id":"p2","name":"Mix Two","description":"second","owner":{{"display_name":"User One"}},"tracks":{{"total":1}},"images":[{{"url":"{art}"}}]}},
                    {{"id":"p3","name":"Mix Three","description":"third","owner":{{"display_name":"User One"}},"tracks":{{"total":0}},"images":[]}}
                ]}}"#
            )),
            ("GET", "/v1/me/tracks") => json_response(&format!(
                r#"{{"items":[{{"track":{}}},{{"track":{}}}]}}"#,
                track("t1", "Night Drive"),
                track("t2", "Second Song")
            )),
            ("GET", "/v1/me/albums") => json_response(&format!(
                r#"{{"items":[{{"album":{{"id":"album-1","name":"Album One","artists":[{{"name":"Artist One"}}],"release_date":"2024-05-01","images":[{{"url":"{art}"}}],"tracks":{{"items":[{}]}}}}}}]}}"#,
                track("t1", "Night Drive")
            )),
            ("GET", "/v1/search") => json_response(&format!(
                r#"{{"tracks":{{"items":[{}]}},"albums":{{"items":[{{"id":"album-1","name":"Album One","artists":[{{"name":"Artist One"}}],"images":[{{"url":"{art}"}}]}}]}},"artists":{{"items":[{{"id":"artist-1","name":"Artist One","genres":["rock"],"followers":{{"total":1234}},"images":[{{"url":"{art}"}}]}}]}},"playlists":{{"items":[{{"id":"p9","name":"Found Mix","owner":{{"display_name":"Someone"}},"images":[]}}]}}}}"#,
                track("t3", "Found Song")
            )),
            ("GET", "/v1/albums/album-1") => json_response(&format!(
                r#"{{"id":"album-1","name":"Album One","artists":[{{"name":"Artist One"}}],"release_date":"2024-05-01","images":[{{"url":"{art}"}}],"tracks":{{"items":[{}]}}}}"#,
                track("t1", "Night Drive")
            )),
            ("GET", "/v1/artists/artist-1") => json_response(&format!(
                r#"{{"id":"artist-1","name":"Artist One","genres":["rock","indie"],"followers":{{"total":1234}},"images":[{{"url":"{art}"}}]}}"#
            )),
            ("GET", "/v1/artists/artist-1/albums") => json_response(&format!(
                r#"{{"items":[
                    {{"id":"album-1","name":"Album One","artists":[{{"name":"Artist One"}}],"release_date":"2024-05-01","images":[{{"url":"{art}"}}]}},
                    {{"id":"album-2","name":"Album Two","artists":[{{"name":"Artist One"}}],"release_date":"2022-01-01","images":[]}}
                ]}}"#
            )),
            ("GET", "/v1/playlists/p1/items") => json_response(&format!(
                r#"{{"items":[{{"track":{}}}]}}"#,
                track("t1", "Night Drive")
            )),
            ("GET", "/v1/me/player/devices") => json_response(
                r#"{"devices":[
                    {"id":"dev-1","name":"Phone","type":"Smartphone","is_active":true,"is_restricted":false,"volume_percent":50},
                    {"id":"dev-2","name":"Kitchen Speaker","type":"Speaker","is_active":false,"is_restricted":false,"volume_percent":30},
                    {"id":"dev-3","name":"Locked Box","type":"Speaker","is_active":false,"is_restricted":true,"volume_percent":null}
                ]}"#,
            ),
            ("GET", "/v1/me/player") => json_response(&format!(
                r#"{{"device":{{"id":"dev-1","name":"Phone","type":"Smartphone","is_active":true,"is_restricted":false,"volume_percent":50}},"item":{},"is_playing":true,"progress_ms":30000,"shuffle_state":false,"repeat_state":"off"}}"#,
                track("t1", "Night Drive")
            )),
            ("PUT", "/v1/me/player/play")
            | ("PUT", "/v1/me/player/pause")
            | ("POST", "/v1/me/player/next")
            | ("POST", "/v1/me/player/previous")
            | ("PUT", "/v1/me/player/seek")
            | ("PUT", "/v1/me/player/shuffle")
            | ("PUT", "/v1/me/player/repeat")
            | ("PUT", "/v1/me/player/volume")
            | ("PUT", "/v1/me/player") => (204, Vec::new(), Vec::new()),
            ("GET", "/art/cover.jpg") => (
                200,
                vec![("Content-Type".to_string(), "image/jpeg".to_string())],
                COVER_JPEG.to_vec(),
            ),
            ("PUT", "/v1/me/tracks") | ("DELETE", "/v1/me/tracks") => (204, Vec::new(), Vec::new()),
            ("POST", "/v1/me/playlists") => (
                201,
                json_headers(),
                br#"{"id":"p-new","name":"Spotifast Mix 4","items":{"total":0}}"#.to_vec(),
            ),
            ("POST", "/v1/playlists/p1/items") => (
                201,
                json_headers(),
                br#"{"snapshot_id":"snapshot-1"}"#.to_vec(),
            ),
            _ => (404, Vec::new(), Vec::new()),
        }
    }

    /// App in live mode with a persisted grant and the loopback endpoints.
    fn live_app(server: &LoopbackServer) -> (TestDir, SpotifastApp) {
        use spotifast_store::model::AppSettings;
        let dir = TestDir::new("live");
        let tokens = spotifast_spotify::auth::AuthTokens {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        spotifast_spotify::auth::save_tokens(&dir.path(), &tokens).expect("save tokens");
        SettingsStore::save(
            &dir.path(),
            &AppSettings {
                demo_mode: false,
                ..AppSettings::default()
            },
        )
        .expect("save settings");
        let app = SpotifastApp::new_with_endpoints(
            dir.path(),
            server.url("/api/token"),
            server.url("/v1"),
        );
        (dir, app)
    }

    #[test]
    fn live_worker_loads_home_library_search_album_and_artist() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);

        // Home: profile recovered from /v1/me and the feed loaded off-thread.
        pump_until(&mut app, "home", |app| {
            !app.live_home.recently_played.is_empty()
        });
        assert_eq!(app.live_home.recently_played[0].title, "Night Drive");
        assert_eq!(
            app.spotify.profile().map(|profile| profile.id),
            Some("user-1".into())
        );
        assert!(
            app.home.recently_played.is_empty(),
            "demo list stays separate"
        );

        // Library: liked songs, playlists and saved albums in one worker pass.
        app.set_screen(Screen::Library);
        pump_until(&mut app, "library", |app| {
            !app.live_liked_tracks.is_empty()
                && !app.live_playlists.is_empty()
                && !app.live_albums.is_empty()
        });
        assert_eq!(app.live_liked_tracks.len(), 2);
        assert_eq!(app.live_playlists.len(), 3);
        assert_eq!(app.live_albums[0].id, "album-1");

        // Filter pills switch the live list.
        let _ = app.tick_and_build_frame(0.016);
        let pill = find_target(&app, &TapAction::LibraryFilter(LibraryFilter::Playlists));
        tap_rect(&mut app, pill);
        let _ = app.tick_and_build_frame(0.016);
        assert_eq!(app.library_filter, LibraryFilter::Playlists);

        // Opening the first playlist loads its tracks through the worker.
        let playlist_row = app
            .tap_targets
            .iter()
            .find_map(|target| match &target.action {
                TapAction::OpenLivePlaylist {
                    origin: PlaylistOrigin::Library,
                    index: 0,
                } => Some(target.rect),
                _ => None,
            })
            .expect("playlist row");
        tap_rect(&mut app, playlist_row);
        assert_eq!(app.screen(), Screen::PlaylistDetail(0));
        pump_until(&mut app, "playlist tracks", |app| {
            !app.live_playlist_tracks.is_empty()
        });
        assert_eq!(app.live_playlist_tracks[0].title, "Night Drive");

        // Search: the query is only sent after the debounce.
        app.set_screen(Screen::Search);
        for ch in "night".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert_eq!(server.request_count("GET /v1/search"), 0, "debounce first");
        pump_until(&mut app, "search", |app| app.live_search.is_some());
        assert!(!app.live_search.as_ref().unwrap().tracks.is_empty());
        assert_eq!(
            app.live_search.as_ref().unwrap().artists[0].name,
            "Artist One"
        );

        // Album detail from the search album row.
        let _ = app.tick_and_build_frame(0.016);
        let album_row = app
            .tap_targets
            .iter()
            .find_map(|target| match &target.action {
                TapAction::OpenAlbum(id) if id == "album-1" => Some(target.rect),
                _ => None,
            })
            .expect("album row");
        tap_rect(&mut app, album_row);
        pump_until(&mut app, "album", |app| app.live_album_detail.is_some());
        assert_eq!(app.live_album_detail.as_ref().unwrap().id, "album-1");
        assert_eq!(app.live_album_detail.as_ref().unwrap().tracks.len(), 1);

        // Artist detail from the album's artist link.
        let _ = app.tick_and_build_frame(0.016);
        let artist_link = app
            .tap_targets
            .iter()
            .find_map(|target| match &target.action {
                TapAction::OpenArtist(_) => Some(target.rect),
                _ => None,
            })
            .expect("artist link");
        tap_rect(&mut app, artist_link);
        pump_until(&mut app, "artist", |app| app.live_artist_detail.is_some());
        let detail = app.live_artist_detail.as_ref().unwrap();
        assert_eq!(detail.artist.name, "Artist One");
        assert_eq!(detail.artist.followers, 1234);
        assert_eq!(detail.albums.len(), 2);

        // Discography opens another album.
        let _ = app.tick_and_build_frame(0.016);
        let album_two = app
            .tap_targets
            .iter()
            .find_map(|target| match &target.action {
                TapAction::OpenAlbum(id) if id == "album-2" => Some(target.rect),
                _ => None,
            })
            .expect("discography album");
        tap_rect(&mut app, album_two);
        assert_eq!(app.screen(), Screen::AlbumDetail("album-2".into()));
    }

    #[test]
    fn live_artwork_is_fetched_decoded_resized_and_rendered() {
        use spotifast_codec::image::{decode_auto, resize_bilinear};

        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        pump_until(&mut app, "home", |app| {
            !app.live_home.recently_played.is_empty()
        });
        // Layout requests the artwork; the worker downloads and decodes it.
        pump_until(&mut app, "artwork", |app| {
            !app.textures.live_by_url.is_empty()
        });
        assert!(server.request_count("GET /art/cover.jpg") >= 1);

        let uploads = app.take_pending_texture_uploads();
        let expected = resize_bilinear(
            &decode_auto(COVER_JPEG).expect("fixture decodes"),
            crate::worker::ARTWORK_TEXTURE_SIZE,
            crate::worker::ARTWORK_TEXTURE_SIZE,
        );
        let (_, image) = uploads
            .iter()
            .find(|(_, image)| image.width == crate::worker::ARTWORK_TEXTURE_SIZE)
            .expect("decoded live artwork was queued for upload");
        assert_eq!(image, &expected, "real JPEG decoded, not procedural art");
        assert!(
            app.textures.demo_by_seed.is_empty(),
            "live mode never creates procedural demo art"
        );

        // The real artwork renders through the software renderer.
        let mut renderer = SoftwareRenderer::new(540, 960);
        for (id, image) in uploads {
            renderer.upload_texture(id, &image);
        }
        let (draw_list, _) = app.tick_and_build_frame(0.0);
        let frame = renderer.render(draw_list);
        let lit = frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 12 || px[1] > 12 || px[2] > 12)
            .count();
        assert!(lit > 1_000, "rendered frame only lit {lit} pixels");
    }

    #[test]
    fn playlist_detail_header_follows_the_open_id_across_reorders() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.spotify
            .update_settings(|settings| settings.demo_mode = false);
        let playlist = |id: &str, name: &str| spotifast_store::model::Playlist {
            id: id.into(),
            name: name.into(),
            ..Default::default()
        };
        app.live_playlists = vec![playlist("A", "Playlist A"), playlist("B", "Playlist B")];
        // "B" is open while the list still has it at index 1.
        app.live_playlist_open = Some("B".into());
        app.set_screen(Screen::PlaylistDetail(0));

        // A stale index must never select the header of a different playlist.
        assert_eq!(app.detail_playlist(0).map(|pl| pl.id.as_str()), Some("B"));

        // A late Library refresh reorders the list: the open id still wins.
        app.live_playlists.swap(0, 1);
        assert_eq!(app.detail_playlist(0).map(|pl| pl.id.as_str()), Some("B"));
        assert_eq!(app.detail_playlist(1).map(|pl| pl.id.as_str()), Some("B"));

        // Closing the playlist falls back to the placeholder, never to A.
        app.live_playlist_open = None;
        assert_eq!(app.detail_playlist(0).map(|pl| pl.id.as_str()), None);
    }

    #[test]
    fn like_toggle_is_optimistic_and_reverts_on_api_error() {
        let server = LoopbackServer::spawn(|head| {
            let line = head.lines().next().unwrap_or("");
            if line.starts_with("DELETE /v1/me/tracks?ids=t1") {
                (
                    500,
                    json_headers(),
                    br#"{"error":{"status":500,"message":"boom"}}"#.to_vec(),
                )
            } else {
                live_routes(head)
            }
        });
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        pump_until(&mut app, "library", |app| app.live_liked_tracks.len() >= 2);
        let _ = app.tick_and_build_frame(0.016);

        // Saved tracks arrive liked: the heart starts filled (Rule 1).
        assert!(app.live_liked_tracks.iter().all(|track| track.liked));

        // First row: liked -> optimistic unlike -> DELETE 500 -> reverted.
        let heart = find_target(&app, &TapAction::LiveLike(LiveSource::LibraryLiked, 0));
        tap_rect(&mut app, heart);
        assert!(
            !app.live_liked_tracks[0].liked,
            "optimistic flip is immediate"
        );
        pump_until(&mut app, "revert", |app| app.pending_likes.is_empty());
        assert!(
            app.live_liked_tracks[0].liked,
            "an API error reverts the optimistic flip"
        );
        assert_eq!(server.request_count("DELETE /v1/me/tracks"), 1);
        assert_eq!(
            app.live_status.as_deref(),
            Some("Spotify API request failed")
        );

        // Second row: liked -> DELETE 204 -> stays unliked.
        let _ = app.tick_and_build_frame(0.016);
        let heart = find_target(&app, &TapAction::LiveLike(LiveSource::LibraryLiked, 1));
        tap_rect(&mut app, heart);
        assert!(!app.live_liked_tracks[1].liked);
        pump_until(&mut app, "unlike confirmed", |app| {
            app.pending_likes.is_empty()
        });
        assert!(!app.live_liked_tracks[1].liked);
        assert_eq!(server.request_count("DELETE /v1/me/tracks"), 2);
        assert_eq!(
            server.request_count("PUT /v1/me/tracks"),
            0,
            "liked rows never re-save an already saved track"
        );
    }

    #[test]
    fn like_toggle_reverts_on_rate_limit_with_fixed_message() {
        let server = LoopbackServer::spawn(|head| {
            let line = head.lines().next().unwrap_or("");
            if line.starts_with("DELETE /v1/me/tracks") {
                (
                    429,
                    vec![("Retry-After".to_string(), "1".to_string())],
                    br#"{"error":{"status":429,"reason":"QUOTA_EXCEEDED"}}"#.to_vec(),
                )
            } else {
                live_routes(head)
            }
        });
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        pump_until(&mut app, "library", |app| !app.live_liked_tracks.is_empty());
        let _ = app.tick_and_build_frame(0.016);

        assert!(app.live_liked_tracks[0].liked);
        let heart = find_target(&app, &TapAction::LiveLike(LiveSource::LibraryLiked, 0));
        tap_rect(&mut app, heart);
        assert!(!app.live_liked_tracks[0].liked, "optimistic unlike");
        pump_until(&mut app, "rate limit", |app| app.pending_likes.is_empty());
        assert!(app.live_liked_tracks[0].liked, "429 reverts the flip");
        assert_eq!(app.live_status.as_deref(), Some("Rate limited. Wait 1s"));
    }

    #[test]
    fn a_dead_worker_reverts_like_and_resolves_login_without_hanging() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.worker = DataWorker::disconnected_for_tests();
        app.spotify
            .update_settings(|settings| settings.demo_mode = false);

        // A like that cannot be dispatched is reverted, not left pending.
        let track = app.liked_tracks[0].clone();
        app.live_liked_tracks = vec![track.clone()];
        let _ = app.perform_action(
            TapAction::LiveLike(LiveSource::LibraryLiked, 0),
            Rect::new(0.0, 0.0, 10.0, 10.0),
            0.0,
        );
        assert!(app.pending_likes.is_empty());
        assert_eq!(app.live_liked_tracks[0].liked, track.liked);
        assert_eq!(app.live_status.as_deref(), Some("Live data unavailable"));

        // Artwork that cannot be requested is not left in flight forever.
        let url = "https://img.example/x.jpg";
        app.artwork_for(Some(url), Rect::new(0.0, 0.0, 10.0, 10.0), 0.0);
        assert!(!app.textures.in_flight.contains(url));
        assert!(app.textures.failed.contains(url));

        // A deep link with no worker resolves the login as an error.
        app.account_status = AccountStatus::AuthInProgress;
        app.login_in_flight = true;
        app.pending_login_state = Some("state".to_string());
        let _ = app.handle_input(InputEvent::DeepLink(
            "spotifast://callback?code=c&state=state".to_string(),
        ));
        assert!(!app.login_in_flight);
        assert!(app.pending_login_state.is_none());
        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
    }

    #[test]
    fn create_playlist_and_add_track_hit_the_live_endpoints() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        pump_until(&mut app, "library", |app| !app.live_playlists.is_empty());
        let _ = app.tick_and_build_frame(0.016);

        let new_playlist = find_target(&app, &TapAction::NewPlaylist);
        tap_rect(&mut app, new_playlist);
        pump_until(&mut app, "playlist created", |app| {
            app.live_playlists
                .iter()
                .any(|playlist| playlist.id == "p-new")
        });
        assert_eq!(server.request_count("POST /v1/me/playlists"), 1);
        assert_eq!(app.library_filter, LibraryFilter::Playlists);
        assert_eq!(app.live_status.as_deref(), Some("Playlist created"));

        // Album track -> the picker names the target playlist.
        app.set_screen(Screen::AlbumDetail("album-1".into()));
        pump_until(&mut app, "album", |app| app.live_album_detail.is_some());
        let _ = app.tick_and_build_frame(0.016);
        let (track_uri, button) = app
            .tap_targets
            .iter()
            .find_map(|target| match &target.action {
                TapAction::ChoosePlaylistFor(track_uri) => Some((track_uri.clone(), target.rect)),
                _ => None,
            })
            .expect("save-to-playlist button");
        assert_eq!(track_uri, "spotify:track:t1");
        tap_rect(&mut app, button);
        let _ = app.tick_and_build_frame(0.016);
        assert!(matches!(app.screen, Screen::AddToPlaylist(_)));
        let (playlist_id, picked_uri, row) = app
            .tap_targets
            .iter()
            .find_map(|target| match &target.action {
                TapAction::AddTrackToPlaylist {
                    playlist_id,
                    track_uri,
                } => Some((playlist_id.clone(), track_uri.clone(), target.rect)),
                _ => None,
            })
            .expect("playlist picker row");
        assert_eq!(playlist_id, "p1");
        assert_eq!(picked_uri, track_uri);
        tap_rect(&mut app, row);
        pump_until(&mut app, "track added", |app| {
            app.live_status.as_deref() == Some("Added to playlist")
        });
        assert_eq!(server.request_count("POST /v1/playlists/p1/items"), 1);
        // The picker returns to the album it was opened from.
        assert!(matches!(app.screen, Screen::AlbumDetail(_)));
    }

    #[test]
    fn stale_worker_results_after_logout_never_reach_the_new_session() {
        // The tracks route stalls so the library load is still in flight when
        // the logout lands.
        let server = LoopbackServer::spawn(|head| {
            let line = head.lines().next().unwrap_or("");
            if line.starts_with("GET /v1/me/tracks") {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            live_routes(head)
        });
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        std::thread::sleep(std::time::Duration::from_millis(30));

        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let account = find_target(&app, &TapAction::AccountAction);
        tap_rect(&mut app, account);
        assert!(!app.spotify.is_logged_in());
        let generation_after_logout = app.current_gen();

        // The delayed response arrives now: same channel, older generation.
        std::thread::sleep(std::time::Duration::from_millis(350));
        let _ = app.tick_and_build_frame(0.016);
        assert!(
            app.live_liked_tracks.is_empty(),
            "old account data leaked into the new session"
        );
        assert!(app.live_playlists.is_empty());
        assert_eq!(app.current_gen(), generation_after_logout);
    }

    #[test]
    fn live_track_tap_sends_remote_play_and_never_starts_the_demo_synth() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        pump_until(&mut app, "home", |app| {
            !app.live_home.recently_played.is_empty()
        });
        let _ = app.tick_and_build_frame(0.016);

        let row = find_target(&app, &TapAction::LivePlay(LiveSource::HomeRecent, 0));
        tap_rect(&mut app, row);
        // Remote control never plays in-app audio.
        assert!(app.now_playing.is_none(), "live tap must not play anything");
        assert!(!app.playback_snapshot().playing);
        assert!(app.textures.demo_by_seed.is_empty());

        pump_until(&mut app, "remote play", |_| {
            server.request_count("PUT /v1/me/player/play") == 1
        });
        let requests = server.requests();
        let play = requests
            .iter()
            .find(|request| request.starts_with("PUT /v1/me/player/play"))
            .expect("play request recorded");
        // The tapped track's URI is what the active device is asked to play.
        assert!(play.contains(r#""uris":["spotify:track:t1"]"#), "{play}");
    }

    #[test]
    fn live_now_playing_is_remote_control_and_never_starts_audio() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);

        app.set_screen(Screen::NowPlaying);
        pump_until(&mut app, "remote state", |app| {
            app.remote()
                .is_some_and(|state| state.playback.is_some() && !state.devices.is_empty())
        });
        let state = app.remote().expect("remote mode");
        assert_eq!(state.devices.len(), 3);
        assert_eq!(
            state
                .playback
                .as_ref()
                .unwrap()
                .device
                .as_ref()
                .unwrap()
                .name,
            "Phone"
        );
        // Explicit remote label with the active device name (Rule 1).
        assert_eq!(app.remote_device_label(), "REMOTE CONTROL · Phone");
        // The remote track is shown, but nothing is played inside the app.
        assert_eq!(app.current_track().unwrap().title, "Night Drive");
        assert!(app.now_playing.is_none());
        assert!(!app.playback_snapshot().playing);
        assert!(!app.audio_engine().snapshot().playing);

        let _ = app.tick_and_build_frame(0.016);
        assert!(app
            .tap_targets
            .iter()
            .any(|target| matches!(target.action, TapAction::PlayPause)));
        assert!(app.tap_targets.iter().any(
            |target| matches!(&target.action, TapAction::TransferDevice(id) if id == "dev-2")
        ));
        // A restricted device is not tappable.
        assert!(!app.tap_targets.iter().any(
            |target| matches!(&target.action, TapAction::TransferDevice(id) if id == "dev-3")
        ));
    }

    #[test]
    fn live_remote_controls_hit_the_exact_endpoints() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::NowPlaying);
        pump_until(&mut app, "remote state", |app| {
            app.remote()
                .is_some_and(|state| state.playback.is_some() && !state.devices.is_empty())
        });
        let _ = app.tick_and_build_frame(0.016);

        // Transport: the device reports playing, so the button pauses.
        let target = find_target(&app, &TapAction::PlayPause);
        tap_rect(&mut app, target);
        pump_until(&mut app, "pause", |_| {
            server.request_count("PUT /v1/me/player/pause") == 1
        });
        let target = find_target(&app, &TapAction::NextTrack);
        tap_rect(&mut app, target);
        pump_until(&mut app, "next", |_| {
            server.request_count("POST /v1/me/player/next") == 1
        });
        let target = find_target(&app, &TapAction::PrevTrack);
        tap_rect(&mut app, target);
        pump_until(&mut app, "previous", |_| {
            server.request_count("POST /v1/me/player/previous") == 1
        });
        let target = find_target(&app, &TapAction::SeekBar);
        tap_rect(&mut app, target);
        pump_until(&mut app, "seek", |_| {
            server.request_count("PUT /v1/me/player/seek") == 1
        });
        let target = find_target(&app, &TapAction::ToggleShuffle);
        tap_rect(&mut app, target);
        pump_until(&mut app, "shuffle", |_| {
            server.request_count("PUT /v1/me/player/shuffle?state=true") == 1
        });
        let target = find_target(&app, &TapAction::ToggleRepeat);
        tap_rect(&mut app, target);
        pump_until(&mut app, "repeat", |_| {
            server.request_count("PUT /v1/me/player/repeat?state=context") == 1
        });
        let target = find_target(&app, &TapAction::VolumeUp);
        tap_rect(&mut app, target);
        pump_until(&mut app, "volume", |_| {
            server.request_count("PUT /v1/me/player/volume?volume_percent=60") == 1
        });
        let transfer = find_target(&app, &TapAction::TransferDevice("dev-2".into()));
        tap_rect(&mut app, transfer);
        pump_until(&mut app, "transfer", |_| {
            server.request_count("PUT /v1/me/player ") == 1
        });
        let requests = server.requests();
        let transfer = requests
            .iter()
            .find(|request| request.starts_with("PUT /v1/me/player "))
            .expect("transfer request recorded");
        assert!(transfer.contains(r#""device_ids":["dev-2"]"#), "{transfer}");
    }

    #[test]
    fn now_playing_polls_playback_state_every_four_seconds() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::NowPlaying);
        pump_until(&mut app, "remote state", |app| {
            app.remote()
                .is_some_and(|state| state.playback.is_some() && !state.state_in_flight)
        });
        let before = server.request_count("GET /v1/me/player ");

        // Pretend the last poll is older than the interval: one fires.
        if let Some(state) = app.remote_mut() {
            state.last_poll = Some(Instant::now() - Duration::from_secs(5));
        }
        pump_until(&mut app, "second poll", |_| {
            server.request_count("GET /v1/me/player ") > before
        });
        pump_until(&mut app, "poll applied", |app| {
            app.remote().is_some_and(|state| !state.state_in_flight)
        });
        let after = server.request_count("GET /v1/me/player ");

        // A rate-limited state pauses polling until the cooldown.
        if let Some(state) = app.remote_mut() {
            state.last_poll = Some(Instant::now() - Duration::from_secs(5));
            state.rate_limit = Some((Instant::now(), Duration::from_secs(30)));
        }
        for _ in 0..5 {
            let _ = app.tick_and_build_frame(0.016);
        }
        assert_eq!(server.request_count("GET /v1/me/player "), after);
    }

    #[test]
    fn remote_404_shows_the_fixed_no_device_notice() {
        let server = LoopbackServer::spawn(|head| {
            let line = head.lines().next().unwrap_or("");
            let path = line
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .split('?')
                .next()
                .unwrap_or("");
            if path == "/v1/me/player" || path == "/v1/me/player/devices" {
                (
                    404,
                    json_headers(),
                    br#"{"error":{"status":404,"message":"NO_ACTIVE_DEVICE <script>attack</script>"}}"#
                        .to_vec(),
                )
            } else {
                live_routes(head)
            }
        });
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::NowPlaying);
        pump_until(&mut app, "no device notice", |app| {
            app.live_status.is_some()
        });

        assert_eq!(
            app.live_status.as_deref(),
            Some("No active Spotify device — open Spotify on a device to remote control"),
            "fixed message, never the server text (R-UI-1)"
        );
        assert!(!app.live_status.as_deref().unwrap().contains("attack"));
        // A 404 means nothing is active: no remote track is kept.
        assert!(app.remote().unwrap().playback.is_none());
    }

    #[test]
    fn logout_clears_remote_state_and_discards_late_worker_results() {
        let server = LoopbackServer::spawn(|head| {
            let line = head.lines().next().unwrap_or("");
            if line.starts_with("PUT /v1/me/player/") {
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            live_routes(head)
        });
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::NowPlaying);
        pump_until(&mut app, "remote state", |app| {
            app.remote()
                .is_some_and(|state| state.playback.is_some() && !state.devices.is_empty())
        });
        let _ = app.tick_and_build_frame(0.016);

        // Queue a remote command whose HTTP request stalls in the server.
        let target = find_target(&app, &TapAction::PlayPause);
        tap_rect(&mut app, target);

        // Log out while it is in flight.
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let target = find_target(&app, &TapAction::AccountAction);
        tap_rect(&mut app, target);
        assert!(!app.spotify.is_logged_in());
        let generation = app.current_gen();
        // The mode stays remote (demo is off) but every remote field is gone.
        assert!(app.remote().is_some());
        assert!(app.remote().unwrap().devices.is_empty());
        assert!(app.remote().unwrap().playback.is_none());
        assert!(app.live_status.is_none());

        // The stalled command result arrives now: older generation, dropped.
        std::thread::sleep(std::time::Duration::from_millis(350));
        let _ = app.tick_and_build_frame(0.016);
        assert!(app.remote().unwrap().devices.is_empty());
        assert!(app.remote().unwrap().playback.is_none());
        assert!(app.live_status.is_none());
        assert_eq!(app.current_gen(), generation);
    }

    #[test]
    fn refused_dispatch_keeps_an_earlier_pending_rollback_record() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::NowPlaying);
        pump_until(&mut app, "remote state", |app| {
            app.remote().is_some_and(|state| state.playback.is_some())
        });

        // An earlier shuffle command is still pending: its baseline is kept.
        if let Some(state) = app.remote_mut() {
            state.shuffle = false;
        }
        assert!(app.remember_remote_controls(RemoteCommand::SetShuffle));

        // A grant without the playback scopes refuses the next dispatch.
        let mut tokens = app.spotify.tokens().expect("logged in");
        tokens.scope = "user-read-private".into();
        app.spotify.restore_tokens(tokens);

        app.perform_action(TapAction::ToggleShuffle, Rect::new(0.0, 0.0, 1.0, 1.0), 0.5);

        // The refused tap must not retire the earlier command's record:
        // otherwise a later 429 could not restore its optimistic change.
        assert_eq!(app.remote().unwrap().revert.len(), 1);
        assert!(!app.remote().unwrap().shuffle);
    }

    #[test]
    fn invalid_grant_signs_out_with_a_fixed_message() {
        use spotifast_store::model::AppSettings;

        let server = LoopbackServer::spawn(|head| {
            let line = head.lines().next().unwrap_or("");
            if line.starts_with("POST /api/token") {
                (
                    400,
                    json_headers(),
                    br#"{"error":"invalid_grant","error_description":"Refresh token revoked for user secret"}"#
                        .to_vec(),
                )
            } else {
                live_routes(head)
            }
        });
        let dir = TestDir::new("invalid-grant");
        let expired = spotifast_spotify::auth::AuthTokens {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: 1,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        spotifast_spotify::auth::save_tokens(&dir.path(), &expired).expect("save tokens");
        SettingsStore::save(
            &dir.path(),
            &AppSettings {
                demo_mode: false,
                ..AppSettings::default()
            },
        )
        .expect("save settings");
        let mut app = SpotifastApp::new_with_endpoints(
            dir.path(),
            server.url("/api/token"),
            server.url("/v1"),
        );
        app.resize(540, 960, 1.0);

        pump_until(&mut app, "auth error", |app| {
            matches!(app.account_status, AccountStatus::AuthError(_))
        });
        assert_eq!(
            app.account_status,
            AccountStatus::AuthError("Session expired. Sign in again.".to_string()),
            "fixed message, never the server text"
        );
        assert!(!app.spotify.is_logged_in());
        assert!(app.live_liked_tracks.is_empty());
        assert!(!dir.path().join("tokens.bin").exists());
    }

    #[test]
    fn notice_wraps_long_messages_into_two_lines() {
        let message = "No active Spotify device — open Spotify on a device to remote control";
        let (first, rest) = wrap_notice(message, 300.0);
        assert!(!first.is_empty());
        assert!(!rest.is_empty());
        assert!(font::measure_text(&first, 1.0) <= 300.0, "{first}");
        assert_eq!(
            format!("{first} {rest}").split_whitespace().count(),
            message.split_whitespace().count()
        );
        let (short, none) = wrap_notice("Sign in required", 300.0);
        assert_eq!(short, "Sign in required");
        assert!(none.is_empty());
    }

    #[test]
    fn cold_start_stays_fast_with_the_worker() {
        let dir = TestDir::new("cold-start");
        // Best of a few runs: parallel test load must not inflate the number.
        let mut best = f64::MAX;
        for _ in 0..3 {
            let app = SpotifastApp::new(dir.path());
            best = best.min(app.cold_start_ms);
        }
        // The 40 ms product target is measured on release devices; debug
        // builds get a generous but still meaningful ceiling.
        let budget_ms = if cfg!(debug_assertions) { 250.0 } else { 40.0 };
        assert!(best < budget_ms, "cold start {best} ms");
    }
}
