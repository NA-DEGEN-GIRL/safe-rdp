package io.github.na_degen_girl.saferdp;

import android.app.Activity;
import android.app.ActivityManager;
import android.app.AlertDialog;
import android.content.Intent;
import android.os.Bundle;
import android.text.InputType;
import android.view.Menu;
import android.view.MenuItem;
import android.view.View;
import android.view.WindowManager;
import android.widget.ArrayAdapter;
import android.widget.Button;
import android.widget.CheckBox;
import android.widget.EditText;
import android.widget.LinearLayout;
import android.widget.PopupMenu;
import android.widget.ScrollView;
import android.widget.Spinner;
import android.widget.TextView;
import java.net.Inet4Address;
import java.net.Inet6Address;
import java.net.InetAddress;
import java.net.NetworkInterface;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/** The saved hosts (the one connected to last first), Tailscale's state and the way to the keys. */
public final class MainActivity extends Activity {
    private static final String TAILSCALE = "com.tailscale.ipn";
    private static final int PICK_KEY = 1;
    private LinearLayout list;
    private TextView net;
    private View openTailscale;
    /** The host being edited while a key is imported for it, and its place (null: a new one). */
    private Host draft;
    private Integer draftIndex;

    @Override
    protected void onCreate(Bundle state) {
        super.onCreate(state);
        if (coversOwnTask()) {
            finish();
            return;
        }
        Native.load();
        if (state != null && state.getString("draft") != null) {
            draft = Host.fromIntent(new Intent().putExtra("host", state.getString("draft")));
            draftIndex = state.containsKey("draftIndex") ? state.getInt("draftIndex") : null;
        }
        // No other app's window over this one: a tap meant for it must not connect or delete.
        getWindow().setHideOverlayWindows(true);
        LinearLayout root = Ui.column(this);
        Ui.pad(root, 16);
        LinearLayout status = Ui.row(this);
        net = Ui.text(this, "", 14);
        status.addView(net, Ui.weighted());
        openTailscale = Ui.button(this, getString(R.string.open_tailscale), v -> {
            Intent i = getPackageManager().getLaunchIntentForPackage(TAILSCALE);
            if (i != null) startActivity(i);
            else Ui.alert(this, getString(R.string.tailscale), getString(R.string.tailscale_missing));
        });
        status.addView(openTailscale);
        root.addView(status, Ui.wide());
        list = Ui.column(this);
        root.addView(list, Ui.wide());
        LinearLayout buttons = Ui.row(this);
        buttons.addView(Ui.button(this, getString(R.string.add_host), v -> edit(null, null)), Ui.weighted());
        buttons.addView(Ui.button(this, getString(R.string.add_by_qr), v -> startActivity(new Intent(this, KeysActivity.class).putExtra("scan", true))), Ui.weighted());
        buttons.addView(Ui.button(this, getString(R.string.keys), v -> startActivity(new Intent(this, KeysActivity.class))), Ui.weighted());
        root.addView(buttons, Ui.wide());
        ScrollView scroll = new ScrollView(this);
        scroll.setFitsSystemWindows(true);
        scroll.addView(root);
        setContentView(scroll);
    }

    @Override
    protected void onResume() {
        super.onResume();
        refresh();
    }

    /** This device's Tailscale IPv4 address, or null. Carriers hand out 100.64.0.0/10 too, so the
     *  interface must also hold an address of Tailscale's own IPv6 range. */
    static String tailscaleAddress() {
        try {
            for (NetworkInterface ni : Collections.list(NetworkInterface.getNetworkInterfaces())) {
                if (!ni.isUp()) continue;
                String v4 = null;
                boolean tailscale = false;
                for (InetAddress a : Collections.list(ni.getInetAddresses())) {
                    byte[] b = a.getAddress();
                    if (a instanceof Inet6Address && (b[0] & 0xff) == 0xfd && (b[1] & 0xff) == 0x7a && (b[2] & 0xff) == 0x11
                            && (b[3] & 0xff) == 0x5c && (b[4] & 0xff) == 0xa1 && (b[5] & 0xff) == 0xe0) tailscale = true;
                    if (a instanceof Inet4Address && (b[0] & 0xff) == 100 && (b[1] & 0xc0) == 64) v4 = a.getHostAddress();
                }
                if (tailscale && v4 != null) return v4;
            }
        } catch (Exception e) {
            // Unknown: reported as off.
        }
        return null;
    }

