//! Raw, zero-dependency Android NDK FFI definitions.
//!
//! Every `#[repr(C)]` layout below is pinned by the compile-time assertions
//! and `offset_of!` tests at the bottom of this file. The layouts were
//! recorded byte-for-byte against the NDK 27.2.12479018 sysroot headers (see
//! `/tmp/spotifast-orch/run-001/001-ndk-abi.md`) and are carried unchanged
//! into the NDK 28.2.13676358 build. The module
//! compiles on the Linux host as well so the layout tests run everywhere;
//! the `#[link]` attributes only apply on Android targets.

use std::os::raw::{c_char, c_int, c_void};

// ---------------------------------------------------------------------------
// Opaque handles and JNI scalar types
// ---------------------------------------------------------------------------

/// Opaque `AAssetManager` (`android/asset_manager.h`).
pub enum AAssetManager {}

/// Opaque `ANativeWindow` (`android/native_window.h`).
pub enum ANativeWindow {}

/// Opaque `ALooper` (`android/looper.h`).
pub enum ALooper {}

/// Opaque `AInputQueue` (`android/input.h`).
pub enum AInputQueue {}

/// Opaque `AInputEvent` (`android/input.h`).
pub enum AInputEvent {}

/// Opaque `AAudioStream` (`aaudio/AAudio.h`, API >= 26).
pub enum AAudioStream {}

/// Opaque `AAudioStreamBuilder` (`aaudio/AAudio.h`, API >= 26).
pub enum AAudioStreamBuilder {}

/// `jobject` / `jclass` / `jstring` handles are opaque pointers.
pub type JObject = *mut c_void;
/// A Java class handle (a `jobject`).
pub type JClass = JObject;
/// A Java string handle (a `jobject`).
pub type JString = JObject;
/// Opaque method-id handle.
pub type JMethodId = *mut c_void;
/// Opaque field-id handle.
pub type JFieldId = *mut c_void;

/// JNI `jvalue` union passed to the `*MethodA` table entries (8 bytes).
///
/// Using the `A` variants with an explicit `jvalue` array avoids Rust's
/// unstable C-variadic function pointers.
#[repr(C)]
pub union JValue {
    /// `jboolean`.
    pub z: u8,
    /// `jbyte`.
    pub b: i8,
    /// `jchar`.
    pub c: u16,
    /// `jshort`.
    pub s: i16,
    /// `jint`.
    pub i: c_int,
    /// `jlong`.
    pub j: i64,
    /// `jfloat`.
    pub f: f32,
    /// `jdouble`.
    pub d: f64,
    /// `jobject`.
    pub l: JObject,
}

/// `JNINativeMethod` (`jni.h`, sizeof = 24 on 64-bit): one method registered
/// with `RegisterNatives`. The strings must outlive the registration call.
#[repr(C)]
pub struct JNINativeMethod {
    /// Method name (e.g. `onTextChanged`).
    pub name: *const c_char,
    /// JNI signature (e.g. `(ILjava/lang/String;)V`).
    pub signature: *const c_char,
    /// Native function pointer (stored as `void*` per `jni.h`).
    pub fn_ptr: *mut c_void,
}

// ---------------------------------------------------------------------------
// ANativeActivity / callbacks / ARect / ANativeWindow_Buffer
// ---------------------------------------------------------------------------

/// `ANativeActivity` (`android/native_activity.h`, sizeof = 80, align = 8).
#[repr(C)]
pub struct ANativeActivity {
    /// Offset 0: framework-owned callbacks (mutate fields, never the pointer).
    pub callbacks: *mut ANativeActivityCallbacks,
    /// Offset 8.
    pub vm: *mut JavaVm,
    /// Offset 16: main thread only.
    pub env: *mut JEnv,
    /// Offset 24: actually the `NativeActivity` *instance* (misnamed `clazz`).
    pub clazz: JObject,
    /// Offset 32: NUL-terminated application-private data path.
    pub internal_data_path: *const c_char,
    /// Offset 40: NUL-terminated external data path.
    pub external_data_path: *const c_char,
    /// Offset 48 (+4 bytes padding).
    pub sdk_version: c_int,
    /// Offset 56: application-owned user pointer (we store our `AppState`).
    pub instance: *mut c_void,
    /// Offset 64.
    pub asset_manager: *mut AAssetManager,
    /// Offset 72: NUL-terminated expansion-file path.
    pub obb_path: *const c_char,
}

/// `ANativeActivityCallbacks` (`android/native_activity.h`, sizeof = 128).
///
/// All callbacks run on the framework main thread and default to `NULL`.
#[repr(C)]
pub struct ANativeActivityCallbacks {
    /// +0
    pub on_start: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    /// +8
    pub on_resume: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    /// +16; returned buffer must be `malloc`'d (we return NULL / size 0).
    pub on_save_instance_state:
        Option<unsafe extern "C" fn(*mut ANativeActivity, *mut usize) -> *mut c_void>,
    /// +24
    pub on_pause: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    /// +32
    pub on_stop: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    /// +40
    pub on_destroy: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    /// +48
    pub on_window_focus_changed: Option<unsafe extern "C" fn(*mut ANativeActivity, c_int)>,
    /// +56
    pub on_native_window_created:
        Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    /// +64
    pub on_native_window_resized:
        Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    /// +72
    pub on_native_window_redraw_needed:
        Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    /// +80
    pub on_native_window_destroyed:
        Option<unsafe extern "C" fn(*mut ANativeActivity, *mut ANativeWindow)>,
    /// +88
    pub on_input_queue_created:
        Option<unsafe extern "C" fn(*mut ANativeActivity, *mut AInputQueue)>,
    /// +96
    pub on_input_queue_destroyed:
        Option<unsafe extern "C" fn(*mut ANativeActivity, *mut AInputQueue)>,
    /// +104
    pub on_content_rect_changed: Option<unsafe extern "C" fn(*mut ANativeActivity, *const ARect)>,
    /// +112
    pub on_configuration_changed: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
    /// +120
    pub on_low_memory: Option<unsafe extern "C" fn(*mut ANativeActivity)>,
}

impl ANativeActivityCallbacks {
    /// All-NULL callbacks table (framework fills defaults for unset fields).
    pub fn nulls() -> Self {
        Self {
            on_start: None,
            on_resume: None,
            on_save_instance_state: None,
            on_pause: None,
            on_stop: None,
            on_destroy: None,
            on_window_focus_changed: None,
            on_native_window_created: None,
            on_native_window_resized: None,
            on_native_window_redraw_needed: None,
            on_native_window_destroyed: None,
            on_input_queue_created: None,
            on_input_queue_destroyed: None,
            on_content_rect_changed: None,
            on_configuration_changed: None,
            on_low_memory: None,
        }
    }
}

/// `ARect` (`android/rect.h`, sizeof = 16, align = 4).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ARect {
    /// +0
    pub left: c_int,
    /// +4
    pub top: c_int,
    /// +8
    pub right: c_int,
    /// +12
    pub bottom: c_int,
}

/// `ANativeWindow_Buffer` (`android/native_window.h`, sizeof = 48, align = 8).
#[repr(C)]
pub struct ANativeWindowBuffer {
    /// +0
    pub width: c_int,
    /// +4
    pub height: c_int,
    /// +8
    pub stride: c_int,
    /// +12
    pub format: c_int,
    /// +16
    pub bits: *mut c_void,
    /// +24
    pub reserved: [u32; 6],
}

/// Flags for `ANativeActivity_showSoftInput`.
pub const SHOW_SOFT_INPUT_IMPLICIT: u32 = 1;
/// Flags for `ANativeActivity_showSoftInput`.
pub const SHOW_SOFT_INPUT_FORCED: u32 = 2;
/// Flags for `ANativeActivity_hideSoftInput`.
pub const HIDE_SOFT_INPUT_IMPLICIT_ONLY: u32 = 1;
/// Flags for `ANativeActivity_hideSoftInput`.
pub const HIDE_SOFT_INPUT_NOT_ALWAYS: u32 = 2;

// ---------------------------------------------------------------------------
// ALooper
// ---------------------------------------------------------------------------

/// `ALOOPER_PREPARE_ALLOW_NON_CALLBACKS`.
pub const ALOOPER_PREPARE_ALLOW_NON_CALLBACKS: c_int = 1;
/// `ALooper_pollOnce` woke because of `ALooper_wake`.
pub const ALOOPER_POLL_WAKE: c_int = -1;
/// `ALooper_pollOnce` processed a callback.
pub const ALOOPER_POLL_CALLBACK: c_int = -2;
/// `ALooper_pollOnce` timed out.
pub const ALOOPER_POLL_TIMEOUT: c_int = -3;
/// `ALooper_pollOnce` errored.
pub const ALOOPER_POLL_ERROR: c_int = -4;
/// Looper event: input available.
pub const ALOOPER_EVENT_INPUT: c_int = 1;
/// Looper event: output available.
pub const ALOOPER_EVENT_OUTPUT: c_int = 2;
/// Looper event: error.
pub const ALOOPER_EVENT_ERROR: c_int = 4;
/// `ALooper_callbackFunc`: return 1 to keep the fd registered, 0 to remove it.
pub type ALooperCallback = unsafe extern "C" fn(c_int, c_int, *mut c_void) -> c_int;

// ---------------------------------------------------------------------------
// AInputQueue / AInputEvent constants
// ---------------------------------------------------------------------------

/// `AInputEvent` type: key.
pub const AINPUT_EVENT_TYPE_KEY: c_int = 1;
/// `AInputEvent` type: motion.
pub const AINPUT_EVENT_TYPE_MOTION: c_int = 2;
/// `AInputEvent` type: focus.
pub const AINPUT_EVENT_TYPE_FOCUS: c_int = 3;

/// Key action: down.
pub const AKEY_EVENT_ACTION_DOWN: c_int = 0;
/// Key action: up.
pub const AKEY_EVENT_ACTION_UP: c_int = 1;
/// Key action: multiple (repeat batch).
pub const AKEY_EVENT_ACTION_MULTIPLE: c_int = 2;

