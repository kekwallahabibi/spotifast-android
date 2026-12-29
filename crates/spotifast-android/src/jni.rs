//! Pure-Rust raw JNI helpers plus the thin Java bridge boundary.
//!
//! All calls go through the typed [`JNINativeInterface`] slots in
//! [`crate::ffi`] (`CallObjectMethodA` at +0x120, `CallVoidMethodA` at
//! +0x1f8, ...) with explicit [`JValue`] argument arrays, avoiding Rust's
//! unstable C-variadics. Every helper checks the current thread's
//! `JNIEnv`, clears any pending exception before returning failure, and
//! deletes local refs it created.
//!
//! The high-level operations are opening a URL in the system browser via
//! `Intent.ACTION_VIEW`, instantiating the stateless Java `NativeBridge`
//! (`EditText` + window-inset callbacks under `java/`; no business logic,
//! networking, storage, or tokens there), reading the launch-intent data
//! URI (`spotifast://callback?...`), and querying display density.

use std::ffi::CString;

use spotifast_ui::app::TextFieldId;

#[cfg(target_os = "android")]
use crate::ffi::*;

/// `android.content.Intent.ACTION_VIEW` value (verified against `android.jar`).
pub const INTENT_ACTION_VIEW: &str = "android.intent.action.VIEW";
/// JNI class name of `android.content.Intent`.
pub const INTENT_CLASS: &str = "android/content/Intent";
/// JNI class name of `android.net.Uri`.
pub const URI_CLASS: &str = "android/net/Uri";
/// `Intent.<init>(String, Uri)` signature.
pub const INTENT_INIT_SIG: &str = "(Ljava/lang/String;Landroid/net/Uri;)V";
/// `Uri.parse(String)` signature.
pub const URI_PARSE_SIG: &str = "(Ljava/lang/String;)Landroid/net/Uri;";
/// JNI class name of the thin stateless Java bridge (`java/` under this crate).
pub const NATIVE_BRIDGE_CLASS: &str = "com/spotifast/android/NativeBridge";
/// Dotted Java binary name of [`NATIVE_BRIDGE_CLASS`] for `ClassLoader.loadClass`.
pub const NATIVE_BRIDGE_CLASS_DOT: &str = "com.spotifast.android.NativeBridge";
/// `NativeBridge.<init>(Activity)` signature.
pub const NATIVE_BRIDGE_CTOR_SIG: &str = "(Landroid/app/Activity;)V";
/// `NativeBridge.showField(int,int,int,int,int,String,int,int,float,int)`
/// signature: field id, rect px, text, input type, IME options, text size
/// px, text color ARGB.
pub const NATIVE_BRIDGE_SHOW_FIELD_SIG: &str = "(IIIIILjava/lang/String;IIFI)V";
/// `NativeBridge.updateFieldRect(int,int,int,int,int)` signature.
pub const NATIVE_BRIDGE_UPDATE_FIELD_RECT_SIG: &str = "(IIIII)V";
/// `NativeBridge.setFieldText(int,String,int)` signature.
pub const NATIVE_BRIDGE_SET_FIELD_TEXT_SIG: &str = "(ILjava/lang/String;I)V";
/// `NativeBridge.hideField(int)` signature.
pub const NATIVE_BRIDGE_HIDE_FIELD_SIG: &str = "(I)V";
/// Registered `onTextChanged(int,String,int)` signature.
pub const NATIVE_BRIDGE_ON_TEXT_CHANGED_SIG: &str = "(ILjava/lang/String;I)V";
/// Registered `onTextSubmit(int)` signature.
pub const NATIVE_BRIDGE_ON_TEXT_SUBMIT_SIG: &str = "(I)V";
/// Registered `onTextFocusLost(int,String)` signature.
pub const NATIVE_BRIDGE_ON_TEXT_FOCUS_LOST_SIG: &str = "(ILjava/lang/String;)V";
/// Registered `onInsets(int,int,int,int,int,boolean,float)` signature:
/// stable insets px, IME bottom px, IME visible, display density.
pub const NATIVE_BRIDGE_ON_INSETS_SIG: &str = "(IIIIIZF)V";
/// `InputType.TYPE_CLASS_TEXT` (verified against `android.jar` via javap).
pub const INPUT_TYPE_CLASS_TEXT: i32 = 1;
/// `InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS` (verified against `android.jar`).
pub const INPUT_TYPE_TEXT_FLAG_NO_SUGGESTIONS: i32 = 524_288;
/// `EditorInfo.IME_ACTION_DONE` (verified against `android.jar` via javap).
pub const IME_ACTION_DONE: i32 = 6;
/// `EditorInfo.IME_ACTION_SEARCH` (verified against `android.jar` via javap).
pub const IME_ACTION_SEARCH: i32 = 3;
/// Upper bound on native text-field text bytes (standard UTF-8) exchanged
/// with the bridge in either direction (Rule 5).
pub const MAX_NATIVE_TEXT_BYTES: usize = 4096;
/// Raw modified-UTF-8 bytes the callback read path may copy for
/// `MAX_NATIVE_TEXT_BYTES` of decoded text: MUTF-8 is at most 2x standard
/// UTF-8 (NUL is `C0 80`; supplementary chars are 1.5x), so the decoded
/// result is then capped at `MAX_NATIVE_TEXT_BYTES`.
#[cfg(any(target_os = "android", test))]
pub(crate) const MAX_NATIVE_TEXT_MUTF8_BYTES: usize = MAX_NATIVE_TEXT_BYTES * 2;

/// Parameters for showing a native text field (px rect plus style).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NativeFieldShow<'a> {
    pub x_px: i32,
    pub y_px: i32,
    pub w_px: i32,
    pub h_px: i32,
    pub text: &'a str,
    pub input_type: i32,
    pub ime_options: i32,
    pub text_size_px: f32,
    pub text_color_argb: u32,
}

/// Platform seam for the native text fields (allows unit tests on Linux to
/// assert show/update/set/hide dispatch without a JVM). Implementations
/// must never log the text.
pub trait NativeTextSeam {
    /// Shows (or re-shows) `field` at the px rect owned by `EditText`.
    /// Returns whether the bridge accepted the call.
    fn show_field(&mut self, field: TextFieldId, show: &NativeFieldShow<'_>) -> bool;

    /// Moves/resizes the shown `field` to the px rect.
    /// Returns whether the bridge accepted the call.
    fn update_field_rect(
        &mut self,
        field: TextFieldId,
        x_px: i32,
        y_px: i32,
        w_px: i32,
        h_px: i32,
    ) -> bool;

    /// Replaces the shown `field`'s text without a watcher echo.
    /// A non-zero `expected_revision` applies only if the field's current
    /// revision matches (dropping stale filter pushbacks).
    fn set_field_text(&mut self, field: TextFieldId, text: &str, expected_revision: i32) -> bool;

    /// Hides `field` (removes focus and the IME for it).
    fn hide_field(&mut self, field: TextFieldId) -> bool;
}

/// Platform seam for opening an external browser URL (allows unit tests on
/// Linux to assert main-thread dispatch and failure handling without a JVM).
pub trait BrowserOpenSeam {
    /// Dispatches opening `url`. Returns `false` when dispatch itself could
    /// not be performed or queued so the caller emits `BrowserOpenFailed`.
    fn open_browser(&mut self, url: &str) -> bool;
}

/// Structured browser-open failure containing only the failing stage and, if a
/// Java exception occurred, its class name (never the URL or exception message,
/// which may contain OAuth `state`/`code_challenge`, per R-SEC-4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BrowserOpenFailure {
    pub stage: &'static str,
    pub exception_class: Option<String>,
}

