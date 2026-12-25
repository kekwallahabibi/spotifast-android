//! Spotifast Android native entry point (`libspotifast.so`).
//!
//! Pure-Rust `android.app.NativeActivity` host with zero Java/Kotlin:
//! raw NDK FFI ([`ffi`]), an EGL/GLES 3.0 batched renderer
//! ([`egl_gles3`]), a low-latency AAudio sink ([`aaudio_sink`]), and raw
//! JNI helpers ([`jni`]) for browser intents and the soft keyboard.
//!
//! On Android this crate exports `ANativeActivity_onCreate`, spawns a
//! dedicated event/render thread driven by `ALooper_pollOnce`, and routes
//! framework lifecycle/input callbacks (main thread) into that thread via
//! a command channel + self-pipe wakeup. On the Linux host only the pure
//! helpers and the ABI layout tests in [`ffi`] are compiled, and they run
//! cleanly under `cargo test`.

pub mod aaudio_sink;
pub mod egl_gles3;
pub mod ffi;
pub mod jni;

#[cfg(any(target_os = "android", test))]
use spotifast_ui::app::SpotifastApp;
use spotifast_ui::app::{ClipboardText, InputEvent, PlatformAction};

#[cfg(any(target_os = "android", test))]
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use ffi::{
    AKEYCODE_0, AKEYCODE_A, AKEYCODE_APOSTROPHE, AKEYCODE_BACK, AKEYCODE_C, AKEYCODE_COMMA,
    AKEYCODE_DEL, AKEYCODE_DPAD_LEFT, AKEYCODE_DPAD_RIGHT, AKEYCODE_ENTER, AKEYCODE_EQUALS,
    AKEYCODE_FORWARD_DEL, AKEYCODE_GRAVE, AKEYCODE_LEFT_BRACKET, AKEYCODE_MINUS, AKEYCODE_MOVE_END,
    AKEYCODE_MOVE_HOME, AKEYCODE_NUMPAD_ENTER, AKEYCODE_PASTE, AKEYCODE_PERIOD,
    AKEYCODE_RIGHT_BRACKET, AKEYCODE_SEMICOLON, AKEYCODE_SLASH, AKEYCODE_SPACE, AKEYCODE_V,
    AKEYCODE_X, AKEY_EVENT_ACTION_DOWN, AMETA_CTRL_MASK, AMETA_SHIFT_LEFT_ON, AMETA_SHIFT_ON,
    AMETA_SHIFT_RIGHT_ON, AMOTION_EVENT_ACTION_CANCEL, AMOTION_EVENT_ACTION_DOWN,
    AMOTION_EVENT_ACTION_MASK, AMOTION_EVENT_ACTION_MOVE, AMOTION_EVENT_ACTION_POINTER_DOWN,
    AMOTION_EVENT_ACTION_POINTER_UP, AMOTION_EVENT_ACTION_UP,
};

/// Last digit keycode (`AKEYCODE_9` = `AKEYCODE_0 + 9`); a named const so
/// it can appear in match patterns.
const KEYCODE_DIGIT_END: i32 = AKEYCODE_0 + 9;
/// Last letter keycode (`AKEYCODE_Z` = `AKEYCODE_A + 25`).
const KEYCODE_LETTER_END: i32 = AKEYCODE_A + 25;

/// Converts an Android keycode to the character it types, honoring the
/// shift meta state. Returns `None` for non-text keys (back, enter, ...).
pub fn keycode_to_char(keycode: i32, shift: bool) -> Option<char> {
    match keycode {
        AKEYCODE_SPACE => Some(' '),
        AKEYCODE_0..=KEYCODE_DIGIT_END => {
            let digit = (keycode - AKEYCODE_0) as u32;
            let unshifted = char::from_digit(digit, 10)?;
            Some(if shift {
                match unshifted {
                    '1' => '!',
                    '2' => '@',
                    '3' => '#',
                    '4' => '$',
                    '5' => '%',
                    '6' => '^',
                    '7' => '&',
                    '8' => '*',
                    '9' => '(',
                    '0' => ')',
                    _ => unshifted,
                }
            } else {
                unshifted
            })
        }
        AKEYCODE_A..=KEYCODE_LETTER_END => {
            let offset = (keycode - AKEYCODE_A) as u8;
            let lower = b'a' + offset;
            if shift {
                Some((lower - 32) as char)
            } else {
                Some(lower as char)
            }
        }
        AKEYCODE_MINUS => Some(if shift { '_' } else { '-' }),
        AKEYCODE_EQUALS => Some(if shift { '+' } else { '=' }),
        AKEYCODE_LEFT_BRACKET => Some(if shift { '{' } else { '[' }),
        AKEYCODE_RIGHT_BRACKET => Some(if shift { '}' } else { ']' }),
        AKEYCODE_SEMICOLON => Some(if shift { ':' } else { ';' }),
        AKEYCODE_APOSTROPHE => Some(if shift { '"' } else { '\'' }),
        AKEYCODE_COMMA => Some(if shift { '<' } else { ',' }),
        AKEYCODE_PERIOD => Some(if shift { '>' } else { '.' }),
        AKEYCODE_SLASH => Some(if shift { '?' } else { '/' }),
        AKEYCODE_GRAVE => Some(if shift { '~' } else { '`' }),
        _ => None,
    }
}

/// Converts a key event (action + keycode + meta state) into a UI input
/// event: `KEYCODE_BACK` → [`InputEvent::BackKey`], `KEYCODE_DEL` →
/// [`InputEvent::Backspace`], `KEYCODE_ENTER` / `NUMPAD_ENTER` →
/// [`InputEvent::TextInput('\n')`], Ctrl+V / `KEYCODE_PASTE` →
/// [`InputEvent::PasteRequest`], Ctrl+C/X/A → copy/cut/select-all requests,
/// `DPAD_LEFT/RIGHT` + `MOVE_HOME/END` → caret moves (Shift extends the
/// selection), `FORWARD_DEL` → [`InputEvent::DeleteForward`], printable
/// keycodes → [`InputEvent::TextInput`]. Key-up events produce nothing.
pub fn key_event_to_input(action: i32, keycode: i32, meta_state: i32) -> Option<InputEvent> {
    // Only a real key press is interpreted. `ACTION_MULTIPLE` carries IME
    // `commitText` bursts whose characters the NDK does not expose
    // (R-AND-9): never guess them from keycodes.
    if action != AKEY_EVENT_ACTION_DOWN {
        return None;
    }
    let shift = meta_state & (AMETA_SHIFT_ON | AMETA_SHIFT_LEFT_ON | AMETA_SHIFT_RIGHT_ON) != 0;
    let ctrl = meta_state & AMETA_CTRL_MASK != 0;
    match keycode {
        AKEYCODE_BACK => Some(InputEvent::BackKey),
        AKEYCODE_DEL => Some(InputEvent::Backspace),
        AKEYCODE_ENTER | AKEYCODE_NUMPAD_ENTER => Some(InputEvent::TextInput('\n')),
        // Explicit paste only: the clipboard is read on the UI thread when
        // the request is handled, never polled here.
        AKEYCODE_PASTE => Some(InputEvent::PasteRequest),
        AKEYCODE_V if ctrl => Some(InputEvent::PasteRequest),
        // Explicit copy/cut/select-all only: the write runs on the UI thread
        // when the UI emits WriteClipboard, never polled here.
        AKEYCODE_C if ctrl => Some(InputEvent::CopyRequest),
        AKEYCODE_X if ctrl => Some(InputEvent::CutRequest),
        AKEYCODE_A if ctrl => Some(InputEvent::SelectAllRequest),
        // Hardware-keyboard caret keys; Shift extends the selection.
        AKEYCODE_DPAD_LEFT => Some(InputEvent::CursorLeft {
            extend_selection: shift,
        }),
        AKEYCODE_DPAD_RIGHT => Some(InputEvent::CursorRight {
            extend_selection: shift,
        }),
        AKEYCODE_MOVE_HOME => Some(InputEvent::CursorHome {
            extend_selection: shift,
        }),
        AKEYCODE_MOVE_END => Some(InputEvent::CursorEnd {
            extend_selection: shift,
        }),
        AKEYCODE_FORWARD_DEL => Some(InputEvent::DeleteForward),
        _ => keycode_to_char(keycode, shift).map(InputEvent::TextInput),
    }
}

/// Resolves a paste request against the platform clipboard.
///
/// Returns the atomic [`InputEvent::PasteText`] for a non-empty clipboard, or
/// `None` when the clipboard is empty/unavailable. The text is capped at
/// [`jni::MAX_CLIPBOARD_BYTES`] on a character boundary and never logged.
pub fn resolve_paste(clipboard: &mut impl jni::ClipboardSeam) -> Option<InputEvent> {
    let text = jni::truncate_utf8_bytes(clipboard.read_clipboard()?, jni::MAX_CLIPBOARD_BYTES);
    if text.is_empty() {
        None
    } else {
        Some(InputEvent::PasteText(ClipboardText::new(text)))
    }
}

/// Routes soft-keyboard platform actions through `seam` (returns `true` if
/// the action was an IME action handled here).
pub fn dispatch_ime_action(action: &PlatformAction, seam: &mut impl jni::SoftKeyboardSeam) -> bool {
    match action {
        PlatformAction::ShowSoftKeyboard => {
            seam.show_soft_keyboard();
            true
        }
        PlatformAction::HideSoftKeyboard => {
            seam.hide_soft_keyboard();
            true
        }
        _ => false,
    }
}

/// Routes `WriteClipboard` platform actions through `seam` on the main
/// thread. Returns `true` when the action was a clipboard write (the seam
/// reports whether the clip was actually set). The text is never logged.
pub fn dispatch_clipboard_write(
    action: &PlatformAction,
    seam: &mut impl jni::ClipboardSeam,
) -> bool {
    match action {
        PlatformAction::WriteClipboard { text, .. } => seam.write_clipboard(text.as_str()),
        _ => false,
    }
}

/// Routes `OpenBrowser` platform actions through `seam`. Returns `Some(ok)`
/// when handled (`ok == false` means dispatch failed and the caller must emit
/// `InputEvent::BrowserOpenFailed`), or `None` for non-browser actions.
pub fn dispatch_browser_action(
    action: &PlatformAction,
    seam: &mut impl jni::BrowserOpenSeam,
) -> Option<bool> {
    match action {
        PlatformAction::OpenBrowser(url) => Some(seam.open_browser(url.as_str())),
        _ => None,
    }
}

/// Byte command for the main-thread IME/browser self-pipe: show the keyboard.
#[cfg(any(target_os = "android", test))]
const IME_CMD_SHOW: u8 = b'S';
/// Byte command for the main-thread IME/browser self-pipe: hide the keyboard.
#[cfg(any(target_os = "android", test))]
const IME_CMD_HIDE: u8 = b'H';
/// Byte command for the main-thread IME/browser self-pipe: drain
/// `pending_browser_urls` and launch `Intent.ACTION_VIEW` on the main UI thread.
#[cfg(any(target_os = "android", test))]
const IME_CMD_OPEN_BROWSER: u8 = b'B';
/// Byte command for the main-thread IME/browser self-pipe: re-query window
/// insets (delayed retry after an IME animation).
#[cfg(any(target_os = "android", test))]
const IME_CMD_INSETS: u8 = b'I';
/// Byte command for the main-thread self-pipe: read the primary clipboard
/// (explicit paste gesture only) and deliver it as `PasteText`.
#[cfg(any(target_os = "android", test))]
const IME_CMD_PASTE: u8 = b'P';
/// Byte command for the main-thread self-pipe: write the pending clipboard
/// slot (explicit Copy/Cut only). The text itself travels through the
/// shared slot, never through the 1-byte pipe, and is never logged.
#[cfg(any(target_os = "android", test))]
const IME_CMD_WRITE_CLIPBOARD: u8 = b'W';

/// Collapses a drained batch of IME pipe bytes to the last request
/// (`None` when the batch held no command).
#[cfg(any(target_os = "android", test))]
fn coalesce_ime_bytes(bytes: &[u8]) -> Option<bool> {
    let mut latest = None;
    for &byte in bytes {
        match byte {
            IME_CMD_SHOW => latest = Some(true),
            IME_CMD_HIDE => latest = Some(false),
            _ => {}
        }
    }
    latest
}

/// Watches the observed IME inset and schedules periodic inset re-queries
/// while the keyboard was last seen visible.
///
/// A system-initiated hide (back gesture consumed by the IME) may deliver no
/// callback at all, so the event loop pokes the main-thread inset query once
/// per interval until a query reports the IME hidden.
#[derive(Debug)]
pub struct ImeInsetWatch {
    visible: bool,
    next_poll: Instant,
}

impl ImeInsetWatch {
    /// Interval between safety re-queries while the IME is visible.
    pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

    pub fn new() -> Self {
        Self {
            visible: false,
            next_poll: Instant::now(),
        }
    }

    /// Records the latest observed IME inset (dp); a show arms the timer and
    /// a hide stops it.
    pub fn observe(&mut self, ime_bottom: f32, now: Instant) {
        let visible = ime_bottom > 0.0;
        if visible && !self.visible {
            self.next_poll = now + Self::POLL_INTERVAL;
        }
        self.visible = visible;
    }

    /// True when the periodic re-query is due; schedules the next one.
    pub fn poll_due(&mut self, now: Instant) -> bool {
        if !self.visible || now < self.next_poll {
            return false;
        }
        self.next_poll = now + Self::POLL_INTERVAL;
        true
    }
}

impl Default for ImeInsetWatch {
    fn default() -> Self {
        Self::new()
    }
}

/// Converts a masked motion action plus pointer position into a UI input
/// event. `CANCEL` maps to [`InputEvent::PointerCancel`]: the gesture is over
/// but it was not a completed tap.
///
/// The pointer to read is chosen by [`gesture_pointer_index`] first; secondary
/// finger actions produce nothing here.
pub fn motion_action_to_input(action: i32, x: f32, y: f32, time_ms: u64) -> Option<InputEvent> {
    match action & AMOTION_EVENT_ACTION_MASK {
        AMOTION_EVENT_ACTION_DOWN => Some(InputEvent::PointerDown { x, y, time_ms }),
        AMOTION_EVENT_ACTION_MOVE => Some(InputEvent::PointerMove { x, y, time_ms }),
        AMOTION_EVENT_ACTION_UP => Some(InputEvent::PointerUp { x, y, time_ms }),
        AMOTION_EVENT_ACTION_CANCEL => Some(InputEvent::PointerCancel),
        _ => None,
    }
}

/// One step of a touch gesture decided by [`gesture_pointer_index`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GestureStep {
    /// Follow the pointer at this index of the current event.
    Pointer(usize),
    /// The pointer that owned the gesture is gone: cancel it.
    Cancel,
    /// The event belongs to a secondary finger or an unrelated action.
    Ignore,
}

