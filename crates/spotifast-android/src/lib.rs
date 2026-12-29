//! Spotifast Android native entry point (`libspotifast.so`).
//!
//! `android.app.NativeActivity` host: raw NDK FFI ([`ffi`]), an
//! EGL/GLES 3.0 batched renderer ([`egl_gles3`]), a low-latency AAudio
//! sink ([`aaudio_sink`]), and raw JNI helpers ([`jni`]) for browser
//! intents and the thin stateless Java `NativeBridge` (native text fields
//! and window-inset callbacks; Java holds no state beyond its views).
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
use spotifast_ui::app::{InputEvent, PlatformAction, TextFieldId};
use std::sync::Mutex;

use ffi::{
    AKEYCODE_0, AKEYCODE_A, AKEYCODE_APOSTROPHE, AKEYCODE_BACK, AKEYCODE_COMMA, AKEYCODE_DEL,
    AKEYCODE_ENTER, AKEYCODE_EQUALS, AKEYCODE_GRAVE, AKEYCODE_LEFT_BRACKET, AKEYCODE_MINUS,
    AKEYCODE_NUMPAD_ENTER, AKEYCODE_PERIOD, AKEYCODE_RIGHT_BRACKET, AKEYCODE_SEMICOLON,
    AKEYCODE_SLASH, AKEYCODE_SPACE, AKEY_EVENT_ACTION_DOWN, AMETA_SHIFT_LEFT_ON, AMETA_SHIFT_ON,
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
/// event for the hardware-keyboard/headless path: `KEYCODE_BACK` →
/// [`InputEvent::BackKey`], `KEYCODE_DEL` → [`InputEvent::Backspace`],
/// `KEYCODE_ENTER` / `NUMPAD_ENTER` → [`InputEvent::TextInput('\n')`],
/// printable keycodes → [`InputEvent::TextInput`]. Key-up events produce
/// nothing.
///
/// While a native text field is shown the host consumes key events before
/// they reach this function (the `EditText` owns them) — except BACK, which
/// [`host_forwards_key`] forwards so the IME-hidden limbo keeps a Back
/// escape — so clipboard and caret shortcuts need no mapping here:
/// Ctrl+letter simply types the letter when no native field is shown, and
/// DPAD/Home/End/forward-delete produce nothing.
pub fn key_event_to_input(action: i32, keycode: i32, meta_state: i32) -> Option<InputEvent> {
    // Only a real key press is interpreted. `ACTION_MULTIPLE` carries IME
    // `commitText` bursts whose characters the NDK does not expose:
    // never guess them from keycodes.
    if action != AKEY_EVENT_ACTION_DOWN {
        return None;
    }
    let shift = meta_state & (AMETA_SHIFT_ON | AMETA_SHIFT_LEFT_ON | AMETA_SHIFT_RIGHT_ON) != 0;
    match keycode {
        AKEYCODE_BACK => Some(InputEvent::BackKey),
        AKEYCODE_DEL => Some(InputEvent::Backspace),
        AKEYCODE_ENTER | AKEYCODE_NUMPAD_ENTER => Some(InputEvent::TextInput('\n')),
        _ => keycode_to_char(keycode, shift).map(InputEvent::TextInput),
    }
}

/// Whether the host forwards a key event to the UI instead of consuming it
/// for the native `EditText`.
///
/// While a field is shown every key is consumed (the `EditText` owns them;
/// forwarding would double-input) — except `KEYCODE_BACK`: the first Back
/// press is taken by the IME (keyboard hides, the field keeps focus), so a
/// second Back must reach `InputEvent::BackKey` to unfocus/persist/hide;
/// otherwise the IME-hidden-but-focused limbo has no Back escape.
pub fn host_forwards_key(shown_field_id: i32, keycode: i32) -> bool {
    shown_field_id == 0 || keycode == AKEYCODE_BACK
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

/// Byte command for the main-thread self-pipe: drain
/// `pending_browser_urls` and launch `Intent.ACTION_VIEW` on the main UI
/// thread. Insets, text-field, and clipboard traffic no longer ride this
/// pipe: insets arrive from the Java bridge callback and text through the
/// native callbacks, both enqueued on the event-thread command channel.
#[cfg(target_os = "android")]
const IME_CMD_OPEN_BROWSER: u8 = b'B';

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

/// Converts bridge insets (physical px) to dp [`PlatformInsets`].
///
/// `ime_bottom` counts only while the IME is visible (the bridge reports
/// `0`/hidden otherwise); a non-positive or non-finite `density` yields
/// `None` so the caller ignores the event entirely.
pub fn native_insets_to_platform(
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    ime_bottom: i32,
    ime_visible: bool,
    density: f32,
) -> Option<PlatformInsets> {
    window_insets_to_dp(
        jni::WindowInsets {
            left,
            top,
            right,
            bottom,
            ime_bottom: if ime_visible { ime_bottom } else { 0 },
        },
        density,
    )
}

/// Converts a dp (logical px) value to physical px at `density` (rounded,
/// clamped to `>= 0`). A non-finite value or density yields `0`.
pub fn dp_to_px(value_dp: f32, density: f32) -> i32 {
    if !value_dp.is_finite() || !density.is_finite() || density <= 0.0 {
        return 0;
    }
    let px = (value_dp * density).round();
    if !px.is_finite() {
        0
    } else {
        px.clamp(0.0, i32::MAX as f32) as i32
    }
}

/// `InputType` / IME options for `field`'s `EditText` (constants verified
/// against `android.jar`): the Client ID is a single-line secret-like text
/// with no suggestions and a Done action; Search is plain text with a
/// Search action.
pub fn native_text_field_input(field: TextFieldId) -> (i32, i32) {
    match field {
        TextFieldId::ClientId => (
            jni::INPUT_TYPE_CLASS_TEXT | jni::INPUT_TYPE_TEXT_FLAG_NO_SUGGESTIONS,
            jni::IME_ACTION_DONE,
        ),
        TextFieldId::Search => (jni::INPUT_TYPE_CLASS_TEXT, jni::IME_ACTION_SEARCH),
    }
}

/// Native text-field geometry in physical px, as sent to the bridge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeGeometryPx {
    pub field: TextFieldId,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub text_size_px: f32,
    pub text_color_argb: u32,
}

/// Converts the UI's dp geometry tuple (`field, x, y, w, h, text_size_dp,
/// text_color_argb`) to [`NativeGeometryPx`] at `density`.
pub fn to_native_geometry_px(
    geometry_dp: (TextFieldId, f32, f32, f32, f32, f32, u32),
    density: f32,
) -> NativeGeometryPx {
    let (field, x, y, w, h, text_size_dp, text_color_argb) = geometry_dp;
    NativeGeometryPx {
        field,
        x: dp_to_px(x, density),
        y: dp_to_px(y, density),
        w: dp_to_px(w, density),
        h: dp_to_px(h, density),
        text_size_px: if text_size_dp.is_finite() && density.is_finite() && density > 0.0 {
            text_size_dp * density
        } else {
            0.0
        },
        text_color_argb,
    }
}

/// One bridge operation decided by [`plan_native_sync`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NativeSyncPlan {
    /// Nothing changed.
    None,
    /// The field was unfocused: hide `field`.
    Hide { field: TextFieldId },
    /// Show `geometry`'s field (new field, or same field with new style).
    Show { geometry: NativeGeometryPx },
    /// Same field, same style, rect changed: move the shown field.
    UpdateRect { geometry: NativeGeometryPx },
}