/// Motion action mask (`action & AMOTION_EVENT_ACTION_MASK`).
pub const AMOTION_EVENT_ACTION_MASK: c_int = 0xff;
/// Motion action: index of the pointer that went down/up lives in this field.
pub const AMOTION_EVENT_ACTION_POINTER_INDEX_MASK: c_int = 0xff00;
/// Motion action: shift of [`AMOTION_EVENT_ACTION_POINTER_INDEX_MASK`].
pub const AMOTION_EVENT_ACTION_POINTER_INDEX_SHIFT: c_int = 8;
/// Motion action: secondary pointer(s) went down.
pub const AMOTION_EVENT_ACTION_POINTER_DOWN: c_int = 5;
/// Down.
pub const AMOTION_EVENT_ACTION_DOWN: c_int = 0;
/// Up.
pub const AMOTION_EVENT_ACTION_UP: c_int = 1;
/// Move.
pub const AMOTION_EVENT_ACTION_MOVE: c_int = 2;
/// Cancel (treat like up: the gesture stream is over).
pub const AMOTION_EVENT_ACTION_CANCEL: c_int = 3;
/// Pointer down.
pub const AMOTION_EVENT_ACTION_POINTER_UP: c_int = 6;
/// Scroll (mouse wheel / axis scroll).
pub const AMOTION_EVENT_ACTION_SCROLL: c_int = 8;

/// Motion axis: X.
pub const AMOTION_EVENT_AXIS_X: c_int = 0;
/// Motion axis: Y.
pub const AMOTION_EVENT_AXIS_Y: c_int = 1;
/// Motion axis: vertical scroll.
pub const AMOTION_EVENT_AXIS_VSCROLL: c_int = 9;
/// Motion axis: horizontal scroll.
pub const AMOTION_EVENT_AXIS_HSCROLL: c_int = 10;

/// Input source: keyboard.
pub const AINPUT_SOURCE_KEYBOARD: c_int = 0x101;
/// Input source: touchscreen.
pub const AINPUT_SOURCE_TOUCHSCREEN: c_int = 0x1002;
/// Input source: mouse.
pub const AINPUT_SOURCE_MOUSE: c_int = 0x2002;

/// Meta state: shift on (either side).
pub const AMETA_SHIFT_ON: c_int = 0x01;
/// Meta state: left shift on.
pub const AMETA_SHIFT_LEFT_ON: c_int = 0x40;
/// Meta state: right shift on.
pub const AMETA_SHIFT_RIGHT_ON: c_int = 0x80;
/// Meta state: ctrl on (either side; verified against `android.jar`).
pub const AMETA_CTRL_ON: c_int = 0x1000;
/// Meta state: left ctrl on.
pub const AMETA_CTRL_LEFT_ON: c_int = 0x2000;
/// Meta state: right ctrl on.
pub const AMETA_CTRL_RIGHT_ON: c_int = 0x4000;
/// Meta state: any ctrl flag (`ON | LEFT_ON | RIGHT_ON`).
pub const AMETA_CTRL_MASK: c_int = AMETA_CTRL_ON | AMETA_CTRL_LEFT_ON | AMETA_CTRL_RIGHT_ON;

/// `AKEYCODE_BACK`.
pub const AKEYCODE_BACK: c_int = 4;
/// `AKEYCODE_TAB`.
pub const AKEYCODE_TAB: c_int = 61;
/// `AKEYCODE_SPACE`.
pub const AKEYCODE_SPACE: c_int = 62;
/// `AKEYCODE_ENTER`.
pub const AKEYCODE_ENTER: c_int = 66;
/// `AKEYCODE_NUMPAD_ENTER`.
pub const AKEYCODE_NUMPAD_ENTER: c_int = 160;
/// `AKEYCODE_DEL` (backspace).
pub const AKEYCODE_DEL: c_int = 67;
/// `AKEYCODE_ESCAPE`.
pub const AKEYCODE_ESCAPE: c_int = 111;
/// `AKEYCODE_0` (digits run 0-9 = codes 7..=16).
pub const AKEYCODE_0: c_int = 7;
/// `AKEYCODE_A` (letters run A-Z = codes 29..=54).
pub const AKEYCODE_A: c_int = 29;
/// `AKEYCODE_V` (verified against `android.jar`).
pub const AKEYCODE_V: c_int = 50;
/// `AKEYCODE_C` (verified against `android.jar`).
pub const AKEYCODE_C: c_int = 31;
/// `AKEYCODE_X` (verified against `android.jar`).
pub const AKEYCODE_X: c_int = 52;
/// `AKEYCODE_PASTE` (verified against `android.jar`).
pub const AKEYCODE_PASTE: c_int = 279;
/// `AKEYCODE_DPAD_LEFT` (verified against `android.jar`); hardware-keyboard
/// cursor-left arrives as this keycode.
pub const AKEYCODE_DPAD_LEFT: c_int = 21;
/// `AKEYCODE_DPAD_RIGHT` (verified against `android.jar`).
pub const AKEYCODE_DPAD_RIGHT: c_int = 22;
/// `AKEYCODE_MOVE_HOME` (verified against `android.jar`).
pub const AKEYCODE_MOVE_HOME: c_int = 122;
/// `AKEYCODE_MOVE_END` (verified against `android.jar`).
pub const AKEYCODE_MOVE_END: c_int = 123;
/// `AKEYCODE_FORWARD_DEL` (verified against `android.jar`).
pub const AKEYCODE_FORWARD_DEL: c_int = 112;
/// `AKEYCODE_GRAVE` (backtick).
pub const AKEYCODE_GRAVE: c_int = 68;
/// `AKEYCODE_MINUS`.
pub const AKEYCODE_MINUS: c_int = 69;
/// `AKEYCODE_EQUALS`.
pub const AKEYCODE_EQUALS: c_int = 70;
/// `AKEYCODE_LEFT_BRACKET`.
pub const AKEYCODE_LEFT_BRACKET: c_int = 71;
/// `AKEYCODE_RIGHT_BRACKET`.
pub const AKEYCODE_RIGHT_BRACKET: c_int = 72;
/// `AKEYCODE_SEMICOLON`.
pub const AKEYCODE_SEMICOLON: c_int = 74;
/// `AKEYCODE_APOSTROPHE`.
pub const AKEYCODE_APOSTROPHE: c_int = 75;
/// `AKEYCODE_SLASH`.
pub const AKEYCODE_SLASH: c_int = 76;
/// `AKEYCODE_COMMA`.
pub const AKEYCODE_COMMA: c_int = 55;
/// `AKEYCODE_PERIOD`.
pub const AKEYCODE_PERIOD: c_int = 56;

// ---------------------------------------------------------------------------
// ANativeWindow constants
// ---------------------------------------------------------------------------

/// `AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM` (legacy `RGBA_8888`).
pub const AHARDWAREBUFFER_FORMAT_R8G8B8A8_UNORM: c_int = 1;
/// `AHARDWAREBUFFER_FORMAT_R8G8B8X8_UNORM` (legacy `RGBX_8888`).
pub const AHARDWAREBUFFER_FORMAT_R8G8B8X8_UNORM: c_int = 2;

// ---------------------------------------------------------------------------
// AAudio constants (API >= 26)
// ---------------------------------------------------------------------------

/// `AAUDIO_UNSPECIFIED`.
pub const AAUDIO_UNSPECIFIED: c_int = 0;
/// `AAUDIO_DIRECTION_OUTPUT`.
pub const AAUDIO_DIRECTION_OUTPUT: c_int = 0;
/// `AAUDIO_DIRECTION_INPUT`.
pub const AAUDIO_DIRECTION_INPUT: c_int = 1;
/// `AAUDIO_FORMAT_INVALID`.
pub const AAUDIO_FORMAT_INVALID: c_int = -1;
/// `AAUDIO_FORMAT_UNSPECIFIED`.
pub const AAUDIO_FORMAT_UNSPECIFIED: c_int = 0;
/// `AAUDIO_FORMAT_PCM_I16`.
pub const AAUDIO_FORMAT_PCM_I16: c_int = 1;
/// `AAUDIO_FORMAT_PCM_FLOAT`.
pub const AAUDIO_FORMAT_PCM_FLOAT: c_int = 2;
/// `AAUDIO_SHARING_MODE_EXCLUSIVE`.
pub const AAUDIO_SHARING_MODE_EXCLUSIVE: c_int = 0;
/// `AAUDIO_SHARING_MODE_SHARED`.
pub const AAUDIO_SHARING_MODE_SHARED: c_int = 1;
/// `AAUDIO_PERFORMANCE_MODE_NONE`.
pub const AAUDIO_PERFORMANCE_MODE_NONE: c_int = 10;
/// `AAUDIO_PERFORMANCE_MODE_POWER_SAVING`.
pub const AAUDIO_PERFORMANCE_MODE_POWER_SAVING: c_int = 11;
/// `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY`.
pub const AAUDIO_PERFORMANCE_MODE_LOW_LATENCY: c_int = 12;
/// `AAUDIO_USAGE_MEDIA` (setter available since API 28).
pub const AAUDIO_USAGE_MEDIA: c_int = 1;
/// `AAUDIO_CONTENT_TYPE_MUSIC` (setter available since API 28).
pub const AAUDIO_CONTENT_TYPE_MUSIC: c_int = 2;
/// `AAUDIO_OK`.
pub const AAUDIO_OK: c_int = 0;
/// `AAUDIO_CALLBACK_RESULT_CONTINUE`.
pub const AAUDIO_CALLBACK_RESULT_CONTINUE: c_int = 0;
/// `AAUDIO_CALLBACK_RESULT_STOP`.
pub const AAUDIO_CALLBACK_RESULT_STOP: c_int = 1;
/// `AAUDIO_ERROR_DISCONNECTED`.
pub const AAUDIO_ERROR_DISCONNECTED: c_int = -899;
/// `AAUDIO_ERROR_INVALID_STATE`.
pub const AAUDIO_ERROR_INVALID_STATE: c_int = -895;
/// `AAUDIO_ERROR_UNAVAILABLE`.
pub const AAUDIO_ERROR_UNAVAILABLE: c_int = -889;

/// AAudio RT-safe data callback (`AAudioStream_dataCallback`).
pub type AAudioDataCallback =
    extern "C" fn(*mut AAudioStream, *mut c_void, *mut c_void, c_int) -> c_int;
/// AAudio error callback (`AAudioStream_errorCallback`): must only signal
/// another thread; never stop/close the stream from here.
pub type AAudioErrorCallback = extern "C" fn(*mut AAudioStream, *mut c_void, c_int);

// ---------------------------------------------------------------------------
// JNIEnv / JavaVM vtables
// ---------------------------------------------------------------------------

/// `JNI_VERSION_1_6`.
pub const JNI_VERSION_1_6: c_int = 0x0001_0006;
/// `JNI_OK`.
pub const JNI_OK: c_int = 0;
/// `JNI_FALSE`.
pub const JNI_FALSE: u8 = 0;
/// `JNI_TRUE`.
pub const JNI_TRUE: u8 = 1;