/// Decides which pointer of a motion event a gesture follows, by pointer ID.
///
/// Android pointer *indices* are compacted when a pointer lifts, so index 0
/// can become a different finger; pointer IDs stay with the finger for the
/// whole gesture. `active` is the gesture's pointer ID (`None` before a down).
pub fn gesture_pointer_index(
    active: &mut Option<i32>,
    masked_action: i32,
    action_index: usize,
    ids: &[i32],
) -> GestureStep {
    let index_of =
        |id: Option<i32>, ids: &[i32]| id.and_then(|id| ids.iter().position(|&other| other == id));
    match masked_action {
        AMOTION_EVENT_ACTION_DOWN => {
            *active = ids.first().copied();
            if ids.is_empty() {
                GestureStep::Ignore
            } else {
                GestureStep::Pointer(0)
            }
        }
        AMOTION_EVENT_ACTION_MOVE => {
            index_of(*active, ids).map_or(GestureStep::Ignore, GestureStep::Pointer)
        }
        AMOTION_EVENT_ACTION_UP => {
            let index = index_of(*active, ids).or(if ids.is_empty() { None } else { Some(0) });
            *active = None;
            index.map_or(GestureStep::Ignore, GestureStep::Pointer)
        }
        AMOTION_EVENT_ACTION_CANCEL => {
            *active = None;
            GestureStep::Cancel
        }
        AMOTION_EVENT_ACTION_POINTER_DOWN => GestureStep::Ignore,
        AMOTION_EVENT_ACTION_POINTER_UP
            if active.is_some() && *active == ids.get(action_index).copied() =>
        {
            *active = None;
            GestureStep::Cancel
        }
        _ => GestureStep::Ignore,
    }
}

/// Converts a vertical-scroll axis value into a UI scroll event
/// (zero deltas produce nothing).
pub fn scroll_delta_to_input(delta_y: f32) -> Option<InputEvent> {
    if delta_y == 0.0 || !delta_y.is_finite() {
        None
    } else {
        Some(InputEvent::Scroll { delta_y })
    }
}

/// Window insets converted to dp for the UI: stable system bars/cutout plus
/// the transient soft-keyboard inset, kept apart so hiding the IME can zero
/// only its own component.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformInsets {
    /// Stable system-bar / cutout insets.
    pub stable: spotifast_ui::app::Insets,
    /// Soft-keyboard inset (dp), 0 when the IME is hidden.
    pub ime_bottom: f32,
}

/// Converts pixel [`jni::WindowInsets`] to dp [`PlatformInsets`] by dividing
/// by `density` (the unit boundary between the platform host and the UI).
/// Returns `None` for a non-positive or non-finite density.
pub fn window_insets_to_dp(insets: jni::WindowInsets, density: f32) -> Option<PlatformInsets> {
    if !density.is_finite() || density <= 0.0 {
        return None;
    }
    let dp = |px: i32| px.max(0) as f32 / density;
    Some(PlatformInsets {
        stable: spotifast_ui::app::Insets {
            left: dp(insets.left),
            top: dp(insets.top),
            right: dp(insets.right),
            bottom: dp(insets.bottom),
        },
        ime_bottom: dp(insets.ime_bottom),
    })
}

/// True when `uri` is exactly a `spotifast://callback` OAuth redirect.
///
/// The suffix must be empty or start the query/fragment, so a lookalike host
/// such as `spotifast://callbackevil` is rejected.
pub fn is_oauth_callback_uri(uri: &str) -> bool {
    match uri.strip_prefix("spotifast://callback") {
        Some(rest) => rest.is_empty() || rest.starts_with('?') || rest.starts_with('#'),
        None => false,
    }
}

/// Classification of an activity intent data URI for OAuth handling.
#[derive(Clone, PartialEq, Eq)]
pub enum CallbackIntent {
    /// Exactly the registered redirect URI (query/fragment allowed).
    Accepted(String),
    /// Uses the app's scheme but is not the registered redirect: silently
    /// ignoring it is what made a dashboard misconfiguration look like
    /// "nothing happens", so the UI must show a fixed mismatch error.
    Rejected,
    /// Unrelated VIEW intent: ignored.
    Unrelated,
}

impl std::fmt::Debug for CallbackIntent {
    /// Redacted: `Accepted` carries the OAuth code and state (R-SEC-3).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accepted(_) => f.write_str("Accepted([REDACTED])"),
            Self::Rejected => f.write_str("Rejected"),
            Self::Unrelated => f.write_str("Unrelated"),
        }
    }
}

/// Classifies an intent data URI without ever echoing it to logs or UI.
pub fn classify_callback_intent(uri: &str) -> CallbackIntent {
    if is_oauth_callback_uri(uri) {
        CallbackIntent::Accepted(uri.to_string())
    } else if uri
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("spotifast"))
    {
        CallbackIntent::Rejected
    } else {
        CallbackIntent::Unrelated
    }
}

/// One-shot deduplicator for OAuth callback URIs.
///
/// The launch intent stays attached to the activity, so `onCreate` and every
/// `onResume` observe the same URI: only the first observation may be
/// processed, otherwise one browser round-trip would redeem the one-shot
/// PKCE verifier twice.
#[derive(Debug, Default)]
pub struct DeepLinkDedup {
    last: Option<String>,
    rejected: bool,
}

impl DeepLinkDedup {
    /// Returns `true` exactly once per distinct OAuth callback URI.
    pub fn accept(&mut self, uri: &str) -> bool {
        if !is_oauth_callback_uri(uri) || self.last.as_deref() == Some(uri) {
            return false;
        }
        self.last = Some(uri.to_string());
        true
    }

    /// Returns `true` once per instance for a malformed `spotifast://` intent:
    /// the launch intent stays attached, so every resume observes it again.
    pub fn accept_rejection(&mut self) -> bool {
        !std::mem::replace(&mut self.rejected, true)
    }
}

/// Converts an `AMotionEvent`/`AKeyEvent` timestamp (nanoseconds in the
/// `System.nanoTime()` base, per the NDK headers) to milliseconds.
pub fn nanos_to_ms(time_ns: i64) -> u64 {
    if time_ns <= 0 {
        0
    } else {
        (time_ns / 1_000_000) as u64
    }
}

/// Android entry point invoked by `android.app.NativeActivity` when the
/// `.so` named by `android.app.lib_name` ("spotifast") is loaded.
///
/// # Safety
/// `act` must be the framework-provided `ANativeActivity` (or null);
/// `saved_instance_state`/`saved_instance_state_len` describe the saved
/// state buffer exactly as delivered by the framework.
#[cfg(target_os = "android")]
#[no_mangle]
pub unsafe extern "C" fn ANativeActivity_onCreate(
    act: *mut ffi::ANativeActivity,
    saved_instance_state: *mut std::os::raw::c_void,
    saved_instance_state_len: usize,
) {
    // SAFETY: act/saved pointers come from the framework per the
    // NativeActivity contract; on_create validates nulls before use.
    unsafe {
        platform::on_create(act, saved_instance_state, saved_instance_state_len);
    }
}

/// Orders input events behind an in-flight explicit paste: events that arrive
/// between the paste request and its clipboard result are deferred and later
/// replayed in FIFO order. Released by `Command::PasteResolved` on success or
/// by [`Self::on_read_dispatch_failed`] if the self-pipe write itself failed.
#[cfg(any(target_os = "android", test))]
#[derive(Default)]
struct PasteInputGate {
    pending: bool,
    deferred: VecDeque<InputEvent>,
    /// Paste results retired by `clear` while their read was in flight: the
    /// next N `PasteText` inputs and N `PasteResolved` completions belong to
    /// retired reads and must be dropped without releasing a newer gate.
    retired_texts: usize,
    retired_resolutions: usize,
}

#[cfg(any(target_os = "android", test))]
impl PasteInputGate {
    fn is_pending(&self) -> bool {
        self.pending
    }

    fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    fn should_defer(&self, event: &InputEvent) -> bool {
        // Clipboard write outcomes are platform completions, not user input:
        // they always deliver immediately so a pending Cut can settle (ack,
        // failure restore, deferred save) even behind an in-flight paste.
        self.pending
            && !matches!(
                event,
                InputEvent::PasteText(_)
                    | InputEvent::ClipboardWriteSucceeded(_)
                    | InputEvent::ClipboardWriteFailed(_)
            )
    }

    fn defer(&mut self, event: InputEvent) {
        self.deferred.push_back(event);
    }

    fn note_read_requested(&mut self) {
        self.pending = true;
    }

    fn on_paste_resolved(&mut self) {
        self.pending = false;
    }

    fn on_read_dispatch_failed(&mut self) {
        self.pending = false;
    }

    /// Drops the pending flag and every deferred user-input event (e.g. the
    /// session changed while a paste was in flight: queued keystrokes must
    /// not be replayed into the new session). Clipboard write outcomes are
    /// retained for replay. The in-flight read, if any, is retired: its
    /// `PasteText` and `PasteResolved` still arrive and are dropped by
    /// `consume_retired_text` / `consume_retired_resolution`.
    fn clear(&mut self) {
        if self.pending {
            self.retired_texts += 1;
            self.retired_resolutions += 1;
        }
        self.pending = false;
        self.deferred.retain(|event| {
            matches!(
                event,
                InputEvent::ClipboardWriteSucceeded(_) | InputEvent::ClipboardWriteFailed(_)
            )
        });
    }

    /// Whether this `PasteText` belongs to a retired read (drop it).
    fn consume_retired_text(&mut self) -> bool {
        if self.retired_texts > 0 {
            self.retired_texts -= 1;
            true
        } else {
            false
        }
    }

    /// Whether this `PasteResolved` belongs to a retired read (ignore it; it
    /// must not release a newer read's gate).
    fn consume_retired_resolution(&mut self) -> bool {
        if self.retired_resolutions > 0 {
            self.retired_resolutions -= 1;
            // A retired read that returned no text sends its completion
            // without a preceding PasteText; keep the paired counters in
            // step so the next real paste is not mistaken for the retired one.
            self.retired_texts = self.retired_texts.saturating_sub(1);
            true
        } else {
            false
        }
    }

    fn pop_deferred(&mut self) -> Option<InputEvent> {
        self.deferred.pop_front()
    }

    fn take_deferred(&mut self) -> Vec<InputEvent> {
        self.deferred.drain(..).collect()
    }
}

/// Delivers one input event to the app, updating the long-press tracking and
/// appending its platform actions. Returns whether the event asked for a
/// clipboard read (so later input can be deferred behind it).
#[cfg(any(target_os = "android", test))]
fn deliver_input_event(
    app: &mut SpotifastApp,
    event: InputEvent,
    actions: &mut Vec<PlatformAction>,
    press_since: &mut Option<Instant>,
    press_handled: &mut bool,
    now: Instant,
) -> bool {
    let paste_requested = matches!(&event, InputEvent::PasteRequest);
    // A new press starts a new long-press window, and a release/cancel ends
    // it, even when one batch carries the whole gesture.
    match &event {
        InputEvent::PointerDown { .. } => {
            *press_since = Some(now);
            *press_handled = false;
        }
        InputEvent::PointerUp { .. } | InputEvent::PointerCancel => {
            *press_since = None;
            *press_handled = false;
        }
        _ => {}
    }
    let produced = app.handle_input(event);
    let read_requested = paste_requested
        || produced
            .iter()
            .any(|action| matches!(action, PlatformAction::ReadClipboard));
    actions.extend(produced);
    if paste_requested {
        // Resolved via the IME self-pipe (or serialized fallback).
        actions.push(PlatformAction::ReadClipboard);
    }
    read_requested
}

/// Delivers one input command and, when the self-pipe is unavailable, runs its
/// platform actions inline before the next input command (serialized no-pipe
/// fallback). Returns whether the inline clipboard-read dispatch failed.
#[cfg(any(target_os = "android", test))]
#[allow(clippy::too_many_arguments)]
fn deliver_input_command<F>(
    app: &mut SpotifastApp,
    event: InputEvent,
    actions: &mut Vec<PlatformAction>,
    press_since: &mut Option<Instant>,
    press_handled: &mut bool,
    now: Instant,
    paste_gate: &mut PasteInputGate,
    ime_write: i32,
    dispatch_inline: F,
) -> bool
where
    F: FnOnce(&mut SpotifastApp, &[PlatformAction]) -> bool,
{
    let read_requested = deliver_input_event(app, event, actions, press_since, press_handled, now);
    if read_requested && ime_write >= 0 {
        paste_gate.note_read_requested();
    }
    if ime_write < 0 && !actions.is_empty() {
        let failed = dispatch_inline(app, actions);
        actions.clear();
        return failed;
    }
    false
}

