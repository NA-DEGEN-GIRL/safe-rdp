package io.github.na_degen_girl.saferdp;

import android.app.Activity;
import android.app.AlertDialog;
import android.content.BroadcastReceiver;
import android.content.ClipData;
import android.content.ClipDescription;
import android.content.ClipboardManager;
import android.content.ContentResolver;
import android.content.ContentValues;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.database.Cursor;
import android.graphics.Color;
import android.hardware.biometrics.BiometricManager;
import android.hardware.biometrics.BiometricPrompt;
import android.net.ConnectivityManager;
import android.net.Network;
import android.net.NetworkCapabilities;
import android.net.NetworkRequest;
import android.net.Uri;
import android.os.Bundle;
import android.os.CancellationSignal;
import android.os.Environment;
import android.os.Handler;
import android.os.Looper;
import android.os.ParcelFileDescriptor;
import android.os.PersistableBundle;
import android.os.PowerManager;
import android.os.SystemClock;
import android.provider.MediaStore;
import android.provider.OpenableColumns;
import android.util.SparseIntArray;
import android.view.Gravity;
import android.view.HapticFeedbackConstants;
import android.view.InputDevice;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.PointerIcon;
import android.view.SurfaceHolder;
import android.view.SurfaceView;
import android.view.View;
import android.view.ViewConfiguration;
import android.view.ViewGroup;
import android.view.WindowInsets;
import android.view.WindowInsetsController;
import android.view.WindowManager;
import android.widget.Button;
import android.widget.FrameLayout;
import android.widget.ImageButton;
import android.widget.LinearLayout;
import android.widget.PopupMenu;
import android.widget.TextView;
import android.window.OnBackInvokedDispatcher;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.util.ArrayList;
import java.util.List;
import java.util.Objects;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Semaphore;
import java.util.function.Consumer;

/**
 * A session: the remote screen full screen, a bar of controls behind the button at the top, the
 * PC keyboard at the bottom. While the app is out of sight the session is paused (the host stops
 * sending frames), and it is locked after {@link #GRACE_MS} or at once when the screen turns off:
 * the connection is closed and nothing kept of the remote screen, until the user is back.
 * {@link SessionService} runs meanwhile, or Android would freeze the app and close the connection.
 */
public final class SessionActivity extends Activity implements SurfaceHolder.Callback {
    /** How long a session stays connected once the app is left. */
    private static final long GRACE_MS = 30_000;
    /** ...and while the user picks files to send, which may take some browsing (the session
     *  service may run about 3 minutes at a time). */
    private static final long PICK_GRACE_MS = 120_000;
    private static final int PICK_FILES = 1;

    // session.rs states and Event kinds.
    private static final int CONNECTING = 0, CONNECTED = 1, RECONNECTING = 2, ENDED = 3, LOCKED = 4;
    private static final int EV_STATUS = 1, EV_HELLO = 2, EV_CURSOR = 3, EV_CLIPBOARD = 4, EV_NOTICE = 5, EV_STATE = 6, EV_STATS = 7, EV_HAPTIC = 8,
            EV_TRANSFER = 9, EV_FILE_DONE = 10, EV_QUIET = 11, EV_BLOCKED = 12;
    private static final int FILE_SENT = 0, FILE_RECEIVED = 1, FILE_TOO_LATE = 2;
    /** What is said in place of a reason or notice, by its number (session.rs `known`); %1$s: the host, %2$s: its address. */
    private static final int[] KNOWN = {
        0, R.string.taken_over, R.string.closed_again, R.string.no_copied_files, R.string.already_sending, R.string.monitor_gone,
        R.string.other_monitor, R.string.no_answer, R.string.not_sharing, R.string.not_found, R.string.wrong_key, R.string.other_version,
        R.string.not_safe_rdp, R.string.turned_away, R.string.no_screen, R.string.connection_lost,
    };
    // proto.rs host flags.
    private static final int F_CLIPBOARD = 1, F_VIEW_ONLY = 2, F_SAS = 4, F_AUDIO = 8, F_FILES = 16, F_PRIVACY = 32, F_TEXT = 256;

    private Host host;
    /** Read without `lock` only to test for zero; calls with it hold `lock`. */
    private volatile long session;
    /** The dialog showing, dismissed when the screen goes. */
    private AlertDialog dialog;
    /** The system is asking the user to unlock the key. */
    private CancellationSignal authCancel;
    private boolean clipListening;
    /** `onNewIntent` is replacing this screen: what the old session still reports is ignored. */
    private boolean recreating;
    private final Object lock = new Object();
    private final Handler ui = new Handler(Looper.getMainLooper());
    private SurfaceView surface;
    /** What stands between the user and the remote screen, if anything ({@link #showStatus}). */
    private TextView status;
    /** The link and the picture in numbers, at the end of the bar. */
    private TextView stats;
    /** File transfers: what goes on, then how it went. */
    private TextView transfer;
    private String upText, downText, doneText;
    private Batch sent = new Batch(), received = new Batch();
    private Flow bar;
    /** Opens the bar, and beside it brings up the keyboard used last; both are moved as one. */
    private LinearLayout handle;
    private ImageButton keyboardButton;
    private KeyboardView keyboard;
    /** The phone's own keyboard app types into this; what it is composing shows in `composing`. */
    private PhoneKeyboard phoneKeyboard;
    private TextView composing;
    /** The keys the phone's keyboard lacks, above it while it is up. */
    private KeyboardView keyRow;
    /** The phone's keyboard is up, and covers this much of the bottom (nothing if it floats). */
    private boolean imeUp;
    private int imeBottom;
    /** The phone's keyboard is to come up once this window has the focus back (a dialog was in front). */
    private boolean phoneKeyboardWanted;
    /** Told this session already that the host types only Latin letters, digits and symbols. */
    private boolean toldTextUnsupported;
    private boolean trackpad;
    private boolean soundOn;
    private boolean privacyOn;
    private int flags;
    private int monitors;
    private int monitor;
    /** proto.rs QUALITY_* and the scale divisor in effect, as the host last confirmed (-1, 255: not known). */
    private int activeQuality;
    private int activeScale;
    /** CONNECTING, CONNECTED (a picture shows) or RECONNECTING. */
    private int state = CONNECTING;
    /** Seconds the host has not answered. */
    private int quiet;
    /** The host cannot show its screen. */
    private boolean blocked;
    /** No connection, and nothing kept of the remote screen, until the user is back ({@link #unlock}). */
    private boolean locked;
    private boolean ended;
    /** Android made this screen anew for a session the user had left, not at a tap. */
    private boolean returning;
    /** Clipboard text that came from the host, not to be sent back. */
    private String fromHost;
    /** For the screen turning off and a network coming back ({@link #connect}). */
    private boolean listening;
    /** Out of sight: from `onStop` to the next `onStart`. */
    private boolean stopped;
    /** Dialogs are kept out of screenshots, as the screen is. */
    private boolean secure;
    /** Released when the event handed to the UI thread was handled. */
    private final Semaphore handled = new Semaphore(0);
    /** Files: opening the ones picked, moving received ones to Downloads. */
    private final ExecutorService io = Executors.newSingleThreadExecutor();
    /** Where the session receives files, before they go to Downloads. */
    private File incoming;
    /** The system's file picker is open for this screen. */
    private boolean picking;
    /** The system bars' and cutout's share of the bottom edge. */
    private int barsBottom;
    /** Stylus buttons held (MotionEvent button bits, as for a mouse), and the id of the stylus pointer touching (-1: none). */
    private int stylusButtons;
    private int stylusId = -1;
    /** A stylus touched during this touch stream: its fingers (a palm) do nothing until all are lifted. */
    private boolean fingersOff;

    private final Runnable graceOver = this::lockSession;
    /** What time brings to a gesture: a long press, the end of a tap's click, a scroll rolling on. */
    private final Runnable gestureTick = () -> {
        synchronized (lock) {
            if (session != 0) scheduleTick(Native.tick(session, SystemClock.uptimeMillis()));
        }
    };

    private final BroadcastReceiver screenOff = new BroadcastReceiver() {
        @Override
        public void onReceive(Context c, Intent i) {
            // A phone put away must not keep a remote session (or a blanked host screen) open.
            lockSession();
        }
    };

    /** The phone has a network again: a lost or silent connection need not wait any longer. */
    private final ConnectivityManager.NetworkCallback networkBack = new ConnectivityManager.NetworkCallback() {
        @Override
        public void onAvailable(Network n) {
            if (state == RECONNECTING || quiet > 0) retry();
        }
    };