/// `GetVersion` slot (+0x020).
pub type JniGetVersion = unsafe extern "C" fn(*mut JEnv) -> c_int;
/// `FindClass` slot (+0x030).
pub type JniFindClass = unsafe extern "C" fn(*mut JEnv, *const c_char) -> JClass;
/// `ExceptionOccurred` slot (+0x078, index 15).
pub type JniExceptionOccurred = unsafe extern "C" fn(*mut JEnv) -> JObject;
/// `ExceptionClear` slot (+0x088).
pub type JniExceptionClear = unsafe extern "C" fn(*mut JEnv);
/// `NewGlobalRef` slot (+0x0a8).
pub type JniNewGlobalRef = unsafe extern "C" fn(*mut JEnv, JObject) -> JObject;
/// `DeleteGlobalRef` slot (+0x0b0).
pub type JniDeleteGlobalRef = unsafe extern "C" fn(*mut JEnv, JObject);
/// `DeleteLocalRef` slot (+0x0b8).
pub type JniDeleteLocalRef = unsafe extern "C" fn(*mut JEnv, JObject);
/// `IsSameObject` slot (+0x0c0, index 24).
pub type JniIsSameObject = unsafe extern "C" fn(*mut JEnv, JObject, JObject) -> u8;
/// `RegisterNatives` slot (+0x6b8, index 215).
pub type JniRegisterNatives =
    unsafe extern "C" fn(*mut JEnv, JClass, *const JNINativeMethod, c_int) -> c_int;
/// `NewObjectA` slot (+0x0f0, index 30).
pub type JniNewObjectA =
    unsafe extern "C" fn(*mut JEnv, JClass, JMethodId, *const JValue) -> JObject;
/// `GetObjectClass` slot (+0x0f8).
pub type JniGetObjectClass = unsafe extern "C" fn(*mut JEnv, JObject) -> JClass;
/// `GetMethodID` slot (+0x108).
pub type JniGetMethodId =
    unsafe extern "C" fn(*mut JEnv, JClass, *const c_char, *const c_char) -> JMethodId;
/// `CallObjectMethodA` slot (+0x120).
pub type JniCallObjectMethodA =
    unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const JValue) -> JObject;
/// `CallBooleanMethodA` slot (+0x138, index 39).
pub type JniCallBooleanMethodA =
    unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const JValue) -> u8;
/// `CallIntMethodA` slot (+0x198, index 51).
pub type JniCallIntMethodA =
    unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const JValue) -> c_int;
/// `CallVoidMethodA` slot (+0x1f8).
pub type JniCallVoidMethodA = unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const JValue);
/// `GetFieldID` slot (+0x2f0, index 94).
pub type JniGetFieldId =
    unsafe extern "C" fn(*mut JEnv, JClass, *const c_char, *const c_char) -> JFieldId;
/// `GetIntField` slot (+0x320, index 100).
pub type JniGetIntField = unsafe extern "C" fn(*mut JEnv, JObject, JFieldId) -> c_int;
/// `GetFloatField` slot (+0x330, index 102).
pub type JniGetFloatField = unsafe extern "C" fn(*mut JEnv, JObject, JFieldId) -> f32;
/// `GetStaticMethodID` slot (+0x388, index 113).
pub type JniGetStaticMethodId =
    unsafe extern "C" fn(*mut JEnv, JClass, *const c_char, *const c_char) -> JMethodId;
/// `CallStaticObjectMethodA` slot (+0x3a0, index 116).
pub type JniCallStaticObjectMethodA =
    unsafe extern "C" fn(*mut JEnv, JClass, JMethodId, *const JValue) -> JObject;
/// `CallStaticIntMethodA` slot (+0x418, index 131).
pub type JniCallStaticIntMethodA =
    unsafe extern "C" fn(*mut JEnv, JClass, JMethodId, *const JValue) -> c_int;
/// `NewStringUTF` slot (+0x538).
pub type JniNewStringUtf = unsafe extern "C" fn(*mut JEnv, *const c_char) -> JString;
/// `GetStringUTFChars` slot (+0x548).
pub type JniGetStringUtfChars = unsafe extern "C" fn(*mut JEnv, JString, *mut u8) -> *const c_char;
/// `ReleaseStringUTFChars` slot (+0x550).
pub type JniReleaseStringUtfChars = unsafe extern "C" fn(*mut JEnv, JString, *const c_char);
/// `ExceptionCheck` slot (+0x720).
pub type JniExceptionCheck = unsafe extern "C" fn(*mut JEnv) -> u8;

/// `JNINativeInterface` (233 pointer-sized slots, sizeof = 1864 on 64-bit).
///
/// Only the slots this crate actually calls are typed; the rest are opaque
/// reserved slots kept in their exact positions so every typed field lands
/// on its documented byte offset (verified by tests below).
#[repr(C)]
pub struct JNINativeInterface {
    /// Slots 0..=3 (reserved).
    pub reserved_0_3: [*mut c_void; 4],
    /// Slot 4, +0x020.
    pub get_version: Option<JniGetVersion>,
    /// Slot 5 (reserved).
    pub reserved_5: [*mut c_void; 1],
    /// Slot 6, +0x030.
    pub find_class: Option<JniFindClass>,
    /// Slots 7..=14 (reserved).
    pub reserved_7_14: [*mut c_void; 8],
    /// Slot 15, +0x078.
    pub exception_occurred: Option<JniExceptionOccurred>,
    /// Slot 16, +0x080.
    pub exception_describe: Option<unsafe extern "C" fn(*mut JEnv)>,
    /// Slot 17, +0x088.
    pub exception_clear: Option<JniExceptionClear>,
    /// Slots 18..=20 (reserved).
    pub reserved_18_20: [*mut c_void; 3],
    /// Slot 21, +0x0a8.
    pub new_global_ref: Option<JniNewGlobalRef>,
    /// Slot 22, +0x0b0.
    pub delete_global_ref: Option<JniDeleteGlobalRef>,
    /// Slot 23, +0x0b8.
    pub delete_local_ref: Option<JniDeleteLocalRef>,
    /// Slot 24, +0x0c0.
    pub is_same_object: Option<JniIsSameObject>,
    /// Slots 25..=29 (reserved: AllocObject/NewObject/NewObjectV live here).
    pub reserved_25_29: [*mut c_void; 5],
    /// Slot 30, +0x0f0.
    pub new_object_a: Option<JniNewObjectA>,
    /// Slot 31, +0x0f8.
    pub get_object_class: Option<JniGetObjectClass>,
    /// Slot 32 (reserved).
    pub reserved_32: [*mut c_void; 1],
    /// Slot 33, +0x108.
    pub get_method_id: Option<JniGetMethodId>,
    /// Slot 34, +0x110.
    pub call_object_method:
        Option<unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const JValue) -> JObject>,
    /// Slot 35, +0x118.
    pub call_object_method_v:
        Option<unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const c_void) -> JObject>,
    /// Slot 36, +0x120.
    pub call_object_method_a: Option<JniCallObjectMethodA>,
    /// Slots 37..=38 (reserved).
    pub reserved_37_38: [*mut c_void; 2],
    /// Slot 39, +0x138.
    pub call_boolean_method_a: Option<JniCallBooleanMethodA>,
    /// Slots 40..=50 (reserved).
    pub reserved_40_50: [*mut c_void; 11],
    /// Slot 51, +0x198.
    pub call_int_method_a: Option<JniCallIntMethodA>,
    /// Slots 52..=60 (reserved).
    pub reserved_52_60: [*mut c_void; 9],
    /// Slot 61, +0x1e8.
    pub call_void_method:
        Option<unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const c_void)>,
    /// Slot 62, +0x1f0.
    pub call_void_method_v:
        Option<unsafe extern "C" fn(*mut JEnv, JObject, JMethodId, *const c_void)>,
    /// Slot 63, +0x1f8.
    pub call_void_method_a: Option<JniCallVoidMethodA>,
    /// Slots 64..=93 (reserved).
    pub reserved_64_93: [*mut c_void; 30],
    /// Slot 94, +0x2f0.
    pub get_field_id: Option<JniGetFieldId>,
    /// Slots 95..=99 (reserved).
    pub reserved_95_99: [*mut c_void; 5],
    /// Slot 100, +0x320.
    pub get_int_field: Option<JniGetIntField>,
    /// Slot 101 (reserved).
    pub reserved_101: [*mut c_void; 1],
    /// Slot 102, +0x330.
    pub get_float_field: Option<JniGetFloatField>,
    /// Slots 103..=112 (reserved).
    pub reserved_103_112: [*mut c_void; 10],
    /// Slot 113, +0x388.
    pub get_static_method_id: Option<JniGetStaticMethodId>,
    /// Slots 114..=115 (reserved).
    pub reserved_114_115: [*mut c_void; 2],
    /// Slot 116, +0x3a0.
    pub call_static_object_method_a: Option<JniCallStaticObjectMethodA>,
    /// Slots 117..=130 (reserved).
    pub reserved_117_130: [*mut c_void; 14],
    /// Slot 131, +0x418.
    pub call_static_int_method_a: Option<JniCallStaticIntMethodA>,
    /// Slots 132..=166 (reserved).
    pub reserved_132_166: [*mut c_void; 35],
    /// Slot 167, +0x538.
    pub new_string_utf: Option<JniNewStringUtf>,
    /// Slot 168 (reserved).
    pub reserved_168: [*mut c_void; 1],
    /// Slot 169, +0x548.
    pub get_string_utf_chars: Option<JniGetStringUtfChars>,
    /// Slot 170, +0x550.
    pub release_string_utf_chars: Option<JniReleaseStringUtfChars>,
    /// Slots 171..=214 (reserved).
    pub reserved_171_214: [*mut c_void; 44],
    /// Slot 215, +0x6b8.
    pub register_natives: Option<JniRegisterNatives>,
    /// Slots 216..=227 (reserved).
    pub reserved_216_227: [*mut c_void; 12],
    /// Slot 228, +0x720.
    pub exception_check: Option<JniExceptionCheck>,
    /// Slots 229..=232 (reserved).
    pub reserved_229_232: [*mut c_void; 4],
}

