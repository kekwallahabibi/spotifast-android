package com.spotifast.android;

import android.app.Activity;
import android.content.Context;
import android.graphics.Insets;
import android.os.Build;
import android.text.Editable;
import android.text.TextWatcher;
import android.util.TypedValue;
import android.view.Gravity;
import android.view.KeyEvent;
import android.view.View;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowInsetsAnimation;
import android.view.WindowInsetsController;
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

    private final Activity activity;
    private final Map<Integer, FieldView> fields = new HashMap<Integer, FieldView>();
    private ViewGroup decorView;
    private int activeFieldId = NO_FIELD;

    private static final class FieldView {
        final EditText editText;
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
        if (decorView == null) {
            return;
        }
        FieldView field = fields.get(fieldId);
        if (field == null) {
            EditText editText = new EditText(activity);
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

        FrameLayout.LayoutParams params =
                new FrameLayout.LayoutParams(wPx, hPx);
        params.gravity = Gravity.TOP | Gravity.LEFT;
        params.setMargins(xPx, yPx, 0, 0);
        if (editText.getParent() == decorView) {
            editText.setLayoutParams(params);
        } else {
            decorView.addView(editText, params);
        }
        editText.bringToFront();

        // Mark active before requesting focus: if focus moves from another
        // bridge field, its listener sees a stale field id and stays quiet.
        activeFieldId = fieldId;
        editText.requestFocus();
        showIme(editText);
        // requestFocus can fail before first layout/attach; retry once on
        // the next UI pass, only while this exact field is still active.
        final FieldView shown = field;
        decorView.post(new Runnable() {
            @Override
            public void run() {
                if (fields.get(fieldId) == shown && activeFieldId == fieldId
                        && shown.editText.getParent() == decorView) {
                    shown.editText.requestFocus();
                    showIme(shown.editText);
                }
            }
        });
    }

    private void doUpdateFieldRect(int fieldId, int xPx, int yPx, int wPx, int hPx) {
        FieldView field = fields.get(fieldId);
        if (field == null) {
            return;
        }
        EditText editText = field.editText;
        ViewGroup.LayoutParams current = editText.getLayoutParams();
        FrameLayout.LayoutParams params;
        if (current instanceof FrameLayout.LayoutParams) {
            params = (FrameLayout.LayoutParams) current;
        } else {
            params = new FrameLayout.LayoutParams(wPx, hPx);
        }
        params.width = wPx;
        params.height = hPx;
        params.gravity = Gravity.TOP | Gravity.LEFT;
        params.setMargins(xPx, yPx, 0, 0);
        editText.setLayoutParams(params);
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
        if (!(decor instanceof ViewGroup)) {
            return;
        }
        decorView = (ViewGroup) decor;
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
