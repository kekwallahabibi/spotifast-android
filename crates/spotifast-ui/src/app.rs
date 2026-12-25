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

use spotifast_audio::engine::AudioEngine;
use spotifast_codec::image::RgbaImage;
use spotifast_spotify::client::SpotifyClient;
use spotifast_spotify::SpotifyError;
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
/// Error feedback (auth failures, unreadable session).
pub const COLOR_ERROR: u32 = 0xFFE0_507A;
/// Translucent accent wash behind selected text.
const COLOR_SELECTION: u32 = 0x801D_B954;
/// Text scale of the search field (hit-testing uses the same constant).
const SEARCH_TEXT_SCALE: f32 = 1.2;
/// Text scale of the Client ID field (hit-testing uses the same constant).
const CLIENT_ID_TEXT_SCALE: f32 = 1.0;
/// Maximum clipboard text bytes (mirrors `spotifast-android::jni::MAX_CLIPBOARD_BYTES`).
const MAX_CLIPBOARD_BYTES: usize = 4096;

// ---------------------------------------------------------------------------
// Public event types
// ---------------------------------------------------------------------------

/// A top-level screen. `PlaylistDetail` carries an index into the live
/// playlist list; album and artist screens carry the Spotify id they show.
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
/// Authorize URL of an OAuth browser attempt.
///
/// `Debug` is redacted: the URL carries the OAuth `state` and
/// `code_challenge` (R-SEC-4), and events/actions are debuggable.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthorizeUrl(String);

impl AuthorizeUrl {
    pub fn new(url: impl Into<String>) -> Self {
        Self(url.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for AuthorizeUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthorizeUrl([REDACTED])")
    }
}

/// Text read from the clipboard for [`InputEvent::PasteText`].
///
/// `Debug` is redacted: a clipboard often holds passwords or one-time codes,
/// and input events are debuggable (R-SEC-3).
#[derive(Clone, PartialEq, Eq)]
pub struct ClipboardText(String);

impl ClipboardText {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ClipboardText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClipboardText([REDACTED])")
    }
}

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
    /// The platform cancelled the gesture (e.g. Android `ACTION_CANCEL`):
    /// end it without activating a tap.
    PointerCancel,
    Scroll {
        delta_y: f32,
    },
    TextInput(char),
    /// The user asked to paste (Ctrl+V / `KEYCODE_PASTE`). The platform host
    /// resolves it into [`InputEvent::PasteText`] after reading the clipboard
    /// on the UI thread; the UI itself never sees it on Android.
    PasteRequest,
    /// Whole clipboard text, inserted atomically. The platform caps its size
    /// and the UI applies the focused field's filter.
    PasteText(ClipboardText),
    /// The user asked to copy the selection (Ctrl+C). The UI answers with
    /// [`PlatformAction::WriteClipboard`] and collapses the selection to the
    /// end of the copied range.
    CopyRequest,
    /// The user asked to cut the selection (Ctrl+X): copy, then delete it.
    CutRequest,
    /// The user asked to select the whole field (Ctrl+A).
    SelectAllRequest,
    /// Move the caret one char left; `extend_selection` (Shift) extends the
    /// selection instead of collapsing it.
    CursorLeft {
        extend_selection: bool,
    },
    /// Move the caret one char right; see [`InputEvent::CursorLeft`].
    CursorRight {
        extend_selection: bool,
    },
    /// Move the caret to the start of the field; see [`InputEvent::CursorLeft`].
    CursorHome {
        extend_selection: bool,
    },
    /// Move the caret to the end of the field; see [`InputEvent::CursorLeft`].
    CursorEnd {
        extend_selection: bool,
    },
    /// Delete the char after the caret (or the selection), if any.
    DeleteForward,
    Backspace,
    BackKey,
    /// OAuth redirect URI delivered by an Android intent.
    DeepLink(String),
    /// A `spotifast://` intent arrived that is not the registered redirect
    /// URI. Carries no URI: the failure is reported with a fixed message.
    LoginCallbackRejected,
    /// The platform could not open the browser for an OAuth login. Carries
    /// the authorize URL of the failed attempt so a late failure of an older
    /// attempt cannot cancel a newer one.
    BrowserOpenFailed(AuthorizeUrl),
    /// The platform could not write the explicit Copy/Cut identified by
    /// `seq` to the clipboard. Carries no text (R-SEC-4): the UI keeps the
    /// pending edit state and restores it when the sequence matches.
    ClipboardWriteFailed(u64),
    /// The platform wrote the explicit Copy/Cut identified by `seq`; the UI
    /// drops the matching recovery record so pending records stay bounded by
    /// the platform's write queue.
    ClipboardWriteSucceeded(u64),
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
    OpenBrowser(AuthorizeUrl),
    ShowSoftKeyboard,
    HideSoftKeyboard,
    /// Read the primary clipboard on the platform's UI thread and deliver it
    /// back as [`InputEvent::PasteText`]. Emitted only for an explicit user
    /// gesture (long-press on a text field, Ctrl+V / `KEYCODE_PASTE`).
    ReadClipboard,
    /// Write text to the primary clipboard on the platform's UI thread
    /// (explicit Copy/Cut action only, never background polling; the text
    /// rides in the redacted [`ClipboardText`] and is never logged). `seq`
    /// identifies the write so a failure restores exactly its UI state.
    WriteClipboard {
        text: ClipboardText,
        seq: u64,
    },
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

/// Pointer travel (logical px) still counted as a tap, not a scroll/drag.
const TAP_SLOP: f32 = 8.0;

#[derive(Clone, Copy, Default)]
struct PointerState {
    down: bool,
    last_x: f32,
    last_y: f32,
    last_time_ms: u64,
    travel: f32,
    /// A long-press gesture already ran for this press: the release must not
    /// also run the tap action (it would re-focus/re-place the caret and
    /// re-open the IME, discarding a fresh selection).
    paste_fired: bool,
    /// A long-press selection drag is in progress: moves extend the
    /// selection instead of scrolling, until the finger lifts.
    selecting: bool,
    /// Field whose selection the drag extends.
    selecting_field: Option<TextField>,
}

/// Which of the two text fields a text-editing operation targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextField {
    ClientId,
    Search,
}

/// Caret and selection of one text field, shared by both fields: the caret
/// is a char index into the field text, `anchor` is the fixed end of a
/// selection while the caret is its moving end. All indices are char
/// indices (not bytes), clamped to the text length at every use so a
/// shrunken field can never leave a stale caret.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TextEditState {
    cursor: usize,
    anchor: Option<usize>,
}

impl TextEditState {
    /// The selection as a `(start, end)` char range, if the anchor and the
    /// caret span at least one char.
    fn selection(&self) -> Option<(usize, usize)> {
        let anchor = self.anchor?;
        if anchor == self.cursor {
            return None;
        }
        Some((anchor.min(self.cursor), anchor.max(self.cursor)))
    }

    fn clamp(&mut self, len: usize) {
        let cursor = self.cursor.min(len);
        self.cursor = cursor;
        self.anchor = self
            .anchor
            .map(|anchor| anchor.min(len))
            .filter(|&anchor| anchor != cursor);
    }

    /// Caret at the end, no selection (the unfocus/reset state).
    fn reset_end(&mut self, len: usize) {
        self.cursor = len;
        self.anchor = None;
    }

    fn select_range(&mut self, start: usize, end: usize) {
        self.anchor = Some(start);
        self.cursor = end;
    }

    fn select_all(&mut self, len: usize) {
        self.anchor = Some(0);
        self.cursor = len;
    }

    fn move_left(&mut self, extend: bool, len: usize) {
        self.clamp(len);
        if extend {
            if self.anchor.is_none() && self.selection().is_none() {
                self.anchor = Some(self.cursor);
            }
            self.cursor = self.cursor.saturating_sub(1);
        } else if let Some((start, _)) = self.selection() {
            self.cursor = start;
            self.anchor = None;
        } else {
            self.anchor = None;
            self.cursor = self.cursor.saturating_sub(1);
        }
    }

    fn move_right(&mut self, extend: bool, len: usize) {
        self.clamp(len);
        if extend {
            if self.anchor.is_none() && self.selection().is_none() {
                self.anchor = Some(self.cursor);
            }
            self.cursor = (self.cursor + 1).min(len);
        } else if let Some((_, end)) = self.selection() {
            self.cursor = end;
            self.anchor = None;
        } else {
            self.anchor = None;
            self.cursor = (self.cursor + 1).min(len);
        }
    }

    fn move_home(&mut self, extend: bool, len: usize) {
        self.clamp(len);
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.cursor);
        }
        if !extend {
            self.anchor = None;
        }
        self.cursor = 0;
    }

    fn move_end(&mut self, extend: bool, len: usize) {
        self.clamp(len);
        if extend && self.anchor.is_none() {
            self.anchor = Some(self.cursor);
        }
        if !extend {
            self.anchor = None;
        }
        self.cursor = len;
    }

    fn selected_text(&self, text: &str) -> String {
        match self.selection() {
            Some((start, end)) => text.chars().skip(start).take(end - start).collect(),
            None => String::new(),
        }
    }

    /// Deletes the selection from `text`, leaving the caret at its start.
    /// Returns whether anything was deleted.
    fn delete_selection(&mut self, text: &mut String) -> bool {
        let Some((start, end)) = self.selection() else {
            return false;
        };
        let byte_start = byte_index_of_char(text, start);
        let byte_end = byte_index_of_char(text, end);
        text.replace_range(byte_start..byte_end, "");
        self.cursor = start;
        self.anchor = None;
        true
    }

    /// Replaces the selection (if any) with `inserted` at the caret.
    fn insert(&mut self, text: &mut String, inserted: &str) {
        self.clamp(text.chars().count());
        self.delete_selection(text);
        let at = byte_index_of_char(text, self.cursor);
        text.insert_str(at, inserted);
        self.cursor += inserted.chars().count();
        self.anchor = None;
    }

    /// Deletes the selection, else the char before the caret.
    fn delete_backward(&mut self, text: &mut String) -> bool {
        self.clamp(text.chars().count());
        if self.delete_selection(text) {
            return true;
        }
        if self.cursor == 0 {
            return false;
        }
        let from = byte_index_of_char(text, self.cursor - 1);
        let to = byte_index_of_char(text, self.cursor);
        text.replace_range(from..to, "");
        self.cursor -= 1;
        true
    }

    /// Deletes the selection, else the char after the caret.
    fn delete_forward(&mut self, text: &mut String) -> bool {
        let len = text.chars().count();
        self.clamp(len);
        if self.delete_selection(text) {
            return true;
        }
        if self.cursor >= len {
            return false;
        }
        let from = byte_index_of_char(text, self.cursor);
        let to = byte_index_of_char(text, self.cursor + 1);
        text.replace_range(from..to, "");
        true
    }

    /// The word at char `index`: the maximal run of alphanumeric or `_`
    /// chars containing it, or the single char at `index` when it is not a
    /// word char (punctuation/space long-press selects just that char).
    /// An index at/past the end yields the empty range at the end.
    fn word_range_at(text: &str, index: usize) -> (usize, usize) {
        let chars: Vec<char> = text.chars().collect();
        if index >= chars.len() {
            return (chars.len(), chars.len());
        }
        let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
        if !is_word(chars[index]) {
            return (index, index + 1);
        }
        let mut start = index;
        while start > 0 && is_word(chars[start - 1]) {
            start -= 1;
        }
        let mut end = index + 1;
        while end < chars.len() && is_word(chars[end]) {
            end += 1;
        }
        (start, end)
    }
}

/// State kept from each explicit Copy/Cut so a platform clipboard write
/// failure can restore the field instead of silently losing the selection
/// (or the cut text). Never formatted (it holds field text, R-SEC-3).
struct ClipboardUndo {
    seq: u64,
    field: TextField,
    /// Field text before the action.
    text: String,
    /// Edit state before the action (including selection direction).
    pre_edit: TextEditState,
    /// Field text after the optimistic Copy/Cut mutation; restore requires the
    /// field to still hold exactly this text.
    post_text: String,
    /// Cursor/selection after the optimistic mutation; a later caret move or
    /// selection wins over a late failure.
    post_edit: TextEditState,
    /// Edit generation after the optimistic mutation; any intervening edit,
    /// caret move or refocus invalidates selection restoration.
    post_epoch: u64,
    /// True for Cut (the optimistic mutation removed text to recover).
    is_cut: bool,
    message: &'static str,
}

/// Pending clipboard undo entries are bounded to match the platform's
/// pending-write FIFO (`MAX_PENDING_CLIPBOARD_WRITES`): a new Copy/Cut is
/// rejected while the queue is full, so no pending recovery record is evicted.
const MAX_PENDING_CLIPBOARD_UNDOS: usize = 8;

/// Outcome of a settings save. `DeferredCut` means the save completed with
/// the pre-Cut Client ID substituted on disk while the in-memory post-Cut
/// value is still unconfirmed; callers that require the saved ID (login)
/// must not proceed on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsSave {
    Saved,
    DeferredCut,
}

fn char_count(text: &str) -> usize {
    text.chars().count()
}

/// Caps copied/cut text at the clipboard byte limit on a char boundary.
fn truncate_clipboard_bytes(mut text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

/// Byte offset of char `char_idx` in `text` (its length when past the end).
fn byte_index_of_char(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte, _)| byte)
}

/// One notice-strip message: primary text and color, an optional second line
/// (live feedback, always neutral), and whether the strip leads to Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Notice {
    text: String,
    color: u32,
    detail: Option<String>,
    tap_settings: bool,
}