/// `JNIInvokeInterface` (8 slots, sizeof = 64 on 64-bit).
#[repr(C)]
pub struct JNIInvokeInterface {
    /// Slots 0..=2 (reserved).
    pub reserved_0_2: [*mut c_void; 3],
    /// Slot 3, +0x018.
    pub destroy_java_vm: Option<unsafe extern "C" fn(*mut JavaVm) -> c_int>,
    /// Slot 4, +0x020.
    pub attach_current_thread:
        Option<unsafe extern "C" fn(*mut JavaVm, *mut *mut JEnv, *mut c_void) -> c_int>,
    /// Slot 5, +0x028.
    pub detach_current_thread: Option<unsafe extern "C" fn(*mut JavaVm) -> c_int>,
    /// Slot 6, +0x030.
    pub get_env: Option<unsafe extern "C" fn(*mut JavaVm, *mut *mut c_void, c_int) -> c_int>,
    /// Slot 7, +0x038.
    pub attach_current_thread_as_daemon:
        Option<unsafe extern "C" fn(*mut JavaVm, *mut *mut JEnv, *mut c_void) -> c_int>,
}

/// `JNIEnv` (`struct JNIEnv_`): a single pointer to the function table.
#[repr(C)]
pub struct JEnv {
    /// Function table (the `JNINativeInterface`).
    pub functions: *const JNINativeInterface,
}

/// `JavaVM` (`struct JavaVM_`): a single pointer to the invoke table.
#[repr(C)]
pub struct JavaVm {
    /// Function table (the `JNIInvokeInterface`).
    pub functions: *const JNIInvokeInterface,
}

// ---------------------------------------------------------------------------
// EGL (EGL 1.4)
// ---------------------------------------------------------------------------

/// `EGLDisplay` handle.
pub type EglDisplay = *mut c_void;
/// `EGLSurface` handle.
pub type EglSurface = *mut c_void;
/// `EGLContext` handle.
pub type EglContext = *mut c_void;
/// `EGLConfig` handle.
pub type EglConfig = *mut c_void;
/// `EGLint`.
pub type EglInt = c_int;
/// `EGLBoolean`.
pub type EglBoolean = u32;

/// `EGL_FALSE`.
pub const EGL_FALSE: EglBoolean = 0;
/// `EGL_TRUE`.
pub const EGL_TRUE: EglBoolean = 1;
/// `EGL_SUCCESS`.
pub const EGL_SUCCESS: c_int = 0x3000;
/// `EGL_DEFAULT_DISPLAY`.
pub const EGL_DEFAULT_DISPLAY: EglDisplay = std::ptr::null_mut();
/// `EGL_NO_DISPLAY`.
pub const EGL_NO_DISPLAY: EglDisplay = std::ptr::null_mut();
/// `EGL_NO_SURFACE`.
pub const EGL_NO_SURFACE: EglSurface = std::ptr::null_mut();
/// `EGL_NO_CONTEXT`.
pub const EGL_NO_CONTEXT: EglContext = std::ptr::null_mut();
/// `EGL_NONE`.
pub const EGL_NONE: EglInt = 0x3038;
/// `EGL_SURFACE_TYPE`.
pub const EGL_SURFACE_TYPE: EglInt = 0x3033;
/// `EGL_WINDOW_BIT`.
pub const EGL_WINDOW_BIT: EglInt = 0x0004;
/// `EGL_RENDERABLE_TYPE`.
pub const EGL_RENDERABLE_TYPE: EglInt = 0x3040;
/// `EGL_OPENGL_ES2_BIT`.
pub const EGL_OPENGL_ES2_BIT: EglInt = 0x0004;
/// `EGL_OPENGL_ES3_BIT`.
pub const EGL_OPENGL_ES3_BIT: EglInt = 0x0040;
/// `EGL_RED_SIZE`.
pub const EGL_RED_SIZE: EglInt = 0x3024;
/// `EGL_GREEN_SIZE`.
pub const EGL_GREEN_SIZE: EglInt = 0x3023;
/// `EGL_BLUE_SIZE`.
pub const EGL_BLUE_SIZE: EglInt = 0x3022;
/// `EGL_ALPHA_SIZE`.
pub const EGL_ALPHA_SIZE: EglInt = 0x3021;
/// `EGL_DEPTH_SIZE`.
pub const EGL_DEPTH_SIZE: EglInt = 0x3025;
/// `EGL_STENCIL_SIZE`.
pub const EGL_STENCIL_SIZE: EglInt = 0x3026;
/// `EGL_NATIVE_VISUAL_ID`.
pub const EGL_NATIVE_VISUAL_ID: EglInt = 0x302E;
/// `EGL_CONTEXT_CLIENT_VERSION` (same value `EGL_CONTEXT_MAJOR_VERSION`).
pub const EGL_CONTEXT_CLIENT_VERSION: EglInt = 0x3098;
/// `EGL_WIDTH`.
pub const EGL_WIDTH: EglInt = 0x3057;
/// `EGL_HEIGHT`.
pub const EGL_HEIGHT: EglInt = 0x3056;

// ---------------------------------------------------------------------------
// GLES 3.0 constants
// ---------------------------------------------------------------------------

/// `GLenum` / `GLuint` / `GLbitfield`.
pub type GlUint = u32;
/// `GLint` / `GLsizei`.
pub type GlInt = c_int;
/// `GLfloat`.
pub type GlFloat = f32;
/// `GLboolean`.
pub type GlBoolean = u8;
/// `GLsizeiptr` / `GLintptr`.
pub type GlIntPtr = isize;
/// `GLchar`.
pub type GlChar = i8;
/// `GLvoid` pointer (`*const c_void`).
pub type GlVoidPtr = *const c_void;

/// `GL_COLOR_BUFFER_BIT`.
pub const GL_COLOR_BUFFER_BIT: GlUint = 0x4000;
/// `GL_BLEND`.
pub const GL_BLEND: GlUint = 0x0BE2;
/// `GL_SCISSOR_TEST`.
pub const GL_SCISSOR_TEST: GlUint = 0x0C11;
/// `GL_DEPTH_TEST`.
pub const GL_DEPTH_TEST: GlUint = 0x0B71;
/// `GL_CULL_FACE`.
pub const GL_CULL_FACE: GlUint = 0x0B44;
/// `GL_SRC_ALPHA`.
pub const GL_SRC_ALPHA: GlUint = 0x0302;
/// `GL_ONE_MINUS_SRC_ALPHA`.
pub const GL_ONE_MINUS_SRC_ALPHA: GlUint = 0x0303;
/// `GL_ONE`.
pub const GL_ONE: GlUint = 1;
/// `GL_ZERO`.
pub const GL_ZERO: GlUint = 0;
/// `GL_VERTEX_SHADER`.
pub const GL_VERTEX_SHADER: GlUint = 0x8B31;
/// `GL_FRAGMENT_SHADER`.
pub const GL_FRAGMENT_SHADER: GlUint = 0x8B30;
/// `GL_COMPILE_STATUS`.
pub const GL_COMPILE_STATUS: GlUint = 0x8B81;
/// `GL_LINK_STATUS`.
pub const GL_LINK_STATUS: GlUint = 0x8B82;
/// `GL_INFO_LOG_LENGTH`.
pub const GL_INFO_LOG_LENGTH: GlUint = 0x8B84;
/// `GL_ARRAY_BUFFER`.
pub const GL_ARRAY_BUFFER: GlUint = 0x8892;
/// `GL_ELEMENT_ARRAY_BUFFER`.
pub const GL_ELEMENT_ARRAY_BUFFER: GlUint = 0x8893;
/// `GL_STREAM_DRAW`.
pub const GL_STREAM_DRAW: GlUint = 0x88E0;
/// `GL_STATIC_DRAW`.
pub const GL_STATIC_DRAW: GlUint = 0x88E4;
/// `GL_DYNAMIC_DRAW`.
pub const GL_DYNAMIC_DRAW: GlUint = 0x88E8;
/// `GL_TRIANGLES`.
pub const GL_TRIANGLES: GlUint = 0x0004;
/// `GL_FLOAT`.
pub const GL_FLOAT: GlUint = 0x1406;
/// `GL_UNSIGNED_BYTE`.
pub const GL_UNSIGNED_BYTE: GlUint = 0x1401;
/// `GL_UNSIGNED_SHORT`.
pub const GL_UNSIGNED_SHORT: GlUint = 0x1403;
/// `GL_UNSIGNED_INT`.
pub const GL_UNSIGNED_INT: GlUint = 0x1405;
/// `GL_R8`.
pub const GL_R8: GlUint = 0x8229;
/// `GL_RED`.
pub const GL_RED: GlUint = 0x1903;
/// `GL_RGBA`.
pub const GL_RGBA: GlUint = 0x1908;
/// `GL_RGBA8`.
pub const GL_RGBA8: GlUint = 0x8058;
/// `GL_TEXTURE_2D`.
pub const GL_TEXTURE_2D: GlUint = 0x0DE1;
/// `GL_TEXTURE0`.
pub const GL_TEXTURE0: GlUint = 0x84C0;
/// `GL_TEXTURE_MIN_FILTER`.
pub const GL_TEXTURE_MIN_FILTER: GlUint = 0x2801;
/// `GL_TEXTURE_MAG_FILTER`.
pub const GL_TEXTURE_MAG_FILTER: GlUint = 0x2800;
/// `GL_TEXTURE_WRAP_S`.
pub const GL_TEXTURE_WRAP_S: GlUint = 0x2802;
/// `GL_TEXTURE_WRAP_T`.
pub const GL_TEXTURE_WRAP_T: GlUint = 0x2803;
/// `GL_LINEAR`.
pub const GL_LINEAR: GlUint = 0x2601;
/// `GL_NEAREST`.
pub const GL_NEAREST: GlUint = 0x2600;
/// `GL_CLAMP_TO_EDGE`.
pub const GL_CLAMP_TO_EDGE: GlUint = 0x812F;
/// `GL_UNPACK_ALIGNMENT`.
pub const GL_UNPACK_ALIGNMENT: GlUint = 0x0CF5;
/// `GL_RENDERER`.
pub const GL_RENDERER: GlUint = 0x1F01;
/// `GL_VERSION`.
pub const GL_VERSION: GlUint = 0x1F02;
/// `GL_NO_ERROR`.
pub const GL_NO_ERROR: GlUint = 0;
/// `GL_FALSE`.
pub const GL_FALSE: GlBoolean = 0;
/// `GL_TRUE`.
pub const GL_TRUE: GlBoolean = 1;

// ---------------------------------------------------------------------------
// `__android_log_write` priorities
// ---------------------------------------------------------------------------