impl BrowserOpenFailure {
    pub fn at(stage: &'static str) -> Self {
        Self {
            stage,
            exception_class: None,
        }
    }

    pub fn with_exception(stage: &'static str, exception_class: Option<String>) -> Self {
        Self {
            stage,
            exception_class,
        }
    }
}

impl std::fmt::Display for BrowserOpenFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.exception_class {
            Some(class_name) => write!(f, "stage={} exception={}", self.stage, class_name),
            None => write!(f, "stage={}", self.stage),
        }
    }
}

/// Window insets in physical pixels, clamped to be non-negative per side.
///
/// `left`/`top`/`right`/`bottom` hold stable system-bar and cutout insets;
/// `ime_bottom` holds the transient soft-keyboard inset (API 30+ only when
/// `WindowInsets.isVisible(Type.ime())` is true, `0` otherwise).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub ime_bottom: i32,
}

/// Converts a Rust string to a NUL-terminated C string for JNI calls
/// (fails on embedded NUL bytes instead of truncating silently).
pub fn to_cstring(value: &str) -> Result<CString, std::ffi::NulError> {
    CString::new(value)
}

// ---------------------------------------------------------------------------
// Low-level table helpers (Android only)
// ---------------------------------------------------------------------------

/// Returns the JNI function table for `env`, or `None` if `env` (or its
/// table) is null.
#[cfg(target_os = "android")]
unsafe fn table(env: *mut JEnv) -> Option<&'static JNINativeInterface> {
    if env.is_null() {
        return None;
    }
    // SAFETY: callers guarantee env is a live thread-local JNIEnv.
    let functions = unsafe { (*env).functions };
    if functions.is_null() {
        return None;
    }
    // SAFETY: functions points at the VM-owned JNINativeInterface table.
    Some(unsafe { &*functions })
}

/// `GetVersion` (slot 4).
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread.
#[cfg(target_os = "android")]
pub unsafe fn version(env: *mut JEnv) -> i32 {
    // SAFETY: env validity is the caller's contract.
    unsafe {
        match table(env).and_then(|t| t.get_version) {
            Some(f) => f(env),
            None => 0,
        }
    }
}

/// `ExceptionCheck` (slot 228): true if a Java exception is pending.
/// Returns false when `env`/the slot is unavailable.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread.
#[cfg(target_os = "android")]
pub unsafe fn exception_pending(env: *mut JEnv) -> bool {
    // SAFETY: env validity is the caller's contract.
    unsafe {
        match table(env).and_then(|t| t.exception_check) {
            Some(f) => f(env) == JNI_TRUE,
            None => false,
        }
    }
}

/// If an exception is pending, clears it (`ExceptionClear`, slot 17) and
/// returns true; otherwise returns false.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread.
#[cfg(target_os = "android")]
pub unsafe fn clear_pending_exception(env: *mut JEnv) -> bool {
    // SAFETY: env validity is the caller's contract.
    unsafe {
        if !exception_pending(env) {
            return false;
        }
        if let Some(f) = table(env).and_then(|t| t.exception_clear) {
            f(env);
        }
        true
    }
}

/// If a Java exception is pending, captures it (`ExceptionOccurred`, slot 15),
/// clears the pending flag (`ExceptionClear`, slot 17) before any further JNI
/// calls, and returns `Some(exception_class_name)` without reading the message
/// (which could contain OAuth URLs, per R-SEC-4). Returns `None` if no
/// exception was pending.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread.
#[cfg(target_os = "android")]
unsafe fn take_exception_class_name(env: *mut JEnv) -> Option<String> {
    // SAFETY: env validity is the caller's contract; ExceptionClear runs
    // before any GetObjectClass/GetMethodID/CallObjectMethodA call per JNI spec.
    unsafe {
        if !exception_pending(env) {
            return None;
        }
        let exc = table(env)
            .and_then(|t| t.exception_occurred)
            .map(|f| f(env))
            .unwrap_or(std::ptr::null_mut());
        if let Some(clear) = table(env).and_then(|t| t.exception_clear) {
            clear(env);
        }
        if exc.is_null() {
            return Some("unknown".to_string());
        }
        let exc_class = get_object_class(env, exc);
        if exc_class.is_null() {
            delete_local_ref(env, exc);
            return Some("unknown".to_string());
        }
        let class_class = get_object_class(env, exc_class);
        let name = if !class_class.is_null() {
            let get_name = get_method_id(env, class_class, "getName", "()Ljava/lang/String;");
            if !get_name.is_null() {
                let name_obj = call_object_method_a(env, exc_class, get_name, &[]);
                let text = jstring_to_string(env, name_obj);
                delete_local_ref(env, name_obj);
                text
            } else {
                None
            }
        } else {
            None
        };
        delete_local_ref(env, class_class);
        delete_local_ref(env, exc_class);
        delete_local_ref(env, exc);
        Some(name.unwrap_or_else(|| "unknown".to_string()))
    }
}

/// `DeleteLocalRef` (slot 23) for non-null objects; no-op otherwise.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread and `obj` a
/// local ref belonging to it.
#[cfg(target_os = "android")]
pub unsafe fn delete_local_ref(env: *mut JEnv, obj: JObject) {
    if obj.is_null() {
        return;
    }
    // SAFETY: env/obj validity is the caller's contract.
    unsafe {
        if let Some(f) = table(env).and_then(|t| t.delete_local_ref) {
            f(env, obj);
        }
    }
}

/// `NewGlobalRef` (slot 21).
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread; `obj` may be
/// null (returns null).
#[cfg(target_os = "android")]
pub unsafe fn new_global_ref(env: *mut JEnv, obj: JObject) -> JObject {
    if obj.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: env/obj validity is the caller's contract.
    unsafe {
        match table(env).and_then(|t| t.new_global_ref) {
            Some(f) => f(env, obj),
            None => std::ptr::null_mut(),
        }
    }
}

/// `DeleteGlobalRef` (slot 22) for non-null objects.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread and `obj` a
/// global ref created on some thread's env.
#[cfg(target_os = "android")]
pub unsafe fn delete_global_ref(env: *mut JEnv, obj: JObject) {
    if obj.is_null() {
        return;
    }
    // SAFETY: env/obj validity is the caller's contract.
    unsafe {
        if let Some(f) = table(env).and_then(|t| t.delete_global_ref) {
            f(env, obj);
        }
    }
}

/// `IsSameObject` (slot 24) identity check (local ref vs global ref).
///
/// # Safety
/// `env` must be valid for the calling thread and both refs live on it.
#[cfg(target_os = "android")]
pub unsafe fn is_same_object(env: *mut JEnv, first: JObject, second: JObject) -> bool {
    if first.is_null() || second.is_null() {
        return false;
    }
    // SAFETY: env/obj validity is the caller's contract.
    unsafe {
        match table(env).and_then(|t| t.is_same_object) {
            Some(f) => f(env, first, second) == JNI_TRUE,
            None => false,
        }
    }
}