/// Diffs the last-sent geometry against the UI's current geometry. This is
/// the only geometry sync: a rect-only change updates the rect, a field or
/// style change re-shows, losing focus hides.
pub fn plan_native_sync(
    last: Option<&NativeGeometryPx>,
    current: Option<&NativeGeometryPx>,
) -> NativeSyncPlan {
    match (last, current) {
        (None, None) => NativeSyncPlan::None,
        (Some(sent), None) => NativeSyncPlan::Hide { field: sent.field },
        (None, Some(geometry)) => NativeSyncPlan::Show {
            geometry: *geometry,
        },
        (Some(sent), Some(geometry)) => {
            if sent == geometry {
                NativeSyncPlan::None
            } else if sent.field == geometry.field
                && sent.text_size_px == geometry.text_size_px
                && sent.text_color_argb == geometry.text_color_argb
            {
                NativeSyncPlan::UpdateRect {
                    geometry: *geometry,
                }
            } else {
                NativeSyncPlan::Show {
                    geometry: *geometry,
                }
            }
        }
    }
}

/// True when the physical point `(x, y)` lies inside `rect_px`
/// (`left < right`/`top < bottom` edges exclusive at the far side).
pub fn point_in_rect(x: f32, y: f32, rect_px: (i32, i32, i32, i32)) -> bool {
    let (left, top, right, bottom) = rect_px;
    x >= left as f32 && x < right as f32 && y >= top as f32 && y < bottom as f32
}

/// Decides whether a motion event is consumed by the shown native field.
///
/// Returns `(consume, gesture_in_field)`: a down inside the field rect
/// starts a consumed gesture that runs until up/cancel; every other event
/// of that gesture is consumed too, while events of a gesture that began
/// outside the rect stay forwarded (tap-away unfocuses in the UI).
/// `rect_px` is `None` when no native field is shown.
pub fn native_field_consumes_motion(
    masked_action: i32,
    x: f32,
    y: f32,
    rect_px: Option<(i32, i32, i32, i32)>,
    gesture_in_field: bool,
) -> (bool, bool) {
    match masked_action {
        AMOTION_EVENT_ACTION_DOWN => match rect_px {
            Some(rect) if point_in_rect(x, y, rect) => (true, true),
            _ => (false, false),
        },
        AMOTION_EVENT_ACTION_UP | AMOTION_EVENT_ACTION_CANCEL => (gesture_in_field, false),
        _ => (gesture_in_field, gesture_in_field),
    }
}

type ShownFieldState = (i32, (i32, i32, i32, i32));

/// Native-field visibility shared with the main thread's input callback:
/// the event thread publishes the shown field id and its px rect under a
/// single mutex so the input callback never sees torn state.
pub struct SharedShownNativeField {
    shown: Mutex<Option<ShownFieldState>>,
}

impl SharedShownNativeField {
    pub fn new() -> Self {
        Self {
            shown: Mutex::new(None),
        }
    }

    /// Marks `geometry`'s field and rect as shown.
    pub fn publish(&self, geometry: &NativeGeometryPx) {
        if let Ok(mut shown) = self.shown.lock() {
            *shown = Some((
                geometry.field.id(),
                (
                    geometry.x,
                    geometry.y,
                    geometry.x.saturating_add(geometry.w),
                    geometry.y.saturating_add(geometry.h),
                ),
            ));
        }
    }

    /// Marks no native field as shown.
    pub fn clear(&self) {
        if let Ok(mut shown) = self.shown.lock() {
            *shown = None;
        }
    }

    /// 0 when no native field is shown, else the shown field's pinned id.
    pub fn shown_field_id(&self) -> i32 {
        self.shown
            .lock()
            .ok()
            .and_then(|shown| shown.map(|(id, _)| id))
            .unwrap_or(0)
    }

    /// Shown field rect as `(left, top, right, bottom)` px, if any.
    pub fn rect_px(&self) -> Option<(i32, i32, i32, i32)> {
        self.shown
            .lock()
            .ok()
            .and_then(|shown| shown.map(|(_, rect)| rect))
    }
}

impl Default for SharedShownNativeField {
    fn default() -> Self {
        Self::new()
    }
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

/// Event-thread native-field state: the last geometry sent to the bridge,
/// the shown field, and the last text seen per field (from bridge callbacks
/// and `SetNativeTextFieldText` actions). The cached text seeds `showField`
/// when the UI shows a field without a preceding set-text action; a
/// `SetNativeTextFieldText` emitted alongside a show overwrites it on the
/// same UI-thread turn.
#[cfg(any(target_os = "android", test))]
#[derive(Default)]
struct NativeFieldHostState {
    last: Option<NativeGeometryPx>,
    shown: Option<TextFieldId>,
    client_id_text: String,
    search_text: String,
}

#[cfg(any(target_os = "android", test))]
impl NativeFieldHostState {
    fn text_for(&self, field: TextFieldId) -> &str {
        match field {
            TextFieldId::ClientId => &self.client_id_text,
            TextFieldId::Search => &self.search_text,
        }
    }

    fn set_text(&mut self, field: TextFieldId, text: String) {
        match field {
            TextFieldId::ClientId => self.client_id_text = text,
            TextFieldId::Search => self.search_text = text,
        }
    }
}

/// Shows `geometry`'s field through `seam`, hiding the previously shown
/// different field first, and publishes the shared shown-state.
#[cfg(any(target_os = "android", test))]
fn show_native_field(
    seam: &mut impl jni::NativeTextSeam,
    state: &mut NativeFieldHostState,
    shared: &SharedShownNativeField,
    geometry: NativeGeometryPx,
) {
    if let Some(previous) = state.shown {
        if previous != geometry.field {
            seam.hide_field(previous);
        }
    }
    let (input_type, ime_options) = native_text_field_input(geometry.field);
    if seam.show_field(
        geometry.field,
        &jni::NativeFieldShow {
            x_px: geometry.x,
            y_px: geometry.y,
            w_px: geometry.w,
            h_px: geometry.h,
            text: state.text_for(geometry.field),
            input_type,
            ime_options,
            text_size_px: geometry.text_size_px,
            text_color_argb: geometry.text_color_argb,
        },
    ) {
        state.last = Some(geometry);
        state.shown = Some(geometry.field);
        shared.publish(&geometry);
    } else {
        state.last = None;
        state.shown = None;
        shared.clear();
    }
}

/// Hides the shown native field (both fields when none is tracked, so a
/// missed show can never strand an `EditText`) and clears shared state only
/// when the bridge accepted the hide. Returns whether every hide succeeded.
#[cfg(any(target_os = "android", test))]
fn hide_native_fields(
    seam: &mut impl jni::NativeTextSeam,
    state: &mut NativeFieldHostState,
    shared: &SharedShownNativeField,
) -> bool {
    let accepted = match state.shown {
        Some(field) => seam.hide_field(field),
        None => {
            let client = seam.hide_field(TextFieldId::ClientId);
            let search = seam.hide_field(TextFieldId::Search);
            client && search
        }
    };
    if accepted {
        state.last = None;
        state.shown = None;
        shared.clear();
    }
    accepted
}

/// Routes native-text platform actions through `seam`. Returns `true` when
/// the action was a native-text action. Text is never logged.
#[cfg(any(target_os = "android", test))]
fn dispatch_native_text_action(
    action: &PlatformAction,
    seam: &mut impl jni::NativeTextSeam,
    state: &mut NativeFieldHostState,
    shared: &SharedShownNativeField,
    density: f32,
) -> bool {
    match action {
        PlatformAction::ShowNativeTextField {
            field,
            x,
            y,
            w,
            h,
            text_size_dp,
            text_color_argb,
        } => {
            let geometry = to_native_geometry_px(
                (*field, *x, *y, *w, *h, *text_size_dp, *text_color_argb),
                density,
            );
            show_native_field(seam, state, shared, geometry);
            true
        }
        PlatformAction::HideNativeTextField => {
            let _ = hide_native_fields(seam, state, shared);
            true
        }
        PlatformAction::SetNativeTextFieldText {
            field,
            text,
            expected_revision,
        } => {
            state.set_text(*field, text.clone());
            seam.set_field_text(*field, text, *expected_revision);
            true
        }
        _ => false,
    }
}

/// Applies one [`plan_native_sync`] decision through `seam`.
#[cfg(any(target_os = "android", test))]
fn apply_native_sync_plan(
    plan: NativeSyncPlan,
    seam: &mut impl jni::NativeTextSeam,
    state: &mut NativeFieldHostState,
    shared: &SharedShownNativeField,
) {
    match plan {
        NativeSyncPlan::None => {}
        NativeSyncPlan::Hide { field } => {
            // Keep state/shared populated on failure so the next sync retries.
            if seam.hide_field(field) {
                state.last = None;
                state.shown = None;
                shared.clear();
            }
        }
        NativeSyncPlan::Show { geometry } => {
            show_native_field(seam, state, shared, geometry);
        }
        NativeSyncPlan::UpdateRect { geometry } => {
            if seam.update_field_rect(
                geometry.field,
                geometry.x,
                geometry.y,
                geometry.w,
                geometry.h,
            ) {
                state.last = Some(geometry);
                state.shown = Some(geometry.field);
                shared.publish(&geometry);
            }
        }
    }
}

/// Polls the UI's focused native-field geometry for this frame, diffs it
/// against the last-sent geometry, and applies the difference. Called once
/// per event-loop iteration; this is the only geometry sync.
#[cfg(any(target_os = "android", test))]
fn sync_native_field_geometry(
    app: &SpotifastApp,
    seam: &mut impl jni::NativeTextSeam,
    state: &mut NativeFieldHostState,
    shared: &SharedShownNativeField,
    density: f32,
) {
    let current = app
        .native_text_field_geometry()
        .map(|geometry| to_native_geometry_px(geometry, density));
    let plan = plan_native_sync(state.last.as_ref(), current.as_ref());
    apply_native_sync_plan(plan, seam, state, shared);
}

#[cfg(target_os = "android")]
mod platform {
    use spotifast_ui::app::{AuthorizeUrl, InputEvent, PlatformAction, SpotifastApp, TextFieldId};
    use std::collections::VecDeque;
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_void};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crate::aaudio_sink::AAudioSink;
    use crate::egl_gles3::{EglGlesRenderer, FrameOutcome};
    use crate::ffi::*;
    #[cfg(target_os = "android")]
    use crate::jni as jni_helpers;
    use crate::{
        classify_callback_intent, dispatch_native_text_action, gesture_pointer_index,
        host_forwards_key, key_event_to_input, motion_action_to_input, nanos_to_ms,
        native_field_consumes_motion, scroll_delta_to_input, sync_native_field_geometry,
        CallbackIntent, DeepLinkDedup, GestureStep, NativeFieldHostState, SharedShownNativeField,
        IME_CMD_OPEN_BROWSER,
    };