#[cfg(target_os = "android")]
mod platform {
    use spotifast_ui::app::{AuthorizeUrl, InputEvent, PlatformAction, SpotifastApp};
    use std::collections::VecDeque;
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_void};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicI32, AtomicPtr, Ordering};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::aaudio_sink::AAudioSink;
    use crate::egl_gles3::{EglGlesRenderer, FrameOutcome};
    use crate::ffi::*;
    #[cfg(target_os = "android")]
    use crate::jni as jni_helpers;
    use crate::{
        classify_callback_intent, coalesce_ime_bytes, deliver_input_command, deliver_input_event,
        gesture_pointer_index, key_event_to_input, motion_action_to_input, nanos_to_ms,
        resolve_paste, scroll_delta_to_input, CallbackIntent, DeepLinkDedup, GestureStep,
        ImeInsetWatch, PasteInputGate, PlatformInsets, IME_CMD_HIDE, IME_CMD_INSETS,
        IME_CMD_OPEN_BROWSER, IME_CMD_PASTE, IME_CMD_SHOW, IME_CMD_WRITE_CLIPBOARD,
    };
    use jni_helpers::ClipboardSeam as _;

    /// Self-pipe looper ident ('SWAK').
    const IDENT_WAKE: c_int = 0x5357_414b;
    /// Input-queue looper ident ('SWIN'; value is caller-chosen).
    const IDENT_INPUT: c_int = 0x5357_494e;
    /// Main-thread IME command pipe looper ident ('SIME').
    const IDENT_IME: c_int = 0x5349_4d45;
    /// Upper bound on queued explicit clipboard writes waiting for the
    /// main-thread callback; oldest are dropped first (last write wins).
    const MAX_PENDING_CLIPBOARD_WRITES: usize = 8;
    /// Poll timeout (ms) when idle; the self-pipe still wakes us instantly
    /// for commands/input.
    const POLL_TIMEOUT_MS: c_int = 16;
    /// Upper bound on pointers read per motion event into the gesture tracker.
    const MAX_GESTURE_POINTERS: usize = 16;
    /// Hold time (ms) that turns a still press on a text field into the paste
    /// gesture (the phone affordance; the IME's own menu is unreadable via
    /// the NDK, R-AND-9).
    const LONG_PRESS_PASTE_MS: u64 = 500;
    /// Delays (ms) of the extra inset queries after an IME show/hide request:
    /// the keyboard animation settles well after the immediate query.
    const IME_INSETS_RETRY_DELAYS_MS: [u64; 2] = [120, 400];

    #[derive(Debug)]
    enum Command {
        WindowCreated(usize),
        WindowResized(usize),
        RedrawNeeded,
        WindowDestroyed,
        Pause,
        Resume,
        ConfigChanged,
        Destroy,
        /// Window insets in dp (converted at the platform boundary): stable
        /// bars plus the transient IME inset.
        Insets(PlatformInsets),
        Input(InputEvent),
        /// The main thread finished resolving an explicit paste request (with
        /// or without text): input events that arrived behind it can run now.
        PasteResolved,
        /// OAuth callback URI delivered by an activity intent.
        DeepLink(String),
        /// A `spotifast://` intent that is not the registered redirect URI.
        CallbackRejected,
    }

    /// Window handle owned by the event thread. `window` holds the one
    /// `ANativeWindow` reference the event thread acquired for the current
    /// surface; only the event thread writes and releases it (framework
    /// callbacks just forward the pointer through the command channel).
    struct SharedInner {
        window: usize,
    }

    /// Main-thread-owned application state, leaked into
    /// `ANativeActivity.instance`. The event thread never touches this
    /// struct directly (it receives copies), so all fields are only
    /// accessed on the framework main thread.
    /// Queue of URLs awaiting main-thread `Intent.ACTION_VIEW` launch, paired
    /// with a monotonic id so a failed pipe write cannot pop a different URL.
    #[derive(Default)]
    struct PendingBrowserQueue {
        next_id: u64,
        urls: VecDeque<(u64, String)>,
    }

    /// Drops queued browser launches: once a deep link starts an OAuth
    /// exchange, launching the old authorize URL would be stale (and a
    /// second consent page for an already-consumed state).
    fn discard_pending_browser_urls(pending: &Arc<Mutex<PendingBrowserQueue>>) {
        match pending.lock() {
            Ok(mut queue) => queue.urls.clear(),
            Err(_) => log_error("discard browser urls failed: stage=queue_lock_poisoned"),
        }
    }

    /// Drops browser launches still buffered in `actions`: they were produced
    /// earlier in the same command batch and are not enqueued yet, so clearing
    /// [`PendingBrowserQueue`] alone would not retire them.
    fn retire_buffered_browser_actions(actions: &mut Vec<PlatformAction>) {
        actions.retain(|action| !matches!(action, PlatformAction::OpenBrowser(_)));
    }

    struct AppState {
        act: *mut ANativeActivity,
        activity_global: JObject,
        wake_write: c_int,
        wake_read: c_int,
        ime_write: c_int,
        ime_read: c_int,
        /// Main-thread callback cell for `ime_read` (see [`ImeCallbackSlot`]).
        ime_slot: *mut ImeCallbackSlot,
        pending_browser_urls: Arc<Mutex<PendingBrowserQueue>>,
        /// Clipboard writes awaiting the main thread (explicit Copy/Cut only),
        /// each tagged with its UI sequence id: the event thread pushes, the
        /// main thread pops in order and writes. Contents are never logged.
        pending_clipboard_write: Arc<Mutex<VecDeque<(u64, String)>>>,
        cmd_tx: Sender<Command>,
        thread: Option<std::thread::JoinHandle<()>>,
        input_queue: *mut AInputQueue,
        /// Pointer ID the current touch gesture follows (`-1` when none).
        /// Input callbacks run on the main thread; the atomic keeps the
        /// `&AppState` access sound if that ever changes.
        active_pointer: AtomicI32,
    }

    /// Main-thread IME callback context passed to `ALooper_addFd`.
    ///
    /// Deliberately leaked: `android/looper.h` documents that the callback may
    /// run one last time after `ALooper_removeFd`, so this cell must outlive
    /// [`AppState`]. `state` is published and cleared on the framework main
    /// thread, and the callback also runs only there, so a non-null load is
    /// always a live target.
    struct ImeCallbackSlot {
        state: AtomicPtr<AppState>,
    }

    impl AppState {
        fn send(&self, command: Command) {
            let _ = self.cmd_tx.send(command);
            wake_pipe(self.wake_write);
        }
    }

    /// Arguments handed to the event thread. Raw pointers travel as
    /// `usize` (they are only dereferenced on the event thread, which
    /// owns the activity for its whole lifetime).
    struct EventArgs {
        act: usize,
        vm: usize,
        activity_global: usize,
        api_level: i32,
        cache_dir: PathBuf,
        wake_read: c_int,
        ime_write: c_int,
        pending_browser_urls: Arc<Mutex<PendingBrowserQueue>>,
        pending_clipboard_write: Arc<Mutex<VecDeque<(u64, String)>>>,
        rx: Receiver<Command>,
        shared: Arc<Mutex<SharedInner>>,
    }

    /// Main-thread browser-launch bridge backed by the existing `ime_pipe` and
    /// `pending_browser_urls` queue (falls back to an event-thread JNI attach
    /// only if `pipe2` or `ALooper_addFd` failed at `on_create`).
    struct PipeBrowserSeam<'a> {
        vm: *mut JavaVm,
        activity_global: JObject,
        ime_write: c_int,
        pending_browser_urls: &'a Arc<Mutex<PendingBrowserQueue>>,
    }

    impl jni_helpers::BrowserOpenSeam for PipeBrowserSeam<'_> {
        fn open_browser(&mut self, url: &str) -> bool {
            // `on_create` closes the pipe and sets `ime_write = -1` before
            // spawning the event thread whenever `pipe2`/`ALooper_addFd` fails,
            // so a non-negative `ime_write` is guaranteed registered on the
            // main looper.
            if self.ime_write >= 0 {
                let id = {
                    let Ok(mut queue) = self.pending_browser_urls.lock() else {
                        log_error("open_browser failed: stage=queue_lock_poisoned");
                        return false;
                    };
                    queue.next_id = queue.next_id.wrapping_add(1);
                    let id = queue.next_id;
                    // Only the newest authorize URL may launch: starting this
                    // attempt replaced the older one's PKCE, so a late consent
                    // page for the old URL could only fail its callback.
                    queue.urls.clear();
                    queue.urls.push_back((id, url.to_string()));
                    id
                };
                let byte = [IME_CMD_OPEN_BROWSER];
                // SAFETY: ime_write is the write end of our O_NONBLOCK pipe,
                // kept open until cb_on_destroy joins the event thread.
                let written = unsafe { write(self.ime_write, byte.as_ptr() as *const c_void, 1) };
                if written == 1 {
                    return true;
                }
                // If the main thread already drained `id`, do not report a
                // false failure for a launch that is already running.
                if let Ok(mut queue) = self.pending_browser_urls.lock() {
                    if let Some(pos) = queue.urls.iter().position(|(item_id, _)| *item_id == id) {
                        queue.urls.remove(pos);
                        log_error("open_browser failed: stage=pipe_write");
                        return false;
                    }
                    return true;
                }
                log_error("open_browser failed: stage=pipe_write");
                return false;
            }
            // Fallback when the main-thread pipe could not be registered at on_create.
            // SAFETY: vm/activity_global come from onCreate; attach is balanced.
            unsafe {
                let Some(env_ptr) = jni_helpers::attach_current_thread(self.vm) else {
                    log_error("open_browser failed: stage=attach_current_thread");
                    return false;
                };
                let result = jni_helpers::open_browser(env_ptr, self.activity_global, url);
                jni_helpers::detach_current_thread(self.vm);
                match result {
                    Ok(()) => true,
                    Err(failure) => {
                        log_error(&format!("open_browser failed: {failure}"));
                        false
                    }
                }
            }
        }
    }

    /// Main-thread IME bridge backed by `ime_pipe` (with NDK fallback if the
    /// pipe could not be created).
    struct PipeImeSeam {
        act: *mut ANativeActivity,
        ime_write: c_int,
    }

    impl jni_helpers::SoftKeyboardSeam for PipeImeSeam {
        fn show_soft_keyboard(&mut self) {
            if self.ime_write >= 0 {
                let byte = [IME_CMD_SHOW];
                // SAFETY: ime_write is the write end of our O_NONBLOCK pipe,
                // kept open until cb_on_destroy joins the event thread.
                let written = unsafe { write(self.ime_write, byte.as_ptr() as *const c_void, 1) };
                if written == 1 {
                    return;
                }
                log_error("IME pipe write failed; falling back to ANativeActivity");
            }
            // SAFETY: act is framework-provided; ANativeActivity_showSoftInput
            // posts to the main thread internally.
            unsafe {
                let _ = jni_helpers::show_soft_keyboard(self.act);
            }
        }

        fn hide_soft_keyboard(&mut self) {
            if self.ime_write >= 0 {
                let byte = [IME_CMD_HIDE];
                // SAFETY: see show_soft_keyboard.
                let written = unsafe { write(self.ime_write, byte.as_ptr() as *const c_void, 1) };
                if written == 1 {
                    return;
                }
                log_error("IME pipe write failed; falling back to ANativeActivity");
            }
            // SAFETY: see show_soft_keyboard.
            unsafe {
                let _ = jni_helpers::hide_soft_keyboard(self.act);
            }
        }
    }

    /// Clipboard seam backed by the activity's `ClipboardManager`, read on
    /// the main thread (where the input queue callback runs).
    struct MainThreadClipboard {
        env: *mut JEnv,
        activity: JObject,
    }

    impl jni_helpers::ClipboardSeam for MainThreadClipboard {
        fn read_clipboard(&mut self) -> Option<String> {
            // SAFETY: the input callback runs on the main thread, so env and
            // the global activity reference are valid for JNI calls here.
            unsafe { jni_helpers::read_clipboard_text(self.env, self.activity) }
        }

        fn write_clipboard(&mut self, text: &str) -> bool {
            // SAFETY: same main-thread contract as read_clipboard.
            unsafe { jni_helpers::write_clipboard_text(self.env, self.activity, text) }
        }
    }

    /// Writes the pending explicit Copy/Cut text to the clipboard on the
    /// main thread. Returns `true` when there was nothing to write or the
    /// write succeeded; on failure the UI is told so it can restore the
    /// field (never logging the text, R-AND-9).
    ///
    /// # Safety
    /// Must run on the Android main UI thread while `state` is live.
    unsafe fn write_pending_clipboard(state: &AppState) -> bool {
        let pending = match state.pending_clipboard_write.lock() {
            Ok(mut queue) => queue.pop_front(),
            Err(_) => {
                log_error("clipboard write failed: stage=queue_lock_poisoned");
                // The sequence id is inside the poisoned lock; the UI still
                // gets a fixed error notice (seq 0 matches no pending write).
                state.send(Command::Input(InputEvent::ClipboardWriteFailed(0)));
                return false;
            }
        };
        let Some((seq, text)) = pending else {
            return true;
        };
        let act = state.act;
        let env = if act.is_null() {
            std::ptr::null_mut()
        } else {
            // SAFETY: caller guarantees `act` is the live activity on this thread.
            unsafe { (*act).env }
        };
        let mut clipboard = MainThreadClipboard {
            env,
            activity: state.activity_global,
        };
        if clipboard.write_clipboard(&text) {
            state.send(Command::Input(InputEvent::ClipboardWriteSucceeded(seq)));
            true
        } else {
            log_error("clipboard write failed: stage=set_primary_clip");
            state.send(Command::Input(InputEvent::ClipboardWriteFailed(seq)));
            false
        }
    }

    fn wake_pipe(write_fd: c_int) {
        if write_fd < 0 {
            return;
        }
        let byte = [1u8; 1];
        // SAFETY: wake_write is the write end of our O_NONBLOCK pipe.
        unsafe {
            write(write_fd, byte.as_ptr() as *const c_void, 1);
        }
    }

    fn log_info(message: &str) {
        log_line(ANDROID_LOG_INFO, message);
    }

    fn log_error(message: &str) {
        log_line(ANDROID_LOG_ERROR, message);
    }

    fn log_line(priority: c_int, message: &str) {
        let tag = CString::new("spotifast").unwrap_or_default();
        let text = CString::new(message).unwrap_or_default();
        // SAFETY: both CStrings outlive the call.
        unsafe {
            __android_log_write(priority, tag.as_ptr(), text.as_ptr());
        }
    }

    fn cstr_to_path(ptr: *const c_char) -> Option<PathBuf> {
        if ptr.is_null() {
            return None;
        }
        // SAFETY: NDK paths are NUL-terminated strings owned by the framework.
        let text = unsafe { std::ffi::CStr::from_ptr(ptr) }.to_string_lossy();
        if text.is_empty() {
            None
        } else {
            Some(PathBuf::from(text.into_owned()))
        }
    }

    /// # Safety
    /// `act` must be the framework-provided `ANativeActivity` (or null).
    pub unsafe fn on_create(act: *mut ANativeActivity, _saved: *mut c_void, _saved_len: usize) {
        // SAFETY: act validity is the caller's (framework) contract.
        unsafe {
            if act.is_null() {
                return;
            }
            let callbacks = (*act).callbacks;
            if !callbacks.is_null() {
                (*callbacks).on_start = Some(cb_on_start);
                (*callbacks).on_resume = Some(cb_on_resume);
                (*callbacks).on_save_instance_state = Some(cb_on_save_instance_state);
                (*callbacks).on_pause = Some(cb_on_pause);
                (*callbacks).on_stop = Some(cb_on_stop);
                (*callbacks).on_destroy = Some(cb_on_destroy);
                (*callbacks).on_window_focus_changed = Some(cb_on_window_focus_changed);
                (*callbacks).on_native_window_created = Some(cb_on_native_window_created);
                (*callbacks).on_native_window_resized = Some(cb_on_native_window_resized);
                (*callbacks).on_native_window_redraw_needed =
                    Some(cb_on_native_window_redraw_needed);
                (*callbacks).on_native_window_destroyed = Some(cb_on_native_window_destroyed);
                (*callbacks).on_input_queue_created = Some(cb_on_input_queue_created);
                (*callbacks).on_input_queue_destroyed = Some(cb_on_input_queue_destroyed);
                (*callbacks).on_content_rect_changed = Some(cb_on_content_rect_changed);
                (*callbacks).on_configuration_changed = Some(cb_on_configuration_changed);
                (*callbacks).on_low_memory = Some(cb_on_low_memory);
            }

            let api_level = (*act).sdk_version;
            let env = (*act).env;
            let activity_global = if env.is_null() {
                log_error(
                    "on_create: ANativeActivity.env is null; activity global ref unavailable",
                );
                std::ptr::null_mut()
            } else {
                let gref = jni_helpers::new_global_ref(env, (*act).clazz);
                if gref.is_null() {
                    log_error("on_create: NewGlobalRef(activity) returned null");
                }
                gref
            };
            // Never log the raw URI: it carries the OAuth code and state.
            let launch_intent = if env.is_null() {
                CallbackIntent::Unrelated
            } else {
                match jni_helpers::get_activity_intent_data_uri(env, (*act).clazz) {
                    Some(uri) => classify_callback_intent(&uri),
                    None => CallbackIntent::Unrelated,
                }
            };
            if matches!(
                &launch_intent,
                CallbackIntent::Accepted(_) | CallbackIntent::Rejected
            ) {
                log_info("received spotifast://callback intent");
            }
            let cache_dir =
                cstr_to_path((*act).internal_data_path).unwrap_or_else(|| PathBuf::from("."));

            let mut fds: [c_int; 2] = [-1, -1];
            if pipe2(fds.as_mut_ptr(), O_NONBLOCK | O_CLOEXEC) != 0 {
                log_error("pipe2 failed; event thread will poll on timeout only");
                fds = [-1, -1];
            }
            let mut ime_fds: [c_int; 2] = [-1, -1];
            if pipe2(ime_fds.as_mut_ptr(), O_NONBLOCK | O_CLOEXEC) != 0 {
                log_error("ime pipe2 failed; falling back to ANativeActivity IME calls");
                ime_fds = [-1, -1];
            }

            let (tx, rx) = channel::<Command>();
            match launch_intent {
                CallbackIntent::Accepted(uri) => {
                    if let Err(err) = tx.send(Command::DeepLink(uri)) {
                        log_error(&format!("failed to queue launch intent: {err}"));
                    }
                }
                CallbackIntent::Rejected => {
                    if let Err(err) = tx.send(Command::CallbackRejected) {
                        log_error(&format!("failed to queue rejected intent: {err}"));
                    }
                }
                CallbackIntent::Unrelated => {}
            }
            // Main-thread insets poll; may be None pre-layout and is retried
            // on resume/resize/content-rect/config callbacks.
            if let Some(insets) = read_insets_dp(act, (*act).clazz) {
                if let Err(err) = tx.send(Command::Insets(insets)) {
                    log_error(&format!("failed to queue window insets: {err}"));
                }
            }
            let shared = Arc::new(Mutex::new(SharedInner { window: 0 }));
            let pending_browser_urls = Arc::new(Mutex::new(PendingBrowserQueue::default()));
            let pending_clipboard_write: Arc<Mutex<VecDeque<(u64, String)>>> =
                Arc::new(Mutex::new(VecDeque::new()));
            let vm = (*act).vm;
            let activity_global_copy = activity_global;
            let state = Box::new(AppState {
                act,
                activity_global,
                wake_write: fds[1],
                wake_read: fds[0],
                ime_write: ime_fds[1],
                ime_read: ime_fds[0],
                ime_slot: std::ptr::null_mut(),
                pending_browser_urls: Arc::clone(&pending_browser_urls),
                pending_clipboard_write: Arc::clone(&pending_clipboard_write),
                cmd_tx: tx,
                thread: None,
                input_queue: std::ptr::null_mut(),
                active_pointer: AtomicI32::new(-1),
            });

            // SAFETY: `event_loop` never reads `(*act).instance`, main-thread
            // lifecycle callbacks cannot run until `on_create` returns, and
            // `cb_on_destroy` clears the IME slot, removes the main-looper fd,
            // joins the event thread, nulls `(*act).instance`, and reclaims
            // the box via `Box::from_raw` exactly once.
            let raw_state = Box::into_raw(state);
            (*act).instance = raw_state.cast::<c_void>();
            // The slot is leaked on purpose (see `ImeCallbackSlot`): the looper
            // may dispatch the callback once more after `ALooper_removeFd`.
            let ime_slot = Box::into_raw(Box::new(ImeCallbackSlot {
                state: AtomicPtr::new(raw_state),
            }));
            (*raw_state).ime_slot = ime_slot;
            let mut ime_write = ime_fds[1];
            if ime_fds[0] >= 0 {
                let main_looper = ALooper_forThread();
                let added = if main_looper.is_null() {
                    -1
                } else {
                    ALooper_addFd(
                        main_looper,
                        ime_fds[0],
                        IDENT_IME,
                        ALOOPER_EVENT_INPUT,
                        Some(ime_callback),
                        ime_slot.cast::<c_void>(),
                    )
                };
                if added != 1 {
                    // Without a registered fd the pipe would never be drained:
                    // fall back to ANativeActivity IME / event-thread browser open.
                    log_error("main-looper pipe fd registration failed; disabling pipe");
                    close(ime_fds[0]);
                    close(ime_fds[1]);
                    (*raw_state).ime_read = -1;
                    (*raw_state).ime_write = -1;
                    ime_write = -1;
                }
            }

            let args = EventArgs {
                act: act as usize,
                vm: vm as usize,
                activity_global: activity_global_copy as usize,
                api_level,
                cache_dir,
                wake_read: fds[0],
                ime_write,
                pending_browser_urls,
                pending_clipboard_write,
                rx,
                shared,
            };
            match std::thread::Builder::new()
                .name("spotifast-event".to_string())
                .spawn(move || event_loop(args))
            {
                Ok(handle) => (*raw_state).thread = Some(handle),
                Err(e) => log_error(&format!("failed to spawn event thread: {e}")),
            }
            log_info("ANativeActivity_onCreate complete");
        }
    }

    /// # Safety
    /// `act.instance` must point at our `AppState` (set in `on_create`).
    unsafe fn state_from<'a>(act: *mut ANativeActivity) -> Option<&'a mut AppState> {
        if act.is_null() {
            return None;
        }
        // SAFETY: instance validity is the caller's contract (framework
        // passes back the act we registered in on_create).
        unsafe {
            let instance = (*act).instance;
            if instance.is_null() {
                None
            } else {
                Some(&mut *(instance as *mut AppState))
            }
        }
    }

    unsafe extern "C" fn cb_on_start(_act: *mut ANativeActivity) {
        log_info("onStart");
    }

    unsafe extern "C" fn cb_on_resume(act: *mut ANativeActivity) {
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                send_insets_query(act, state);
                state.send(Command::Resume);
            }
        }
    }

    unsafe extern "C" fn cb_on_save_instance_state(
        _act: *mut ANativeActivity,
        out_size: *mut usize,
    ) -> *mut c_void {
        if !out_size.is_null() {
            // SAFETY: out_size is a valid framework-provided pointer.
            unsafe {
                *out_size = 0;
            }
        }
        std::ptr::null_mut()
    }

    unsafe extern "C" fn cb_on_pause(act: *mut ANativeActivity) {
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                state.send(Command::Pause);
            }
        }
    }

    unsafe extern "C" fn cb_on_stop(act: *mut ANativeActivity) {
        log_info("onStop");
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                state.send(Command::Pause);
            }
        }
    }

    unsafe extern "C" fn cb_on_destroy(act: *mut ANativeActivity) {
        // SAFETY: act is framework-provided; instance is the Box::into_raw
        // allocation from on_create, reclaimed exactly once below.
        unsafe {
            if act.is_null() {
                return;
            }
            let raw = (*act).instance as *mut AppState;
            if raw.is_null() {
                return;
            }
            // Null the FFI slot first: no later callback may observe the
            // allocation we are about to reclaim.
            (*act).instance = std::ptr::null_mut();
            // SAFETY: raw came from Box::into_raw in on_create and the slot
            // is nulled above, so this is the single reclaim.
            let mut state = Box::from_raw(raw);
            state.send(Command::Destroy);
            if let Some(handle) = state.thread.take() {
                let _ = handle.join();
            }
            let env = (*act).env;
            if !env.is_null() {
                jni_helpers::delete_global_ref(env, state.activity_global);
            }
            // Event thread has exited: detach the main-thread IME fd before
            // closing pipes and dropping `state`. Never release the borrowed
            // main looper (R-AND-4).
            if !state.ime_slot.is_null() {
                // SAFETY: the slot is leaked in on_create and outlives
                // AppState; clearing it first makes a final looper dispatch
                // (see android/looper.h) observe no target. The slot itself is
                // never freed.
                (*state.ime_slot)
                    .state
                    .store(std::ptr::null_mut(), Ordering::Release);
            }
            if state.ime_read >= 0 {
                let main_looper = ALooper_forThread();
                if !main_looper.is_null() {
                    ALooper_removeFd(main_looper, state.ime_read);
                }
                close(state.ime_read);
            }
            if state.ime_write >= 0 {
                close(state.ime_write);
            }
            if state.wake_read >= 0 {
                close(state.wake_read);
            }
            if state.wake_write >= 0 {
                close(state.wake_write);
            }
            drop(state);
            log_info("onDestroy complete");
        }
    }

    unsafe extern "C" fn cb_on_window_focus_changed(act: *mut ANativeActivity, has_focus: c_int) {
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                // Focus changes accompany IME show/hide (dialog, task switch,
                // keyboard dismissal), so re-query the insets in both
                // directions: a stale keyboard inset must never survive.
                send_insets_query(act, state);
                if has_focus != 0 {
                    state.send(Command::RedrawNeeded);
                }
            }
        }
    }

    unsafe extern "C" fn cb_on_native_window_created(
        act: *mut ANativeActivity,
        window: *mut ANativeWindow,
    ) {
        // SAFETY: act/window are framework-provided. The window reference is
        // acquired by the event thread when it binds the surface, so the
        // callback only forwards the pointer.
        unsafe {
            if let Some(state) = state_from(act) {
                state.send(Command::WindowCreated(window as usize));
            }
        }
    }

    unsafe extern "C" fn cb_on_native_window_resized(
        act: *mut ANativeActivity,
        window: *mut ANativeWindow,
    ) {
        // SAFETY: act/window are framework-provided.
        unsafe {
            if let Some(state) = state_from(act) {
                // Retry point: root insets may only exist after layout.
                send_insets_query(act, state);
                state.send(Command::WindowResized(window as usize));
            }
        }
    }

    unsafe extern "C" fn cb_on_native_window_redraw_needed(
        act: *mut ANativeActivity,
        _window: *mut ANativeWindow,
    ) {
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                state.send(Command::RedrawNeeded);
            }
        }
    }

    unsafe extern "C" fn cb_on_native_window_destroyed(
        act: *mut ANativeActivity,
        _window: *mut ANativeWindow,
    ) {
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                state.send(Command::WindowDestroyed);
            }
        }
    }

    unsafe extern "C" fn cb_on_input_queue_created(
        act: *mut ANativeActivity,
        queue: *mut AInputQueue,
    ) {
        // SAFETY: act/queue are framework-provided; the main thread owns a
        // looper, and input_callback runs on that same thread.
        unsafe {
            if queue.is_null() {
                return;
            }
            let Some(state) = state_from(act) else {
                return;
            };
            state.input_queue = queue;
            let looper = ALooper_forThread();
            if looper.is_null() {
                return;
            }
            let data = state as *mut AppState as *mut c_void;
            AInputQueue_attachLooper(queue, looper, IDENT_INPUT, Some(input_callback), data);
        }
    }

    unsafe extern "C" fn cb_on_input_queue_destroyed(
        act: *mut ANativeActivity,
        queue: *mut AInputQueue,
    ) {
        // SAFETY: act/queue are framework-provided; detach runs on the same
        // main thread that would invoke input_callback.
        unsafe {
            if !queue.is_null() {
                AInputQueue_detachLooper(queue);
            }
            if let Some(state) = state_from(act) {
                if state.input_queue == queue {
                    state.input_queue = std::ptr::null_mut();
                }
            }
        }
    }

    unsafe extern "C" fn cb_on_content_rect_changed(act: *mut ANativeActivity, rect: *const ARect) {
        if !rect.is_null() {
            // SAFETY: rect is a valid framework-provided pointer.
            let rect = unsafe { &*rect };
            log_info(&format!(
                "onContentRectChanged: ({},{})-({},{})",
                rect.left, rect.top, rect.right, rect.bottom
            ));
        }
        // Geometry changed: retry the insets poll (may have been null
        // pre-layout) on this main-thread callback.
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                send_insets_query(act, state);
            }
        }
    }

    unsafe extern "C" fn cb_on_configuration_changed(act: *mut ANativeActivity) {
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                // Rotation/density change: refresh insets here (main
                // thread) and let the event thread re-query density and
                // resize with the new dpi + a redraw.
                send_insets_query(act, state);
                state.send(Command::ConfigChanged);
            }
        }
    }

    unsafe extern "C" fn cb_on_low_memory(act: *mut ANativeActivity) {
        log_info("onLowMemory");
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                state.send(Command::RedrawNeeded);
            }
        }
    }

    /// ALooper callback on the MAIN UI thread for soft-keyboard and
    /// browser-open requests sent from the event thread via `ime_pipe`. Runs
    /// `WindowInsetsController` / `InputMethodManager` and
    /// `Activity.startActivity(Intent.ACTION_VIEW)` strictly on the UI thread
    /// (zero Java, zero DEX).
    unsafe extern "C" fn ime_callback(fd: c_int, _events: c_int, data: *mut c_void) -> c_int {
        if fd < 0 || data.is_null() {
            return 0;
        }
        // SAFETY: data is the leaked ImeCallbackSlot from on_create; it
        // outlives AppState. The target is cleared on this same thread before
        // teardown, so a non-null load is a live AppState.
        let state = unsafe {
            let slot = &*(data as *const ImeCallbackSlot);
            slot.state.load(Ordering::Acquire)
        };
        if state.is_null() {
            return 1;
        }
        let mut latest: Option<bool> = None;
        let mut drain_browser = false;
        let mut query_insets = false;
        // Clipboard commands (write/paste) keep their exact arrival order.
        let mut clipboard_cmds: Vec<u8> = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: buf is valid and the fd is O_NONBLOCK; it is still open
            // because teardown clears the slot before closing it.
            let n = unsafe { read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            let chunk = &buf[..n as usize];
            if let Some(request) = coalesce_ime_bytes(chunk) {
                latest = Some(request);
            }
            if chunk.contains(&IME_CMD_OPEN_BROWSER) {
                drain_browser = true;
            }
            if chunk.contains(&IME_CMD_INSETS) {
                query_insets = true;
            }
            clipboard_cmds.extend(
                chunk
                    .iter()
                    .copied()
                    .filter(|&byte| byte == IME_CMD_PASTE || byte == IME_CMD_WRITE_CLIPBOARD),
            );
        }
        if drain_browser {
            // SAFETY: `state` was loaded non-null above on the main thread and
            // cb_on_destroy clears the slot before dropping AppState.
            unsafe {
                let state = &*state;
                let mut queue = match state.pending_browser_urls.lock() {
                    Ok(queue) => queue,
                    Err(poisoned) => {
                        // The queue survives a panicking holder; recovering it
                        // keeps each failed launch tied to its own URL instead
                        // of a blind cancellation of the current attempt.
                        log_error("open_browser failed: stage=queue_lock_poisoned");
                        poisoned.into_inner()
                    }
                };
                let urls: Vec<String> = queue.urls.drain(..).map(|(_, url)| url).collect();
                drop(queue);
                let act = state.act;
                let env = if act.is_null() {
                    std::ptr::null_mut()
                } else {
                    (*act).env
                };
                for url in urls {
                    match jni_helpers::open_browser(env, state.activity_global, &url) {
                        Ok(()) => {}
                        Err(failure) => {
                            // Log stage + exception class only; never the URL (R-SEC-4).
                            log_error(&format!("open_browser failed: {failure}"));
                            state.send(Command::Input(InputEvent::BrowserOpenFailed(
                                AuthorizeUrl::new(url),
                            )));
                        }
                    }
                }
            }
        }
        if let Some(show) = latest {
            // SAFETY: `state` was loaded non-null above on the main thread and
            // cb_on_destroy clears the slot before dropping AppState.
            unsafe {
                let state = &*state;
                let act = state.act;
                if !act.is_null() {
                    let env = (*act).env;
                    let ok = if !env.is_null() {
                        jni_helpers::set_soft_keyboard_visible_jni(
                            env,
                            state.activity_global,
                            (*act).sdk_version,
                            show,
                        )
                    } else {
                        false
                    };
                    if !ok {
                        if show {
                            let _ = jni_helpers::show_soft_keyboard(act);
                        } else {
                            let _ = jni_helpers::hide_soft_keyboard(act);
                        }
                    }
                    send_insets_query(act, state);
                }
            }
        }
        if query_insets {
            // Delayed retry from the event loop: the IME animation may have
            // settled since the immediate query above.
            // SAFETY: same contract as the block above.
            unsafe {
                let state = &*state;
                if !state.act.is_null() {
                    send_insets_query(state.act, state);
                }
            }
        }
        // Clipboard write/read commands run in their exact FIFO order: a
        // Copy followed by a Paste in the same drain writes before reading,
        // while a Paste followed by a later Copy reads the old clip first.
        // Repeated paste requests each read once.
        for cmd in clipboard_cmds {
            // SAFETY: `state` was loaded non-null above on the main thread and
            // cb_on_destroy clears the slot before dropping AppState.
            unsafe {
                let state = &*state;
                if cmd == IME_CMD_WRITE_CLIPBOARD {
                    // Explicit Copy/Cut: take the queued text and set it as
                    // the primary clip here. Contents are never logged.
                    write_pending_clipboard(state);
                } else {
                    // Explicit paste gesture: read the clipboard here, on the
                    // main UI thread, and hand the bounded text to the event
                    // thread as one atomic insertion. Contents are never logged.
                    let act = state.act;
                    let env = if act.is_null() {
                        std::ptr::null_mut()
                    } else {
                        (*act).env
                    };
                    let mut clipboard = MainThreadClipboard {
                        env,
                        activity: state.activity_global,
                    };
                    if let Some(input) = resolve_paste(&mut clipboard) {
                        state.send(Command::Input(input));
                    }
                    // Release any input events deferred behind this paste.
                    state.send(Command::PasteResolved);
                }
            }
        }
        1
    }

    /// ALooper callback for the input queue, invoked on the MAIN thread
    /// (the queue is attached to the main looper). Drains every pending
    /// event, converts it, forwards it to the event thread, and finishes
    /// each event. Returns 1 to stay registered.
    unsafe extern "C" fn input_callback(_fd: c_int, _events: c_int, data: *mut c_void) -> c_int {
        if data.is_null() {
            return 0;
        }
        // SAFETY: data is our AppState (installed in cb_on_input_queue_created);
        // both this callback and queue creation/destruction run on the main
        // thread, and the queue is detached before AppState is reclaimed.
        unsafe {
            let state = &*(data as *const AppState);
            let queue = state.input_queue;
            if queue.is_null() {
                return 0;
            }
            loop {
                let mut event: *mut AInputEvent = std::ptr::null_mut();
                let rc = AInputQueue_getEvent(queue, &mut event);
                if rc != 0 || event.is_null() {
                    break;
                }
                let handled = process_input_event(state, event);
                AInputQueue_finishEvent(queue, event, handled);
            }
        }
        1
    }

    /// Converts one `AInputEvent` and forwards it (if any) to the event
    /// thread. Returns the `handled` flag for `finishEvent`.
    ///
    /// # Safety
    /// `event` must be a live event from `state.input_queue` on the main thread.
    unsafe fn process_input_event(state: &AppState, event: *mut AInputEvent) -> c_int {
        // SAFETY: event validity is the caller's contract; accessors below
        // are only called with the matching event type.
        unsafe {
            let event_type = AInputEvent_getType(event);
            match event_type {
                AINPUT_EVENT_TYPE_KEY => {
                    let action = AKeyEvent_getAction(event);
                    let keycode = AKeyEvent_getKeyCode(event);
                    let meta = AKeyEvent_getMetaState(event);
                    match key_event_to_input(action, keycode, meta) {
                        Some(input) => {
                            // Includes PasteRequest: it travels through the
                            // event-thread FIFO so an earlier Copy/Cut command is
                            // dispatched before the read. With a self-pipe the
                            // clipboard read happens on the main thread; without
                            // one it runs through the serialized fallback below.
                            state.send(Command::Input(input));
                            1
                        }
                        None => 0,
                    }
                }
                AINPUT_EVENT_TYPE_MOTION => {
                    let raw_action = AMotionEvent_getAction(event);
                    let masked = raw_action & AMOTION_EVENT_ACTION_MASK;
                    let time_ms = nanos_to_ms(AMotionEvent_getEventTime(event));
                    if masked == AMOTION_EVENT_ACTION_SCROLL {
                        let vscroll =
                            AMotionEvent_getAxisValue(event, AMOTION_EVENT_AXIS_VSCROLL, 0);
                        return match scroll_delta_to_input(vscroll) {
                            Some(input) => {
                                state.send(Command::Input(input));
                                1
                            }
                            None => 0,
                        };
                    }
                    let count = AMotionEvent_getPointerCount(event);
                    if count == 0 {
                        return 0;
                    }
                    // Pointer IDs of this event in index order: indices are
                    // compacted when a finger lifts, IDs are not.
                    let mut ids = [0i32; MAX_GESTURE_POINTERS];
                    let pointers = count.min(MAX_GESTURE_POINTERS);
                    for (index, id) in ids.iter_mut().enumerate().take(pointers) {
                        *id = AMotionEvent_getPointerId(event, index);
                    }
                    let action_index = ((raw_action & AMOTION_EVENT_ACTION_POINTER_INDEX_MASK)
                        >> AMOTION_EVENT_ACTION_POINTER_INDEX_SHIFT)
                        as usize;
                    let mut active = match state.active_pointer.load(Ordering::Relaxed) {
                        id if id < 0 => None,
                        id => Some(id),
                    };
                    let step =
                        gesture_pointer_index(&mut active, masked, action_index, &ids[..pointers]);
                    state
                        .active_pointer
                        .store(active.unwrap_or(-1), Ordering::Relaxed);
                    let input = match step {
                        GestureStep::Cancel => Some(InputEvent::PointerCancel),
                        GestureStep::Ignore => None,
                        GestureStep::Pointer(index) => {
                            let x = AMotionEvent_getX(event, index);
                            let y = AMotionEvent_getY(event, index);
                            motion_action_to_input(masked, x, y, time_ms)
                        }
                    };
                    match input {
                        Some(input) => {
                            state.send(Command::Input(input));
                            1
                        }
                        None => 0,
                    }
                }
                _ => 0,
            }
        }
    }

    /// Dispatches platform actions returned by `SpotifastApp::handle_input`.
    /// Soft-keyboard and `OpenBrowser` actions marshal onto the main UI thread
    /// through `ime_pipe` when registered (falling back to event-thread
    /// dispatch only if `pipe2`/`ALooper_addFd` failed at `on_create`).
    fn dispatch_actions(
        actions: &[PlatformAction],
        app: &mut SpotifastApp,
        act: *mut ANativeActivity,
        vm: *mut JavaVm,
        activity_global: JObject,
        ime_write: c_int,
        pending_browser_urls: &Arc<Mutex<PendingBrowserQueue>>,
        pending_clipboard_write: &Arc<Mutex<VecDeque<(u64, String)>>>,
    ) -> bool {
        let mut read_dispatch_failed = false;
        let mut ime = PipeImeSeam { act, ime_write };
        let mut browser = PipeBrowserSeam {
            vm,
            activity_global,
            ime_write,
            pending_browser_urls,
        };

        for action in actions {
            if crate::dispatch_ime_action(action, &mut ime) {
                continue;
            }
            if let Some(dispatched) = crate::dispatch_browser_action(action, &mut browser) {
                if !dispatched {
                    // Tell the UI so a pending login is not left waiting for
                    // a browser request that could not be dispatched. The URL
                    // identifies the attempt, so a late failure of an older
                    // one cannot cancel a newer login.
                    if let PlatformAction::OpenBrowser(url) = action {
                        let _ = app.handle_input(InputEvent::BrowserOpenFailed(url.clone()));
                    }
                }
                continue;
            }
            match action {
                PlatformAction::OpenBrowser(_)
                | PlatformAction::ShowSoftKeyboard
                | PlatformAction::HideSoftKeyboard => {}
                PlatformAction::WriteClipboard { text, seq } => {
                    // Explicit Copy/Cut only: hand the text to the main
                    // thread through the shared FIFO + pipe byte (the pipe
                    // itself carries no text). Contents are never logged.
                    let mut dispatched = false;
                    let mut report_failure = false;
                    if ime_write >= 0 {
                        match pending_clipboard_write.lock() {
                            Ok(mut queue) => {
                                if queue.len() >= MAX_PENDING_CLIPBOARD_WRITES {
                                    // Reject this write instead of evicting an
                                    // older payload: its W byte would stay in
                                    // the pipe and desync payloads from commands.
                                    drop(queue);
                                    log_error("clipboard write failed: stage=queue_full");
                                    report_failure = true;
                                } else {
                                    queue.push_back((*seq, text.as_str().to_string()));
                                    drop(queue);
                                    let byte = [IME_CMD_WRITE_CLIPBOARD];
                                    // SAFETY: ime_write is our O_NONBLOCK pipe
                                    // write end, kept open until cb_on_destroy
                                    // joins this thread.
                                    let written = unsafe {
                                        write(ime_write, byte.as_ptr() as *const c_void, 1)
                                    };
                                    if written == 1 {
                                        dispatched = true;
                                    } else {
                                        // Only drop/report when this write is
                                        // still queued: if the main thread
                                        // already took it, that thread owns the
                                        // outcome (and its failure report).
                                        let still_ours = match pending_clipboard_write.lock() {
                                            Ok(mut queue) => {
                                                let before = queue.len();
                                                queue.retain(|(pending_seq, _)| {
                                                    *pending_seq != *seq
                                                });
                                                queue.len() != before
                                            }
                                            Err(_) => true,
                                        };
                                        log_error(
                                            "clipboard write request failed: stage=pipe_write",
                                        );
                                        if still_ours {
                                            report_failure = true;
                                        }
                                    }
                                }
                            }
                            Err(_) => {
                                log_error("clipboard write failed: stage=queue_lock_poisoned");
                                report_failure = true;
                            }
                        }
                    }
                    if !dispatched && ime_write < 0 {
                        // No self-pipe: write from this thread through an
                        // attached JNI env (the PipeBrowserSeam fallback
                        // shape). Still an explicit user action above.
                        // SAFETY: vm/activity_global come from onCreate;
                        // attach is balanced.
                        unsafe {
                            match jni_helpers::attach_current_thread(vm) {
                                None => {
                                    log_error(
                                        "clipboard write failed: stage=attach_current_thread",
                                    );
                                    report_failure = true;
                                }
                                Some(env) => {
                                    let ok = {
                                        let mut clipboard = MainThreadClipboard {
                                            env,
                                            activity: activity_global,
                                        };
                                        crate::dispatch_clipboard_write(action, &mut clipboard)
                                    };
                                    jni_helpers::detach_current_thread(vm);
                                    if ok {
                                        let _ = app.handle_input(
                                            InputEvent::ClipboardWriteSucceeded(*seq),
                                        );
                                    } else {
                                        log_error("clipboard write failed: stage=set_primary_clip");
                                        report_failure = true;
                                    }
                                }
                            }
                        }
                    }
                    if report_failure {
                        // The write definitely did not happen: tell the UI so
                        // it restores the optimistic Copy/Cut instead of
                        // losing the text silently.
                        let _ = app.handle_input(InputEvent::ClipboardWriteFailed(*seq));
                    }
                }
                PlatformAction::ReadClipboard => {
                    if ime_write >= 0 {
                        let byte = [IME_CMD_PASTE];
                        // SAFETY: ime_write is our O_NONBLOCK pipe write end,
                        // kept open until cb_on_destroy joins this thread.
                        let written =
                            unsafe { write(ime_write, byte.as_ptr() as *const c_void, 1) };
                        if written != 1 {
                            log_error("paste request write failed");
                            read_dispatch_failed = true;
                        }
                    } else {
                        // No self-pipe: run the read through the same
                        // serialized event-thread path as the write fallback,
                        // so Copy-before-Paste ordering still holds (R-AND-9).
                        // SAFETY: vm/activity_global come from onCreate; attach
                        // is balanced.
                        unsafe {
                            match jni_helpers::attach_current_thread(vm) {
                                None => {
                                    log_error("paste request failed: stage=attach_current_thread")
                                }
                                Some(env) => {
                                    let input = {
                                        let mut clipboard = MainThreadClipboard {
                                            env,
                                            activity: activity_global,
                                        };
                                        resolve_paste(&mut clipboard)
                                    };
                                    jni_helpers::detach_current_thread(vm);
                                    if let Some(input) = input {
                                        let _ = app.handle_input(input);
                                    }
                                }
                            }
                        }
                    }
                }
                PlatformAction::RequestExit => {
                    // SAFETY: act is the framework activity recorded at onCreate.
                    unsafe {
                        if !act.is_null() {
                            ANativeActivity_finish(act);
                        }
                    }
                }
            }
        }
        read_dispatch_failed
    }

    /// Display density via JNI (`DisplayMetrics.density`), falling back to
    /// a width-derived scale so layout stays phone-proportioned.
    fn query_density(vm: *mut JavaVm, activity_global: JObject, width_px: u32) -> f32 {
        // SAFETY: vm/activity_global come from onCreate; attach is balanced.
        unsafe {
            if let Some(env) = jni_helpers::attach_current_thread(vm) {
                let density = jni_helpers::get_display_density(env, activity_global);
                jni_helpers::detach_current_thread(vm);
                if let Some(density) = density {
                    return density.clamp(0.5, 4.0);
                }
            }
        }
        (width_px as f32 / 405.0).clamp(1.0, 3.0)
    }

    /// Reads the activity's current intent data URI, or `None`.
    ///
    /// The event thread is not a JVM thread: attach around the JNI calls and
    /// detach immediately after.
    fn read_intent_data_uri(vm: *mut JavaVm, activity_global: JObject) -> Option<String> {
        // SAFETY: vm/activity_global come from onCreate; attach is balanced
        // by the detach below.
        unsafe {
            let env = jni_helpers::attach_current_thread(vm)?;
            let uri = jni_helpers::get_activity_intent_data_uri(env, activity_global);
            jni_helpers::detach_current_thread(vm);
            uri
        }
    }

    /// Reads window insets (px) plus density on the MAIN thread and
    /// converts to dp. `env`/`activity` must belong to the calling main
    /// thread (`ANativeActivity.env` is main-thread only). `None` (root
    /// insets not laid out yet, or density unavailable) is a no-op: the
    /// caller retries at the next lifecycle/geometry callback.
    ///
    /// # Safety
    /// `act` must be framework-provided on the main thread.
    unsafe fn read_insets_dp(
        act: *mut ANativeActivity,
        activity: JObject,
    ) -> Option<PlatformInsets> {
        // SAFETY: act/env validity is the framework main-thread contract.
        unsafe {
            if act.is_null() {
                return None;
            }
            let env = (*act).env;
            if env.is_null() {
                return None;
            }
            let px = jni_helpers::get_window_insets(env, activity, (*act).sdk_version)?;
            let density = jni_helpers::get_display_density(env, activity)?.clamp(0.5, 4.0);
            crate::window_insets_to_dp(px, density)
        }
    }

    /// Queries insets on the main thread and forwards them to the event
    /// thread when available.
    ///
    /// # Safety
    /// Same contract as [`read_insets_dp`].
    unsafe fn send_insets_query(act: *mut ANativeActivity, state: &AppState) {
        // SAFETY: see read_insets_dp.
        unsafe {
            if let Some(insets) = read_insets_dp(act, state.activity_global) {
                state.send(Command::Insets(insets));
            }
        }
    }

    fn drain_wake_pipe(read_fd: c_int) {
        if read_fd < 0 {
            return;
        }
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: buf is a valid writable stack buffer; pipe is NONBLOCK.
            let n = unsafe { read(read_fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    /// Makes `shared.window` hold exactly one acquired reference to `window`,
    /// releasing the previous one first. The event thread is the only writer:
    /// framework callbacks only forward the pointer.
    fn track_shared_window(shared: &Arc<Mutex<SharedInner>>, window: usize) {
        if window == 0 {
            return;
        }
        let previous = match shared.lock() {
            Ok(mut inner) => std::mem::replace(&mut inner.window, window),
            Err(_) => return,
        };
        if previous == window {
            return;
        }
        // SAFETY: both pointers came from framework window callbacks; the
        // previous reference (if any) was acquired by this thread.
        unsafe {
            ANativeWindow_acquire(window as *mut ANativeWindow);
            if previous != 0 {
                ANativeWindow_release(previous as *mut ANativeWindow);
            }
        }
    }

    fn release_shared_window(shared: &Arc<Mutex<SharedInner>>) {
        let window = match shared.lock() {
            Ok(mut inner) => {
                let w = inner.window;
                inner.window = 0;
                w
            }
            Err(_) => 0,
        };
        if window != 0 {
            // SAFETY: the reference was acquired by `track_shared_window`
            // on this thread and is released exactly once here.
            unsafe {
                ANativeWindow_release(window as *mut ANativeWindow);
            }
        }
    }

    /// Binds the renderer to `window`: destroys any surface still bound to the
    /// previously tracked window, keeps exactly one `ANativeWindow` reference
    /// in `shared`, recreates the EGL surface on `window` (reusing the kept
    /// context, program and textures) and rebuilds the renderer with a texture
    /// reseed when EGL cannot recover.
    ///
    /// The surface is always recreated: an existing EGL window surface keeps
    /// the buffer geometry it was created with (measured on Pixel 9a), so a
    /// duplicate `WindowCreated` or any `WindowResized` would keep reporting
    /// the stale size. Destroying it before the old window is released also
    /// keeps the native window alive for the surface's whole lifetime (EGL 1.4
    /// requires it).
    fn bind_window(
        shared: &Arc<Mutex<SharedInner>>,
        renderer: &mut Option<EglGlesRenderer>,
        app: &mut SpotifastApp,
        window: usize,
    ) {
        let win = window as *mut ANativeWindow;
        if win.is_null() {
            return;
        }
        if let Some(active) = renderer.as_mut() {
            // SAFETY: the event thread owns the renderer's GL context.
            unsafe { active.destroy_surface() };
        }
        track_shared_window(shared, window);

        if renderer.is_none() {
            // SAFETY: win is a framework window kept alive by the reference
            // just tracked in `shared`.
            match unsafe { EglGlesRenderer::new(win) } {
                Ok(fresh) => {
                    *renderer = Some(fresh);
                    app.reseed_gpu_textures();
                }
                Err(e) => log_error(&format!("EGL renderer creation failed: {e}")),
            }
            return;
        }

        let recreate_failed = match renderer.as_mut() {
            Some(active) => {
                // SAFETY: the event thread owns the renderer's GL context and
                // the window reference tracked above.
                match unsafe { active.recreate_surface(win) } {
                    Ok(()) => false,
                    Err(e) => {
                        log_error(&format!("EGL surface recreation failed: {e}"));
                        true
                    }
                }
            }
            None => false,
        };
        if !recreate_failed {
            return;
        }
        if let Some(mut old) = renderer.take() {
            // SAFETY: the event thread owns the renderer's GL context.
            unsafe { old.teardown() };
        }
        // SAFETY: see the creation above.
        match unsafe { EglGlesRenderer::new(win) } {
            Ok(fresh) => *renderer = Some(fresh),
            Err(e) => {
                log_error(&format!("EGL renderer rebuild failed: {e}"));
                release_shared_window(shared);
            }
        }
        app.reseed_gpu_textures();
    }

    /// Pixel size reported by the window itself, or `None` when there is no
    /// tracked window or it reports a zero dimension.
    fn window_size(window: usize) -> Option<(u32, u32)> {
        if window == 0 {
            return None;
        }
        // SAFETY: `window` is the reference kept alive in `shared`; the
        // getters only read its geometry.
        let (w, h) = unsafe {
            (
                ANativeWindow_getWidth(window as *const ANativeWindow),
                ANativeWindow_getHeight(window as *const ANativeWindow),
            )
        };
        if w > 0 && h > 0 {
            Some((w as u32, h as u32))
        } else {
            None
        }
    }

    /// Resizes the app to the bound surface's pixel size and current display
    /// density. Without a bound surface (window destroyed) this is a no-op.
    fn resize_app_to_surface(
        renderer: &Option<EglGlesRenderer>,
        app: &mut SpotifastApp,
        vm: *mut JavaVm,
        activity_global: JObject,
    ) {
        if let Some(active) = renderer {
            // SAFETY: the event thread owns the renderer's GL context.
            if let Some((w, h)) = unsafe { active.query_size() } {
                let dpi = query_density(vm, activity_global, w);
                app.resize(w, h, dpi);
            }
        }
    }

    /// Dedicated event/render thread body: owns the `SpotifastApp`, the
    /// EGL renderer and the AAudio sink; consumes commands, dispatches
    /// inputs/actions, renders frames, and cleans up on `Destroy`.
    fn event_loop(args: EventArgs) {
        let EventArgs {
            act,
            vm,
            activity_global,
            api_level,
            cache_dir,
            wake_read,
            ime_write,
            pending_browser_urls,
            pending_clipboard_write,
            rx,
            shared,
        } = args;
        let act = act as *mut ANativeActivity;
        let vm = vm as *mut JavaVm;
        let activity_global = activity_global as JObject;

        // SAFETY: all FFI calls in this thread follow the NDK contracts
        // documented at each call site.
        unsafe {
            let looper = ALooper_prepare(ALOOPER_PREPARE_ALLOW_NON_CALLBACKS);
            if !looper.is_null() && wake_read >= 0 {
                ALooper_addFd(
                    looper,
                    wake_read,
                    IDENT_WAKE,
                    ALOOPER_EVENT_INPUT,
                    None,
                    std::ptr::null_mut(),
                );
            }

            let mut app = SpotifastApp::new(cache_dir);
            let mut renderer: Option<EglGlesRenderer> = None;
            let mut sink = AAudioSink::new(app.audio_engine(), api_level);
            if let Err(e) = sink.open() {
                log_error(&format!("AAudio sink unavailable: {e}"));
            }

            let mut paused = false;
            let mut destroyed = false;
            let mut force_frame = false;
            let mut context_lost = false;
            let mut last_tick = Instant::now();
            let mut deep_links = DeepLinkDedup::default();
            // Delayed inset re-queries after an IME show/hide request: the
            // inset values animate, so the immediate query can still observe
            // the old height. The deadlines are served by this loop (which
            // polls every `POLL_TIMEOUT_MS`) by poking the main-thread pipe.
            let mut insets_retry: Vec<Instant> = Vec::new();
            // Safety net for a system-initiated IME hide that delivers no
            // callback: re-query once per second while the IME was visible.
            let mut ime_watch = ImeInsetWatch::new();
            // Long-press paste: timing of the current press (the app owns the
            // pointer state, this loop owns the clock).
            let mut press_since: Option<Instant> = None;
            let mut press_handled = false;
            // Input events that arrived after a paste request but before its
            // asynchronous clipboard read resolved: they run in order after the
            // paste result instead of overtaking it (e.g. Enter unfocusing the
            // field before PasteText arrives).
            let mut paste_gate = PasteInputGate::default();

            while !destroyed {
                let now = Instant::now();
                if ime_write >= 0 && !insets_retry.is_empty() {
                    insets_retry.retain_mut(|deadline| {
                        if *deadline > now {
                            return true;
                        }
                        let byte = [IME_CMD_INSETS];
                        // SAFETY: ime_write is our O_NONBLOCK pipe write end,
                        // kept open until cb_on_destroy joins this thread.
                        let written = write(ime_write, byte.as_ptr() as *const c_void, 1);
                        if written != 1 {
                            // A congested pipe must not silently drop the
                            // post-animation re-query: retry shortly.
                            log_error("IME inset retry write failed");
                            *deadline = now + Duration::from_millis(120);
                            return true;
                        }
                        false
                    });
                }
                if !paused && ime_write >= 0 && ime_watch.poll_due(now) {
                    let byte = [IME_CMD_INSETS];
                    // SAFETY: see the retry write above.
                    let written = write(ime_write, byte.as_ptr() as *const c_void, 1);
                    if written != 1 {
                        log_error("IME inset poll write failed");
                    }
                }
                if let Err(e) = sink.reopen_if_disconnected() {
                    log_error(&format!("AAudio reopen failed: {e}"));
                }

                let mut actions: Vec<PlatformAction> = Vec::new();
                let mut commands: Vec<Command> = Vec::new();
                while let Ok(command) = rx.try_recv() {
                    commands.push(command);
                }
                if !paste_gate.is_pending() && paste_gate.has_deferred() {
                    // A read dispatch failure released the gate: replay the
                    // deferred input in FIFO order before newer commands.
                    let deferred: Vec<Command> = paste_gate
                        .take_deferred()
                        .into_iter()
                        .map(Command::Input)
                        .collect();
                    commands.splice(0..0, deferred);
                }
                for command in commands {
                    match command {
                        Command::WindowCreated(window) | Command::WindowResized(window) => {
                            force_frame = true;
                            // A created or resized window invalidates the
                            // bound surface's buffer geometry: destroy and
                            // recreate the surface on it (the EGL context,
                            // program and textures survive), then lay the
                            // app out for the freshly queried size.
                            bind_window(&shared, &mut renderer, &mut app, window);
                            resize_app_to_surface(&renderer, &mut app, vm, activity_global);
                        }
                        Command::RedrawNeeded => {
                            force_frame = true;
                        }
                        Command::Insets(insets) => {
                            app.set_insets(insets.stable);
                            app.set_ime_inset(insets.ime_bottom);
                            ime_watch.observe(insets.ime_bottom, Instant::now());
                            force_frame = true;
                        }
                        Command::ConfigChanged => {
                            force_frame = true;
                            // Rotation may deliver the configuration change
                            // before (or without) a window-resize callback.
                            // The bound surface keeps its original buffer
                            // geometry, so recreate it when the window
                            // already reports a different size; a pure
                            // density change leaves the sizes equal and only
                            // re-runs layout.
                            let window = shared.lock().map(|inner| inner.window).unwrap_or(0);
                            let surface = renderer.as_ref().and_then(|active| active.query_size());
                            let window_px = window_size(window);
                            if window_px.is_some() && window_px != surface {
                                bind_window(&shared, &mut renderer, &mut app, window);
                            }
                            resize_app_to_surface(&renderer, &mut app, vm, activity_global);
                        }
                        Command::WindowDestroyed => {
                            // Keep the renderer (and its GL context, program,
                            // textures) across window destruction: only the
                            // surface belongs to the window.
                            if let Some(active) = &mut renderer {
                                active.destroy_surface();
                            }
                            release_shared_window(&shared);
                        }
                        Command::Pause => {
                            paused = true;
                            let _ = sink.pause_stream();
                        }
                        Command::Resume => {
                            paused = false;
                            force_frame = true;
                            if let Err(e) = sink.start_stream() {
                                log_error(&format!("AAudio start on resume failed: {e}"));
                            }
                            // A callback intent arriving while the app runs
                            // (standard launch mode) is only visible here.
                            match read_intent_data_uri(vm, activity_global)
                                .map(|uri| classify_callback_intent(&uri))
                            {
                                Some(CallbackIntent::Accepted(uri)) if deep_links.accept(&uri) => {
                                    discard_pending_browser_urls(&pending_browser_urls);
                                    retire_buffered_browser_actions(&mut actions);
                                    actions.extend(app.handle_input(InputEvent::DeepLink(uri)));
                                }
                                Some(CallbackIntent::Rejected) if deep_links.accept_rejection() => {
                                    actions.extend(
                                        app.handle_input(InputEvent::LoginCallbackRejected),
                                    );
                                }
                                _ => {}
                            }
                            // The activity underneath a callback instance must
                            // pick up the persisted login on return.
                            app.on_resume();
                            // A session change invalidates input queued behind
                            // an in-flight paste: never replay it into the
                            // newly adopted session, and cancel any gesture
                            // whose deferred release is being discarded.
                            let _ = app.handle_input(InputEvent::PointerCancel);
                            press_since = None;
                            press_handled = false;
                            paste_gate.clear();
                            actions
                                .retain(|action| !matches!(action, PlatformAction::ReadClipboard));
                        }
                        Command::Destroy => {
                            destroyed = true;
                        }
                        Command::Input(event) => {
                            if matches!(&event, InputEvent::PasteText(_))
                                && paste_gate.consume_retired_text()
                            {
                                // Result of a read retired by a session change:
                                // drop it instead of inserting into the new session.
                                continue;
                            }
                            if paste_gate.should_defer(&event) {
                                paste_gate.defer(event);
                                continue;
                            }
                            let read_failed = deliver_input_command(
                                &mut app,
                                event,
                                &mut actions,
                                &mut press_since,
                                &mut press_handled,
                                now,
                                &mut paste_gate,
                                ime_write,
                                |app, batch| {
                                    dispatch_actions(
                                        batch,
                                        app,
                                        act,
                                        vm,
                                        activity_global,
                                        ime_write,
                                        &pending_browser_urls,
                                        &pending_clipboard_write,
                                    )
                                },
                            );
                            if read_failed {
                                paste_gate.on_read_dispatch_failed();
                            }
                        }
                        Command::PasteResolved => {
                            if paste_gate.consume_retired_resolution() {
                                // Completion of a retired read: must not
                                // release a newer read's gate. Its deferred
                                // input stays queued behind the newer read.
                                continue;
                            }
                            paste_gate.on_paste_resolved();
                            // Run only the events that arrived before/behind this
                            // paste, stopping again at the next paste request.
                            while let Some(event) = paste_gate.pop_deferred() {
                                let read_requested = deliver_input_event(
                                    &mut app,
                                    event,
                                    &mut actions,
                                    &mut press_since,
                                    &mut press_handled,
                                    now,
                                );
                                if read_requested && ime_write >= 0 {
                                    paste_gate.note_read_requested();
                                    break;
                                }
                            }
                        }
                        Command::DeepLink(uri) => {
                            if deep_links.accept(&uri) {
                                discard_pending_browser_urls(&pending_browser_urls);
                                retire_buffered_browser_actions(&mut actions);
                                let _ = app.handle_input(InputEvent::PointerCancel);
                                press_since = None;
                                press_handled = false;
                                paste_gate.clear();
                                actions.retain(|action| {
                                    !matches!(action, PlatformAction::ReadClipboard)
                                });
                                actions.extend(app.handle_input(InputEvent::DeepLink(uri)));
                            }
                        }
                        Command::CallbackRejected => {
                            if deep_links.accept_rejection() {
                                let _ = app.handle_input(InputEvent::PointerCancel);
                                press_since = None;
                                press_handled = false;
                                paste_gate.clear();
                                actions.retain(|action| {
                                    !matches!(action, PlatformAction::ReadClipboard)
                                });
                                actions.extend(app.handle_input(InputEvent::LoginCallbackRejected));
                            }
                        }
                    }
                }

                // Long-press gesture (R-AND-9): a still press on a text field
                // held past the threshold pastes (empty/at-end) or selects
                // the word under the press, exactly once.
                if app.long_press_ready() {
                    let start = *press_since.get_or_insert(now);
                    // Skip while a clipboard read is in flight: selecting now
                    // would let the pending paste replace the fresh selection.
                    // `press_since` is kept, so a still-held press stays due and
                    // the gesture runs once the paste resolves.
                    if !paste_gate.is_pending()
                        && !press_handled
                        && now.duration_since(start) >= Duration::from_millis(LONG_PRESS_PASTE_MS)
                    {
                        press_handled = true;
                        actions.extend(app.long_press_gesture());
                    }
                } else {
                    press_since = None;
                    press_handled = false;
                }

                if ime_write >= 0
                    && actions
                        .iter()
                        .any(|action| matches!(action, PlatformAction::ReadClipboard))
                {
                    // A clipboard read is in flight: keep later input behind it.
                    paste_gate.note_read_requested();
                }

                if !actions.is_empty() {
                    let read_dispatch_failed = dispatch_actions(
                        &actions,
                        &mut app,
                        act,
                        vm,
                        activity_global,
                        ime_write,
                        &pending_browser_urls,
                        &pending_clipboard_write,
                    );
                    if read_dispatch_failed {
                        // The read never reached the main thread, so no
                        // PasteResolved will come: release deferred input now.
                        paste_gate.on_read_dispatch_failed();
                    }
                    // An IME show/hide animates its inset: query once now
                    // (the pipe callback does that) and once after the
                    // animation would have settled.
                    if ime_write >= 0
                        && actions.iter().any(|action| {
                            matches!(
                                action,
                                PlatformAction::ShowSoftKeyboard | PlatformAction::HideSoftKeyboard
                            )
                        })
                    {
                        insets_retry = IME_INSETS_RETRY_DELAYS_MS
                            .iter()
                            .map(|ms| Instant::now() + Duration::from_millis(*ms))
                            .collect();
                    }
                }

                if !destroyed && !paused {
                    if let Some(active) = &mut renderer {
                        // GL calls need a current surface: keep the app-side
                        // uploads pending until a window surface is bound again.
                        let has_surface = active.has_surface();
                        let mut has_uploads = false;
                        if has_surface {
                            let uploads = app.take_pending_texture_uploads();
                            has_uploads = !uploads.is_empty();
                            if has_uploads {
                                active.upload_textures(&uploads);
                            }
                        }
                        let dt = last_tick.elapsed().as_secs_f32();
                        let (draw_list, needs_redraw) = app.tick_and_build_frame(dt);
                        if has_surface && (needs_redraw || has_uploads || force_frame) {
                            match active.render_frame(draw_list) {
                                // Only a presented frame satisfies the request:
                                // keep force_frame when nothing was drawn.
                                FrameOutcome::Drawn => force_frame = false,
                                FrameOutcome::Skipped => {}
                                FrameOutcome::ContextLost => context_lost = true,
                            }
                        }
                        // Actions produced outside `handle_input` (login or
                        // resume focus resets) are dispatched like input ones.
                        let pending = app.take_platform_actions();
                        if !pending.is_empty() {
                            let _ = dispatch_actions(
                                &pending,
                                &mut app,
                                act,
                                vm,
                                activity_global,
                                ime_write,
                                &pending_browser_urls,
                                &pending_clipboard_write,
                            );
                            if ime_write >= 0
                                && pending.iter().any(|action| {
                                    matches!(
                                        action,
                                        PlatformAction::ShowSoftKeyboard
                                            | PlatformAction::HideSoftKeyboard
                                    )
                                })
                            {
                                insets_retry = IME_INSETS_RETRY_DELAYS_MS
                                    .iter()
                                    .map(|ms| Instant::now() + Duration::from_millis(*ms))
                                    .collect();
                            }
                        }
                    }
                }
                if context_lost {
                    context_lost = false;
                    log_error("EGL context lost; rebuilding renderer");
                    if let Some(mut old) = renderer.take() {
                        old.teardown();
                    }
                    let window = shared.lock().map(|inner| inner.window).unwrap_or(0);
                    if window != 0 {
                        match EglGlesRenderer::new(window as *mut ANativeWindow) {
                            Ok(fresh) => {
                                renderer = Some(fresh);
                                force_frame = true;
                            }
                            Err(e) => {
                                log_error(&format!("EGL renderer rebuild failed: {e}"));
                                release_shared_window(&shared);
                            }
                        }
                    }
                    app.reseed_gpu_textures();
                }
                last_tick = Instant::now();

                if looper.is_null() {
                    std::thread::sleep(Duration::from_millis(POLL_TIMEOUT_MS as u64));
                } else {
                    let mut fd: c_int = -1;
                    let mut events: c_int = 0;
                    let mut data: *mut c_void = std::ptr::null_mut();
                    let rc = ALooper_pollOnce(POLL_TIMEOUT_MS, &mut fd, &mut events, &mut data);
                    if rc == IDENT_WAKE || (rc >= 0 && fd == wake_read) {
                        drain_wake_pipe(wake_read);
                    }
                }
            }

            if let Some(mut active) = renderer.take() {
                active.teardown();
            }
            sink.close();
            release_shared_window(&shared);
            if !looper.is_null() && wake_read >= 0 {
                ALooper_removeFd(looper, wake_read);
            }
            // The looper from ALooper_prepare is owned by this thread and
            // released by its thread-locals at exit; ALooper_release without
            // a matching ALooper_acquire would over-release it (decStrong
            // aborts at thread exit).
            log_info("event thread exited");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::{
        AKEYCODE_A, AKEYCODE_BACK, AKEYCODE_C, AKEYCODE_DEL, AKEYCODE_DPAD_LEFT,
        AKEYCODE_DPAD_RIGHT, AKEYCODE_ENTER, AKEYCODE_FORWARD_DEL, AKEYCODE_MOVE_END,
        AKEYCODE_MOVE_HOME, AKEYCODE_PASTE, AKEYCODE_SPACE, AKEYCODE_V, AKEYCODE_X,
        AKEY_EVENT_ACTION_DOWN, AKEY_EVENT_ACTION_MULTIPLE, AKEY_EVENT_ACTION_UP, AMETA_CTRL_ON,
        AMETA_SHIFT_ON, AMOTION_EVENT_ACTION_CANCEL, AMOTION_EVENT_ACTION_DOWN,
        AMOTION_EVENT_ACTION_MOVE, AMOTION_EVENT_ACTION_SCROLL, AMOTION_EVENT_ACTION_UP,
    };
    use spotifast_ui::app::AuthorizeUrl;

    #[test]
    fn keycode_to_char_maps_letters_digits_and_punct() {
        assert_eq!(keycode_to_char(29, false), Some('a')); // AKEYCODE_A
        assert_eq!(keycode_to_char(29, true), Some('A'));
        assert_eq!(keycode_to_char(54, false), Some('z')); // AKEYCODE_Z
        assert_eq!(keycode_to_char(AKEYCODE_0, false), Some('0'));
        assert_eq!(keycode_to_char(AKEYCODE_0 + 1, true), Some('!'));
        assert_eq!(keycode_to_char(AKEYCODE_0 + 9, true), Some('('));
        assert_eq!(keycode_to_char(AKEYCODE_SPACE, false), Some(' '));
        assert_eq!(keycode_to_char(69, false), Some('-')); // MINUS
        assert_eq!(keycode_to_char(69, true), Some('_'));
        assert_eq!(keycode_to_char(56, true), Some('>')); // PERIOD shifted
        assert_eq!(keycode_to_char(AKEYCODE_ENTER, false), None);
        assert_eq!(keycode_to_char(AKEYCODE_BACK, false), None);
    }

    #[test]
    fn key_event_maps_back_backspace_and_text() {
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_BACK, 0),
            Some(InputEvent::BackKey)
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_DEL, 0),
            Some(InputEvent::Backspace)
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_ENTER, 0),
            Some(InputEvent::TextInput('\n'))
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_NUMPAD_ENTER, 0),
            Some(InputEvent::TextInput('\n'))
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, 30, 0), // 'B'
            Some(InputEvent::TextInput('b'))
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, 30, AMETA_SHIFT_ON),
            Some(InputEvent::TextInput('B'))
        );
        // Key-up never produces input.
        assert_eq!(key_event_to_input(AKEY_EVENT_ACTION_UP, 30, 0), None);
    }

    #[test]
    fn paste_gestures_map_to_paste_request_only_with_ctrl_or_paste_key() {
        // Ctrl+V (either ctrl side) is paste, not the letter 'v'.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_V, AMETA_CTRL_ON),
            Some(InputEvent::PasteRequest)
        );
        // KEYCODE_PASTE from an IME or hardware keyboard.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_PASTE, 0),
            Some(InputEvent::PasteRequest)
        );
        // Plain V still types.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_V, 0),
            Some(InputEvent::TextInput('v'))
        );
        // No paste on key-up.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_UP, AKEYCODE_V, AMETA_CTRL_ON),
            None
        );
        // IME commitText bursts (ACTION_MULTIPLE) expose no characters: the
        // NDK cannot read them, so nothing is guessed from their keycodes.
        for keycode in [AKEYCODE_A, AKEYCODE_PASTE, AKEYCODE_V] {
            assert_eq!(
                key_event_to_input(AKEY_EVENT_ACTION_MULTIPLE, keycode, AMETA_CTRL_ON),
                None
            );
        }
    }

    #[test]
    fn resolve_paste_reads_the_clipboard_once_and_rejects_empty_text() {
        struct FakeClipboard(Option<String>);
        impl jni::ClipboardSeam for FakeClipboard {
            fn read_clipboard(&mut self) -> Option<String> {
                self.0.take()
            }
        }
        assert_eq!(
            resolve_paste(&mut FakeClipboard(Some("client-abc".to_string()))),
            Some(InputEvent::PasteText(ClipboardText::new("client-abc")))
        );
        assert_eq!(resolve_paste(&mut FakeClipboard(Some(String::new()))), None);
        assert_eq!(resolve_paste(&mut FakeClipboard(None)), None);
        // Oversized clipboard text is capped at the platform boundary.
        let long = "x".repeat(jni::MAX_CLIPBOARD_BYTES + 100);
        match resolve_paste(&mut FakeClipboard(Some(long))) {
            Some(InputEvent::PasteText(text)) => {
                assert_eq!(text.as_str().len(), jni::MAX_CLIPBOARD_BYTES)
            }
            other => panic!("expected capped paste text, got {other:?}"),
        }
    }

    #[test]
    fn caret_and_selection_keys_map_with_ctrl_and_shift() {
        // Ctrl+C/X/A are clipboard/selection requests, not letters.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_C, AMETA_CTRL_ON),
            Some(InputEvent::CopyRequest)
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_X, AMETA_CTRL_ON),
            Some(InputEvent::CutRequest)
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_A, AMETA_CTRL_ON),
            Some(InputEvent::SelectAllRequest)
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_C, 0),
            Some(InputEvent::TextInput('c'))
        );
        // Arrows/Home/End move the caret; Shift extends the selection.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_DPAD_LEFT, 0),
            Some(InputEvent::CursorLeft {
                extend_selection: false
            })
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_DPAD_RIGHT, AMETA_SHIFT_ON),
            Some(InputEvent::CursorRight {
                extend_selection: true
            })
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_MOVE_HOME, 0),
            Some(InputEvent::CursorHome {
                extend_selection: false
            })
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_MOVE_END, AMETA_SHIFT_ON),
            Some(InputEvent::CursorEnd {
                extend_selection: true
            })
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_FORWARD_DEL, 0),
            Some(InputEvent::DeleteForward)
        );
        // Key-up caret keys produce nothing.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_UP, AKEYCODE_DPAD_LEFT, 0),
            None
        );
    }

    #[test]
    fn clipboard_write_routes_through_the_seam_once() {
        struct RecordingClipboard {
            written: Vec<String>,
        }
        impl jni::ClipboardSeam for RecordingClipboard {
            fn read_clipboard(&mut self) -> Option<String> {
                None
            }
            fn write_clipboard(&mut self, text: &str) -> bool {
                self.written.push(text.to_string());
                true
            }
        }
        let mut clipboard = RecordingClipboard {
            written: Vec::new(),
        };
        let action = PlatformAction::WriteClipboard {
            text: ClipboardText::new("hello"),
            seq: 7,
        };
        assert!(dispatch_clipboard_write(&action, &mut clipboard));
        assert_eq!(clipboard.written, vec!["hello".to_string()]);
        // Non-write actions never touch the clipboard.
        assert!(!dispatch_clipboard_write(
            &PlatformAction::ReadClipboard,
            &mut clipboard
        ));
        assert_eq!(clipboard.written.len(), 1);
        // Debug redacts the copied text (R-SEC-3).
        assert!(!format!("{action:?}").contains("hello"));
    }

    #[test]
    fn paste_gate_defers_and_releases_in_order_on_resolve_and_dispatch_failure() {
        let mut gate = PasteInputGate::default();
        assert!(!gate.should_defer(&InputEvent::BackKey));
        gate.note_read_requested();
        assert!(gate.is_pending());
        assert!(gate.should_defer(&InputEvent::TextInput('a')));
        assert!(gate.should_defer(&InputEvent::BackKey));
        assert!(!gate.should_defer(&InputEvent::PasteText(ClipboardText::new("x"))));
        gate.defer(InputEvent::TextInput('a'));
        gate.defer(InputEvent::BackKey);
        assert!(gate.has_deferred());
        // Paste result releases deferred input in original FIFO order.
        gate.on_paste_resolved();
        assert!(!gate.is_pending());
        assert_eq!(gate.pop_deferred(), Some(InputEvent::TextInput('a')));
        assert_eq!(gate.pop_deferred(), Some(InputEvent::BackKey));
        assert_eq!(gate.pop_deferred(), None);
        // A failed read dispatch also releases the gate (no PasteResolved
        // will arrive) and keeps the deferred order.
        gate.note_read_requested();
        gate.defer(InputEvent::TextInput('b'));
        gate.defer(InputEvent::BackKey);
        gate.on_read_dispatch_failed();
        assert!(!gate.is_pending());
        assert_eq!(
            gate.take_deferred(),
            vec![InputEvent::TextInput('b'), InputEvent::BackKey]
        );
        // A session change clears the gate: user input never replays into the
        // new session, clipboard write outcomes survive for replay, and the
        // in-flight read is retired so its late result/completion are dropped
        // without releasing a newer read's gate.
        assert!(!gate.should_defer(&InputEvent::ClipboardWriteSucceeded(9)));
        gate.note_read_requested();
        gate.defer(InputEvent::TextInput('c'));
        gate.defer(InputEvent::ClipboardWriteSucceeded(9));
        gate.clear();
        assert!(!gate.is_pending());
        assert_eq!(
            gate.take_deferred(),
            vec![InputEvent::ClipboardWriteSucceeded(9)]
        );
        assert!(!gate.should_defer(&InputEvent::TextInput('d')));
        assert!(gate.consume_retired_text());
        assert!(!gate.consume_retired_text());
        assert!(gate.consume_retired_resolution());
        assert!(!gate.consume_retired_resolution());
        // A retired read that returned no text sends only its completion:
        // consuming it must not leave a stale text retirement behind.
        gate.note_read_requested();
        gate.clear();
        assert!(gate.consume_retired_resolution());
        assert!(!gate.consume_retired_text());
        assert!(!gate.consume_retired_resolution());
    }

    #[test]
    fn no_pipe_input_batch_dispatches_copy_before_paste() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "spotifast-android-nopipe-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = SpotifastApp::new(dir.clone());
        app.set_screen(spotifast_ui::app::Screen::Search);
        for ch in "abc".chars() {
            let _ = app.handle_input(InputEvent::TextInput(ch));
        }
        app.handle_input(InputEvent::SelectAllRequest);
        let mut actions = Vec::new();
        let mut press_since = None;
        let mut press_handled = false;
        let mut paste_gate = PasteInputGate::default();
        let now = Instant::now();
        let mut clipboard = "old".to_string();
        // One no-pipe command batch: Copy then Paste. Copy's WriteClipboard
        // must dispatch before Paste's ReadClipboard runs.
        for event in [InputEvent::CopyRequest, InputEvent::PasteRequest] {
            let read_failed = deliver_input_command(
                &mut app,
                event,
                &mut actions,
                &mut press_since,
                &mut press_handled,
                now,
                &mut paste_gate,
                -1,
                |app, batch| {
                    for action in batch {
                        match action {
                            PlatformAction::WriteClipboard { text, .. } => {
                                clipboard = text.as_str().to_string();
                            }
                            PlatformAction::ReadClipboard => {
                                let _ = app.handle_input(InputEvent::PasteText(
                                    ClipboardText::new(clipboard.clone()),
                                ));
                            }
                            _ => {}
                        }
                    }
                    false
                },
            );
            assert!(!read_failed);
        }
        // If the paste read ran before the copy write dispatched, this is
        // still "old" (the pre-fix stale-clipboard result).
        assert_eq!(clipboard, "abc");
        assert!(actions.is_empty(), "no-pipe actions dispatch inline");
        // Copying the whole field afterwards proves the paste saw "abc",
        // producing "abcabc" rather than pasting the stale "old" clip.
        app.handle_input(InputEvent::SelectAllRequest);
        let _ = deliver_input_command(
            &mut app,
            InputEvent::CopyRequest,
            &mut actions,
            &mut press_since,
            &mut press_handled,
            now,
            &mut paste_gate,
            -1,
            |_app, batch| {
                for action in batch {
                    if let PlatformAction::WriteClipboard { text, .. } = action {
                        clipboard = text.as_str().to_string();
                    }
                }
                false
            },
        );
        assert_eq!(clipboard, "abcabc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn callback_intents_classify_accept_reject_and_ignore() {
        assert_eq!(
            classify_callback_intent("spotifast://callback?code=c&state=s"),
            CallbackIntent::Accepted("spotifast://callback?code=c&state=s".to_string())
        );
        // Near misses of our own scheme are surfaced, never silently dropped.
        assert_eq!(
            classify_callback_intent("spotifast://callback/?code=c&state=s"),
            CallbackIntent::Rejected
        );
        assert_eq!(
            classify_callback_intent("spotifast://callbackevil?code=c&state=s"),
            CallbackIntent::Rejected
        );
        assert_eq!(
            classify_callback_intent("spotifast://other"),
            CallbackIntent::Rejected
        );
        // Unrelated VIEW intents are ignored.
        assert_eq!(
            classify_callback_intent("https://example.com/callback"),
            CallbackIntent::Unrelated
        );
        // Debug never prints the code or state.
        let accepted = classify_callback_intent("spotifast://callback?code=secret-code&state=s");
        assert!(!format!("{accepted:?}").contains("secret-code"));
        assert!(!format!("{accepted:?}").contains("state=s"));
    }

    #[test]
    fn deep_link_dedup_accepts_each_uri_and_rejection_once() {
        let mut dedup = DeepLinkDedup::default();
        let uri = "spotifast://callback?code=c&state=s";
        assert!(dedup.accept(uri));
        // The launch intent stays attached: a resume re-read is ignored.
        assert!(!dedup.accept(uri));
        // A different callback (new code) is a new attempt.
        assert!(dedup.accept("spotifast://callback?code=c2&state=s"));
        // A malformed callback reports once per instance.
        assert!(dedup.accept_rejection());
        assert!(!dedup.accept_rejection());
    }

    #[test]
    fn ime_inset_watch_polls_while_visible_and_stops_after_hide() {
        let start = Instant::now();
        let mut watch = ImeInsetWatch::new();
        assert!(!watch.poll_due(start));
        watch.observe(300.0, start);
        assert!(!watch.poll_due(start + Duration::from_millis(999)));
        assert!(watch.poll_due(start + Duration::from_millis(1000)));
        assert!(!watch.poll_due(start + Duration::from_millis(1500)));
        // A hide observed by any re-query stops the polling...
        watch.observe(0.0, start + Duration::from_millis(1600));
        assert!(!watch.poll_due(start + Duration::from_millis(5000)));
        // ...and a later show arms it again.
        watch.observe(200.0, start + Duration::from_millis(6000));
        assert!(watch.poll_due(start + Duration::from_millis(7000)));
    }

    #[test]
    fn ime_bytes_coalesce_to_latest_command() {
        assert_eq!(coalesce_ime_bytes(&[]), None);
        assert_eq!(coalesce_ime_bytes(&[IME_CMD_SHOW]), Some(true));
        assert_eq!(
            coalesce_ime_bytes(&[IME_CMD_SHOW, IME_CMD_HIDE]),
            Some(false)
        );
        assert_eq!(
            coalesce_ime_bytes(&[IME_CMD_HIDE, b'?', IME_CMD_SHOW]),
            Some(true)
        );
        // Browser-open bytes share the pipe without altering IME state.
        assert_eq!(
            coalesce_ime_bytes(&[IME_CMD_SHOW, IME_CMD_OPEN_BROWSER]),
            Some(true)
        );
        // Inset-retry bytes likewise only request a re-query.
        assert_eq!(coalesce_ime_bytes(&[IME_CMD_INSETS]), None);
        // A paste request never changes the show/hide coalescing.
        assert_eq!(coalesce_ime_bytes(&[IME_CMD_PASTE]), None);
        // A clipboard-write request likewise rides the pipe byte-only.
        assert_eq!(coalesce_ime_bytes(&[IME_CMD_WRITE_CLIPBOARD]), None);
        assert_eq!(
            coalesce_ime_bytes(&[IME_CMD_WRITE_CLIPBOARD, IME_CMD_SHOW]),
            Some(true)
        );
        assert_eq!(
            coalesce_ime_bytes(&[IME_CMD_PASTE, IME_CMD_SHOW, IME_CMD_PASTE]),
            Some(true)
        );
        assert_eq!(
            coalesce_ime_bytes(&[IME_CMD_HIDE, IME_CMD_INSETS]),
            Some(false)
        );
        // A batch without a known command changes nothing.
        assert_eq!(coalesce_ime_bytes(&[0, b'X']), None);
    }

    #[test]
    fn ime_action_routes_show_and_hide_through_seam() {
        #[derive(Default)]
        struct RecordingSeam {
            events: Vec<&'static str>,
        }
        impl jni::SoftKeyboardSeam for RecordingSeam {
            fn show_soft_keyboard(&mut self) {
                self.events.push("show");
            }
            fn hide_soft_keyboard(&mut self) {
                self.events.push("hide");
            }
        }
        let mut seam = RecordingSeam::default();
        assert!(dispatch_ime_action(
            &PlatformAction::ShowSoftKeyboard,
            &mut seam
        ));
        assert!(dispatch_ime_action(
            &PlatformAction::HideSoftKeyboard,
            &mut seam
        ));
        assert!(!dispatch_ime_action(
            &PlatformAction::RequestExit,
            &mut seam
        ));
        assert_eq!(seam.events, vec!["show", "hide"]);
    }

    #[test]
    fn browser_action_routes_through_seam_and_reports_failure() {
        struct RecordingBrowser {
            urls: Vec<String>,
            ok: bool,
        }
        impl jni::BrowserOpenSeam for RecordingBrowser {
            fn open_browser(&mut self, url: &str) -> bool {
                self.urls.push(url.to_string());
                self.ok
            }
        }

        let mut ok_seam = RecordingBrowser {
            urls: Vec::new(),
            ok: true,
        };
        assert_eq!(
            dispatch_browser_action(&PlatformAction::ShowSoftKeyboard, &mut ok_seam),
            None
        );
        assert_eq!(
            dispatch_browser_action(
                &PlatformAction::OpenBrowser(AuthorizeUrl::new(
                    "https://accounts.spotify.com/authorize"
                )),
                &mut ok_seam
            ),
            Some(true)
        );
        assert_eq!(
            ok_seam.urls,
            vec!["https://accounts.spotify.com/authorize".to_string()]
        );

        let mut fail_seam = RecordingBrowser {
            urls: Vec::new(),
            ok: false,
        };
        assert_eq!(
            dispatch_browser_action(
                &PlatformAction::OpenBrowser(AuthorizeUrl::new(
                    "https://accounts.spotify.com/authorize"
                )),
                &mut fail_seam
            ),
            Some(false)
        );
    }

    #[test]
    fn insets_px_convert_to_dp_by_density() {
        let px = jni::WindowInsets {
            left: 50,
            top: 25,
            right: -3,
            bottom: 100,
            ime_bottom: 250,
        };
        let dp = window_insets_to_dp(px, 2.5).expect("valid density");
        assert_eq!(dp.stable.left, 20.0);
        assert_eq!(dp.stable.top, 10.0);
        assert_eq!(dp.stable.right, 0.0);
        assert_eq!(dp.stable.bottom, 40.0);
        assert_eq!(dp.ime_bottom, 100.0);
        assert_eq!(window_insets_to_dp(px, 0.0), None);
        assert_eq!(window_insets_to_dp(px, f32::NAN), None);
    }

    #[test]
    fn motion_actions_map_to_pointer_events() {
        assert_eq!(
            motion_action_to_input(AMOTION_EVENT_ACTION_DOWN, 10.0, 20.0, 42),
            Some(InputEvent::PointerDown {
                x: 10.0,
                y: 20.0,
                time_ms: 42
            })
        );
        assert_eq!(
            motion_action_to_input(AMOTION_EVENT_ACTION_MOVE, 1.0, 2.0, 3),
            Some(InputEvent::PointerMove {
                x: 1.0,
                y: 2.0,
                time_ms: 3
            })
        );
        assert_eq!(
            motion_action_to_input(AMOTION_EVENT_ACTION_UP, 5.0, 6.0, 7),
            Some(InputEvent::PointerUp {
                x: 5.0,
                y: 6.0,
                time_ms: 7
            })
        );
        // CANCEL ends the gesture without activating a tap.
        assert_eq!(
            motion_action_to_input(AMOTION_EVENT_ACTION_CANCEL, 5.0, 6.0, 7),
            Some(InputEvent::PointerCancel)
        );
        // Secondary-finger actions are resolved by gesture_pointer_index:
        // they produce no input event on their own.
        let pointer_down_second = AMOTION_EVENT_ACTION_POINTER_DOWN | (1 << 8);
        assert_eq!(
            motion_action_to_input(pointer_down_second, 0.0, 0.0, 0),
            None
        );
        assert_eq!(
            motion_action_to_input(AMOTION_EVENT_ACTION_POINTER_UP, 0.0, 0.0, 0),
            None
        );
        assert_eq!(
            motion_action_to_input(AMOTION_EVENT_ACTION_SCROLL, 0.0, 0.0, 0),
            None
        );
    }

    #[test]
    fn gesture_pointer_follows_the_initiating_finger_by_id() {
        let mut active = None;
        // Primary finger (id 7) goes down at index 0.
        assert_eq!(
            gesture_pointer_index(&mut active, AMOTION_EVENT_ACTION_DOWN, 0, &[7]),
            GestureStep::Pointer(0)
        );
        assert_eq!(active, Some(7));
        // A second finger (id 9) is ignored: the anchor stays on 7.
        assert_eq!(
            gesture_pointer_index(&mut active, AMOTION_EVENT_ACTION_POINTER_DOWN, 1, &[7, 9]),
            GestureStep::Ignore
        );
        // The second finger lifts first: ignored, 7 keeps index 0.
        assert_eq!(
            gesture_pointer_index(&mut active, AMOTION_EVENT_ACTION_POINTER_UP, 1, &[7, 9]),
            GestureStep::Ignore
        );
        // Moves resolve the active ID even if its index changed.
        assert_eq!(
            gesture_pointer_index(&mut active, AMOTION_EVENT_ACTION_MOVE, 0, &[9, 7]),
            GestureStep::Pointer(1)
        );
        // The primary lifts while 9 remains: cancel instead of jumping to the
        // finger that now owns index 0.
        assert_eq!(
            gesture_pointer_index(&mut active, AMOTION_EVENT_ACTION_POINTER_UP, 1, &[9, 7]),
            GestureStep::Cancel
        );
        assert_eq!(active, None);
        // The remaining finger's moves and final up are not attributed to it.
        assert_eq!(
            gesture_pointer_index(&mut active, AMOTION_EVENT_ACTION_MOVE, 0, &[9]),
            GestureStep::Ignore
        );
        assert_eq!(
            gesture_pointer_index(&mut active, AMOTION_EVENT_ACTION_UP, 0, &[9]),
            GestureStep::Pointer(0)
        );
        assert_eq!(active, None);
    }

    #[test]
    fn scroll_and_time_conversions() {
        assert_eq!(
            scroll_delta_to_input(1.5),
            Some(InputEvent::Scroll { delta_y: 1.5 })
        );
        assert_eq!(scroll_delta_to_input(0.0), None);
        assert_eq!(scroll_delta_to_input(f32::NAN), None);
        assert_eq!(nanos_to_ms(1_500_000), 1);
        assert_eq!(nanos_to_ms(1_999_999_999), 1999);
        assert_eq!(nanos_to_ms(-5), 0);
        assert_eq!(nanos_to_ms(0), 0);
    }

    #[test]
    fn oauth_callback_uris_are_classified_strictly() {
        assert!(is_oauth_callback_uri("spotifast://callback"));
        assert!(is_oauth_callback_uri(
            "spotifast://callback?code=abc&state=def"
        ));
        assert!(is_oauth_callback_uri("spotifast://callback#fragment"));
        assert!(!is_oauth_callback_uri("spotifast://callbackevil?code=abc"));
        assert!(!is_oauth_callback_uri("spotifast://other?code=abc"));
        assert!(!is_oauth_callback_uri("https://open.spotify.com/"));
        assert!(!is_oauth_callback_uri(""));
    }

    #[test]
    fn deep_link_dedup_delivers_each_uri_once() {
        let mut dedup = DeepLinkDedup::default();
        assert!(dedup.accept("spotifast://callback?code=a&state=b"));
        // The launch intent is re-observed on every resume.
        assert!(!dedup.accept("spotifast://callback?code=a&state=b"));
        // A new round-trip carries a new code/state and is delivered again.
        assert!(dedup.accept("spotifast://callback?code=c&state=d"));
        assert!(!dedup.accept("spotifast://callback?code=c&state=d"));
        // Non-callback URIs are never delivered.
        assert!(!dedup.accept("https://example.com"));
    }
}
