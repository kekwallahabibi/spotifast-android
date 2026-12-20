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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use spotifast_audio::engine::{AudioEngine, PlaybackSnapshot};
use spotifast_codec::image::RgbaImage;
use spotifast_spotify::client::SpotifyClient;
use spotifast_spotify::SpotifyError;
use spotifast_store::demo_data::{build_stress_liked_tracks, generate_procedural_album_art};
use spotifast_store::model::{AppSettings, HomeFeed, Playlist, RepeatMode, Track, UserProfile};
use spotifast_store::secure_file::SettingsStore;

use crate::draw_list::{ClipRect, DrawCmd, DrawKind, DrawList};
use crate::font;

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

/// A top-level screen. `PlaylistDetail` carries an index into the app's
/// playlist list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Screen {
    Home,
    Search,
    Library,
    PlaylistDetail(usize),
    NowPlaying,
    Settings,
}

impl Screen {
    fn is_tab(self) -> bool {
        matches!(
            self,
            Screen::Home | Screen::Search | Screen::Library | Screen::Settings
        )
    }

    fn scroll_slot(self) -> usize {
        match self {
            Screen::Home => 0,
            Screen::Search => 1,
            Screen::Library => 2,
            Screen::PlaylistDetail(_) => 3,
            Screen::NowPlaying => 4,
            Screen::Settings => 5,
        }
    }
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

const ART_SIZE: u32 = 96;
const MAX_ART_TEXTURES: u32 = 96;

/// Bounded procedural album-art texture pool keyed by a 32-bit seed.
struct TextureRegistry {
    by_key: HashMap<u32, u32>,
    pending: Vec<(u32, RgbaImage)>,
    next_id: u32,
}

impl TextureRegistry {
    fn new() -> Self {
        Self {
            by_key: HashMap::new(),
            pending: vec![(font::ATLAS_TEXTURE_ID, font::atlas_image().clone())],
            next_id: 2,
        }
    }

    /// Returns the texture id for `seed`, generating the art on first use.
    fn get_or_create(&mut self, seed: u32) -> u32 {
        let key = seed % MAX_ART_TEXTURES;
        if let Some(&id) = self.by_key.get(&key) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        let art = generate_procedural_album_art(seed, ART_SIZE);
        self.pending.push((id, art));
        self.by_key.insert(key, id);
        id
    }