/// `ANDROID_LOG_VERBOSE`.
pub const ANDROID_LOG_VERBOSE: c_int = 2;
/// `ANDROID_LOG_DEBUG`.
pub const ANDROID_LOG_DEBUG: c_int = 3;
/// `ANDROID_LOG_INFO`.
pub const ANDROID_LOG_INFO: c_int = 4;
/// `ANDROID_LOG_WARN`.
pub const ANDROID_LOG_WARN: c_int = 5;
/// `ANDROID_LOG_ERROR`.
pub const ANDROID_LOG_ERROR: c_int = 6;

// ---------------------------------------------------------------------------
// POSIX pipe helpers (self-pipe wakeup for ALooper)
// ---------------------------------------------------------------------------

/// `O_NONBLOCK` (Linux/Android value).
pub const O_NONBLOCK: c_int = 2048;
/// `O_CLOEXEC` (Linux/Android value).
pub const O_CLOEXEC: c_int = 524288;

// ---------------------------------------------------------------------------
// Extern blocks
// ---------------------------------------------------------------------------

#[cfg_attr(target_os = "android", link(name = "android"))]
extern "C" {
    /// `ANativeActivity_finish`.
    pub fn ANativeActivity_finish(activity: *mut ANativeActivity);
    /// `ANativeActivity_setWindowFormat`.
    pub fn ANativeActivity_setWindowFormat(activity: *mut ANativeActivity, format: c_int);
    /// `ANativeActivity_setWindowFlags`.
    pub fn ANativeActivity_setWindowFlags(activity: *mut ANativeActivity, add: u32, remove: u32);
    /// `ANativeActivity_showSoftInput`.
    pub fn ANativeActivity_showSoftInput(activity: *mut ANativeActivity, flags: u32);
    /// `ANativeActivity_hideSoftInput`.
    pub fn ANativeActivity_hideSoftInput(activity: *mut ANativeActivity, flags: u32);

    /// `ALooper_forThread`.
    pub fn ALooper_forThread() -> *mut ALooper;
    /// `ALooper_prepare`.
    pub fn ALooper_prepare(opts: c_int) -> *mut ALooper;
    /// `ALooper_acquire`.
    pub fn ALooper_acquire(looper: *mut ALooper);
    /// `ALooper_release`.
    pub fn ALooper_release(looper: *mut ALooper);
    /// `ALooper_wake`.
    pub fn ALooper_wake(looper: *mut ALooper);
    /// `ALooper_pollOnce` (use in a loop; never the deprecated `pollAll`).
    pub fn ALooper_pollOnce(
        timeout_ms: c_int,
        out_fd: *mut c_int,
        out_events: *mut c_int,
        out_data: *mut *mut c_void,
    ) -> c_int;
    /// `ALooper_addFd`.
    pub fn ALooper_addFd(
        looper: *mut ALooper,
        fd: c_int,
        ident: c_int,
        events: c_int,
        callback: Option<ALooperCallback>,
        data: *mut c_void,
    ) -> c_int;
    /// `ALooper_removeFd`.
    pub fn ALooper_removeFd(looper: *mut ALooper, fd: c_int) -> c_int;

    /// `AInputQueue_attachLooper` (callback is an `ALooper_callbackFunc`).
    pub fn AInputQueue_attachLooper(
        queue: *mut AInputQueue,
        looper: *mut ALooper,
        ident: c_int,
        callback: Option<ALooperCallback>,
        data: *mut c_void,
    );
    /// `AInputQueue_detachLooper`.
    pub fn AInputQueue_detachLooper(queue: *mut AInputQueue);
    /// `AInputQueue_hasEvents`.
    pub fn AInputQueue_hasEvents(queue: *mut AInputQueue) -> c_int;
    /// `AInputQueue_getEvent`.
    pub fn AInputQueue_getEvent(queue: *mut AInputQueue, out_event: *mut *mut AInputEvent)
        -> c_int;
    /// `AInputQueue_preDispatchEvent`.
    pub fn AInputQueue_preDispatchEvent(queue: *mut AInputQueue, event: *mut AInputEvent) -> c_int;
    /// `AInputQueue_finishEvent`.
    pub fn AInputQueue_finishEvent(
        queue: *mut AInputQueue,
        event: *mut AInputEvent,
        handled: c_int,
    );

    /// `AInputEvent_getType`.
    pub fn AInputEvent_getType(event: *const AInputEvent) -> c_int;
    /// `AInputEvent_getDeviceId`.
    pub fn AInputEvent_getDeviceId(event: *const AInputEvent) -> c_int;
    /// `AInputEvent_getSource`.
    pub fn AInputEvent_getSource(event: *const AInputEvent) -> c_int;

    /// `AKeyEvent_getAction`.
    pub fn AKeyEvent_getAction(event: *const AInputEvent) -> c_int;
    /// `AKeyEvent_getFlags`.
    pub fn AKeyEvent_getFlags(event: *const AInputEvent) -> c_int;
    /// `AKeyEvent_getKeyCode`.
    pub fn AKeyEvent_getKeyCode(event: *const AInputEvent) -> c_int;
    /// `AKeyEvent_getScanCode`.
    pub fn AKeyEvent_getScanCode(event: *const AInputEvent) -> c_int;
    /// `AKeyEvent_getMetaState`.
    pub fn AKeyEvent_getMetaState(event: *const AInputEvent) -> c_int;
    /// `AKeyEvent_getRepeatCount`.
    pub fn AKeyEvent_getRepeatCount(event: *const AInputEvent) -> c_int;
    /// `AKeyEvent_getDownTime` (nanoseconds, `nanoTime` base).
    pub fn AKeyEvent_getDownTime(event: *const AInputEvent) -> i64;
    /// `AKeyEvent_getEventTime` (nanoseconds, `nanoTime` base).
    pub fn AKeyEvent_getEventTime(event: *const AInputEvent) -> i64;

    /// `AMotionEvent_getAction`.
    pub fn AMotionEvent_getAction(event: *const AInputEvent) -> c_int;
    /// `AMotionEvent_getFlags`.
    pub fn AMotionEvent_getFlags(event: *const AInputEvent) -> c_int;
    /// `AMotionEvent_getMetaState`.
    pub fn AMotionEvent_getMetaState(event: *const AInputEvent) -> c_int;
    /// `AMotionEvent_getButtonState`.
    pub fn AMotionEvent_getButtonState(event: *const AInputEvent) -> c_int;
    /// `AMotionEvent_getDownTime` (nanoseconds, `nanoTime` base).
    pub fn AMotionEvent_getDownTime(event: *const AInputEvent) -> i64;
    /// `AMotionEvent_getEventTime` (nanoseconds, `nanoTime` base).
    pub fn AMotionEvent_getEventTime(event: *const AInputEvent) -> i64;
    /// `AMotionEvent_getPointerCount`.
    pub fn AMotionEvent_getPointerCount(event: *const AInputEvent) -> usize;
    /// `AMotionEvent_getPointerId`.
    pub fn AMotionEvent_getPointerId(event: *const AInputEvent, pointer_index: usize) -> c_int;
    /// `AMotionEvent_getX`.
    pub fn AMotionEvent_getX(event: *const AInputEvent, pointer_index: usize) -> f32;
    /// `AMotionEvent_getY`.
    pub fn AMotionEvent_getY(event: *const AInputEvent, pointer_index: usize) -> f32;
    /// `AMotionEvent_getRawX`.
    pub fn AMotionEvent_getRawX(event: *const AInputEvent, pointer_index: usize) -> f32;
    /// `AMotionEvent_getRawY`.
    pub fn AMotionEvent_getRawY(event: *const AInputEvent, pointer_index: usize) -> f32;
    /// `AMotionEvent_getPressure`.
    pub fn AMotionEvent_getPressure(event: *const AInputEvent, pointer_index: usize) -> f32;
    /// `AMotionEvent_getAxisValue`.
    pub fn AMotionEvent_getAxisValue(
        event: *const AInputEvent,
        axis: c_int,
        pointer_index: usize,
    ) -> f32;
    /// `AMotionEvent_getHistorySize`.
    pub fn AMotionEvent_getHistorySize(event: *const AInputEvent) -> usize;
    /// `AMotionEvent_getHistoricalX`.
    pub fn AMotionEvent_getHistoricalX(
        event: *const AInputEvent,
        pointer_index: usize,
        history_index: usize,
    ) -> f32;
    /// `AMotionEvent_getHistoricalY`.
    pub fn AMotionEvent_getHistoricalY(
        event: *const AInputEvent,
        pointer_index: usize,
        history_index: usize,
    ) -> f32;

    /// `ANativeWindow_acquire`.
    pub fn ANativeWindow_acquire(window: *mut ANativeWindow);
    /// `ANativeWindow_release`.
    pub fn ANativeWindow_release(window: *mut ANativeWindow);
    /// `ANativeWindow_getWidth`.
    pub fn ANativeWindow_getWidth(window: *const ANativeWindow) -> c_int;
    /// `ANativeWindow_getHeight`.
    pub fn ANativeWindow_getHeight(window: *const ANativeWindow) -> c_int;
    /// `ANativeWindow_getFormat`.
    pub fn ANativeWindow_getFormat(window: *const ANativeWindow) -> c_int;
    /// `ANativeWindow_setBuffersGeometry`.
    pub fn ANativeWindow_setBuffersGeometry(
        window: *mut ANativeWindow,
        width: c_int,
        height: c_int,
        format: c_int,
    ) -> c_int;
    /// `ANativeWindow_lock`.
    pub fn ANativeWindow_lock(
        window: *mut ANativeWindow,
        out_buffer: *mut ANativeWindowBuffer,
        dirty: *mut ARect,
    ) -> c_int;
    /// `ANativeWindow_unlockAndPost`.
    pub fn ANativeWindow_unlockAndPost(window: *mut ANativeWindow) -> c_int;
}

