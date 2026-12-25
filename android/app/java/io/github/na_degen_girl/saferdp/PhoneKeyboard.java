package io.github.na_degen_girl.saferdp;

import android.content.Context;
import android.text.InputType;
import android.view.KeyEvent;
import android.view.View;
import android.view.inputmethod.BaseInputConnection;
import android.view.inputmethod.EditorInfo;
import android.view.inputmethod.ExtractedText;
import android.view.inputmethod.ExtractedTextRequest;
import android.view.inputmethod.InputConnection;
import android.view.inputmethod.InputMethodManager;
import android.view.inputmethod.SurroundingText;
import android.view.inputmethod.TextAttribute;
import android.view.inputmethod.TextSnapshot;

/**
 * The editor the phone's own keyboard app types into, when the user picks it instead of the
 * app's PC keyboard. It is no text field: committed text goes to the host as it is (Hangul
 * composed by the keyboard app included), text still being composed is only shown on the phone,
 * and deleting or moving the cursor goes as keys.
 *
 * It keeps a short copy of what was typed since the host's caret last moved some other way, so
 * that the keyboard app, which reads the text around the cursor to compose and delete, finds what
 * it typed. The keyboard app is asked not to learn from it (incognito) and to offer no
 * suggestions; whether it does as asked is up to the app.
 */
final class PhoneKeyboard extends View {
    interface Sink {
        /** Committed text, for the host to type. */
        void text(String s);

        /** What was just typed, before it counts as text: true if it went as a key instead, for a shortcut. */
        boolean shortcut(String s);

        /** A key (evdev code) pressed and let go. */
        void key(int evdev);

        /** The text being composed ("" for none), for the phone to show. */
        void composing(String s);

        /** A key event from a hardware keyboard, before the keyboard app gets it: true if taken. */
        boolean hardwareKey(KeyEvent e);
    }

    private static final int BACKSPACE = 14, DELETE = 111, LEFT = 105, RIGHT = 106;
    /** Bounds the copy, and the keys one request of the keyboard app can send. */
    private static final int MAX_COPY = 1000, MAX_KEYS = 100;

    private final Sink sink;
    /** What was typed, with the cursor at `cursor` and the composing text at [composeStart, composeEnd). */
    private final StringBuilder copy = new StringBuilder();
    private int cursor;
    private int composeStart = -1, composeEnd = -1;

    PhoneKeyboard(Context c, Sink sink) {
        super(c);
        this.sink = sink;
        setFocusable(true);
        setFocusableInTouchMode(true);
        setDefaultFocusHighlightEnabled(false);
    }

    @Override
    public boolean onCheckIsTextEditor() {
        return true;
    }

    @Override
    public InputConnection onCreateInputConnection(EditorInfo out) {
        out.inputType = InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS | InputType.TYPE_TEXT_FLAG_MULTI_LINE;
        out.imeOptions = EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING | EditorInfo.IME_FLAG_NO_EXTRACT_UI | EditorInfo.IME_FLAG_NO_FULLSCREEN
                | EditorInfo.IME_FLAG_NO_ENTER_ACTION | EditorInfo.IME_ACTION_NONE;
        out.initialSelStart = cursor;
        out.initialSelEnd = cursor;
        out.setInitialSurroundingText(copy);
        return new Connection();
    }

    @Override
    public boolean dispatchKeyEventPreIme(KeyEvent e) {
        // A hardware keyboard stays a PC keyboard: its keys go to the host by position, not
        // through the keyboard app. Keys the keyboard app sends come later, not by here.
        if ((e.getFlags() & KeyEvent.FLAG_SOFT_KEYBOARD) == 0 && sink.hardwareKey(e)) return true;
        return super.dispatchKeyEventPreIme(e);
    }

    void show() {
        requestFocus();
        InputMethodManager imm = getContext().getSystemService(InputMethodManager.class);
        // Once this view has focus in the window: right after requestFocus it may not yet.
        post(() -> imm.showSoftInput(this, 0));
    }

    void hide() {
        getContext().getSystemService(InputMethodManager.class).hideSoftInputFromWindow(getWindowToken(), 0);
    }

    /**
     * The host's caret moved some other way (a tap, a key from elsewhere): what is being
     * composed is committed where it was, and the copy starts over.
     */
    void caretMoved() {
        finishComposing();
        if (copy.length() == 0) return;
        forget();
        restart();
    }

    /** Tells the keyboard app that nothing it knew of the text is there any more. */
    private void restart() {
        if (hasFocus()) getContext().getSystemService(InputMethodManager.class).restartInput(this);
    }

    private void forget() {
        copy.setLength(0);
        cursor = 0;
        composeStart = composeEnd = -1;
    }

    private boolean composing() {
        return composeStart >= 0;
    }

    private void setComposing(String text) {
        int start = composing() ? composeStart : cursor;
        int end = composing() ? composeEnd : cursor;
        copy.replace(start, end, text);
        if (text.isEmpty()) {
            composeStart = composeEnd = -1;
        } else {
            composeStart = start;
            composeEnd = start + text.length();
        }
        cursor = start + text.length();
        sink.composing(text);
    }

    private void commit(String text) {
        int start = composing() ? composeStart : cursor;
        int end = composing() ? composeEnd : cursor;
        copy.replace(start, end, text);
        composeStart = composeEnd = -1;
        cursor = start + text.length();
        sink.composing("");
        if (!text.isEmpty()) sink.text(text);
        // Text before the cursor beyond what the keyboard app may still look at goes.
        if (copy.length() > MAX_COPY) {
            int drop = Math.min(cursor, copy.length() - MAX_COPY / 2);
            copy.delete(0, drop);
            cursor -= drop;
        }
    }