    fn take_pending(&mut self) -> Vec<(u32, RgbaImage)> {
        std::mem::take(&mut self.pending)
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
// Six settings rows (two toggles, client id, account, feedback, disk cache)
// plus the telemetry block and footer.
const SETTINGS_CONTENT_H: f32 = 6.0 * SETTINGS_ROW_H + 150.0;

// ---------------------------------------------------------------------------
// The application
// ---------------------------------------------------------------------------

/// The whole UI: state, input handling, audio and frame building.
pub struct SpotifastApp {
    width: u32,
    height: u32,
    dpi: f32,
    screen: Screen,
    history: Vec<Screen>,
    home: HomeFeed,
    playlists: Vec<Playlist>,
    liked_tracks: Vec<Track>,
    now_playing: Option<Track>,
    search_query: String,
    search_filtered: Vec<usize>,
    search_focused: bool,
    scroll: [ScrollState; 6],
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
    audio: Arc<AudioEngine>,
    spotify: SpotifyClient,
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
        let mut spotify = SpotifyClient::new(data_dir, settings);
        // Corruption must never panic the app: it becomes a visible status.
        let account_status = match spotify.restore_persisted_session() {
            Ok(true) => AccountStatus::LoggedIn(spotify.profile().unwrap_or_default()),
            Ok(false) => AccountStatus::LoggedOut,
            Err(err) => {
                AccountStatus::AuthError(format!("Saved session could not be loaded: {err}"))
            }
        };
        // P0 only renders demo content; live content would be a blocking
        // network call for screens that show a placeholder.
        let (home, playlists) = if spotify.settings.demo_mode {
            (spotify.load_home_feed(), spotify.load_playlists())
        } else {
            (HomeFeed::default(), Vec::new())
        };
        let liked_tracks = build_stress_liked_tracks(10_000);
        let audio = Arc::new(AudioEngine::new());
        let width = 1080u32;
        let height = 1920u32;
        let mut draw_list = DrawList::new(width, height);
        draw_list.clear_color = COLOR_BG;
        let mut textures = TextureRegistry::new();
        // Warm the cover-art pool so the very first frame is already rich.
        for playlist in &playlists {
            textures.get_or_create(seed_for(&playlist.id));
        }
        textures.get_or_create(seed_for("hero-discover"));
        for album_index in 0..8u32 {
            textures.get_or_create(seed_for(&format!("album-{album_index}")));
        }
        let mut app = Self {
            width,
            height,
            dpi: 1.0,
            screen: Screen::Home,
            history: Vec::new(),
            home,
            playlists,
            liked_tracks,
            now_playing: None,
            search_query: String::new(),
            search_filtered: Vec::new(),
            search_focused: false,
            scroll: [ScrollState::default(); 6],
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
            audio,
            spotify,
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
        for screen in 0..6 {
            let max = self.max_scroll_for_slot(screen);
            self.scroll[screen].offset = self.scroll[screen].offset.clamp(0.0, max);
        }
        self.dirty = true;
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
                if self.pointer.travel > 4.0 && self.can_scroll() {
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
                if self.can_scroll() {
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
                    self.spotify.settings.client_id.push(ch);
                    self.dirty = true;
                } else if self.screen == Screen::Search {
                    self.search_focused = true;
                    self.search_query.push(ch);
                    self.refilter_search();
                    self.dirty = true;
                }
            }
            InputEvent::Backspace => {
                if self.client_id_focused && self.spotify.settings.client_id.pop().is_some() {
                    self.dirty = true;
                } else if self.screen == Screen::Search && self.search_focused {
                    self.search_query.pop();
                    self.refilter_search();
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
                } else {
                    actions.push(PlatformAction::RequestExit);
                }
                self.dirty = true;
            }
            InputEvent::DeepLink(uri) => {
                let result = self.spotify.handle_oauth_redirect(&uri);
                if self.apply_oauth_redirect_result(result).is_err() {
                    // The clean, token-free message is already in
                    // `account_status` and rendered by the settings screen.
                    self.dirty = true;
                }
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
        let playing = self.snapshot.playing;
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

    /// Switches the active screen (used by tests and screenshot tooling).
    pub fn set_screen(&mut self, screen: Screen) {
        let previous = self.screen;
        if matches!(screen, Screen::PlaylistDetail(i) if i >= self.playlists.len()) {
            return;
        }
        if screen != Screen::Settings && self.client_id_focused {
            self.client_id_focused = false;
            self.persist_settings();
        }
        self.screen = screen;
        if self.content_stale
            && matches!(
                self.screen,
                Screen::Home | Screen::Library | Screen::Search | Screen::PlaylistDetail(_)
            )
        {
            // Deferred reload: never do content work while a non-content
            // screen (Settings) is visible.
            self.reload_content();
            self.content_stale = false;
        }
        if screen.is_tab() {
            self.history.clear();
            if screen != Screen::Search {
                self.search_focused = false;
            }
        } else if previous != screen {
            self.history.push(previous);
        }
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
        self.screen
    }

    /// Current playback snapshot (position, RMS, playing state).
    pub fn playback_snapshot(&self) -> PlaybackSnapshot {
        self.snapshot.clone()
    }

    /// Records the outcome of an OAuth redirect in the account UI state.
    ///
    /// Returns the clean, token-free error text on failure; the same message
    /// is stored in [`AccountStatus::AuthError`] for the settings screen.
    fn apply_oauth_redirect_result(
        &mut self,
        result: Result<UserProfile, SpotifyError>,
    ) -> Result<UserProfile, String> {
        self.pending_login_state = None;
        match result {
            Ok(profile) => {
                self.account_status = AccountStatus::LoggedIn(profile.clone());
                self.settings_error = None;
                self.session_warning = None;
                self.profile_warning = false;
                self.dirty = true;
                Ok(profile)
            }
            Err(err) => {
                let message = auth_error_text(&err);
                if self.spotify.is_logged_in() {
                    // The grant is saved; only the identity is unverified.
                    // Never claim the login failed while the token is live.
                    self.account_status =
                        AccountStatus::LoggedIn(self.spotify.profile().unwrap_or_default());
                    self.session_warning =
                        Some(format!("{message} Profile unavailable, retry later."));
                    self.profile_warning = true;
                } else {
                    self.account_status = AccountStatus::AuthError(message.clone());
                }
                self.dirty = true;
                Err(message)
            }
        }
    }

    /// Handles an OAuth redirect end to end against explicit endpoints.
    ///
    /// Exposed so integration tests can run the whole
    /// Settings -> Login -> DeepLink -> `/v1/me` -> restart flow against a
    /// loopback server. On success the profile is shown as logged in; on
    /// failure the clean error message is shown and no login is faked.
    pub fn handle_oauth_callback_at(
        &mut self,
        token_url: &str,
        api_base: &str,
        uri: &str,
    ) -> Result<UserProfile, String> {
        let result = self
            .spotify
            .handle_oauth_redirect_at(token_url, api_base, uri);
        self.apply_oauth_redirect_result(result)
    }

    /// Reloads the content lists for the current demo/account mode.
    ///
    /// Demo mode is served from synthetic data; with it off, P0 renders an
    /// honest placeholder, so no blocking network load is started for content
    /// the screen does not show.
    fn reload_content(&mut self) {
        if self.spotify.settings.demo_mode {
            self.home = self.spotify.load_home_feed();
            self.playlists = self.spotify.load_playlists();
        } else {
            self.home = HomeFeed::default();
            self.playlists.clear();
        }
        for playlist in &self.playlists {
            self.textures.get_or_create(seed_for(&playlist.id));
        }
        self.refilter_search();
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
                if self.spotify.is_logged_in() {
                    self.account_status =
                        AccountStatus::LoggedIn(self.spotify.profile().unwrap_or_default());
                } else if matches!(self.account_status, AccountStatus::AuthInProgress) {
                    // A browser round-trip that produced no session (denied
                    // or malformed callback) must not leave the UI waiting.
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
        if self.now_playing.is_some() && self.screen != Screen::NowPlaying {
            MINI_H
        } else {
            0.0
        }
    }

    fn content_rect(&self) -> Rect {
        Rect::new(
            0.0,
            HEADER_H,
            self.vw(),
            (self.vh() - HEADER_H - self.tab_height() - self.mini_height()).max(0.0),
        )
    }

    fn is_scrollable(&self) -> bool {
        self.max_scroll() > 0.5
    }

    fn can_scroll(&self) -> bool {
        self.screen != Screen::NowPlaying && self.is_scrollable()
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
            0 => HOME_CONTENT_H,
            1 => {
                if self.search_query.is_empty() {
                    SEARCH_BROWSE_H
                } else {
                    64.0 + self.search_filtered.len() as f32 * ROW_H
                }
            }
            2 => LIB_BANNER_H + self.liked_tracks.len() as f32 * ROW_H,
            3 => self.playlist_detail_height(),
            4 => 0.0,
            _ => SETTINGS_CONTENT_H,
        };
        (content - viewport).max(0.0)
    }

    fn playlist_detail_height(&self) -> f32 {
        match self.screen {
            Screen::PlaylistDetail(index) => self
                .playlists
                .get(index)
                .map_or(0.0, |pl| 188.0 + pl.tracks.len() as f32 * ROW_H),
            _ => 0.0,
        }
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
                if let Some(track) = self.liked_tracks.get(index).cloned() {
                    self.play_track(track);
                }
            }
            TapAction::PlayHome(index) => {
                if let Some(track) = self.home.recently_played.get(index).cloned() {
                    self.play_track(track);
                }
            }
            TapAction::PlayPlaylist(playlist, position) => {
                if let Some(track) = self
                    .playlists
                    .get(playlist)
                    .and_then(|pl| pl.tracks.get(position))
                    .cloned()
                {
                    self.play_track(track);
                }
            }
            TapAction::OpenPlaylist(index) => self.set_screen(Screen::PlaylistDetail(index)),
            TapAction::PlayPause => {
                self.audio.toggle_play_pause();
            }
            TapAction::NextTrack => self.next_track(),
            TapAction::PrevTrack => self.prev_track(),
            TapAction::SeekBar => {
                let fraction = if rect.w > 0.0 {
                    ((x - rect.x) / rect.w).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let duration = self
                    .now_playing
                    .as_ref()
                    .map_or(0, |track| track.duration_ms);
                if duration > 0 {
                    self.audio.seek_ms((fraction * duration as f32) as u32);
                }
            }
            TapAction::ToggleLikeRow(index) => {
                if let Some(track) = self.liked_tracks.get_mut(index) {
                    track.liked = !track.liked;
                }
                self.sync_now_playing_like();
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
                let demo = !self.spotify.settings.demo_mode;
                self.spotify.settings.demo_mode = demo;
                if !demo {
                    // Demo playback must never keep running (or stay on the
                    // now-playing bar) once the DEMO badge is gone.
                    self.audio.stop();
                    self.now_playing = None;
                    self.snapshot = self.audio.snapshot();
                }
                // Demo and account content never share a list: the matching
                // source is reloaded lazily when a content screen opens.
                self.content_stale = true;
                self.refilter_search();
                self.persist_settings();
            }
            TapAction::TogglePerfHud => {
                self.spotify.settings.show_perf_hud = !self.spotify.settings.show_perf_hud;
                self.persist_settings();
            }
            TapAction::ToggleShuffle => self.shuffle = !self.shuffle,
            TapAction::ToggleRepeat => self.repeat_mode = self.repeat_mode.toggled(),
            TapAction::AccountAction => {
                if self.spotify.is_logged_in() {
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
                } else if self.spotify.settings.client_id.trim().is_empty() {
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
                }
            }
            TapAction::FocusSearch => {
                self.search_focused = true;
                actions.push(PlatformAction::ShowSoftKeyboard);
            }
            TapAction::ClearSearch => {
                self.search_query.clear();
                self.refilter_search();
            }
        }
        self.dirty = true;
        actions
    }

    fn refilter_search(&mut self) {
        let needle = self.search_query.to_ascii_lowercase();
        self.search_filtered.clear();
        // The only searchable data in P0 is the synthetic demo library; with
        // Demo mode off it must not be filtered or offered for playback.
        if needle.is_empty() || !self.spotify.settings.demo_mode {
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
        // The only audio source in P0 is the demo synth: never start it once
        // demo mode is off, even from a tap target laid out before the change.
        if !self.spotify.settings.demo_mode {
            return;
        }
        let seed = seed_for(&track.id);
        let duration = track.duration_ms.max(1_000);
        self.audio.play_demo_synth(track.id.clone(), seed, duration);
        self.textures.get_or_create(seed_for(&track.album_id));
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
        match self.screen {
            Screen::Home => self.draw_home(),
            Screen::Search => self.draw_search(),
            Screen::Library => self.draw_library(),
            Screen::PlaylistDetail(index) => self.draw_playlist_detail(index),
            Screen::NowPlaying => self.draw_now_playing(),
            Screen::Settings => self.draw_settings(),
        }
        // Chrome draws unclipped (new append-only clip = full viewport).
        let full = self.full_rect();
        self.set_clip(full);
        self.draw_header();
        if self.screen != Screen::NowPlaying {
            self.draw_mini_player();
            self.draw_tab_bar();
        }
        if self.spotify.settings.show_perf_hud {
            self.draw_perf_hud();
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
        let width = self.vw();
        self.gradient(
            Rect::new(0.0, 0.0, width, HEADER_H),
            0xFF18_1818,
            COLOR_BG,
            0.0,
        );
        let back = !matches!(
            self.screen,
            Screen::Home | Screen::Search | Screen::Library | Screen::Settings
        );
        if back {
            let button = Rect::new(8.0, 12.0, 32.0, 32.0);
            self.icon(DrawKind::IconBack, button, COLOR_TEXT);
            self.tap(button, TapAction::Back);
        }
        let title = match self.screen {
            Screen::Home => "Spotifast".to_string(),
            Screen::Search => "Search".to_string(),
            Screen::Library => "Your Library".to_string(),
            Screen::PlaylistDetail(index) => self
                .playlists
                .get(index)
                .map_or_else(|| "Playlist".to_string(), |pl| pl.name.clone()),
            Screen::NowPlaying => "Now Playing".to_string(),
            Screen::Settings => "Settings".to_string(),
        };
        let title_x = if back { 48.0 } else { PAD };
        self.text_bold(title_x, 18.0, &title, 1.9, COLOR_TEXT);
        if self.spotify.settings.demo_mode {
            let badge = Rect::new(
                title_x + font::measure_text_bold(&title, 1.9) + 10.0,
                17.0,
                50.0,
                21.0,
            );
            self.rect(badge, COLOR_DEMO_BADGE, 6.0);
            self.text_center_bold(badge.center().0, badge.y + 4.0, "DEMO", 1.0, 0xFF00_0000);
        }
        if matches!(self.screen, Screen::Home) {
            let gear = Rect::new(width - 44.0, 12.0, 28.0, 28.0);
            self.icon(DrawKind::IconSettings, gear, COLOR_TEXT_DIM);
            self.tap(gear, TapAction::Tab(Screen::Settings));
        }
    }

    fn draw_tab_bar(&mut self) {
        let width = self.vw();
        let top = self.vh() - TAB_H;
        self.rect(Rect::new(0.0, top, width, TAB_H), TAB_BAR_BG, 0.0);
        self.rect(Rect::new(0.0, top, width, 1.0), COLOR_DIVIDER, 0.0);
        let tabs = [
            (Screen::Home, DrawKind::IconHome, "Home"),
            (Screen::Search, DrawKind::IconSearch, "Search"),
            (Screen::Library, DrawKind::IconLibrary, "Library"),
            (Screen::Settings, DrawKind::IconSettings, "Settings"),
        ];
        let cell = width / tabs.len() as f32;
        for (index, (screen, icon, label)) in tabs.iter().enumerate() {
            let x = index as f32 * cell;
            let active = self.screen == *screen;
            let color = if active {
                COLOR_ACCENT
            } else {
                COLOR_TEXT_FAINT
            };
            let icon_rect = Rect::new(x + cell * 0.5 - 11.0, top + 9.0, 22.0, 22.0);
            self.icon(*icon, icon_rect, color);
            self.text_center(x + cell * 0.5, top + 35.0, label, 1.0, color);
            self.tap(Rect::new(x, top, cell, TAB_H), TapAction::Tab(*screen));
        }
    }

    fn draw_mini_player(&mut self) {
        let Some(track) = self.now_playing.clone() else {
            return;
        };
        let width = self.vw();
        let top = self.vh() - TAB_H - MINI_H;
        self.rect(Rect::new(0.0, top, width, MINI_H), MINI_BG, 0.0);
        let progress = if self.snapshot.duration_ms > 0 {
            (self.snapshot.position_ms as f32 / self.snapshot.duration_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.rect(
            Rect::new(0.0, top, width * progress, 2.0),
            COLOR_ACCENT,
            0.0,
        );
        let art = Rect::new(10.0, top + 9.0, 40.0, 40.0);
        let texture = self.textures.get_or_create(seed_for(&track.album_id));
        self.art(texture, art, 6.0);
        let text_x = art.right() + 10.0;
        let text_w = width - text_x - 92.0;
        self.text_max_bold(text_x, top + 12.0, &track.title, 1.2, COLOR_TEXT, text_w);
        self.text_max(
            text_x,
            top + 29.0,
            &track.artist,
            1.0,
            COLOR_TEXT_DIM,
            text_w,
        );
        let play = Rect::new(width - 66.0, top + 17.0, 24.0, 24.0);
        let pause_kind = if self.snapshot.playing {
            DrawKind::IconPause
        } else {
            DrawKind::IconPlay
        };
        self.icon(pause_kind, play, COLOR_TEXT);
        self.tap(play, TapAction::PlayPause);
        let next = Rect::new(width - 34.0, top + 17.0, 24.0, 24.0);
        self.icon(DrawKind::IconNext, next, COLOR_TEXT);
        self.tap(next, TapAction::NextTrack);
        let info = Rect::new(0.0, top, width - 92.0, MINI_H);
        self.tap(info, TapAction::Tab(Screen::NowPlaying));
    }

    // -- shared list pieces ------------------------------------------------

    fn rect_visible(&self, rect: Rect) -> bool {
        rect.intersects(&self.content_rect())
    }

    /// Renders one song row; `play` is the row-body action and `like`, when
    /// given, is the tap action for the heart button.
    fn song_row(
        &mut self,
        track: &Track,
        position: Option<usize>,
        y: f32,
        play: TapAction,
        like: Option<TapAction>,
    ) {
        let width = self.vw();
        let row = Rect::new(PAD, y, width - PAD * 2.0, ROW_H - 4.0);
        let is_current = self
            .now_playing
            .as_ref()
            .is_some_and(|current| current.id == track.id);
        if is_current {
            self.rect(row, 0x1A1D_B954, 8.0);
        }
        let art = Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0);
        let texture = self.textures.get_or_create(seed_for(&track.album_id));
        self.art(texture, art, 6.0);
        let text_x = art.right() + 10.0;
        let text_w = (row.right() - text_x - 44.0).max(24.0);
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
        let heart = Rect::new(row.right() - 36.0, row.y + 12.0, 22.0, 22.0);
        let (kind, color) = if track.liked {
            (DrawKind::IconHeartFilled, COLOR_ACCENT)
        } else {
            (DrawKind::IconHeart, COLOR_TEXT_FAINT)
        };
        self.icon(kind, heart, color);
        self.tap(row, play);
        if let Some(like) = like {
            self.tap(heart, like);
        }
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

    /// Honest empty state for Home/Library when demo content is disabled.
    ///
    /// Without Web API data there is nothing truthful to show: demo tracks
    /// must never masquerade as the user's library.
    fn draw_content_placeholder(&mut self) {
        let (title, subtitle) = if self.spotify.is_logged_in() {
            ("Signed in", "Your library is not loaded yet")
        } else {
            (
                "Sign in to Spotify",
                "Sign in under Settings or enable Demo mode",
            )
        };
        self.draw_empty_state(title, subtitle);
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
        if !self.spotify.settings.demo_mode {
            self.draw_content_placeholder();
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
            let texture = self.textures.get_or_create(seed_for("hero-discover"));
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
            let texture = self.textures.get_or_create(seed);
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
            self.song_row(&track, None, row.y, TapAction::PlayHome(index), None);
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
            let texture = self.textures.get_or_create(seed);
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
        if !self.spotify.settings.demo_mode {
            self.draw_content_placeholder();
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
                TapAction::PlayLiked(index),
                Some(TapAction::ToggleLikeRow(index)),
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
            self.text_max(
                field.x + 46.0,
                field.y + 16.0,
                &self.search_query.clone(),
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
        y += SEARCH_FIELD_H + 12.0;

        if !self.spotify.settings.demo_mode {
            // P0 has no live search yet: the demo library is the only data,
            // and it must not be listed, filtered or played when Demo mode is
            // off.
            self.draw_empty_state(
                "No live search yet",
                "Enable Demo mode or wait for P1 live search/library",
            );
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
                    TapAction::PlayLiked(track_index),
                    Some(TapAction::ToggleLikeRow(track_index)),
                );
                self.visible_rows += 1;
            }
        }
    }

    fn draw_playlist_detail(&mut self, index: usize) {
        if !self.spotify.settings.demo_mode {
            // The playlist list itself is demo content until P1 live data:
            // never show its tracks without Demo mode.
            self.draw_empty_state(
                "No live library yet",
                "Enable Demo mode or wait for P1 live search/library",
            );
            return;
        }
        let Some(playlist) = self.playlists.get(index) else {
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
            let texture = self.textures.get_or_create(seed);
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
                TapAction::PlayPlaylist(index, position),
                None,
            );
            self.visible_rows += 1;
        }
    }

    fn draw_now_playing(&mut self) {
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
        let texture = self.textures.get_or_create(seed_for(&track.album_id));
        self.art(texture, art, 14.0);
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

    fn draw_settings(&mut self) {
        let content = self.content_rect();
        let offset = self.scroll[5].offset;
        let x = PAD;
        let width = self.vw() - PAD * 2.0;
        let mut y = content.y + 10.0 - offset;

        let demo_mode = self.spotify.settings.demo_mode;
        self.settings_toggle_row(
            x,
            y,
            width,
            "Demo mode",
            demo_mode,
            TapAction::ToggleDemoMode,
        );
        y += SETTINGS_ROW_H;

        let perf_hud = self.spotify.settings.show_perf_hud;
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
        let value = format!("{} MB", self.spotify.settings.disk_cache_mb);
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
        let client_id = self.spotify.settings.client_id.clone();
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
        } else if self.spotify.settings.client_id.trim().is_empty() {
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
        let width = 132.0;
        let x = self.vw() - width - 10.0;
        let panel = Rect::new(x, HEADER_H + 8.0, width, 16.0 + lines.len() as f32 * 16.0);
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

    /// Loopback HTTP server answering the OAuth token exchange and `/v1/me`.
    struct LoopbackServer {
        address: std::net::SocketAddr,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl LoopbackServer {
        fn spawn() -> Self {
            use std::io::{Read, Write};
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::Arc;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            listener.set_nonblocking(true).expect("nonblocking");
            let address = listener.local_addr().expect("address");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_flag = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream
                                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                                .expect("read timeout");
                            let mut request = Vec::new();
                            let mut buf = [0u8; 4096];
                            loop {
                                let n = stream.read(&mut buf).unwrap_or(0);
                                request.extend_from_slice(&buf[..n]);
                                if n == 0 || request.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            let head = String::from_utf8_lossy(&request);
                            let body = if head.starts_with("POST /api/token") {
                                r#"{"access_token":"AT","token_type":"Bearer","expires_in":3600,"refresh_token":"RT"}"#
                            } else if head.starts_with("GET /v1/me") {
                                r#"{"id":"user-1","display_name":"User One","email":null}"#
                            } else {
                                ""
                            };
                            let status = if body.is_empty() {
                                "404 Not Found"
                            } else {
                                "200 OK"
                            };
                            let response = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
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
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.address, path)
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
        app.spotify.settings.demo_mode = false;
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
        for screen in screens {
            app.set_screen(screen);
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
        assert_eq!(app.spotify.settings.client_id, "client-abc");
        app.handle_input(InputEvent::Backspace);
        assert_eq!(app.spotify.settings.client_id, "client-ab");

        let actions = app.handle_input(InputEvent::BackKey);
        assert_eq!(actions, vec![PlatformAction::HideSoftKeyboard]);
        assert!(!app.client_id_focused);
        // Unfocused text input no longer edits the field.
        app.handle_input(InputEvent::TextInput('x'));
        assert_eq!(app.spotify.settings.client_id, "client-ab");

        // A restart on the same data directory restores the client id but
        // never invents a login.
        let restarted = SpotifastApp::new(dir.path());
        assert_eq!(restarted.spotify.settings.client_id, "client-ab");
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
        app.spotify.settings.client_id = "client-abc".into();
        let _ = app.spotify.try_begin_oauth_url().expect("configured");
        app.pending_login_state = app.spotify.pending_pkce().map(|pending| pending.state);
        app.account_status = AccountStatus::AuthInProgress;

        app.handle_input(InputEvent::BrowserOpenFailed);

        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
        // The dead attempt is not left on disk for a later callback.
        assert!(app.spotify.pending_pkce().is_none());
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

        assert!(!app.spotify.settings.demo_mode);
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
        let server = LoopbackServer::spawn();
        let token_url = server.url("/api/token");
        let api_base = server.url("/v1");

        let dir = TestDir::new("oauth-e2e");
        let mut app = SpotifastApp::new(dir.path());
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

        // Deep link -> token exchange -> /v1/me, exactly as the Android
        // intent path does it.
        let state = app.spotify.pending_pkce().expect("pending pkce").state;
        let redirect = format!("spotifast://callback?code=the-code&state={state}");
        let profile = app
            .handle_oauth_callback_at(&token_url, &api_base, &redirect)
            .expect("loopback login");
        assert_eq!(profile.id, "user-1");
        assert_eq!(profile.display_name, "User One");
        assert!(app.spotify.is_logged_in());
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
        let mut restarted = SpotifastApp::new(dir.path());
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
        assert!(!app.spotify.settings.demo_mode);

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
}
