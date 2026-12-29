package com.spotifast.android;

import android.app.Activity;
import android.app.Dialog;
import android.content.Context;
import android.content.DialogInterface;
import android.graphics.Color;
import android.graphics.Insets;
import android.graphics.drawable.ColorDrawable;
import android.os.Build;
import android.text.Editable;
import android.text.InputFilter;
import android.text.Spanned;
import android.text.TextWatcher;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.Window;
import android.view.WindowInsets;
import android.view.WindowInsetsAnimation;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.InputMethodManager;
import android.widget.EditText;
import android.widget.FrameLayout;
import android.widget.TextView;

import java.util.HashMap;
import java.util.List;
import java.util.Map;

// Thin, stateless bridge (AGENTS.md Rule 7): standard Android text editing
// and frame-synced inset animations only. No business logic, networking,
// storage, tokens, or logging of field text; text lives only in the EditText
// views owned below. The four native callbacks are bound by Rust via
// RegisterNatives; this class never loads a native library.
//
// Constant values verified against android-35 android.jar with javap:
//   InputType.TYPE_CLASS_TEXT = 1
//   InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS = 524288
//   EditorInfo.IME_ACTION_SEARCH = 3, IME_ACTION_DONE = 6
//   KeyEvent.KEYCODE_ENTER = 66, KEYCODE_NUMPAD_ENTER = 160, ACTION_DOWN = 0
//   WindowInsetsAnimation.Callback.DISPATCH_MODE_CONTINUE_ON_SUBTREE = 1
//   Build.VERSION_CODES.R = 30
//   Gravity.TOP = 48, Gravity.LEFT = 3
//   InputMethodManager.SHOW_IMPLICIT = 1 (showSoftInput below passes 0)
public final class NativeBridge {
    private static final int NO_FIELD = 0;
    private static final int MAX_TEXT_BYTES = 4096;

    private final Activity activity;
    private final Map<Integer, FieldView> fields = new HashMap<Integer, FieldView>();
    private int activeFieldId = NO_FIELD;

    private static final class FieldView {
        final EditText editText;
        Dialog dialog;
        boolean suppressEcho;
        boolean suppressFocusLost;
        int revision;

        FieldView(EditText editText) {
            this.editText = editText;
        }

        int nextRevision() {
            revision = revision == Integer.MAX_VALUE ? 1 : revision + 1;
            return revision;
        }
    }

    // Matches Rust's MAX_NATIVE_TEXT_BYTES UTF-8 cap so EditText never displays
    // trailing bytes that the native decoder would silently truncate.
    private static final class Utf8ByteLengthFilter implements InputFilter {
        private final int maxBytes;

        Utf8ByteLengthFilter(int maxBytes) {
            this.maxBytes = maxBytes;
        }

        private static int utf8Bytes(CharSequence seq, int start, int end) {
            int bytes = 0;
            for (int i = start; i < end; i++) {
                char c = seq.charAt(i);
                if (c < 0x80) {
                    bytes += 1;
                } else if (c < 0x800) {
                    bytes += 2;
                } else if (Character.isHighSurrogate(c) && i + 1 < end
                        && Character.isLowSurrogate(seq.charAt(i + 1))) {
                    bytes += 4;
                    i++;
                } else {
                    bytes += 3;
                }
            }
            return bytes;
        }

        @Override
        public CharSequence filter(CharSequence source, int start, int end,
                Spanned dest, int dstart, int dend) {
            int existing = utf8Bytes(dest, 0, dstart) + utf8Bytes(dest, dend, dest.length());
            int keepBytes = maxBytes - existing;
            if (keepBytes <= 0) {
                return "";
            }
            int incoming = utf8Bytes(source, start, end);
            if (incoming <= keepBytes) {
                return null;
            }
            int used = 0;
            int i = start;
            while (i < end) {
                char c = source.charAt(i);
                int step;
                int charBytes;
                if (c < 0x80) {
                    step = 1;
                    charBytes = 1;
                } else if (c < 0x800) {
                    step = 1;
                    charBytes = 2;
                } else if (Character.isHighSurrogate(c) && i + 1 < end
                        && Character.isLowSurrogate(source.charAt(i + 1))) {
                    step = 2;
                    charBytes = 4;
                } else {
                    step = 1;
                    charBytes = 3;
                }
                if (used + charBytes > keepBytes) {
                    break;
                }
                used += charBytes;
                i += step;
            }
            return i == start ? "" : source.subSequence(start, i);
        }
    }