    private void finishComposing() {
        if (composing()) commit(copy.substring(composeStart, composeEnd));
    }

    private void keys(int evdev, int times) {
        for (int i = 0; i < Math.min(times, MAX_KEYS); i++) sink.key(evdev);
    }

    private final class Connection extends BaseInputConnection {
        Connection() {
            super(PhoneKeyboard.this, false);
        }

        @Override
        public boolean commitText(CharSequence text, int newCursorPosition) {
            if (!shortcut(text.toString())) commit(text.toString());
            return true;
        }

        @Override
        public boolean setComposingText(CharSequence text, int newCursorPosition) {
            if (!shortcut(text.toString())) setComposing(text.toString());
            return true;
        }

        /** The letter of a shortcut is no text: the keyboard app is to forget it. */
        private boolean shortcut(String text) {
            if (!sink.shortcut(text)) return false;
            forget();
            restart();
            return true;
        }

        @Override
        public boolean finishComposingText() {
            finishComposing();
            return true;
        }

        /** Text already on the host cannot be composed again. */
        @Override
        public boolean setComposingRegion(int start, int end) {
            return false;
        }

        @Override
        public boolean deleteSurroundingText(int before, int after) {
            finishComposing();
            int b = Math.max(0, before), a = Math.max(0, after);
            // As many as asked for: the host may have more text than the copy.
            keys(BACKSPACE, b);
            keys(DELETE, a);
            int from = Math.max(0, cursor - b), to = Math.min(copy.length(), cursor + a);
            copy.delete(from, to);
            cursor = from;
            return true;
        }

        @Override
        public boolean deleteSurroundingTextInCodePoints(int before, int after) {
            finishComposing();
            int from = cursor, to = cursor;
            int b = 0, a = 0;
            while (b < before && from > 0) {
                from = copy.offsetByCodePoints(from, -1);
                b++;
            }
            while (a < after && to < copy.length()) {
                to = copy.offsetByCodePoints(to, 1);
                a++;
            }
            keys(BACKSPACE, Math.max(0, before));
            keys(DELETE, Math.max(0, after));
            copy.delete(from, to);
            cursor = from;
            return true;
        }

        @Override
        public boolean setSelection(int start, int end) {
            finishComposing();
            // A selection is not made on the host: the cursor goes to its end.
            int to = Math.max(0, Math.min(copy.length(), end));
            if (to > cursor) keys(RIGHT, copy.codePointCount(cursor, to));
            else if (to < cursor) keys(LEFT, copy.codePointCount(to, cursor));
            cursor = to;
            return true;
        }

        @Override
        public boolean sendKeyEvent(KeyEvent e) {
            finishComposing();
            if (e.getAction() == KeyEvent.ACTION_DOWN) {
                switch (e.getKeyCode()) {
                    case KeyEvent.KEYCODE_DEL:
                        if (cursor > 0) {
                            int from = copy.offsetByCodePoints(cursor, -1);
                            copy.delete(from, cursor);
                            cursor = from;
                        }
                        break;
                    case KeyEvent.KEYCODE_FORWARD_DEL:
                        if (cursor < copy.length()) copy.delete(cursor, copy.offsetByCodePoints(cursor, 1));
                        break;
                    case KeyEvent.KEYCODE_DPAD_LEFT:
                        if (cursor > 0) cursor = copy.offsetByCodePoints(cursor, -1);
                        break;
                    case KeyEvent.KEYCODE_DPAD_RIGHT:
                        if (cursor < copy.length()) cursor = copy.offsetByCodePoints(cursor, 1);
                        break;
                    default:
                        // Enter, Tab, up and down and the rest take the caret where the copy cannot follow.
                        forget();
                }
            }
            // To the window, where the screen sends it to the host by key code.
            return super.sendKeyEvent(e);
        }

        @Override
        public boolean performEditorAction(int action) {
            finishComposing();
            forget();
            sink.key(28);
            return true;
        }

        @Override
        public CharSequence getTextBeforeCursor(int n, int flags) {
            return copy.substring(Math.max(0, cursor - Math.max(0, n)), cursor);
        }

        @Override
        public CharSequence getTextAfterCursor(int n, int flags) {
            return copy.substring(cursor, Math.min(copy.length(), cursor + Math.max(0, n)));
        }

        @Override
        public CharSequence getSelectedText(int flags) {
            return null;
        }

        @Override
        public SurroundingText getSurroundingText(int before, int after, int flags) {
            int from = Math.max(0, cursor - Math.max(0, before)), to = Math.min(copy.length(), cursor + Math.max(0, after));
            return new SurroundingText(copy.substring(from, to), cursor - from, cursor - from, from);
        }

        @Override
        public int getCursorCapsMode(int reqModes) {
            return 0;
        }

        @Override
        public ExtractedText getExtractedText(ExtractedTextRequest request, int flags) {
            return null;
        }

        /** Text already on the host is not replaced in place. */
        @Override
        public boolean replaceText(int start, int end, CharSequence text, int newCursorPosition, TextAttribute attribute) {
            return false;
        }

        @Override
        public TextSnapshot takeSnapshot() {
            return null;
        }

        @Override
        public boolean requestCursorUpdates(int cursorUpdateMode) {
            return false;
        }

        @Override
        public void closeConnection() {
            finishComposing();
            super.closeConnection();
        }
    }
}