    private final ClipboardManager.OnPrimaryClipChangedListener clipChanged = this::sendClipboard;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        Native.load();
        // The host this screen was last told to show (`onNewIntent`): a process restored from the
        // recent apps gets the intent it was first started with.
        String saved = state == null ? null : state.getString("host");
        returning = state != null && !state.getBoolean("asked");
        host = saved == null ? Host.fromIntent(getIntent()) : Host.fromIntent(new Intent().putExtra("host", saved));
        if (host == null) {
            finish();
            return;
        }
        trackpad = host.trackpad;
        soundOn = host.audio;
        privacyOn = host.privacy;
        activeQuality = host.quality;
        activeScale = host.downscale;
        secure = !Host.allowCapture(this);
        if (secure) getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        getWindow().setHideOverlayWindows(true);
        setRecentsScreenshotEnabled(false);
        getWindow().setDecorFitsSystemWindows(false);

        FrameLayout root = new FrameLayout(this);
        root.setBackgroundColor(Color.BLACK);
        surface = new SurfaceView(this) {
            @Override
            public boolean onTouchEvent(MotionEvent e) {
                return onSurfaceTouch(e);
            }

            @Override
            public boolean onGenericMotionEvent(MotionEvent e) {
                return onSurfaceGeneric(e) || super.onGenericMotionEvent(e);
            }
        };
        surface.setSecure(secure);
        surface.getHolder().addCallback(this);
        surface.setFocusable(true);
        surface.setFocusableInTouchMode(true);
        // Keys from a keyboard leave touch mode, and Android would then tint the focused view.
        surface.setDefaultFocusHighlightEnabled(false);
        root.addView(surface, new FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT));

        status = Ui.text(this, "", 16);
        status.setTextColor(Color.WHITE);
        status.setGravity(Gravity.CENTER);
        status.setBackgroundColor(0xe0202428);
        Ui.pad(status, 16);
        status.setOnClickListener(v -> {
            if (locked) unlock();
            else retry();
        });
        FrameLayout.LayoutParams middle = new FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.CENTER);
        middle.setMargins(Ui.dp(this, 24), 0, Ui.dp(this, 24), 0);
        root.addView(status, middle);

        stats = Ui.text(this, "", 12);
        stats.setTextColor(0xccffffff);
        Ui.pad(stats, 16);

        transfer = Ui.text(this, "", 13);
        transfer.setTextColor(Color.WHITE);
        transfer.setBackgroundColor(0xc0202428);
        Ui.pad(transfer, 8);
        transfer.setVisibility(View.GONE);
        root.addView(transfer, new FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL));

        LinearLayout top = Ui.column(this);
        top.setGravity(Gravity.CENTER_HORIZONTAL);
        bar = new Flow(this);
        bar.setBackgroundColor(0xe0202428);
        bar.setVisibility(View.GONE);
        top.addView(bar, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        handle = Ui.row(this);
        handle.setBackgroundColor(0xc0202428);
        handle.setAlpha(HANDLE_IDLE);
        Button more = Ui.button(this, "⋯", v -> toggleBar());
        more.setContentDescription(getString(R.string.more));
        more.setTextColor(Color.WHITE);
        more.setMinHeight(0);
        more.setMinimumHeight(0);
        more.setPadding(0, 0, 0, 0);
        keyboardButton = new ImageButton(this);
        keyboardButton.setImageResource(R.drawable.keyboard);
        keyboardButton.setContentDescription(getString(R.string.keyboard));
        keyboardButton.setPadding(0, 0, 0, 0);
        keyboardButton.setOnClickListener(v -> toggleLastKeyboard());
        HandleDrag drag = new HandleDrag();
        for (View v : new View[] {more, keyboardButton}) {
            v.setBackgroundColor(Color.TRANSPARENT);
            v.setOnTouchListener(drag);
            handle.addView(v, new LinearLayout.LayoutParams(Ui.dp(this, 60), Ui.dp(this, 32)));
        }
        // Back where it was left, along whatever width the top now has (rotated, unfolded).
        handle.addOnLayoutChangeListener((v, l, t, r, b, ol, ot, or, ob) -> placeHandle(Host.handlePosition(this)));
        top.addView(handle, new LinearLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT));
        root.addView(top, new FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.TOP));

        keyboard = new KeyboardView(this, false, this::key);
        keyRow = new KeyboardView(this, true, (code, down) -> {
            // What is being composed comes before the key, and the caret moves with it.
            if (down) phoneKeyboard.caretMoved();
            key(code, down);
        });
        for (KeyboardView k : new KeyboardView[] {keyboard, keyRow}) {
            k.setVisibility(View.GONE);
            k.addOnLayoutChangeListener((v, l, t, r, b, ol, ot, or, ob) -> updateInset());
            root.addView(k, new FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM));
        }

        phoneKeyboard = new PhoneKeyboard(this, new PhoneKeyboard.Sink() {
            @Override
            public void text(String t) {
                typeText(t);
            }

            @Override
            public boolean shortcut(String t) {
                return typeShortcut(t);
            }

            @Override
            public void key(int evdev) {
                tap(evdev, false);
                keyRow.keyDone();
            }

            @Override
            public void composing(String t) {
                composing.setText(t);
                composing.setVisibility(t.isEmpty() ? View.GONE : View.VISIBLE);
            }

            @Override
            public boolean hardwareKey(KeyEvent e) {
                return forwardKey(e);
            }
        });
        root.addView(phoneKeyboard, new FrameLayout.LayoutParams(1, 1, Gravity.TOP | Gravity.START));
        composing = Ui.text(this, "", 20);
        composing.setTextColor(Color.WHITE);
        composing.setBackgroundColor(0xe0202428);
        Ui.pad(composing, 8);
        composing.setVisibility(View.GONE);
        root.addView(composing, new FrameLayout.LayoutParams(ViewGroup.LayoutParams.WRAP_CONTENT, ViewGroup.LayoutParams.WRAP_CONTENT, Gravity.BOTTOM | Gravity.CENTER_HORIZONTAL));
        // Edge to edge: the controls keep clear of a camera cutout and of the system bars when
        // they are swiped in; the remote screen itself uses the whole display.
        root.setOnApplyWindowInsetsListener((v, insets) -> {
            android.graphics.Insets cut = insets.getInsets(WindowInsets.Type.displayCutout() | WindowInsets.Type.systemBars());
            imeUp = insets.isVisible(WindowInsets.Type.ime());
            imeBottom = imeUp ? insets.getInsets(WindowInsets.Type.ime()).bottom : 0;
            top.setPadding(cut.left, cut.top, cut.right, 0);
            keyboard.setPadding(cut.left, 0, cut.right, cut.bottom);
            // On the phone's keyboard, or at the bottom if that floats.
            keyRow.setPadding(cut.left, 0, cut.right, Math.max(imeBottom, cut.bottom));
            if (!imeUp) keyRow.releaseAll();
            keyRow.setVisibility(imeUp && !viewOnly() ? View.VISIBLE : View.GONE);
            barsBottom = cut.bottom;
            updateInset();
            return insets;
        });
        setContentView(root);
        setVolumeControlStream(android.media.AudioManager.STREAM_MUSIC);
        immersive();

        getOnBackInvokedDispatcher().registerOnBackInvokedCallback(OnBackInvokedDispatcher.PRIORITY_DEFAULT, this::back);
        buildBar();
        showStatus();
        withKey(this::connect, why -> {
            if (why == null) finish();
            else showEnded(why);
        });
    }

    private void immersive() {
        WindowInsetsController c = getWindow().getInsetsController();
        if (c != null) {
            c.hide(WindowInsets.Type.systemBars());
            c.setSystemBarsBehavior(WindowInsetsController.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE);
        }
    }

    /**
     * Goes on with {@code then} once the key can be used: one that needs the user's presence asks
     * for it first (it then stays usable for a while). {@code refused} is told why not (null: the
     * prompt was cancelled).
     */
    private void withKey(Runnable then, Consumer<String> refused) {
        if (authCancel != null || recreating) return;
        boolean needs;
        try {
            needs = KeyVault.needsAuth(host.key);
        } catch (Exception e) {
            end(getString(R.string.key_unusable, Ui.why(e)));
            return;
        }
        if (!needs) {
            then.run();
            return;
        }
        BiometricPrompt p = new BiometricPrompt.Builder(this)
                .setTitle(getString(R.string.auth_title))
                .setSubtitle(host.title())
                .setAllowedAuthenticators(BiometricManager.Authenticators.BIOMETRIC_STRONG | BiometricManager.Authenticators.DEVICE_CREDENTIAL)
                .build();
        authCancel = new CancellationSignal();
        p.authenticate(authCancel, getMainExecutor(), new BiometricPrompt.AuthenticationCallback() {
            @Override
            public void onAuthenticationSucceeded(BiometricPrompt.AuthenticationResult r) {
                authCancel = null;
                then.run();
            }

            @Override
            public void onAuthenticationError(int code, CharSequence msg) {
                authCancel = null;
                if (recreating || isFinishing() || isDestroyed()) return;
                boolean cancelled = code == BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED || code == BiometricPrompt.BIOMETRIC_ERROR_CANCELED;
                refused.accept(cancelled ? null : String.valueOf(msg));
            }
        });
    }

    private void connect() {
        if (recreating || isFinishing() || isDestroyed() || session != 0) return;
        // The screen went off while the unlock was asked for: nobody is looking.
        if (!getSystemService(PowerManager.class).isInteractive()) {
            finish();
            return;
        }
        int options = (host.viewOnly ? Native.OPT_VIEW_ONLY : 0) | (host.clipboard ? Native.OPT_CLIPBOARD : 0)
                | (host.audio ? Native.OPT_AUDIO : 0) | (host.privacy ? Native.OPT_PRIVACY : 0) | (returning ? Native.OPT_RETURNING : 0);
        float density = getResources().getDisplayMetrics().density;
        long s;
        incoming = new File(getNoBackupFilesDir(), "incoming");
        boolean receive = incoming.isDirectory() || incoming.mkdirs();
        // Received files a session ended before moving (the app was killed meanwhile).
        if (receive) io.execute(this::deliverLeftovers);
        try {
            s = Native.open(Ui.utf8(host.address), Ui.utf8(host.key), null, options, host.downscale, host.quality, host.monitor, trackpad, density,
                    receive ? Ui.utf8(incoming.getPath()) : null);
        } catch (IllegalStateException e) {
            showEnded(Ui.why(e));
            return;
        }
        synchronized (lock) {
            session = s;
        }
        if (surface.getHolder().getSurface().isValid()) {
            Native.surface(s, surface.getHolder().getSurface());
            Native.surfaceSize(s, surface.getWidth(), surface.getHeight());
        }
        Thread events = new Thread(() -> {
            while (true) {
                byte[] e;
                try {
                    e = Native.nextEvent(s);
                } catch (IllegalStateException ex) {
                    e = null;
                }
                if (e == null) break;
                final byte[] ev = e;
                ui.post(() -> {
                    try {
                        onEvent(ev);
                    } finally {
                        handled.release();
                    }
                });
                // The next one is taken once this one was handled: what a host floods waits in
                // the session's queue, where only the newest of a kind is kept, not on the looper.
                handled.acquireUninterruptibly();
            }
            // The session is over: nobody passes the handle again once it is cleared.
            synchronized (lock) {
                if (session == s) session = 0;
            }
            Native.free(s);
        }, "session-events");
        events.start();
        registerReceiver(screenOff, new IntentFilter(Intent.ACTION_SCREEN_OFF), Context.RECEIVER_NOT_EXPORTED);
        // Networks as such, not Tailscale's VPN over them, which stays up without one.
        NetworkRequest internet = new NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET).build();
        getSystemService(ConnectivityManager.class).registerNetworkCallback(internet, networkBack, ui);
        listening = true;
        // The app was left while the unlock was asked for: `onStop` found no session to pause.
        if (stopped) away();
    }

    /** Out of sight with a session: it is paused, and locked after the grace. */
    private void away() {
        command(Native.CMD_PAUSE);
        ui.postDelayed(graceOver, picking ? PICK_GRACE_MS : GRACE_MS);
        SessionService.start(this);
    }

    /** Nobody is looking any more: the session is locked. */
    private void lockSession() {
        if (session == 0 || ended || locked) return;
        command(Native.CMD_LOCK);
        onLocked();
    }

    private void onLocked() {
        locked = true;
        ui.removeCallbacks(graceOver);
        SessionService.stop();
        showStatus();
    }

    /** The user is back at a locked session: it goes on, once the key can be used. */
    private void unlock() {
        withKey(() -> {
            // The system's unlock screen may still cover this one: `onStart` comes here again.
            if (stopped) return;
            locked = false;
            retry();
        }, why -> showStatus());
    }

    /** Connects again at once, in place of waiting for the next try or for a silent host. */
    private void retry() {
        if (locked) return;
        if (state == RECONNECTING) state = CONNECTING;
        command(Native.CMD_RETRY);
        showStatus();
    }

    /** Says what keeps the remote screen from the user, if anything, and what a tap does about it. */
    private void showStatus() {
        int text = 0;
        boolean tap = true;
        if (locked) {
            text = R.string.locked;
        } else if (state == RECONNECTING) {
            text = R.string.reconnecting;
        } else if (quiet > 0) {
            text = R.string.quiet;
        } else {
            tap = false;
            if (blocked) text = R.string.screen_blocked;
            else if (state != CONNECTED) text = R.string.connecting;
        }
        if (text != 0) status.setText(getString(text, host.title(), quiet));
        status.setClickable(tap);
        status.setVisibility(text == 0 || ended ? View.GONE : View.VISIBLE);
        // A session waiting for its user does not keep the screen on.
        surface.setKeepScreenOn(!locked && !ended);
    }

    private void onEvent(byte[] e) {
        // Nor on a screen that is gone: one posted while `onDestroy` closed the session would
        // have it listen to the clipboard again.
        if (recreating || isDestroyed()) return;
        ByteBuffer b = ByteBuffer.wrap(e).order(ByteOrder.LITTLE_ENDIAN);
        int kind = b.get() & 0xff;
        switch (kind) {
            case EV_STATUS: {
                int now = b.get() & 0xff;
                if (now == ENDED) {
                    String text = known(e, 2);
                    SessionService.stop();
                    // Closed by `end`, which said why itself.
                    if (ended) break;
                    if (text.isEmpty() || isFinishing()) finish();
                    else showEnded(text);
                } else if (now == LOCKED) {
                    // Not asked for here: the key's time was over when the connection was to be made again.
                    if (!locked) {
                        onLocked();
                        if (!stopped) unlock();
                    }
                } else {
                    state = now;
                    showStatus();
                }
                break;
            }
            case EV_QUIET:
                quiet = b.getInt();
                showStatus();
                break;
            case EV_BLOCKED:
                blocked = b.get() != 0;
                showStatus();
                break;
            case EV_HELLO: {
                // Connected; the picture comes next.
                state = CONNECTING;
                showStatus();
                flags = b.getInt();
                int w = b.getShort() & 0xffff, h = b.getShort() & 0xffff;
                monitor = b.get() & 0xff;
                monitors = b.get() & 0xff;
                buildBar();
                // A new connection: what the host had is unknown again.
                fromHost = null;
                if ((flags & F_CLIPBOARD) == 0 || !host.clipboard) stopClipboard();
                else startClipboard();
                break;
            }
            case EV_CURSOR:
                surface.setPointerIcon(PointerIcon.getSystemIcon(this, pointerType(b.get() & 0xff)));
                break;
            case EV_CLIPBOARD: {
                String text = Ui.utf8(java.util.Arrays.copyOfRange(e, 1, e.length));
                fromHost = text;
                ClipData clip = ClipData.newPlainText("safe-rdp", text);
                PersistableBundle extras = new PersistableBundle();
                // Kept out of the clipboard preview and keyboard apps' clipboard history.
                extras.putBoolean(ClipDescription.EXTRA_IS_SENSITIVE, true);
                clip.getDescription().setExtras(extras);
                getSystemService(ClipboardManager.class).setPrimaryClip(clip);
                break;
            }
            case EV_NOTICE:
                alert(getString(R.string.host_message), known(e, 1));
                break;
            case EV_STATE: {
                int key = b.get() & 0xff;
                int value = b.getInt();
                boolean on = value != 0 && value != -1;
                boolean changed = false;
                if (key == Native.SET_AUDIO) {
                    changed = soundOn != on;
                    soundOn = on;
                }
                if (key == Native.SET_PRIVACY) {
                    changed = privacyOn != on;
                    privacyOn = on;
                }
                if (key == Native.SET_MONITOR && value != -1) monitor = value;
                if (key == Native.SET_QUALITY && value != -1) activeQuality = value;
                if (key == Native.SET_DOWNSCALE && value != -1) activeScale = value;
                if (value == -1) {
                    if (key == Native.SET_AUDIO) alert(getString(R.string.sound), getString(R.string.sound_unavailable));
                    if (key == Native.SET_PRIVACY) alert(getString(R.string.privacy), getString(R.string.privacy_unavailable));
                }
                // Sound turned on or off here, not a host that has none.
                if (changed && key == Native.SET_AUDIO && value != -1) {
                    host.audio = on;
                    host.remember(this);
                }
                // Only for what shows differently: a new bar takes the button from under an open
                // menu, and a host sends these as often as it likes.
                if (changed) buildBar();
                break;
            }
            case EV_STATS:
                stats.setText(Ui.utf8(java.util.Arrays.copyOfRange(e, 1, e.length)));
                break;
            case EV_HAPTIC:
                surface.performHapticFeedback(HapticFeedbackConstants.LONG_PRESS);
                break;
            case EV_TRANSFER: {
                boolean up = b.get() != 0;
                long done = b.getLong(), total = b.getLong();
                String name = Ui.utf8(java.util.Arrays.copyOfRange(e, b.position(), e.length));
                String text = name.isEmpty() ? null : getString(up ? R.string.sending : R.string.receiving, name, percent(done, total));
                // It comes with every piece of the file.
                if (Objects.equals(text, up ? upText : downText)) break;
                if (up) upText = text;
                else downText = text;
                showTransfer();
                break;
            }
            case EV_FILE_DONE: {
                int what = b.get();
                boolean ok = b.get() != 0;
                int len = b.getShort() & 0xffff;
                String name = Ui.utf8(java.util.Arrays.copyOfRange(e, b.position(), b.position() + len));
                String detail = known(e, b.position() + len);
                if (what == FILE_TOO_LATE) {
                    done(getString(R.string.pull_too_late));
                } else if (what == FILE_SENT) {
                    fared(sent, name, ok ? null : detail);
                } else if (!ok) {
                    fared(received, name, detail);
                } else {
                    File f = new File(detail);
                    // Only from the folder the session was given.
                    if (incoming != null && incoming.equals(f.getParentFile())) io.execute(() -> deliverReceived(f));
                }
                break;
            }
            default:
                break;
        }
    }

    private static int percent(long done, long total) {
        return total <= 0 ? 100 : (int) (Math.min(done, total) * 100 / total);
    }

    private static int pointerType(int cursor) {
        switch (cursor) {
            case 0: return PointerIcon.TYPE_NULL;
            case 2: return PointerIcon.TYPE_TEXT;
            case 3: case 13: return PointerIcon.TYPE_WAIT;
            case 4: return PointerIcon.TYPE_CROSSHAIR;
            case 6: return PointerIcon.TYPE_TOP_LEFT_DIAGONAL_DOUBLE_ARROW;
            case 7: return PointerIcon.TYPE_TOP_RIGHT_DIAGONAL_DOUBLE_ARROW;
            case 8: return PointerIcon.TYPE_HORIZONTAL_DOUBLE_ARROW;
            case 9: return PointerIcon.TYPE_VERTICAL_DOUBLE_ARROW;
            case 10: return PointerIcon.TYPE_ALL_SCROLL;
            case 11: return PointerIcon.TYPE_NO_DROP;
            case 12: return PointerIcon.TYPE_HAND;
            case 14: return PointerIcon.TYPE_HELP;
            default: return PointerIcon.TYPE_ARROW;
        }
    }

    /** The text of event `e`: at `at` the number of a known one, then the words themselves. */
    private String known(byte[] e, int at) {
        int n = e[at] & 0xff;
        if (n > 0 && n < KNOWN.length) return getString(KNOWN[n], host.title(), host.address);
        return Ui.utf8(java.util.Arrays.copyOfRange(e, at + 1, e.length));
    }

    private void showEnded(String why) {
        ended = true;
        showStatus();
        show(new AlertDialog.Builder(this)
                .setTitle(getString(R.string.session_ended, host.title()))
                .setMessage(why)
                .setCancelable(false)
                .setNegativeButton(R.string.close, (d, w) -> finish())
                .setPositiveButton(R.string.try_again, (d, w) -> restart(host)));
    }

    /** Shows `b` in place of any dialog showing (none once the screen is going). */
    private void show(AlertDialog.Builder b) {
        if (recreating || isFinishing() || isDestroyed()) return;
        if (dialog != null) dialog.dismiss();
        dialog = b.create();
        if (secure) dialog.getWindow().addFlags(WindowManager.LayoutParams.FLAG_SECURE);
        dialog.show();
    }

    private void alert(String title, String message) {
        show(new AlertDialog.Builder(this).setTitle(title).setMessage(message).setPositiveButton(android.R.string.ok, null));
    }

    // The bar.

    /** The handle's opacity while the bar is closed: the remote screen shows through. */
    private static final float HANDLE_IDLE = 0.45f;

    private void toggleBar() {
        bar.setVisibility(bar.getVisibility() == View.VISIBLE ? View.GONE : View.VISIBLE);
        handle.setAlpha(bar.getVisibility() == View.VISIBLE ? 1f : HANDLE_IDLE);
    }

    /** The span the handle can be moved along: from its leftmost to its rightmost left edge. */
    private float[] handleSpan() {
        View top = (View) handle.getParent();
        return new float[] {top.getPaddingLeft(), Math.max(top.getPaddingLeft(), top.getWidth() - top.getPaddingRight() - handle.getWidth())};
    }

    /** Puts the handle at `position` (0: far left, 1: far right) of its span. */
    private void placeHandle(float position) {
        float[] span = handleSpan();
        handle.setTranslationX(span[0] + (span[1] - span[0]) * Math.max(0f, Math.min(1f, position)) - handle.getLeft());
    }

    /** A tap is for the button; dragging sideways moves the handle (out of the way of a tab or a title bar) and keeps it there. */
    private final class HandleDrag implements View.OnTouchListener {
        private float downX, startLeft;
        private boolean dragging;

        @Override
        public boolean onTouch(View v, MotionEvent e) {
            switch (e.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                    downX = e.getRawX();
                    startLeft = handle.getLeft() + handle.getTranslationX();
                    dragging = false;
                    v.setPressed(true);
                    return true;
                case MotionEvent.ACTION_MOVE: {
                    float dx = e.getRawX() - downX;
                    if (!dragging && Math.abs(dx) > ViewConfiguration.get(SessionActivity.this).getScaledTouchSlop()) dragging = true;
                    if (dragging) {
                        float[] span = handleSpan();
                        float left = Math.max(span[0], Math.min(span[1], startLeft + dx));
                        handle.setTranslationX(left - handle.getLeft());
                    }
                    return true;
                }
                case MotionEvent.ACTION_UP:
                    v.setPressed(false);
                    if (dragging) {
                        float[] span = handleSpan();
                        float left = handle.getLeft() + handle.getTranslationX();
                        Host.setHandlePosition(SessionActivity.this, span[1] > span[0] ? (left - span[0]) / (span[1] - span[0]) : 0.5f);
                    } else {
                        v.performClick();
                    }
                    return true;
                case MotionEvent.ACTION_CANCEL:
                    v.setPressed(false);
                    return true;
                default:
                    return false;
            }
        }
    }

    private boolean viewOnly() {
        return host.viewOnly || (flags & F_VIEW_ONLY) != 0;
    }

    private void buildBar() {
        bar.removeAllViews();
        keyboardButton.setVisibility(viewOnly() ? View.GONE : View.VISIBLE);
        if (!viewOnly()) {
            barButton(getString(R.string.keyboard), v -> toggleKeyboard());
            barButton(getString(R.string.phone_keyboard), v -> togglePhoneKeyboard());
            barButton(getString(trackpad ? R.string.mode_trackpad : R.string.mode_direct), v -> {
                host.trackpad = trackpad = !trackpad;
                host.remember(this);
                command(trackpad ? Native.CMD_TRACKPAD : Native.CMD_DIRECT);
                buildBar();
            });
        }
        barButton(getString(R.string.fit), v -> command(Native.CMD_RESET_VIEW));
        if (monitors > 1) {
            barButton(getString(R.string.monitor), v -> {
                PopupMenu m = new PopupMenu(this, v);
                for (int i = 0; i < monitors; i++) m.getMenu().add(0, i, i, getString(R.string.monitor_n, i + 1)).setCheckable(true).setChecked(i == monitor);
                m.getMenu().add(0, 0xff, monitors, R.string.monitor_all).setCheckable(true).setChecked(monitor == 0xff);
                m.setOnMenuItemClickListener(mi -> {
                    host.monitor = mi.getItemId();
                    host.remember(this);
                    return set(Native.SET_MONITOR, mi.getItemId());
                });
                m.show();
            });
        }
        barButton(getString(R.string.quality), v -> {
            PopupMenu m = new PopupMenu(this, v);
            int[] labels = {R.string.quality_lossless, R.string.quality_balanced, R.string.quality_low};
            for (int i = 0; i < labels.length; i++) m.getMenu().add(0, i, i, labels[i]).setCheckable(true).setChecked(i == activeQuality);
            m.setOnMenuItemClickListener(mi -> {
                host.quality = activeQuality = mi.getItemId();
                host.remember(this);
                return set(Native.SET_QUALITY, mi.getItemId());
            });
            m.show();
        });
        barButton(getString(R.string.scale), v -> {
            PopupMenu m = new PopupMenu(this, v);
            String[] labels = {"100%", "1/2", "1/3", "1/4"};
            for (int i = 0; i < 4; i++) m.getMenu().add(0, i + 1, i, labels[i]).setCheckable(true).setChecked(i + 1 == activeScale);
            m.setOnMenuItemClickListener(mi -> {
                host.downscale = activeScale = mi.getItemId();
                host.remember(this);
                return set(Native.SET_DOWNSCALE, mi.getItemId());
            });
            m.show();
        });
        if (!viewOnly() && (flags & F_FILES) != 0) {
            barButton(getString(R.string.send_files), v -> pickFiles());
            barButton(getString(R.string.get_files), v -> {
                command(Native.CMD_PULL);
                done(getString(R.string.get_files_asked));
            });
        }
        if (!viewOnly() && (flags & F_SAS) != 0) {
            barButton("Ctrl+Alt+Del", v -> show(new AlertDialog.Builder(this)
                    .setMessage(R.string.send_sas)
                    .setNegativeButton(android.R.string.cancel, null)
                    .setPositiveButton(android.R.string.ok, (d, w) -> command(Native.CMD_SAS))));
        }
        if ((flags & F_AUDIO) != 0) {
            barButton(getString(soundOn ? R.string.sound_on : R.string.sound_off), v -> set(Native.SET_AUDIO, soundOn ? 0 : 1));
        }
        if (!viewOnly() && (flags & F_PRIVACY) != 0) {
            barButton(getString(privacyOn ? R.string.privacy_on : R.string.privacy_off), v -> set(Native.SET_PRIVACY, privacyOn ? 0 : 1));
        }
        barButton(getString(R.string.disconnect), v -> end(null));
        bar.addView(stats);
    }

    private void barButton(String label, View.OnClickListener l) {
        Button b = Ui.button(this, label, l);
        b.setTextColor(Color.WHITE);
        b.setBackgroundColor(Color.TRANSPARENT);
        bar.addView(b);
    }

    private boolean set(int key, int value) {
        synchronized (lock) {
            if (session != 0) Native.set(session, key, value);
        }
        return true;
    }

    private void command(int cmd) {
        synchronized (lock) {
            if (session != 0) Native.command(session, cmd);
        }
    }

    private void toggleKeyboard() {
        if (keyboard.getVisibility() == View.VISIBLE) {
            keyboard.releaseAll();
            keyboard.setVisibility(View.GONE);
            // A view that is gone is laid out no more: its listener would not say so.
            updateInset();
        } else {
            if (imeUp) phoneKeyboard.hide();
            keyboard.setVisibility(View.VISIBLE);
            Host.setPhoneKeyboardLast(this, false);
            hideBar();
        }
    }

    /** The keyboard that is up goes, or the one used last comes. */
    private void toggleLastKeyboard() {
        if (keyboard.getVisibility() != View.VISIBLE && (imeUp || Host.phoneKeyboardLast(this))) togglePhoneKeyboard();
        else toggleKeyboard();
    }

    /** The phone's own keyboard app, instead of the app's PC keyboard. */
    private void togglePhoneKeyboard() {
        if (imeUp) {
            phoneKeyboard.hide();
            return;
        }
        if (!Host.phoneKeyboardNoticed(this)) {
            show(new AlertDialog.Builder(this)
                    .setTitle(R.string.phone_keyboard)
                    .setMessage(R.string.phone_keyboard_notice)
                    .setNegativeButton(android.R.string.cancel, null)
                    .setPositiveButton(android.R.string.ok, (d, w) -> {
                        Host.setPhoneKeyboardNoticed(this);
                        if (keyboard.getVisibility() == View.VISIBLE) toggleKeyboard();
                        Host.setPhoneKeyboardLast(this, true);
                        hideBar();
                        // Shown once the dialog has handed the focus back: before, it would not come up.
                        phoneKeyboardWanted = true;
                    }));
            return;
        }
        if (keyboard.getVisibility() == View.VISIBLE) toggleKeyboard();
        Host.setPhoneKeyboardLast(this, true);
        hideBar();
        phoneKeyboard.show();
    }

    private void hideBar() {
        bar.setVisibility(View.GONE);
        handle.setAlpha(HANDLE_IDLE);
    }

    /** Tells the session how much of the surface a keyboard covers, and keeps the transfer and composing lines above it. */
    private void updateInset() {
        int covered = imeBottom;
        for (KeyboardView k : new KeyboardView[] {keyboard, keyRow}) if (k.getVisibility() == View.VISIBLE) covered = Math.max(covered, k.getHeight());
        synchronized (lock) {
            if (session != 0) Native.inset(session, covered);
        }
        int margin = Math.max(covered, barsBottom) + Ui.dp(this, 12);
        for (View v : new View[] {transfer, composing}) {
            FrameLayout.LayoutParams lp = (FrameLayout.LayoutParams) v.getLayoutParams();
            if (lp.bottomMargin != margin) {
                lp.bottomMargin = margin;
                v.setLayoutParams(lp);
            }
        }
    }

    private void key(int evdev, boolean down) {
        synchronized (lock) {
            if (session != 0) Native.key(session, evdev, down);
        }
    }

    /** A key pressed and let go, with Shift around it if asked. */
    private void tap(int evdev, boolean shift) {
        synchronized (lock) {
            if (session == 0) return;
            if (shift) Native.key(session, 42, true);
            Native.key(session, evdev, true);
            Native.key(session, evdev, false);
            if (shift) Native.key(session, 42, false);
        }
    }

    /**
     * A letter typed on the phone's keyboard while the key row holds Ctrl, Alt or Win goes as its
     * key, whatever language it was typed in. Other text finds nothing held.
     */
    private boolean typeShortcut(String t) {
        int key = keyRow.shortcut() && t.codePointCount(0, t.length()) == 1 ? KeyboardView.keyFor(t.codePointAt(0)) : 0;
        if (key == 0) {
            if (!t.isEmpty()) keyRow.releaseAll();
            return false;
        }
        tap(key & ~KeyboardView.SHIFTED_KEY, (key & KeyboardView.SHIFTED_KEY) != 0 && !keyRow.shift());
        keyRow.keyDone();
        return true;
    }

    /**
     * Text from the phone's keyboard: typed by the host as it is, line breaks and tabs as their
     * keys. A host that does not type text gets printable ASCII as keys, and nothing else.
     */
    private void typeText(String t) {
        boolean hostTypes = (flags & F_TEXT) != 0;
        StringBuilder run = new StringBuilder();
        boolean dropped = false;
        for (int i = 0; i < t.length(); ) {
            int c = t.codePointAt(i);
            i += Character.charCount(c);
            int special = c == '\n' ? 28 : c == '\t' ? 15 : 0;
            if (special != 0 || Character.isISOControl(c)) {
                sendRun(run);
                if (special != 0) tap(special, false);
            } else if (hostTypes) {
                run.appendCodePoint(c);
            } else if (c < 0x80) {
                int key = KeyboardView.keyFor(c);
                tap(key & ~KeyboardView.SHIFTED_KEY, (key & KeyboardView.SHIFTED_KEY) != 0);
            } else {
                dropped = true;
            }
        }
        sendRun(run);
        if (dropped && !toldTextUnsupported) {
            toldTextUnsupported = true;
            done(getString(R.string.text_unsupported));
        }
    }

    private void sendRun(StringBuilder run) {
        if (run.length() == 0) return;
        synchronized (lock) {
            if (session != 0) Native.text(session, Ui.utf8(run.toString()));
        }
        run.setLength(0);
    }

    private void back() {
        if (keyboard.getVisibility() == View.VISIBLE) {
            toggleKeyboard();
        } else if (bar.getVisibility() == View.VISIBLE) {
            toggleBar();
        } else if (ended || locked || session == 0) {
            end(null);
        } else {
            show(new AlertDialog.Builder(this)
                    .setMessage(getString(R.string.disconnect_from, host.title()))
                    .setNegativeButton(android.R.string.cancel, null)
                    .setPositiveButton(R.string.disconnect, (d, w) -> end(null)));
        }
    }

    /** Ends the session (and this screen). */
    private void end(String why) {
        synchronized (lock) {
            if (session != 0) Native.close(session);
        }
        if (why == null) finish();
        else showEnded(why);
    }

    // Input.

    private boolean onSurfaceTouch(MotionEvent e) {
        // A tap or click may move the host's caret.
        if (e.getActionMasked() == MotionEvent.ACTION_DOWN) phoneKeyboard.caretMoved();
        if (isMouse(e)) return onMouse(e);
        // A new stream: fingers count again.
        if (e.getActionMasked() == MotionEvent.ACTION_DOWN) fingersOff = false;
        int pen = stylusIndex(e);
        if (pen >= 0 || stylusId != -1) return onStylusTouch(e, pen);
        if (fingersOff) return true;
        synchronized (lock) {
            long s = session;
            if (s == 0) return true;
            long t = e.getEventTime();
            int i = e.getActionIndex(), due = 0;
            switch (e.getActionMasked()) {
                case MotionEvent.ACTION_DOWN:
                case MotionEvent.ACTION_POINTER_DOWN:
                    due = Native.touch(s, 0, e.getPointerId(i), e.getX(i), e.getY(i), t);
                    break;
                case MotionEvent.ACTION_MOVE:
                    for (int p = 0; p < e.getPointerCount(); p++) due = Native.touch(s, 1, e.getPointerId(p), e.getX(p), e.getY(p), t);
                    break;
                case MotionEvent.ACTION_UP:
                case MotionEvent.ACTION_POINTER_UP:
                    due = Native.touch(s, 2, e.getPointerId(i), e.getX(i), e.getY(i), t);
                    break;
                case MotionEvent.ACTION_CANCEL:
                    due = Native.touch(s, 3, 0, 0, 0, t);
                    break;
                default:
                    return true;
            }
            scheduleTick(due);
        }
        return true;
    }

    /** {@link Native#touch} and {@link Native#tick} say when the next tick is due (0: none). */
    private void scheduleTick(int ms) {
        ui.removeCallbacks(gestureTick);
        if (ms > 0) ui.postDelayed(gestureTick, ms);
    }

    private static boolean isMouse(MotionEvent e) {
        int tool = e.getToolType(0);
        return tool == MotionEvent.TOOL_TYPE_MOUSE || e.isFromSource(InputDevice.SOURCE_MOUSE) && tool != MotionEvent.TOOL_TYPE_FINGER;
    }

    private static boolean isStylus(MotionEvent e, int index) {
        int tool = e.getToolType(index);
        return tool == MotionEvent.TOOL_TYPE_STYLUS || tool == MotionEvent.TOOL_TYPE_ERASER;
    }

    /** The index of the stylus among the event's pointers, or -1. */
    private static int stylusIndex(MotionEvent e) {
        for (int i = 0; i < e.getPointerCount(); i++) if (isStylus(e, i)) return i;
        return -1;
    }

    /** Hover and scrolling from a mouse, hovering from a stylus. */
    private boolean onSurfaceGeneric(MotionEvent e) {
        if (!e.isFromSource(InputDevice.SOURCE_CLASS_POINTER)) return false;
        if (isMouse(e)) return onMouse(e);
        if (isStylus(e, 0) && stylusId == -1) {
            // Hovering: the pointer follows the pen.
            int a = e.getActionMasked();
            synchronized (lock) {
                if (session != 0 && (a == MotionEvent.ACTION_HOVER_ENTER || a == MotionEvent.ACTION_HOVER_MOVE)) {
                    Native.mouse(session, 0, e.getX(), e.getY(), 0, 0, 0);
                }
            }
            return true;
        }
        return false;
    }

    /**
     * A stylus points where its tip is, in either touch mode: hovering moves the pointer, the tip
     * on the glass holds the left button, or the right one while the side button is held (the
     * second side button: the middle one). A palm or finger touching along with it is ignored
     * until all are lifted: what the fingers did so far is called off.
     */
    private boolean onStylusTouch(MotionEvent e, int pen) {
        synchronized (lock) {
            if (session == 0) return true;
            if (!fingersOff) {
                fingersOff = true;
                scheduleTick(Native.touch(session, 3, 0, 0, 0, e.getEventTime()));
            }
            int a = e.getActionMasked(), i = e.getActionIndex();
            boolean down = (a == MotionEvent.ACTION_DOWN || a == MotionEvent.ACTION_POINTER_DOWN) && i == pen;
            boolean up = (a == MotionEvent.ACTION_UP || a == MotionEvent.ACTION_POINTER_UP) && stylusId != -1 && e.getPointerId(i) == stylusId;
            if (down && stylusId == -1) {
                int b = e.getButtonState();
                stylusButtons = (b & (MotionEvent.BUTTON_STYLUS_PRIMARY | MotionEvent.BUTTON_SECONDARY)) != 0 ? MotionEvent.BUTTON_SECONDARY
                        : (b & MotionEvent.BUTTON_STYLUS_SECONDARY) != 0 ? MotionEvent.BUTTON_TERTIARY : MotionEvent.BUTTON_PRIMARY;
                stylusId = e.getPointerId(i);
                Native.mouse(session, 1, e.getX(i), e.getY(i), stylusButtons, 0, 0);
            } else if (up || (a == MotionEvent.ACTION_CANCEL && stylusId != -1)) {
                int at = up ? i : Math.max(0, e.findPointerIndex(stylusId));
                stylusId = -1;
                stylusButtons = 0;
                Native.mouse(session, 1, e.getX(at), e.getY(at), 0, 0, 0);
            } else if (a == MotionEvent.ACTION_MOVE && stylusId != -1) {
                int at = e.findPointerIndex(stylusId);
                if (at >= 0) Native.mouse(session, 0, e.getX(at), e.getY(at), stylusButtons, 0, 0);
            }
        }
        return true;
    }

    /** The stylus is let go of with everything else (the window lost the focus, the app was left). */
    private void forgetStylus() {
        stylusId = -1;
        stylusButtons = 0;
    }

    private boolean onMouse(MotionEvent e) {
        synchronized (lock) {
            if (session == 0) return true;
            switch (e.getActionMasked()) {
                case MotionEvent.ACTION_HOVER_MOVE:
                case MotionEvent.ACTION_MOVE:
                    Native.mouse(session, 0, e.getX(), e.getY(), e.getButtonState(), 0, 0);
                    break;
                case MotionEvent.ACTION_DOWN:
                case MotionEvent.ACTION_UP:
                case MotionEvent.ACTION_BUTTON_PRESS:
                case MotionEvent.ACTION_BUTTON_RELEASE:
                    Native.mouse(session, 1, e.getX(), e.getY(), e.getButtonState(), 0, 0);
                    break;
                case MotionEvent.ACTION_SCROLL:
                    Native.mouse(session, 2, e.getX(), e.getY(), e.getButtonState(),
                            e.getAxisValue(MotionEvent.AXIS_VSCROLL), e.getAxisValue(MotionEvent.AXIS_HSCROLL));
                    break;
                default:
                    break;
            }
        }
        return true;
    }

    /** Android key codes to evdev codes, for key events that carry no scancode. */
    private static final SparseIntArray KEYCODES = new SparseIntArray();

    static {
        int[][] map = {
            {KeyEvent.KEYCODE_ESCAPE, 1}, {KeyEvent.KEYCODE_GRAVE, 41}, {KeyEvent.KEYCODE_MINUS, 12}, {KeyEvent.KEYCODE_EQUALS, 13},
            {KeyEvent.KEYCODE_DEL, 14}, {KeyEvent.KEYCODE_TAB, 15}, {KeyEvent.KEYCODE_LEFT_BRACKET, 26}, {KeyEvent.KEYCODE_RIGHT_BRACKET, 27},
            {KeyEvent.KEYCODE_ENTER, 28}, {KeyEvent.KEYCODE_CTRL_LEFT, 29}, {KeyEvent.KEYCODE_SEMICOLON, 39}, {KeyEvent.KEYCODE_APOSTROPHE, 40},
            {KeyEvent.KEYCODE_SHIFT_LEFT, 42}, {KeyEvent.KEYCODE_BACKSLASH, 43}, {KeyEvent.KEYCODE_COMMA, 51}, {KeyEvent.KEYCODE_PERIOD, 52},
            {KeyEvent.KEYCODE_SLASH, 53}, {KeyEvent.KEYCODE_SHIFT_RIGHT, 54}, {KeyEvent.KEYCODE_ALT_LEFT, 56}, {KeyEvent.KEYCODE_SPACE, 57},
            {KeyEvent.KEYCODE_CAPS_LOCK, 58}, {KeyEvent.KEYCODE_CTRL_RIGHT, 97}, {KeyEvent.KEYCODE_ALT_RIGHT, 100},
            {KeyEvent.KEYCODE_MOVE_HOME, 102}, {KeyEvent.KEYCODE_DPAD_UP, 103}, {KeyEvent.KEYCODE_PAGE_UP, 104},
            {KeyEvent.KEYCODE_DPAD_LEFT, 105}, {KeyEvent.KEYCODE_DPAD_RIGHT, 106}, {KeyEvent.KEYCODE_MOVE_END, 107},
            {KeyEvent.KEYCODE_DPAD_DOWN, 108}, {KeyEvent.KEYCODE_PAGE_DOWN, 109}, {KeyEvent.KEYCODE_INSERT, 110},
            {KeyEvent.KEYCODE_FORWARD_DEL, 111}, {KeyEvent.KEYCODE_META_LEFT, 125}, {KeyEvent.KEYCODE_META_RIGHT, 126},
            {KeyEvent.KEYCODE_KANA, 122}, {KeyEvent.KEYCODE_EISU, 123},
        };
        for (int[] m : map) KEYCODES.put(m[0], m[1]);
        String letters = "qwertyuiopasdfghjklzxcvbnm";
        int[] codes = {16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 30, 31, 32, 33, 34, 35, 36, 37, 38, 44, 45, 46, 47, 48, 49, 50};
        for (int i = 0; i < letters.length(); i++) KEYCODES.put(KeyEvent.KEYCODE_A + letters.charAt(i) - 'a', codes[i]);
        for (int d = 1; d <= 9; d++) KEYCODES.put(KeyEvent.KEYCODE_0 + d, 1 + d);
        KEYCODES.put(KeyEvent.KEYCODE_0, 11);
        for (int f = 0; f < 10; f++) KEYCODES.put(KeyEvent.KEYCODE_F1 + f, 59 + f);
        KEYCODES.put(KeyEvent.KEYCODE_F11, 87);
        KEYCODES.put(KeyEvent.KEYCODE_F12, 88);
    }

    @Override
    public boolean dispatchKeyEvent(KeyEvent e) {
        return forwardKey(e) || super.dispatchKeyEvent(e);
    }

    /** Sends a key to the host by its position: true if it went (or is one not to pass on). */
    private boolean forwardKey(KeyEvent e) {
        int code = e.getKeyCode();
        // The system keeps these: volume, the back gesture from a navigation bar, and so on.
        boolean system = code == KeyEvent.KEYCODE_VOLUME_UP || code == KeyEvent.KEYCODE_VOLUME_DOWN || code == KeyEvent.KEYCODE_VOLUME_MUTE
                || code == KeyEvent.KEYCODE_POWER || code == KeyEvent.KEYCODE_HOME || code == KeyEvent.KEYCODE_APP_SWITCH
                || (code == KeyEvent.KEYCODE_BACK && (e.getSource() & InputDevice.SOURCE_KEYBOARD) != InputDevice.SOURCE_KEYBOARD);
        if (system || e.getAction() == KeyEvent.ACTION_MULTIPLE) return false;
        int evdev = e.getScanCode();
        // No scancode (a virtual keyboard, adb) or one beyond the standard keys: by key code.
        if (evdev == 0 || evdev > 255) evdev = KEYCODES.get(code, 0);
        synchronized (lock) {
            if (evdev != 0 && session != 0) {
                // Held keys come again with a repeat count: the host sees them repeat, as it would.
                Native.key(session, evdev, e.getAction() == KeyEvent.ACTION_DOWN);
                if (e.getAction() == KeyEvent.ACTION_UP && !KeyEvent.isModifierKey(code)) keyRow.keyDone();
                // A key not from the phone's keyboard app moves the caret its own way.
                if ((e.getFlags() & KeyEvent.FLAG_SOFT_KEYBOARD) == 0 && e.getAction() == KeyEvent.ACTION_DOWN) phoneKeyboard.caretMoved();
                return true;
            }
        }
        return false;
    }

    // Files: sent from the system's picker (no storage permission needed), received into the
    // app's own folder and then moved to Downloads/safe-rdp.

    private void pickFiles() {
        Intent i = new Intent(Intent.ACTION_OPEN_DOCUMENT).addCategory(Intent.CATEGORY_OPENABLE).setType("*/*")
                .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true);
        try {
            picking = true;
            startActivityForResult(i, PICK_FILES);
        } catch (android.content.ActivityNotFoundException e) {
            picking = false;
            done(Ui.why(e));
        }
    }

    @Override
    protected void onActivityResult(int code, int result, Intent data) {
        super.onActivityResult(code, result, data);
        if (code == PICK_FILES) picking = false;
        if (code != PICK_FILES || result != RESULT_OK || data == null) return;
        List<Uri> picked = new ArrayList<>();
        if (data.getClipData() != null) {
            for (int i = 0; i < data.getClipData().getItemCount(); i++) picked.add(data.getClipData().getItemAt(i).getUri());
        } else if (data.getData() != null) {
            picked.add(data.getData());
        }
        // Opening may wait on the provider (a file still to be downloaded): not on the UI thread.
        for (Uri u : picked) io.execute(() -> send(u));
    }

    /** Hands the file at `u` to the session, which sends it (and closes it). */
    private void send(Uri u) {
        String name = u.getLastPathSegment();
        try (Cursor c = getContentResolver().query(u, new String[] {OpenableColumns.DISPLAY_NAME}, null, null, null)) {
            if (c != null && c.moveToFirst() && c.getString(0) != null) name = c.getString(0);
        } catch (RuntimeException e) {
            // The name from the URI then.
        }
        final String shown = name == null ? "?" : name;
        try {
            ParcelFileDescriptor pfd = getContentResolver().openFileDescriptor(u, "r");
            if (pfd == null) throw new IOException("the file cannot be opened");
            int fd = pfd.detachFd();
            synchronized (lock) {
                if (session == 0) {
                    ParcelFileDescriptor.adoptFd(fd).close();
                    throw new IOException("the session is over");
                }
                Native.sendFile(session, fd, Ui.utf8(shown));
            }
        } catch (IOException | RuntimeException e) {
            ui.post(() -> fared(sent, shown, Ui.why(e)));
        }
    }

    /** Moves a received file to Downloads and says so. */
    private void deliverReceived(File f) {
        try {
            String name = deliver(f);
            if (name != null) ui.post(() -> fared(received, name, null));
        } catch (IOException | RuntimeException e) {
            ui.post(() -> fared(received, f.getName(), Ui.why(e)));
        }
    }

    private void deliverLeftovers() {
        File[] left = incoming.listFiles();
        if (left == null) return;
        for (File f : left) {
            // Parts are the session's, still arriving or left to it to remove.
            String n = f.getName();
            if (f.isFile() && !(n.startsWith(".srdp-") && n.endsWith(".part"))) {
                try {
                    deliver(f);
                } catch (IOException | RuntimeException e) {
                    // Gone (`deliver`): it would fail again.
                }
            }
        }
    }

    /** One copy at a time, whichever screen asks: a file is moved once, not by two screens at once. */
    private static final Object DELIVERING = new Object();

    /**
     * Copies `f` into Downloads/safe-rdp and deletes it; returns the name it got there (MediaStore
     * numbers a name that is taken, nothing is overwritten), or null if another screen moved it
     * already. A file that cannot be moved is deleted all the same: kept in the app's own storage
     * nobody could reach it, and it would fail again.
     */
    private String deliver(File f) throws IOException {
        synchronized (DELIVERING) {
            if (!f.isFile()) return null;
            try {
                return copyToDownloads(f);
            } finally {
                if (!f.delete()) f.deleteOnExit();
            }
        }
    }

    private String copyToDownloads(File f) throws IOException {
        ContentResolver cr = getContentResolver();
        ContentValues v = new ContentValues();
        v.put(MediaStore.MediaColumns.DISPLAY_NAME, f.getName());
        v.put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS + "/safe-rdp");
        v.put(MediaStore.MediaColumns.IS_PENDING, 1);
        Uri uri = cr.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, v);
        if (uri == null) throw new IOException("Downloads cannot take the file");
        boolean copied = false;
        try {
            try (InputStream in = new FileInputStream(f); OutputStream out = cr.openOutputStream(uri)) {
                if (out == null) throw new IOException("Downloads cannot take the file");
                byte[] buf = new byte[256 * 1024];
                for (int n; (n = in.read(buf)) > 0; ) out.write(buf, 0, n);
            }
            v.clear();
            v.put(MediaStore.MediaColumns.IS_PENDING, 0);
            cr.update(uri, v, null, null);
            copied = true;
        } finally {
            if (!copied) cr.delete(uri, null, null);
        }
        String name = f.getName();
        try (Cursor c = cr.query(uri, new String[] {MediaStore.MediaColumns.DISPLAY_NAME}, null, null, null)) {
            if (c != null && c.moveToFirst() && c.getString(0) != null) name = c.getString(0);
        }
        return name;
    }

    private final Runnable doneOver = () -> {
        doneText = null;
        if (upText == null && downText == null) {
            sent = new Batch();
            received = new Batch();
        }
        showTransfer();
    };

    /**
     * How the files fared that went one way together: told in one message, so that the news of one
     * that failed is not covered by that of the next.
     */
    private static final class Batch {
        int done, failed;
        /** The first that failed, and why. */
        String problem;
    }

    /** Tells how the file `name` of `b` fared: `why` it failed, or null. */
    private void fared(Batch b, String name, String why) {
        if (why == null) b.done++;
        else if (b.failed++ == 0) b.problem = name + ": " + why;
        boolean up = b == sent;
        int all = b.done + b.failed;
        if (all == 1 && why == null) done(getString(up ? R.string.file_sent : R.string.file_received, name));
        else if (all == 1) done(getString(up ? R.string.send_failed : R.string.receive_failed, name, why));
        else if (b.failed == 0) done(getString(up ? R.string.files_sent : R.string.files_received, all));
        else done(getString(up ? R.string.files_sent_some : R.string.files_received_some, all, b.done, b.failed) + "\n" + b.problem);
    }

    /** Shows how a transfer went, for a few seconds; out of sight, until the user is back ({@link #onStart}). */
    private void done(String text) {
        if (isDestroyed()) return;
        doneText = text;
        ui.removeCallbacks(doneOver);
        if (!stopped) ui.postDelayed(doneOver, 6000);
        showTransfer();
    }

    private void showTransfer() {
        StringBuilder s = new StringBuilder();
        for (String t : new String[] {upText, downText, doneText}) {
            if (t == null) continue;
            if (s.length() > 0) s.append('\n');
            s.append(t);
        }
        transfer.setText(s);
        transfer.setVisibility(s.length() == 0 ? View.GONE : View.VISIBLE);
    }

    // The clipboard: to the host while this screen has the focus (Android lets only the focused
    // app read it), from the host whenever it sends.

    private void startClipboard() {
        // Once: the clipboard keeps one entry per registration, and reconnects hello again.
        if (!clipListening) {
            getSystemService(ClipboardManager.class).addPrimaryClipChangedListener(clipChanged);
            clipListening = true;
        }
        sendClipboard();
    }

    private void stopClipboard() {
        if (clipListening) {
            getSystemService(ClipboardManager.class).removePrimaryClipChangedListener(clipChanged);
            clipListening = false;
        }
    }

    private void sendClipboard() {
        if (!host.clipboard || (flags & F_CLIPBOARD) == 0 || viewOnly() || !hasWindowFocus()) return;
        ClipboardManager cm = getSystemService(ClipboardManager.class);
        ClipDescription d = cm.getPrimaryClipDescription();
        if (d == null || !(d.hasMimeType(ClipDescription.MIMETYPE_TEXT_PLAIN) || d.hasMimeType(ClipDescription.MIMETYPE_TEXT_HTML))) return;
        ClipData clip = cm.getPrimaryClip();
        CharSequence t = clip != null && clip.getItemCount() > 0 ? clip.getItemAt(0).getText() : null;
        if (t == null) return;
        String text = t.toString();
        if (text.equals(fromHost)) return;
        fromHost = text;
        synchronized (lock) {
            if (session != 0) Native.clipboard(session, Ui.utf8(text));
        }
    }

    @Override
    public void onWindowFocusChanged(boolean focused) {
        super.onWindowFocusChanged(focused);
        if (focused) {
            immersive();
            sendClipboard();
            if (phoneKeyboardWanted) {
                phoneKeyboardWanted = false;
                phoneKeyboard.show();
            }
        } else {
            keyboard.releaseAll();
            keyRow.releaseAll();
            forgetStylus();
            command(Native.CMD_RELEASE_ALL);
        }
    }

    // The surface and the lifecycle.

    @Override
    public void surfaceCreated(SurfaceHolder h) {
        synchronized (lock) {
            if (session != 0) Native.surface(session, h.getSurface());
        }
    }

    @Override
    public void surfaceChanged(SurfaceHolder h, int format, int width, int height) {
        synchronized (lock) {
            if (session != 0) Native.surfaceSize(session, width, height);
        }
    }

    @Override
    public void surfaceDestroyed(SurfaceHolder h) {
        synchronized (lock) {
            if (session != 0) Native.surface(session, null);
        }
    }

    @Override
    protected void onStart() {
        super.onStart();
        stopped = false;
        ui.removeCallbacks(graceOver);
        SessionService.stop();
        command(Native.CMD_RESUME);
        if (doneText != null) done(doneText);
        if (locked) unlock();
    }

    @Override
    protected void onStop() {
        super.onStop();
        stopped = true;
        keyboard.releaseAll();
        keyRow.releaseAll();
        forgetStylus();
        // Not while the unlock screen is up before a session exists: that is this screen's own
        // doing (`connect` sees to a session that begins out of sight). Nor for a session that
        // is locked, over or being replaced, whose handle is cleared a moment later.
        if (!recreating && !ended && !locked && !isFinishing() && session != 0) away();
        else command(Native.CMD_PAUSE);
    }

    @Override
    protected void onSaveInstanceState(Bundle out) {
        super.onSaveInstanceState(out);
        if (host == null) return;
        out.putBoolean("asked", recreating || isChangingConfigurations());
        try {
            out.putString("host", host.toJson().toString());
        } catch (org.json.JSONException e) {
            // Restored from its intent then.
        }
    }

    /** Another host (or the same one, with other settings) chosen while this screen exists. */
    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        Host next = Host.fromIntent(intent);
        if (next == null) return;
        try {
            if (host != null && next.toJson().toString().equals(host.toJson().toString()) && session != 0 && !ended) return;
        } catch (org.json.JSONException e) {
            // Taken as another host.
        }
        setIntent(intent);
        restart(next);
    }

    /** Starts over with {@code next}, at the user's word: this screen is made anew, and its session. */
    private void restart(Host next) {
        // The old session's end arrives on the looper before the recreation: it must not finish
        // this screen, nor anything else of the old one run.
        recreating = true;
        ui.removeCallbacksAndMessages(null);
        // The event thread may wait for one of those.
        handled.release();
        if (authCancel != null) authCancel.cancel();
        if (dialog != null) {
            dialog.dismiss();
            dialog = null;
        }
        synchronized (lock) {
            if (session != 0) {
                Native.surface(session, null);
                Native.close(session);
            }
        }
        // What `onSaveInstanceState` hands the new screen.
        host = next;
        recreate();
    }

    @Override
    protected void onDestroy() {
        ui.removeCallbacksAndMessages(null);
        handled.release();
        if (authCancel != null) authCancel.cancel();
        if (dialog != null) dialog.dismiss();
        stopClipboard();
        if (listening) {
            unregisterReceiver(screenOff);
            getSystemService(ConnectivityManager.class).unregisterNetworkCallback(networkBack);
        }
        SessionService.stop();
        // What was handed to it still finishes (a received file reaches Downloads).
        io.shutdown();
        synchronized (lock) {
            if (session != 0) {
                Native.surface(session, null);
                Native.close(session);
            }
        }
        super.onDestroy();
    }
}
