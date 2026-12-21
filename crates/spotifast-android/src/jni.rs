//! Pure-Rust raw JNI helpers (zero Java/Kotlin files).
//!
//! All calls go through the typed [`JNINativeInterface`] slots in
//! [`crate::ffi`] (`CallObjectMethodA` at +0x120, `CallVoidMethodA` at
//! +0x1f8, ...) with explicit [`JValue`] argument arrays, avoiding Rust's
//! unstable C-variadics. Every helper checks the current thread's
//! `JNIEnv`, clears any pending exception before returning failure, and
//! deletes local refs it created.
//!
//! The high-level operations are opening a URL in the system browser via
//! `Intent.ACTION_VIEW`, showing/hiding the soft keyboard (primary:
//! `ANativeActivity_showSoftInput`/`hideSoftInput`; fallback: JNI through
//! the `InputMethodManager`), reading the launch-intent data URI
//! (`spotifast://callback?...`), and querying display density.

use std::ffi::CString;

use crate::ffi::*;

/// `android.content.Intent.ACTION_VIEW`.
pub const INTENT_ACTION_VIEW: &str = "android.content.Intent.ACTION_VIEW";
/// JNI class name of `android.content.Intent`.
pub const INTENT_CLASS: &str = "android/content/Intent";
/// JNI class name of `android.net.Uri`.
pub const URI_CLASS: &str = "android/net/Uri";
/// `Intent.<init>(String, Uri)` signature.
pub const INTENT_INIT_SIG: &str = "(Ljava/lang/String;Landroid/net/Uri;)V";
/// `Uri.parse(String)` signature.
pub const URI_PARSE_SIG: &str = "(Ljava/lang/String;)Landroid/net/Uri;";
/// `InputMethodManager.showSoftInput(View, int)` signature.
pub const SHOW_SOFT_INPUT_VIEW_SIG: &str = "(Landroid/view/View;I)Z";
/// `InputMethodManager.hideSoftInputFromWindow(IBinder, int)` signature.
pub const HIDE_SOFT_INPUT_FROM_WINDOW_SIG: &str = "(Landroid/os/IBinder;I)Z";
/// `WindowInsetsController.show(int)` / `.hide(int)` signature.
pub const WINDOW_INSETS_CONTROLLER_SIG: &str = "(I)V";
/// `WindowInsets.getInsets(int)` signature (API 30+).
pub const WINDOW_INSETS_GET_INSETS_SIG: &str = "(I)Landroid/graphics/Insets;";

/// Platform seam for showing/hiding the soft keyboard (allows unit tests on
/// Linux to assert focus/unfocus/enter dispatch without an Android JVM).
pub trait SoftKeyboardSeam {
    fn show_soft_keyboard(&mut self);
    fn hide_soft_keyboard(&mut self);
}