impl Notice {
    fn new(text: String, color: u32) -> Self {
        Self {
            text,
            color,
            detail: None,
            tap_settings: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum TapAction {
    Tab(Screen),
    PlayPause,
    NextTrack,
    PrevTrack,
    SeekBar,
    TogglePerfHud,
    ToggleShuffle,
    ToggleRepeat,
    AccountAction,
    FocusClientId,
    Back,
    FocusSearch,
    ClearSearch,
    /// Selection action chips (drawn only while a selection exists).
    CopySelection,
    CutSelection,
    PasteSelection,
    SelectAllText,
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

/// Maximum number of live (URL-keyed) artwork textures kept decoded.
const MAX_ART_TEXTURES: usize = 96;

/// Album-art texture pool keyed by CDN URL.
///
/// Decoded artwork is LRU-bounded to [`MAX_ART_TEXTURES`] entries so memory
/// never grows with the session. Texture ids are reused after eviction: both
/// renderers replace a texture by id, so the GPU/software registry stays
/// bounded too.
struct TextureRegistry {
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
    /// Density bucket the currently queued/uploaded glyph atlas belongs to.
    atlas_bucket: font::AtlasBucket,
    /// Display density passed to [`Self::set_dpi`].
    atlas_dpi: f32,
    /// True until the current bucket's atlas is drained for upload.
    atlas_dirty: bool,
    pending: Vec<(u32, RgbaImage)>,
    next_id: u32,
}

impl TextureRegistry {
    fn new() -> Self {
        Self {
            live_by_url: HashMap::new(),
            live_order: VecDeque::new(),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            free_ids: Vec::new(),
            atlas_bucket: font::AtlasBucket::for_dpi(1.0),
            atlas_dpi: 1.0,
            // Deferred until drain/resize so a phone starting at 2.625x never
            // wastes cold-start time building the unused 1.0x atlas first.
            atlas_dirty: true,
            pending: Vec::new(),
            next_id: 2,
        }
    }

    /// Updates the display density; only flags the glyph atlas for upload
    /// when the discrete density bucket actually changes.
    fn set_dpi(&mut self, dpi: f32) {
        self.atlas_dpi = dpi;
        let bucket = font::AtlasBucket::for_dpi(dpi);
        if bucket != self.atlas_bucket {
            self.atlas_bucket = bucket;
            self.atlas_dirty = true;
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

    /// Drops every artwork texture (logout, account switch).
    fn clear_artwork(&mut self) {
        let ids = self
            .live_by_url
            .drain()
            .map(|(_, id)| id)
            .collect::<Vec<_>>();
        self.free_ids.extend(ids);
        self.live_order.clear();
        self.in_flight.clear();
        self.failed.clear();
    }

    /// Re-seeds GPU state after the renderer lost its GL objects (window
    /// recreate, context loss): queues the glyph atlas again and forgets every
    /// cached artwork id so live art re-fetches. Pending artwork uploads are
    /// dropped too: their ids are being forgotten, so uploading them would
    /// orphan textures nothing can evict later.
    fn reseed_all(&mut self) {
        self.live_by_url.clear();
        self.live_order.clear();
        self.in_flight.clear();
        self.failed.clear();
        self.free_ids.clear();
        self.next_id = 2;
        self.pending.clear();
        self.atlas_dirty = true;
    }

    fn take_pending(&mut self) -> Vec<(u32, RgbaImage)> {
        let mut out = std::mem::take(&mut self.pending);
        if self.atlas_dirty {
            self.atlas_dirty = false;
            out.insert(
                0,
                (
                    font::ATLAS_TEXTURE_ID,
                    font::atlas_image_for_dpi(self.atlas_dpi).clone(),
                ),
            );
        }
        out
    }

    /// Forgets queued artwork requests: results of a retired session are
    /// discarded, so their URLs must be requestable again by the new one.
    fn clear_in_flight(&mut self) {
        self.in_flight.clear();
    }
}

fn format_time(ms: u32) -> String {
    let total = ms as u64 / 1000;
    format!("{}:{:02}", total / 60, total % 60)
}

/// Characters the Client ID field accepts, typed or pasted: printable ASCII
/// without spaces or control characters (Spotify IDs are hex).
fn client_id_accepts(ch: char) -> bool {
    ch.is_ascii_graphic()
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

// ---------------------------------------------------------------------------
// Layout constants (logical pixels at dpi-independent scale)
// ---------------------------------------------------------------------------

/// Snug material padding between `insets.top` and header title cap-top (dp).
const HEADER_TOP_PAD: f32 = 10.0;
/// Text scale of header titles across every screen.
const HEADER_TITLE_SCALE: f32 = 1.9;
/// Left inset of the back chevron tap target from `insets.left`.
const HEADER_BACK_LEFT: f32 = 8.0;
/// Width of the back chevron tap target.
const HEADER_BACK_SIZE: f32 = 32.0;
/// Drawn size of the back chevron icon (matches title cap height ~17.7 dp).
const HEADER_BACK_ICON_SIZE: f32 = 24.0;
/// Horizontal gap from back chevron tap target right edge to title glyph start.
const HEADER_BACK_GAP: f32 = 10.0;
/// Drawn size of the Home settings gear icon.
const HEADER_GEAR_ICON_SIZE: f32 = 24.0;
/// Width of the Home settings gear tap target.
const HEADER_GEAR_SIZE: f32 = 36.0;
/// Total header height below `insets.top`: snug top pad + cap-height + bottom pad.
const HEADER_H: f32 = 38.0;
/// Top padding inside Now Playing content above the `REMOTE` label.
const NP_REMOTE_TOP_PAD: f32 = 0.0;
/// Empty-state and placeholder stack constants (shared rhythm).
const EMPTY_ICON_SIZE: f32 = 40.0;
const EMPTY_TITLE_SCALE: f32 = 1.8;
const EMPTY_SUBTITLE_SCALE: f32 = 1.1;
/// Visual gap from empty-state icon bottom to title cap-top (dp).
const EMPTY_ICON_TO_TITLE_GAP: f32 = 16.0;
/// Visual gap from title descender bottom to subtitle cap-top (dp).
const EMPTY_TITLE_TO_SUBTITLE_GAP: f32 = 5.5;
/// Visual gap from subtitle descender bottom to CTA button top (dp).
const EMPTY_SUBTITLE_TO_BTN_GAP: f32 = 22.0;
const EMPTY_BTN_W: f32 = 188.0;
const EMPTY_BTN_H: f32 = 44.0;
const EMPTY_BTN_TEXT_SCALE: f32 = 1.2;
/// Optical vertical center inside an empty-state area (just above geometric 0.50).
const EMPTY_OPTICAL_CENTER_RATIO: f32 = 0.46;
/// `IconLibrary` stroke bounds inside its normalized `[-1, 1]` square.
const LIBRARY_ICON_TOP_NORM: f32 = 0.115; // (1.0 - (0.68 + 0.09)) * 0.5
const LIBRARY_ICON_BOTTOM_NORM: f32 = 0.885; // (1.0 + (0.68 + 0.09)) * 0.5
const TAB_H: f32 = 56.0;
const MINI_H: f32 = 58.0;
const ROW_H: f32 = 56.0;
const PAD: f32 = 16.0;
const TAB_BAR_BG: u32 = 0xFF0A_0A0A;
const MINI_BG: u32 = 0xFF1F_1F1F;
const SETTINGS_ROW_H: f32 = 62.0;
const SEARCH_FIELD_H: f32 = 48.0;
/// Caps of the live Home sections (height and drawing share them).
const HOME_RECENT_MAX: usize = 6;
const HOME_PLAYLIST_MAX: usize = 8;
const HOME_ALBUM_MAX: usize = 8;
/// Filter pills, create button and paddings of the live Library.
const LIB_LIVE_HEADER_H: f32 = 100.0;
// Five settings rows (perf HUD toggle, client id, account, feedback — sized
// with headroom for two-line wrap — disk cache) plus telemetry and footer.
const SETTINGS_CONTENT_H: f32 = 5.0 * SETTINGS_ROW_H + 170.0;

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

/// Everything the remote-control screens know about the active device.
///
/// Playback in this app is Spotify Connect remote control: commands go to
/// another device and nothing plays here (Rule 1).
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
    /// Transient soft-keyboard inset (dp). Kept apart from `insets.bottom`:
    /// it disappears when the IME hides while the stable bar inset stays, so
    /// a missed inset event can be recovered by zeroing just this component.
    ime_bottom: f32,
    screen: Screen,
    history: Vec<Screen>,
    search_query: String,
    search_focused: bool,
    /// Caret/selection of the search field (see [`TextEditState`]).
    search_edit: TextEditState,
    /// Monotonic edit/caret generation of the search field: a late clipboard
    /// failure never restores a selection after any intervening edit or move.
    search_edit_epoch: u64,
    /// Logical x of the search text start, recorded at draw time for
    /// tap-to-place hit-testing.
    search_text_x: f32,
    /// Maximum width the search text is drawn in, recorded at draw time so
    /// hit-testing, caret and selection stop at the drawn (truncated) glyphs.
    search_text_max_w: f32,
    scroll: [ScrollState; SCROLL_SLOTS],
    pointer: PointerState,
    client_id_focused: bool,
    /// Caret/selection of the Client ID field (see [`TextEditState`]).
    client_edit: TextEditState,
    /// Monotonic edit/caret generation of the Client ID field.
    client_edit_epoch: u64,
    /// Logical x of the Client ID text start, recorded at draw time.
    client_text_x: f32,
    /// Maximum width the Client ID text is drawn in (see `search_text_max_w`).
    client_text_max_w: f32,
    /// This instance changed the Client ID since the last successful save;
    /// account-transition resets only persist changes this instance owns.
    client_id_edited: bool,
    /// Recent explicit Copies/Cuts, restored if their platform clipboard
    /// write fails (matched by sequence id).
    clipboard_undos: Vec<ClipboardUndo>,
    /// Next clipboard write sequence id (never reused within a session).
    next_clipboard_seq: u64,
    /// Platform actions produced outside `handle_input` (login/resume resets),
    /// drained by the host via [`Self::take_platform_actions`].
    pending_platform_actions: Vec<PlatformAction>,
    /// Shows the instruction row in Settings after tapping Sign in with an
    /// empty Client ID; cleared once a non-empty ID is entered, login starts,
    /// or the user leaves Settings.
    client_id_hint: bool,
    account_status: AccountStatus,
    settings_error: Option<String>,
    /// Warning about the account session itself (profile or disk check),
    /// kept apart from settings-save errors so a successful check clears it.
    session_warning: Option<String>,
    /// True when `session_warning` is about a missing profile rather than a
    /// failed disk check.
    profile_warning: bool,
    /// State of the PKCE attempt whose browser launch is outstanding, so a
    /// launch failure cancels exactly that attempt.
    pending_login_state: Option<String>,
    /// Authorize URL of the outstanding browser launch: a failure event names
    /// its URL so a late failure of an older attempt is ignored.
    pending_authorize_url: Option<AuthorizeUrl>,
    /// A `CompleteLogin` request is queued or running on the worker: resume
    /// must not downgrade its `AuthInProgress` state to a failure.
    login_in_flight: bool,
    audio: Arc<AudioEngine>,
    /// Spotify Connect state: devices, active device and playback.
    remote: RemoteControlState,
    spotify: Arc<SpotifyClient>,
    /// Session generation: requests and results of an older generation are
    /// discarded after logout, login or account switch.
    session_gen: Arc<AtomicU64>,
    worker: DataWorker,
    // -- live account data --------------------------------------------------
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
    textures: TextureRegistry,
    draw_list: DrawList,
    tap_targets: Vec<TapTarget>,
    clip: u32,
    visible_rows: usize,
    dirty: bool,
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
        let textures = TextureRegistry::new();
        let audio = Arc::new(AudioEngine::new());
        let width = 1080u32;
        let height = 1920u32;
        let mut draw_list = DrawList::new(width, height);
        draw_list.clear_color = COLOR_BG;
        let session_gen = Arc::new(AtomicU64::new(1));
        let worker = DataWorker::spawn(Arc::clone(&spotify), Arc::clone(&session_gen));
        let mut app = Self {
            width,
            height,
            dpi: 1.0,
            insets: Insets::default(),
            ime_bottom: 0.0,
            screen: Screen::Home,
            history: Vec::new(),
            search_query: String::new(),
            search_focused: false,
            search_edit: TextEditState::default(),
            search_edit_epoch: 0,
            search_text_x: 0.0,
            search_text_max_w: 0.0,
            scroll: [ScrollState::default(); SCROLL_SLOTS],
            pointer: PointerState::default(),
            client_id_focused: false,
            client_edit: TextEditState::default(),
            client_edit_epoch: 0,
            client_text_x: 0.0,
            client_id_edited: false,
            client_text_max_w: 0.0,
            clipboard_undos: Vec::new(),
            next_clipboard_seq: 0,
            pending_platform_actions: Vec::new(),
            client_id_hint: false,
            account_status,
            settings_error,
            session_warning: None,
            profile_warning: false,
            pending_login_state: None,
            pending_authorize_url: None,
            login_in_flight: false,
            audio,
            remote: RemoteControlState::default(),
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
            textures,
            draw_list,
            tap_targets: Vec::new(),
            clip: 0,
            visible_rows: 0,
            dirty: true,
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
        self.textures.set_dpi(self.dpi);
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
        self.clamp_scroll_to_viewport();
        self.dirty = true;
    }

    /// Stores the transient soft-keyboard inset (dp); zero means hidden.
    ///
    /// It is combined with the stable bottom inset by
    /// [`Self::effective_insets`]. The UI clears it as soon as it asks the
    /// platform to hide the keyboard, so a missed post-hide inset event
    /// cannot leave the tab bar stranded mid-screen.
    pub fn set_ime_inset(&mut self, ime_bottom: f32) {
        let value = if ime_bottom.is_finite() && ime_bottom > 0.0 {
            ime_bottom
        } else {
            0.0
        };
        if self.ime_bottom == value {
            return;
        }
        self.ime_bottom = value;
        self.clamp_scroll_to_viewport();
        self.dirty = true;
    }

    /// Keeps every screen's scroll offset inside the range of the new
    /// viewport after insets changed.
    fn clamp_scroll_to_viewport(&mut self) {
        for screen in 0..SCROLL_SLOTS {
            let max = self.max_scroll_for_slot(screen);
            self.scroll[screen].offset = self.scroll[screen].offset.clamp(0.0, max);
        }
    }

    /// Stored insets clamped to the viewport: each axis is zeroed when its
    /// sides would leave no room (`left+right < vw`, `top+bottom < vh`).
    /// The transient IME inset joins the bottom side here, in one place.
    fn effective_insets(&self) -> Insets {
        let mut insets = self.insets;
        insets.bottom = insets.bottom.max(self.ime_bottom);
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

    // -- shared text editing (both fields, one state machine) -------------

    /// The field keyboard/selection operations apply to right now: the
    /// focused Client ID, else the focused search field.
    fn editable_field(&self) -> Option<TextField> {
        if self.client_id_focused {
            Some(TextField::ClientId)
        } else if self.screen == Screen::Search && self.search_focused {
            Some(TextField::Search)
        } else {
            None
        }
    }

    fn field_text(&self, field: TextField) -> String {
        match field {
            TextField::ClientId => self.spotify.client_id(),
            TextField::Search => self.search_query.clone(),
        }
    }

    /// Stores `text` into `field` and runs the per-field change effects the
    /// old append-only paths ran inline (search debounce/scroll, Client ID
    /// hint). Filtering happens on insertion paths only, never here, so
    /// copy/selection always operate on the raw stored text.
    fn set_field_text(&mut self, field: TextField, text: String) {
        match field {
            TextField::ClientId => {
                let non_empty = !text.trim().is_empty();
                let changed = text != self.spotify.client_id();
                self.spotify
                    .update_settings(|settings| settings.client_id = text);
                if changed {
                    self.client_id_edited = true;
                    // The authorize URL and the callback exchange bind the
                    // Client ID used at launch: changing it afterwards would
                    // let a fresh callback Activity redeem the code under a
                    // different ID. Invalidate the pending attempt instead.
                    if self.pending_login_state.is_some() {
                        self.retire_browser_attempt();
                    }
                }
                if non_empty {
                    self.client_id_hint = false;
                }
            }
            TextField::Search => {
                self.search_query = text;
                self.search_changed();
                if self.search_query.is_empty() {
                    self.scroll[Screen::Search.scroll_slot()] = ScrollState::default();
                }
            }
        }
        self.mark_field_edited(field);
    }

    fn edit_state_mut(&mut self, field: TextField) -> &mut TextEditState {
        match field {
            TextField::ClientId => &mut self.client_edit,
            TextField::Search => &mut self.search_edit,
        }
    }

    fn edit_state(&self, field: TextField) -> &TextEditState {
        match field {
            TextField::ClientId => &self.client_edit,
            TextField::Search => &self.search_edit,
        }
    }

    fn edit_epoch(&self, field: TextField) -> u64 {
        match field {
            TextField::ClientId => self.client_edit_epoch,
            TextField::Search => self.search_edit_epoch,
        }
    }

    fn mark_field_edited(&mut self, field: TextField) {
        match field {
            TextField::ClientId => self.client_edit_epoch = self.client_edit_epoch.wrapping_add(1),
            TextField::Search => self.search_edit_epoch = self.search_edit_epoch.wrapping_add(1),
        }
    }

    /// Logical x of the field's first text glyph, from the last draw.
    fn field_text_x(&self, field: TextField) -> f32 {
        match field {
            TextField::ClientId => self.client_text_x,
            TextField::Search => self.search_text_x,
        }
    }

    /// Max width the field's text is drawn in, from the last draw.
    fn field_text_max_w(&self, field: TextField) -> f32 {
        match field {
            TextField::ClientId => self.client_text_max_w,
            TextField::Search => self.search_text_max_w,
        }
    }

    fn field_text_scale(&self, field: TextField) -> f32 {
        match field {
            TextField::ClientId => CLIENT_ID_TEXT_SCALE,
            TextField::Search => SEARCH_TEXT_SCALE,
        }
    }

    /// Number of leading chars of `field` that are actually drawn (the field
    /// truncates at its width).
    fn visible_chars_in_field(&self, field: TextField) -> usize {
        font::visible_char_count(
            &self.field_text(field),
            self.field_text_max_w(field),
            self.field_text_scale(field),
        )
    }

    /// Char index at a tap/drag x in `field`, hit-tested against real
    /// glyph advances from the drawn text start and clamped to the drawn
    /// prefix.
    fn char_index_in_field(&self, field: TextField, x: f32) -> usize {
        let text = self.field_text(field);
        let scale = self.field_text_scale(field);
        let visible = self.visible_chars_in_field(field);
        font::char_index_at_x(&text, x - self.field_text_x(field), scale).min(visible)
    }

    /// Resets a field's caret/selection to the end of its text.
    fn reset_field_edit(&mut self, field: TextField) {
        let len = char_count(&self.field_text(field));
        self.edit_state_mut(field).reset_end(len);
    }

    fn set_client_id_focused(&mut self, focused: bool) {
        self.client_id_focused = focused;
        if !focused {
            self.reset_field_edit(TextField::ClientId);
        }
    }

    fn set_search_focused(&mut self, focused: bool) {
        self.search_focused = focused;
        if !focused {
            self.reset_field_edit(TextField::Search);
        }
    }

    /// Inserts already-filtered text at the caret, replacing any selection.
    fn insert_into_field(&mut self, field: TextField, inserted: &str) {
        let mut text = self.field_text(field);
        self.edit_state_mut(field).insert(&mut text, inserted);
        self.set_field_text(field, text);
        self.dirty = true;
    }

    /// Clears only the clipboard-owned failure notice when a new Copy/Cut
    /// dispatches, leaving unrelated notices intact.
    fn clear_clipboard_failure_notice(&mut self) {
        if matches!(
            self.live_status.as_deref(),
            Some(
                "Could not copy to the clipboard"
                    | "Could not cut to the clipboard"
                    | "Selection too long to cut"
                    | "Clipboard busy, try again"
            )
        ) {
            self.live_status = None;
        }
    }

    /// Copy: writes the selection to the clipboard and collapses the caret
    /// to the end of the copied range. No-op without a selection.
    fn copy_selection(&mut self) -> Vec<PlatformAction> {
        let Some(field) = self.editable_field() else {
            return Vec::new();
        };
        if self.clipboard_undos.len() >= MAX_PENDING_CLIPBOARD_UNDOS {
            self.live_status = Some("Clipboard busy, try again".to_string());
            self.dirty = true;
            return Vec::new();
        }
        let text = self.field_text(field);
        let edit = self.edit_state_mut(field);
        edit.clamp(char_count(&text));
        let pre_edit = *edit;
        let Some((_, end)) = edit.selection() else {
            return Vec::new();
        };
        let copied = truncate_clipboard_bytes(edit.selected_text(&text), MAX_CLIPBOARD_BYTES);
        if copied.is_empty() {
            return Vec::new();
        }
        edit.cursor = end;
        edit.anchor = None;
        let post_edit = *edit;
        self.mark_field_edited(field);
        let post_epoch = self.edit_epoch(field);
        let seq = self.next_clipboard_seq();
        self.push_clipboard_undo(ClipboardUndo {
            seq,
            field,
            text: text.clone(),
            pre_edit,
            post_text: text,
            post_edit,
            post_epoch,
            is_cut: false,
            message: "Could not copy to the clipboard",
        });
        self.clear_clipboard_failure_notice();
        self.dirty = true;
        vec![PlatformAction::WriteClipboard {
            text: ClipboardText::new(copied),
            seq,
        }]
    }

    /// Cut: writes the selection to the clipboard, then deletes it. A
    /// selection larger than the clipboard budget is rejected untouched:
    /// never delete more text than the clipboard receives.
    fn cut_selection(&mut self) -> Vec<PlatformAction> {
        let Some(field) = self.editable_field() else {
            return Vec::new();
        };
        if self.clipboard_undos.len() >= MAX_PENDING_CLIPBOARD_UNDOS {
            self.live_status = Some("Clipboard busy, try again".to_string());
            self.dirty = true;
            return Vec::new();
        }
        let pre_text = self.field_text(field);
        let mut text = pre_text.clone();
        let edit = self.edit_state_mut(field);
        edit.clamp(char_count(&text));
        let pre_edit = *edit;
        let Some((_, _)) = edit.selection() else {
            return Vec::new();
        };
        let copied = edit.selected_text(&text);
        if copied.is_empty() {
            return Vec::new();
        }
        if copied.len() > MAX_CLIPBOARD_BYTES {
            self.live_status = Some("Selection too long to cut".to_string());
            self.dirty = true;
            return Vec::new();
        }
        edit.delete_selection(&mut text);
        let post_edit = *edit;
        self.set_field_text(field, text.clone());
        let post_epoch = self.edit_epoch(field);
        let seq = self.next_clipboard_seq();
        self.push_clipboard_undo(ClipboardUndo {
            seq,
            field,
            text: pre_text,
            pre_edit,
            post_text: text,
            post_edit,
            post_epoch,
            is_cut: true,
            message: "Could not cut to the clipboard",
        });
        self.clear_clipboard_failure_notice();
        self.dirty = true;
        vec![PlatformAction::WriteClipboard {
            text: ClipboardText::new(copied),
            seq,
        }]
    }

    fn next_clipboard_seq(&mut self) -> u64 {
        self.next_clipboard_seq = self.next_clipboard_seq.wrapping_add(1);
        self.next_clipboard_seq
    }

    fn push_clipboard_undo(&mut self, undo: ClipboardUndo) {
        if self.clipboard_undos.len() >= MAX_PENDING_CLIPBOARD_UNDOS {
            self.clipboard_undos.remove(0);
        }
        self.clipboard_undos.push(undo);
    }

    /// Restores the field from the Copy/Cut matching `seq` if the platform
    /// reports that clipboard write failed, and surfaces a fixed error notice
    /// (never the clipboard text, R-SEC-4). A stale failure (its sequence was
    /// superseded or already handled) is ignored. A focused field restores
    /// only when no edit, caret move or refocus intervened; an unfocused field
    /// still recovers removed Cut text (without resurrecting a selection).
    fn restore_after_clipboard_failure(&mut self, seq: u64) {
        let Some(index) = self
            .clipboard_undos
            .iter()
            .rposition(|undo| undo.seq == seq)
        else {
            if seq == 0 {
                // Untagged lock-poisoned failure from the platform: report
                // it, but no state can be restored without a sequence match.
                self.live_status = Some("Could not write to the clipboard".to_string());
                self.dirty = true;
            }
            return;
        };
        let undo = self.clipboard_undos.remove(index);
        self.live_status = Some(undo.message.to_string());
        let mut restored = false;
        if self.field_text(undo.field) == undo.post_text
            && self.edit_epoch(undo.field) == undo.post_epoch
        {
            if self.editable_field() == Some(undo.field) {
                if *self.edit_state(undo.field) == undo.post_edit {
                    if undo.is_cut {
                        self.set_field_text(undo.field, undo.text);
                    }
                    // Restores the pre-action caret and selection direction.
                    *self.edit_state_mut(undo.field) = undo.pre_edit;
                    restored = true;
                }
            } else if undo.is_cut {
                // Unfocus reset moved the caret; still recover the removed text,
                // never resurrect a selection, and persist a Client ID.
                self.set_field_text(undo.field, undo.text);
                self.reset_field_edit(undo.field);
                restored = true;
                if undo.field == TextField::ClientId {
                    self.persist_settings();
                }
            }
        }
        if !restored && undo.is_cut && undo.field == TextField::ClientId && !self.client_id_focused
        {
            // The edit intervened, so no text is restored — but the deferred
            // save must still complete with the current (edited) value.
            let _ = self.persist_settings();
        }
        self.dirty = true;
    }

    /// Drops the recovery record of a successful platform clipboard write and
    /// completes any save deferred while that Cut was in flight.
    fn acknowledge_clipboard_write(&mut self, seq: u64) {
        if let Some(index) = self
            .clipboard_undos
            .iter()
            .rposition(|undo| undo.seq == seq)
        {
            let undo = self.clipboard_undos.remove(index);
            if undo.is_cut && undo.field == TextField::ClientId {
                // Complete any save deferred while this Cut was in flight,
                // even if the field was refocused since Done.
                let _ = self.persist_settings();
            }
        }
    }

    /// Resets both fields' editing state on an account transition and drops
    /// the soft keyboard if one of them was focused.
    fn reset_text_editing_for_account_change(&mut self) {
        let had_focus = self.client_id_focused || self.search_focused;
        // Persist only changes this instance owns: an older Activity that
        // never edited the Client ID must not overwrite newer shared
        // settings with its stale snapshot. A pending Cut saves the pre-Cut
        // value (see persist_settings). Retain pending Client ID Cut
        // completion records so their outcome can still complete the deferred
        // save; focus/selection reset below prevents any selection restore.
        if self.client_id_edited {
            let _ = self.persist_settings();
        }
        self.clipboard_undos
            .retain(|undo| undo.field == TextField::ClientId && undo.is_cut);
        self.set_client_id_focused(false);
        self.set_search_focused(false);
        if had_focus {
            self.set_ime_inset(0.0);
            self.pending_platform_actions
                .push(PlatformAction::HideSoftKeyboard);
        }
    }

    /// Platform actions produced outside `handle_input` (e.g. a login result
    /// or resume unfocusing a field); the host drains them after each frame.
    pub fn take_platform_actions(&mut self) -> Vec<PlatformAction> {
        std::mem::take(&mut self.pending_platform_actions)
    }

    fn select_all_in_field(&mut self) {
        let Some(field) = self.editable_field() else {
            return;
        };
        let len = char_count(&self.field_text(field));
        self.edit_state_mut(field).select_all(len);
        self.mark_field_edited(field);
        self.dirty = true;
    }

    /// The area of the window a press must land in to be acted on: inside the
    /// side insets, below the header, and above the tab bar (plus mini player).
    ///
    /// Tap targets are registered unclipped, so a row scrolled out of view or
    /// hidden under the chrome still has its rect on screen coordinates.
    fn visible_content_rect(&self) -> Rect {
        let insets = self.effective_insets();
        let top = insets.top + HEADER_H;
        Rect::new(
            insets.left,
            top,
            (self.vw() - insets.left - insets.right).max(0.0),
            (self.vh() - top - insets.bottom - self.tab_height() - self.mini_height()).max(0.0),
        )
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
                    paste_fired: false,
                    selecting: false,
                    selecting_field: None,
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
                // A selection drag moves the caret end of the selection
                // (anchor fixed at long-press): it never scrolls.
                if self.pointer.selecting {
                    if let Some(field) = self.pointer.selecting_field {
                        let index = self.char_index_in_field(field, x);
                        self.edit_state_mut(field).cursor = index;
                        self.mark_field_edited(field);
                    }
                    self.pointer.last_x = x;
                    self.pointer.last_y = y;
                    self.pointer.last_time_ms = time_ms;
                    self.dirty = true;
                    return actions;
                }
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
                if self.pointer.down && self.pointer.travel < TAP_SLOP && !self.pointer.paste_fired
                {
                    actions = self.tap_at(x, y);
                }
                self.pointer.down = false;
                self.pointer.travel = 0.0;
                self.pointer.paste_fired = false;
                // The selection itself survives the release (with its action
                // chips); only the drag ends.
                self.pointer.selecting = false;
                self.pointer.selecting_field = None;
                self.dirty = true;
            }
            InputEvent::PointerCancel => {
                self.pointer.down = false;
                self.pointer.travel = 0.0;
                self.pointer.paste_fired = false;
                self.pointer.selecting = false;
                self.pointer.selecting_field = None;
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
                if self.client_id_focused {
                    if ch == '\n' || ch == '\r' {
                        // Enter/Done commits the Client ID and dismisses the IME.
                        self.set_client_id_focused(false);
                        self.persist_settings();
                        actions.push(PlatformAction::HideSoftKeyboard);
                        self.dirty = true;
                    } else if client_id_accepts(ch) {
                        // Inserted at the caret (replacing any selection);
                        // persisted on focus loss, not per keystroke: an
                        // fsync per character would block the event loop.
                        self.insert_into_field(TextField::ClientId, &ch.to_string());
                    }
                } else if self.screen == Screen::Search {
                    if ch == '\n' || ch == '\r' {
                        // Enter searches immediately and dismisses the IME.
                        self.set_search_focused(false);
                        self.dispatch_live_search();
                        actions.push(PlatformAction::HideSoftKeyboard);
                    } else {
                        self.search_focused = true;
                        self.insert_into_field(TextField::Search, &ch.to_string());
                    }
                    self.dirty = true;
                }
            }
            InputEvent::PasteRequest => {
                // Resolved by the platform host (clipboard read on the UI
                // thread) into PasteText; nothing to do without a clipboard.
            }
            InputEvent::PasteText(text) => {
                if self.client_id_focused {
                    // Same filter as typing, applied to the whole string
                    // before one atomic insert at the caret (replacing any
                    // selection).
                    let accepted: String = text
                        .as_str()
                        .chars()
                        .filter(|&ch| client_id_accepts(ch))
                        .collect();
                    if !accepted.is_empty()
                        || self.edit_state(TextField::ClientId).selection().is_some()
                    {
                        self.insert_into_field(TextField::ClientId, &accepted);
                    }
                } else if self.screen == Screen::Search && self.search_focused {
                    // The search field is single-line: drop line breaks and
                    // other control characters from multi-line clipboards.
                    // Require the field's focus: a paste after Back or Enter
                    // must not re-focus it behind the user's back.
                    let accepted: String = text
                        .as_str()
                        .chars()
                        .filter(|ch| !ch.is_control())
                        .collect();
                    if !accepted.is_empty()
                        || self.edit_state(TextField::Search).selection().is_some()
                    {
                        self.insert_into_field(TextField::Search, &accepted);
                    }
                }
            }
            InputEvent::CopyRequest => {
                actions.extend(self.copy_selection());
            }
            InputEvent::CutRequest => {
                actions.extend(self.cut_selection());
            }
            InputEvent::ClipboardWriteFailed(seq) => {
                self.restore_after_clipboard_failure(seq);
            }
            InputEvent::ClipboardWriteSucceeded(seq) => {
                self.acknowledge_clipboard_write(seq);
            }
            InputEvent::SelectAllRequest => {
                self.select_all_in_field();
            }
            InputEvent::CursorLeft { extend_selection } => {
                if let Some(field) = self.editable_field() {
                    let len = char_count(&self.field_text(field));
                    let before = *self.edit_state(field);
                    self.edit_state_mut(field).move_left(extend_selection, len);
                    if *self.edit_state(field) != before {
                        self.mark_field_edited(field);
                    }
                    self.dirty = true;
                }
            }
            InputEvent::CursorRight { extend_selection } => {
                if let Some(field) = self.editable_field() {
                    let len = char_count(&self.field_text(field));
                    let before = *self.edit_state(field);
                    self.edit_state_mut(field).move_right(extend_selection, len);
                    if *self.edit_state(field) != before {
                        self.mark_field_edited(field);
                    }
                    self.dirty = true;
                }
            }
            InputEvent::CursorHome { extend_selection } => {
                if let Some(field) = self.editable_field() {
                    let len = char_count(&self.field_text(field));
                    let before = *self.edit_state(field);
                    self.edit_state_mut(field).move_home(extend_selection, len);
                    if *self.edit_state(field) != before {
                        self.mark_field_edited(field);
                    }
                    self.dirty = true;
                }
            }
            InputEvent::CursorEnd { extend_selection } => {
                if let Some(field) = self.editable_field() {
                    let len = char_count(&self.field_text(field));
                    let before = *self.edit_state(field);
                    self.edit_state_mut(field).move_end(extend_selection, len);
                    if *self.edit_state(field) != before {
                        self.mark_field_edited(field);
                    }
                    self.dirty = true;
                }
            }
            InputEvent::DeleteForward => {
                if let Some(field) = self.editable_field() {
                    let mut text = self.field_text(field);
                    if self.edit_state_mut(field).delete_forward(&mut text) {
                        self.set_field_text(field, text);
                        self.dirty = true;
                    }
                }
            }
            InputEvent::Backspace => {
                if let Some(field) = self.editable_field() {
                    let mut text = self.field_text(field);
                    if self.edit_state_mut(field).delete_backward(&mut text) {
                        // set_field_text resets the search scroll offset when
                        // the query empties, as the clear button does.
                        self.set_field_text(field, text);
                        self.dirty = true;
                    }
                }
            }
            InputEvent::BackKey => {
                if self.client_id_focused {
                    self.set_client_id_focused(false);
                    self.persist_settings();
                    actions.push(PlatformAction::HideSoftKeyboard);
                } else if self.search_focused {
                    self.set_search_focused(false);
                    actions.push(PlatformAction::HideSoftKeyboard);
                } else if let Some(previous) = self.history.pop() {
                    if previous != Screen::Settings {
                        self.client_id_hint = false;
                    }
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
                self.client_id_hint = false;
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
            InputEvent::BrowserOpenFailed(url) => {
                // Only the outstanding attempt may be cancelled: a failure of
                // an older attempt can arrive after a retry started. A resume
                // may already have shown a generic error; the identified
                // failure replaces it with the browser-specific one.
                if self.pending_authorize_url.as_ref() == Some(&url)
                    && !self.login_in_flight
                    && matches!(
                        self.account_status,
                        AccountStatus::AuthInProgress | AccountStatus::AuthError(_)
                    )
                {
                    self.retire_browser_attempt();
                    self.client_id_hint = false;
                    self.account_status = AccountStatus::AuthError(
                        "Could not open the browser. Check that one is installed.".to_string(),
                    );
                    self.dirty = true;
                }
            }
            InputEvent::LoginCallbackRejected => {
                // Our scheme arrived but not the registered redirect: the
                // browser round-trip can never complete, so say so with a
                // fixed, actionable message instead of ignoring it (R-UI-1).
                if !self.spotify.is_logged_in() {
                    self.client_id_hint = false;
                    self.account_status = AccountStatus::AuthError(
                        "Redirect URI mismatch. Use spotifast://callback.".to_string(),
                    );
                    self.dirty = true;
                }
            }
        }
        // Defensive IME-inset restore: the UI only asks to hide the keyboard
        // when the focused field is gone, so the transient inset must not
        // outlive the request even if the platform's post-hide event is lost.
        if actions
            .iter()
            .any(|action| matches!(action, PlatformAction::HideSoftKeyboard))
        {
            self.set_ime_inset(0.0);
        }
        actions
    }

    /// True while a press is still a candidate for the long-press paste
    /// gesture: the pointer is down and has not travelled past [`TAP_SLOP`].
    ///
    /// The platform host owns the timing (it knows the elapsed wall time) and
    /// calls [`Self::long_press_gesture`] once the hold threshold is reached.
    pub fn long_press_ready(&self) -> bool {
        self.pointer.down && self.pointer.travel < TAP_SLOP
    }

    /// Runs the long-press gesture on the text field under the pointer.
    /// Context decides, as in a normal text field:
    ///
    /// - empty field, or a press at/past the last glyph: paste (focus the
    ///   field, reusing the tap action so the IME opens, and ask the
    ///   platform for the clipboard);
    /// - a press on a glyph: select the word at the press point and arm the
    ///   drag that extends/shrinks the selection until the finger lifts
    ///   (the release keeps the selection and its action chips).
    ///
    /// Returns no action when the press is not on a text field, or when the
    /// gesture is no longer a still press. This is the phone affordance: an
    /// IME's own paste menu commits text through `commitText`, whose
    /// characters the NDK does not expose (R-AND-9), so the app provides the
    /// gesture itself.
    pub fn long_press_gesture(&mut self) -> Vec<PlatformAction> {
        if !self.long_press_ready() {
            return Vec::new();
        }
        let (x, y) = (self.pointer.last_x, self.pointer.last_y);
        // Unclipped targets may be scrolled out of view or under the chrome:
        // only a press inside the visible content counts.
        if !self.visible_content_rect().contains(x, y) {
            return Vec::new();
        }
        let field = self
            .tap_targets
            .iter()
            .rev()
            .find(|target| target.rect.contains(x, y))
            .and_then(|target| match target.action {
                TapAction::FocusClientId => Some(TextField::ClientId),
                TapAction::FocusSearch => Some(TextField::Search),
                _ => None,
            });
        let Some(field) = field else {
            return Vec::new();
        };
        self.pointer.paste_fired = true;
        // Focus first (tap also places the caret at the press point, which
        // the selection below supersedes).
        let mut actions = self.tap_at(x, y);
        let text = self.field_text(field);
        let len = char_count(&text);
        let scale = self.field_text_scale(field);
        let visible = font::visible_char_count(&text, self.field_text_max_w(field), scale);
        // Paste is decided by glyph bounds, not the caret midpoint: a press
        // on the right half of the last glyph still lands on that glyph and
        // selects its word; only a press at/past the drawn text end pastes.
        let end_x = self.field_text_x(field) + font::x_for_char_index(&text, visible, scale);
        if len == 0 || visible == 0 || x >= end_x {
            actions.push(PlatformAction::ReadClipboard);
        } else {
            // Use the containing glyph, not the nearest caret midpoint: the
            // right half of `b` in "ab cd" is inside `b`, but its nearest
            // caret boundary is index 2 (the space).
            let press_index = font::glyph_index_at_x(
                &text,
                x - self.field_text_x(field),
                self.field_text_max_w(field),
                scale,
            )
            .min(visible.saturating_sub(1));
            let (start, end) = TextEditState::word_range_at(&text, press_index);
            self.edit_state_mut(field).select_range(start, end);
            self.mark_field_edited(field);
            self.pointer.selecting = true;
            self.pointer.selecting_field = Some(field);
        }
        self.dirty = true;
        actions
    }

    /// Advances animation/kinetic physics and lays out one frame.
    ///
    /// Returns the frame's draw list and whether another redraw is needed.
    pub fn tick_and_build_frame(&mut self, dt_secs: f32) -> (&DrawList, bool) {
        let started = Instant::now();
        let dt = dt_secs.clamp(0.0, 0.1);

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
            if *index >= self.live_playlists.len() {
                return;
            }
        }
        if screen != Screen::Settings && self.client_id_focused {
            self.set_client_id_focused(false);
            self.persist_settings();
        }
        if screen != Screen::Settings {
            self.client_id_hint = false;
        }
        let is_tab = screen.is_tab();
        let is_search = screen == Screen::Search;
        self.screen = screen;
        // Any change away from Search (tab or detail) unfocuses its field:
        // a dormant selection must never resurrect on return (R-UI-9).
        if !is_search {
            self.set_search_focused(false);
        }
        if is_tab {
            self.history.clear();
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

    /// Records the outcome of an OAuth redirect in the account UI state.
    ///
    /// The message is already fixed and token-free ([`WorkError`]): raw
    /// callback or token text never reaches the screen (R-UI-1).
    fn apply_login_result(&mut self, result: Result<UserProfile, WorkError>) {
        self.pending_login_state = None;
        self.pending_authorize_url = None;
        self.login_in_flight = false;
        match result {
            Ok(profile) => {
                self.account_status = AccountStatus::LoggedIn(profile);
                self.settings_error = None;
                self.session_warning = None;
                self.profile_warning = false;
                // A new grant starts a new data session (R-AUTH-7).
                self.clear_live_data();
                // Text editing never carries a selection across accounts;
                // an unfocused Client ID edit is still persisted first
                // (every other unfocus path pairs the two, R-UI-2).
                self.reset_text_editing_for_account_change();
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
                    // The account is logged in: apply the same text-editing
                    // reset as the Ok branch (R-UI-9).
                    self.reset_text_editing_for_account_change();
                    self.request_screen_data();
                } else {
                    self.account_status = AccountStatus::AuthError(err.message);
                }
            }
        }
        self.dirty = true;
    }

    /// Mirrors the current settings into the client and persists them.
    ///
    /// Failure is surfaced in the settings feedback row, never swallowed.
    fn persist_settings(&mut self) -> SettingsSave {
        // While a Client ID Cut write is still in flight, saving would commit
        // the shortened text before the platform outcome is known: if the
        // Activity dies in that window the cut text would be lost everywhere.
        // Save a snapshot with the baseline Client ID from before the earliest
        // pending Cut substituted instead, so independent settings stay
        // durable and disk never holds the provisional deletion. Shared
        // runtime configuration is never mutated. The write acknowledgement
        // (success) or the failure restoration persists the final value.
        // R-AND-9.
        let baseline = self
            .clipboard_undos
            .iter()
            .filter(|undo| undo.field == TextField::ClientId && undo.is_cut)
            .min_by_key(|undo| undo.seq)
            .map(|undo| undo.text.clone());
        let saved = if let Some(baseline) = &baseline {
            let mut snapshot = self.spotify.settings();
            snapshot.client_id = baseline.clone();
            self.spotify.save_settings_snapshot(&snapshot)
        } else {
            self.spotify.save_settings()
        };
        match saved {
            Ok(()) => {
                self.settings_error = None;
                if baseline.is_none() {
                    self.client_id_edited = false;
                    SettingsSave::Saved
                } else {
                    SettingsSave::DeferredCut
                }
            }
            Err(err) => {
                self.settings_error = Some(format!("Could not save settings: {err}"));
                if baseline.is_none() {
                    SettingsSave::Saved
                } else {
                    SettingsSave::DeferredCut
                }
            }
        }
    }

    /// Ends a browser attempt that produced no session: cancels its pending
    /// PKCE record and forgets its authorize URL, so no verifier outlives the
    /// attempt and a late failure cannot match it (R-AUTH-16).
    fn retire_browser_attempt(&mut self) {
        if let Some(state) = self.pending_login_state.take() {
            self.spotify.cancel_pending_login(&state);
        }
        self.pending_authorize_url = None;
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
                    self.remote_mut().poll_blocked = false;
                }
                if self.spotify.is_logged_in() {
                    // A session exists: any outstanding browser attempt is
                    // moot, and its late failure must not overwrite it.
                    self.pending_login_state = None;
                    self.pending_authorize_url = None;
                    self.account_status =
                        AccountStatus::LoggedIn(self.spotify.profile().unwrap_or_default());
                } else if matches!(self.account_status, AccountStatus::AuthInProgress)
                    && !self.login_in_flight
                {
                    // A browser round-trip that produced no session must not
                    // leave the UI waiting. The attempt itself stays alive:
                    // its consent page may still be open, and a real launch
                    // failure arrives later with its own identity. While the
                    // worker is still exchanging the code, the in-progress
                    // state is correct and its result resolves it.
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
            // Same reset as a login completing here (R-UI-9): no selection
            // or unfocused edit crosses an account switch.
            self.reset_text_editing_for_account_change();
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
        self.pending_authorize_url = None;
    }

    /// Applies every completed worker result of the current generation.
    ///
    /// Results of an older generation (logout, login, account switch) are
    /// discarded, never applied.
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
                self.remote_mut().devices_in_flight = false;
                match result {
                    Ok(devices) => {
                        let state = self.remote_mut();
                        state.devices = devices;
                        state.devices_loaded = true;
                        state.devices_error = false;
                        true
                    }
                    Err(err) => {
                        // The load answered with an error: the list area must
                        // stop claiming to be loading.
                        self.remote_mut().devices_error = true;
                        self.note_remote_error(&err);
                        self.report_work_error(err);
                        false
                    }
                }
            }
            WorkResult::PlaybackState { result, .. } => {
                self.remote_mut().state_in_flight = false;
                match result {
                    Ok(playback) => {
                        self.apply_remote_playback(playback);
                        // A command landed while this load was in flight: its
                        // answer may predate the command, so reload now.
                        let reload = std::mem::take(&mut self.remote_mut().reload_pending);
                        if reload {
                            self.dispatch_playback_state();
                        }
                        true
                    }
                    Err(err) => {
                        // The reload is moot once the load failed; the next
                        // poll or command starts a fresh one.
                        self.remote_mut().reload_pending = false;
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
        if let Some(track) = self
            .remote_mut()
            .playback
            .as_mut()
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
        // Scroll offsets were measured against the previous account's content;
        // keeping them can push the next screen's header or empty state
        // offscreen (e.g. a logged-out Search after scrolling results).
        for state in &mut self.scroll {
            *state = ScrollState::default();
        }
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
        if !self.spotify.is_logged_in() {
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

    /// The live playlist currently open in `PlaylistDetail`, by id.
    ///
    /// Matched by the open id, so a late Library refresh that reorders
    /// `live_playlists` can never pair one playlist's header with another
    /// playlist's tracks.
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

    /// Schedules the debounced live search: one request per pause, not per
    /// keystroke.
    fn search_changed(&mut self) {
        self.search_due = Some(Instant::now() + Duration::from_millis(250));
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
        if !self.spotify.is_logged_in() {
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

    /// Remote state of the active device.
    fn remote(&self) -> &RemoteControlState {
        &self.remote
    }

    /// Mutable remote state.
    fn remote_mut(&mut self) -> &mut RemoteControlState {
        &mut self.remote
    }

    /// Drops devices, active device and the remote track with the session.
    fn clear_remote_control(&mut self) {
        self.remote = RemoteControlState::default();
    }

    /// Clears the in-flight flags after a generation bump.
    ///
    /// A stale worker result is discarded before it is applied, so it can
    /// never clear the flag it set; the flags are reset with the bump.
    fn reset_remote_in_flight(&mut self) {
        let state = self.remote_mut();
        state.devices_in_flight = false;
        state.state_in_flight = false;
        state.reload_pending = false;
    }

    /// Track the remote device shows in the playback UI.
    fn current_track(&self) -> Option<Track> {
        self.remote
            .playback
            .as_ref()
            .and_then(|playback| playback.track.clone())
    }

    /// Whether the remote device is playing.
    fn playback_is_playing(&self) -> bool {
        self.remote
            .playback
            .as_ref()
            .is_some_and(|playback| playback.is_playing)
    }

    /// Interpolated remote position.
    fn playback_position_ms(&self) -> u32 {
        self.remote_position_ms()
    }

    /// Duration of the current item, 0 when unknown.
    fn playback_duration_ms(&self) -> u32 {
        self.remote
            .playback
            .as_ref()
            .and_then(|playback| playback.track.as_ref())
            .map_or(0, |track| track.duration_ms)
    }

    /// Remote position, interpolated locally while the device plays.
    ///
    /// The 4 s poll corrects drift; between polls the bar moves smoothly
    /// without a request per frame.
    fn remote_position_ms(&self) -> u32 {
        let state = self.remote();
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
            .playback
            .as_ref()
            .and_then(|playback| playback.device.as_ref())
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
            let state = self.remote_mut();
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
            self.remote_mut().devices_in_flight = false;
        }
        if wants_state && !self.send_remote_command(WorkKind::LoadPlaybackState) {
            self.remote_mut().state_in_flight = false;
        }
    }

    /// Queues a remote command only while a live remote session exists.
    ///
    /// A tap target laid out before a logout must not act now (R-UI-6): the
    /// guard re-checks the current grant.
    fn send_remote_command(&mut self, kind: WorkKind) -> bool {
        if !self.spotify.is_logged_in() {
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
            let state = self.remote_mut();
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
            let state = self.remote_mut();
            if state.state_in_flight {
                return;
            }
            state.state_in_flight = true;
            state.last_poll = Some(Instant::now());
        }
        if !self.request_work(WorkKind::LoadPlaybackState) {
            self.remote_mut().state_in_flight = false;
        }
    }

    /// Starts remote playback of one track URI (track tap in live mode).
    ///
    /// The Web API only controls another device: nothing plays in this app.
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
        let previous = self.remote.volume_percent;
        self.remote.volume_percent = volume.min(100);
        let percent = self.remote.volume_percent;
        if !self.send_remote_command(WorkKind::RemoteSetVolume(percent)) {
            self.remote.volume_percent = previous;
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
        let current = RemoteControls {
            shuffle: self.remote.shuffle,
            repeat: self.remote.repeat,
            volume_percent: self.remote.volume_percent,
            progress_base_ms: self.remote.progress_base_ms,
            progress_at: self.remote.progress_at,
        };
        // One record per command kind: a burst of taps shares the values
        // from before the burst instead of an intermediate optimistic one.
        if !self
            .remote
            .revert
            .iter()
            .any(|(pending, _)| *pending == command)
        {
            self.remote.revert.push((command, current));
            return true;
        }
        false
    }

    /// Retires the rollback record of a command that landed.
    fn confirm_remote_controls(&mut self, command: RemoteCommand) {
        self.remote
            .revert
            .retain(|(pending, _)| *pending != command);
    }

    /// Restores the controls shown before a rejected command.
    ///
    /// Works without a playback snapshot, and restores the seek position
    /// together with its observation time so the interpolation stays honest.
    /// Other pending records survive: a playback answer without control
    /// values must not discard them.
    fn reconcile_remote_controls(&mut self, command: RemoteCommand) {
        let state = self.remote_mut();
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
            let state = self.remote_mut();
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
        let state = self.remote_mut();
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
                let state = self.remote_mut();
                if state.devices_in_flight {
                    false
                } else {
                    state.devices_in_flight = true;
                    true
                }
            };
            if dispatch && !self.send_remote_command(WorkKind::LoadDevices) {
                self.remote_mut().devices_in_flight = false;
            }
        }
        let reload_now = {
            let state = self.remote_mut();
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

    /// Horizontal band for content rows and tiles: the viewport minus the
    /// system/cutout insets, with the usual [`PAD`] on both sides. Content
    /// laid out from this band stays inside the same clip that
    /// [`Self::content_rect`] establishes, so drawing and tap targets agree.
    fn content_band(&self) -> (f32, f32) {
        let insets = self.effective_insets();
        let x = insets.left + PAD;
        let width = (self.vw() - insets.left - insets.right - PAD * 2.0).max(0.0);
        (x, width)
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
            0 => self.live_home_height(),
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
    /// Mirrors exactly what [`SpotifastApp::draw_now_playing`] lays out.
    fn now_playing_height(&self) -> f32 {
        let state = self.remote();
        let art = self.remote_art_size(self.content_rect().h);
        let has_track = state
            .playback
            .as_ref()
            .is_some_and(|playback| playback.track.is_some());
        let devices = state.devices.len() as f32;
        NP_REMOTE_TOP_PAD // top inset, same as the draw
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
        188.0 + self.live_playlist_tracks.len() as f32 * ROW_H
    }

    /// Height of the live Home feed; the drawing code uses the same caps.
    fn live_home_height(&self) -> f32 {
        let recent = self.live_home.recently_played.len().min(HOME_RECENT_MAX);
        let playlists = self.live_home.made_for_you.len().min(HOME_PLAYLIST_MAX);
        let albums = self.live_home.new_releases.len().min(HOME_ALBUM_MAX);
        let (_, band) = self.content_band();
        let release_w = (band - 30.0) / 4.0;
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
        LIB_LIVE_HEADER_H + self.library_row_count() as f32 * ROW_H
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
        let mut actions = Vec::new();
        // Tapping outside the focused text field unfocuses it, persists
        // Settings edits, and dismisses the IME (Rule 2: shared across fields).
        // Selection chips belong to the focused field: tapping one never
        // unfocuses it (or dismisses the IME over the selection).
        let on_chip = matches!(
            hit.as_ref().map(|(_, action)| action),
            Some(
                TapAction::CopySelection
                    | TapAction::CutSelection
                    | TapAction::PasteSelection
                    | TapAction::SelectAllText
            )
        );
        let keeping_client_id = on_chip
            || matches!(
                hit.as_ref().map(|(_, action)| action),
                Some(TapAction::FocusClientId)
            )
            || (matches!(
                hit.as_ref().map(|(_, action)| action),
                Some(TapAction::AccountAction)
            ) && !self.spotify.is_logged_in()
                && self.spotify.client_id().trim().is_empty());
        if self.client_id_focused && !keeping_client_id {
            self.set_client_id_focused(false);
            self.persist_settings();
            actions.push(PlatformAction::HideSoftKeyboard);
            self.dirty = true;
        }
        let keeping_search = on_chip
            || matches!(
                hit.as_ref().map(|(_, action)| action),
                Some(TapAction::FocusSearch | TapAction::ClearSearch)
            );
        if self.search_focused && !keeping_search {
            self.set_search_focused(false);
            actions.push(PlatformAction::HideSoftKeyboard);
            self.dirty = true;
        }
        if let Some((rect, action)) = hit {
            actions.extend(self.perform_action(action, rect, x));
        }
        actions
    }

    fn perform_action(&mut self, action: TapAction, rect: Rect, x: f32) -> Vec<PlatformAction> {
        let mut actions = Vec::new();
        match action {
            TapAction::Tab(screen) => self.set_screen(screen),
            TapAction::PlayPause => {
                let playing = self.playback_is_playing();
                self.send_remote_command(if playing {
                    WorkKind::RemotePause
                } else {
                    WorkKind::RemotePlay { uris: None }
                });
            }
            TapAction::NextTrack => {
                self.send_remote_command(WorkKind::RemoteNext);
            }
            TapAction::PrevTrack => {
                self.send_remote_command(WorkKind::RemotePrevious);
            }
            TapAction::SeekBar => {
                let fraction = if rect.w > 0.0 {
                    ((x - rect.x) / rect.w).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let duration = self.playback_duration_ms();
                if duration > 0 {
                    let target = (fraction * duration as f32) as u32;
                    // Optimistic only once the command was actually queued:
                    // the bar follows the finger, the next state load corrects
                    // it. A refused dispatch moves nothing.
                    let created = self.remember_remote_controls(RemoteCommand::Seek);
                    if self.send_remote_command(WorkKind::RemoteSeek(target)) {
                        let state = self.remote_mut();
                        state.progress_base_ms = target;
                        state.progress_at = Some(Instant::now());
                    } else if created {
                        self.confirm_remote_controls(RemoteCommand::Seek);
                    }
                }
            }
            TapAction::TogglePerfHud => {
                self.spotify
                    .update_settings(|settings| settings.show_perf_hud = !settings.show_perf_hud);
                self.persist_settings();
            }
            TapAction::ToggleShuffle => {
                let created = self.remember_remote_controls(RemoteCommand::SetShuffle);
                self.remote.shuffle = !self.remote.shuffle;
                let enabled = self.remote.shuffle;
                if !self.send_remote_command(WorkKind::RemoteSetShuffle(enabled)) {
                    self.remote.shuffle = !enabled;
                    if created {
                        self.confirm_remote_controls(RemoteCommand::SetShuffle);
                    }
                }
            }
            TapAction::ToggleRepeat => {
                let created = self.remember_remote_controls(RemoteCommand::SetRepeat);
                let previous = self.remote.repeat;
                self.remote.repeat = previous.toggled();
                let mode = self.remote.repeat;
                if !self.send_remote_command(WorkKind::RemoteSetRepeat(mode)) {
                    // Restore the exact previous mode: the three-state cycle is
                    // not its own inverse.
                    self.remote.repeat = previous;
                    if created {
                        self.confirm_remote_controls(RemoteCommand::SetRepeat);
                    }
                }
            }
            TapAction::VolumeDown => {
                let volume = self
                    .remote
                    .volume_percent
                    .saturating_sub(REMOTE_VOLUME_STEP);
                self.send_remote_volume(volume);
            }
            TapAction::VolumeUp => {
                let volume = self
                    .remote
                    .volume_percent
                    .saturating_add(REMOTE_VOLUME_STEP)
                    .min(100);
                self.send_remote_volume(volume);
            }
            TapAction::RefreshDevices => self.request_remote_state(),
            TapAction::TransferDevice(device_id) => {
                // Re-resolve by id: a refreshed list may have reordered rows.
                let device = self
                    .remote
                    .devices
                    .iter()
                    .find(|device| device.id == device_id)
                    .cloned();
                if let Some(device) = device {
                    if !device.is_restricted {
                        self.send_remote_command(WorkKind::RemoteTransfer(device.id));
                    }
                }
            }
            TapAction::AccountAction => {
                if self.spotify.is_logged_in() {
                    self.client_id_hint = false;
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
                } else if matches!(self.account_status, AccountStatus::AuthInProgress) {
                    // One OAuth attempt at a time: a second browser launch
                    // would give the two attempts the same failure channel,
                    // so a late failure of the first could cancel the second.
                    // The outstanding round-trip resolves this state (the
                    // browser callback, a launch failure, or on_resume).
                    self.client_id_hint = false;
                } else if self.spotify.client_id().trim().is_empty() {
                    if self.screen != Screen::Settings {
                        self.set_screen(Screen::Settings);
                    }
                    // An explicit request for guidance supersedes a stale
                    // login error; a persistent error stays otherwise.
                    if matches!(self.account_status, AccountStatus::AuthError(_)) {
                        self.account_status = AccountStatus::LoggedOut;
                    }
                    self.client_id_focused = true;
                    self.reset_field_edit(TextField::ClientId);
                    self.mark_field_edited(TextField::ClientId);
                    self.client_id_hint = true;
                    self.dirty = true;
                    actions.push(PlatformAction::ShowSoftKeyboard);
                } else {
                    self.client_id_hint = false;
                    // The browser leaves the app: persist the client id first
                    // and never start a login whose client id is not saved.
                    // A deferred Cut save leaves the pre-Cut ID on disk while
                    // the authorize URL would use the in-memory one, so block
                    // the launch until the clipboard write settles.
                    let save = self.persist_settings();
                    if save == SettingsSave::DeferredCut {
                        self.account_status = AccountStatus::AuthError(
                            "Clipboard operation still finishing. Try sign-in again.".to_string(),
                        );
                    } else if let Some(err) = self.settings_error.clone() {
                        self.account_status = AccountStatus::AuthError(err);
                    } else {
                        match self.spotify.try_begin_oauth_url() {
                            Ok(url) => {
                                self.account_status = AccountStatus::AuthInProgress;
                                self.pending_login_state =
                                    self.spotify.pending_pkce().map(|pending| pending.state);
                                let url = AuthorizeUrl::new(url);
                                self.pending_authorize_url = Some(url.clone());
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
                // Tap-to-place: the caret lands on the tapped glyph (and any
                // selection collapses), hit-tested on real advances.
                let index = self.char_index_in_field(TextField::ClientId, x);
                self.client_edit.cursor = index;
                self.client_edit.anchor = None;
                self.mark_field_edited(TextField::ClientId);
                actions.push(PlatformAction::ShowSoftKeyboard);
            }
            TapAction::CopySelection => {
                actions.extend(self.copy_selection());
            }
            TapAction::CutSelection => {
                actions.extend(self.cut_selection());
            }
            TapAction::PasteSelection => {
                // Resolved by the platform into PasteText, which replaces
                // the selection through the field filter.
                actions.push(PlatformAction::ReadClipboard);
            }
            TapAction::SelectAllText => {
                self.select_all_in_field();
            }
            TapAction::Back => {
                if let Some(previous) = self.history.pop() {
                    if previous != Screen::Settings {
                        self.client_id_hint = false;
                    }
                    self.screen = previous;
                    // Reload the restored screen: the detail slots are shared.
                    self.request_screen_data();
                }
            }
            TapAction::FocusSearch => {
                self.search_focused = true;
                let index = self.char_index_in_field(TextField::Search, x);
                self.search_edit.cursor = index;
                self.search_edit.anchor = None;
                self.mark_field_edited(TextField::Search);
                actions.push(PlatformAction::ShowSoftKeyboard);
            }
            TapAction::ClearSearch => {
                self.search_query.clear();
                self.search_edit = TextEditState::default();
                self.mark_field_edited(TextField::Search);
                self.live_search = None;
                self.search_requested.clear();
                self.search_due = None;
                // Results are gone: a retained offset would leave the field
                // behind the header with nothing left to scroll.
                self.scroll[Screen::Search.scroll_slot()] = ScrollState::default();
            }
            TapAction::OpenAlbum(album_id) => self.set_screen(Screen::AlbumDetail(album_id)),
            TapAction::OpenArtist(artist_id) => self.set_screen(Screen::ArtistDetail(artist_id)),
            TapAction::OpenLivePlaylist { origin, index } => {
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
                if let Some(track) = self.live_track(source, index) {
                    self.remote_play_track(&track);
                }
            }
            TapAction::LiveLike(source, index) => {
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
        font::push_text_with_dpi(&mut self.draw_list, x, y, text, scale, color, 0.0, self.dpi);
    }

    fn text_max(&mut self, x: f32, y: f32, text: &str, scale: f32, color: u32, max_w: f32) {
        font::push_text_with_dpi(
            &mut self.draw_list,
            x,
            y,
            text,
            scale,
            color,
            max_w,
            self.dpi,
        );
    }

    fn text_bold(&mut self, x: f32, y: f32, text: &str, scale: f32, color: u32) {
        font::push_text_bold_with_dpi(&mut self.draw_list, x, y, text, scale, color, 0.0, self.dpi);
    }

    fn text_max_bold(&mut self, x: f32, y: f32, text: &str, scale: f32, color: u32, max_w: f32) {
        font::push_text_bold_with_dpi(
            &mut self.draw_list,
            x,
            y,
            text,
            scale,
            color,
            max_w,
            self.dpi,
        );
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
            Screen::Home => self.draw_live_home(),
            Screen::Search => self.draw_live_search(),
            Screen::Library => self.draw_live_library(),
            Screen::PlaylistDetail(index) => self.draw_live_playlist_detail(index),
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
        self.draw_selection_chips();
        self.draw_header();
        if self.screen != Screen::NowPlaying {
            self.draw_mini_player();
            self.draw_tab_bar();
        }
        if self.spotify.show_perf_hud() {
            self.draw_perf_hud();
        }
    }

    /// The one notice drawn above the tab bar, visible on every screen.
    ///
    /// Account state and live feedback can both matter, so they share the
    /// strip instead of one hiding the other: an account error or an
    /// in-flight browser round-trip stays first and tappable (R-UI-5), and
    /// the newest live action result follows on the second line with its own
    /// neutral color (R-UI-7). Settings already renders both in its feedback
    /// row, so the floating strip is suppressed there except for live
    /// feedback.
    fn notice(&self) -> Option<Notice> {
        let live = self.live_status.clone();
        if self.screen == Screen::Settings {
            return live.map(|status| Notice::new(status, COLOR_TEXT_DIM));
        }
        let account = match &self.account_status {
            AccountStatus::AuthError(message) => Some((message.clone(), COLOR_ERROR)),
            AccountStatus::AuthInProgress => Some((
                "Waiting for browser callback...".to_string(),
                COLOR_TEXT_DIM,
            )),
            AccountStatus::LoggedOut | AccountStatus::LoggedIn(_) => None,
        };
        match (account, live) {
            (Some((text, color)), Some(detail)) => Some(Notice {
                detail: Some(detail),
                tap_settings: true,
                ..Notice::new(text, color)
            }),
            (Some((text, color)), None) => Some(Notice {
                tap_settings: true,
                ..Notice::new(text, color)
            }),
            (None, Some(live)) => Some(Notice::new(live, COLOR_TEXT_DIM)),
            (None, None) => None,
        }
    }

    /// Fixed feedback for live actions, above the tab bar.
    fn draw_live_notice(&mut self) {
        let Some(notice_text) = self.notice() else {
            return;
        };
        let insets = self.effective_insets();
        let width = (self.vw() - insets.left - insets.right - PAD * 2.0).max(0.0);
        let (first, wrapped) = wrap_notice(&notice_text.text, width - 24.0);
        // Every message keeps its own line and color: a wrapped account error
        // is never dropped just because live feedback also exists.
        let mut lines = vec![(first, notice_text.color)];
        if !wrapped.is_empty() {
            lines.push((wrapped, notice_text.color));
        }
        if let Some(detail) = notice_text.detail.clone() {
            lines.push((detail, COLOR_TEXT_DIM));
        }
        let notice_h = 40.0 + 19.0 * (lines.len().saturating_sub(1)) as f32;
        let notice = Rect::new(
            PAD + insets.left,
            self.vh() - insets.bottom - self.tab_height() - self.mini_height() - notice_h - 12.0,
            width,
            notice_h,
        );
        self.rect(notice, 0xE624_2424, 10.0);
        for (index, (line, color)) in lines.iter().enumerate() {
            self.text_max(
                notice.x + 12.0,
                notice.y + 12.0 + 19.0 * index as f32,
                line,
                1.0,
                *color,
                notice.w - 24.0,
            );
        }
        if notice_text.tap_settings {
            // Retry lives in Settings (Client ID + Sign in): make the notice
            // lead there instead of being a dead message.
            self.tap(notice, TapAction::Tab(Screen::Settings));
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
        // Align title cap-top snugly below insets.top and center icons on the
        // title's cap-height center so chevron, title, and gear share one axis.
        let cap_top = insets.top + HEADER_TOP_PAD;
        let cap_h = font::cap_height(HEADER_TITLE_SCALE);
        let cap_center_y = cap_top + cap_h * 0.5;
        let title_y = cap_top - font::cap_top_offset(HEADER_TITLE_SCALE);
        let back = !matches!(
            &self.screen,
            Screen::Home | Screen::Search | Screen::Library | Screen::Settings
        );
        if back {
            let tap_rect = Rect::new(
                insets.left + HEADER_BACK_LEFT,
                insets.top,
                HEADER_BACK_SIZE,
                HEADER_H,
            );
            let icon_rect = Rect::new(
                tap_rect.center().0 - HEADER_BACK_ICON_SIZE * 0.5,
                cap_center_y - HEADER_BACK_ICON_SIZE * 0.5,
                HEADER_BACK_ICON_SIZE,
                HEADER_BACK_ICON_SIZE,
            );
            self.icon(DrawKind::IconBack, icon_rect, COLOR_TEXT);
            self.tap(tap_rect, TapAction::Back);
        }
        let title = match &self.screen {
            Screen::Home => "Spotifast".to_string(),
            Screen::Search => "Search".to_string(),
            Screen::Library => "Your Library".to_string(),
            Screen::PlaylistDetail(_) => self
                .opened_live_playlist()
                .map_or_else(|| "Playlist".to_string(), |playlist| playlist.name.clone()),
            Screen::NowPlaying => "Now Playing".to_string(),
            Screen::Settings => "Settings".to_string(),
            Screen::AlbumDetail(_) => "Album".to_string(),
            Screen::ArtistDetail(_) => "Artist".to_string(),
            Screen::AddToPlaylist(_) => "Add to playlist".to_string(),
        };
        let title_x = insets.left
            + if back {
                HEADER_BACK_LEFT + HEADER_BACK_SIZE + HEADER_BACK_GAP
            } else {
                PAD
            };
        let right_reserved = if matches!(&self.screen, Screen::Home) {
            PAD + HEADER_GEAR_ICON_SIZE + 8.0
        } else {
            PAD
        };
        let title_max_w = (width - insets.right - right_reserved - title_x).max(0.0);
        // `max_width <= 0` means "unlimited" to the text helper, which would
        // overlap the gear/back controls: skip the title when no width remains.
        if title_max_w > 0.0 {
            self.text_max_bold(
                title_x,
                title_y,
                &title,
                HEADER_TITLE_SCALE,
                COLOR_TEXT,
                title_max_w,
            );
        }
        if matches!(&self.screen, Screen::Home) {
            let gear_pad = (HEADER_GEAR_SIZE - HEADER_GEAR_ICON_SIZE) * 0.5;
            let tap_rect = Rect::new(
                width - insets.right - PAD - HEADER_GEAR_ICON_SIZE - gear_pad,
                insets.top,
                HEADER_GEAR_SIZE,
                HEADER_H,
            );
            let icon_rect = Rect::new(
                width - insets.right - PAD - HEADER_GEAR_ICON_SIZE,
                cap_center_y - HEADER_GEAR_ICON_SIZE * 0.5,
                HEADER_GEAR_ICON_SIZE,
                HEADER_GEAR_ICON_SIZE,
            );
            self.icon(DrawKind::IconSettings, icon_rect, COLOR_TEXT_DIM);
            self.tap(tap_rect, TapAction::Tab(Screen::Settings));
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
        self.artwork_for(track.artwork_url.as_deref(), art, 6.0);
        let text_x = art.right() + 10.0;
        let text_w = (width - insets.right - text_x - 92.0).max(0.0);
        self.text_max_bold(text_x, top + 12.0, &track.title, 1.2, COLOR_TEXT, text_w);
        // Playback is remote control of another device: say so instead of
        // implying the app plays this track itself (Rule 1).
        let subtitle = self.remote_device_label();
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
        let (x, width) = self.content_band();
        let row = Rect::new(x, y, width, ROW_H - 4.0);
        let is_current = self
            .current_track()
            .is_some_and(|current| current.id == track.id);
        if is_current {
            self.rect(row, 0x1A1D_B954, 8.0);
        }
        let art = Rect::new(row.x + 2.0, row.y + 6.0, 40.0, 40.0);
        self.artwork_for(track.artwork_url.as_deref(), art, 6.0);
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

    /// Neutral dark tile shown while artwork loads.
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
    /// Without Web API data there is nothing truthful to show: invented
    /// tracks must never masquerade as the user's library.
    fn draw_content_placeholder(&mut self) {
        let content = self.content_rect();
        self.draw_empty_state_in(content, "Sign in to Spotify", "Sign in under Settings");
    }

    /// Centered empty state with a Settings shortcut, optically centered inside
    /// `area` with consistent cap/descender-aware vertical rhythm.
    fn draw_empty_state_in(&mut self, area: Rect, title: &str, subtitle: &str) {
        let cx = area.x + area.w * 0.5;
        let icon_vis_h = EMPTY_ICON_SIZE * (LIBRARY_ICON_BOTTOM_NORM - LIBRARY_ICON_TOP_NORM);
        let title_cap_h = font::cap_height(EMPTY_TITLE_SCALE);
        let title_desc = font::descent(EMPTY_TITLE_SCALE);
        let sub_cap_h = font::cap_height(EMPTY_SUBTITLE_SCALE);
        let sub_desc = font::descent(EMPTY_SUBTITLE_SCALE);
        let stack_h = icon_vis_h
            + EMPTY_ICON_TO_TITLE_GAP
            + title_cap_h
            + title_desc
            + EMPTY_TITLE_TO_SUBTITLE_GAP
            + sub_cap_h
            + sub_desc
            + EMPTY_SUBTITLE_TO_BTN_GAP
            + EMPTY_BTN_H;
        let max_top = (area.bottom() - stack_h).max(area.y);
        let vis_top =
            (area.y + area.h * EMPTY_OPTICAL_CENTER_RATIO - stack_h * 0.5).clamp(area.y, max_top);
        let icon_y = vis_top - EMPTY_ICON_SIZE * LIBRARY_ICON_TOP_NORM;
        self.icon(
            DrawKind::IconLibrary,
            Rect::new(
                cx - EMPTY_ICON_SIZE * 0.5,
                icon_y,
                EMPTY_ICON_SIZE,
                EMPTY_ICON_SIZE,
            ),
            COLOR_TEXT_FAINT,
        );
        let title_cap_top = vis_top + icon_vis_h + EMPTY_ICON_TO_TITLE_GAP;
        let title_y = title_cap_top - font::cap_top_offset(EMPTY_TITLE_SCALE);
        self.text_center_bold(cx, title_y, title, EMPTY_TITLE_SCALE, COLOR_TEXT);
        let sub_cap_top = title_cap_top + title_cap_h + title_desc + EMPTY_TITLE_TO_SUBTITLE_GAP;
        let sub_y = sub_cap_top - font::cap_top_offset(EMPTY_SUBTITLE_SCALE);
        self.text_center(cx, sub_y, subtitle, EMPTY_SUBTITLE_SCALE, COLOR_TEXT_DIM);
        let button_y = sub_cap_top + sub_cap_h + sub_desc + EMPTY_SUBTITLE_TO_BTN_GAP;
        let button = Rect::new(cx - EMPTY_BTN_W * 0.5, button_y, EMPTY_BTN_W, EMPTY_BTN_H);
        self.rect(button, COLOR_ACCENT, EMPTY_BTN_H * 0.5);
        let btn_text_y = button.y + (button.h - font::cap_height(EMPTY_BTN_TEXT_SCALE)) * 0.5
            - font::cap_top_offset(EMPTY_BTN_TEXT_SCALE);
        self.text_center_bold(
            cx,
            btn_text_y,
            "Open Settings",
            EMPTY_BTN_TEXT_SCALE,
            0xFF00_0000,
        );
        // Only an on-screen CTA is actionable: a short area (small viewport or
        // an open IME) clips the draw, so it must not leave a live tap target.
        if button.x >= area.x
            && button.y >= area.y
            && button.right() <= area.right()
            && button.bottom() <= area.bottom()
        {
            self.tap(button, TapAction::Tab(Screen::Settings));
        }
    }

    // -- live screens ------------------------------------------------------

    /// Small centered hint without a navigation button (loading states),
    /// sharing the empty-state typography rhythm and optical centering.
    fn draw_hint(&mut self, title: &str, subtitle: &str) {
        let content = self.content_rect();
        let cx = content.x + content.w * 0.5;
        let title_cap_h = font::cap_height(EMPTY_TITLE_SCALE);
        let title_desc = font::descent(EMPTY_TITLE_SCALE);
        let sub_cap_h = font::cap_height(EMPTY_SUBTITLE_SCALE);
        let sub_desc = font::descent(EMPTY_SUBTITLE_SCALE);
        let stack_h = title_cap_h + title_desc + EMPTY_TITLE_TO_SUBTITLE_GAP + sub_cap_h + sub_desc;
        let title_cap_top = content.y + content.h * EMPTY_OPTICAL_CENTER_RATIO - stack_h * 0.5;
        let title_y = title_cap_top - font::cap_top_offset(EMPTY_TITLE_SCALE);
        self.text_center_bold(cx, title_y, title, EMPTY_TITLE_SCALE, COLOR_TEXT);
        let sub_cap_top = title_cap_top + title_cap_h + title_desc + EMPTY_TITLE_TO_SUBTITLE_GAP;
        let sub_y = sub_cap_top - font::cap_top_offset(EMPTY_SUBTITLE_SCALE);
        self.text_center(cx, sub_y, subtitle, EMPTY_SUBTITLE_SCALE, COLOR_TEXT_DIM);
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
        let (x, width) = self.content_band();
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
        let (x, width) = self.content_band();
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

    /// Search field of the live search screen.
    fn draw_search_field(&mut self, x: f32, y: f32, width: f32) {
        let field = Rect::new(x, y, width, SEARCH_FIELD_H);
        // A scrolled field can sit behind the header: only the visible part is
        // tappable, so clip both targets to the content area.
        let content = self.content_rect();
        let visible = |rect: Rect| {
            let x0 = rect.x.max(content.x);
            let y0 = rect.y.max(content.y);
            let x1 = rect.right().min(content.right());
            let y1 = rect.bottom().min(content.bottom());
            Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
        };
        self.rect(field, COLOR_CARD, 12.0);
        // Field tap first: the clear button (pushed later) must win the
        // reverse hit-test inside the field.
        let field_tap = visible(field);
        if field_tap.w > 0.0 && field_tap.h > 0.0 {
            self.tap(field_tap, TapAction::FocusSearch);
        }
        self.icon(
            DrawKind::IconSearch,
            Rect::new(field.x + 12.0, field.y + 12.0, 24.0, 24.0),
            COLOR_TEXT_DIM,
        );
        let text_x = field.x + 46.0;
        self.search_text_x = text_x;
        self.search_text_max_w = field.w - 70.0;
        let text_y = field.y + 16.0;
        if self.search_query.is_empty() {
            if self.search_focused {
                self.draw_field_caret(TextField::Search, text_x, text_y);
            } else {
                self.text(
                    text_x,
                    text_y,
                    "Artists, songs, albums",
                    SEARCH_TEXT_SCALE,
                    COLOR_TEXT_FAINT,
                );
            }
        } else {
            self.search_edit
                .clamp(char_count(&self.search_query.clone()));
            self.draw_field_selection(TextField::Search, text_x, text_y);
            self.text_max(
                text_x,
                text_y,
                &self.search_query.clone(),
                SEARCH_TEXT_SCALE,
                COLOR_TEXT,
                field.w - 70.0,
            );
            if self.search_focused {
                self.draw_field_caret(TextField::Search, text_x, text_y);
            }
            let clear = Rect::new(field.right() - 36.0, field.y + 12.0, 24.0, 24.0);
            self.circle_center(clear.center().0, clear.center().1, 22.0, 0x33FF_FFFF);
            // Centre the x glyph's ink on the circle centre: the line-box
            // top for a lowercase x sits well below its cap centre, which
            // is what left the glyph visibly low in its button.
            let (cx, cy) = clear.center();
            self.text_center(
                cx,
                cy - font::glyph_center_y_offset('x', 1.0, self.dpi),
                "x",
                1.0,
                COLOR_TEXT_DIM,
            );
            let clear_tap = visible(clear);
            if clear_tap.w > 0.0 && clear_tap.h > 0.0 {
                self.tap(clear_tap, TapAction::ClearSearch);
            }
        }
    }

    /// Selection wash behind the selected run of `field` (drawn before the
    /// glyphs so the text stays readable on top of it).
    fn draw_field_selection(&mut self, field: TextField, text_x: f32, text_y: f32) {
        let text = self.field_text(field);
        let Some((start, end)) = self.edit_state(field).selection() else {
            return;
        };
        let scale = self.field_text_scale(field);
        let visible = font::visible_char_count(&text, self.field_text_max_w(field), scale);
        let start = start.min(visible);
        let end = end.min(visible);
        if end <= start {
            return;
        }
        let x0 = text_x + font::x_for_char_index(&text, start, scale);
        let x1 = text_x + font::x_for_char_index(&text, end, scale);
        self.rect(
            Rect::new(x0, text_y, (x1 - x0).max(0.0), font::line_height(scale)),
            COLOR_SELECTION,
            2.0,
        );
    }

    /// Caret bar at the field's cursor position (drawn after the glyphs).
    fn draw_field_caret(&mut self, field: TextField, text_x: f32, text_y: f32) {
        let text = self.field_text(field);
        let edit = *self.edit_state(field);
        let scale = self.field_text_scale(field);
        let visible = font::visible_char_count(&text, self.field_text_max_w(field), scale);
        let index = edit.cursor.min(visible);
        let x = text_x + font::x_for_char_index(&text, index, scale);
        self.rect(
            Rect::new(x, text_y + 1.0, 2.0, font::line_height(scale) - 2.0),
            COLOR_ACCENT,
            1.0,
        );
    }

    /// Floating Copy/Cut/Paste/All chips above the keyboard/tab bar while a
    /// selection exists in the focused field. This is the selection
    /// affordance for the GLES surface (no popup framework exists); chips
    /// are drawn last so their hit rects win the reverse tap search.
    fn draw_selection_chips(&mut self) {
        let Some(field) = self.editable_field() else {
            return;
        };
        let text = self.field_text(field);
        let mut edit = *self.edit_state(field);
        edit.clamp(char_count(&text));
        if edit.selection().is_none() {
            return;
        }
        const CHIP_H: f32 = 36.0;
        const GAP: f32 = 8.0;
        let labels = [
            ("Copy", TapAction::CopySelection),
            ("Cut", TapAction::CutSelection),
            ("Paste", TapAction::PasteSelection),
            ("All", TapAction::SelectAllText),
        ];
        let widths: Vec<f32> = labels
            .iter()
            .map(|(label, _)| font::measure_text(label, 1.0) + 28.0)
            .collect();
        let total: f32 = widths.iter().sum::<f32>() + GAP * (labels.len() as f32 - 1.0);
        let insets = self.effective_insets();
        let mut y =
            self.vh() - insets.bottom - self.tab_height() - self.mini_height() - CHIP_H - 12.0;
        // Stay clear of the notice strip anchored at the same edge (its
        // height formula mirrors draw_live_notice).
        if let Some(notice) = self.notice() {
            let width = (self.vw() - insets.left - insets.right - PAD * 2.0).max(0.0);
            let (_, wrapped) = wrap_notice(&notice.text, width - 24.0);
            let lines = 1 + usize::from(!wrapped.is_empty()) + usize::from(notice.detail.is_some());
            y -= 40.0 + 19.0 * (lines.saturating_sub(1)) as f32 + 12.0;
        }
        let mut x = ((self.vw() - total) * 0.5).max(insets.left + PAD);
        for ((label, action), width) in labels.iter().zip(widths.iter()) {
            let chip = Rect::new(x, y, *width, CHIP_H);
            self.rect(chip, COLOR_CARD, CHIP_H * 0.5);
            self.text_center(
                chip.x + chip.w * 0.5,
                chip.y + CHIP_H * 0.5 - (font::cap_top_offset(1.0) + font::cap_height(1.0) * 0.5),
                label,
                1.0,
                COLOR_TEXT,
            );
            self.tap(chip, action.clone());
            x += width + GAP;
        }
    }
    fn draw_live_search(&mut self) {
        let content = self.content_rect();
        let offset = self.scroll[1].offset;
        let (x, width) = self.content_band();
        let mut y = content.y + 8.0 - offset;
        self.draw_search_field(x, y, width);
        y += SEARCH_FIELD_H + 12.0;

        if !self.spotify.is_logged_in() {
            let below_search = Rect::new(content.x, y, content.w, (content.bottom() - y).max(0.0));
            self.draw_empty_state_in(below_search, "Sign in to Spotify", "Sign in under Settings");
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
        let (x, width) = self.content_band();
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
        let (x, width) = self.content_band();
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
        let (x, width) = self.content_band();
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
        let (x, width) = self.content_band();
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

    /// Now Playing: Spotify Connect remote control, never in-app playback
    /// (Rule 1).
    fn draw_now_playing(&mut self) {
        let content = self.content_rect();
        let (x0, width) = self.content_band();
        let cx = x0 + width * 0.5;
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
            let state = self.remote();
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
        let mut y = content.y + NP_REMOTE_TOP_PAD - offset;

        let label = match &device {
            Some(device) => format!("REMOTE CONTROL · {}", device.label()),
            None => "REMOTE · No active device".to_string(),
        };
        self.text_center_bold(cx, y, &label, 1.2, COLOR_ACCENT);
        y += 26.0;

        let art_size = self.remote_art_size(content.h);
        let art = Rect::new(x0 + (width - art_size) * 0.5, y, art_size, art_size);
        match &track {
            Some(track) => self.artwork_for(track.artwork_url.as_deref(), art, 14.0),
            None => self.placeholder_art(art, 14.0),
        }
        y = art.bottom() + 14.0;

        if let Some(track) = &track {
            let title_w = width - 32.0;
            let title = track.title.clone();
            let title_scale = 1.8;
            let title_x =
                x0 + (width - font::measure_text_bold(&title, title_scale).min(title_w)) * 0.5;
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
            self.text_center(cx, y, &artist, 1.2, COLOR_TEXT_DIM);
            y += 30.0;
        } else {
            self.text_center(cx, y, "Nothing playing", 1.4, COLOR_TEXT_DIM);
            y += 34.0;
        }

        // Seek bar over the interpolated remote position.
        let bar = Rect::new(x0 + 8.0, y, width - 16.0, 18.0);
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

        // Transport controls of the remote device. Sizes and gaps scale
        // down together when the inset-adjusted band is narrower than the
        // 196 dp minimum; above it the four gaps share the leftover width
        // (clamped to 22 dp). The group therefore fits the band at any width.
        let center = cx;
        let scale = (width / 196.0).min(1.0);
        let gap = ((width - 196.0 * scale) / 4.0).clamp(0.0, 22.0 * scale);
        let sizes = [28.0_f32, 34.0, 72.0, 34.0, 28.0].map(|size| size * scale);
        let group_w: f32 = sizes.iter().sum::<f32>() + gap * 4.0;
        let mut control_x = center - group_w * 0.5;
        let shuffle_rect = Rect::new(control_x, y + 4.0 * scale, sizes[0], sizes[0]);
        control_x += sizes[0] + gap;
        let prev = Rect::new(control_x, y, sizes[1], sizes[1]);
        control_x += sizes[1] + gap;
        let play = Rect::new(control_x, y - 14.0 * scale, sizes[2], sizes[2]);
        control_x += sizes[2] + gap;
        let next = Rect::new(control_x, y, sizes[3], sizes[3]);
        control_x += sizes[3] + gap;
        let repeat_rect = Rect::new(control_x, y + 4.0 * scale, sizes[4], sizes[4]);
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
            Rect::new(
                play.x + 20.0 * scale,
                play.y + 20.0 * scale,
                32.0 * scale,
                32.0 * scale,
            ),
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
        let volume_row = Rect::new(x0, y, width, 36.0);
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
        self.text_bold(x0, y, "Connect devices", 1.6, COLOR_TEXT);
        let refresh = Rect::new(x0 + width - 120.0, y - 6.0, 120.0, 30.0);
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
            self.text_center(cx, y + 8.0, message, 1.1, COLOR_TEXT_DIM);
            return;
        }
        for (index, device) in devices.iter().enumerate() {
            let row = Rect::new(x0, y + index as f32 * ROW_H, width, ROW_H - 6.0);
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
        let (x, width) = self.content_band();
        let mut y = content.y + 10.0 - offset;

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
            let max_w = (width - 28.0).max(0.0);
            let (first, second) = wrap_notice(&message, max_w);
            let row_h = if second.is_empty() {
                SETTINGS_ROW_H - 6.0
            } else {
                SETTINGS_ROW_H + 10.0
            };
            let row = Rect::new(x, y, width, row_h);
            self.rect(row, COLOR_SURFACE, 10.0);
            if second.is_empty() {
                self.text_max(row.x + 14.0, row.y + 20.0, &first, 1.0, color, max_w);
            } else {
                self.text_max(row.x + 14.0, row.y + 14.0, &first, 1.0, color, max_w);
                self.text_max(row.x + 14.0, row.y + 34.0, &second, 1.0, color, max_w);
            }
            y += row_h + 6.0;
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
            x + width * 0.5,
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
        let text_x = row.x + 14.0;
        let text_y = row.y + 31.0;
        self.client_text_x = text_x;
        self.client_text_max_w = row.w - 28.0;
        if client_id.is_empty() {
            if focused {
                self.draw_field_caret(TextField::ClientId, text_x, text_y);
            } else {
                self.text_max(
                    text_x,
                    text_y,
                    "Tap to enter Spotify Client ID",
                    CLIENT_ID_TEXT_SCALE,
                    COLOR_TEXT_FAINT,
                    row.w - 28.0,
                );
            }
        } else {
            self.client_edit.clamp(char_count(&client_id));
            self.draw_field_selection(TextField::ClientId, text_x, text_y);
            self.text_max(
                text_x,
                text_y,
                &client_id,
                CLIENT_ID_TEXT_SCALE,
                COLOR_TEXT,
                row.w - 28.0,
            );
            if focused {
                self.draw_field_caret(TextField::ClientId, text_x, text_y);
            }
        }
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

    /// Feedback row text: login progress/errors first, then empty-client-id
    /// guidance, then settings errors.
    fn settings_feedback(&self) -> Option<(String, u32)> {
        match &self.account_status {
            AccountStatus::AuthInProgress => Some((
                "Waiting for browser callback...".to_string(),
                COLOR_TEXT_DIM,
            )),
            AccountStatus::AuthError(message) => Some((message.clone(), COLOR_ERROR)),
            AccountStatus::LoggedOut | AccountStatus::LoggedIn(_) => {
                if self.client_id_hint && self.spotify.client_id().trim().is_empty() {
                    Some((
                        "Enter your Client ID above, then Sign in".to_string(),
                        COLOR_TEXT_DIM,
                    ))
                } else {
                    self.session_warning
                        .clone()
                        .or_else(|| self.settings_error.clone())
                        .map(|message| (message, COLOR_ERROR))
                }
            }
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
    use spotifast_store::bench_fixtures::build_stress_liked_tracks;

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

    /// A grant with both playback scopes, as a completed login leaves it.
    fn grant_playback(app: &SpotifastApp) {
        app.spotify
            .restore_tokens(spotifast_spotify::auth::AuthTokens {
                access_token: "AT".into(),
                refresh_token: None,
                expires_at_unix: u64::MAX,
                token_type: "Bearer".into(),
                scope: "user-read-playback-state user-modify-playback-state".into(),
            });
    }

    /// Signed-in app with a dead worker: live screens draw from lists the
    /// test seeds explicitly, without touching the network.
    fn seeded_app() -> (TestDir, SpotifastApp) {
        let (dir, mut app) = test_app();
        grant_playback(&app);
        app.worker = DataWorker::disconnected_for_tests();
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
        let (_dir, mut app) = seeded_app();
        app.resize(540, 960, 1.0);
        app.live_liked_tracks = build_stress_liked_tracks(10_000);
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
        let doubled: Vec<Track> = app.live_liked_tracks.clone();
        app.live_liked_tracks.extend(doubled);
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
    fn touch_tap_controls_the_remote_device_and_toggles_like() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Library);
        pump_until(&mut app, "library", |app| !app.live_liked_tracks.is_empty());
        let _ = app.tick_and_build_frame(0.016);

        // Row tap asks the active device to play; nothing plays in-app.
        let row = find_target(&app, &TapAction::LivePlay(LiveSource::LibraryLiked, 0));
        tap_rect(&mut app, row);
        pump_until(&mut app, "remote play", |_| {
            server.request_count("PUT /v1/me/player/play") == 1
        });
        assert!(!app.audio_engine().snapshot().playing);

        // Heart toggle flips the row optimistically and the API confirms it.
        let heart = find_target(&app, &TapAction::LiveLike(LiveSource::LibraryLiked, 0));
        let before = app.live_liked_tracks[0].liked;
        tap_rect(&mut app, heart);
        assert_eq!(app.live_liked_tracks[0].liked, !before);
        pump_until(&mut app, "like confirmed", |app| {
            app.pending_likes.is_empty()
        });
        assert_eq!(app.live_liked_tracks[0].liked, !before);
    }

    #[test]
    fn drag_and_fling_scrolls_library() {
        let (_dir, mut app) = seeded_app();
        app.resize(540, 960, 1.0);
        app.live_liked_tracks = build_stress_liked_tracks(100);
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
        app.remote.playback = Some(RemotePlaybackState {
            track: Some(Track {
                id: "t1".into(),
                title: "Song".into(),
                ..Track::default()
            }),
            ..RemotePlaybackState::default()
        });
        let _ = app.tick_and_build_frame(0.016);
        let info = find_target(&app, &TapAction::Tab(Screen::NowPlaying));
        tap_rect(&mut app, info);
        assert_eq!(app.screen(), Screen::NowPlaying);
        app.handle_input(InputEvent::BackKey);
        assert_eq!(app.screen(), Screen::Library);
    }

    #[test]
    fn search_debounces_and_backspace_clears() {
        let server = LoopbackServer::spawn(live_routes);
        let (_dir, mut app) = live_app(&server);
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        for ch in "night".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert_eq!(app.search_query, "night");
        assert_eq!(server.request_count("GET /v1/search"), 0, "debounce first");
        pump_until(&mut app, "search", |app| app.live_search.is_some());
        assert_eq!(server.request_count("GET /v1/search"), 1);

        for _ in 0.."night".chars().count() {
            app.handle_input(InputEvent::Backspace);
        }
        assert!(app.search_query.is_empty());
        let (dl, _) = app.tick_and_build_frame(0.016);
        // Empty query draws the field and its hint, never result rows.
        assert!(!dl
            .cmds
            .iter()
            .any(|cmd| cmd.kind == DrawKind::TexturedRect.as_u32()));
    }

    #[test]
    fn texture_uploads_start_with_the_glyph_atlas_only() {
        let (_dir, mut app) = test_app();
        let uploads = app.take_pending_texture_uploads();
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].0, font::ATLAS_TEXTURE_ID);
        assert_eq!(
            (uploads[0].1.width, uploads[0].1.height),
            (font::atlas_image().width, font::atlas_image().height)
        );
        assert!(app.take_pending_texture_uploads().is_empty());

        // Screens without newly decoded artwork queue no further uploads.
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Home);
        let _ = app.tick_and_build_frame(0.016);
        assert!(app.take_pending_texture_uploads().is_empty());
    }

    #[test]
    fn reseed_all_requeues_atlas_for_an_empty_renderer() {
        let mut registry = TextureRegistry::new();
        registry.insert_artwork("https://example.com/cover.jpg", RgbaImage::new(2, 2));
        assert!(!registry.take_pending().is_empty());
        assert!(registry.take_pending().is_empty());

        registry.reseed_all();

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
        // Cleared on reseed, so the same URLs are requestable again.
        assert!(registry.wants_artwork("https://example.com/cover.jpg"));
    }

    #[test]
    fn software_renderer_outputs_valid_rgba_frames_for_all_screens() {
        let (_dir, mut app) = seeded_app();
        app.resize(540, 960, 1.0);
        app.live_playlists = vec![Playlist {
            id: "p1".into(),
            name: "Mix One".into(),
            ..Playlist::default()
        }];
        app.live_playlist_open = Some("p1".into());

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
        // Header gear tap sits inside the header band below insets.top,
        // clear of the right edge.
        let gear = app
            .tap_targets
            .iter()
            .find(|target| {
                target.action == TapAction::Tab(Screen::Settings)
                    && target.rect.y >= insets.top
                    && target.rect.bottom() <= HEADER_H + insets.top + 0.5
            })
            .expect("header gear tap target");
        assert_eq!(gear.rect.y, insets.top);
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
    fn header_is_snug_and_clear_across_screens_portrait_and_landscape() {
        let (_dir, mut app) = seeded_app();
        app.live_playlists = vec![Playlist {
            id: "pl-1".into(),
            name: "Élan Mix".into(),
            ..Playlist::default()
        }];
        app.live_playlist_open = Some("pl-1".into());

        let viewports = [
            (
                "portrait",
                1080,
                2424,
                2.625,
                Insets {
                    left: 0.0,
                    top: 57.5,
                    right: 0.0,
                    bottom: 24.0,
                },
            ),
            (
                "landscape",
                2424,
                1080,
                2.625,
                Insets {
                    left: 57.5,
                    top: 24.0,
                    right: 24.0,
                    bottom: 20.0,
                },
            ),
        ];
        let screens = [
            Screen::Home,
            Screen::Search,
            Screen::Library,
            Screen::NowPlaying,
            Screen::Settings,
            Screen::PlaylistDetail(0),
            Screen::AlbumDetail("alb-1".into()),
            Screen::ArtistDetail("art-1".into()),
            Screen::AddToPlaylist("spotify:track:1".into()),
        ];

        for (label, w, h, dpi, insets) in viewports {
            app.resize(w, h, dpi);
            app.set_insets(insets);
            for screen in &screens {
                app.set_screen(screen.clone());
                let cmds = app.tick_and_build_frame(0.016).0.cmds.clone();
                let header_top = insets.top;
                let header_bottom = insets.top + HEADER_H;
                let title_glyphs: Vec<_> = cmds
                    .iter()
                    .filter(|cmd| {
                        cmd.kind == DrawKind::GlyphRect.as_u32()
                            && (cmd.y + cmd.h) / dpi <= header_bottom + 0.5
                    })
                    .collect();
                assert!(
                    !title_glyphs.is_empty(),
                    "{label} {screen:?}: missing header title glyphs"
                );
                // Every glyph (even tall accented capitals like 'É') clears insets.top.
                let min_glyph_top = title_glyphs
                    .iter()
                    .map(|cmd| cmd.y / dpi)
                    .fold(f32::INFINITY, f32::min);
                assert!(
                    min_glyph_top >= header_top,
                    "{label} {screen:?}: glyph top {min_glyph_top:.2} overlaps insets.top {header_top:.2}"
                );
                // The first capital glyph inside the header matches the snug cap-top.
                let expected_cap_top = header_top + HEADER_TOP_PAD;
                // Measure rendered cap glyph center from the title glyphs' bounding box
                // (use the first glyph when it's an ASCII capital like S/Y/N/A).
                if matches!(
                    screen,
                    Screen::Home
                        | Screen::Search
                        | Screen::Library
                        | Screen::NowPlaying
                        | Screen::Settings
                        | Screen::AlbumDetail(_)
                        | Screen::ArtistDetail(_)
                        | Screen::AddToPlaylist(_)
                ) {
                    let first = title_glyphs
                        .iter()
                        .min_by(|a, b| a.x.total_cmp(&b.x))
                        .unwrap();
                    let first_top_dp = first.y / dpi;
                    let first_bot_dp = (first.y + first.h) / dpi;
                    let gap_dp = first_top_dp - header_top;
                    assert!(
                        (gap_dp - HEADER_TOP_PAD).abs() <= 2.5,
                        "{label} {screen:?}: header title cap-top gap {gap_dp:.2} dp off HEADER_TOP_PAD {HEADER_TOP_PAD} (expected cap-top ~{expected_cap_top:.2})"
                    );
                    let title_center_dp = (first_top_dp + first_bot_dp) * 0.5;
                    // Every back+title header aligns chevron & title center and keeps 8..=12 dp gap.
                    if let Some(back_target) =
                        app.tap_targets.iter().find(|t| t.action == TapAction::Back)
                    {
                        let back_icon = cmds
                            .iter()
                            .find(|cmd| cmd.kind == DrawKind::IconBack.as_u32())
                            .expect("back chevron draw cmd");
                        let chevron_center_dp = (back_icon.y + back_icon.h * 0.5) / dpi;
                        assert!(
                            (chevron_center_dp - title_center_dp).abs() <= 1.0,
                            "{label} {screen:?}: chevron center {chevron_center_dp:.2} vs title center {title_center_dp:.2}"
                        );
                        let tap_to_title = first.x / dpi - back_target.rect.right();
                        assert!(
                            (8.0..=13.0).contains(&tap_to_title),
                            "{label} {screen:?}: chevron tap-target to title gap {tap_to_title:.2} dp"
                        );
                        assert!(
                            back_target.rect.x >= insets.left,
                            "{label} {screen:?}: back target overlaps left inset"
                        );
                    }
                    // Home gear shares the title center.
                    if matches!(screen, Screen::Home) {
                        let gear_icon = cmds
                            .iter()
                            .find(|cmd| cmd.kind == DrawKind::IconSettings.as_u32())
                            .expect("home gear icon");
                        let gear_center_dp = (gear_icon.y + gear_icon.h * 0.5) / dpi;
                        assert!(
                            (gear_center_dp - title_center_dp).abs() <= 1.0,
                            "{label} Home: gear center {gear_center_dp:.2} vs title center {title_center_dp:.2}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn header_title_is_skipped_when_no_width_remains() {
        let (_dir, mut app) = test_app();
        // Insets/controls leave no room for the title at this width.
        app.resize(60, 800, 1.0);
        let cmds = app.tick_and_build_frame(0.016).0.cmds.clone();
        assert!(
            !cmds
                .iter()
                .any(|cmd| cmd.kind == DrawKind::GlyphRect.as_u32() && cmd.y + cmd.h <= HEADER_H),
            "header title glyph drawn without horizontal room"
        );
    }

    #[test]
    fn empty_state_stack_has_breathing_room_and_optical_centering() {
        let (_dir, mut app) = test_app();
        app.resize(1080, 2424, 2.625);
        app.set_insets(Insets {
            left: 0.0,
            top: 57.5,
            right: 0.0,
            bottom: 24.0,
        });
        let dpi = app.dpi;
        let content = app.content_rect();
        app.set_screen(Screen::Home);
        let cmds = app.tick_and_build_frame(0.016).0.cmds.clone();

        let icon = cmds
            .iter()
            .find(|cmd| cmd.kind == DrawKind::IconLibrary.as_u32() && cmd.y / dpi > content.y)
            .expect("empty state icon");
        let btn_target = app
            .tap_targets
            .iter()
            .find(|t| {
                t.action == TapAction::Tab(Screen::Settings)
                    && t.rect.y > content.y
                    && t.rect.bottom() < content.bottom()
            })
            .expect("Open Settings button");

        // Visual icon bottom to button bottom gives the stack span.
        let icon_vis_top = icon.y / dpi + (icon.h / dpi) * LIBRARY_ICON_TOP_NORM;
        let icon_vis_bot = icon.y / dpi + (icon.h / dpi) * LIBRARY_ICON_BOTTOM_NORM;
        let stack_center = (icon_vis_top + btn_target.rect.bottom()) * 0.5;
        let optical_center = content.y + content.h * EMPTY_OPTICAL_CENTER_RATIO;
        assert!(
            (stack_center - optical_center).abs() <= 4.0,
            "empty state center {stack_center:.1} dp far from optical center {optical_center:.1} dp"
        );
        // Elements inside the stack never crowd each other.
        let content_glyphs: Vec<_> = cmds
            .iter()
            .filter(|cmd| {
                cmd.kind == DrawKind::GlyphRect.as_u32()
                    && cmd.y / dpi > content.y
                    && cmd.y / dpi < btn_target.rect.y
            })
            .collect();
        let title_top = content_glyphs
            .iter()
            .map(|c| c.y / dpi)
            .fold(f32::INFINITY, f32::min);
        assert!(
            title_top - icon_vis_bot >= 12.0,
            "icon-to-title gap {:.2} dp too tight",
            title_top - icon_vis_bot
        );
        let max_glyph_bottom = content_glyphs
            .iter()
            .map(|c| (c.y + c.h) / dpi)
            .fold(0.0_f32, f32::max);
        assert!(
            btn_target.rect.y - max_glyph_bottom >= 16.0,
            "subtitle-to-button gap {:.2} dp too tight",
            btn_target.rect.y - max_glyph_bottom
        );
    }

    #[test]
    fn empty_state_cta_never_leaves_a_tap_target_past_content() {
        let dir = TestDir::new("empty-cta-clip");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(1080, 2424, 2.625);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        let cta = |app: &SpotifastApp| {
            app.tap_targets
                .iter()
                .filter(|t| {
                    t.action == TapAction::Tab(Screen::Settings)
                        && (t.rect.h - EMPTY_BTN_H).abs() < 0.5
                })
                .map(|t| t.rect)
                .collect::<Vec<_>>()
        };
        assert_eq!(cta(&app).len(), 1, "tall viewport must expose the CTA");

        // Short viewport plus an open IME leaves no room for the stack.
        app.resize(1080, 1200, 2.625);
        app.set_insets(Insets {
            left: 0.0,
            top: 57.5,
            right: 0.0,
            bottom: 320.0,
        });
        let _ = app.tick_and_build_frame(0.016);
        let content = app.content_rect();
        for rect in cta(&app) {
            assert!(
                rect.y >= content.y && rect.bottom() <= content.bottom(),
                "CTA {rect:?} outside content {content:?}"
            );
        }
    }

    #[test]
    fn clearing_live_data_resets_scroll_offsets() {
        let (_dir, mut app) = seeded_app();
        app.scroll[1].offset = 120.0;
        app.scroll[1].velocity = 400.0;
        app.clear_live_data();
        assert!(app
            .scroll
            .iter()
            .all(|state| state.offset == 0.0 && state.velocity == 0.0));
    }

    #[test]
    fn atlas_upload_tracks_density_bucket_without_per_frame_rebuilds() {
        let (_dir, mut app) = test_app();
        // Before any drain, switching to Pixel-like 2.625x queues only XHigh.
        app.resize(1080, 2424, 2.625);
        let uploads = app.take_pending_texture_uploads();
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].0, font::ATLAS_TEXTURE_ID);
        let xhigh = font::atlas_image_for_dpi(2.625);
        assert_eq!(
            (uploads[0].1.width, uploads[0].1.height),
            (xhigh.width, xhigh.height)
        );
        assert!(uploads[0].1.width > font::atlas_image().width);

        // Same bucket (rotation, repeated frames) does NOT re-upload.
        app.resize(2424, 1080, 2.625);
        let _ = app.tick_and_build_frame(0.016);
        assert!(app.take_pending_texture_uploads().is_empty());

        // Switching to a different density bucket queues that bucket's atlas once.
        app.resize(540, 1200, 1.35);
        let uploads = app.take_pending_texture_uploads();
        assert_eq!(uploads.len(), 1);
        assert_eq!(
            (uploads[0].1.width, uploads[0].1.height),
            (font::atlas_image().width, font::atlas_image().height)
        );
    }

    /// Every tap target stays inside the horizontal system/cutout insets.
    fn assert_targets_within_insets(app: &SpotifastApp, insets: Insets) {
        assert!(!app.tap_targets.is_empty());
        for target in &app.tap_targets {
            assert!(
                target.rect.x >= insets.left - 0.5,
                "{:?} starts at {} under the left inset {}",
                target.action,
                target.rect.x,
                insets.left
            );
            assert!(
                target.rect.right() <= app.vw() - insets.right + 0.5,
                "{:?} ends at {} under the right inset {}",
                target.action,
                target.rect.right(),
                insets.right
            );
        }
    }

    #[test]
    fn content_tap_targets_stay_inside_asymmetric_horizontal_insets() {
        let (_dir, mut app) = seeded_app();
        app.resize(1080, 1920, 1.0);
        app.live_liked_tracks = build_stress_liked_tracks(20);
        // A landscape cutout/nav inset wider than PAD on one side.
        let insets = Insets {
            left: 48.0,
            top: 24.0,
            right: 12.0,
            bottom: 30.0,
        };
        app.set_insets(insets);
        app.set_screen(Screen::Library);
        let _ = app.tick_and_build_frame(0.016);
        assert_targets_within_insets(&app, insets);
    }

    #[test]
    fn now_playing_transport_fits_a_narrow_inset_band() {
        let (_dir, mut app) = seeded_app();
        app.resize(360, 640, 1.0);
        let insets = Insets {
            left: 48.0,
            top: 24.0,
            right: 24.0,
            bottom: 30.0,
        };
        app.set_insets(insets);
        app.set_screen(Screen::NowPlaying);
        let _ = app.tick_and_build_frame(0.016);
        assert_targets_within_insets(&app, insets);
        // The transport group shares the leftover band width instead of
        // overflowing it.
        let shuffle = find_target(&app, &TapAction::ToggleShuffle);
        let repeat = find_target(&app, &TapAction::ToggleRepeat);
        assert!(shuffle.x >= insets.left + PAD - 0.5);
        assert!(repeat.right() <= app.vw() - insets.right - PAD + 0.5);

        // Extreme: the band drops below the 196 dp minimum, so control
        // sizes scale down with the gaps instead of overflowing.
        let extreme = Insets {
            left: 100.0,
            right: 100.0,
            ..insets
        };
        app.set_insets(extreme);
        let _ = app.tick_and_build_frame(0.016);
        let shuffle = find_target(&app, &TapAction::ToggleShuffle);
        let repeat = find_target(&app, &TapAction::ToggleRepeat);
        assert!(shuffle.x >= extreme.left + PAD - 0.5);
        assert!(repeat.right() <= app.vw() - extreme.right - PAD + 0.5);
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
        let (_dir, mut app) = seeded_app();
        app.resize(540, 960, 1.0);
        app.remote.playback = Some(RemotePlaybackState {
            track: Some(Track {
                id: "t1".into(),
                title: "Song".into(),
                ..Track::default()
            }),
            ..RemotePlaybackState::default()
        });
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
    fn ime_inset_shifts_chrome_and_a_hide_request_restores_it() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        let _ = app.tick_and_build_frame(0.016);
        let tab_bottom =
            |app: &SpotifastApp| find_target(app, &TapAction::Tab(Screen::Home)).bottom();
        assert_eq!(tab_bottom(&app), 960.0);

        // The keyboard is transient: it joins the stable bottom inset...
        app.set_insets(Insets {
            bottom: 24.0,
            ..Insets::default()
        });
        app.set_ime_inset(300.0);
        let _ = app.tick_and_build_frame(0.016);
        assert_eq!(tab_bottom(&app), 960.0 - 300.0);

        // ...and hiding it through the UI zeroes only that part, even when
        // the platform's post-hide inset event never arrives.
        app.client_id_focused = true;
        assert_eq!(
            app.handle_input(InputEvent::BackKey),
            vec![PlatformAction::HideSoftKeyboard]
        );
        assert_eq!(app.effective_insets().bottom, 24.0);
        let _ = app.tick_and_build_frame(0.016);
        assert_eq!(tab_bottom(&app), 960.0 - 24.0);

        // Negative and non-finite values never shrink the viewport.
        app.set_ime_inset(-5.0);
        app.set_ime_inset(f32::NAN);
        assert_eq!(app.effective_insets().bottom, 24.0);
    }

    #[test]
    fn pasted_text_is_inserted_atomically_and_filtered_per_field() {
        let dir = TestDir::new("paste");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);

        // Client ID focused: one atomic insert, same ASCII filter as typing.
        app.client_id_focused = true;
        app.handle_input(InputEvent::PasteText(ClipboardText::new("ab-cd 12é\n")));
        assert_eq!(app.spotify.client_id(), "ab-cd12");
        // Unfocused: the field is untouched.
        app.client_id_focused = false;
        app.handle_input(InputEvent::PasteText(ClipboardText::new("zz")));
        assert_eq!(app.spotify.client_id(), "ab-cd12");
        // A bare paste request is resolved by the platform, never by the UI.
        app.handle_input(InputEvent::PasteRequest);
        assert_eq!(app.spotify.client_id(), "ab-cd12");

        // Search inserts only while its field is focused: a paste after
        // Back or Enter must not re-focus it behind the user's back.
        app.set_screen(Screen::Search);
        app.handle_input(InputEvent::PasteText(ClipboardText::new("ignored")));
        assert!(app.search_query.is_empty());
        assert!(!app.search_focused);
        app.search_focused = true;
        app.handle_input(InputEvent::PasteText(ClipboardText::new(
            "hello world\nsecond",
        )));
        assert_eq!(app.search_query, "hello worldsecond");

        // The clipboard may hold a password: Debug never prints it.
        let pasted = InputEvent::PasteText(ClipboardText::new("secret-token"));
        assert!(!format!("{pasted:?}").contains("secret-token"));
    }

    #[test]
    fn long_press_on_a_text_field_requests_the_clipboard_once() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let (x, y) = row.center();

        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        assert!(app.long_press_ready());
        let actions = app.long_press_gesture();
        assert!(actions.contains(&PlatformAction::ReadClipboard));
        assert!(app.client_id_focused);
        // The release is consumed: no second tap action on top of the paste.
        assert!(app
            .handle_input(InputEvent::PointerUp { x, y, time_ms: 600 })
            .is_empty());
        // The resolved clipboard text lands in the focused field atomically.
        app.handle_input(InputEvent::PasteText(ClipboardText::new("pasted-id")));
        assert_eq!(app.spotify.client_id(), "pasted-id");

        // A drag is not a long press and must not paste.
        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        app.handle_input(InputEvent::PointerMove {
            x: x + 40.0,
            y,
            time_ms: 20,
        });
        assert!(!app.long_press_ready());
        assert!(app.long_press_gesture().is_empty());
        app.handle_input(InputEvent::PointerCancel);

        // A still press on a non-text area never asks for the clipboard.
        let tab = find_target(&app, &TapAction::Tab(Screen::Home));
        let (tx, ty) = tab.center();
        app.handle_input(InputEvent::PointerDown {
            x: tx,
            y: ty,
            time_ms: 0,
        });
        assert!(app.long_press_gesture().is_empty());
        app.handle_input(InputEvent::PointerCancel);
    }

    /// Long-presses at a point inside the search field (dpi 1 layouts in
    /// these tests, so physical == logical) and lifts the finger.
    fn long_press_search_at(app: &mut SpotifastApp, char_index: usize) -> Vec<PlatformAction> {
        let field = find_target(app, &TapAction::FocusSearch);
        let x = app.search_text_x
            + font::x_for_char_index(&app.search_query.clone(), char_index, SEARCH_TEXT_SCALE);
        let y = field.center().1;
        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        let actions = app.long_press_gesture();
        app.handle_input(InputEvent::PointerUp { x, y, time_ms: 600 });
        actions
    }

    fn type_search(app: &mut SpotifastApp, text: &str) {
        for ch in text.chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
    }

    #[test]
    fn tap_places_caret_and_typing_inserts_at_it() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "hello world");
        let _ = app.tick_and_build_frame(0.016);
        let field = find_target(&app, &TapAction::FocusSearch);
        let y = field.center().1;
        let tap_at_index = |app: &mut SpotifastApp, index: usize| {
            let x = app.search_text_x
                + font::x_for_char_index(&app.search_query.clone(), index, SEARCH_TEXT_SCALE);
            app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
            app.handle_input(InputEvent::PointerUp { x, y, time_ms: 10 });
        };

        // Mid-text tap: caret at the tapped glyph, typing inserts there.
        tap_at_index(&mut app, 5);
        assert_eq!(app.search_edit.cursor, 5);
        assert_eq!(app.search_edit.selection(), None);
        app.handle_input(InputEvent::TextInput('X'));
        assert_eq!(app.search_query, "helloX world");
        assert_eq!(app.search_edit.cursor, 6);

        // Before the first glyph clamps to 0, past the last to the end.
        tap_at_index(&mut app, 0);
        assert_eq!(app.search_edit.cursor, 0);
        tap_at_index(&mut app, 99);
        assert_eq!(app.search_edit.cursor, app.search_query.chars().count());
    }

    #[test]
    fn long_press_selects_word_then_drag_extends_it() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "hello brave world");
        let _ = app.tick_and_build_frame(0.016);

        // Long-press inside "brave" (chars 6..11): word selected, no paste.
        let actions = long_press_search_at(&mut app, 7);
        assert!(!actions.contains(&PlatformAction::ReadClipboard));
        assert_eq!(app.search_edit.selection(), Some((6, 11)));

        // Dragging while still down extends the active end; release keeps it.
        let drag_x = app.search_text_x
            + font::x_for_char_index(&app.search_query.clone(), 14, SEARCH_TEXT_SCALE);
        let field = find_target(&app, &TapAction::FocusSearch);
        let press_x = app.search_text_x
            + font::x_for_char_index(&app.search_query.clone(), 7, SEARCH_TEXT_SCALE);
        let y = field.center().1;
        app.handle_input(InputEvent::PointerDown {
            x: press_x,
            y,
            time_ms: 0,
        });
        let _ = app.long_press_gesture();
        app.handle_input(InputEvent::PointerMove {
            x: drag_x,
            y,
            time_ms: 100,
        });
        assert_eq!(app.search_edit.selection(), Some((6, 14)));
        app.handle_input(InputEvent::PointerUp {
            x: drag_x,
            y,
            time_ms: 200,
        });
        assert_eq!(app.search_edit.selection(), Some((6, 14)));
        assert!(app.search_focused);

        // The selection renders its action chips for the next frame.
        let _ = app.tick_and_build_frame(0.016);
        assert!(app
            .tap_targets
            .iter()
            .any(|target| target.action == TapAction::CopySelection));
        assert!(app
            .draw_list
            .cmds
            .iter()
            .any(|cmd| cmd.color0 == COLOR_SELECTION));
    }

    #[test]
    fn selection_ops_replace_delete_and_move() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abcd");
        // Left collapses/moves; Shift+Left extends from the caret.
        app.handle_input(InputEvent::CursorLeft {
            extend_selection: false,
        });
        assert_eq!(app.search_edit.cursor, 3);
        app.handle_input(InputEvent::CursorLeft {
            extend_selection: true,
        });
        assert_eq!(app.search_edit.selection(), Some((2, 3)));
        // Plain Left collapses the selection to its start (Android-like).
        app.handle_input(InputEvent::CursorLeft {
            extend_selection: false,
        });
        assert_eq!(app.search_edit.cursor, 2);
        assert_eq!(app.search_edit.selection(), None);
        // Home + forward-delete, End + Shift selection, paste replaces it.
        app.handle_input(InputEvent::CursorHome {
            extend_selection: false,
        });
        app.handle_input(InputEvent::DeleteForward);
        assert_eq!(app.search_query, "bcd");
        assert_eq!(app.search_edit.cursor, 0);
        app.handle_input(InputEvent::CursorEnd {
            extend_selection: true,
        });
        assert_eq!(app.search_edit.selection(), Some((0, 3)));
        app.handle_input(InputEvent::PasteText(ClipboardText::new("Z")));
        assert_eq!(app.search_query, "Z");
        assert_eq!(app.search_edit.cursor, 1);
        // Backspace with a selection deletes the selection, not one char.
        app.handle_input(InputEvent::SelectAllRequest);
        assert_eq!(app.search_edit.selection(), Some((0, 1)));
        app.handle_input(InputEvent::Backspace);
        assert!(app.search_query.is_empty());
        assert_eq!(app.search_edit.selection(), None);
    }

    #[test]
    fn copy_cut_and_paste_chips_drive_the_clipboard_seam() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "hello brave world");
        let _ = long_press_search_at(&mut app, 7);
        assert_eq!(app.search_edit.selection(), Some((6, 11)));
        let _ = app.tick_and_build_frame(0.016);

        // Copy: WriteClipboard carries the word, text intact, caret at end.
        let copy = find_target(&app, &TapAction::CopySelection);
        let actions = tap_rect(&mut app, copy);
        assert_eq!(
            actions,
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("brave"),
                seq: 1,
            }]
        );
        assert_eq!(app.search_query, "hello brave world");
        assert_eq!(app.search_edit.cursor, 11);
        assert_eq!(app.search_edit.selection(), None);
        assert!(app.search_focused, "chip taps keep the field focused");

        // Cut: same write, then the selection is deleted.
        let _ = long_press_search_at(&mut app, 7);
        let _ = app.tick_and_build_frame(0.016);
        let cut = find_target(&app, &TapAction::CutSelection);
        let actions = tap_rect(&mut app, cut);
        assert_eq!(
            actions,
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("brave"),
                seq: 2,
            }]
        );
        assert_eq!(app.search_query, "hello  world");
        assert_eq!(app.search_edit.cursor, 6);

        // Paste chip: asks for the clipboard; the delivered text replaces
        // the selection.
        app.handle_input(InputEvent::SelectAllRequest);
        let _ = app.tick_and_build_frame(0.016);
        let paste = find_target(&app, &TapAction::PasteSelection);
        assert_eq!(
            tap_rect(&mut app, paste),
            vec![PlatformAction::ReadClipboard]
        );
        app.handle_input(InputEvent::PasteText(ClipboardText::new("new query")));
        assert_eq!(app.search_query, "new query");

        // Copy with no selection anywhere is a no-op (no clipboard write).
        app.handle_input(InputEvent::CursorEnd {
            extend_selection: false,
        });
        assert!(app.handle_input(InputEvent::CopyRequest).is_empty());
        assert!(app.handle_input(InputEvent::CutRequest).is_empty());
    }

    #[test]
    fn clipboard_write_failure_restores_copy_selection_and_cut_text() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "hello brave world");
        let _ = long_press_search_at(&mut app, 7);
        assert_eq!(app.search_edit.selection(), Some((6, 11)));

        // Copy optimistically collapses; a write failure restores the
        // selection and reports a fixed message without the copied text.
        assert_eq!(
            app.handle_input(InputEvent::CopyRequest),
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("brave"),
                seq: 1,
            }]
        );
        assert_eq!(app.search_edit.selection(), None);
        app.handle_input(InputEvent::ClipboardWriteFailed(1));
        assert_eq!(app.search_edit.selection(), Some((6, 11)));
        assert_eq!(app.search_query, "hello brave world");
        assert_eq!(
            app.live_status.as_deref(),
            Some("Could not copy to the clipboard")
        );

        // Cut optimistically deletes; a write failure restores text and
        // selection so the cut text is never lost silently.
        assert_eq!(
            app.handle_input(InputEvent::CutRequest),
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("brave"),
                seq: 2,
            }]
        );
        assert_eq!(app.search_query, "hello  world");
        app.handle_input(InputEvent::ClipboardWriteFailed(2));
        assert_eq!(app.search_query, "hello brave world");
        assert_eq!(app.search_edit.selection(), Some((6, 11)));
        assert_eq!(
            app.live_status.as_deref(),
            Some("Could not cut to the clipboard")
        );

        // If the user already edited the field, a late failure never
        // clobbers that edit; only the notice is shown.
        app.handle_input(InputEvent::SelectAllRequest);
        assert_eq!(
            app.handle_input(InputEvent::CopyRequest),
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("hello brave world"),
                seq: 3,
            }]
        );
        app.handle_input(InputEvent::TextInput('!'));
        assert_eq!(app.search_query, "hello brave world!");
        app.handle_input(InputEvent::ClipboardWriteFailed(3));
        assert_eq!(app.search_query, "hello brave world!");
        assert_eq!(app.search_edit.selection(), None);
        assert_eq!(
            app.live_status.as_deref(),
            Some("Could not copy to the clipboard")
        );
        // A failure with no matching pending write (e.g. already restored or
        // superseded) is ignored and never shows a notice.
        app.live_status = None;
        app.handle_input(InputEvent::ClipboardWriteFailed(999));
        assert_eq!(app.live_status, None);
    }

    #[test]
    fn stale_clipboard_failure_after_caret_move_keeps_the_new_caret() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        app.handle_input(InputEvent::SelectAllRequest);
        assert_eq!(
            app.handle_input(InputEvent::CopyRequest),
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("abc"),
                seq: 1,
            }]
        );
        // Copy collapsed the caret to index 3; moving it invalidates the
        // snapshot, so a late failure must not resurrect the old selection.
        app.handle_input(InputEvent::CursorLeft {
            extend_selection: false,
        });
        assert_eq!(app.search_edit.cursor, 2);
        app.handle_input(InputEvent::ClipboardWriteFailed(1));
        assert_eq!(app.search_edit.cursor, 2);
        assert_eq!(app.search_edit.selection(), None);
        assert_eq!(
            app.live_status.as_deref(),
            Some("Could not copy to the clipboard")
        );
    }

    #[test]
    fn noop_caret_keys_after_cut_do_not_invalidate_recovery() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        app.handle_input(InputEvent::SelectAllRequest);
        assert_eq!(
            app.handle_input(InputEvent::CutRequest),
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("abc"),
                seq: 1,
            }]
        );
        assert_eq!(app.search_query, "");
        // Empty field, caret at 0: none of these move the caret or change the
        // edit state, so Cut recovery must still run.
        for event in [
            InputEvent::CursorLeft {
                extend_selection: false,
            },
            InputEvent::CursorRight {
                extend_selection: false,
            },
            InputEvent::CursorHome {
                extend_selection: false,
            },
            InputEvent::CursorEnd {
                extend_selection: false,
            },
        ] {
            app.handle_input(event);
        }
        app.handle_input(InputEvent::ClipboardWriteFailed(1));
        assert_eq!(app.search_query, "abc");
        assert_eq!(app.search_edit.selection(), Some((0, 3)));
    }

    #[test]
    fn successful_dispatch_clears_clipboard_rejection_notices_only() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");

        app.live_status = Some("Clipboard busy, try again".to_string());
        app.handle_input(InputEvent::SelectAllRequest);
        assert!(!app.handle_input(InputEvent::CopyRequest).is_empty());
        assert_eq!(app.live_status, None);

        // Unrelated notices are left alone.
        app.live_status = Some("Playlist created".to_string());
        app.handle_input(InputEvent::SelectAllRequest);
        assert!(!app.handle_input(InputEvent::CopyRequest).is_empty());
        assert_eq!(app.live_status.as_deref(), Some("Playlist created"));

        app.live_status = Some("Selection too long to cut".to_string());
        app.handle_input(InputEvent::SelectAllRequest);
        assert!(!app.handle_input(InputEvent::CutRequest).is_empty());
        assert_eq!(app.live_status, None);
    }