    public NativeBridge(Activity activity) {
        this.activity = activity;
        if (activity != null) {
            // May be constructed off the UI thread by a future caller; the
            // listener registration itself must run on the UI thread.
            activity.runOnUiThread(new Runnable() {
                @Override
                public void run() {
                    registerInsetsListeners();
                }
            });
        }
    }

    public void showField(final int fieldId, final int xPx, final int yPx, final int wPx,
            final int hPx, final String text, final int inputType, final int imeOptions,
            final float textSizePx, final int textColorArgb) {
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                doShowField(fieldId, xPx, yPx, wPx, hPx, text, inputType, imeOptions,
                        textSizePx, textColorArgb);
            }
        });
    }

    public void updateFieldRect(final int fieldId, final int xPx, final int yPx,
            final int wPx, final int hPx) {
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                doUpdateFieldRect(fieldId, xPx, yPx, wPx, hPx);
            }
        });
    }

    public void setFieldText(final int fieldId, final String text, final int expectedRevision) {
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                FieldView field = fields.get(fieldId);
                if (field == null) {
                    return;
                }
                // A non-zero revision marks a filter pushback; drop it if the
                // user already edited the field again before this ran.
                if (expectedRevision != 0 && expectedRevision != field.revision) {
                    return;
                }
                setTextEchoSuppressed(field, text, false, expectedRevision == 0);
                // Explicit resets (ClearSearch) emit one revision-ordered
                // callback so an older in-flight edit cannot leave Rust with
                // stale text after the reset cleared EditText.
                if (expectedRevision == 0) {
                    NativeBridge.this.onTextChanged(
                            fieldId, field.editText.getText().toString(), field.revision);
                }
            }
        });
    }

    public void hideField(final int fieldId) {
        if (activity == null) {
            return;
        }
        activity.runOnUiThread(new Runnable() {
            @Override
            public void run() {
                doHideField(fieldId);
            }
        });
    }

    private void doShowField(int fieldId, int xPx, int yPx, int wPx, int hPx,
            String text, int inputType, int imeOptions, float textSizePx,
            int textColorArgb) {
        if (activity.isFinishing() || activity.isDestroyed()) {
            return;
        }
        FieldView field = fields.get(fieldId);
        if (field == null) {
            EditText editText = new EditText(activity);
            editText.setFilters(new InputFilter[] { new Utf8ByteLengthFilter(MAX_TEXT_BYTES) });
            field = new FieldView(editText);
            attachFieldListeners(fieldId, field);
            fields.put(fieldId, field);
        }
        EditText editText = field.editText;
        // Order matters: setInputType last so the caller's type (no
        // TYPE_TEXT_FLAG_MULTI_LINE) leaves the field single-line; the
        // setSingleLine(true) first is the belt-and-braces half.
        editText.setSingleLine(true);
        editText.setInputType(inputType);
        editText.setImeOptions(imeOptions);
        editText.setTextSize(TypedValue.COMPLEX_UNIT_PX, textSizePx);
        editText.setTextColor(textColorArgb);
        editText.setBackground(null);
        editText.setPadding(0, 0, 0, 0);
        editText.setIncludeFontPadding(false);
        // Text gravity pins glyphs to the rect top: with the em-sized text
        // and no font padding, descenders stay inside the view height.
        editText.setGravity(Gravity.TOP | Gravity.LEFT);
        // A fresh EditText may report selection 0; showing must place the
        // caret at the end of the seeded text, not prepend typing at 0.
        setTextEchoSuppressed(field, text, true, true);

        // NativeActivity calls Window.takeSurface(), so views added directly
        // to DecorView are not drawn. Host the EditText in a transparent,
        // non-touch-modal Dialog window positioned over the field rect;
        // outside touches pass straight through to the GLES activity.
        Dialog dialog = field.dialog;
        if (dialog == null) {
            dialog = new Dialog(activity);
            dialog.requestWindowFeature(Window.FEATURE_NO_TITLE);
            dialog.setCancelable(false);
            dialog.setCanceledOnTouchOutside(false);
            final FieldView dialogField = field;
            dialog.setOnKeyListener(new DialogInterface.OnKeyListener() {
                @Override
                public boolean onKey(DialogInterface d, int keyCode, KeyEvent event) {
                    if (keyCode == KeyEvent.KEYCODE_BACK
                            && event.getAction() == KeyEvent.ACTION_UP
                            && activeFieldId == fieldId) {
                        onTextFocusLost(fieldId, dialogField.editText.getText().toString());
                        return true;
                    }
                    return false;
                }
            });
            ViewGroup parent = editText.getParent() instanceof ViewGroup
                    ? (ViewGroup) editText.getParent() : null;
            if (parent != null) {
                parent.removeView(editText);
            }
            FrameLayout container = new FrameLayout(activity);
            container.addView(editText, new FrameLayout.LayoutParams(
                    ViewGroup.LayoutParams.MATCH_PARENT,
                    ViewGroup.LayoutParams.MATCH_PARENT));
            dialog.setContentView(container);
            field.dialog = dialog;
        }
        applyDialogWindowRect(dialog.getWindow(), xPx, yPx, wPx, hPx);

        // Mark active before requesting focus: if focus moves from another
        // bridge field, its listener sees a stale field id and stays quiet.
        activeFieldId = fieldId;
        if (!dialog.isShowing()) {
            dialog.show();
        }
        editText.requestFocus();
        showIme(editText);
        // requestFocus can fail before first layout/attach; retry once on
        // the next UI pass, only while this exact field is still active.
        final FieldView shown = field;
        editText.post(new Runnable() {
            @Override
            public void run() {
                if (fields.get(fieldId) == shown && activeFieldId == fieldId
                        && shown.dialog != null && shown.dialog.isShowing()) {
                    shown.editText.requestFocus();
                    showIme(shown.editText);
                }
            }
        });
    }

    private static void applyDialogWindowRect(Window window, int xPx, int yPx,
            int wPx, int hPx) {
        if (window == null) {
            return;
        }
        window.setBackgroundDrawable(new ColorDrawable(Color.TRANSPARENT));
        window.clearFlags(WindowManager.LayoutParams.FLAG_DIM_BEHIND);
        window.addFlags(WindowManager.LayoutParams.FLAG_NOT_TOUCH_MODAL
                | WindowManager.LayoutParams.FLAG_LAYOUT_IN_SCREEN
                | WindowManager.LayoutParams.FLAG_LAYOUT_NO_LIMITS);
        window.setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_STATE_ALWAYS_VISIBLE
                | WindowManager.LayoutParams.SOFT_INPUT_ADJUST_NOTHING);
        window.setGravity(Gravity.TOP | Gravity.LEFT);
        WindowManager.LayoutParams lp = window.getAttributes();
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            InsetsCompat30.clearFitInsets(lp);
        }
        lp.x = xPx;
        lp.y = yPx;
        lp.width = Math.max(wPx, 1);
        lp.height = Math.max(hPx, 1);
        window.setAttributes(lp);
    }

    private void doUpdateFieldRect(int fieldId, int xPx, int yPx, int wPx, int hPx) {
        FieldView field = fields.get(fieldId);
        if (field == null || field.dialog == null) {
            return;
        }
        applyDialogWindowRect(field.dialog.getWindow(), xPx, yPx, wPx, hPx);
    }

    private void doHideField(int fieldId) {
        FieldView field = fields.get(fieldId);
        if (field == null) {
            return;
        }
        boolean wasActive = fieldId == activeFieldId;
        // Programmatic hide is the Rust side stating the UI already blurred
        // or submitted; suppress the focus-loss echo (mirrors the
        // echo-suppressed setFieldText) so it cannot clear a newer field.
        field.suppressFocusLost = true;
        if (wasActive) {
            hideIme(field.editText);
        }
        if (field.editText.hasFocus()) {
            field.editText.clearFocus();
        }
        if (field.dialog != null) {
            if (field.dialog.isShowing() && !activity.isFinishing() && !activity.isDestroyed()) {
                field.dialog.dismiss();
            }
            field.dialog = null;
        }
        ViewGroup parent = field.editText.getParent() instanceof ViewGroup
                ? (ViewGroup) field.editText.getParent() : null;
        if (parent != null) {
            parent.removeView(field.editText);
        }
        fields.remove(fieldId);
        if (wasActive) {
            activeFieldId = NO_FIELD;
        }
    }

    private void attachFieldListeners(final int fieldId, final FieldView field) {
        EditText editText = field.editText;
        editText.addTextChangedListener(new TextWatcher() {
            @Override
            public void beforeTextChanged(CharSequence s, int start, int count, int after) {
            }

            @Override
            public void onTextChanged(CharSequence s, int start, int before, int count) {
            }

            @Override
            public void afterTextChanged(Editable s) {
                if (!field.suppressEcho) {
                    NativeBridge.this.onTextChanged(fieldId, s.toString(), field.nextRevision());
                }
            }
        });
        editText.setOnEditorActionListener(new TextView.OnEditorActionListener() {
            @Override
            public boolean onEditorAction(TextView view, int actionId, KeyEvent event) {
                if (actionId == EditorInfo.IME_ACTION_SEARCH
                        || actionId == EditorInfo.IME_ACTION_DONE) {
                    onTextSubmit(fieldId);
                    return true;
                }
                if (event != null && event.getAction() == KeyEvent.ACTION_DOWN
                        && (event.getKeyCode() == KeyEvent.KEYCODE_ENTER
                                || event.getKeyCode() == KeyEvent.KEYCODE_NUMPAD_ENTER)) {
                    onTextSubmit(fieldId);
                    return true;
                }
                return false;
            }
        });
        editText.setOnFocusChangeListener(new View.OnFocusChangeListener() {
            @Override
            public void onFocusChange(View view, boolean hasFocus) {
                if (hasFocus) {
                    return;
                }
                if (field.suppressFocusLost) {
                    field.suppressFocusLost = false;
                    return;
                }
                // Only the active field reports loss, and never when focus
                // moved straight to the other bridge field.
                if (fieldId != activeFieldId || anotherFieldHasFocus(fieldId)) {
                    return;
                }
                onTextFocusLost(fieldId, field.editText.getText().toString());
            }
        });
    }

    private boolean anotherFieldHasFocus(int fieldId) {
        for (Map.Entry<Integer, FieldView> entry : fields.entrySet()) {
            if (entry.getKey().intValue() != fieldId && entry.getValue().editText.hasFocus()) {
                return true;
            }
        }
        return false;
    }

    private void setTextEchoSuppressed(FieldView field, String text, boolean caretToEnd,
            boolean bumpRevision) {
        String value = text == null ? "" : text;
        int selection = field.editText.getSelectionEnd();
        int prevLen = field.editText.getText().length();
        field.suppressEcho = true;
        try {
            if (bumpRevision) {
                field.nextRevision();
            }
            field.editText.setText(value);
            // Showing a field or replacing text while the caret sits at the
            // end places the caret at the new end; otherwise clamp in place.
            int clamped = caretToEnd || selection < 0 || selection >= prevLen
                    ? value.length()
                    : Math.min(selection, value.length());
            field.editText.setSelection(clamped, clamped);
        } finally {
            field.suppressEcho = false;
        }
    }

    private void showIme(View view) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R
                && InsetsCompat30.showIme(view)) {
            return;
        }
        InputMethodManager manager = inputMethodManager();
        if (manager != null) {
            manager.showSoftInput(view, 0);
        }
    }

    private void hideIme(View view) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R
                && InsetsCompat30.hideIme(view)) {
            return;
        }
        InputMethodManager manager = inputMethodManager();
        if (manager != null && view.getWindowToken() != null) {
            manager.hideSoftInputFromWindow(view.getWindowToken(), 0);
        }
    }

    private InputMethodManager inputMethodManager() {
        if (activity == null) {
            return null;
        }
        return (InputMethodManager) activity.getSystemService(
                Context.INPUT_METHOD_SERVICE);
    }

    private void registerInsetsListeners() {
        if (activity == null || activity.getWindow() == null) {
            return;
        }
        View decor = activity.getWindow().getDecorView();
        if (decor == null) {
            return;
        }
        decor.setOnApplyWindowInsetsListener(new View.OnApplyWindowInsetsListener() {
            @Override
            public WindowInsets onApplyWindowInsets(View view, WindowInsets insets) {
                forwardInsets(insets);
                return insets;
            }
        });
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            InsetsCompat30.registerAnimationCallback(this, decor);
        }
        decor.requestApplyInsets();
    }

    private void forwardInsets(WindowInsets insets) {
        if (insets == null) {
            return;
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            InsetsCompat30.forward(this, insets);
        } else {
            // API 26-29: no Type.ime(); use stable insets so transient IME
            // height never leaks into stable.bottom (adjustResize handles IME).
            onInsets(insets.getStableInsetLeft(),
                    insets.getStableInsetTop(),
                    insets.getStableInsetRight(),
                    insets.getStableInsetBottom(),
                    0, false, density());
        }
    }

    private float density() {
        return activity.getResources().getDisplayMetrics().density;
    }

    // API 30+ only, isolated so API 26-29 never resolves these references.
    private static final class InsetsCompat30 {
        static void forward(NativeBridge bridge, WindowInsets insets) {
            Insets safe = insets.getInsets(WindowInsets.Type.systemBars()
                    | WindowInsets.Type.displayCutout());
            int imeMask = WindowInsets.Type.ime();
            boolean imeVisible = insets.isVisible(imeMask);
            int imeBottom = imeVisible ? insets.getInsets(imeMask).bottom : 0;
            bridge.onInsets(safe == null ? 0 : safe.left, safe == null ? 0 : safe.top,
                    safe == null ? 0 : safe.right, safe == null ? 0 : safe.bottom,
                    imeBottom, imeVisible, bridge.density());
        }

        static boolean showIme(View view) {
            WindowInsetsController controller = view.getWindowInsetsController();
            if (controller == null) {
                return false;
            }
            controller.show(WindowInsets.Type.ime());
            return true;
        }

        static boolean hideIme(View view) {
            WindowInsetsController controller = view.getWindowInsetsController();
            if (controller == null) {
                return false;
            }
            controller.hide(WindowInsets.Type.ime());
            return true;
        }
        static void clearFitInsets(WindowManager.LayoutParams lp) {
            // Surface coordinates already include the UI's safe insets, so
            // disable default Dialog navigation-bar/system-bar fitting.
            lp.setFitInsetsTypes(0);
            lp.setFitInsetsSides(0);
        }

        static void registerAnimationCallback(final NativeBridge bridge, View decor) {
            decor.setWindowInsetsAnimationCallback(new WindowInsetsAnimation.Callback(
                    WindowInsetsAnimation.Callback.DISPATCH_MODE_CONTINUE_ON_SUBTREE) {
                @Override
                public WindowInsets onProgress(WindowInsets insets,
                        List<WindowInsetsAnimation> animations) {
                    // Forward every animation frame so the Rust layout follows the
                    // IME/system-bar animation instead of jumping at its end.
                    bridge.forwardInsets(insets);
                    return insets;
                }
            });
        }
    }

    private native void onTextChanged(int fieldId, String text, int revision);

    private native void onTextSubmit(int fieldId);

    private native void onTextFocusLost(int fieldId, String text);

    private native void onInsets(int left, int top, int right, int bottom,
            int imeBottom, boolean imeVisible, float density);
}