    /**
     * The launcher put this screen over what was already open, a session for one: it brings the
     * app back as it was only if the app was first opened from there, not from the installer.
     */
    private boolean coversOwnTask() {
        if (isTaskRoot() || !getIntent().hasCategory(Intent.CATEGORY_LAUNCHER)) return false;
        for (ActivityManager.AppTask t : getSystemService(ActivityManager.class).getAppTasks()) {
            if (t.getTaskInfo().taskId == getTaskId()) return true;
        }
        return false;
    }

    private void refresh() {
        String ts = tailscaleAddress();
        net.setText(ts != null ? getString(R.string.tailscale_on, ts) : getString(R.string.tailscale_off));
        openTailscale.setVisibility(ts != null ? View.GONE : View.VISIBLE);
        list.removeAllViews();
        List<Host> hosts = Host.load(this);
        if (hosts.isEmpty()) {
            TextView t = Ui.text(this, getString(R.string.no_hosts), 15);
            Ui.pad(t, 12);
            list.addView(t);
        }
        for (int i = 0; i < hosts.size(); i++) {
            final int index = i;
            Host h = hosts.get(i);
            LinearLayout text = Ui.column(this);
            text.addView(Ui.title(this, h.title()));
            String detail = h.name.isEmpty() ? "" : h.address + "  ";
            String fp = getString(R.string.key_fp, h.key.isEmpty() ? "-" : KeyVault.fingerprint(h.key));
            detail += h.key.isEmpty() || present(h.key) ? fp : getString(R.string.key_missing, fp);
            text.addView(Ui.text(this, detail, 13));
            LinearLayout item = Ui.row(this);
            Ui.pad(item, 12);
            item.addView(text, Ui.weighted());
            Button more = Ui.button(this, "⋮", v -> menu(v, index));
            more.setContentDescription(getString(R.string.more));
            more.setBackgroundColor(android.graphics.Color.TRANSPARENT);
            more.setMinWidth(0);
            more.setMinimumWidth(Ui.dp(this, 48));
            item.addView(more);
            item.setBackgroundResource(android.R.drawable.list_selector_background);
            item.setOnClickListener(v -> connect(index));
            item.setOnLongClickListener(v -> {
                menu(v, index);
                return true;
            });
            list.addView(item, Ui.wide());
        }
    }

    /** Edit, duplicate or delete saved host {@code index}. */
    private void menu(View anchor, int index) {
        PopupMenu m = new PopupMenu(this, anchor);
        m.getMenu().add(0, 1, 0, R.string.edit);
        m.getMenu().add(0, 2, 1, R.string.duplicate);
        m.getMenu().add(0, 3, 2, R.string.delete);
        m.setOnMenuItemClickListener(mi -> {
            List<Host> all = Host.load(this);
            if (index >= all.size()) return true;
            Host h = all.get(index);
            if (mi.getItemId() == 1) {
                edit(index, null);
            } else if (mi.getItemId() == 2) {
                // The same PC with other settings (view only, say): edited right away, saved as a new host.
                try {
                    Host copy = Host.fromJson(h.toJson());
                    copy.name = getString(R.string.copy_of, h.title());
                    edit(null, copy);
                } catch (org.json.JSONException e) {
                    Ui.alert(this, h.title(), Ui.why(e));
                }
            } else {
                new AlertDialog.Builder(this)
                        .setMessage(getString(R.string.delete_host, h.title()))
                        .setNegativeButton(android.R.string.cancel, null)
                        .setPositiveButton(R.string.delete, (d, w) -> {
                            List<Host> now = Host.load(this);
                            if (index < now.size()) now.remove(index);
                            Host.save(this, now);
                            refresh();
                        })
                        .show();
            }
            return true;
        });
        m.show();
    }

    /** Connects to saved host {@code index}, which moves to the top of the list. */
    private void connect(int index) {
        List<Host> hosts = Host.load(this);
        if (index >= hosts.size()) return;
        Host h = hosts.get(index);
        if (h.key.isEmpty()) {
            Ui.alert(this, h.title(), getString(R.string.choose_key_first));
            return;
        }
        if (index > 0) {
            hosts.remove(index);
            hosts.add(0, h);
            Host.save(this, hosts);
            // Shown in the new order at once: the rows' indices are the saved ones (this list may
            // stay in view, next to the session in split screen).
            refresh();
        }
        Intent i = new Intent(this, SessionActivity.class);
        h.toIntent(i);
        startActivity(i);
    }

    private static int indexOf(int[] values, int v) {
        for (int i = 0; i < values.length; i++) if (values[i] == v) return i;
        return 0;
    }