    /// Self-pipe looper ident ('SWAK').
    const IDENT_WAKE: c_int = 0x5357_414b;
    /// Input-queue looper ident ('SWIN'; value is caller-chosen).
    const IDENT_INPUT: c_int = 0x5357_494e;
    /// Main-thread command pipe looper ident ('SIME'; name kept from when
    /// the pipe also carried IME/clipboard commands).
    const IDENT_IME: c_int = 0x5349_4d45;
    /// Poll timeout (ms) when idle; the self-pipe still wakes us instantly
    /// for commands/input.
    const POLL_TIMEOUT_MS: c_int = 16;
    /// Upper bound on pointers read per motion event into the gesture tracker.
    const MAX_GESTURE_POINTERS: usize = 16;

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
        /// Window insets in px plus density, forwarded from the Java
        /// bridge's insets callback (listener and animation progress are
        /// the single insets source; on API < 30 the bridge reports the
        /// system insets with `ime_visible=false` and the window-resize
        /// path covers the IME). The event thread converts px -> dp.
        NativeInsets {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
            ime_bottom: i32,
            ime_visible: bool,
            density: f32,
        },
        Input(InputEvent),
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
        /// JNI global ref to the Java `NativeBridge` instance (null when
        /// bridge creation failed at `on_create`); deleted on destroy
        /// after the event thread joined.
        bridge_global: JObject,
        /// Shown-native-field state published by the event thread and read
        /// by the main-thread input callback to consume key/motion events.
        shared_shown: Arc<SharedShownNativeField>,
        /// Whether the current touch gesture began inside the shown field
        /// rect (main-thread input-callback state, atomic like
        /// `active_pointer`).
        field_gesture: AtomicBool,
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
        bridge_global: usize,
        shared_shown: Arc<SharedShownNativeField>,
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

    /// Command sink for one activity instance's `NativeBridge` callbacks.
    /// Cloned out of the registry on each callback so the lock is never
    /// held while sending.
    #[derive(Clone)]
    struct BridgeSink {
        sender: Sender<Command>,
        wake_write: c_int,
    }

    /// Per-instance bridge-callback sinks, keyed by the bridge global ref.
    ///
    /// Owner/lifetime: `on_create` inserts the entry right after creating
    /// the bridge (before the event thread spawns); `cb_on_destroy`
    /// removes it before the global ref is deleted and the state is
    /// reclaimed. A static registry is required because JNI invokes the
    /// callbacks with only `(env, this)` -- there is no `ANativeActivity`
    /// to recover the per-instance `AppState` from -- and the entry is
    /// resolved by `IsSameObject` against each instance's bridge global
    /// ref, so concurrent activity instances never cross-deliver.
    static BRIDGE_SINKS: Mutex<Vec<(usize, BridgeSink)>> = Mutex::new(Vec::new());

    /// Finds the sink for the bridge `this` on an in-flight callback.
    ///
    /// # Safety
    /// `env` must be valid for the calling (UI) thread and `this` the
    /// bridge instance the callback was invoked on.
    unsafe fn bridge_sink_for(env: *mut JEnv, this: JObject) -> Option<BridgeSink> {
        if env.is_null() || this.is_null() {
            return None;
        }
        let sinks = BRIDGE_SINKS.lock().ok()?;
        for (bridge, sink) in sinks.iter() {
            // SAFETY: env/this validity is the caller's contract; a
            // registered bridge global ref stays live until its sink is
            // removed in cb_on_destroy.
            if unsafe { jni_helpers::is_same_object(env, this, *bridge as JObject) } {
                return Some(sink.clone());
            }
        }
        None
    }

    fn remove_bridge_sink(bridge: JObject) {
        if bridge.is_null() {
            return;
        }
        if let Ok(mut sinks) = BRIDGE_SINKS.lock() {
            sinks.retain(|(candidate, _)| *candidate != bridge as usize);
        }
    }

    /// Enqueues one bridge callback command on the event thread and wakes
    /// it. Events for an unregistered (already destroyed) bridge are
    /// dropped. Never calls `SpotifastApp` from the UI thread.
    ///
    /// # Safety
    /// Same contract as [`bridge_sink_for`].
    unsafe fn enqueue_bridge_command(env: *mut JEnv, this: JObject, command: Command) {
        // SAFETY: env/this validity is the caller's contract.
        if let Some(sink) = unsafe { bridge_sink_for(env, this) } {
            let _ = sink.sender.send(command);
            wake_pipe(sink.wake_write);
        }
    }

    /// Bounded decode of a callback `jstring` (modified UTF-8); a null or
    /// undecodable string yields an empty one. Never logged.
    ///
    /// # Safety
    /// `env` must be valid for the calling thread and `text` a live
    /// `jstring` usable from it (or null).
    unsafe fn decode_native_text(env: *mut JEnv, text: JString) -> String {
        if env.is_null() || text.is_null() {
            return String::new();
        }
        // SAFETY: env/text validity is the caller's contract.
        unsafe {
            let decoded = jni_helpers::jstring_to_string_capped(
                env,
                text,
                jni_helpers::MAX_NATIVE_TEXT_MUTF8_BYTES,
            );
            let _ = jni_helpers::clear_pending_exception(env);
            decoded
                .map(|text| {
                    jni_helpers::truncate_utf8_bytes(text, jni_helpers::MAX_NATIVE_TEXT_BYTES)
                })
                .unwrap_or_default()
        }
    }