/// `RegisterNatives` (slot 215) for `class`; clears exceptions on failure.
///
/// # Safety
/// `env` must be valid for the calling thread and `class` a live ref on it.
/// Every `fn_ptr` must match its declared signature and the method must
/// exist on `class` as a native method.
#[cfg(target_os = "android")]
pub unsafe fn register_natives(env: *mut JEnv, class: JClass, methods: &[JNINativeMethod]) -> bool {
    // SAFETY: env/class validity is the caller's contract.
    unsafe {
        if class.is_null() {
            return false;
        }
        let Some(f) = table(env).and_then(|t| t.register_natives) else {
            return false;
        };
        let code = f(env, class, methods.as_ptr(), methods.len() as i32);
        // Clear unconditionally: a failed registration leaves a pending
        // exception that must not leak into the caller's next JNI call.
        let had_exception = clear_pending_exception(env);
        code == JNI_OK && !had_exception
    }
}

/// `NewObjectA` (slot 30) with explicit `jvalue` arguments; clears
/// exceptions on failure and returns null.
///
/// # Safety
/// `env` must be valid for the calling thread, `class`/`ctor` live refs on
/// it, and `args` must match `ctor`'s parameter types.
#[cfg(target_os = "android")]
pub unsafe fn new_object_a(
    env: *mut JEnv,
    class: JClass,
    ctor: JMethodId,
    args: &[JValue],
) -> JObject {
    // SAFETY: env/class/ctor/args validity is the caller's contract.
    unsafe {
        if class.is_null() || ctor.is_null() {
            return std::ptr::null_mut();
        }
        let Some(f) = table(env).and_then(|t| t.new_object_a) else {
            return std::ptr::null_mut();
        };
        let result = f(env, class, ctor, args.as_ptr());
        if exception_pending(env) {
            clear_pending_exception(env);
            if !result.is_null() {
                delete_local_ref(env, result);
            }
            return std::ptr::null_mut();
        }
        result
    }
}