    /**
     * Adds a host ({@code index} null) or edits saved host {@code index}; the form shows
     * {@code shown} if given (a copy, or the form as it was before a key was imported).
     */
    private void edit(Integer index, Host shown) {
        List<Host> hosts = Host.load(this);
        if (index != null && index >= hosts.size()) return;
        Host h = shown != null ? shown : index == null ? new Host() : hosts.get(index);
        LinearLayout form = Ui.column(this);
        Ui.pad(form, 16);
        EditText address = new EditText(this);
        address.setHint(R.string.address_hint);
        address.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_VARIATION_URI | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        address.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        address.setText(h.address);
        EditText name = new EditText(this);
        name.setHint(R.string.name_hint);
        name.setInputType(InputType.TYPE_CLASS_TEXT | InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS);
        name.setImportantForAutofill(View.IMPORTANT_FOR_AUTOFILL_NO);
        name.setText(h.name);
        form.addView(address, Ui.wide());
        form.addView(name, Ui.wide());

        List<String> aliases = new ArrayList<>();
        try {
            aliases = KeyVault.aliases();
        } catch (Exception e) {
            // Shown as no keys.
        }
        // A key the host was set to use and that is gone stays chosen (shown as missing): saving
        // other settings must not quietly switch the host to another key.
        if (!h.key.isEmpty() && !aliases.contains(h.key)) aliases.add(0, h.key);
        List<String> labels = new ArrayList<>();
        for (String a : aliases) {
            String fp = getString(R.string.key_fp, KeyVault.fingerprint(a));
            labels.add(a.equals(h.key) && !present(a) ? getString(R.string.key_missing, fp) : fp);
        }
        if (aliases.isEmpty()) labels.add(getString(R.string.no_keys_short));
        Spinner key = new Spinner(this);
        key.setAdapter(new ArrayAdapter<>(this, android.R.layout.simple_spinner_dropdown_item, labels));
        key.setSelection(Math.max(0, aliases.indexOf(h.key)));
        form.addView(Ui.text(this, getString(R.string.key), 13));
        LinearLayout keyRow = Ui.row(this);
        keyRow.addView(key, Ui.weighted());
        Button importKey = Ui.button(this, getString(R.string.import_key), null);
        keyRow.addView(importKey);
        form.addView(keyRow, Ui.wide());

        final int[] qualityValues = {255, 0, 1, 2};
        Spinner quality = new Spinner(this);
        quality.setAdapter(new ArrayAdapter<>(this, android.R.layout.simple_spinner_dropdown_item,
                new String[] {getString(R.string.quality_host), getString(R.string.quality_lossless), getString(R.string.quality_balanced), getString(R.string.quality_low)}));
        quality.setSelection(indexOf(qualityValues, h.quality));
        form.addView(Ui.text(this, getString(R.string.quality), 13));
        form.addView(quality, Ui.wide());
        Spinner scale = new Spinner(this);
        scale.setAdapter(new ArrayAdapter<>(this, android.R.layout.simple_spinner_dropdown_item, new String[] {"100%", "1/2", "1/3", "1/4"}));
        scale.setSelection(Math.max(0, Math.min(3, h.downscale - 1)));
        form.addView(Ui.text(this, getString(R.string.scale), 13));
        form.addView(scale, Ui.wide());

        CheckBox trackpad = check(form, R.string.trackpad_mode, h.trackpad);
        CheckBox viewOnly = check(form, R.string.view_only, h.viewOnly);
        CheckBox clipboard = check(form, R.string.share_clipboard, h.clipboard);
        CheckBox audio = check(form, R.string.play_sound, h.audio);
        CheckBox privacy = check(form, R.string.privacy_mode, h.privacy);

        ScrollView scroll = new ScrollView(this);
        scroll.addView(form);
        final List<String> keys = aliases;
        // The form's values into `h`.
        Runnable read = () -> {
            h.address = address.getText().toString().replaceAll("\\s+", "");
            h.name = name.getText().toString().replaceAll("[\\r\\n]+", " ").trim();
            h.key = keys.isEmpty() ? "" : keys.get(key.getSelectedItemPosition());
            h.quality = qualityValues[quality.getSelectedItemPosition()];
            h.downscale = scale.getSelectedItemPosition() + 1;
            h.trackpad = trackpad.isChecked();
            h.viewOnly = viewOnly.isChecked();
            h.clipboard = clipboard.isChecked();
            h.audio = audio.isChecked();
            h.privacy = privacy.isChecked();
        };
        AlertDialog dialog = new AlertDialog.Builder(this)
                .setTitle(index == null ? R.string.add_host : R.string.edit)
                .setView(scroll)
                .setNegativeButton(android.R.string.cancel, null)
                .setPositiveButton(R.string.save, null)
                .create();
        // Smaller while a keyboard is open: the buttons stay in sight above it.
        dialog.getWindow().setSoftInputMode(WindowManager.LayoutParams.SOFT_INPUT_ADJUST_RESIZE);
        // What was entered is not lost to a tap beside the form, nor to a missing address.
        dialog.setCanceledOnTouchOutside(false);
        dialog.show();
        dialog.getButton(AlertDialog.BUTTON_POSITIVE).setOnClickListener(v -> {
            read.run();
            if (h.address.isEmpty()) {
                address.setError(getString(R.string.address_needed));
                address.requestFocus();
                return;
            }
            if (index == null) hosts.add(h);
            else hosts.set(index, h);
            Host.save(this, hosts);
            refresh();
            dialog.dismiss();
        });
        importKey.setOnClickListener(v -> {
            // Back to this form, with the key chosen, once one is stored.
            read.run();
            draft = h;
            draftIndex = index;
            dialog.dismiss();
            startActivityForResult(new Intent(this, KeysActivity.class).putExtra("pick", true), PICK_KEY);
        });
    }

