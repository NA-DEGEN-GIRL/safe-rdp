package io.github.na_degen_girl.saferdp;

import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import java.util.ArrayList;
import java.util.List;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** A saved host and how to connect to it. Kept in the app's private preferences (never backed up). */
final class Host {
    String name = "";
    /** MagicDNS name or Tailscale address, optionally with :port. */
    String address = "";
    /** The Keystore alias of the key to use. */
    String key = "";
    boolean viewOnly;
    boolean clipboard;
    boolean audio;
    boolean privacy;
    /** proto.rs QUALITY_*, or 255 for the host's choice. */
    int quality = 255;
    /** 1 = full resolution, 2..4 = 1/n. */
    int downscale = 1;
    /** proto.rs: the number of a monitor, 255 for all of them, 254 for the host's choice. */
    int monitor = 254;
    boolean trackpad = true;

    String title() {
        return name.isEmpty() ? address : name;
    }

    JSONObject toJson() throws JSONException {
        return new JSONObject()
                .put("name", name).put("address", address).put("key", key)
                .put("viewOnly", viewOnly).put("clipboard", clipboard).put("audio", audio).put("privacy", privacy)
                .put("quality", quality).put("downscale", downscale).put("monitor", monitor).put("trackpad", trackpad);
    }

    static Host fromJson(JSONObject o) {
        Host h = new Host();
        h.name = o.optString("name");
        h.address = o.optString("address");
        h.key = o.optString("key");
        h.viewOnly = o.optBoolean("viewOnly");
        h.clipboard = o.optBoolean("clipboard");
        h.audio = o.optBoolean("audio");
        h.privacy = o.optBoolean("privacy");
        h.quality = o.optInt("quality", 255);
        h.downscale = o.optInt("downscale", 1);
        h.monitor = o.optInt("monitor", 254);
        h.trackpad = o.optBoolean("trackpad", true);
        return h;
    }

    void toIntent(Intent i) {
        try {
            i.putExtra("host", toJson().toString());
        } catch (JSONException e) {
            throw new IllegalStateException(e);
        }
    }

    static Host fromIntent(Intent i) {
        try {
            return fromJson(new JSONObject(i.getStringExtra("host")));
        } catch (JSONException | NullPointerException e) {
            return null;
        }
    }

    private static SharedPreferences prefs(Context c) {
        return c.getSharedPreferences("hosts", Context.MODE_PRIVATE);
    }

    static List<Host> load(Context c) {
        List<Host> out = new ArrayList<>();
        try {
            JSONArray a = new JSONArray(prefs(c).getString("list", "[]"));
            for (int i = 0; i < a.length(); i++) out.add(fromJson(a.getJSONObject(i)));
        } catch (JSONException e) {
            // A damaged list is started afresh.
        }
        return out;
    }

    static void save(Context c, List<Host> hosts) {
        JSONArray a = new JSONArray();
        try {
            for (Host h : hosts) a.put(h.toJson());
        } catch (JSONException e) {
            throw new IllegalStateException(e);
        }
        prefs(c).edit().putString("list", a.toString()).apply();
    }

    /** Keeps what was chosen during a session with this host, for the next one. */
    void remember(Context c) {
        List<Host> hosts = load(c);
        for (Host h : hosts) {
            if (h.name.equals(name) && h.address.equals(address) && h.key.equals(key) && h.viewOnly == viewOnly) {
                h.audio = audio;
                h.quality = quality;
                h.downscale = downscale;
                h.monitor = monitor;
                h.trackpad = trackpad;
            }
        }
        save(c, hosts);
    }

    /**
     * A PC from a pairing QR code with the key just stored as {@code alias}: the hosts saved for its
     * address (a duplicate with other settings too) get that key, else the PC is added first in
     * the list. True if it was added.
     */
    static boolean pair(Context c, String alias, String address) {
        List<Host> hosts = load(c);
        boolean known = false;
        for (Host h : hosts) {
            if (h.address.equalsIgnoreCase(address)) {
                h.key = alias;
                known = true;
            }
        }
        if (known) {
            save(c, hosts);
            return false;
        }
        Host h = new Host();
        h.address = address;
        h.key = alias;
        // A MagicDNS name's first label names the PC; an address stays the title as it is.
        int dot = address.indexOf('.');
        if (dot > 0 && !Character.isDigit(address.charAt(0)) && !address.startsWith("[")) h.name = address.substring(0, dot);
        hosts.add(0, h);
        save(c, hosts);
        return true;
    }

    /** App-wide settings. */
    static boolean allowCapture(Context c) {
        return prefs(c).getBoolean("allowCapture", false);
    }

    static void setAllowCapture(Context c, boolean on) {
        prefs(c).edit().putBoolean("allowCapture", on).apply();
    }

    /** Where the session's bar handle sits along the top: 0 left, 1 right. */
    static float handlePosition(Context c) {
        return prefs(c).getFloat("handle", 0.5f);
    }

    static void setHandlePosition(Context c, float at) {
        prefs(c).edit().putFloat("handle", Math.max(0f, Math.min(1f, at))).apply();
    }

    /** The app's keyboard split in two halves on a wide screen. */
    static boolean splitKeyboard(Context c) {
        return prefs(c).getBoolean("splitKeyboard", false);
    }

    static void setSplitKeyboard(Context c, boolean on) {
        prefs(c).edit().putBoolean("splitKeyboard", on).apply();
    }

    /** The keyboard used last was the phone's own, not the app's. */
    static boolean phoneKeyboardLast(Context c) {
        return prefs(c).getBoolean("phoneKeyboardLast", false);
    }

    static void setPhoneKeyboardLast(Context c, boolean on) {
        prefs(c).edit().putBoolean("phoneKeyboardLast", on).apply();
    }

    /** The user has read what using the phone's own keyboard means. */
    static boolean phoneKeyboardNoticed(Context c) {
        return prefs(c).getBoolean("phoneKeyboardNoticed", false);
    }

    static void setPhoneKeyboardNoticed(Context c) {
        prefs(c).edit().putBoolean("phoneKeyboardNoticed", true).apply();
    }
}