/// `FindClass` (slot 6) by JNI binary name; clears exceptions on failure.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread. The returned
/// local ref belongs to it.
#[cfg(target_os = "android")]
pub unsafe fn find_class(env: *mut JEnv, name: &str) -> JClass {
    // SAFETY: env validity is the caller's contract.
    unsafe {
        let Ok(c_name) = to_cstring(name) else {
            return std::ptr::null_mut();
        };
        let Some(f) = table(env).and_then(|t| t.find_class) else {
            return std::ptr::null_mut();
        };
        let class = f(env, c_name.as_ptr());
        if class.is_null() || exception_pending(env) {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        class
    }
}

/// Loads an application class through `activity.getClassLoader().loadClass(name)`.
///
/// `FindClass` during `NativeActivity.loadNativeCode` uses the framework
/// classloader, which cannot see classes packaged in the app's `classes.dex`.
///
/// # Safety
/// `env` must be valid for the calling thread and `activity` a live ref.
#[cfg(target_os = "android")]
pub unsafe fn load_activity_class(env: *mut JEnv, activity: JObject, dotted_name: &str) -> JClass {
    if env.is_null() || activity.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: env/activity non-null checked above; validity is the caller's contract.
    unsafe {
        let activity_class = get_object_class(env, activity);
        if activity_class.is_null() {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        let get_loader = get_method_id(
            env,
            activity_class,
            "getClassLoader",
            "()Ljava/lang/ClassLoader;",
        );
        delete_local_ref(env, activity_class);
        if get_loader.is_null() {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        let loader = call_object_method_a(env, activity, get_loader, &[]);
        if loader.is_null() {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        let loader_class = get_object_class(env, loader);
        if loader_class.is_null() {
            delete_local_ref(env, loader);
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        let load_class = get_method_id(
            env,
            loader_class,
            "loadClass",
            "(Ljava/lang/String;)Ljava/lang/Class;",
        );
        delete_local_ref(env, loader_class);
        let name_str = new_string_utf(env, dotted_name);
        let result = if load_class.is_null() || name_str.is_null() {
            std::ptr::null_mut()
        } else {
            call_object_method_a(env, loader, load_class, &[JValue { l: name_str }])
        };
        delete_local_ref(env, name_str);
        delete_local_ref(env, loader);
        if result.is_null() || exception_pending(env) {
            clear_pending_exception(env);
            delete_local_ref(env, result);
            return std::ptr::null_mut();
        }
        result
    }
}

/// `NewStringUTF` (slot 167); clears exceptions on failure.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread.
#[cfg(target_os = "android")]
pub unsafe fn new_string_utf(env: *mut JEnv, value: &str) -> JString {
    // SAFETY: env validity is the caller's contract.
    unsafe {
        let Ok(c_value) = to_cstring(value) else {
            return std::ptr::null_mut();
        };
        let Some(f) = table(env).and_then(|t| t.new_string_utf) else {
            return std::ptr::null_mut();
        };
        let string = f(env, c_value.as_ptr());
        if string.is_null() || exception_pending(env) {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        string
    }
}

/// `NewStringUTF` from pre-encoded modified UTF-8 bytes (see
/// [`encode_modified_utf8`]); clears exceptions on failure.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread.
#[cfg(target_os = "android")]
pub unsafe fn new_string_mutf8(env: *mut JEnv, bytes: &[u8]) -> JString {
    // SAFETY: env validity is the caller's contract.
    unsafe {
        let Ok(c_value) = std::ffi::CString::new(bytes) else {
            return std::ptr::null_mut();
        };
        let Some(f) = table(env).and_then(|t| t.new_string_utf) else {
            return std::ptr::null_mut();
        };
        let string = f(env, c_value.as_ptr());
        if string.is_null() || exception_pending(env) {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        string
    }
}

/// `GetObjectClass` (slot 31).
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread; `obj` non-null.
#[cfg(target_os = "android")]
pub unsafe fn get_object_class(env: *mut JEnv, obj: JObject) -> JClass {
    if obj.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: env/obj validity is the caller's contract.
    unsafe {
        match table(env).and_then(|t| t.get_object_class) {
            Some(f) => f(env, obj),
            None => std::ptr::null_mut(),
        }
    }
}

/// `GetMethodID` (slot 33); clears exceptions on failure.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread and `class` a
/// live class ref on it.
#[cfg(target_os = "android")]
pub unsafe fn get_method_id(
    env: *mut JEnv,
    class: JClass,
    name: &str,
    signature: &str,
) -> JMethodId {
    // SAFETY: env/class validity is the caller's contract.
    unsafe {
        if class.is_null() {
            return std::ptr::null_mut();
        }
        let (Ok(c_name), Ok(c_sig)) = (to_cstring(name), to_cstring(signature)) else {
            return std::ptr::null_mut();
        };
        let Some(f) = table(env).and_then(|t| t.get_method_id) else {
            return std::ptr::null_mut();
        };
        let method = f(env, class, c_name.as_ptr(), c_sig.as_ptr());
        if method.is_null() || exception_pending(env) {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        method
    }
}

/// `GetStaticMethodID` (slot 113); clears exceptions on failure.
///
/// # Safety
/// `env` must be a valid `JNIEnv*` for the calling thread and `class` a
/// live class ref on it.
#[cfg(target_os = "android")]
pub unsafe fn get_static_method_id(
    env: *mut JEnv,
    class: JClass,
    name: &str,
    signature: &str,
) -> JMethodId {
    // SAFETY: env/class validity is the caller's contract.
    unsafe {
        if class.is_null() {
            return std::ptr::null_mut();
        }
        let (Ok(c_name), Ok(c_sig)) = (to_cstring(name), to_cstring(signature)) else {
            return std::ptr::null_mut();
        };
        let Some(f) = table(env).and_then(|t| t.get_static_method_id) else {
            return std::ptr::null_mut();
        };
        let method = f(env, class, c_name.as_ptr(), c_sig.as_ptr());
        if method.is_null() || exception_pending(env) {
            clear_pending_exception(env);
            return std::ptr::null_mut();
        }
        method
    }
}

/// `CallObjectMethodA` (slot 36, +0x120) with explicit `jvalue` arguments.
///
/// # Safety
/// `env` must be valid for the calling thread, `obj`/`method` live refs on
/// it, and `args` must match `method`'s parameter types.
#[cfg(target_os = "android")]
pub unsafe fn call_object_method_a(
    env: *mut JEnv,
    obj: JObject,
    method: JMethodId,
    args: &[JValue],
) -> JObject {
    // SAFETY: env/obj/method/args validity is the caller's contract.
    unsafe {
        if obj.is_null() || method.is_null() {
            return std::ptr::null_mut();
        }
        let Some(f) = table(env).and_then(|t| t.call_object_method_a) else {
            return std::ptr::null_mut();
        };
        let result = f(env, obj, method, args.as_ptr());
        if exception_pending(env) {
            clear_pending_exception(env);
            if !result.is_null() {
                delete_local_ref(env, result);
            }
            return std::ptr::null_mut();
        }
        result
    }
}

/// `CallVoidMethodA` (slot 63, +0x1f8). Returns false on failure.
///
/// # Safety
/// Same contract as [`call_object_method_a`].
#[cfg(target_os = "android")]
pub unsafe fn call_void_method_a(
    env: *mut JEnv,
    obj: JObject,
    method: JMethodId,
    args: &[JValue],
) -> bool {
    // SAFETY: env/obj/method/args validity is the caller's contract.
    unsafe {
        if obj.is_null() || method.is_null() {
            return false;
        }
        let Some(f) = table(env).and_then(|t| t.call_void_method_a) else {
            return false;
        };
        f(env, obj, method, args.as_ptr());
        !exception_pending(env) || {
            clear_pending_exception(env);
            false
        }
    }
}

/// `CallBooleanMethodA` (slot 39). Returns false on failure/null.
///
/// # Safety
/// Same contract as [`call_object_method_a`].
#[cfg(target_os = "android")]
pub unsafe fn call_boolean_method_a(
    env: *mut JEnv,
    obj: JObject,
    method: JMethodId,
    args: &[JValue],
) -> bool {
    // SAFETY: env/obj/method/args validity is the caller's contract.
    unsafe {
        if obj.is_null() || method.is_null() {
            return false;
        }
        let Some(f) = table(env).and_then(|t| t.call_boolean_method_a) else {
            return false;
        };
        let result = f(env, obj, method, args.as_ptr());
        if exception_pending(env) {
            clear_pending_exception(env);
            return false;
        }
        result == JNI_TRUE
    }
}

/// `CallIntMethodA` (slot 51, +0x198). Returns `None` on failure so a
/// genuine `0` inset stays distinguishable from a failed call.
///
/// # Safety
/// Same contract as [`call_object_method_a`].
#[cfg(target_os = "android")]
pub unsafe fn call_int_method_a(
    env: *mut JEnv,
    obj: JObject,
    method: JMethodId,
    args: &[JValue],
) -> Option<i32> {
    // SAFETY: env/obj/method/args validity is the caller's contract.
    unsafe {
        if obj.is_null() || method.is_null() {
            return None;
        }
        let f = table(env).and_then(|t| t.call_int_method_a)?;
        let result = f(env, obj, method, args.as_ptr());
        if exception_pending(env) {
            clear_pending_exception(env);
            return None;
        }
        Some(result)
    }
}

/// `CallStaticObjectMethodA` (slot 116). Returns null on failure.
///
/// # Safety
/// `env` must be valid, `class`/`method` live refs on it, args matching.
#[cfg(target_os = "android")]
pub unsafe fn call_static_object_method_a(
    env: *mut JEnv,
    class: JClass,
    method: JMethodId,
    args: &[JValue],
) -> JObject {
    // SAFETY: env/class/method/args validity is the caller's contract.
    unsafe {
        if class.is_null() || method.is_null() {
            return std::ptr::null_mut();
        }
        let Some(f) = table(env).and_then(|t| t.call_static_object_method_a) else {
            return std::ptr::null_mut();
        };
        let result = f(env, class, method, args.as_ptr());
        if exception_pending(env) {
            clear_pending_exception(env);
            if !result.is_null() {
                delete_local_ref(env, result);
            }
            return std::ptr::null_mut();
        }
        result
    }
}

/// Copies a `jstring` into a Rust `String` (`GetStringUTFChars` slot 169 +
/// `ReleaseStringUTFChars` slot 170); the chars are never modified.
///
/// # Safety
/// `env` must be valid for the calling thread and `string` a live
/// `jstring` local/global ref usable from it.
#[cfg(target_os = "android")]
pub unsafe fn jstring_to_string(env: *mut JEnv, string: JString) -> Option<String> {
    // SAFETY: contract forwarded to the capped variant.
    unsafe { jstring_to_string_capped(env, string, usize::MAX) }
}

/// Decodes JNI modified UTF-8 (MUTF-8) into a Rust string.
///
/// `GetStringUTFChars` returns MUTF-8, not standard UTF-8: NUL is `C0 80`
/// and supplementary characters are CESU-8 surrogate pairs. Decoding through
/// UTF-16 keeps both intact (an unpaired surrogate becomes `U+FFFD`).
pub fn decode_modified_utf8(bytes: &[u8]) -> String {
    let mut units: Vec<u16> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let cont = |k: usize| bytes.get(i + k).is_some_and(|b| b & 0xC0 == 0x80);
        if b & 0x80 == 0 {
            units.push(b as u16);
            i += 1;
        } else if b & 0xE0 == 0xC0 && cont(1) {
            units.push((((b & 0x1F) as u16) << 6) | (bytes[i + 1] & 0x3F) as u16);
            i += 2;
        } else if b & 0xF0 == 0xE0 && cont(1) && cont(2) {
            units.push(
                (((b & 0x0F) as u16) << 12)
                    | (((bytes[i + 1] & 0x3F) as u16) << 6)
                    | (bytes[i + 2] & 0x3F) as u16,
            );
            i += 3;
        } else {
            units.push(0xFFFD);
            i += 1;
        }
    }
    String::from_utf16_lossy(&units)
}

/// Encodes a Rust string as JNI modified UTF-8 (MUTF-8) for `NewStringUTF`:
/// the exact inverse of [`decode_modified_utf8`]. NUL becomes `C0 80` and
/// supplementary characters become CESU-8 surrogate pairs, neither of which
/// standard UTF-8 bytes may carry into a JNI string. The result has no NUL
/// terminator; wrap it in a `CString` before passing it to the VM.
pub fn encode_modified_utf8(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len());
    for unit in text.encode_utf16() {
        match unit {
            0 => bytes.extend_from_slice(&[0xC0, 0x80]),
            0x0001..=0x007F => bytes.push(unit as u8),
            0x0080..=0x07FF => {
                bytes.push(0xC0 | (unit >> 6) as u8);
                bytes.push(0x80 | (unit & 0x3F) as u8);
            }
            _ => {
                bytes.push(0xE0 | (unit >> 12) as u8);
                bytes.push(0x80 | ((unit >> 6) & 0x3F) as u8);
                bytes.push(0x80 | (unit & 0x3F) as u8);
            }
        }
    }
    bytes
}

/// Moves `end` back off an incomplete CESU-8 surrogate pair.
///
/// A cap between the two halves of a supplementary character would leave a
/// trailing high surrogate, which decodes to `U+FFFD`. `end` must already be
/// on a MUTF-8 sequence boundary.
pub fn trim_incomplete_surrogate(bytes: &[u8], mut end: usize) -> usize {
    while end >= 3 {
        let seq = &bytes[end - 3..end];
        let is_three_byte = seq[0] & 0xF0 == 0xE0 && seq[1] & 0xC0 == 0x80 && seq[2] & 0xC0 == 0x80;
        if !is_three_byte {
            break;
        }
        let unit = (((seq[0] & 0x0F) as u16) << 12)
            | (((seq[1] & 0x3F) as u16) << 6)
            | (seq[2] & 0x3F) as u16;
        if (0xD800..=0xDBFF).contains(&unit) {
            end -= 3;
        } else {
            break;
        }
    }
    end
}

/// [`jstring_to_string`] copying at most `max_bytes` out of the JNI buffer
/// (on a modified-UTF-8 sequence boundary), so a huge Java string cannot
/// allocate an equally huge Rust string.
///
/// # Safety
/// Same contract as [`jstring_to_string`].
#[cfg(target_os = "android")]
pub unsafe fn jstring_to_string_capped(
    env: *mut JEnv,
    string: JString,
    max_bytes: usize,
) -> Option<String> {
    // SAFETY: env/string validity is the caller's contract.
    unsafe {
        if string.is_null() {
            return None;
        }
        let t = table(env)?;
        let get_chars = t.get_string_utf_chars?;
        let release = t.release_string_utf_chars?;
        let ptr = get_chars(env, string, std::ptr::null_mut());
        if ptr.is_null() {
            clear_pending_exception(env);
            return None;
        }
        // SAFETY: ptr is a NUL-terminated modified-UTF8 buffer owned by the
        // VM until release; read it before releasing and copy only a prefix.
        let bytes = std::ffi::CStr::from_ptr(ptr).to_bytes();
        let mut end = bytes.len().min(max_bytes);
        // Never split a multi-byte sequence: back off to the start of the
        // sequence that straddles the cap.
        while end > 0 && end < bytes.len() && (bytes[end] & 0xC0) == 0x80 {
            end -= 1;
        }
        // And never split a surrogate pair: its trailing half is useless.
        end = trim_incomplete_surrogate(bytes, end);
        let copied = decode_modified_utf8(&bytes[..end]);
        release(env, string, ptr);
        Some(copied)
    }
}

/// Attaches the calling thread to the VM (`AttachCurrentThread`, invoke
/// slot 4) returning its `JNIEnv`. Pair with [`detach_current_thread`].
///
/// # Safety
/// `vm` must be a valid `JavaVM*`; the returned env is thread-local.
#[cfg(target_os = "android")]
pub unsafe fn attach_current_thread(vm: *mut JavaVm) -> Option<*mut JEnv> {
    if vm.is_null() {
        return None;
    }
    // SAFETY: vm validity is the caller's contract.
    unsafe {
        let functions = (*vm).functions;
        if functions.is_null() {
            return None;
        }
        let attach = (*functions).attach_current_thread?;
        let mut env: *mut JEnv = std::ptr::null_mut();
        if attach(vm, &mut env, std::ptr::null_mut()) == JNI_OK && !env.is_null() {
            Some(env)
        } else {
            None
        }
    }
}

/// Detaches the calling thread (`DetachCurrentThread`, invoke slot 5),
/// balancing a previous [`attach_current_thread`].
///
/// # Safety
/// `vm` must be a valid `JavaVM*` and the thread must be attached.
#[cfg(target_os = "android")]
pub unsafe fn detach_current_thread(vm: *mut JavaVm) {
    if vm.is_null() {
        return;
    }
    // SAFETY: vm validity is the caller's contract.
    unsafe {
        let functions = (*vm).functions;
        if functions.is_null() {
            return;
        }
        if let Some(detach) = (*functions).detach_current_thread {
            detach(vm);
        }
    }
}

// ---------------------------------------------------------------------------
// High-level operations (Android only)
// ---------------------------------------------------------------------------

/// Opens `url` in the system browser (`Intent.ACTION_VIEW` + `startActivity`
/// on the activity). Should be invoked on the main UI thread with `act.env`
/// and a live `NativeActivity` reference. Returns `Err(BrowserOpenFailure)`
/// with the failing stage and cleared exception class name (never the URL or
/// exception message) on any JNI failure; all local refs are deleted.
///
/// # Safety
/// `env` must be valid for the calling thread (or null, reported as
/// `stage=null_env`) and `activity` a live ref to the `NativeActivity`
/// instance usable from that thread (or null, reported as `stage=null_activity`).
#[cfg(target_os = "android")]
pub unsafe fn open_browser(
    env: *mut JEnv,
    activity: JObject,
    url: &str,
) -> Result<(), BrowserOpenFailure> {
    if env.is_null() {
        return Err(BrowserOpenFailure::at("null_env"));
    }
    if activity.is_null() {
        return Err(BrowserOpenFailure::at("null_activity"));
    }
    // SAFETY: env/activity non-null checked above; validity is the caller's contract.
    unsafe {
        let mut locals: Vec<JObject> = Vec::new();
        let result = (|| -> Result<(), BrowserOpenFailure> {
            let find_class_checked = |name: &str, stage: &'static str| {
                let Ok(c_name) = to_cstring(name) else {
                    return Err(BrowserOpenFailure::at(stage));
                };
                let Some(f) = table(env).and_then(|t| t.find_class) else {
                    return Err(BrowserOpenFailure::at(stage));
                };
                let class = f(env, c_name.as_ptr());
                if exception_pending(env) {
                    let exc = take_exception_class_name(env);
                    delete_local_ref(env, class);
                    return Err(BrowserOpenFailure::with_exception(stage, exc));
                }
                if class.is_null() {
                    return Err(BrowserOpenFailure::at(stage));
                }
                Ok(class)
            };

            let get_method_checked =
                |class: JClass, name: &str, sig: &str, is_static: bool, stage: &'static str| {
                    let (Ok(c_name), Ok(c_sig)) = (to_cstring(name), to_cstring(sig)) else {
                        return Err(BrowserOpenFailure::at(stage));
                    };
                    let method = if is_static {
                        let Some(f) = table(env).and_then(|t| t.get_static_method_id) else {
                            return Err(BrowserOpenFailure::at(stage));
                        };
                        f(env, class, c_name.as_ptr(), c_sig.as_ptr())
                    } else {
                        let Some(f) = table(env).and_then(|t| t.get_method_id) else {
                            return Err(BrowserOpenFailure::at(stage));
                        };
                        f(env, class, c_name.as_ptr(), c_sig.as_ptr())
                    };
                    if exception_pending(env) {
                        let exc = take_exception_class_name(env);
                        return Err(BrowserOpenFailure::with_exception(stage, exc));
                    }
                    if method.is_null() {
                        return Err(BrowserOpenFailure::at(stage));
                    }
                    Ok(method)
                };

            let new_string_checked = |value: &str, stage: &'static str| {
                let Ok(c_value) = to_cstring(value) else {
                    return Err(BrowserOpenFailure::at(stage));
                };
                let Some(f) = table(env).and_then(|t| t.new_string_utf) else {
                    return Err(BrowserOpenFailure::at(stage));
                };
                let s = f(env, c_value.as_ptr());
                if exception_pending(env) {
                    let exc = take_exception_class_name(env);
                    delete_local_ref(env, s);
                    return Err(BrowserOpenFailure::with_exception(stage, exc));
                }
                if s.is_null() {
                    return Err(BrowserOpenFailure::at(stage));
                }
                Ok(s)
            };

            let intent_class = find_class_checked(INTENT_CLASS, "find_intent_class")?;
            locals.push(intent_class);

            let uri_class = find_class_checked(URI_CLASS, "find_uri_class")?;
            locals.push(uri_class);

            let parse = get_method_checked(
                uri_class,
                "parse",
                URI_PARSE_SIG,
                true,
                "get_uri_parse_method",
            )?;
            let url_string = new_string_checked(url, "new_url_string")?;
            locals.push(url_string);

            let call_static_obj = table(env)
                .and_then(|t| t.call_static_object_method_a)
                .ok_or_else(|| BrowserOpenFailure::at("uri_parse"))?;
            let uri = call_static_obj(env, uri_class, parse, [JValue { l: url_string }].as_ptr());
            if exception_pending(env) {
                let exc = take_exception_class_name(env);
                delete_local_ref(env, uri);
                return Err(BrowserOpenFailure::with_exception("uri_parse", exc));
            }
            if uri.is_null() {
                return Err(BrowserOpenFailure::at("uri_parse"));
            }
            locals.push(uri);

            let init = get_method_checked(
                intent_class,
                "<init>",
                INTENT_INIT_SIG,
                false,
                "get_intent_init_method",
            )?;
            let action = new_string_checked(INTENT_ACTION_VIEW, "new_action_string")?;
            locals.push(action);

            let new_obj = table(env)
                .and_then(|t| t.new_object_a)
                .ok_or_else(|| BrowserOpenFailure::at("new_intent"))?;
            let intent = new_obj(
                env,
                intent_class,
                init,
                [JValue { l: action }, JValue { l: uri }].as_ptr(),
            );
            if exception_pending(env) {
                let exc = take_exception_class_name(env);
                delete_local_ref(env, intent);
                return Err(BrowserOpenFailure::with_exception("new_intent", exc));
            }
            if intent.is_null() {
                return Err(BrowserOpenFailure::at("new_intent"));
            }
            locals.push(intent);

            let activity_class = get_object_class(env, activity);
            if exception_pending(env) {
                let exc = take_exception_class_name(env);
                delete_local_ref(env, activity_class);
                return Err(BrowserOpenFailure::with_exception(
                    "get_activity_class",
                    exc,
                ));
            }
            if activity_class.is_null() {
                return Err(BrowserOpenFailure::at("get_activity_class"));
            }
            locals.push(activity_class);

            let start = get_method_checked(
                activity_class,
                "startActivity",
                "(Landroid/content/Intent;)V",
                false,
                "get_start_activity_method",
            )?;
            let call_void = table(env)
                .and_then(|t| t.call_void_method_a)
                .ok_or_else(|| BrowserOpenFailure::at("start_activity"))?;
            call_void(env, activity, start, [JValue { l: intent }].as_ptr());
            if exception_pending(env) {
                let exc = take_exception_class_name(env);
                return Err(BrowserOpenFailure::with_exception("start_activity", exc));
            }
            Ok(())
        })();

        for local in locals {
            delete_local_ref(env, local);
        }
        let _ = clear_pending_exception(env);
        result
    }
}

/// Truncates `text` to at most `max_bytes` on a UTF-8 character boundary.
pub fn truncate_utf8_bytes(text: String, max_bytes: usize) -> String {
    let end = utf8_prefix(&text, max_bytes).len();
    let mut text = text;
    text.truncate(end);
    text
}

/// Borrowed prefix of `text` at most `max_bytes` long, ending on a char
/// boundary. Lets callers bound a borrowed string without first cloning it.
fn utf8_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    &text[..end]
}

/// Reads the launch-intent data URI (`getIntent().getData().toString()`,
/// e.g. `spotifast://callback?code=...`), or `None` when absent/failing.
///
/// # Safety
/// `env` must be valid for the calling thread and `activity` a live ref
/// to the `NativeActivity` instance usable from that thread.
#[cfg(target_os = "android")]
pub unsafe fn get_activity_intent_data_uri(env: *mut JEnv, activity: JObject) -> Option<String> {
    // SAFETY: env/activity validity is the caller's contract.
    unsafe {
        let mut locals: Vec<JObject> = Vec::new();
        let result = (|| -> Option<String> {
            let activity_class = get_object_class(env, activity);
            if activity_class.is_null() {
                return None;
            }
            locals.push(activity_class);
            let intent = call_object_method_a(
                env,
                activity,
                get_method_id(
                    env,
                    activity_class,
                    "getIntent",
                    "()Landroid/content/Intent;",
                ),
                &[],
            );
            if intent.is_null() {
                return None;
            }
            locals.push(intent);
            let intent_class = get_object_class(env, intent);
            if intent_class.is_null() {
                return None;
            }
            locals.push(intent_class);
            let uri = call_object_method_a(
                env,
                intent,
                get_method_id(env, intent_class, "getData", "()Landroid/net/Uri;"),
                &[],
            );
            if uri.is_null() {
                return None;
            }
            locals.push(uri);
            let uri_class = get_object_class(env, uri);
            if uri_class.is_null() {
                return None;
            }
            locals.push(uri_class);
            let text = call_object_method_a(
                env,
                uri,
                get_method_id(env, uri_class, "toString", "()Ljava/lang/String;"),
                &[],
            );
            if text.is_null() {
                return None;
            }
            locals.push(text);
            jstring_to_string(env, text)
        })();
        for local in locals {
            delete_local_ref(env, local);
        }
        let _ = clear_pending_exception(env);
        result
    }
}

/// Queries `Resources.getDisplayMetrics().density` for DPI scaling
/// (field read via `GetFieldID`/`GetFloatField` slots 94/102).
///
/// # Safety
/// `env` must be valid for the calling thread and `activity` a live ref
/// to the calling context usable from that thread.
#[cfg(target_os = "android")]
pub unsafe fn get_display_density(env: *mut JEnv, activity: JObject) -> Option<f32> {
    // SAFETY: env/activity validity is the caller's contract.
    unsafe {
        let mut locals: Vec<JObject> = Vec::new();
        let result = (|| -> Option<f32> {
            let activity_class = get_object_class(env, activity);
            if activity_class.is_null() {
                return None;
            }
            locals.push(activity_class);
            let resources = call_object_method_a(
                env,
                activity,
                get_method_id(
                    env,
                    activity_class,
                    "getResources",
                    "()Landroid/content/res/Resources;",
                ),
                &[],
            );
            if resources.is_null() {
                return None;
            }
            locals.push(resources);
            let resources_class = get_object_class(env, resources);
            if resources_class.is_null() {
                return None;
            }
            locals.push(resources_class);
            let metrics = call_object_method_a(
                env,
                resources,
                get_method_id(
                    env,
                    resources_class,
                    "getDisplayMetrics",
                    "()Landroid/util/DisplayMetrics;",
                ),
                &[],
            );
            if metrics.is_null() {
                return None;
            }
            locals.push(metrics);
            let metrics_class = get_object_class(env, metrics);
            if metrics_class.is_null() {
                return None;
            }
            locals.push(metrics_class);
            let t = table(env)?;
            let get_field = t.get_field_id?;
            let get_float = t.get_float_field?;
            let density_name = to_cstring("density").ok()?;
            let density_sig = to_cstring("F").ok()?;
            let field = get_field(
                env,
                metrics_class,
                density_name.as_ptr(),
                density_sig.as_ptr(),
            );
            if field.is_null() || exception_pending(env) {
                clear_pending_exception(env);
                return None;
            }
            let density = get_float(env, metrics, field);
            if exception_pending(env) {
                clear_pending_exception(env);
                return None;
            }
            if density > 0.0 && density.is_finite() {
                Some(density)
            } else {
                None
            }
        })();
        for local in locals {
            delete_local_ref(env, local);
        }
        result
    }
}

/// Calls `NativeBridge.showField` on a live bridge instance. The Java side
/// marshals to the UI thread internally. Text is modified UTF-8 (never
/// logged); the caller bounds it. Returns whether the call succeeded.
///
/// # Safety
/// `env` must be valid for the calling thread and `bridge` a live ref to a
/// `NativeBridge` instance usable from it.
#[cfg(target_os = "android")]
#[allow(clippy::too_many_arguments)]
pub unsafe fn show_native_field(
    env: *mut JEnv,
    bridge: JObject,
    field_id: i32,
    x_px: i32,
    y_px: i32,
    w_px: i32,
    h_px: i32,
    text: &str,
    input_type: i32,
    ime_options: i32,
    text_size_px: f32,
    text_color_argb: i32,
) -> bool {
    if env.is_null() || bridge.is_null() {
        return false;
    }
    // SAFETY: env/bridge non-null checked above; validity is the caller's contract.
    unsafe {
        let bridge_class = get_object_class(env, bridge);
        if bridge_class.is_null() {
            return false;
        }
        let method = get_method_id(env, bridge_class, "showField", NATIVE_BRIDGE_SHOW_FIELD_SIG);
        let text_string = new_string_mutf8(env, &encode_modified_utf8(text));
        let called = !method.is_null()
            && !text_string.is_null()
            && call_void_method_a(
                env,
                bridge,
                method,
                &[
                    JValue { i: field_id },
                    JValue { i: x_px },
                    JValue { i: y_px },
                    JValue { i: w_px },
                    JValue { i: h_px },
                    JValue { l: text_string },
                    JValue { i: input_type },
                    JValue { i: ime_options },
                    JValue { f: text_size_px },
                    JValue { i: text_color_argb },
                ],
            );
        delete_local_ref(env, text_string);
        delete_local_ref(env, bridge_class);
        called && !clear_pending_exception(env)
    }
}

/// Calls `NativeBridge.updateFieldRect` on a live bridge instance.
///
/// # Safety
/// Same contract as [`show_native_field`].
#[cfg(target_os = "android")]
pub unsafe fn update_native_field_rect(
    env: *mut JEnv,
    bridge: JObject,
    field_id: i32,
    x_px: i32,
    y_px: i32,
    w_px: i32,
    h_px: i32,
) -> bool {
    if env.is_null() || bridge.is_null() {
        return false;
    }
    // SAFETY: env/bridge non-null checked above; validity is the caller's contract.
    unsafe {
        let bridge_class = get_object_class(env, bridge);
        if bridge_class.is_null() {
            return false;
        }
        let method = get_method_id(
            env,
            bridge_class,
            "updateFieldRect",
            NATIVE_BRIDGE_UPDATE_FIELD_RECT_SIG,
        );
        let called = !method.is_null()
            && call_void_method_a(
                env,
                bridge,
                method,
                &[
                    JValue { i: field_id },
                    JValue { i: x_px },
                    JValue { i: y_px },
                    JValue { i: w_px },
                    JValue { i: h_px },
                ],
            );
        delete_local_ref(env, bridge_class);
        called && !clear_pending_exception(env)
    }
}

/// Calls `NativeBridge.setFieldText` on a live bridge instance. Text is
/// modified UTF-8 (never logged); the caller bounds it.
///
/// # Safety
/// Same contract as [`show_native_field`].
#[cfg(target_os = "android")]
pub unsafe fn set_native_field_text(
    env: *mut JEnv,
    bridge: JObject,
    field_id: i32,
    text: &str,
    expected_revision: i32,
) -> bool {
    if env.is_null() || bridge.is_null() {
        return false;
    }
    // SAFETY: env/bridge non-null checked above; validity is the caller's contract.
    unsafe {
        let bridge_class = get_object_class(env, bridge);
        if bridge_class.is_null() {
            return false;
        }
        let method = get_method_id(
            env,
            bridge_class,
            "setFieldText",
            NATIVE_BRIDGE_SET_FIELD_TEXT_SIG,
        );
        let text_string = new_string_mutf8(env, &encode_modified_utf8(text));
        let called = !method.is_null()
            && !text_string.is_null()
            && call_void_method_a(
                env,
                bridge,
                method,
                &[
                    JValue { i: field_id },
                    JValue { l: text_string },
                    JValue {
                        i: expected_revision,
                    },
                ],
            );
        delete_local_ref(env, text_string);
        delete_local_ref(env, bridge_class);
        called && !clear_pending_exception(env)
    }
}

/// Calls `NativeBridge.hideField` on a live bridge instance.
///
/// # Safety
/// Same contract as [`show_native_field`].
#[cfg(target_os = "android")]
pub unsafe fn hide_native_field(env: *mut JEnv, bridge: JObject, field_id: i32) -> bool {
    if env.is_null() || bridge.is_null() {
        return false;
    }
    // SAFETY: env/bridge non-null checked above; validity is the caller's contract.
    unsafe {
        let bridge_class = get_object_class(env, bridge);
        if bridge_class.is_null() {
            return false;
        }
        let method = get_method_id(env, bridge_class, "hideField", NATIVE_BRIDGE_HIDE_FIELD_SIG);
        let called =
            !method.is_null() && call_void_method_a(env, bridge, method, &[JValue { i: field_id }]);
        delete_local_ref(env, bridge_class);
        called && !clear_pending_exception(env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_constants_are_well_formed() {
        // Verified against android-35/android.jar via javap -constants.
        assert_eq!(INTENT_ACTION_VIEW, "android.intent.action.VIEW");
        assert_eq!(INTENT_CLASS, "android/content/Intent");
        assert_eq!(URI_CLASS, "android/net/Uri");
        assert_eq!(INTENT_INIT_SIG, "(Ljava/lang/String;Landroid/net/Uri;)V");
        assert_eq!(URI_PARSE_SIG, "(Ljava/lang/String;)Landroid/net/Uri;");
    }

    #[test]
    fn browser_open_failure_formats_stage_and_exception_class() {
        let plain = BrowserOpenFailure::at("null_env");
        assert_eq!(plain.to_string(), "stage=null_env");
        let exc = BrowserOpenFailure::with_exception(
            "start_activity",
            Some("android.content.ActivityNotFoundException".to_string()),
        );
        assert_eq!(
            exc.to_string(),
            "stage=start_activity exception=android.content.ActivityNotFoundException"
        );
    }

    #[test]
    fn native_bridge_jni_signatures_and_constants_match_android_sdk() {
        // Guards the pinned NativeBridge signatures against drift.
        assert_eq!(NATIVE_BRIDGE_CLASS, "com/spotifast/android/NativeBridge");
        assert_eq!(
            NATIVE_BRIDGE_CLASS_DOT,
            "com.spotifast.android.NativeBridge"
        );
        assert_eq!(NATIVE_BRIDGE_CTOR_SIG, "(Landroid/app/Activity;)V");
        assert_eq!(
            NATIVE_BRIDGE_SHOW_FIELD_SIG,
            "(IIIIILjava/lang/String;IIFI)V"
        );
        assert_eq!(NATIVE_BRIDGE_UPDATE_FIELD_RECT_SIG, "(IIIII)V");
        assert_eq!(NATIVE_BRIDGE_SET_FIELD_TEXT_SIG, "(ILjava/lang/String;I)V");
        assert_eq!(NATIVE_BRIDGE_HIDE_FIELD_SIG, "(I)V");
        assert_eq!(NATIVE_BRIDGE_ON_TEXT_CHANGED_SIG, "(ILjava/lang/String;I)V");
        assert_eq!(NATIVE_BRIDGE_ON_TEXT_SUBMIT_SIG, "(I)V");
        assert_eq!(
            NATIVE_BRIDGE_ON_TEXT_FOCUS_LOST_SIG,
            "(ILjava/lang/String;)V"
        );
        assert_eq!(NATIVE_BRIDGE_ON_INSETS_SIG, "(IIIIIZF)V");
        // InputType / EditorInfo values verified against android.jar via javap.
        assert_eq!(INPUT_TYPE_CLASS_TEXT, 1);
        assert_eq!(INPUT_TYPE_TEXT_FLAG_NO_SUGGESTIONS, 524_288);
        assert_eq!(IME_ACTION_DONE, 6);
        assert_eq!(IME_ACTION_SEARCH, 3);
    }

    #[test]
    fn modified_utf8_decoding_keeps_nul_and_non_bmp_chars() {
        // "a\0b": JNI encodes NUL as C0 80, not a raw zero byte.
        assert_eq!(decode_modified_utf8(&[0x61, 0xC0, 0x80, 0x62]), "a\0b");
        // U+1F600 is the CESU-8 surrogate pair D83D DE00.
        assert_eq!(
            decode_modified_utf8(&[0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80]),
            "\u{1F600}"
        );
        // Invalid bytes become the replacement character, never a panic.
        assert_eq!(decode_modified_utf8(&[0xFF, 0x61]), "\u{FFFD}a");
        assert_eq!(decode_modified_utf8(&[]), "");
    }

    #[test]
    fn modified_utf8_encoding_round_trips_nul_and_non_bmp_chars() {
        // Encoding is the exact inverse of decoding, including the two
        // cases where standard UTF-8 bytes would corrupt a JNI string.
        for text in ["plain", "a\0b", "\u{1F600} tail", "éß", ""] {
            assert_eq!(decode_modified_utf8(&encode_modified_utf8(text)), text);
        }
        assert_eq!(encode_modified_utf8("a\0b"), vec![0x61, 0xC0, 0x80, 0x62]);
        assert_eq!(
            encode_modified_utf8("\u{1F600}"),
            vec![0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80]
        );
        assert!(!encode_modified_utf8("a\0b").contains(&0));
    }

    #[test]
    fn modified_utf8_read_budget_covers_the_decoded_native_text_budget() {
        // 800 emoji are 3200 standard UTF-8 bytes (inside the 4096 budget)
        // and 4800 MUTF-8 bytes; the read path must copy enough raw MUTF-8
        // bytes to decode them all before applying the decoded cap.
        let emoji = "\u{1F600}".repeat(800);
        assert!(emoji.len() <= MAX_NATIVE_TEXT_BYTES);
        let encoded = encode_modified_utf8(&emoji);
        assert_eq!(encoded.len(), 4800);
        assert!(encoded.len() <= MAX_NATIVE_TEXT_MUTF8_BYTES);
        assert_eq!(decode_modified_utf8(&encoded), emoji);
        // NUL is the worst case: 1 standard UTF-8 byte -> 2 MUTF-8 bytes.
        let nuls = "\0".repeat(MAX_NATIVE_TEXT_BYTES);
        assert_eq!(
            encode_modified_utf8(&nuls).len(),
            MAX_NATIVE_TEXT_MUTF8_BYTES
        );
    }

    #[test]
    fn surrogate_cap_never_splits_a_pair() {
        // "😀" = high surrogate D83D then low DE00, 3 MUTF-8 bytes each.
        let emoji = [0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80];
        // A cap between the halves drops the high surrogate instead of
        // decoding it to U+FFFD.
        assert_eq!(trim_incomplete_surrogate(&emoji, 3), 0);
        assert_eq!(trim_incomplete_surrogate(&emoji, 6), 6);
        // A complete BMP character (é = U+00E9) is kept.
        let e_acute = [0xC3, 0xA9];
        assert_eq!(trim_incomplete_surrogate(&e_acute, 2), 2);
        assert_eq!(trim_incomplete_surrogate(&[], 0), 0);
    }

    #[test]
    fn truncate_utf8_bytes_keeps_char_boundaries() {
        assert_eq!(truncate_utf8_bytes("abc".to_string(), 10), "abc");
        assert_eq!(truncate_utf8_bytes("abcdef".to_string(), 3), "abc");
        // 'é' is 2 bytes; capping at 3 bytes must drop the partial character.
        assert_eq!(truncate_utf8_bytes("abé".to_string(), 3), "ab");
        assert_eq!(truncate_utf8_bytes("abé".to_string(), 4), "abé");
        // The borrowed prefix caps before any allocation and keeps char
        // boundaries.
        assert_eq!(utf8_prefix("abcdef", 3), "abc");
        assert_eq!(utf8_prefix("abé", 3), "ab");
        assert_eq!(utf8_prefix("abc", 10), "abc");
        assert_eq!(utf8_prefix("", 0), "");
    }

    #[test]
    fn cstring_conversion_rejects_embedded_nul() {
        assert!(to_cstring("android/content/Intent").is_ok());
        assert!(to_cstring("bad\0name").is_err());
    }
}