    @Override
    protected void onSaveInstanceState(Bundle out) {
        super.onSaveInstanceState(out);
        // A host's settings left open to import a key: back to them even if this screen was
        // made anew meanwhile.
        if (draft == null) return;
        try {
            out.putString("draft", draft.toJson().toString());
            if (draftIndex != null) out.putInt("draftIndex", draftIndex);
        } catch (org.json.JSONException e) {
            // Lost then, as before.
        }
    }

    @Override
    protected void onActivityResult(int code, int result, Intent data) {
        if (code != PICK_KEY || draft == null) return;
        Host h = draft;
        draft = null;
        if (result == RESULT_OK && data != null && data.getStringExtra("alias") != null) {
            h.key = data.getStringExtra("alias");
            // A pairing code names its PC too.
            String address = data.getStringExtra("address");
            if (h.address.isEmpty() && address != null) h.address = address;
        }
        edit(draftIndex, h);
    }

    private CheckBox check(LinearLayout form, int label, boolean on) {
        CheckBox c = new CheckBox(this);
        c.setText(label);
        c.setChecked(on);
        form.addView(c, Ui.wide());
        return c;
    }

    @Override
    public boolean onCreateOptionsMenu(Menu menu) {
        menu.add(0, 1, 0, R.string.keys);
        menu.add(0, 2, 0, R.string.allow_capture).setCheckable(true).setChecked(Host.allowCapture(this));
        menu.add(0, 3, 0, R.string.log);
        menu.add(0, 4, 0, R.string.self_test);
        return true;
    }

    @Override
    public boolean onOptionsItemSelected(MenuItem item) {
        switch (item.getItemId()) {
            case 1:
                startActivity(new Intent(this, KeysActivity.class));
                return true;
            case 2:
                boolean on = !item.isChecked();
                item.setChecked(on);
                Host.setAllowCapture(this, on);
                if (on) Ui.alert(this, getString(R.string.allow_capture), getString(R.string.allow_capture_warning));
                return true;
            case 3:
                showText(getString(R.string.log), Ui.utf8(Native.log()));
                return true;
            case 4:
                new Thread(() -> {
                    String r;
                    try {
                        r = Ui.utf8(Native.selfTest());
                    } catch (RuntimeException e) {
                        r = Ui.why(e);
                    }
                    final String text = r;
                    runOnUiThread(() -> showText(getString(R.string.self_test), text));
                }).start();
                return true;
            default:
                return super.onOptionsItemSelected(item);
        }
    }

    /** Whether the Keystore holds key {@code alias}. */
    private static boolean present(String alias) {
        try {
            return KeyVault.aliases().contains(alias);
        } catch (Exception e) {
            return false;
        }
    }

    private void showText(String title, String text) {
        if (isFinishing() || isDestroyed()) return;
        TextView t = Ui.text(this, text.isEmpty() ? "-" : text, 12);
        t.setTypeface(android.graphics.Typeface.MONOSPACE);
        t.setTextIsSelectable(true);
        Ui.pad(t, 16);
        ScrollView s = new ScrollView(this);
        s.addView(t);
        new AlertDialog.Builder(this).setTitle(title).setView(s).setPositiveButton(android.R.string.ok, null).show();
    }
}