    #[test]
    fn copy_failure_after_refocusing_at_the_same_caret_does_not_restore_old_selection() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        app.handle_input(InputEvent::SelectAllRequest);
        assert_eq!(
            app.handle_input(InputEvent::CopyRequest),
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("abc"),
                seq: 1,
            }]
        );
        // Unfocus resets the caret to the end; refocusing after the last glyph
        // lands on the same text and caret values as post-Copy.
        app.handle_input(InputEvent::BackKey);
        assert!(!app.search_focused);
        let field = find_target(&app, &TapAction::FocusSearch);
        let x = app.search_text_x + font::x_for_char_index("abc", 3, SEARCH_TEXT_SCALE) + 1.0;
        let y = field.center().1;
        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        app.handle_input(InputEvent::PointerUp { x, y, time_ms: 10 });
        assert!(app.search_focused);
        assert_eq!(app.search_edit.cursor, 3);
        app.handle_input(InputEvent::ClipboardWriteFailed(1));
        assert_eq!(app.search_edit.selection(), None);
        assert_eq!(app.search_edit.cursor, 3);
        assert_eq!(
            app.live_status.as_deref(),
            Some("Could not copy to the clipboard")
        );
    }

    #[test]
    fn failed_copy_restores_backward_selection_direction() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        for _ in 0..3 {
            app.handle_input(InputEvent::CursorLeft {
                extend_selection: true,
            });
        }
        assert_eq!(app.search_edit.anchor, Some(3));
        assert_eq!(app.search_edit.cursor, 0);
        assert_eq!(
            app.handle_input(InputEvent::CopyRequest),
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("abc"),
                seq: 1,
            }]
        );
        app.handle_input(InputEvent::ClipboardWriteFailed(1));
        assert_eq!(app.search_edit.anchor, Some(3));
        assert_eq!(app.search_edit.cursor, 0);
        assert_eq!(app.search_edit.selection(), Some((0, 3)));
    }

    #[test]
    fn new_copy_clears_a_stale_clipboard_failure_notice() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        app.handle_input(InputEvent::SelectAllRequest);
        let _ = app.handle_input(InputEvent::CopyRequest);
        app.handle_input(InputEvent::ClipboardWriteFailed(1));
        assert_eq!(
            app.live_status.as_deref(),
            Some("Could not copy to the clipboard")
        );
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CopyRequest);
        assert!(matches!(
            actions.as_slice(),
            [PlatformAction::WriteClipboard { seq: 2, .. }]
        ));
        assert_eq!(app.live_status, None);
    }

    #[test]
    fn long_press_on_right_half_of_glyph_selects_its_word() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "ab cd");
        let _ = app.tick_and_build_frame(0.016);
        // 1px left of the boundary after b: inside the right half of `b`,
        // whose nearest caret boundary is index 2 (the space).
        let field = find_target(&app, &TapAction::FocusSearch);
        let x = app.search_text_x + font::x_for_char_index("ab cd", 2, SEARCH_TEXT_SCALE) - 1.0;
        let y = field.center().1;
        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        let _ = app.long_press_gesture();
        app.handle_input(InputEvent::PointerUp { x, y, time_ms: 600 });
        assert_eq!(app.search_edit.selection(), Some((0, 2)));
    }

    #[test]
    fn cut_failure_after_edit_that_restores_text_does_not_restore_cut() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CutRequest);
        let seq = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("cut emits WriteClipboard");
        assert_eq!(app.search_query, "");
        // Type and delete so the text returns to the post-Cut value, then
        // unfocus: the intervening edit still invalidates Cut recovery.
        app.handle_input(InputEvent::TextInput('x'));
        assert_eq!(app.search_query, "x");
        app.handle_input(InputEvent::Backspace);
        assert_eq!(app.search_query, "");
        app.handle_input(InputEvent::BackKey);
        assert!(!app.search_focused);
        app.handle_input(InputEvent::ClipboardWriteFailed(seq));
        assert_eq!(app.search_query, "");
        assert_eq!(
            app.live_status.as_deref(),
            Some("Could not cut to the clipboard")
        );
    }

    #[test]
    fn clipboard_admission_keeps_pending_cut_undo() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        for seq in 1..=7 {
            app.handle_input(InputEvent::SelectAllRequest);
            let actions = app.handle_input(InputEvent::CopyRequest);
            assert_eq!(
                actions,
                vec![PlatformAction::WriteClipboard {
                    text: ClipboardText::new("abc"),
                    seq,
                }]
            );
        }
        app.handle_input(InputEvent::SelectAllRequest);
        let cut_actions = app.handle_input(InputEvent::CutRequest);
        let cut_seq = cut_actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("cut emits WriteClipboard");
        assert_eq!(cut_seq, 8);
        assert_eq!(app.search_query, "");
        assert_eq!(app.clipboard_undos.len(), MAX_PENDING_CLIPBOARD_UNDOS);

        // A ninth action is rejected before mutating, so the pending cut's
        // undo record is never evicted.
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "zz".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::SelectAllRequest);
        assert!(app.handle_input(InputEvent::CopyRequest).is_empty());
        assert_eq!(app.spotify.client_id(), "zz");
        assert_eq!(app.client_edit.selection(), Some((0, 2)));
        assert_eq!(
            app.live_status.as_deref(),
            Some("Clipboard busy, try again")
        );

        // A success acknowledgement frees one slot for a new write.
        app.handle_input(InputEvent::ClipboardWriteSucceeded(1));
        assert_eq!(app.clipboard_undos.len(), 7);
        let actions = app.handle_input(InputEvent::CopyRequest);
        assert!(matches!(
            actions.as_slice(),
            [PlatformAction::WriteClipboard { seq: 9, .. }]
        ));
        assert_eq!(app.clipboard_undos.len(), 8);

        // The retained cut undo still recovers the removed Search text even
        // though the field is unfocused and another field is active.
        app.handle_input(InputEvent::ClipboardWriteFailed(cut_seq));
        assert_eq!(app.search_query, "abc");
        assert_eq!(app.clipboard_undos.len(), 7);
    }

    #[test]
    fn client_id_cut_failure_after_unfocus_persists_restored_value() {
        let dir = TestDir::new("cut-persist");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc-123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        // Persist the typed ID first so the on-disk value is the pre-Cut one.
        app.handle_input(InputEvent::BackKey);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CutRequest);
        let seq = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("cut emits WriteClipboard");
        assert_eq!(app.spotify.client_id(), "");
        app.handle_input(InputEvent::BackKey);
        assert!(!app.client_id_focused);
        // The unfocus save is deferred while the Cut write is in flight: the
        // on-disk value is still the pre-Cut ID.
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");
        // The delayed write failure restores the text and persists it, so a
        // restart keeps the recovered Client ID.
        app.handle_input(InputEvent::ClipboardWriteFailed(seq));
        assert_eq!(app.spotify.client_id(), "abc-123");
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");
    }

    #[test]
    fn client_id_cut_success_after_unfocus_persists_shortened_value() {
        let dir = TestDir::new("cut-success-persist");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc-123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::BackKey);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CutRequest);
        let seq = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("cut emits WriteClipboard");
        app.handle_input(InputEvent::BackKey);
        assert!(!app.client_id_focused);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");
        // The success acknowledgement completes the deferred save.
        app.handle_input(InputEvent::ClipboardWriteSucceeded(seq));
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "");
    }

    #[test]
    fn pending_cut_save_substitutes_pre_cut_value_and_reports_deferred() {
        let dir = TestDir::new("cut-deferred-save");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc-123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::BackKey);
        assert_eq!(app.persist_settings(), SettingsSave::Saved);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CutRequest);
        let seq = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("cut emits WriteClipboard");
        // Save reports the deferral and disk keeps the pre-Cut value, while
        // the in-memory field stays post-Cut.
        assert_eq!(app.persist_settings(), SettingsSave::DeferredCut);
        assert_eq!(app.spotify.client_id(), "");
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");

        // A second Cut before the first settles: the disk baseline stays the
        // value before the earliest pending Cut.
        for ch in "xy".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CutRequest);
        let seq2 = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("second cut emits WriteClipboard");
        assert_eq!(app.persist_settings(), SettingsSave::DeferredCut);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");

        // The first acknowledgement completes only its own deferral: disk
        // advances to the second Cut's pre-Cut value.
        app.handle_input(InputEvent::ClipboardWriteSucceeded(seq));
        assert_eq!(app.persist_settings(), SettingsSave::DeferredCut);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "xy");

        app.handle_input(InputEvent::ClipboardWriteSucceeded(seq2));
        assert_eq!(app.persist_settings(), SettingsSave::Saved);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "");
    }

    #[test]
    fn failed_cut_after_edit_and_unfocus_persists_current_value() {
        let dir = TestDir::new("cut-failure-edit-persist");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc-123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::BackKey);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CutRequest);
        let seq = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { seq, .. } => Some(*seq),
                _ => None,
            })
            .expect("cut emits WriteClipboard");
        // Edit after the Cut, then unfocus: disk still holds the pre-Cut value.
        app.handle_input(InputEvent::TextInput('x'));
        app.handle_input(InputEvent::BackKey);
        assert!(!app.client_id_focused);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc-123");
        // The failure must not restore the cut text over the edit, and must
        // persist the current edited value so a restart keeps it.
        app.handle_input(InputEvent::ClipboardWriteFailed(seq));
        assert_eq!(app.spotify.client_id(), "x");
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "x");
    }

    #[test]
    fn client_id_change_invalidates_pending_login_attempt() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.pending_login_state = Some("state-1".to_string());
        app.pending_authorize_url = Some(AuthorizeUrl::new(
            "https://accounts.spotify.com/authorize?state=1",
        ));
        // Editing the Client ID after launch invalidates the attempt so a
        // callback Activity cannot redeem the code under a different ID.
        app.handle_input(InputEvent::TextInput('d'));
        assert_eq!(app.spotify.client_id(), "abcd");
        assert_eq!(app.pending_login_state, None);
        assert_eq!(app.pending_authorize_url, None);
    }

    #[test]
    fn copy_text_is_capped_at_the_clipboard_byte_limit() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        app.search_focused = true;
        let long = "a".repeat(MAX_CLIPBOARD_BYTES + 100);
        app.handle_input(InputEvent::PasteText(ClipboardText::new(&long)));
        assert_eq!(app.search_query.len(), MAX_CLIPBOARD_BYTES + 100);
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CopyRequest);
        let copied = actions
            .iter()
            .find_map(|action| match action {
                PlatformAction::WriteClipboard { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .expect("copy emits WriteClipboard");
        assert_eq!(copied.len(), MAX_CLIPBOARD_BYTES);
        assert_eq!(app.search_query.len(), MAX_CLIPBOARD_BYTES + 100);

        // Cutting more than the clipboard can hold is rejected untouched:
        // never delete text the clipboard did not receive.
        app.handle_input(InputEvent::SelectAllRequest);
        assert!(app.handle_input(InputEvent::CutRequest).is_empty());
        assert_eq!(app.search_query.len(), MAX_CLIPBOARD_BYTES + 100);
        assert!(app.edit_state(TextField::Search).selection().is_some());
        assert_eq!(
            app.live_status.as_deref(),
            Some("Selection too long to cut")
        );
    }

    #[test]
    fn filtered_empty_paste_still_replaces_the_selection() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "hello");
        app.handle_input(InputEvent::SelectAllRequest);
        assert_eq!(app.search_edit.selection(), Some((0, 5)));
        // Control-only clipboard text filters to empty, yet replacing the
        // selection with the filtered result deletes it (like Android).
        app.handle_input(InputEvent::PasteText(ClipboardText::new("\n\t")));
        assert!(app.search_query.is_empty());
        assert_eq!(app.search_edit.selection(), None);
        assert_eq!(app.search_edit.cursor, 0);

        // Same in the Client ID field: spaces/newlines are filtered out.
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc-123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::SelectAllRequest);
        app.handle_input(InputEvent::PasteText(ClipboardText::new(" \n")));
        assert_eq!(app.spotify.client_id(), "");
        assert_eq!(app.client_edit.selection(), None);
    }

    #[test]
    fn delete_ops_clamp_stale_indices_before_touching_text() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        app.search_focused = true;
        // Stale selection far past the text: Backspace clamps to the real
        // text, deletes the last char, and never leaves a stale cursor.
        app.search_edit = TextEditState {
            cursor: 99,
            anchor: Some(98),
        };
        app.handle_input(InputEvent::Backspace);
        assert_eq!(app.search_query, "ab");
        assert_eq!(app.search_edit.cursor, 2);
        assert_eq!(app.search_edit.selection(), None);
        // Stale cursor past the text: forward delete is a clean no-op.
        app.search_edit = TextEditState {
            cursor: 99,
            anchor: None,
        };
        app.handle_input(InputEvent::DeleteForward);
        assert_eq!(app.search_query, "ab");
        assert_eq!(app.search_edit.cursor, 2);
        // A stale selection spanning the text clamps and deletes exactly it.
        app.search_edit = TextEditState {
            cursor: 99,
            anchor: Some(0),
        };
        app.handle_input(InputEvent::Backspace);
        assert!(app.search_query.is_empty());
        assert_eq!(app.search_edit.cursor, 0);
    }

    #[test]
    fn overlong_field_text_clamps_caret_selection_and_hit_testing() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        let long = "W".repeat(80);
        type_search(&mut app, &long);
        let _ = app.tick_and_build_frame(0.016);
        let visible = app.visible_chars_in_field(TextField::Search);
        assert!(visible > 0 && visible < long.chars().count());
        let text_end = app.search_text_x
            + font::x_for_char_index(&app.search_query, visible, SEARCH_TEXT_SCALE);
        assert!(text_end <= app.search_text_x + app.search_text_max_w + 0.01);
        // Tap at the right edge of the field never places the caret past the
        // drawn prefix.
        let field = find_target(&app, &TapAction::FocusSearch);
        let index = app.char_index_in_field(TextField::Search, field.right() - 4.0);
        assert!(index <= visible);
        // Selection wash stops at the drawn limit (Select All covers the
        // invisible tail, but the wash never paints past the field).
        app.handle_input(InputEvent::SelectAllRequest);
        let _ = app.tick_and_build_frame(0.016);
        let washes: Vec<_> = app
            .draw_list
            .cmds
            .iter()
            .filter(|cmd| cmd.color0 == COLOR_SELECTION)
            .collect();
        assert_eq!(washes.len(), 1);
        let wash = washes[0];
        assert!(wash.x + wash.w <= app.search_text_x + app.search_text_max_w + 0.01);
        // Long-press past the drawn end of an overlong Client ID field pastes
        // instead of selecting invisible text.
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in long.chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let visible = app.visible_chars_in_field(TextField::ClientId);
        assert!(visible > 0 && visible < long.chars().count());
        let press_x = row.right() - 2.0;
        assert!(app.char_index_in_field(TextField::ClientId, press_x) <= visible);
        app.handle_input(InputEvent::PointerDown {
            x: press_x,
            y: row.center().1,
            time_ms: 0,
        });
        let actions = app.long_press_gesture();
        assert!(actions.contains(&PlatformAction::ReadClipboard));
        app.handle_input(InputEvent::PointerUp {
            x: press_x,
            y: row.center().1,
            time_ms: 600,
        });
        assert_eq!(app.client_edit.selection(), None);
    }

    #[test]
    fn account_transition_resets_fields_and_hides_keyboard() {
        let dir = TestDir::new("account-reset");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc-123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert!(app.client_id_focused);
        // A session adopted on resume resets the field state and asks the
        // platform to hide the keyboard that belonged to it.
        let tokens = spotifast_spotify::auth::AuthTokens {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        spotifast_spotify::auth::save_tokens(&dir.path(), &tokens).unwrap();
        app.on_resume();
        assert!(!app.client_id_focused);
        assert_eq!(app.client_edit.selection(), None);
        assert_eq!(app.client_edit.cursor, 7);
        assert_eq!(
            app.take_platform_actions(),
            vec![PlatformAction::HideSoftKeyboard]
        );
        // Login completing with a profile warning (Err while logged in) takes
        // the same reset and HideSoftKeyboard path.
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "xyz".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert!(app.client_id_focused);
        app.apply_login_result(Err(WorkError {
            message: "Profile unavailable".to_string(),
            session_expired: false,
            kind: WorkErrorKind::Other,
            retry_after_secs: None,
        }));
        assert!(app.profile_warning);
        assert!(!app.client_id_focused);
        assert_eq!(app.client_edit.selection(), None);
        assert_eq!(
            app.take_platform_actions(),
            vec![PlatformAction::HideSoftKeyboard]
        );
        assert!(app.take_platform_actions().is_empty());
    }

    #[test]
    fn long_press_at_end_of_text_still_pastes() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "ab");
        let _ = app.tick_and_build_frame(0.016);
        // Past the last glyph (index 2 == len): paste, like the empty field.
        let actions = long_press_search_at(&mut app, 2);
        assert!(actions.contains(&PlatformAction::ReadClipboard));
        assert_eq!(app.search_edit.selection(), None);
    }

    #[test]
    fn edit_state_resets_on_unfocus_clear_and_screen_change() {
        let dir = TestDir::new("edit-reset");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        let _ = long_press_search_at(&mut app, 1);
        assert_eq!(app.search_edit.selection(), Some((0, 3)));

        // Tap away: unfocused, selection gone, caret reset to the end.
        app.handle_input(InputEvent::PointerDown {
            x: 55.0,
            y: 605.0,
            time_ms: 0,
        });
        app.handle_input(InputEvent::PointerUp {
            x: 55.0,
            y: 605.0,
            time_ms: 10,
        });
        assert!(!app.search_focused);
        assert_eq!(app.search_edit.selection(), None);
        assert_eq!(app.search_edit.cursor, 3);

        // Clear (x): query and edit state reset, focus kept.
        let field = find_target(&app, &TapAction::FocusSearch);
        let _ = tap_rect(&mut app, field);
        let _ = app.tick_and_build_frame(0.016);
        let clear = find_target(&app, &TapAction::ClearSearch);
        let _ = tap_rect(&mut app, clear);
        assert!(app.search_query.is_empty());
        assert_eq!(app.search_edit.cursor, 0);
        assert_eq!(app.search_edit.selection(), None);
        assert!(app.search_focused);

        // Client ID shares the same state machine: typing replaces a
        // selection, Back unfocuses and resets (and persists).
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(&mut app, row);
        for ch in "abc-123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::SelectAllRequest);
        assert_eq!(app.client_edit.selection(), Some((0, 7)));
        app.handle_input(InputEvent::TextInput('x'));
        assert_eq!(app.spotify.client_id(), "x");
        app.handle_input(InputEvent::SelectAllRequest);
        app.handle_input(InputEvent::BackKey);
        assert!(!app.client_id_focused);
        assert_eq!(app.client_edit.selection(), None);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "x");
    }

    #[test]
    fn search_clear_glyph_is_centred_on_its_button() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "ab");
        let _ = app.tick_and_build_frame(0.016);
        let clear = find_target(&app, &TapAction::ClearSearch);
        let (cx, cy) = clear.center();
        // The `x` glyph quad is the only glyph ink inside the button; its
        // centre must sit on the button centre (field optical centre).
        let ink = app
            .draw_list
            .cmds
            .iter()
            .filter(|cmd| cmd.kind == DrawKind::GlyphRect.as_u32())
            .map(|cmd| (cmd.x + cmd.w * 0.5, cmd.y + cmd.h * 0.5))
            .filter(|(gx, gy)| clear.contains(*gx, *gy))
            .collect::<Vec<_>>();
        assert_eq!(ink.len(), 1, "expected the single x glyph, got {ink:?}");
        assert!(
            (ink[0].0 - cx).abs() < 1.6 && (ink[0].1 - cy).abs() < 1.6,
            "x centre {:?} vs button centre ({cx}, {cy})",
            ink[0]
        );
    }

    #[test]
    fn long_press_on_right_half_of_last_glyph_selects_it() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "ab");
        let _ = app.tick_and_build_frame(0.016);
        // 1dp left of the text end: inside the last glyph, past its caret
        // midpoint — a glyph press, so it selects instead of pasting.
        let field = find_target(&app, &TapAction::FocusSearch);
        let x = app.search_text_x
            + font::x_for_char_index(&app.search_query.clone(), 2, SEARCH_TEXT_SCALE)
            - 1.0;
        let y = field.center().1;
        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        let actions = app.long_press_gesture();
        app.handle_input(InputEvent::PointerUp { x, y, time_ms: 600 });
        assert!(!actions.contains(&PlatformAction::ReadClipboard));
        assert_eq!(app.search_edit.selection(), Some((0, 2)));
    }

    #[test]
    fn screen_change_away_from_search_resets_its_edit_state() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "abc");
        let _ = long_press_search_at(&mut app, 1);
        assert_eq!(app.search_edit.selection(), Some((0, 3)));
        // A detail screen is not a tab: the reset must still fire.
        app.set_screen(Screen::NowPlaying);
        assert!(!app.search_focused);
        assert_eq!(app.search_edit.selection(), None);
        // Returning does not resurrect the dormant selection.
        app.set_screen(Screen::Search);
        assert_eq!(app.search_edit.selection(), None);
    }

    #[test]
    fn multibyte_text_selects_and_copies_by_char_index() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        type_search(&mut app, "éclair \u{1F600}");
        let _ = app.tick_and_build_frame(0.016);
        // Word select spans the multibyte first char by char index.
        let _ = long_press_search_at(&mut app, 0);
        assert_eq!(app.search_edit.selection(), Some((0, 6)));
        // Select-all copy carries the raw string, emoji included.
        app.handle_input(InputEvent::SelectAllRequest);
        let actions = app.handle_input(InputEvent::CopyRequest);
        assert_eq!(
            actions,
            vec![PlatformAction::WriteClipboard {
                text: ClipboardText::new("éclair \u{1F600}"),
                seq: 1,
            }]
        );
        // Typing over a fresh selection keeps byte boundaries intact.
        app.handle_input(InputEvent::SelectAllRequest);
        app.handle_input(InputEvent::TextInput('ü'));
        assert_eq!(app.search_query, "ü");
    }

    #[test]
    fn rejected_callback_reports_a_visible_error_only_without_a_session() {
        let (_dir, mut app) = test_app();
        app.handle_input(InputEvent::LoginCallbackRejected);
        assert_eq!(
            app.notice(),
            Some(Notice {
                tap_settings: true,
                ..Notice::new(
                    "Redirect URI mismatch. Use spotifast://callback.".to_string(),
                    COLOR_ERROR
                )
            })
        );
        // A resume does not silently clear the retryable error.
        app.on_resume();
        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));

        // With a live grant a malformed callback intent is irrelevant.
        grant_playback(&app);
        app.account_status = AccountStatus::LoggedIn(Default::default());
        app.handle_input(InputEvent::LoginCallbackRejected);
        assert!(matches!(app.account_status, AccountStatus::LoggedIn(_)));
    }

    #[test]
    fn login_error_is_drawn_on_every_screen_and_leads_to_settings() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.account_status = AccountStatus::AuthError("Login failed. Try again.".to_string());
        for screen in [Screen::Home, Screen::Search, Screen::Library] {
            app.set_screen(screen.clone());
            let _ = app.tick_and_build_frame(0.016);
            // The account error is drawn when nothing newer exists...
            assert_eq!(
                app.notice(),
                Some(Notice {
                    tap_settings: true,
                    ..Notice::new("Login failed. Try again.".to_string(), COLOR_ERROR)
                })
            );
            let notice = app
                .draw_list
                .cmds
                .iter()
                .find(|cmd| cmd.color0 == 0xE624_2424)
                .expect("login notice background");
            let rect = Rect::new(notice.x, notice.y, notice.w, notice.h);
            tap_rect(&mut app, rect);
            assert_eq!(
                app.screen(),
                Screen::Settings,
                "notice tap retries in Settings"
            );
            // ...and newer live feedback shares the strip instead of being
            // hidden (R-UI-7): the account notice stays first and tappable.
            app.set_screen(screen);
            let _ = app.tick_and_build_frame(0.016);
            app.live_status = Some("Playlist created".to_string());
            assert_eq!(
                app.notice(),
                Some(Notice {
                    detail: Some("Playlist created".to_string()),
                    tap_settings: true,
                    ..Notice::new("Login failed. Try again.".to_string(), COLOR_ERROR)
                })
            );
            app.live_status = None;
            let _ = app.tick_and_build_frame(0.016);
        }
        // The in-flight state is equally visible elsewhere, and settles back
        // to the transient notice once the account is resolved. Settings
        // suppresses the strip because its feedback row carries the text.
        app.set_screen(Screen::Home);
        app.account_status = AccountStatus::AuthInProgress;
        assert_eq!(
            app.notice(),
            Some(Notice {
                tap_settings: true,
                ..Notice::new(
                    "Waiting for browser callback...".to_string(),
                    COLOR_TEXT_DIM
                )
            })
        );
        app.set_screen(Screen::Settings);
        assert_eq!(app.notice(), None);
        app.set_screen(Screen::Home);
        app.account_status = AccountStatus::LoggedOut;
        app.live_status = Some("Playlist created".to_string());
        assert_eq!(
            app.notice(),
            Some(Notice::new("Playlist created".to_string(), COLOR_TEXT_DIM))
        );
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
    fn text_fields_unfocus_persist_and_hide_keyboard_on_enter_and_tap_away() {
        let dir = TestDir::new("text-input-dismiss");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(1080, 2424, 2.625);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);

        // Focus Client ID -> ShowSoftKeyboard (input events carry physical px).
        let dpi = app.dpi;
        let phys = |r: Rect| Rect::new(r.x * dpi, r.y * dpi, r.w * dpi, r.h * dpi);
        let row = phys(find_target(&app, &TapAction::FocusClientId));
        assert_eq!(
            tap_rect(&mut app, row),
            vec![PlatformAction::ShowSoftKeyboard]
        );
        assert!(app.client_id_focused);
        // IME bottom inset leaves the Client ID row completely visible above the keyboard.
        app.set_insets(Insets {
            left: 0.0,
            top: 57.5,
            right: 0.0,
            bottom: 320.0,
        });
        let _ = app.tick_and_build_frame(0.016);
        let row_with_ime = find_target(&app, &TapAction::FocusClientId);
        assert!(
            row_with_ime.bottom() <= app.content_rect().bottom(),
            "Client ID row bottom {} obscured by IME content bottom {}",
            row_with_ime.bottom(),
            app.content_rect().bottom()
        );

        // Typing + Enter persists and dismisses keyboard.
        for ch in "abc123".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert_eq!(
            app.handle_input(InputEvent::TextInput('\n')),
            vec![PlatformAction::HideSoftKeyboard]
        );
        assert!(!app.client_id_focused);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc123");

        // Re-focus Client ID then tap empty space below rows -> unfocus + hide.
        app.set_insets(Insets::default());
        let _ = app.tick_and_build_frame(0.016);
        let row = phys(find_target(&app, &TapAction::FocusClientId));
        assert_eq!(
            tap_rect(&mut app, row),
            vec![PlatformAction::ShowSoftKeyboard]
        );
        assert!(app.client_id_focused);
        app.handle_input(InputEvent::TextInput('z'));
        let away = phys(Rect::new(50.0, 600.0, 10.0, 10.0));
        assert_eq!(
            tap_rect(&mut app, away),
            vec![PlatformAction::HideSoftKeyboard]
        );
        assert!(!app.client_id_focused);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "abc123z");

        // Search field shares focus/unfocus + Enter dismiss behavior.
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        let search = phys(find_target(&app, &TapAction::FocusSearch));
        assert_eq!(
            tap_rect(&mut app, search),
            vec![PlatformAction::ShowSoftKeyboard]
        );
        assert!(app.search_focused);
        app.handle_input(InputEvent::TextInput('a'));
        assert_eq!(app.search_query, "a");
        assert_eq!(
            app.handle_input(InputEvent::TextInput('\n')),
            vec![PlatformAction::HideSoftKeyboard]
        );
        assert!(!app.search_focused);
    }

    #[test]
    fn backspacing_search_to_empty_resets_scroll() {
        let dir = TestDir::new("search-backspace-scroll");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(1080, 2424, 2.625);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);
        app.handle_input(InputEvent::TextInput('a'));
        assert_eq!(app.search_query, "a");
        app.scroll[1].offset = 30.0;
        app.handle_input(InputEvent::Backspace);
        assert!(app.search_query.is_empty());
        assert_eq!(app.scroll[1].offset, 0.0);
    }

    #[test]
    fn cancelled_gesture_does_not_commit_focused_client_id() {
        let dir = TestDir::new("pointer-cancel");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(1080, 2424, 2.625);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let dpi = app.dpi;
        let row = find_target(&app, &TapAction::FocusClientId);
        let _ = tap_rect(
            &mut app,
            Rect::new(row.x * dpi, row.y * dpi, row.w * dpi, row.h * dpi),
        );
        assert!(app.client_id_focused);
        app.handle_input(InputEvent::TextInput('q'));

        // An interrupted gesture over blank space is not a tap: no commit,
        // no unfocus, and nothing reaches the settings file.
        let (x, y) = (50.0 * dpi, 600.0 * dpi);
        app.handle_input(InputEvent::PointerDown { x, y, time_ms: 0 });
        let _ = app.handle_input(InputEvent::PointerCancel);
        assert!(app.client_id_focused);
        assert_eq!(SpotifastApp::new(dir.path()).spotify.client_id(), "");
    }

    #[test]
    fn search_clear_button_clears_query_and_keeps_focus() {
        let dir = TestDir::new("search-clear");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(1080, 2424, 2.625);
        app.set_screen(Screen::Search);
        let _ = app.tick_and_build_frame(0.016);

        // Focus the field and type, so the clear button is laid out.
        let dpi = app.dpi;
        let field = find_target(&app, &TapAction::FocusSearch);
        let _ = tap_rect(
            &mut app,
            Rect::new(field.x * dpi, field.y * dpi, field.w * dpi, field.h * dpi),
        );
        app.handle_input(InputEvent::TextInput('a'));
        app.handle_input(InputEvent::TextInput('b'));
        assert_eq!(app.search_query, "ab");
        let _ = app.tick_and_build_frame(0.016);

        // The clear button sits inside the field and must win the hit test.
        let clear = find_target(&app, &TapAction::ClearSearch);
        assert!(field.contains(clear.x + 1.0, clear.y + 1.0));

        // A scrolled field must not leave hidden tap targets: with a large
        // offset the clear button sits entirely under the header and is inert.
        app.scroll[1].offset = 100.0;
        let _ = app.tick_and_build_frame(0.016);
        assert!(
            !app.tap_targets
                .iter()
                .any(|t| t.action == TapAction::ClearSearch),
            "clipped clear button must not stay tappable"
        );

        // Clearing results also resets the retained scroll offset.
        app.scroll[1].offset = 20.0;
        let _ = app.tick_and_build_frame(0.016);
        let clear = find_target(&app, &TapAction::ClearSearch);
        let actions = tap_rect(
            &mut app,
            Rect::new(clear.x * dpi, clear.y * dpi, clear.w * dpi, clear.h * dpi),
        );
        assert!(actions.is_empty());
        assert!(app.search_query.is_empty());
        assert!(app.search_focused, "clearing keeps the field focused");
        assert_eq!(app.scroll[1].offset, 0.0);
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

        // A session adopted on resume makes an outstanding browser attempt
        // moot: a late launch failure must not overwrite the valid account.
        let url = AuthorizeUrl::new("https://accounts.spotify.com/authorize?state=old");
        app.pending_authorize_url = Some(url.clone());
        app.pending_login_state = Some("old".to_string());
        app.handle_input(InputEvent::BrowserOpenFailed(url.clone()));
        assert!(matches!(app.account_status, AccountStatus::LoggedIn(_)));
        app.pending_authorize_url = Some(url);
        app.on_resume();
        assert!(app.pending_authorize_url.is_none());

        // A resume with no persisted session changes nothing.
        let empty = TestDir::new("resume-empty");
        let mut app = SpotifastApp::new(empty.path());
        app.on_resume();
        assert!(!app.spotify.is_logged_in());
        assert!(matches!(app.account_status, AccountStatus::LoggedOut));

        // A browser round-trip that produced no session must not leave the
        // UI waiting, but the attempt stays alive: its consent page may
        // still be open in the browser.
        app.spotify
            .update_settings(|settings| settings.client_id = "client-abc".into());
        let url = AuthorizeUrl::new(app.spotify.try_begin_oauth_url().expect("configured"));
        app.pending_login_state = app.spotify.pending_pkce().map(|pending| pending.state);
        app.pending_authorize_url = Some(url.clone());
        app.account_status = AccountStatus::AuthInProgress;
        app.on_resume();
        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
        assert!(app.spotify.pending_pkce().is_some());
        assert!(app.pending_authorize_url.is_some());

        // A real launch failure arrives later with its identity: it retires
        // the attempt and replaces the generic resume error.
        app.handle_input(InputEvent::BrowserOpenFailed(url));
        assert!(app.spotify.pending_pkce().is_none());
        assert!(app.pending_authorize_url.is_none());
        assert_eq!(
            app.settings_feedback(),
            Some((
                "Could not open the browser. Check that one is installed.".to_string(),
                COLOR_ERROR
            ))
        );

        // A failed disk check does not retire the attempt either.
        let url = AuthorizeUrl::new(app.spotify.try_begin_oauth_url().expect("configured"));
        app.pending_login_state = app.spotify.pending_pkce().map(|pending| pending.state);
        app.pending_authorize_url = Some(url);
        app.account_status = AccountStatus::AuthInProgress;
        std::fs::write(empty.path().join("tokens.bin"), b"corrupt").unwrap();
        app.on_resume();
        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
        assert!(app.spotify.pending_pkce().is_some());
    }

    #[test]
    fn browser_open_failure_resolves_a_pending_login() {
        let (_dir, mut app) = test_app();
        app.spotify
            .update_settings(|settings| settings.client_id = "client-abc".into());
        let url = AuthorizeUrl::new(app.spotify.try_begin_oauth_url().expect("configured"));
        app.pending_login_state = app.spotify.pending_pkce().map(|pending| pending.state);
        app.pending_authorize_url = Some(url.clone());
        app.account_status = AccountStatus::AuthInProgress;

        app.handle_input(InputEvent::BrowserOpenFailed(url.clone()));

        assert!(matches!(app.account_status, AccountStatus::AuthError(_)));
        // The error renders visibly in Settings feedback (not only a transient notice).
        assert_eq!(
            app.settings_feedback(),
            Some((
                "Could not open the browser. Check that one is installed.".to_string(),
                COLOR_ERROR
            ))
        );
        // The dead attempt is not left on disk for a later callback.
        assert!(app.spotify.pending_pkce().is_none());

        // Retry works cleanly after failure.
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let account = find_target(&app, &TapAction::AccountAction);
        let actions = tap_rect(&mut app, account);
        assert!(actions
            .iter()
            .any(|action| matches!(action, PlatformAction::OpenBrowser(_))));
        assert!(matches!(app.account_status, AccountStatus::AuthInProgress));

        // A late failure of the earlier attempt must not cancel the retry,
        // even though its exchange is not in flight yet.
        app.handle_input(InputEvent::BrowserOpenFailed(url));
        assert!(matches!(app.account_status, AccountStatus::AuthInProgress));

        // A failure of the current attempt while its exchange runs is also
        // ignored: the exchange owns the outcome.
        app.login_in_flight = true;
        let current = app.pending_authorize_url.clone().expect("retry pending");
        app.handle_input(InputEvent::BrowserOpenFailed(current));
        assert!(matches!(app.account_status, AccountStatus::AuthInProgress));
    }

    #[test]
    fn sign_in_while_auth_in_progress_does_not_start_a_second_attempt() {
        let (_dir, mut app) = test_app();
        app.spotify
            .update_settings(|settings| settings.client_id = "client-abc".into());
        let _ = app.spotify.try_begin_oauth_url().expect("configured");
        let state = app.spotify.pending_pkce().map(|pending| pending.state);
        app.pending_login_state = state.clone();
        app.account_status = AccountStatus::AuthInProgress;

        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        let account = find_target(&app, &TapAction::AccountAction);
        let actions = tap_rect(&mut app, account);

        // No second browser launch and no replacement PKCE: one outstanding
        // attempt keeps its failures unambiguous.
        assert!(!actions
            .iter()
            .any(|action| matches!(action, PlatformAction::OpenBrowser(_))));
        assert_eq!(
            app.spotify.pending_pkce().map(|pending| pending.state),
            state
        );
        assert_eq!(app.pending_login_state, state);
        assert!(matches!(app.account_status, AccountStatus::AuthInProgress));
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
    fn state_mismatch_callback_shows_a_global_error_and_keeps_the_attempt() {
        let dir = TestDir::new("oauth-state-mismatch");
        let mut app = SpotifastApp::new(dir.path());
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);
        app.spotify
            .update_settings(|settings| settings.client_id = "client-abc".into());
        let url = app.spotify.try_begin_oauth_url().expect("configured");
        app.pending_login_state = app.spotify.pending_pkce().map(|pending| pending.state);
        app.pending_authorize_url = Some(AuthorizeUrl::new(url));
        app.account_status = AccountStatus::AuthInProgress;

        // A forged state is rejected by the persisted newest attempt...
        app.handle_input(InputEvent::DeepLink(
            "spotifast://callback?code=c&state=forged".to_string(),
        ));
        pump_until(&mut app, "state mismatch", |app| {
            matches!(app.account_status, AccountStatus::AuthError(_))
        });
        // ...and the spoofed callback did not burn the real pending login
        // (R-AUTH-2): the genuine redirect can still complete it.
        assert!(app.spotify.pending_pkce().is_some());
        // The failure is reported with a fixed message: in Settings via the
        // feedback row, and as the global notice on every other screen.
        assert_eq!(
            app.settings_feedback(),
            Some((
                "Login state mismatch. Tap Log in again.".to_string(),
                COLOR_ERROR
            ))
        );
        app.set_screen(Screen::Home);
        assert_eq!(
            app.notice(),
            Some(Notice {
                tap_settings: true,
                ..Notice::new(
                    "Login state mismatch. Tap Log in again.".to_string(),
                    COLOR_ERROR
                )
            })
        );
    }

    #[test]
    fn login_tap_requires_client_id_and_never_fakes_login() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);
        app.set_screen(Screen::Settings);
        let _ = app.tick_and_build_frame(0.016);

        // Empty client id: stays on Settings, focuses the field, and shows a
        // visible instruction instead of opening a broken browser URL.
        let account = find_target(&app, &TapAction::AccountAction);
        let actions = tap_rect(&mut app, account);
        assert_eq!(app.screen(), Screen::Settings);
        assert!(app.client_id_focused);
        assert_eq!(
            app.settings_feedback(),
            Some((
                "Enter your Client ID above, then Sign in".to_string(),
                COLOR_TEXT_DIM
            ))
        );
        assert_eq!(actions, vec![PlatformAction::ShowSoftKeyboard]);
        assert!(!actions
            .iter()
            .any(|action| matches!(action, PlatformAction::OpenBrowser(_))));

        // An earlier login error must not mask the instruction: the explicit
        // empty-ID request supersedes the stale error.
        app.account_status = AccountStatus::AuthError(
            "Could not open the browser. Check that one is installed.".to_string(),
        );
        let account = find_target(&app, &TapAction::AccountAction);
        let _ = tap_rect(&mut app, account);
        assert_eq!(
            app.settings_feedback(),
            Some((
                "Enter your Client ID above, then Sign in".to_string(),
                COLOR_TEXT_DIM
            ))
        );

        // Configured client id: hint clears and browser opens the PKCE URL.
        for ch in "client-abc".chars() {
            app.handle_input(InputEvent::TextInput(ch));
        }
        assert_eq!(app.settings_feedback(), None);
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
        assert!(url.as_str().contains("code_challenge="), "{url:?}");
        assert!(url.as_str().contains("state="), "{url:?}");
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
    fn logged_out_screens_show_honest_empty_states() {
        let (_dir, mut app) = test_app();
        app.resize(540, 960, 1.0);

        // Library: no rows dressed up as the user's liked songs.
        app.set_screen(Screen::Library);
        let _ = app.tick_and_build_frame(0.016);
        assert!(app.tap_targets.iter().all(|target| !matches!(
            target.action,
            TapAction::LivePlay(..) | TapAction::LiveLike(..)
        )));
        assert_eq!(app.visible_rows, 0);
        assert!(
            app.tap_targets
                .iter()
                .any(|target| target.action == TapAction::Tab(Screen::Settings)
                    && target.rect.y > HEADER_H
                    && target.rect.bottom() < app.vh() - TAB_H),
            "empty state must offer a Settings button"
        );

        // Home and Search: no invented playlists, tracks or browse tiles.
        for screen in [Screen::Home, Screen::Search] {
            app.set_screen(screen.clone());
            let _ = app.tick_and_build_frame(0.016);
            assert!(!app
                .tap_targets
                .iter()
                .any(|target| matches!(target.action, TapAction::LivePlay(..))));
            assert!(!app.tap_targets.iter().any(|target| matches!(
                target.action,
                TapAction::OpenLivePlaylist { .. }
                    | TapAction::OpenAlbum(_)
                    | TapAction::OpenArtist(_)
            )));
        }

        // Now Playing shows the remote screen with nothing playing.
        app.set_screen(Screen::NowPlaying);
        let _ = app.tick_and_build_frame(0.016);
        assert!(app.current_track().is_none());
        assert!(!app.playback_is_playing());
        assert_eq!(app.remote_device_label(), "REMOTE · No active device");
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

    /// App signed in with the loopback endpoints.
    fn live_app(server: &LoopbackServer) -> (TestDir, SpotifastApp) {
        let dir = TestDir::new("live");
        let tokens = spotifast_spotify::auth::AuthTokens {
            access_token: "AT".into(),
            refresh_token: Some("RT".into()),
            expires_at_unix: u64::MAX,
            token_type: "Bearer".into(),
            scope: String::new(),
        };
        spotifast_spotify::auth::save_tokens(&dir.path(), &tokens).expect("save tokens");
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
        assert_eq!(
            app.opened_live_playlist().map(|pl| pl.id.as_str()),
            Some("B")
        );

        // A late Library refresh reorders the list: the open id still wins.
        app.live_playlists.swap(0, 1);
        assert_eq!(
            app.opened_live_playlist().map(|pl| pl.id.as_str()),
            Some("B")
        );

        // Closing the playlist falls back to the placeholder, never to A.
        app.live_playlist_open = None;
        assert_eq!(app.opened_live_playlist().map(|pl| pl.id.as_str()), None);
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
        let (_dir, mut app) = seeded_app();
        app.resize(540, 960, 1.0);

        // A like that cannot be dispatched is reverted, not left pending.
        let track = Track {
            id: "t1".into(),
            title: "Song".into(),
            liked: true,
            ..Track::default()
        };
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
    fn live_track_tap_sends_remote_play_and_never_starts_audio() {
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
        assert!(!app.audio_engine().snapshot().playing);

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
            app.remote().playback.is_some() && !app.remote().devices.is_empty()
        });
        let state = app.remote();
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
            app.remote().playback.is_some() && !app.remote().devices.is_empty()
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
            app.remote().playback.is_some() && !app.remote().state_in_flight
        });
        let before = server.request_count("GET /v1/me/player ");

        // Pretend the last poll is older than the interval: one fires.
        app.remote_mut().last_poll = Some(Instant::now() - Duration::from_secs(5));
        pump_until(&mut app, "second poll", |_| {
            server.request_count("GET /v1/me/player ") > before
        });
        pump_until(&mut app, "poll applied", |app| {
            !app.remote().state_in_flight
        });
        let after = server.request_count("GET /v1/me/player ");

        // A rate-limited state pauses polling until the cooldown.
        {
            let state = app.remote_mut();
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
        assert!(app.remote().playback.is_none());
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
            app.remote().playback.is_some() && !app.remote().devices.is_empty()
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
        // Every remote field is dropped with the session.
        assert!(app.remote().devices.is_empty());
        assert!(app.remote().playback.is_none());
        assert!(app.live_status.is_none());

        // The stalled command result arrives now: older generation, dropped.
        std::thread::sleep(std::time::Duration::from_millis(350));
        let _ = app.tick_and_build_frame(0.016);
        assert!(app.remote().devices.is_empty());
        assert!(app.remote().playback.is_none());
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
            app.remote().playback.is_some()
        });

        // An earlier shuffle command is still pending: its baseline is kept.
        app.remote_mut().shuffle = false;
        assert!(app.remember_remote_controls(RemoteCommand::SetShuffle));

        // A grant without the playback scopes refuses the next dispatch.
        let mut tokens = app.spotify.tokens().expect("logged in");
        tokens.scope = "user-read-private".into();
        app.spotify.restore_tokens(tokens);

        app.perform_action(TapAction::ToggleShuffle, Rect::new(0.0, 0.0, 1.0, 1.0), 0.5);

        // The refused tap must not retire the earlier command's record:
        // otherwise a later 429 could not restore its optimistic change.
        assert_eq!(app.remote().revert.len(), 1);
        assert!(!app.remote().shuffle);
    }

    #[test]
    fn invalid_grant_signs_out_with_a_fixed_message() {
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