/// Window insets in physical pixels, clamped to be non-negative per side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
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
        // VM until release; copy it out before releasing.
        let copied = std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned();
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
/// on the activity). `activity` is any object ref usable from `env`'s
/// thread (a global ref is recommended). Returns false on any JNI failure
/// (exceptions are cleared, local refs deleted).
///
/// # Safety
/// `env` must be valid for the calling thread and `activity` a live ref
/// to the `NativeActivity` instance usable from that thread.
#[cfg(target_os = "android")]
pub unsafe fn open_browser(env: *mut JEnv, activity: JObject, url: &str) -> bool {
    // SAFETY: env/activity validity is the caller's contract.
    unsafe {
        let mut locals: Vec<JObject> = Vec::new();
        let mut ok = true;

        let intent_class = find_class(env, INTENT_CLASS);
        if intent_class.is_null() {
            ok = false;
        }
        if ok {
            locals.push(intent_class);
        }

        // Uri.parse(url)
        let mut uri: JObject = std::ptr::null_mut();
        if ok {
            let uri_class = find_class(env, URI_CLASS);
            if uri_class.is_null() {
                ok = false;
            } else {
                locals.push(uri_class);
                let parse = get_static_method_id(env, uri_class, "parse", URI_PARSE_SIG);
                let url_string = new_string_utf(env, url);
                if parse.is_null() || url_string.is_null() {
                    ok = false;
                } else {
                    uri = call_static_object_method_a(
                        env,
                        uri_class,
                        parse,
                        &[JValue { l: url_string }],
                    );
                    if uri.is_null() {
                        ok = false;
                    } else {
                        locals.push(uri);
                    }
                }
                delete_local_ref(env, url_string);
            }
        }

        // new Intent(ACTION_VIEW, uri)
        let mut intent: JObject = std::ptr::null_mut();
        if ok {
            let init = get_method_id(env, intent_class, "<init>", INTENT_INIT_SIG);
            let action = new_string_utf(env, INTENT_ACTION_VIEW);
            let ctor = table(env).and_then(|t| t.new_object_a);
            if init.is_null() || action.is_null() || ctor.is_none() {
                ok = false;
            } else if let Some(new_object_a) = ctor {
                intent = new_object_a(
                    env,
                    intent_class,
                    init,
                    [JValue { l: action }, JValue { l: uri }].as_ptr(),
                );
                if intent.is_null() || exception_pending(env) {
                    clear_pending_exception(env);
                    if !intent.is_null() {
                        delete_local_ref(env, intent);
                        intent = std::ptr::null_mut();
                    }
                    ok = false;
                } else {
                    locals.push(intent);
                }
            }
            delete_local_ref(env, action);
        }

        // activity.startActivity(intent)
        if ok {
            let activity_class = get_object_class(env, activity);
            if activity_class.is_null() {
                ok = false;
            } else {
                locals.push(activity_class);
                let start = get_method_id(
                    env,
                    activity_class,
                    "startActivity",
                    "(Landroid/content/Intent;)V",
                );
                if start.is_null()
                    || !call_void_method_a(env, activity, start, &[JValue { l: intent }])
                {
                    ok = false;
                }
            }
        }

        for local in locals {
            delete_local_ref(env, local);
        }
        ok && !clear_pending_exception(env)
    }
}

/// Shows the soft keyboard via `ANativeActivity_showSoftInput` using
/// `SHOW_SOFT_INPUT_IMPLICIT` (`SHOW_FORCED` is deprecated on API 33+).
/// Returns false for a null activity.
///
/// # Safety
/// `activity` must be a valid `ANativeActivity*` (or null).
pub unsafe fn show_soft_keyboard(activity: *mut ANativeActivity) -> bool {
    #[cfg(target_os = "android")]
    // SAFETY: null checked; showSoftInput only enqueues a main-thread call.
    unsafe {
        if activity.is_null() {
            return false;
        }
        ANativeActivity_showSoftInput(activity, SHOW_SOFT_INPUT_IMPLICIT);
        true
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = activity;
        false
    }
}

/// Hides the soft keyboard via `ANativeActivity_hideSoftInput` (primary,
/// thread-safe). Returns false for a null activity.
///
/// # Safety
/// `activity` must be a valid `ANativeActivity*` (or null).
pub unsafe fn hide_soft_keyboard(activity: *mut ANativeActivity) -> bool {
    #[cfg(target_os = "android")]
    // SAFETY: null checked; hideSoftInput only enqueues a main-thread call.
    unsafe {
        if activity.is_null() {
            return false;
        }
        ANativeActivity_hideSoftInput(activity, HIDE_SOFT_INPUT_IMPLICIT_ONLY);
        true
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = activity;
        false
    }
}