#[cfg_attr(target_os = "android", link(name = "aaudio"))]
extern "C" {
    /// `AAudio_createStreamBuilder`.
    pub fn AAudio_createStreamBuilder(out: *mut *mut AAudioStreamBuilder) -> c_int;
    /// `AAudioStreamBuilder_delete`.
    pub fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> c_int;
    /// `AAudioStreamBuilder_setDeviceId`.
    pub fn AAudioStreamBuilder_setDeviceId(builder: *mut AAudioStreamBuilder, device_id: c_int);
    /// `AAudioStreamBuilder_setSampleRate`.
    pub fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, rate: c_int);
    /// `AAudioStreamBuilder_setChannelCount`.
    pub fn AAudioStreamBuilder_setChannelCount(
        builder: *mut AAudioStreamBuilder,
        channel_count: c_int,
    );
    /// `AAudioStreamBuilder_setFormat`.
    pub fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: c_int);
    /// `AAudioStreamBuilder_setSharingMode`.
    pub fn AAudioStreamBuilder_setSharingMode(builder: *mut AAudioStreamBuilder, mode: c_int);
    /// `AAudioStreamBuilder_setDirection`.
    pub fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: c_int);
    /// `AAudioStreamBuilder_setBufferCapacityInFrames`.
    pub fn AAudioStreamBuilder_setBufferCapacityInFrames(
        builder: *mut AAudioStreamBuilder,
        frames: c_int,
    );
    /// `AAudioStreamBuilder_setPerformanceMode`.
    pub fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: c_int);
    /// `AAudioStreamBuilder_setUsage` (API 28+; guard with `sdkVersion`).
    pub fn AAudioStreamBuilder_setUsage(builder: *mut AAudioStreamBuilder, usage: c_int);
    /// `AAudioStreamBuilder_setContentType` (API 28+; guard with `sdkVersion`).
    pub fn AAudioStreamBuilder_setContentType(builder: *mut AAudioStreamBuilder, content: c_int);
    /// `AAudioStreamBuilder_setDataCallback`.
    pub fn AAudioStreamBuilder_setDataCallback(
        builder: *mut AAudioStreamBuilder,
        callback: Option<AAudioDataCallback>,
        user_data: *mut c_void,
    );
    /// `AAudioStreamBuilder_setFramesPerDataCallback`.
    pub fn AAudioStreamBuilder_setFramesPerDataCallback(
        builder: *mut AAudioStreamBuilder,
        frames: c_int,
    );
    /// `AAudioStreamBuilder_setErrorCallback`.
    pub fn AAudioStreamBuilder_setErrorCallback(
        builder: *mut AAudioStreamBuilder,
        callback: Option<AAudioErrorCallback>,
        user_data: *mut c_void,
    );
    /// `AAudioStreamBuilder_openStream`.
    pub fn AAudioStreamBuilder_openStream(
        builder: *mut AAudioStreamBuilder,
        out: *mut *mut AAudioStream,
    ) -> c_int;
    /// `AAudioStream_requestStart`.
    pub fn AAudioStream_requestStart(stream: *mut AAudioStream) -> c_int;
    /// `AAudioStream_requestPause`.
    pub fn AAudioStream_requestPause(stream: *mut AAudioStream) -> c_int;
    /// `AAudioStream_requestFlush`.
    pub fn AAudioStream_requestFlush(stream: *mut AAudioStream) -> c_int;
    /// `AAudioStream_requestStop`.
    pub fn AAudioStream_requestStop(stream: *mut AAudioStream) -> c_int;
    /// `AAudioStream_close`.
    pub fn AAudioStream_close(stream: *mut AAudioStream) -> c_int;
    /// `AAudioStream_getState`.
    pub fn AAudioStream_getState(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_waitForStateChange`.
    pub fn AAudioStream_waitForStateChange(
        stream: *mut AAudioStream,
        in_state: c_int,
        next_state: *mut c_int,
        timeout_ns: i64,
    ) -> c_int;
    /// `AAudioStream_setBufferSizeInFrames`.
    pub fn AAudioStream_setBufferSizeInFrames(stream: *mut AAudioStream, frames: c_int) -> c_int;
    /// `AAudioStream_getBufferSizeInFrames`.
    pub fn AAudioStream_getBufferSizeInFrames(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getFramesPerBurst`.
    pub fn AAudioStream_getFramesPerBurst(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getBufferCapacityInFrames`.
    pub fn AAudioStream_getBufferCapacityInFrames(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getXRunCount`.
    pub fn AAudioStream_getXRunCount(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getSampleRate`.
    pub fn AAudioStream_getSampleRate(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getChannelCount`.
    pub fn AAudioStream_getChannelCount(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getFormat`.
    pub fn AAudioStream_getFormat(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getSharingMode`.
    pub fn AAudioStream_getSharingMode(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getPerformanceMode`.
    pub fn AAudioStream_getPerformanceMode(stream: *const AAudioStream) -> c_int;
    /// `AAudioStream_getFramesWritten`.
    pub fn AAudioStream_getFramesWritten(stream: *const AAudioStream) -> i64;
    /// `AAudioStream_getFramesRead`.
    pub fn AAudioStream_getFramesRead(stream: *const AAudioStream) -> i64;
    /// `AAudio_convertResultToText`.
    pub fn AAudio_convertResultToText(result: c_int) -> *const c_char;
}

#[cfg_attr(target_os = "android", link(name = "EGL"))]
extern "C" {
    /// `eglGetDisplay`.
    pub fn eglGetDisplay(display: EglDisplay) -> EglDisplay;
    /// `eglInitialize`.
    pub fn eglInitialize(display: EglDisplay, major: *mut EglInt, minor: *mut EglInt)
        -> EglBoolean;
    /// `eglChooseConfig`.
    pub fn eglChooseConfig(
        display: EglDisplay,
        attribs: *const EglInt,
        configs: *mut EglConfig,
        config_size: EglInt,
        num_configs: *mut EglInt,
    ) -> EglBoolean;
    /// `eglGetConfigAttrib`.
    pub fn eglGetConfigAttrib(
        display: EglDisplay,
        config: EglConfig,
        attribute: EglInt,
        value: *mut EglInt,
    ) -> EglBoolean;
    /// `eglCreateWindowSurface`.
    pub fn eglCreateWindowSurface(
        display: EglDisplay,
        config: EglConfig,
        window: *mut ANativeWindow,
        attribs: *const EglInt,
    ) -> EglSurface;
    /// `eglCreateContext`.
    pub fn eglCreateContext(
        display: EglDisplay,
        config: EglConfig,
        share_context: EglContext,
        attribs: *const EglInt,
    ) -> EglContext;
    /// `eglMakeCurrent`.
    pub fn eglMakeCurrent(
        display: EglDisplay,
        draw: EglSurface,
        read: EglSurface,
        context: EglContext,
    ) -> EglBoolean;
    /// `eglQuerySurface`.
    pub fn eglQuerySurface(
        display: EglDisplay,
        surface: EglSurface,
        attribute: EglInt,
        value: *mut EglInt,
    ) -> EglBoolean;
    /// `eglSwapInterval`.
    pub fn eglSwapInterval(display: EglDisplay, interval: EglInt) -> EglBoolean;
    /// `eglSwapBuffers`.
    pub fn eglSwapBuffers(display: EglDisplay, surface: EglSurface) -> EglBoolean;
    /// `eglDestroySurface`.
    pub fn eglDestroySurface(display: EglDisplay, surface: EglSurface) -> EglBoolean;
    /// `eglDestroyContext`.
    pub fn eglDestroyContext(display: EglDisplay, context: EglContext) -> EglBoolean;
    /// `eglTerminate`.
    pub fn eglTerminate(display: EglDisplay) -> EglBoolean;
    /// `eglGetError`.
    pub fn eglGetError() -> EglInt;
}

#[cfg_attr(target_os = "android", link(name = "GLESv3"))]
extern "C" {
    /// `glViewport`.
    pub fn glViewport(x: GlInt, y: GlInt, width: GlInt, height: GlInt);
    /// `glScissor`.
    pub fn glScissor(x: GlInt, y: GlInt, width: GlInt, height: GlInt);
    /// `glClearColor`.
    pub fn glClearColor(red: GlFloat, green: GlFloat, blue: GlFloat, alpha: GlFloat);
    /// `glClear`.
    pub fn glClear(mask: GlUint);
    /// `glEnable`.
    pub fn glEnable(cap: GlUint);
    /// `glDisable`.
    pub fn glDisable(cap: GlUint);
    /// `glBlendFunc`.
    pub fn glBlendFunc(src_rgb: GlUint, dst_rgb: GlUint);
    /// `glBlendFuncSeparate`.
    pub fn glBlendFuncSeparate(
        src_rgb: GlUint,
        dst_rgb: GlUint,
        src_alpha: GlUint,
        dst_alpha: GlUint,
    );
    /// `glCreateShader`.
    pub fn glCreateShader(shader_type: GlUint) -> GlUint;
    /// `glShaderSource`.
    pub fn glShaderSource(
        shader: GlUint,
        count: GlInt,
        strings: *const *const GlChar,
        lengths: *const GlInt,
    );
    /// `glCompileShader`.
    pub fn glCompileShader(shader: GlUint);
    /// `glGetShaderiv`.
    pub fn glGetShaderiv(shader: GlUint, pname: GlUint, params: *mut GlInt);
    /// `glGetShaderInfoLog`.
    pub fn glGetShaderInfoLog(
        shader: GlUint,
        buf_size: GlInt,
        length: *mut GlInt,
        info_log: *mut GlChar,
    );
    /// `glDeleteShader`.
    pub fn glDeleteShader(shader: GlUint);
    /// `glCreateProgram`.
    pub fn glCreateProgram() -> GlUint;
    /// `glAttachShader`.
    pub fn glAttachShader(program: GlUint, shader: GlUint);
    /// `glLinkProgram`.
    pub fn glLinkProgram(program: GlUint);
    /// `glGetProgramiv`.
    pub fn glGetProgramiv(program: GlUint, pname: GlUint, params: *mut GlInt);
    /// `glGetProgramInfoLog`.
    pub fn glGetProgramInfoLog(
        program: GlUint,
        buf_size: GlInt,
        length: *mut GlInt,
        info_log: *mut GlChar,
    );
    /// `glDeleteProgram`.
    pub fn glDeleteProgram(program: GlUint);
    /// `glUseProgram`.
    pub fn glUseProgram(program: GlUint);
    /// `glBindAttribLocation`.
    pub fn glBindAttribLocation(program: GlUint, index: GlUint, name: *const GlChar);
    /// `glGetAttribLocation`.
    pub fn glGetAttribLocation(program: GlUint, name: *const GlChar) -> GlInt;
    /// `glGetUniformLocation`.
    pub fn glGetUniformLocation(program: GlUint, name: *const GlChar) -> GlInt;
    /// `glUniform1i`.
    pub fn glUniform1i(location: GlInt, x: GlInt);
    /// `glUniform1f`.
    pub fn glUniform1f(location: GlInt, x: GlFloat);
    /// `glUniform2f`.
    pub fn glUniform2f(location: GlInt, x: GlFloat, y: GlFloat);
    /// `glUniform4f`.
    pub fn glUniform4f(location: GlInt, x: GlFloat, y: GlFloat, z: GlFloat, w: GlFloat);
    /// `glUniformMatrix4fv`.
    pub fn glUniformMatrix4fv(
        location: GlInt,
        count: GlInt,
        transpose: GlBoolean,
        value: *const GlFloat,
    );
    /// `glGenVertexArrays`.
    pub fn glGenVertexArrays(n: GlInt, arrays: *mut GlUint);
    /// `glBindVertexArray`.
    pub fn glBindVertexArray(array: GlUint);
    /// `glDeleteVertexArrays`.
    pub fn glDeleteVertexArrays(n: GlInt, arrays: *const GlUint);
    /// `glGenBuffers`.
    pub fn glGenBuffers(n: GlInt, buffers: *mut GlUint);
    /// `glBindBuffer`.
    pub fn glBindBuffer(target: GlUint, buffer: GlUint);
    /// `glDeleteBuffers`.
    pub fn glDeleteBuffers(n: GlInt, buffers: *const GlUint);
    /// `glBufferData`.
    pub fn glBufferData(target: GlUint, size: GlIntPtr, data: GlVoidPtr, usage: GlUint);
    /// `glBufferSubData`.
    pub fn glBufferSubData(target: GlUint, offset: GlIntPtr, size: GlIntPtr, data: GlVoidPtr);
    /// `glEnableVertexAttribArray`.
    pub fn glEnableVertexAttribArray(index: GlUint);
    /// `glVertexAttribPointer`.
    pub fn glVertexAttribPointer(
        index: GlUint,
        size: GlInt,
        type_: GlUint,
        normalized: GlBoolean,
        stride: GlInt,
        pointer: GlVoidPtr,
    );
    /// `glVertexAttribIPointer`.
    pub fn glVertexAttribIPointer(
        index: GlUint,
        size: GlInt,
        type_: GlUint,
        stride: GlInt,
        pointer: GlVoidPtr,
    );
    /// `glVertexAttribDivisor`.
    pub fn glVertexAttribDivisor(index: GlUint, divisor: GlUint);
    /// `glDrawArrays`.
    pub fn glDrawArrays(mode: GlUint, first: GlInt, count: GlInt);
    /// `glDrawElements`.
    pub fn glDrawElements(mode: GlUint, count: GlInt, type_: GlUint, indices: GlVoidPtr);
    /// `glDrawArraysInstanced`.
    pub fn glDrawArraysInstanced(mode: GlUint, first: GlInt, count: GlInt, instance_count: GlInt);
    /// `glGenTextures`.
    pub fn glGenTextures(n: GlInt, textures: *mut GlUint);
    /// `glBindTexture`.
    pub fn glBindTexture(target: GlUint, texture: GlUint);
    /// `glDeleteTextures`.
    pub fn glDeleteTextures(n: GlInt, textures: *const GlUint);
    /// `glActiveTexture`.
    pub fn glActiveTexture(texture: GlUint);
    /// `glPixelStorei`.
    pub fn glPixelStorei(pname: GlUint, param: GlInt);
    /// `glTexParameteri`.
    pub fn glTexParameteri(target: GlUint, pname: GlUint, param: GlInt);
    /// `glTexImage2D`.
    pub fn glTexImage2D(
        target: GlUint,
        level: GlInt,
        internal_format: GlInt,
        width: GlInt,
        height: GlInt,
        border: GlInt,
        format: GlUint,
        type_: GlUint,
        pixels: GlVoidPtr,
    );
    /// `glTexSubImage2D`.
    pub fn glTexSubImage2D(
        target: GlUint,
        level: GlInt,
        xoffset: GlInt,
        yoffset: GlInt,
        width: GlInt,
        height: GlInt,
        format: GlUint,
        type_: GlUint,
        pixels: GlVoidPtr,
    );
    /// `glGetError`.
    pub fn glGetError() -> GlUint;
    /// `glGetString`.
    pub fn glGetString(name: GlUint) -> *const u8;
}

#[cfg_attr(target_os = "android", link(name = "log"))]
extern "C" {
    /// `__android_log_write`.
    pub fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
}

// libc self-pipe (no `#[link]`: provided by the C library on every target).
extern "C" {
    /// `pipe2(fds, O_NONBLOCK | O_CLOEXEC)`.
    pub fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
    /// `read`.
    pub fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    /// `write`.
    pub fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    /// `close`.
    pub fn close(fd: c_int) -> c_int;
}

// ---------------------------------------------------------------------------
// Compile-time layout verification (64-bit targets)
// ---------------------------------------------------------------------------

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<ANativeActivity>() == 80);
    assert!(std::mem::align_of::<ANativeActivity>() == 8);
    assert!(std::mem::size_of::<ANativeActivityCallbacks>() == 128);
    assert!(std::mem::size_of::<ARect>() == 16);
    assert!(std::mem::align_of::<ARect>() == 4);
    assert!(std::mem::size_of::<ANativeWindowBuffer>() == 48);
    assert!(std::mem::size_of::<JNINativeInterface>() == 1864);
    assert!(std::mem::size_of::<JNIInvokeInterface>() == 64);
    assert!(std::mem::size_of::<JValue>() == 8);
    assert!(std::mem::align_of::<JValue>() == 8);
    assert!(std::mem::size_of::<JEnv>() == 8);
    assert!(std::mem::size_of::<JavaVm>() == 8);
    assert!(std::mem::size_of::<JNINativeMethod>() == 24);
    // ANativeActivity field offsets.
    assert!(std::mem::offset_of!(ANativeActivity, callbacks) == 0);
    assert!(std::mem::offset_of!(ANativeActivity, vm) == 8);
    assert!(std::mem::offset_of!(ANativeActivity, env) == 16);
    assert!(std::mem::offset_of!(ANativeActivity, clazz) == 24);
    assert!(std::mem::offset_of!(ANativeActivity, internal_data_path) == 32);
    assert!(std::mem::offset_of!(ANativeActivity, external_data_path) == 40);
    assert!(std::mem::offset_of!(ANativeActivity, sdk_version) == 48);
    assert!(std::mem::offset_of!(ANativeActivity, instance) == 56);
    assert!(std::mem::offset_of!(ANativeActivity, asset_manager) == 64);
    assert!(std::mem::offset_of!(ANativeActivity, obb_path) == 72);
    // Callback offsets (16 pointer slots).
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_start) == 0);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_resume) == 8);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_save_instance_state) == 16);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_pause) == 24);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_stop) == 32);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_destroy) == 40);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_window_focus_changed) == 48);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_native_window_created) == 56);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_native_window_resized) == 64);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_native_window_redraw_needed) == 72);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_native_window_destroyed) == 80);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_input_queue_created) == 88);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_input_queue_destroyed) == 96);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_content_rect_changed) == 104);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_configuration_changed) == 112);
    assert!(std::mem::offset_of!(ANativeActivityCallbacks, on_low_memory) == 120);
    // ARect / buffer offsets.
    assert!(std::mem::offset_of!(ARect, left) == 0);
    assert!(std::mem::offset_of!(ARect, top) == 4);
    assert!(std::mem::offset_of!(ARect, right) == 8);
    assert!(std::mem::offset_of!(ARect, bottom) == 12);
    assert!(std::mem::offset_of!(ANativeWindowBuffer, width) == 0);
    assert!(std::mem::offset_of!(ANativeWindowBuffer, height) == 4);
    assert!(std::mem::offset_of!(ANativeWindowBuffer, stride) == 8);
    assert!(std::mem::offset_of!(ANativeWindowBuffer, format) == 12);
    assert!(std::mem::offset_of!(ANativeWindowBuffer, bits) == 16);
    assert!(std::mem::offset_of!(ANativeWindowBuffer, reserved) == 24);
    // JNINativeInterface slot offsets (index * 8).
    assert!(std::mem::offset_of!(JNINativeInterface, get_version) == 0x020);
    assert!(std::mem::offset_of!(JNINativeInterface, find_class) == 0x030);
    assert!(std::mem::offset_of!(JNINativeInterface, exception_occurred) == 0x078);
    assert!(std::mem::offset_of!(JNINativeInterface, exception_describe) == 0x080);
    assert!(std::mem::offset_of!(JNINativeInterface, exception_clear) == 0x088);
    assert!(std::mem::offset_of!(JNINativeInterface, new_global_ref) == 0x0a8);
    assert!(std::mem::offset_of!(JNINativeInterface, delete_global_ref) == 0x0b0);
    assert!(std::mem::offset_of!(JNINativeInterface, delete_local_ref) == 0x0b8);
    assert!(std::mem::offset_of!(JNINativeInterface, is_same_object) == 0x0c0);
    assert!(std::mem::offset_of!(JNINativeInterface, new_object_a) == 0x0f0);
    assert!(std::mem::offset_of!(JNINativeInterface, get_object_class) == 0x0f8);
    assert!(std::mem::offset_of!(JNINativeInterface, get_method_id) == 0x108);
    assert!(std::mem::offset_of!(JNINativeInterface, call_object_method) == 0x110);
    assert!(std::mem::offset_of!(JNINativeInterface, call_object_method_v) == 0x118);
    assert!(std::mem::offset_of!(JNINativeInterface, call_object_method_a) == 0x120);
    assert!(std::mem::offset_of!(JNINativeInterface, call_boolean_method_a) == 0x138);
    assert!(std::mem::offset_of!(JNINativeInterface, call_int_method_a) == 0x198);
    assert!(std::mem::offset_of!(JNINativeInterface, call_void_method) == 0x1e8);
    assert!(std::mem::offset_of!(JNINativeInterface, call_void_method_v) == 0x1f0);
    assert!(std::mem::offset_of!(JNINativeInterface, call_void_method_a) == 0x1f8);
    assert!(std::mem::offset_of!(JNINativeInterface, get_field_id) == 0x2f0);
    assert!(std::mem::offset_of!(JNINativeInterface, get_int_field) == 0x320);
    assert!(std::mem::offset_of!(JNINativeInterface, get_float_field) == 0x330);
    assert!(std::mem::offset_of!(JNINativeInterface, get_static_method_id) == 0x388);
    assert!(std::mem::offset_of!(JNINativeInterface, call_static_object_method_a) == 0x3a0);
    assert!(std::mem::offset_of!(JNINativeInterface, call_static_int_method_a) == 0x418);
    assert!(std::mem::offset_of!(JNINativeInterface, new_string_utf) == 0x538);
    assert!(std::mem::offset_of!(JNINativeInterface, get_string_utf_chars) == 0x548);
    assert!(std::mem::offset_of!(JNINativeInterface, release_string_utf_chars) == 0x550);
    assert!(std::mem::offset_of!(JNINativeInterface, register_natives) == 0x6b8);
    assert!(std::mem::offset_of!(JNINativeInterface, exception_check) == 0x720);
    // JNIInvokeInterface slot offsets.
    assert!(std::mem::offset_of!(JNIInvokeInterface, destroy_java_vm) == 0x018);
    assert!(std::mem::offset_of!(JNIInvokeInterface, attach_current_thread) == 0x020);
    assert!(std::mem::offset_of!(JNIInvokeInterface, detach_current_thread) == 0x028);
    assert!(std::mem::offset_of!(JNIInvokeInterface, get_env) == 0x030);
    assert!(std::mem::offset_of!(JNIInvokeInterface, attach_current_thread_as_daemon) == 0x038);
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    // Runtime mirrors of the compile-time assertions: these run on the
    // 64-bit Linux host (and both 64-bit Android ABIs) and fail loudly if
    // any layout ever drifts from 001-ndk-abi.md.
    #[cfg(target_pointer_width = "64")]
    #[test]
    fn activity_layouts_match_ndk() {
        assert_eq!(size_of::<ANativeActivity>(), 80);
        assert_eq!(offset_of!(ANativeActivity, callbacks), 0);
        assert_eq!(offset_of!(ANativeActivity, vm), 8);
        assert_eq!(offset_of!(ANativeActivity, env), 16);
        assert_eq!(offset_of!(ANativeActivity, clazz), 24);
        assert_eq!(offset_of!(ANativeActivity, internal_data_path), 32);
        assert_eq!(offset_of!(ANativeActivity, external_data_path), 40);
        assert_eq!(offset_of!(ANativeActivity, sdk_version), 48);
        assert_eq!(offset_of!(ANativeActivity, instance), 56);
        assert_eq!(offset_of!(ANativeActivity, asset_manager), 64);
        assert_eq!(offset_of!(ANativeActivity, obb_path), 72);

        assert_eq!(size_of::<ANativeActivityCallbacks>(), 128);
        assert_eq!(offset_of!(ANativeActivityCallbacks, on_start), 0);
        assert_eq!(offset_of!(ANativeActivityCallbacks, on_resume), 8);
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_save_instance_state),
            16
        );
        assert_eq!(offset_of!(ANativeActivityCallbacks, on_pause), 24);
        assert_eq!(offset_of!(ANativeActivityCallbacks, on_stop), 32);
        assert_eq!(offset_of!(ANativeActivityCallbacks, on_destroy), 40);
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_window_focus_changed),
            48
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_native_window_created),
            56
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_native_window_resized),
            64
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_native_window_redraw_needed),
            72
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_native_window_destroyed),
            80
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_input_queue_created),
            88
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_input_queue_destroyed),
            96
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_content_rect_changed),
            104
        );
        assert_eq!(
            offset_of!(ANativeActivityCallbacks, on_configuration_changed),
            112
        );
        assert_eq!(offset_of!(ANativeActivityCallbacks, on_low_memory), 120);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn rect_and_window_buffer_layouts_match_ndk() {
        assert_eq!(size_of::<ARect>(), 16);
        assert_eq!(offset_of!(ARect, left), 0);
        assert_eq!(offset_of!(ARect, top), 4);
        assert_eq!(offset_of!(ARect, right), 8);
        assert_eq!(offset_of!(ARect, bottom), 12);
        assert_eq!(size_of::<ANativeWindowBuffer>(), 48);
        assert_eq!(offset_of!(ANativeWindowBuffer, width), 0);
        assert_eq!(offset_of!(ANativeWindowBuffer, height), 4);
        assert_eq!(offset_of!(ANativeWindowBuffer, stride), 8);
        assert_eq!(offset_of!(ANativeWindowBuffer, format), 12);
        assert_eq!(offset_of!(ANativeWindowBuffer, bits), 16);
        assert_eq!(offset_of!(ANativeWindowBuffer, reserved), 24);
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn jni_tables_match_ndk() {
        assert_eq!(size_of::<JNINativeInterface>(), 233 * 8);
        assert_eq!(offset_of!(JNINativeInterface, get_version), 0x020);
        assert_eq!(offset_of!(JNINativeInterface, find_class), 0x030);
        assert_eq!(offset_of!(JNINativeInterface, exception_occurred), 0x078);
        assert_eq!(offset_of!(JNINativeInterface, exception_describe), 0x080);
        assert_eq!(offset_of!(JNINativeInterface, exception_clear), 0x088);
        assert_eq!(offset_of!(JNINativeInterface, new_global_ref), 0x0a8);
        assert_eq!(offset_of!(JNINativeInterface, delete_global_ref), 0x0b0);
        assert_eq!(offset_of!(JNINativeInterface, delete_local_ref), 0x0b8);
        assert_eq!(offset_of!(JNINativeInterface, is_same_object), 0x0c0);
        assert_eq!(offset_of!(JNINativeInterface, new_object_a), 0x0f0);
        assert_eq!(offset_of!(JNINativeInterface, get_object_class), 0x0f8);
        assert_eq!(offset_of!(JNINativeInterface, get_method_id), 0x108);
        assert_eq!(offset_of!(JNINativeInterface, call_object_method), 0x110);
        assert_eq!(offset_of!(JNINativeInterface, call_object_method_v), 0x118);
        assert_eq!(offset_of!(JNINativeInterface, call_object_method_a), 0x120);
        assert_eq!(offset_of!(JNINativeInterface, call_boolean_method_a), 0x138);
        assert_eq!(offset_of!(JNINativeInterface, call_int_method_a), 0x198);
        assert_eq!(offset_of!(JNINativeInterface, call_void_method), 0x1e8);
        assert_eq!(offset_of!(JNINativeInterface, call_void_method_v), 0x1f0);
        assert_eq!(offset_of!(JNINativeInterface, call_void_method_a), 0x1f8);
        assert_eq!(offset_of!(JNINativeInterface, get_field_id), 0x2f0);
        assert_eq!(offset_of!(JNINativeInterface, get_float_field), 0x330);
        assert_eq!(offset_of!(JNINativeInterface, get_static_method_id), 0x388);
        assert_eq!(
            offset_of!(JNINativeInterface, call_static_object_method_a),
            0x3a0
        );
        assert_eq!(offset_of!(JNINativeInterface, new_string_utf), 0x538);
        assert_eq!(offset_of!(JNINativeInterface, get_string_utf_chars), 0x548);
        assert_eq!(
            offset_of!(JNINativeInterface, release_string_utf_chars),
            0x550
        );
        assert_eq!(offset_of!(JNINativeInterface, register_natives), 0x6b8);
        assert_eq!(offset_of!(JNINativeInterface, exception_check), 0x720);
        assert_eq!(size_of::<JNINativeMethod>(), 24);

        assert_eq!(size_of::<JNIInvokeInterface>(), 64);
        assert_eq!(offset_of!(JNIInvokeInterface, destroy_java_vm), 0x018);
        assert_eq!(offset_of!(JNIInvokeInterface, attach_current_thread), 0x020);
        assert_eq!(offset_of!(JNIInvokeInterface, detach_current_thread), 0x028);
        assert_eq!(offset_of!(JNIInvokeInterface, get_env), 0x030);
        assert_eq!(
            offset_of!(JNIInvokeInterface, attach_current_thread_as_daemon),
            0x038
        );

        assert_eq!(size_of::<JValue>(), 8);
        let v = JValue { i: 7 };
        // SAFETY: reading back the active union member we just wrote.
        assert_eq!(unsafe { v.i }, 7);
        let v = JValue {
            l: std::ptr::null_mut(),
        };
        assert!(unsafe { v.l }.is_null());
    }

    #[test]
    fn aaudio_and_input_constants_match_ndk() {
        assert_eq!(AAUDIO_FORMAT_PCM_FLOAT, 2);
        assert_eq!(AAUDIO_PERFORMANCE_MODE_LOW_LATENCY, 12);
        assert_eq!(AAUDIO_USAGE_MEDIA, 1);
        assert_eq!(AAUDIO_CONTENT_TYPE_MUSIC, 2);
        assert_eq!(AAUDIO_DIRECTION_OUTPUT, 0);
        assert_eq!(AAUDIO_OK, 0);
        assert_eq!(AAUDIO_ERROR_DISCONNECTED, -899);
        assert_eq!(AINPUT_EVENT_TYPE_KEY, 1);
        assert_eq!(AINPUT_EVENT_TYPE_MOTION, 2);
        assert_eq!(AMOTION_EVENT_ACTION_MASK, 0xff);
        assert_eq!(AMOTION_EVENT_ACTION_POINTER_INDEX_MASK, 0xff00);
        assert_eq!(AMOTION_EVENT_ACTION_POINTER_INDEX_SHIFT, 8);
        assert_eq!(AMOTION_EVENT_ACTION_SCROLL, 8);
        assert_eq!(AMOTION_EVENT_AXIS_VSCROLL, 9);
        assert_eq!(AKEYCODE_V, 50);
        assert_eq!(AKEYCODE_C, 31);
        assert_eq!(AKEYCODE_X, 52);
        assert_eq!(AKEYCODE_PASTE, 279);
        assert_eq!(AKEYCODE_DPAD_LEFT, 21);
        assert_eq!(AKEYCODE_DPAD_RIGHT, 22);
        assert_eq!(AKEYCODE_MOVE_HOME, 122);
        assert_eq!(AKEYCODE_MOVE_END, 123);
        assert_eq!(AKEYCODE_FORWARD_DEL, 112);
        assert_eq!(AMETA_CTRL_ON, 0x1000);
        assert_eq!(AMETA_CTRL_LEFT_ON, 0x2000);
        assert_eq!(AMETA_CTRL_RIGHT_ON, 0x4000);
        assert_eq!(AMETA_CTRL_MASK, 0x7000);
        assert_eq!(ALOOPER_PREPARE_ALLOW_NON_CALLBACKS, 1);
        assert_eq!(ALOOPER_POLL_WAKE, -1);
        assert_eq!(EGL_OPENGL_ES3_BIT, 0x0040);
        assert_eq!(EGL_CONTEXT_CLIENT_VERSION, 0x3098);
        assert_eq!(GL_TRIANGLES, 0x0004);
        assert_eq!(GL_RGBA8, 0x8058);
        assert_eq!(JNI_VERSION_1_6, 0x0001_0006);
    }
}