    /// `NativeBridge.onTextChanged(int,String,int)` callback.
    ///
    /// # Safety
    /// The JVM invokes this with a valid `env`/`this` and arguments
    /// matching the registered signature.
    unsafe extern "system" fn native_on_text_changed(
        env: *mut JEnv,
        this: JObject,
        field_id: c_int,
        text: JString,
        revision: c_int,
    ) {
        // SAFETY: JVM callback contract per the registered signature.
        unsafe {
            let Some(field) = TextFieldId::from_id(field_id) else {
                return;
            };
            let text = decode_native_text(env, text);
            enqueue_bridge_command(
                env,
                this,
                Command::Input(InputEvent::NativeTextChanged {
                    field,
                    text,
                    revision,
                }),
            );
        }
    }

    /// `NativeBridge.onTextSubmit(int)` callback.
    ///
    /// # Safety
    /// Same JVM callback contract as [`native_on_text_changed`].
    unsafe extern "system" fn native_on_text_submit(
        env: *mut JEnv,
        this: JObject,
        field_id: c_int,
    ) {
        // SAFETY: JVM callback contract per the registered signature.
        unsafe {
            let Some(field) = TextFieldId::from_id(field_id) else {
                return;
            };
            enqueue_bridge_command(
                env,
                this,
                Command::Input(InputEvent::NativeTextSubmit { field }),
            );
        }
    }

    /// `NativeBridge.onTextFocusLost(int,String)` callback.
    ///
    /// # Safety
    /// Same JVM callback contract as [`native_on_text_changed`].
    unsafe extern "system" fn native_on_text_focus_lost(
        env: *mut JEnv,
        this: JObject,
        field_id: c_int,
        text: JString,
    ) {
        // SAFETY: JVM callback contract per the registered signature.
        unsafe {
            let Some(field) = TextFieldId::from_id(field_id) else {
                return;
            };
            let text = decode_native_text(env, text);
            enqueue_bridge_command(
                env,
                this,
                Command::Input(InputEvent::NativeTextFocusLost { field, text }),
            );
        }
    }

    /// `NativeBridge.onInsets(int,int,int,int,int,boolean,float)` callback.
    ///
    /// # Safety
    /// Same JVM callback contract as [`native_on_text_changed`].
    unsafe extern "system" fn native_on_insets(
        env: *mut JEnv,
        this: JObject,
        left: c_int,
        top: c_int,
        right: c_int,
        bottom: c_int,
        ime_bottom: c_int,
        ime_visible: u8,
        density: f32,
    ) {
        // SAFETY: JVM callback contract per the registered signature.
        unsafe {
            enqueue_bridge_command(
                env,
                this,
                Command::NativeInsets {
                    left,
                    top,
                    right,
                    bottom,
                    ime_bottom,
                    ime_visible: ime_visible != 0,
                    density,
                },
            );
        }
    }

    /// Registers the four native callbacks on `NativeBridge`, constructs
    /// one instance for `activity`, and returns its JNI global ref (null,
    /// with the failing stage logged, when any step fails -- the app then
    /// runs without native text fields rather than crashing). Consumes no
    /// text; logs carry no field text or URLs.
    ///
    /// # Safety
    /// `env` must be valid for the calling (main) thread and `activity` a
    /// live ref to the `NativeActivity` instance usable from it.
    unsafe fn create_native_bridge(env: *mut JEnv, activity: JObject) -> JObject {
        // SAFETY: env/activity validity is the caller's contract.
        unsafe {
            if env.is_null() || activity.is_null() {
                log_error("native bridge unavailable: stage=null_env_or_activity");
                return std::ptr::null_mut();
            }
            let class = jni_helpers::load_activity_class(
                env,
                activity,
                jni_helpers::NATIVE_BRIDGE_CLASS_DOT,
            );
            if class.is_null() {
                log_error("native bridge unavailable: stage=find_native_bridge_class");
                return std::ptr::null_mut();
            }
            let strings = (
                CString::new("onTextChanged"),
                CString::new(jni_helpers::NATIVE_BRIDGE_ON_TEXT_CHANGED_SIG),
                CString::new("onTextSubmit"),
                CString::new(jni_helpers::NATIVE_BRIDGE_ON_TEXT_SUBMIT_SIG),
                CString::new("onTextFocusLost"),
                CString::new(jni_helpers::NATIVE_BRIDGE_ON_TEXT_FOCUS_LOST_SIG),
                CString::new("onInsets"),
                CString::new(jni_helpers::NATIVE_BRIDGE_ON_INSETS_SIG),
            );
            let (
                Ok(changed_name),
                Ok(changed_sig),
                Ok(submit_name),
                Ok(submit_sig),
                Ok(lost_name),
                Ok(lost_sig),
                Ok(insets_name),
                Ok(insets_sig),
            ) = strings
            else {
                log_error("native bridge unavailable: stage=native_method_strings");
                jni_helpers::delete_local_ref(env, class);
                return std::ptr::null_mut();
            };
            let methods = [
                JNINativeMethod {
                    name: changed_name.as_ptr(),
                    signature: changed_sig.as_ptr(),
                    fn_ptr: native_on_text_changed as *mut c_void,
                },
                JNINativeMethod {
                    name: submit_name.as_ptr(),
                    signature: submit_sig.as_ptr(),
                    fn_ptr: native_on_text_submit as *mut c_void,
                },
                JNINativeMethod {
                    name: lost_name.as_ptr(),
                    signature: lost_sig.as_ptr(),
                    fn_ptr: native_on_text_focus_lost as *mut c_void,
                },
                JNINativeMethod {
                    name: insets_name.as_ptr(),
                    signature: insets_sig.as_ptr(),
                    fn_ptr: native_on_insets as *mut c_void,
                },
            ];
            if !jni_helpers::register_natives(env, class, &methods) {
                log_error("native bridge unavailable: stage=register_native_bridge_methods");
                jni_helpers::delete_local_ref(env, class);
                return std::ptr::null_mut();
            }
            let ctor = jni_helpers::get_method_id(
                env,
                class,
                "<init>",
                jni_helpers::NATIVE_BRIDGE_CTOR_SIG,
            );
            let instance = if ctor.is_null() {
                std::ptr::null_mut()
            } else {
                jni_helpers::new_object_a(env, class, ctor, &[JValue { l: activity }])
            };
            if instance.is_null() {
                log_error("native bridge unavailable: stage=native_bridge_ctor");
                jni_helpers::delete_local_ref(env, class);
                return std::ptr::null_mut();
            }
            let global = jni_helpers::new_global_ref(env, instance);
            jni_helpers::delete_local_ref(env, instance);
            jni_helpers::delete_local_ref(env, class);
            if global.is_null() {
                log_error("native bridge unavailable: stage=native_bridge_global_ref");
            }
            global
        }
    }

    /// `NativeTextSeam` backed by the Java bridge: attaches the calling
    /// (event) thread per call; the bridge marshals to the UI thread
    /// internally. A null bridge (creation failed) drops calls after a
    /// stage-only log. Text is never logged.
    struct JavaNativeTextBridge {
        vm: *mut JavaVm,
        bridge: JObject,
    }

    impl JavaNativeTextBridge {
        fn call(&self, op: &'static str, f: impl FnOnce(*mut JEnv, JObject) -> bool) -> bool {
            if self.bridge.is_null() {
                log_error(&format!(
                    "native text bridge call dropped: stage=bridge_missing op={op}"
                ));
                return false;
            }
            // SAFETY: vm/bridge come from onCreate; attach is balanced.
            unsafe {
                let Some(env) = jni_helpers::attach_current_thread(self.vm) else {
                    log_error(&format!(
                        "native text bridge call failed: stage=attach_current_thread op={op}"
                    ));
                    return false;
                };
                let ok = f(env, self.bridge);
                jni_helpers::detach_current_thread(self.vm);
                if !ok {
                    log_error(&format!(
                        "native text bridge call failed: stage=jni_invoke op={op}"
                    ));
                }
                ok
            }
        }
    }