/// Shows or hides the soft keyboard via JNI on the **main UI thread**.
///
/// On API 30+ (including targetSdk 35 / Pixel 9a), requests focus on the decor
/// view and prefers `Window.getInsetsController().show/hide(Type.ime())`,
/// falling back to `InputMethodManager.showSoftInput(View, int)` /
/// `hideSoftInputFromWindow(IBinder, int)` with their real Android signatures.
///
/// # Safety
/// `env` must be valid for the calling **main** thread and `activity` a live
/// ref to the `NativeActivity` instance usable from it.
#[cfg(target_os = "android")]
pub unsafe fn set_soft_keyboard_visible_jni(
    env: *mut JEnv,
    activity: JObject,
    sdk_version: i32,
    show: bool,
) -> bool {
    // SAFETY: env/activity validity on the main thread is the caller's contract.
    unsafe {
        let mut locals: Vec<JObject> = Vec::new();
        let result = (|| -> bool {
            let activity_class = get_object_class(env, activity);
            if activity_class.is_null() {
                return false;
            }
            locals.push(activity_class);
            let get_window =
                get_method_id(env, activity_class, "getWindow", "()Landroid/view/Window;");
            let window = call_object_method_a(env, activity, get_window, &[]);
            if window.is_null() {
                return false;
            }
            locals.push(window);
            let window_class = get_object_class(env, window);
            if window_class.is_null() {
                return false;
            }
            locals.push(window_class);
            let decor_view = call_object_method_a(
                env,
                window,
                get_method_id(env, window_class, "getDecorView", "()Landroid/view/View;"),
                &[],
            );
            if decor_view.is_null() {
                return false;
            }
            locals.push(decor_view);
            let decor_class = get_object_class(env, decor_view);
            if decor_class.is_null() {
                return false;
            }
            locals.push(decor_class);

            if show {
                // NativeActivity has no EditText; make the decor view focusable
                // and request focus so InputMethodManager accepts the IME target.
                let set_focusable = get_method_id(env, decor_class, "setFocusable", "(Z)V");
                let _ =
                    call_void_method_a(env, decor_view, set_focusable, &[JValue { z: JNI_TRUE }]);
                let set_touch_focus =
                    get_method_id(env, decor_class, "setFocusableInTouchMode", "(Z)V");
                let _ =
                    call_void_method_a(env, decor_view, set_touch_focus, &[JValue { z: JNI_TRUE }]);
                let req_focus = get_method_id(env, decor_class, "requestFocus", "()Z");
                let _ = call_boolean_method_a(env, decor_view, req_focus, &[]);
            }

            // Modern path (API 30+): WindowInsetsController.show/hide(Type.ime()).
            if sdk_version >= 30 {
                let get_ctrl = get_method_id(
                    env,
                    window_class,
                    "getInsetsController",
                    "()Landroid/view/WindowInsetsController;",
                );
                let controller = call_object_method_a(env, window, get_ctrl, &[]);
                if !controller.is_null() {
                    locals.push(controller);
                    let ctrl_class = get_object_class(env, controller);
                    if !ctrl_class.is_null() {
                        locals.push(ctrl_class);
                    }
                    let type_class = find_class(env, "android/view/WindowInsets$Type");
                    if !type_class.is_null() {
                        locals.push(type_class);
                    }
                    if !ctrl_class.is_null() && !type_class.is_null() {
                        let ime_fn = get_static_method_id(env, type_class, "ime", "()I");
                        let ime_mask = if !ime_fn.is_null() {
                            table(env)
                                .and_then(|t| t.call_static_int_method_a)
                                .map(|f| f(env, type_class, ime_fn, std::ptr::null()))
                                .unwrap_or(0)
                        } else {
                            0
                        };
                        if exception_pending(env) {
                            clear_pending_exception(env);
                        } else if ime_mask != 0 {
                            let op_name = if show { "show" } else { "hide" };
                            let op = get_method_id(
                                env,
                                ctrl_class,
                                op_name,
                                WINDOW_INSETS_CONTROLLER_SIG,
                            );
                            if !op.is_null()
                                && call_void_method_a(
                                    env,
                                    controller,
                                    op,
                                    &[JValue { i: ime_mask }],
                                )
                            {
                                return true;
                            }
                        }
                    }
                }
            }

            // Fallback path: InputMethodManager with correct Android signatures.
            let service_name = new_string_utf(env, "input_method");
            if service_name.is_null() {
                return false;
            }
            locals.push(service_name);
            let imm = call_object_method_a(
                env,
                activity,
                get_method_id(
                    env,
                    activity_class,
                    "getSystemService",
                    "(Ljava/lang/String;)Ljava/lang/Object;",
                ),
                &[JValue { l: service_name }],
            );
            if imm.is_null() {
                return false;
            }
            locals.push(imm);
            let imm_class = get_object_class(env, imm);
            if imm_class.is_null() {
                return false;
            }
            locals.push(imm_class);
            if show {
                call_boolean_method_a(
                    env,
                    imm,
                    get_method_id(env, imm_class, "showSoftInput", SHOW_SOFT_INPUT_VIEW_SIG),
                    &[
                        JValue { l: decor_view },
                        JValue {
                            i: SHOW_SOFT_INPUT_IMPLICIT as i32,
                        },
                    ],
                )
            } else {
                let token = call_object_method_a(
                    env,
                    decor_view,
                    get_method_id(env, decor_class, "getWindowToken", "()Landroid/os/IBinder;"),
                    &[],
                );
                if token.is_null() {
                    return false;
                }
                locals.push(token);
                call_boolean_method_a(
                    env,
                    imm,
                    get_method_id(
                        env,
                        imm_class,
                        "hideSoftInputFromWindow",
                        HIDE_SOFT_INPUT_FROM_WINDOW_SIG,
                    ),
                    &[JValue { l: token }, JValue { i: 0 }],
                )
            }
        })();
        for local in locals {
            delete_local_ref(env, local);
        }
        result && !clear_pending_exception(env)
    }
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

/// Queries window insets in pixels via pure JNI polling:
/// `getWindow().getDecorView().getRootWindowInsets()` system-bar insets,
/// maxed per side with `DisplayCutout` safe insets on API 28+ (guarded by
/// `sdk_version`, read from `ANativeActivity.sdk_version` by the caller).
/// No Java listener class is involved, so `android:hasCode="false"` holds.
/// Returns `None` when the root insets are not available yet (pre-layout)
/// or any required call fails; exceptions are cleared and local refs freed.
///
/// # Safety
/// `env` must be valid for the calling (main) thread and `activity` a live
/// ref to the `NativeActivity` instance usable from it.
#[cfg(target_os = "android")]
pub unsafe fn get_window_insets(
    env: *mut JEnv,
    activity: JObject,
    sdk_version: i32,
) -> Option<WindowInsets> {
    // SAFETY: env/activity validity is the caller's contract.
    unsafe {
        let mut locals: Vec<JObject> = Vec::new();
        let result = (|| -> Option<WindowInsets> {
            let activity_class = get_object_class(env, activity);
            if activity_class.is_null() {
                return None;
            }
            locals.push(activity_class);
            let window = call_object_method_a(
                env,
                activity,
                get_method_id(env, activity_class, "getWindow", "()Landroid/view/Window;"),
                &[],
            );
            if window.is_null() {
                return None;
            }
            locals.push(window);
            let window_class = get_object_class(env, window);
            if window_class.is_null() {
                return None;
            }
            locals.push(window_class);
            let decor_view = call_object_method_a(
                env,
                window,
                get_method_id(env, window_class, "getDecorView", "()Landroid/view/View;"),
                &[],
            );
            if decor_view.is_null() {
                return None;
            }
            locals.push(decor_view);
            let decor_class = get_object_class(env, decor_view);
            if decor_class.is_null() {
                return None;
            }
            locals.push(decor_class);
            let root_insets = call_object_method_a(
                env,
                decor_view,
                get_method_id(
                    env,
                    decor_class,
                    "getRootWindowInsets",
                    "()Landroid/view/WindowInsets;",
                ),
                &[],
            );
            if root_insets.is_null() {
                return None;
            }
            locals.push(root_insets);
            let insets_class = get_object_class(env, root_insets);
            if insets_class.is_null() {
                return None;
            }
            locals.push(insets_class);
            let read_system = |name: &str| {
                call_int_method_a(
                    env,
                    root_insets,
                    get_method_id(env, insets_class, name, "()I"),
                    &[],
                )
            };
            let mut insets = WindowInsets {
                left: read_system("getSystemWindowInsetLeft")?.max(0),
                top: read_system("getSystemWindowInsetTop")?.max(0),
                right: read_system("getSystemWindowInsetRight")?.max(0),
                bottom: read_system("getSystemWindowInsetBottom")?.max(0),
            };
            // On API 30+ (targetSdk 35 edge-to-edge), poll systemBars() |
            // displayCutout() | ime() so the soft keyboard height is included
            // in the bottom inset (zero Java, no WindowInsetsListener).
            if sdk_version >= 30 {
                let type_class = find_class(env, "android/view/WindowInsets$Type");
                if !type_class.is_null() {
                    locals.push(type_class);
                    let static_int = |name: &str| -> i32 {
                        let method = get_static_method_id(env, type_class, name, "()I");
                        if method.is_null() {
                            return 0;
                        }
                        let val = table(env)
                            .and_then(|t| t.call_static_int_method_a)
                            .map(|f| f(env, type_class, method, std::ptr::null()))
                            .unwrap_or(0);
                        if exception_pending(env) {
                            clear_pending_exception(env);
                            0
                        } else {
                            val
                        }
                    };
                    let mask =
                        static_int("systemBars") | static_int("displayCutout") | static_int("ime");
                    let get_insets =
                        get_method_id(env, insets_class, "getInsets", WINDOW_INSETS_GET_INSETS_SIG);
                    if mask != 0 && !get_insets.is_null() {
                        let rect = call_object_method_a(
                            env,
                            root_insets,
                            get_insets,
                            &[JValue { i: mask }],
                        );
                        if !rect.is_null() {
                            locals.push(rect);
                            let rect_class = get_object_class(env, rect);
                            if !rect_class.is_null() {
                                locals.push(rect_class);
                                let read_field = |name: &str| -> Option<i32> {
                                    let t = table(env)?;
                                    let fid = (t.get_field_id?)(
                                        env,
                                        rect_class,
                                        to_cstring(name).ok()?.as_ptr(),
                                        to_cstring("I").ok()?.as_ptr(),
                                    );
                                    if fid.is_null() || exception_pending(env) {
                                        clear_pending_exception(env);
                                        return None;
                                    }
                                    let val = (t.get_int_field?)(env, rect, fid);
                                    if exception_pending(env) {
                                        clear_pending_exception(env);
                                        return None;
                                    }
                                    Some(val.max(0))
                                };
                                if let Some(v) = read_field("left") {
                                    insets.left = insets.left.max(v);
                                }
                                if let Some(v) = read_field("top") {
                                    insets.top = insets.top.max(v);
                                }
                                if let Some(v) = read_field("right") {
                                    insets.right = insets.right.max(v);
                                }
                                if let Some(v) = read_field("bottom") {
                                    insets.bottom = insets.bottom.max(v);
                                }
                            }
                        }
                    }
                }
            }
            if sdk_version >= 28 {
                let cutout = call_object_method_a(
                    env,
                    root_insets,
                    get_method_id(
                        env,
                        insets_class,
                        "getDisplayCutout",
                        "()Landroid/view/DisplayCutout;",
                    ),
                    &[],
                );
                if !cutout.is_null() {
                    locals.push(cutout);
                    let cutout_class = get_object_class(env, cutout);
                    if !cutout_class.is_null() {
                        locals.push(cutout_class);
                        // Each side falls back to 0 on its own: one missing
                        // getter must not discard the other three cutout sides.
                        let safe = |name: &str| {
                            call_int_method_a(
                                env,
                                cutout,
                                get_method_id(env, cutout_class, name, "()I"),
                                &[],
                            )
                            .map(|value| value.max(0))
                            .unwrap_or(0)
                        };
                        insets.left = insets.left.max(safe("getSafeInsetLeft"));
                        insets.top = insets.top.max(safe("getSafeInsetTop"));
                        insets.right = insets.right.max(safe("getSafeInsetRight"));
                        insets.bottom = insets.bottom.max(safe("getSafeInsetBottom"));
                    }
                }
            }
            Some(insets)
        })();
        for local in locals {
            delete_local_ref(env, local);
        }
        let _ = clear_pending_exception(env);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_constants_are_well_formed() {
        assert_eq!(INTENT_ACTION_VIEW, "android.content.Intent.ACTION_VIEW");
        assert_eq!(INTENT_CLASS, "android/content/Intent");
        assert_eq!(URI_CLASS, "android/net/Uri");
        assert!(INTENT_INIT_SIG.contains("Landroid/net/Uri;"));
    }

    #[test]
    fn ime_and_insets_jni_signatures_match_android_sdk() {
        // Guards against the previous broken IBinder/hideSoftInput signatures.
        assert_eq!(SHOW_SOFT_INPUT_VIEW_SIG, "(Landroid/view/View;I)Z");
        assert_eq!(HIDE_SOFT_INPUT_FROM_WINDOW_SIG, "(Landroid/os/IBinder;I)Z");
        assert_eq!(WINDOW_INSETS_CONTROLLER_SIG, "(I)V");
        assert_eq!(WINDOW_INSETS_GET_INSETS_SIG, "(I)Landroid/graphics/Insets;");
    }

    #[test]
    fn cstring_conversion_rejects_embedded_nul() {
        assert!(to_cstring("android/content/Intent").is_ok());
        assert!(to_cstring("bad\0name").is_err());
    }

    #[test]
    fn soft_keyboard_on_null_activity_is_false() {
        // SAFETY: null activity pointers are explicitly handled.
        unsafe {
            assert!(!show_soft_keyboard(std::ptr::null_mut()));
            assert!(!hide_soft_keyboard(std::ptr::null_mut()));
        }
    }
}