    impl jni_helpers::NativeTextSeam for JavaNativeTextBridge {
        fn show_field(
            &mut self,
            field: TextFieldId,
            show: &jni_helpers::NativeFieldShow<'_>,
        ) -> bool {
            self.call("show_field", |env, bridge| {
                let bounded = jni_helpers::truncate_utf8_bytes(
                    show.text.to_string(),
                    jni_helpers::MAX_NATIVE_TEXT_BYTES,
                );
                // SAFETY: env/bridge validity per `call`'s attach contract.
                unsafe {
                    jni_helpers::show_native_field(
                        env,
                        bridge,
                        field.id(),
                        show.x_px,
                        show.y_px,
                        show.w_px,
                        show.h_px,
                        &bounded,
                        show.input_type,
                        show.ime_options,
                        show.text_size_px,
                        show.text_color_argb as i32,
                    )
                }
            })
        }

        fn update_field_rect(
            &mut self,
            field: TextFieldId,
            x_px: i32,
            y_px: i32,
            w_px: i32,
            h_px: i32,
        ) -> bool {
            self.call("update_field_rect", |env, bridge| {
                // SAFETY: env/bridge validity per `call`'s attach contract.
                unsafe {
                    jni_helpers::update_native_field_rect(
                        env,
                        bridge,
                        field.id(),
                        x_px,
                        y_px,
                        w_px,
                        h_px,
                    )
                }
            })
        }

        fn set_field_text(
            &mut self,
            field: TextFieldId,
            text: &str,
            expected_revision: i32,
        ) -> bool {
            self.call("set_field_text", |env, bridge| {
                let bounded = jni_helpers::truncate_utf8_bytes(
                    text.to_string(),
                    jni_helpers::MAX_NATIVE_TEXT_BYTES,
                );
                // SAFETY: env/bridge validity per `call`'s attach contract.
                unsafe {
                    jni_helpers::set_native_field_text(
                        env,
                        bridge,
                        field.id(),
                        &bounded,
                        expected_revision,
                    )
                }
            })
        }

        fn hide_field(&mut self, field: TextFieldId) -> bool {
            self.call("hide_field", |env, bridge| {
                // SAFETY: env/bridge validity per `call`'s attach contract.
                unsafe { jni_helpers::hide_native_field(env, bridge, field.id()) }
            })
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
            // Insets arrive from the Java bridge listener/animation
            // callbacks (registered in the bridge constructor), enqueued
            // on this same command channel; no initial poll is needed.
            let bridge_global = create_native_bridge(env, (*act).clazz);
            if !bridge_global.is_null() {
                match BRIDGE_SINKS.lock() {
                    Ok(mut sinks) => sinks.push((
                        bridge_global as usize,
                        BridgeSink {
                            sender: tx.clone(),
                            wake_write: fds[1],
                        },
                    )),
                    Err(_) => log_error("native bridge unavailable: stage=sink_lock_poisoned"),
                }
            }
            let shared = Arc::new(Mutex::new(SharedInner { window: 0 }));
            let pending_browser_urls = Arc::new(Mutex::new(PendingBrowserQueue::default()));
            let shared_shown = Arc::new(SharedShownNativeField::new());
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
                bridge_global,
                shared_shown: Arc::clone(&shared_shown),
                field_gesture: AtomicBool::new(false),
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
                    // fall back to event-thread browser open.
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
                bridge_global: bridge_global as usize,
                shared_shown,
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
            // No bridge callback may enqueue after this point; the global
            // ref itself is deleted below, after the event thread joined
            // (it may still be calling into the bridge until then).
            remove_bridge_sink(state.bridge_global);
            state.send(Command::Destroy);
            if let Some(handle) = state.thread.take() {
                let _ = handle.join();
            }
            let env = (*act).env;
            if !env.is_null() {
                jni_helpers::delete_global_ref(env, state.bridge_global);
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

    unsafe extern "C" fn cb_on_content_rect_changed(
        _act: *mut ANativeActivity,
        rect: *const ARect,
    ) {
        if !rect.is_null() {
            // SAFETY: rect is a valid framework-provided pointer.
            let rect = unsafe { &*rect };
            log_info(&format!(
                "onContentRectChanged: ({},{})-({},{})",
                rect.left, rect.top, rect.right, rect.bottom
            ));
        }
    }

    unsafe extern "C" fn cb_on_configuration_changed(act: *mut ANativeActivity) {
        // SAFETY: act is framework-provided with our instance attached.
        unsafe {
            if let Some(state) = state_from(act) {
                // Rotation/density change: the event thread re-queries
                // density and resizes with the new dpi + a redraw; insets
                // arrive again from the bridge listener.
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

    /// ALooper callback on the MAIN UI thread for browser-open requests
    /// sent from the event thread via the main-thread pipe. Runs
    /// `Activity.startActivity(Intent.ACTION_VIEW)` strictly on the UI
    /// thread. (IME visibility, insets, and text fields moved to the Java
    /// bridge callbacks, which enqueue on the command channel directly.)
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
        let mut drain_browser = false;
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: buf is valid and the fd is O_NONBLOCK; it is still open
            // because teardown clears the slot before closing it.
            let n = unsafe { read(fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n <= 0 {
                break;
            }
            if buf[..n as usize].contains(&IME_CMD_OPEN_BROWSER) {
                drain_browser = true;
            }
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
    /// While a native text field is shown (shared state published by the
    /// event thread), key events are consumed without forwarding -- the
    /// `EditText` owns them and forwarding would double-input -- except
    /// BACK, which is forwarded (see [`host_forwards_key`]) so `BackKey`
    /// persists/unfocuses/hides when the IME is already hidden; and motion
    /// beginning inside the field rect is consumed for the whole gesture;
    /// touches beginning outside the rect still reach the UI, whose
    /// tap-away handling unfocuses (and hides the field).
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
                    let keycode = AKeyEvent_getKeyCode(event);
                    if !host_forwards_key(state.shared_shown.shown_field_id(), keycode) {
                        return 1;
                    }
                    let action = AKeyEvent_getAction(event);
                    let meta = AKeyEvent_getMetaState(event);
                    match key_event_to_input(action, keycode, meta) {
                        Some(input) => {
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
                        if state.shared_shown.shown_field_id() != 0 {
                            return 1;
                        }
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
                    // Consume gestures that began inside the shown field:
                    // the Down is decided by its point, the rest of that
                    // gesture by `field_gesture` until up/cancel.
                    let (event_x, event_y) = match step {
                        GestureStep::Pointer(index) => (
                            AMotionEvent_getX(event, index),
                            AMotionEvent_getY(event, index),
                        ),
                        _ => (0.0, 0.0),
                    };
                    let (consume, gesture_in_field) = native_field_consumes_motion(
                        masked,
                        event_x,
                        event_y,
                        state.shared_shown.rect_px(),
                        state.field_gesture.load(Ordering::Relaxed),
                    );
                    state
                        .field_gesture
                        .store(gesture_in_field, Ordering::Relaxed);
                    if consume {
                        return 1;
                    }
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

    /// Event-thread dispatch context for one action batch.
    struct ActionDispatch<'a> {
        act: *mut ANativeActivity,
        vm: *mut JavaVm,
        activity_global: JObject,
        ime_write: c_int,
        pending_browser_urls: &'a Arc<Mutex<PendingBrowserQueue>>,
        native_bridge: &'a mut JavaNativeTextBridge,
        native_state: &'a mut NativeFieldHostState,
        shared_shown: &'a SharedShownNativeField,
        /// Display density cached from bridge insets / resize queries;
        /// resolved through `get_display_density` when absent.
        density: Option<f32>,
    }

    impl ActionDispatch<'_> {
        fn density_or_query(&self) -> f32 {
            self.density
                .filter(|density| density.is_finite() && *density > 0.0)
                .unwrap_or_else(|| query_density(self.vm, self.activity_global, 0))
        }
    }

    /// Dispatches platform actions returned by `SpotifastApp::handle_input`.
    /// `OpenBrowser` marshals onto the main UI thread through the pipe when
    /// registered (falling back to event-thread dispatch only if
    /// `pipe2`/`ALooper_addFd` failed at `on_create`); native-text actions
    /// call the Java bridge directly (it marshals to the UI thread).
    fn dispatch_actions(
        actions: &[PlatformAction],
        app: &mut SpotifastApp,
        ctx: &mut ActionDispatch<'_>,
    ) {
        let mut browser = PipeBrowserSeam {
            vm: ctx.vm,
            activity_global: ctx.activity_global,
            ime_write: ctx.ime_write,
            pending_browser_urls: ctx.pending_browser_urls,
        };

        for action in actions {
            if matches!(
                action,
                PlatformAction::ShowNativeTextField { .. }
                    | PlatformAction::HideNativeTextField
                    | PlatformAction::SetNativeTextFieldText { .. }
            ) {
                if !ctx.native_bridge.bridge.is_null() {
                    let _ = dispatch_native_text_action(
                        action,
                        ctx.native_bridge,
                        ctx.native_state,
                        ctx.shared_shown,
                        ctx.density_or_query(),
                    );
                }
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
            if let PlatformAction::RequestExit = action {
                // SAFETY: act is the framework activity recorded at onCreate.
                unsafe {
                    if !ctx.act.is_null() {
                        ANativeActivity_finish(ctx.act);
                    }
                }
            }
        }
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
    /// Returns the density used, for the bridge px conversions.
    fn resize_app_to_surface(
        renderer: &Option<EglGlesRenderer>,
        app: &mut SpotifastApp,
        vm: *mut JavaVm,
        activity_global: JObject,
    ) -> Option<f32> {
        if let Some(active) = renderer {
            // SAFETY: the event thread owns the renderer's GL context.
            if let Some((w, h)) = unsafe { active.query_size() } {
                let dpi = query_density(vm, activity_global, w);
                app.resize(w, h, dpi);
                return Some(dpi);
            }
        }
        None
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
            bridge_global,
            shared_shown,
            rx,
            shared,
        } = args;
        let act = act as *mut ANativeActivity;
        let vm = vm as *mut JavaVm;
        let activity_global = activity_global as JObject;
        let bridge_global = bridge_global as JObject;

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
            // Display density for bridge px conversions, cached from the
            // bridge insets callback and from resize queries.
            let mut density_cache: Option<f32> = None;
            // Native text-field state: last-sent geometry, shown field, and
            // cached per-field text (seed for `showField`).
            let mut native_state = NativeFieldHostState::default();
            let mut native_bridge = JavaNativeTextBridge {
                vm,
                bridge: bridge_global,
            };
            // GLES suppression tracks actual overlay visibility (set after
            // dispatch/sync below), never merely whether the bridge exists.
            app.set_native_text_overlay(false);

            while !destroyed {
                if let Err(e) = sink.reopen_if_disconnected() {
                    log_error(&format!("AAudio reopen failed: {e}"));
                }

                let mut actions: Vec<PlatformAction> = Vec::new();
                let mut commands: Vec<Command> = Vec::new();
                while let Ok(command) = rx.try_recv() {
                    commands.push(command);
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
                            if let Some(density) =
                                resize_app_to_surface(&renderer, &mut app, vm, activity_global)
                            {
                                density_cache = Some(density.clamp(0.5, 4.0));
                            }
                        }
                        Command::RedrawNeeded => {
                            force_frame = true;
                        }
                        Command::NativeInsets {
                            left,
                            top,
                            right,
                            bottom,
                            ime_bottom,
                            ime_visible,
                            density,
                        } => {
                            // Bad density: ignore the event entirely. Otherwise
                            // clamp to match SpotifastApp::resize (0.5..=4.0).
                            if density.is_finite() && density > 0.0 {
                                let clamped = density.clamp(0.5, 4.0);
                                if let Some(insets) = crate::native_insets_to_platform(
                                    left,
                                    top,
                                    right,
                                    bottom,
                                    ime_bottom,
                                    ime_visible,
                                    clamped,
                                ) {
                                    density_cache = Some(clamped);
                                    app.set_insets(insets.stable);
                                    app.set_ime_inset(insets.ime_bottom);
                                    force_frame = true;
                                }
                            }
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
                            if let Some(density) =
                                resize_app_to_surface(&renderer, &mut app, vm, activity_global)
                            {
                                density_cache = Some(density.clamp(0.5, 4.0));
                            }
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
                            let _ = app.handle_input(InputEvent::PointerCancel);
                        }
                        Command::Destroy => {
                            destroyed = true;
                        }
                        Command::Input(event) => {
                            let text_field = match &event {
                                InputEvent::NativeTextChanged { field, .. }
                                | InputEvent::NativeTextFocusLost { field, .. } => Some(*field),
                                _ => None,
                            };
                            actions.extend(app.handle_input(event));
                            // Keep the per-field text cache aligned with the
                            // authoritative filtered UI text, never raw or
                            // stale callback bytes.
                            if let Some(field) = text_field {
                                native_state.set_text(field, app.field_text(field));
                            }
                        }
                        Command::DeepLink(uri) => {
                            if deep_links.accept(&uri) {
                                discard_pending_browser_urls(&pending_browser_urls);
                                retire_buffered_browser_actions(&mut actions);
                                let _ = app.handle_input(InputEvent::PointerCancel);
                                actions.extend(app.handle_input(InputEvent::DeepLink(uri)));
                            }
                        }
                        Command::CallbackRejected => {
                            if deep_links.accept_rejection() {
                                let _ = app.handle_input(InputEvent::PointerCancel);
                                actions.extend(app.handle_input(InputEvent::LoginCallbackRejected));
                            }
                        }
                    }
                }

                if !destroyed && !actions.is_empty() {
                    let mut dispatch_ctx = ActionDispatch {
                        act,
                        vm,
                        activity_global,
                        ime_write,
                        pending_browser_urls: &pending_browser_urls,
                        native_bridge: &mut native_bridge,
                        native_state: &mut native_state,
                        shared_shown: &shared_shown,
                        density: density_cache,
                    };
                    dispatch_actions(&actions, &mut app, &mut dispatch_ctx);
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
                            let mut dispatch_ctx = ActionDispatch {
                                act,
                                vm,
                                activity_global,
                                ime_write,
                                pending_browser_urls: &pending_browser_urls,
                                native_bridge: &mut native_bridge,
                                native_state: &mut native_state,
                                shared_shown: &shared_shown,
                                density: density_cache,
                            };
                            dispatch_actions(&pending, &mut app, &mut dispatch_ctx);
                        }
                    }
                }
                // Per-frame native-field geometry sync: the only
                // show/update/hide source besides explicit UI actions.
                if !destroyed && !bridge_global.is_null() {
                    let density = match density_cache {
                        Some(density) => density,
                        None if app.native_text_field_geometry().is_some() => {
                            let queried = query_density(vm, activity_global, 0);
                            if queried > 0.0 && queried.is_finite() {
                                let clamped = queried.clamp(0.5, 4.0);
                                density_cache = Some(clamped);
                                clamped
                            } else {
                                1.0
                            }
                        }
                        None => 1.0,
                    };
                    sync_native_field_geometry(
                        &app,
                        &mut native_bridge,
                        &mut native_state,
                        &shared_shown,
                        density,
                    );
                    app.set_native_text_overlay(shared_shown.shown_field_id() != 0);
                } else {
                    app.set_native_text_overlay(false);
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
        AKEYCODE_A, AKEYCODE_BACK, AKEYCODE_DEL, AKEYCODE_DPAD_LEFT, AKEYCODE_ENTER,
        AKEYCODE_FORWARD_DEL, AKEYCODE_MOVE_HOME, AKEYCODE_PASTE, AKEYCODE_SPACE, AKEYCODE_V,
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
    fn back_is_forwarded_while_shown_but_other_keys_are_consumed() {
        // Shown (non-zero field id): BACK escapes the IME-hidden limbo and
        // reaches BackKey; every other key stays with the EditText.
        assert!(host_forwards_key(1, AKEYCODE_BACK));
        assert!(host_forwards_key(2, AKEYCODE_BACK));
        for keycode in [AKEYCODE_A, AKEYCODE_DEL, AKEYCODE_ENTER, AKEYCODE_SPACE] {
            assert!(
                !host_forwards_key(1, keycode),
                "keycode {keycode} must be consumed while shown"
            );
        }
        // Nothing shown: the hardware path forwards as before.
        assert!(host_forwards_key(0, AKEYCODE_BACK));
        assert!(host_forwards_key(0, AKEYCODE_A));
        // And the forwarded BACK maps to the UI's persist/unfocus/hide path.
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_BACK, 0),
            Some(InputEvent::BackKey)
        );
    }

    #[test]
    fn key_event_hardware_path_is_minimal_and_clipboard_free() {
        // No clipboard routing: Ctrl+letter types the letter (the native
        // EditText owns clipboard shortcuts while a field is shown, and
        // the host consumes its keys before they reach this function).
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_V, AMETA_CTRL_ON),
            Some(InputEvent::TextInput('v'))
        );
        assert_eq!(
            key_event_to_input(AKEY_EVENT_ACTION_DOWN, AKEYCODE_V, 0),
            Some(InputEvent::TextInput('v'))
        );
        // KEYCODE_PASTE and caret keys produce nothing on this path.
        for keycode in [
            AKEYCODE_PASTE,
            AKEYCODE_DPAD_LEFT,
            AKEYCODE_MOVE_HOME,
            AKEYCODE_FORWARD_DEL,
        ] {
            assert_eq!(key_event_to_input(AKEY_EVENT_ACTION_DOWN, keycode, 0), None);
        }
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

    #[derive(Default)]
    struct RecordingNativeText {
        events: Vec<String>,
    }

    impl jni::NativeTextSeam for RecordingNativeText {
        fn show_field(&mut self, field: TextFieldId, show: &jni::NativeFieldShow<'_>) -> bool {
            self.events.push(format!(
                "show:{}:{},{},{},{}:{}:{}:{}:{:.1}:{:x}",
                field.id(),
                show.x_px,
                show.y_px,
                show.w_px,
                show.h_px,
                show.text,
                show.input_type,
                show.ime_options,
                show.text_size_px,
                show.text_color_argb,
            ));
            true
        }

        fn update_field_rect(
            &mut self,
            field: TextFieldId,
            x_px: i32,
            y_px: i32,
            w_px: i32,
            h_px: i32,
        ) -> bool {
            self.events
                .push(format!("rect:{}:{x_px},{y_px},{w_px},{h_px}", field.id()));
            true
        }

        fn set_field_text(
            &mut self,
            field: TextFieldId,
            text: &str,
            expected_revision: i32,
        ) -> bool {
            self.events
                .push(format!("set:{}:{text}:{expected_revision}", field.id()));
            true
        }

        fn hide_field(&mut self, field: TextFieldId) -> bool {
            self.events.push(format!("hide:{}", field.id()));
            true
        }
    }

    fn sample_geometry(field: TextFieldId) -> NativeGeometryPx {
        NativeGeometryPx {
            field,
            x: 20,
            y: 40,
            w: 200,
            h: 30,
            text_size_px: 28.0,
            text_color_argb: 0xff00_0000,
        }
    }

    #[test]
    fn native_text_actions_route_through_seam_and_track_state() {
        let mut seam = RecordingNativeText::default();
        let mut state = NativeFieldHostState::default();
        let shared = SharedShownNativeField::new();
        // Set: forwarded and cached.
        assert!(dispatch_native_text_action(
            &PlatformAction::SetNativeTextFieldText {
                field: TextFieldId::ClientId,
                text: "id-1".to_string(),
                expected_revision: 0,
            },
            &mut seam,
            &mut state,
            &shared,
            2.0,
        ));
        // Show at density 2: dp rect doubles, cached text seeds the field.
        assert!(dispatch_native_text_action(
            &PlatformAction::ShowNativeTextField {
                field: TextFieldId::ClientId,
                x: 10.0,
                y: 20.0,
                w: 100.0,
                h: 15.0,
                text_size_dp: 14.0,
                text_color_argb: 0xff00_0000,
            },
            &mut seam,
            &mut state,
            &shared,
            2.0,
        ));
        assert_eq!(shared.shown_field_id(), 1);
        assert_eq!(shared.rect_px(), Some((20, 40, 220, 70)));
        // Switching fields hides the previous one first.
        assert!(dispatch_native_text_action(
            &PlatformAction::ShowNativeTextField {
                field: TextFieldId::Search,
                x: 10.0,
                y: 20.0,
                w: 100.0,
                h: 15.0,
                text_size_dp: 14.0,
                text_color_argb: 0xff00_0000,
            },
            &mut seam,
            &mut state,
            &shared,
            2.0,
        ));
        assert_eq!(shared.shown_field_id(), 2);
        // Hide clears the shared state; a second Hide (nothing tracked)
        // hides both fields defensively.
        assert!(dispatch_native_text_action(
            &PlatformAction::HideNativeTextField,
            &mut seam,
            &mut state,
            &shared,
            2.0,
        ));
        assert_eq!(shared.shown_field_id(), 0);
        assert_eq!(shared.rect_px(), None);
        assert!(dispatch_native_text_action(
            &PlatformAction::HideNativeTextField,
            &mut seam,
            &mut state,
            &shared,
            2.0,
        ));
        // Non-native actions are not handled here.
        assert!(!dispatch_native_text_action(
            &PlatformAction::RequestExit,
            &mut seam,
            &mut state,
            &shared,
            2.0,
        ));
        assert_eq!(
            seam.events,
            vec![
                "set:1:id-1:0",
                "show:1:20,40,200,30:id-1:524289:6:28.0:ff000000",
                "hide:1",
                "show:2:20,40,200,30::1:3:28.0:ff000000",
                "hide:2",
                "hide:1",
                "hide:2",
            ]
        );
    }

    #[test]
    fn plan_native_sync_diffs_field_rect_and_style() {
        let client = sample_geometry(TextFieldId::ClientId);
        let mut moved = client;
        moved.x = 30;
        let mut restyled = client;
        restyled.text_size_px = 32.0;
        let search = sample_geometry(TextFieldId::Search);
        assert_eq!(plan_native_sync(None, None), NativeSyncPlan::None);
        assert_eq!(
            plan_native_sync(None, Some(&client)),
            NativeSyncPlan::Show { geometry: client }
        );
        assert_eq!(
            plan_native_sync(Some(&client), None),
            NativeSyncPlan::Hide {
                field: TextFieldId::ClientId
            }
        );
        assert_eq!(
            plan_native_sync(Some(&client), Some(&client)),
            NativeSyncPlan::None
        );
        assert_eq!(
            plan_native_sync(Some(&client), Some(&moved)),
            NativeSyncPlan::UpdateRect { geometry: moved }
        );
        // Style change cannot be expressed as a rect update: re-show.
        assert_eq!(
            plan_native_sync(Some(&client), Some(&restyled)),
            NativeSyncPlan::Show { geometry: restyled }
        );
        assert_eq!(
            plan_native_sync(Some(&client), Some(&search)),
            NativeSyncPlan::Show { geometry: search }
        );
    }

    #[test]
    fn apply_native_sync_plan_publishes_and_hides() {
        let mut seam = RecordingNativeText::default();
        let mut state = NativeFieldHostState::default();
        let shared = SharedShownNativeField::new();
        state.set_text(TextFieldId::Search, "query".to_string());
        let geometry = sample_geometry(TextFieldId::Search);
        apply_native_sync_plan(
            NativeSyncPlan::Show { geometry },
            &mut seam,
            &mut state,
            &shared,
        );
        assert_eq!(shared.shown_field_id(), 2);
        assert_eq!(shared.rect_px(), Some((20, 40, 220, 70)));
        let mut moved = geometry;
        moved.y = 50;
        apply_native_sync_plan(
            NativeSyncPlan::UpdateRect { geometry: moved },
            &mut seam,
            &mut state,
            &shared,
        );
        assert_eq!(shared.rect_px(), Some((20, 50, 220, 80)));
        apply_native_sync_plan(
            NativeSyncPlan::Hide {
                field: TextFieldId::Search,
            },
            &mut seam,
            &mut state,
            &shared,
        );
        assert_eq!(shared.shown_field_id(), 0);
        assert_eq!(shared.rect_px(), None);
        assert_eq!(
            seam.events,
            vec![
                "show:2:20,40,200,30:query:1:3:28.0:ff000000",
                "rect:2:20,50,200,30",
                "hide:2",
            ]
        );
    }

    #[test]
    fn sync_geometry_hides_when_the_ui_reports_no_focused_field() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "spotifast-android-sync-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A fresh app has no focused field, so geometry is None (pinned):
        // a previously shown field must be hidden.
        let app = SpotifastApp::new(dir.clone());
        let mut seam = RecordingNativeText::default();
        let mut state = NativeFieldHostState::default();
        let shared = SharedShownNativeField::new();
        let geometry = sample_geometry(TextFieldId::Search);
        state.last = Some(geometry);
        state.shown = Some(TextFieldId::Search);
        shared.publish(&geometry);
        sync_native_field_geometry(&app, &mut seam, &mut state, &shared, 2.0);
        assert_eq!(seam.events, vec!["hide:2"]);
        assert_eq!(shared.shown_field_id(), 0);
        assert_eq!(shared.rect_px(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_hide_stays_pending_until_accepted() {
        struct RejectHide(usize);
        impl jni::NativeTextSeam for RejectHide {
            fn show_field(&mut self, _: TextFieldId, _: &jni::NativeFieldShow<'_>) -> bool {
                true
            }
            fn update_field_rect(
                &mut self,
                _: TextFieldId,
                _: i32,
                _: i32,
                _: i32,
                _: i32,
            ) -> bool {
                true
            }
            fn set_field_text(&mut self, _: TextFieldId, _: &str, _: i32) -> bool {
                true
            }
            fn hide_field(&mut self, _: TextFieldId) -> bool {
                self.0 += 1;
                self.0 > 1
            }
        }
        let mut seam = RejectHide(0);
        let mut state = NativeFieldHostState::default();
        let shared = SharedShownNativeField::new();
        let geometry = sample_geometry(TextFieldId::Search);
        state.last = Some(geometry);
        state.shown = Some(TextFieldId::Search);
        shared.publish(&geometry);

        apply_native_sync_plan(
            NativeSyncPlan::Hide {
                field: TextFieldId::Search,
            },
            &mut seam,
            &mut state,
            &shared,
        );
        assert_eq!(state.shown, Some(TextFieldId::Search));
        assert_eq!(shared.shown_field_id(), TextFieldId::Search.id());

        apply_native_sync_plan(
            NativeSyncPlan::Hide {
                field: TextFieldId::Search,
            },
            &mut seam,
            &mut state,
            &shared,
        );
        assert_eq!(state.shown, None);
        assert_eq!(shared.shown_field_id(), 0);
        assert_eq!(seam.0, 2);
    }

    #[test]
    fn native_insets_convert_and_gate_the_ime_component() {
        let visible =
            native_insets_to_platform(50, 25, -3, 100, 250, true, 2.5).expect("valid density");
        assert_eq!(visible.stable.left, 20.0);
        assert_eq!(visible.stable.top, 10.0);
        assert_eq!(visible.stable.right, 0.0);
        assert_eq!(visible.stable.bottom, 40.0);
        assert_eq!(visible.ime_bottom, 100.0);
        // Hidden IME zeroes only its own component.
        let hidden =
            native_insets_to_platform(50, 25, -3, 100, 250, false, 2.5).expect("valid density");
        assert_eq!(hidden.ime_bottom, 0.0);
        assert_eq!(hidden.stable.bottom, 40.0);
        assert_eq!(native_insets_to_platform(0, 0, 0, 0, 0, true, 0.0), None);
        assert_eq!(
            native_insets_to_platform(0, 0, 0, 0, 0, true, f32::NAN),
            None
        );
    }

    #[test]
    fn dp_to_px_and_geometry_conversion_round_and_guard() {
        assert_eq!(dp_to_px(10.0, 2.5), 25);
        assert_eq!(dp_to_px(10.4, 1.0), 10);
        assert_eq!(dp_to_px(10.6, 1.0), 11);
        assert_eq!(dp_to_px(-3.0, 2.0), 0);
        assert_eq!(dp_to_px(f32::NAN, 2.0), 0);
        assert_eq!(dp_to_px(10.0, 0.0), 0);
        assert_eq!(dp_to_px(10.0, f32::NAN), 0);
        let geometry = to_native_geometry_px(
            (
                TextFieldId::Search,
                10.0,
                20.0,
                100.0,
                15.0,
                14.0,
                0xff00_0000,
            ),
            2.0,
        );
        assert_eq!(geometry, sample_geometry(TextFieldId::Search));
        // Pinned field ids.
        assert_eq!(TextFieldId::ClientId.id(), 1);
        assert_eq!(TextFieldId::Search.id(), 2);
        assert_eq!(TextFieldId::from_id(1), Some(TextFieldId::ClientId));
        assert_eq!(TextFieldId::from_id(2), Some(TextFieldId::Search));
        assert_eq!(TextFieldId::from_id(0), None);
        assert_eq!(TextFieldId::from_id(3), None);
    }

    #[test]
    fn native_field_input_params_match_android_constants() {
        // TYPE_CLASS_TEXT=1, TYPE_TEXT_FLAG_NO_SUGGESTIONS=524288 (sum
        // 524289), IME_ACTION_DONE=6, IME_ACTION_SEARCH=3 (javap-verified).
        assert_eq!(native_text_field_input(TextFieldId::ClientId), (524_289, 6));
        assert_eq!(native_text_field_input(TextFieldId::Search), (1, 3));
    }

    #[test]
    fn native_field_consumption_covers_in_field_gestures_only() {
        let rect = (20, 40, 220, 70);
        assert!(point_in_rect(20.0, 40.0, rect));
        assert!(point_in_rect(219.9, 69.9, rect));
        assert!(!point_in_rect(220.0, 50.0, rect));
        assert!(!point_in_rect(19.9, 50.0, rect));
        assert!(!point_in_rect(100.0, 70.0, rect));
        // Down inside starts a consumed gesture that runs to up/cancel.
        assert_eq!(
            native_field_consumes_motion(AMOTION_EVENT_ACTION_DOWN, 100.0, 50.0, Some(rect), false),
            (true, true)
        );
        assert_eq!(
            native_field_consumes_motion(AMOTION_EVENT_ACTION_MOVE, 500.0, 500.0, Some(rect), true),
            (true, true)
        );
        assert_eq!(
            native_field_consumes_motion(AMOTION_EVENT_ACTION_UP, 500.0, 500.0, Some(rect), true),
            (true, false)
        );
        assert_eq!(
            native_field_consumes_motion(AMOTION_EVENT_ACTION_CANCEL, 0.0, 0.0, Some(rect), true),
            (true, false)
        );
        // Down outside (tap-away) and no-field gestures stay forwarded.
        assert_eq!(
            native_field_consumes_motion(AMOTION_EVENT_ACTION_DOWN, 300.0, 50.0, Some(rect), false),
            (false, false)
        );
        assert_eq!(
            native_field_consumes_motion(AMOTION_EVENT_ACTION_MOVE, 300.0, 50.0, Some(rect), false),
            (false, false)
        );
        assert_eq!(
            native_field_consumes_motion(AMOTION_EVENT_ACTION_DOWN, 100.0, 50.0, None, false),
            (false, false)
        );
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
            dispatch_browser_action(&PlatformAction::RequestExit, &mut ok_seam),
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
