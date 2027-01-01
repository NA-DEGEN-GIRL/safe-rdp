# safe-rdp

<p align="center"><img src="assets/icon.svg" width="112" alt="safe-rdp icon"></p>

English | [한국어](README.ko.md)

A small, auditable remote desktop for your own devices on a Tailscale network. **Windows and Linux** work as host and as
viewer, a **Mac** too, and an **Android** app connects from a phone or tablet.

## Highlights

**Leaves nothing behind**
- Screen data is **never written to disk**: no bitmap cache like stock RDP's ([below](#why--the-bitmap-cache-in-stock-rdp)),
  frame buffers locked in RAM (kept out of swap) and wiped on exit
- The viewer window is kept out of screenshots, recordings and screen sharing (Windows, Mac and Android viewers)
- A *privacy screen* blacks out the host's monitor and blocks its local keyboard and mouse while you work on it (Windows and Mac hosts)

**Secure even if the network is not**
- Its own authentication and encryption on top of Tailscale's WireGuard: a 256-bit random key, a fresh ECDH key per session
  (forward secrecy) and AES-256-GCM. Another device on the tailnet, an ACL mistake or a hijacked Tailscale account still does not
  get in without the key
- Listens on the Tailscale interface only; before authentication it reads a single fixed-length 101-byte message
- Keys stay in the system's protected storage (Windows DPAPI; on Android the hardware-backed Keystore, never readable by the app)
  and are never sent as a file, under whatever name
- Everything a peer sends is validated and decoded in memory-safe Rust, fuzz-tested with malformed input; even a malicious host
  cannot push files you did not ask for or turn on your sound

**Small enough to read**
- **A single Rust executable with no third-party crates.** On Windows only `windows-sys` (Microsoft's official Win32 bindings),
  with the C runtime linked in, so no Visual C++ redistributable is needed; on Linux only the standard library plus the system
  OpenSSL (libcrypto), loaded with `dlopen` at run time (it does not link libX11/xcb either; it speaks the X11 protocol directly)
- Cryptography comes from the OS only (Windows CNG, Linux OpenSSL 3, macOS CommonCrypto and Security). The only hand-written crypto code is HKDF and the key
  fingerprint (a few HMAC calls)

**Everything for daily use**
- Sharp text, light on bandwidth: text and UI stay lossless, only photo-like areas are compressed, and they are made exact once they
  stop changing. What only moved (a scrolled page, a dragged window) is not sent again. One monitor or all of them, scaling for
  slow links
- Quick to react: up to 60 frames a second while you use it, on mobile networks and other long links too, and a file on its way
  holds up neither your input nor the picture, even when the link or the disk it goes to is slow
- Clipboard text, files in both directions (checked by SHA-256, never overwriting anything, marked as downloaded on Windows) and
  the host's sound
- Notices within seconds that a link has died (another Wi-Fi, a laptop that slept) and reconnects by itself; in Windows service
  mode it also reaches the sign-in screen, the lock screen and UAC prompts
- Easy to set up: the Windows launcher lists your Tailscale devices to double-click, and a phone is paired by scanning one QR code

## Why — the bitmap cache in stock RDP

By default `mstsc.exe` turns on *persistent bitmap caching* and saves tiles of the remote screen to
`%LOCALAPPDATA%\Microsoft\Terminal Server Client\Cache\` (`bcache*.bmc`, `Cache*.bin`).
These files outlive the session, and public forensic tools can rebuild pieces of the remote screen from them.
safe-rdp is designed not to leave persistent data like this behind.

## Quick start (Windows, GUI)

1. Build: `cargo build --release` in the repository folder (with your own `RUSTFLAGS`, keep `-C target-feature=+crt-static`), then copy
   `target\release\safe-rdp.exe` to both PCs, into a folder only you or administrators can write and nothing is downloaded into:
   not Downloads or a shared folder, and not `Downloads\safe-rdp`, where received files go (run from there, safe-rdp refuses to
   receive files)
2. Double-click `safe-rdp.exe` to open the launcher window (same as `safe-rdp gui`)
3. **Key** tab: on one PC, *Create new key* → *Copy*; on the other PC, paste it under *Import* on the Key tab
   (the copied key is kept out of clipboard history and cloud sync, or not copied at all if Windows will not keep it out, and is
   cleared automatically after 60 seconds, retried every second while another program holds the clipboard).
   Replacing or removing the key there restarts (or stops) sharing from the launcher and disconnects anyone connected;
   while it is sharing, a key changed in a terminal (`keygen --force`, `key import`, `key forget`) is picked up within about 2 seconds.
   For the Android app, *Show QR code* on the same tab shows the key as a QR code (kept out of screenshots and screen sharing,
   closed after a minute); with this PC's Tailscale name in it, one scan in the app (*Add by QR*) stores the key and adds the PC
   as a host
4. Remote PC: on the **Share this PC** tab, click *Start sharing*. Choose the features to allow (control, clipboard, files, sound, privacy screen;
   only control starts ticked). If your tailnet has access rules (ACLs), they must let the viewing devices reach this PC on TCP 47300.
   With the background service installed (see Service mode) the PC is shared already: skip this step, the two cannot use the
   port at once
5. Local PC: on the **Connect** tab, double-click the remote PC in the list of Tailscale devices. *Share clipboard* and *Play sound* are
   opt-in there, as on the command line (settings saved by earlier versions have both turned off once); *Quality* starts at *Default*,
   the host's choice. Each host comes back as it was left: the options ticked here, what was chosen on the viewer's bar (quality,
   scale, monitor, full screen) and where its window was. This is kept in small text files in `%APPDATA%\safe-rdp`, with
   nothing of what a host showed; press Delete in the open list of recent hosts to forget one. A host that is open already comes
   to the front instead of being connected a second time. When a connection fails, the launcher says what to do about it; if the
   keys differ, compare the fingerprints on the *Key* tab of both PCs

The **connection bar** at the top of the viewer window switches monitor, quality and scale, and handles the clipboard, sending/getting files,
sound, the privacy screen, full screen and disconnecting. In full screen it slides in when the pointer rests at the top center of the
screen, and minimises the window as well. `Ctrl+Alt+Home` opens everything on it as a menu, for the keyboard. Its scale menu also
chooses between *Fit to window* and *Actual size (1:1)*, where the picture scrolls as the pointer nears an edge.
Buttons for features the host does not allow are hidden, and what you ticked but the host refuses is told once connected.

A dropped connection is re-established automatically (after 1, 2, then every 4 seconds, giving up after 5 minutes; it stops at once
if the key is wrong). Meanwhile the window stays with the last picture, says what happened and has a *Try now* button; closing it
gives up. A PC that wakes from sleep tries at once. A session that is over for good offers *Reconnect* there. A host that falls
silent without the connection dropping is told to you after 6 seconds, and taken for gone after 15.
An automatic reconnect takes back only its own session: if another viewer is connected by then, the host turns it away
("another viewer is using this host") and the viewer stops, offering to take the session back (unless the connection dropped before
the host had answered a single ping, so it may never have learned which viewer this is: then it keeps trying for the 5 minutes).
Connecting by hand still replaces whoever is connected.
This needs a viewer and a host of this version: with an older one on either end, an automatic reconnect replaces whoever
is connected, as before.

## Quick start (command line, Windows and Linux)

```bash
safe-rdp keygen                # create a key (printed once, stored for this account only)
safe-rdp key import            # on the other PC: paste at the prompt (never taken as a command-line argument;
                               # Ctrl+C there turns terminal echo back on). On Windows this and `key qr` need a
                               # real console (Windows Terminal, PowerShell, cmd): in Git Bash's own window the
                               # paste could not be hidden nor the code cleared, so they refuse to run there
safe-rdp host                  # remote PC: binds only to this PC's Tailscale IP (waits for Tailscale, and follows
                               # it when it is restarted or gives the PC another address)
safe-rdp devices               # list tailnet devices
safe-rdp connect remote-pc     # MagicDNS name, Tailscale IP or host:port
```

| Shortcut (viewer) | Action |
|---|---|
| `Ctrl+Alt+Enter` | Toggle full screen |
| `Ctrl+Alt+End` | Send Ctrl+Alt+Del to the remote (Windows service mode + `--enable-sas`) |
| `Ctrl+Alt+1`…`9` / `Ctrl+Alt+0` | Show monitor n / all monitors (a host with that many; otherwise the keys go to the remote) |
| `Ctrl+Alt+Home` | Windows viewer: the connection bar as a menu |
| `Ctrl+Alt+P` | Linux viewer: get the files copied on the host (accepted for 30 s after asking) |
| `Ctrl+Alt+S` / `Q` / `B` | Linux viewer: sound on/off, next quality, privacy screen on/off |

These take Ctrl+Alt alone: with Shift or Win (Super) held too, the keys go to the remote. With several monitors on the host,
Ctrl+Alt+0…9 cannot be typed to it on a keyboard layout where Ctrl+Alt stands for AltGr.

In windowed mode the Win key, Alt+Tab, Alt+Esc and Ctrl+Esc stay local (the same as mstsc's default), together with the
Ctrl/Alt/Shift held for them, so Ctrl+Shift+Esc, Alt+Shift+Tab and Ctrl+Win+arrow keys work locally too (a Windows remote does
not see them as a lone Alt or Win press); in full screen every key goes to the remote while the viewer has the focus (when another
window takes it, the Linux viewer lets go of the keyboard until it is focused again; under a window manager, the pointer merely
resting on it does not count as focus). The Korean Han/Eng and Hanja keys are passed through to the remote IME, and AltGr is passed
as Right Alt, so the remote's keyboard layout decides what it types. Text that a program on the viewer PC types as Unicode
characters (some password managers' auto-type, the emoji panel, the touch keyboard) goes from the Windows viewer as text, and the
host types it as it is, whatever its layout; for a host of an earlier version the viewer says that it cannot. The Linux and Mac
viewers send key presses only: use the clipboard for such text there.

## Linux

Requirements: the OpenSSL 3 runtime (`libssl3`, installed by default on Ubuntu/Debian/Fedora); for the host, X11 (XTEST, XFIXES,
and MIT-SHM and DAMAGE if available); for sound, PipeWire's `pw-record`/`pw-play`. Supported: 64-bit x86_64, aarch64 (e.g. Raspberry Pi OS 64-bit) and riscv64, with glibc,
or with musl as a dynamically linked build (`-C target-feature=-crt-static`) using the system's libcrypto: a static musl build,
Rust's default there, cannot load libcrypto. Builds for other architectures (32-bit ARM and x86, x32, powerpc, mips, s390x,
loongarch) stop with a compile error until their system constants have been checked.

- **Linux with a desktop**: run `safe-rdp host` in an X11 session. A Wayland session (Ubuntu's default GNOME) only lets it capture and
  control Xwayland windows, so pick "Ubuntu on Xorg" on the login screen or use a virtual display (below).
- **Server (no monitor)**: create a virtual display and share the program running inside it.

  ```bash
  safe-rdp host --virtual 1920x1080                      # default: a terminal that fills the screen
  safe-rdp host --virtual 1600x900 --session "xterm"     # a program of your choice
  ```

  Xvfb is started with TCP disabled and a random cookie, which Xvfb and the host read from an in-memory file without a name
  (handed to Xvfb as a file descriptor), so nothing done to a file path (a tmp cleaner, another user re-creating a directory) can
  remove or replace it; start-up fails if Xvfb lets a client in without the cookie. Programs in the session get a 0600 copy in a
  0700 directory under `$XDG_RUNTIME_DIR` (if it is an absolute path, the user's own and private), otherwise under the temporary
  directory (which must not be a symbolic link, must be owned by root or the user, and must be sticky if others can write to it),
  where the host keeps it locked against tmp cleaners while it runs. When the host ends (Ctrl+C, SIGTERM or an abnormal exit) Xvfb and the session end with it.
  Conversely, when the session program ends (`exit` in the terminal) the host stops too. So do not start the `--session`
  command in the background; keep it running in the foreground (`exec program`).
  To keep other users on the same server from hijacking the virtual display, every connection checks with `SO_PEERCRED`
  that the X server is the Xvfb process we started, and the owner of `/tmp/.X11-unix` is checked as well.
- **What the host reads**: with DAMAGE the X server says where something was drawn, and only that is read; a still screen costs
  nothing. Some graphics drivers do not report everything: the host notices, says so in its log and reads the whole screen each
  time, as it does without DAMAGE.
- **Viewer**: `safe-rdp connect` opens an X11 window (there is no connection bar; use the shortcuts above and the command-line
  options). A dropped connection is re-established as in the Windows viewer (the title and a line in the window say so meanwhile).
  In full screen every key goes to the remote on GNOME's Wayland desktop too, Super and Alt+Tab included; Super+Escape gives the
  desktop its shortcuts back.
  Files dropped on the window from a file manager are sent to the host once you press Enter in it (Esc cancels; the question
  goes after a minute), at most 1000 a drop, and not in a view-only session: any program on the X display can fake a drop, but
  not a key press. X11 cannot keep its window out of screenshots or recordings (it warns at start).
- The key is stored in `~/.config/safe-rdp/key` (directory 0700, file 0600; a relative `$XDG_CONFIG_HOME` is ignored). A key
  file that is a symbolic link, belongs to another user or can be read by others is refused, and so is saving into a folder
  others can write to. `key forget` overwrites the file in place before deleting it. There is no OS encryption like Windows
  DPAPI, so disk encryption is recommended.

Linux hosts have no privacy screen and no Ctrl+Alt+Del. *Get copied files* takes the files copied in a file manager on the shared
X display.

## macOS

A Mac with Apple silicon can be a host and a viewer (macOS 13 or later; tested on macOS 27.3). Build it on the Mac (the Xcode
command line tools and Rust are needed); as a host, run it as a LaunchAgent so that it starts with your login:

```bash
cargo build --release
install -m 755 target/release/safe-rdp ~/.local/bin/safe-rdp
codesign -s - -f -i io.github.na-degen-girl.safe-rdp ~/.local/bin/safe-rdp
~/.local/bin/safe-rdp key import          # the key your viewers use
```

`~/Library/LaunchAgents/io.github.na-degen-girl.safe-rdp.plist` (replace `USER`), then
`launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/io.github.na-degen-girl.safe-rdp.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>io.github.na-degen-girl.safe-rdp</string>
    <key>ProgramArguments</key>
    <array><string>/Users/USER/.local/bin/safe-rdp</string><string>host</string><string>--clipboard</string><string>--files</string>
           <string>--audio</string><string>--privacy</string></array>
    <key>RunAtLoad</key><true/>
    <key>KeepAlive</key><true/>
    <key>ThrottleInterval</key><integer>10</integer>
    <key>ProcessType</key><string>Interactive</string>
    <key>StandardErrorPath</key><string>/Users/USER/Library/Logs/safe-rdp.log</string>
</dict>
</plist>
```

It runs in your login session, not before it: the Mac must be signed in (unlike the Windows service, it cannot show the login
window). It can be installed and updated over SSH, but two permissions must be granted once at the Mac, in System Settings >
Privacy & Security, and the host restarted after that (`launchctl kickstart -k gui/$(id -u)/io.github.na-degen-girl.safe-rdp`):

- **Screen & System Audio Recording**: the host asks for it when it starts.
- **Accessibility** for input; from macOS 27.3 this is **System & App Protection Override** instead, where the program has to be
  added with `+` (⌘⇧G and the path) and given *Override System Protections*. That lets it control the whole Mac, which a
  remote desktop needs; give it to nothing else. The log says which of the two is still missing.

macOS ties both to the program's signature. The ad-hoc signature above changes with every build, so after an update they have
to be switched off and on again. Signed with a certificate of your own instead (`codesign -s "<name>"`; a self-signed one made
for code signing will do), the signature names that certificate and the permissions stay. Keep that certificate's private key
off the Mac, or any program running as you there could sign itself into the same permissions: import it into a throwaway
keychain for the one `codesign` call and delete it afterwards.

As a host it offers:

- **Screen**: one display at its full resolution through ScreenCaptureKit (all displays at once only when there is one), and the
  pointer's shape (the standard cursors). A display that sleeps is woken for a viewer and kept awake while one is connected. A Mac
  that is itself asleep cannot be reached: keep it from sleeping by itself in System Settings (Energy; on a MacBook, Battery).
- **Input**: keys by position (Ctrl, Alt and Win are Control, Option and Command; Han/Eng is Control+Space, macOS's shortcut for the
  previous input source), shortcuts such as Control+Left and Caps Lock included; double clicks; the wheel, a notch of which scrolls
  about as far as on Windows, and the finer steps of a touchpad or a phone; and typed text, as from the Android app's phone keyboard
  (typed as it is, whatever the input source). Copy and paste also have the keys of other systems: Ctrl+V, Ctrl+Shift+V and
  Shift+Insert are Command+V, Ctrl+Shift+C and Ctrl+Insert are Command+C. Ctrl+C stays Control+C, which interrupts a program in
  Terminal, and Right Ctrl+V is Control+V. Insert alone does nothing: it is the Mac's Help key, after which an app takes no keys
  until a click.
- **Sound** (`--audio`, macOS 13 on) and the **clipboard**: text marked concealed or transient by a password manager is never
  shared, and text from the viewer is not passed on to your other Apple devices by Universal Clipboard.
- **Files**: received ones get the quarantine attribute, so Gatekeeper checks a program before it first runs. *Get copied files*
  takes the files copied in Finder that are on the Mac's own volumes; macOS may ask once, at the Mac, whether safe-rdp may read the
  Desktop, Documents or Downloads folder.
- **Privacy screen** (`--privacy`): a black window over every screen, left out of the capture, while an event tap drops all input but
  the host's own. A display connected meanwhile is covered a moment later. The pointer stays visible under it; the Mac's power button
  (Touch ID) still locks it.

As a viewer, `safe-rdp connect <host>` opens a window that Core Animation scales on the GPU. Keys go by position, with
Command as Ctrl, so Command+C, V and Z copy, paste and undo there; Control is Win, Option Alt, and Right Command the Han/Eng key.
The hotkeys are those of the Linux viewer with Command+Option for Ctrl+Alt (Command+Option+Enter full screen, +S sound,
+Q quality, +B privacy, +P get the host's copied files, +1..9 and 0 monitors, +End Ctrl+Alt+Del); files dropped on the window go
once Return is pressed in it. The window is kept out of screenshots and recordings that go through the window server's sharing
(`--allow-capture` lets them see it).

The key is stored in `~/.config/safe-rdp/key` as on Linux; the process allows no debugger to attach and writes no core file.

## Android (viewer)

An Android 13+ app (arm64; x86_64 for emulators) to view and control a host from a phone or tablet over Tailscale. The
session runs on the same Rust code as the desktop viewers (`android/native`, a library built from the shared modules); a thin
Java shell on the platform's APIs alone hosts the views, so the APK contains no third-party code. It is built without Gradle:

```powershell
android\build.ps1            # debug APK for arm64-v8a and x86_64: android\build\debug\safe-rdp.apk
android\build.ps1 -Release   # R8-optimised, signed with the keystore in $env:SAFERDP_KEYSTORE
```

(`android/build.sh` on Linux and macOS-like shells; needs the Android SDK with platform 36, the NDK, a JDK and the Rust targets
`aarch64-linux-android`, `x86_64-linux-android`.)

- **Tailscale**: the official Tailscale app must be connected. Hosts are added by MagicDNS name or Tailscale address, or by
  scanning a pairing QR code (**Add by QR**). The host connected to last comes first; ⋮ on a host edits, duplicates (the same PC
  with other settings) or deletes it. A host's settings can import a key on the spot.
- **Keys** live in the Android Keystore as HMAC keys that cannot be exported (in the TEE or StrongBox where the phone has one).
  The protocol only ever uses the pre-shared key as an HMAC key, so the handshake asks the Keystore for those HMACs and the key
  never returns to the app's memory. Import it with **Import from clipboard** (the clipboard is cleared afterwards; the key never
  passes through a keyboard app) or **Scan QR code** after *Show QR code* in the Windows launcher's Key tab or `safe-rdp key qr`
  on the other machine (the code is cleared from the terminal and its scrollback when you press any key, Ctrl+C included). A code
  that also names the PC (the launcher's, when Tailscale knows this PC's name, or `key qr --address <host[:port]|auto>`) adds it
  as a host, or gives the host already saved for it the new key; only that address, never the key, leaves the scanner screen.
  Optionally a key needs the screen unlock or a fingerprint before connecting (for 5 minutes, so reconnects do not ask again).
- **Crypto** comes from the platform's provider (Conscrypt), since the NDK has none; on-device self-test (menu → Self-test)
  checks it against the same NIST and cross-backend vectors as CNG and OpenSSL.
- **Screen**: OpenGL ES 3 with only changed regions uploaded; pinch to zoom, and turning or unfolding the phone keeps text at the
  size it had. Touch works as a trackpad (tap = click, long press or tap then touch again and drag = drag; a tap's button goes up
  0.18 s late for that) or as direct touch (long press = right click). In both, two fingers scroll, the page following them and
  rolling on when they let go, a two-finger tap is a right click and a three-finger tap a middle click. A stylus points where its
  tip is in either mode (hovering moves the pointer, the side button makes it a right click). A mouse and a hardware keyboard work
  as on a PC. Screenshots, recordings, casting and the recent-apps preview show black unless allowed in the menu.
- **Bar**: the ⋯ handle at the top opens it (and can be dragged sideways, out of the way of a title bar or tab; it stays there), the
  button beside it brings up the keyboard used last. Quality and scale show the setting in effect. Touch mode, quality, scale,
  monitor and sound are remembered for each host.
- **Keyboard**: the app's own PC keyboard (Esc, Tab, Ctrl/Alt/Win that stick, F-keys, arrows, 한/영, 한자) sends keys by
  position, so the host's layout and input method decide the characters, Hangul included; nothing typed goes through a
  keyboard app.
- **Phone keyboard**: the phone's own keyboard app instead (bar → *Phone keyboard*), for its layout, Hangul composition,
  swipe or voice. What it commits the host types as it is (Unicode; on Windows whatever its input method, on Linux keep that
  in English mode, as it still sees the characters); text still being composed shows on the phone only. Backspace, Enter
  and the arrows go as keys. The keyboard app is asked not to learn (incognito) and to offer no suggestions, but what you
  type does pass through it. Hosts before this version type only Latin letters, digits and symbols from it.
  A row above it has the keys such keyboards lack (Esc, Tab, Shift, Ctrl, Alt, Win, the arrows, Del); while Ctrl, Alt or Win is
  held there, a letter goes as its key, so Ctrl+C works.
  The picture can be moved up from behind the keyboard while it is shown. On a wide screen (600 dp: an unfolded phone, a
  tablet) *Split* on the Fn layer puts the letters in two halves at the sides, for two thumbs.
- **Lifecycle**: leaving the app pauses the session (the host stops sending frames). After 30 s away, and at once when the screen
  turns off, the connection is closed and nothing of the remote screen is kept, but the session waits, locked, and goes on when
  you come back (after the screen unlock, if its key asks for one). A foreground service runs for those 30 s, as Android (15 and
  later) otherwise freezes an app a few seconds after it is left and closes its connections (2 minutes while the file picker is
  open). Lost connections reconnect as in the Windows viewer; a tap on the message tries at once, and so does the network coming
  back.
- **Files** (a host that allows them, not view only): *Send files* picks them with the system's picker (no storage
  permission); *Get copied files* fetches the files copied on the host, accepted only within 30 s of asking, checked as the
  desktop viewers check them, received into the app's own storage and then saved in Downloads/safe-rdp under a name not taken yet.
  Keep the app open until large files have arrived: those on their way when the connection is closed (see above) are given up, and
  the app says which once you are back.

## Features

| Feature | Description |
|---|---|
| Quality | `Balanced` (the host's default unless it was started with `--quality`): only complex tiles such as photos and video are compressed lossily (JPEG-style, q80); text and UI stay lossless, and a lossy tile is resent losslessly once it has stayed unchanged for 0.3 s, even while other parts of the screen keep changing. `Low bandwidth`: q50, corrected after 1.5 s. `Lossless` (switching to it makes lossy tiles exact right away) |
| Scale | 100/50/33/25% (`--downscale`), for viewing a 4K host on a laptop or over a slow link |
| Monitor | Switch monitors during a session; `all` shows every monitor as one screen (DXGI, multiple GPUs included; beyond about 66 megapixels, two 8K screens, the host scales it down further). Rotated and HDR monitors are supported |
| Clipboard | Text; works only when both sides turn it on. Text from the remote is kept out of Win+V history and the cloud clipboard (and not put on the clipboard if Windows will not keep it out) |
| Files | Drop files on the viewer window or use *Send files* → `Downloads\safe-rdp` on the host. *Get copied files*: files copied (Ctrl+C) on the host in Explorer, Finder or a Linux file manager go to `Downloads\safe-rdp` on the viewer |
| Sound | The host's system sound (WASAPI loopback / PipeWire), IMA ADPCM at about 390 kbit/s, about 90–130 ms latency |
| Privacy screen | Blacks out the host monitor and blocks the host's local keyboard and mouse during remote use (Windows and Mac hosts) |

File transfer safeguards:
- Only a single file name is accepted, never a path. Names ending in `.` or a space, device names such as `CON` and `NUL`, and
  bidirectional characters (RLO etc.) that disguise the extension are rejected
- Files are received into a randomly named `.srdp-*.part` file (hidden by its leading dot on Linux; on Windows it is visible, but
  other programs cannot write to or delete it meanwhile) and given their real name only if the size and SHA-256 match. Nothing
  already there is ever replaced: not a file or folder, not a symbolic link that points nowhere, not another upload of the same
  name finishing at the same moment (`name (1).ext`)
- On Windows the *downloaded from the internet* mark (Mark of the Web) is attached as soon as receiving starts, so SmartScreen and
  Office Protected View apply. Transfers are refused on drives that cannot carry the mark (FAT/exFAT)
- The viewer accepts files only after you click *Get copied files* (at most 1000 per click; the request expires if the transfer
  stalls for more than 30 seconds, and you are told if files arrived after it expired). Copied files that
  are on the network are never sent (`\\server\...` or a mapped drive on a Windows host, a network volume on a Mac); a Windows host
  checks each file again once opened, so one whose folder has meanwhile been redirected to a network share is refused
- A received file must leave 1% of its volume free (256 MiB to 2 GiB; 5% in the service's own folder, see below), counting other
  transfers still arriving; this is checked again every 64 MiB, and a transfer stops if the disk fills up meanwhile. An abandoned
  partial file is deleted (on Windows through its open handle, never by its path)
- When the connection is lost, files on their way are given up, and the viewer says which
- Received files are never saved into the folder safe-rdp itself runs from (where Windows looks for DLLs first): that transfer is
  refused with a message saying to move safe-rdp.exe elsewhere
- In service mode, *Get copied files* and uploads to a `--transfer-dir` folder use the rights of the user signed in on the console
  rather than SYSTEM's, so neither works on the sign-in screen (see Service mode for the default upload folder)

The privacy screen lets through only input sent by the viewer (each event carries a random marker that is used only once). Markers that another
program saw before the privacy screen was turned on are invalid, and only one privacy screen can be on at a time per host process.
Keys that Windows adds to the viewer's own input (the Left Ctrl of AltGr on layouts that have it, and with Num Lock on the Shift
released and pressed again around a numpad key) pass only while the host is injecting that key, so AltGr and Shift+numpad work as usual.
Limits: Windows always handles Ctrl+Alt+Del and Win+L itself, so the person at the remote PC can lock it at any time.
The secure desktop (UAC, lock screen) and shell surfaces such as the Start menu and notifications can appear above the cover,
and the mouse pointer stays visible. While an elevated window has focus, a host running with normal rights cannot block local input.

## Service mode (Windows: lock screen / sign-in screen / UAC)

`safe-rdp host` runs with normal rights inside the signed-in user's session, so it cannot reach
the lock screen, the UAC secure desktop or elevated windows. If you need those, install it as a service
(with the button at the bottom of the launcher's *Share this PC* tab, or from an elevated terminal):

```bash
safe-rdp service install --enable-sas
safe-rdp service status        # state, and the service key's fingerprint: whether it is this user's key
safe-rdp service rekey         # give the service this account's current key; other options stay
safe-rdp service uninstall
```

What installation does:

1. Copies the executable to `C:\Program Files\safe-rdp\` (so it runs as SYSTEM from a location only administrators can modify;
   standard users can read and run that copy). The folder is secured before the copy, like the key's folder: one that an ordinary
   account owns (moved there from that account's own folders, say) is refused, and files inside that an administrator did not
   create are removed. This comes first: if it fails (say, the installed copy is open), the key and fingerprint stay as they
   were and the previous service is started again
2. Stores the key in `%ProgramData%\safe-rdp\service.key` — folder/file ACLs allow only SYSTEM and Administrators, and the contents are encrypted with DPAPI (machine scope)
3. Registers the `SafeRdpHost` service (automatic start, restart on failure) and records the key's fingerprint at
   `HKLM\SYSTEM\CurrentControlSet\Services\SafeRdpHost\Parameters\KeyFingerprint` (users can read it, only administrators can change it,
   and it goes with the service)
4. Firewall: allows inbound TCP 47300 (or the port given with `--port`) for this program **only from remote IPs in 100.64.0.0/10 and fd7a:115c:a1e0::/48**
   (`netsh.exe` is run from System32 by its full path)
5. Sets the `SoftwareSASGeneration=1` policy only if `--enable-sas` is given (so that the service can generate Ctrl+Alt+Del)

The service keeps the key it was installed with, and accepts it until told otherwise. After changing your key (`keygen --force`,
`key import`, the Key tab), run `safe-rdp service rekey` elevated: it gives the service the key stored for the account that runs it and
restarts it, keeping its command line, firewall rule and options; after `key forget`, run `service uninstall`. The key commands and
`service status` say which key the service has and print the exact command. A service without a recorded fingerprint may have been
installed by an earlier safe-rdp and then still runs that earlier program, which `rekey` leaves in place: for it they suggest
`service install --expect-key <fingerprint>` with the options it was installed with, and `rekey` adds a note saying so.
The launcher offers the update right after the change, and meanwhile shows *Update key* (rekey) on its install button while the
service is known to have another key. A service whose key is unknown is marked *key unknown* (the *Share this PC* tab says why)
and keeps *Reinstall*, which the offer after a key change runs as well (*Reinstall* warns that options set in a terminal are
dropped). Given `--expect-key <fingerprint>` as their first argument, `install` and `rekey` refuse (exit code 3, nothing changed)
unless the running account's key has that fingerprint. The launcher always passes it: under UAC the service gets the key of the
account that approves the prompt. Both also replace nothing when the installed service does not stop within 20 s (exit code 4;
`uninstall` then removes nothing either, so no service is left running with a key nothing records),
and exit with code 5 when the service got the new key and its fingerprint but could not be started.

`%ProgramData%\safe-rdp` must be owned by SYSTEM/Administrators and have an administrators-only ACL. If a normal user created the
folder beforehand, installation is refused (to prevent key theft or substitution); delete that folder and install again. The service
and the agent run the same check every time they start, and before ending the agent the service first asks it to shut down cleanly
(releasing held keys) through a SYSTEM-only event.
The "Continue" button Explorer shows when you open this folder only adds read access, so it is harmless, but if another account is
given write access the service refuses to start. In that case `safe-rdp service status` shows why, and running `service install`
again restores the permissions.
With `--files` and no `--transfer-dir`, the service saves uploads to `%ProgramData%\safe-rdp\incoming` (administrators only), also at
the sign-in and lock screens. That folder takes at most 1000 files / 64 GiB in all until an administrator empties it (partial files
left for over 24 hours, as after a crash, are cleared before that is counted), and a file is
accepted there only if its volume keeps 5% free (1 to 16 GiB). With `--transfer-dir <full path>` (`service install` refuses a relative
one) uploads are saved as the user signed in on the console: only while someone is signed in, and only if that user can create files
in the folder. *Get copied files* always needs a signed-in user. The service (session 0) starts an *agent* with a SYSTEM token in the active console session,
and the agent follows the input desktop (Default ↔ Winlogon) to capture the screen and inject input.
Logs: `%ProgramData%\safe-rdp\service.log`, `host.log` (only IPs and events are logged, never screen contents, keystrokes or file
contents; a log over 4 MiB is moved to `.old` and a new one is started, so logs cannot fill the disk)

## Options

```
Host (host / service install):
  --bind <ip>              Bind address (default: this PC's Tailscale IPv4, waiting until there is one)
  --port <n>               TCP port (default 47300)
  --allow <ip>[,<ip>...]   Accept only these addresses (default: all Tailscale peers; an empty list or entry is an
                           error, and ::ffff:a.b.c.d counts as a.b.c.d, here and in --bind)
  --allow-non-tailscale    Allow binding/peers outside the Tailscale ranges (not recommended)
  --monitor <n|all>        Monitor shown first (1 = primary, the default; see `safe-rdp monitors`);
                           viewers can switch to any monitor of this PC
  --fps <n>                Frame rate cap (default: 60 while a viewer's input is in use, else 30)
  --quality <q>            Default for viewers that do not set a quality: lossless | balanced | low
  --clipboard              Allow text clipboard sharing (the viewer must turn it on too)
  --files                  Allow file transfer (uploads, getting copied files)
  --transfer-dir <path>    Where uploads are saved (service: a full path; uploads are saved there as the user
                           signed in on the console)
  --audio                  Allow viewers to hear this PC's sound
  --privacy                Allow viewers to blank this PC's screen and block its local input
  --view-only              Ignore keyboard/mouse input (files and the privacy screen are not available either)
  --virtual <WxH>          (Linux) Run in a new virtual X display (Xvfb)
  --session <cmd>          (Linux, with --virtual) Program to run in it
  --key-file <path>        Read the key from a text file instead of the key store (not with service install)

Viewer (connect):
  --fullscreen             Start in full screen
  --clipboard              Share the text clipboard (the host must allow it too)
  --view-only              Do not send input, clipboard text or files, nor ask for the privacy screen
                           (the host's clipboard still arrives)
  --downscale <2|3|4>      Receive at 1/N resolution
  --quality <q>            lossless | balanced | low (default: the host's --quality, else balanced)
  --monitor <n|all>        Host monitor to view (1 = primary)
  --audio                  Play the host's sound
  --privacy                Blank the host's screen and block its local input while connected
  --allow-capture          (Windows, macOS) Let local capture tools capture the viewer window (blocked by
                           default; the Linux/X11 viewer cannot block it)
  --key-file <path>        Read the key from a text file
```

Clipboard, files, sound and the privacy screen are all enabled only **if the host explicitly allows them** (off by default);
the viewer's clipboard and sound are opt-in as well.
Other commands: `safe-rdp monitors`, `safe-rdp bench` (capture/encode speed), `safe-rdp key show|forget`,
`safe-rdp probe` (a diagnostic tool that connects without a screen and tests latency, bandwidth, input, settings and file transfer;
`--seconds` is at most 86400, and `--pull` exits with an error unless every file it was sent arrived whole).
Commands that take no options (`gui`, `devices`, `monitors`, `key show|forget`, `service status|uninstall`) refuse any extra
argument, so `safe-rdp key forget --help` changes nothing.
After `keygen --force`, `key import` or `key forget`, a `safe-rdp host` that is already running keeps the old key until it is restarted.

## Security design

### Transport layer (one more layer on top of Tailscale encryption)

Tailscale (WireGuard) already encrypts the traffic, but to guard against other devices on the same tailnet, ACL mistakes or a
hijacked Tailscale account, safe-rdp **authenticates and encrypts independently at the application layer**.

```
C -> S  ClientHello = "SRDP" | ver(2) | nonce_c[32] | ECDH_P256_pub_c[64]
S -> C  ServerHello = "SRDP" | ver(2) | nonce_s[32] | ECDH_P256_pub_s[64] | server_confirm[32]
C -> S  client_confirm[32]

th  = SHA-256("safe-rdp/2 transcript" | ClientHello | ServerHello(without confirm))
prk = HKDF-Extract(salt = PSK, ikm = ECDH shared secret (X coordinate, big-endian))
okm = HKDF-Expand(prk, "safe-rdp/2 keys" | th, 128)
    = key_c2s | key_s2c | server_confirm | client_confirm
```

- **Mutual authentication**: the confirm values cannot be computed without the 256-bit random PSK. The server proves itself first,
  so the client reveals nothing to a fake server.
- **Forward secrecy**: ephemeral ECDH keys for every session. Even if the PSK leaks later, recorded past traffic cannot be decrypted.
- **No offline dictionary attacks**: the key is not a password; only 32-byte random keys made by `keygen` are accepted.
- **Key fingerprint**: the only key-derived value stored outside the key stores (for the service, see above) is the first 8 bytes of
  HMAC-SHA256(key, "safe-rdp/1 key fingerprint"). It reveals nothing about the 256-bit key, and that label can never equal the
  32-byte ECDH secret the handshake feeds to HMAC under the same key.
- **Records**: AES-256-GCM, one key per direction, 64-bit counter nonces (replay, reordering or tampering ends the session at once),
  the length field is authenticated as AAD too, records are at most 32 MiB. A record that could not be sent whole ends the
  session, so nothing is ever sent after it (the viewer then reconnects).
- NIST CAVS vectors and fixed AES-GCM vectors, run on both platforms, check that Windows (CNG) and Linux (OpenSSL) produce the same bytes.

### Minimal attack surface

- The viewers never send the key they use (the stored key, or the `--key-file`) as a file, under whatever name it is dropped or
  picked: the file is recognised by its identity (device and inode, or volume and file index), hard links included.
- Binds only to the Tailscale interface: by default to an address on Tailscale's own adapter (Windows: the *Tailscale Tunnel*
  adapter; Linux: `tailscale0`) or one that `tailscale status` reports as this device's. An address that is merely in 100.64.0.0/10
  (carrier-grade NAT from a mobile modem or a 5G/satellite gateway, another VPN) is ignored and logged once, and the host keeps
  waiting for Tailscale. A peer whose address is outside the Tailscale ranges is dropped before the handshake
- On Windows, safe-rdp.exe imports at start-up only DLLs that Windows maps, with what they import, from its own copies
  (KnownDLLs); every other DLL it uses is loaded on first use and looked for in System32 only. So a `dxgi.dll` or `sspicli.dll`
  lying beside it (in Downloads, a shared folder, among received files) is not loaded. Windows' side-by-side mechanism is the
  exception: a `safe-rdp.exe.config` and an assembly manifest placed beside it can still redirect the common controls it asks for,
  and through them make Windows load any DLL from that folder. So keep safe-rdp.exe where only you or administrators can write
- The only parsing before authentication is one fixed-length 101-byte message. The handshake and the viewer's first message (its
  hello, at most 13 bytes) share one 10-second deadline from accept (a peer cannot hang on by trickling one byte at a time); the
  viewer likewise gives the handshake and the host's first message (at most 4097 bytes) one 20-second deadline. Until a viewer
  is let in or turned away (one replacing a session: until the old session has let go, at most 5 s more), concurrent
  connections are capped at 8 in total, 2 per address and
  (for IPv6 outside Tailscale) 4 per /64, failed addresses get a 1-second delay, and logging before authentication is limited to a few
  lines per minute
- After authentication, every message, tile coordinate and decompressed size is still validated (a single message that would draw more
  than twice the screen area is rejected too). All decompression (XPRESS Huffman, the lossy codec, ADPCM) is implemented in
  memory-safe Rust and fuzz-tested with tens of thousands of malformed inputs. Setting changes (quality, scale, monitor) wait at most
  16 deep on the host; a viewer that sends more waits, so it cannot grow host memory or hold up the screen updates
- Names and notification text from the peer have control and bidirectional characters filtered out before they are shown or logged.
  Even a malicious host cannot turn on the viewer's sound or privacy screen behind the user's back, send files that were not
  requested, or freeze the viewer with a flood of notifications, frames, cursor changes or setting changes
- Nor can a host run a viewer out of memory or keep its window busy: only the newest frame acknowledgement waits to be sent; a host
  that stops reading while 4096 messages or 8 MiB of clipboard text wait ends the session (the viewer reconnects), and as a
  new clipboard text replaces one still waiting unless a key or click was queued after it, copying again and again over a slow
  link never reaches that cap; tiles are decoded outside the lock the window needs, and over 480 screens' worth per second (beyond a
  1-second burst) ends the session; size changes are paced (8 back to back, then one per second); merged frame and cursor wakeups
  let input and repaints in between; one paint of the Windows viewer smooths at most about a whole 4K frame (a larger picture is
  shown unsmoothed while it moves and smoothed about 150 ms after it stops), so no host makes a paint cost more than a 4K screen
- A view-only session (host or viewer `--view-only`) cannot send input, and it cannot change the host clipboard, transfer files or
  use the privacy screen either
- When a new viewer authenticates, the existing session is replaced (one session at a time). The replaced viewer is told why
  ("another viewer connected to this host") and does not reconnect; the host keeps its connection open until it has read that
  notice (up to 20 s, at most 4 such connections at once), without making the newcomer wait
- On disconnect all held keys and buttons are released and the privacy screen is turned off. On a Windows host, releases that
  cannot reach the input desktop (a plain host at the lock screen or a UAC prompt) are retried every 0.5 s, during the session
  and for up to 10 minutes after it; the next session takes over any still owed and keeps retrying them for as long as it lasts,
  whether or not its viewer sends input. A host that stops while they are still owed cannot release them
- Stopping the host with Ctrl+C/SIGTERM goes through the same cleanup, and also ends replaced sessions still finishing and the
  connections still showing that notice

### No leftover screen data

| Risk | Mitigation |
|---|---|
| On-disk bitmap cache | None. There is no code that writes screen data to files at all (except the diagnostic `probe --snapshot`) |
| Swap | Frame buffers are locked in RAM with `VirtualLock`/`mlock`; on Linux they are also excluded from core dumps. The viewer's session reader decodes into a locked copy of its own, so the viewer holds about twice the remote screen (at most 2 × 256 MiB; briefly a third copy while the remote screen changes size) |
| Memory left after exit | Frame buffers, plaintext record buffers and keys are overwritten with zeros before they are freed |
| Other processes reading memory | Linux: `PR_SET_DUMPABLE=0` (blocks ptrace and /proc/pid/mem from the same user) |
| Local screenshots/recording | Windows: `WDA_EXCLUDEFROMCAPTURE` on the viewer window (it shows as black in captures; lift with `--allow-capture`). macOS: the window is not shared (see [macOS](#macos)). Linux (X11): not possible; the viewer warns when it starts |
| Key storage | Windows: DPAPI (user scope); the service uses ACLs + DPAPI (machine scope). Linux and macOS: 0600 file |

## Layout

```
src/
  main.rs         command line
  channel.rs      handshake + encrypted record layer        proto.rs   message definitions (v2)
  crypto/         cng.rs (Windows) / openssl.rs (Linux, dlopen) / apple.rs (macOS) + HKDF
  codec/          64x64 tile diff, left-prediction filter
    motion.rs     finds what only moved (scrolling, dragged windows), for the viewer to copy
    xpress.rs     [MS-XCA] XPRESS Huffman compression/decompression (pure Rust, interop verified with cabinet.dll)
    lossy.rs      lossy tiles (YCbCr 4:2:0, DCT, fixed Huffman; cross-checked with ffmpeg)
  host.rs         host: listener, sessions (capture, receiving and input threads), takeover, settings, files, sound
  flow.rs         flow control: how many frames and how much file data may be on their way
  viewer.rs       shared viewer code: connecting, send queue, decoding and framebuffer, watching the link, reconnect policy
  audio.rs        IMA ADPCM, 20 ms packets
  files.rs        file send/receive (atomic, checksummed, no overwrites)
  tailscale.rs    device list from `tailscale status --json`     json.rs  strict JSON parser
  probe.rs        headless diagnostic client
  platform/
    windows/      dxgi (multiple outputs, rotation, HDR, dirty rects), capture (GDI fallback), input, clipboard, desktop,
                  privacy (cover, input blocking), audio (WASAPI), service, keystore (DPAPI),
                  viewer + toolbar (connection bar), launcher (GUI), remember (how each host was left)
    linux/        x11 (X11 protocol spoken directly over the socket), capture (DAMAGE, MIT-SHM), input (XTEST),
                  clipboard, viewer + scale, xvfb (virtual display), audio (PipeWire)
    macos/        objc (the Objective-C runtime, blocks), app (AppKit's main thread), capture (ScreenCaptureKit, cursor
                  shapes), input (Quartz events), audio (ScreenCaptureKit, Audio Queue), power (keeping the display
                  awake), privacy, clipboard, viewer
    unix/         what Linux and macOS share: the viewer's session, keystore, keymap, page-locked buffers, signals and
                  the terminal
  crypto/jca.rs   Android backend (the platform's Java crypto provider through JNI)
  qr.rs           QR encoder (`key qr`) and camera-frame decoder (the app)
android/
  native/         the app's library: JNI (declared by hand), session, OpenGL ES renderer, touch gestures, AAudio
  app/            Java shell (framework APIs only), manifest, resources
  build.ps1/.sh   aapt2 + javac + d8/R8 + zipalign + apksigner, no Gradle
```

Flow control: the viewer acknowledges every frame. Two may always be on their way to it, and on a long way (a mobile network, a
relay) as many more as fit on it, judged by how soon the acknowledgements come. More would only queue up somewhere. So on a slow
link the frame rate simply drops rather than latency building up, and the next frame is always the latest screen. File data is
held to what the link takes in about 30 ms, in both directions: while 12 MB go over a simulated link of 10 Mbit/s with a round
trip of 30 ms, a ping is answered after 49 ms on average.

Performance (example measurement: desktop PC, 3840x2160 display): DXGI copies only the changed regions (0.5–6 ms per update),
encoding a full 4K frame takes 35 ms / 474 KiB (about 50 times smaller than raw 24-bit), decoding 5 ms.
While the screen is still, host CPU use is close to zero. On a Linux host with a virtual 4K display, typing takes less than 1 % of
a core, and what it changes is at the viewer about 6 ms after the key (without the network's own delay).

## Limitations (know these before you use it)

- It **mirrors the console session**. Unlike RDP it does not create a separate session, so the remote PC's monitor shows
  the same screen → a Windows host can hide it with the *privacy screen* (`--privacy`).
- A picture that changes all over takes bandwidth. Scrolling and dragging do not count (a terminal full of new lines at 1600x900
  takes 10 Mbit/s), video and animation do. On slow links use `--downscale 2` or `Low bandwidth`.
- There is no printer/drive redirection, no microphone and no support for multiple simultaneous viewers.
- Plain `host` mode cannot operate the lock screen, UAC or elevated windows → use service mode.
  Ctrl+Alt+Del works only in service mode with `--enable-sas` (Windows policy offers no other way).
- Memory protection is *best effort*. It does not cover the hibernation file (hiberfil.sys), GPU memory or kernel crash dumps.
  Use full-disk encryption (BitLocker/LUKS) as well.
- The Linux (X11) viewer cannot keep its window out of screenshots, recordings or screen sharing on its own display.
- The Linux and Mac viewers do not forward text that other programs type as Unicode characters (see the keyboard notes). On a Linux
  remote, a local Alt+Tab from a windowed viewer can still arrive as a lone Alt press (Firefox may show its menu bar).
- Older and newer versions work together, without what the older one does not know (moved content and the limit on file data need
  both ends): hosts accept every hello, and every viewer first sends the original 5-byte one. Only a host of this version, which announces that it knows viewer instances, is told the Windows viewer's random 8-byte instance id
  (in a message right after the hellos, or in the hello of an automatic reconnect). Older hosts get the 5-byte hello, reconnects
  included, and take it as before, replacing whoever is connected, so the reconnect rule above needs a host of this version. Only
  if a host is downgraded while a viewer is reconnecting does the first attempt replace that host's viewer and fail ("the host
  closed the connection without answering the hello"); later attempts leave the instance out.
- Limiting which devices can reach port 47300 with Tailscale ACLs adds one more layer of safety.

## Test status

- Independent review: the 40 issues found by per-area reviewers were checked by other agents that tried to refute them, then fixed;
  the fixed code was attacked again and the remaining issues were fixed in two more rounds; finally a new reviewer re-examined all
  the fixes for regressions, and the 6 issues found there were fixed as well. A later full review found 25 more medium-severity
  issues; they were fixed over several rounds, each round's fixes attacked by separate agents trying to refute them, until a final
  review of the whole change found nothing of medium severity or above that was not fixed. An external review by another model
  then raised 24 more points (fail-open `--allow ""`, a junction race when the service resets its folder's permissions,
  pointer-only DXGI frames, forged X11 events, record counters after a failed send, uploads replacing a file of the same name and
  more); each was checked against the code first, and all but one (a claimed borrow held across message boxes, which Rust's
  rules for temporaries rule out) were fixed, with tests wherever the logic can run without a desktop or administrator rights
- Unit and integration tests: 421 on Windows (3 of them check the built executable's DLL imports), 278 on a Mac, 327 on Linux + 35
  that need Xvfb, PipeWire, Tailscale or a long run (`cargo test -- --ignored`)
  - Crypto: SHA-256, HMAC (RFC 4231), HKDF (RFC 5869), AES-GCM (NIST), ECDH (NIST CAVS), fixed CNG↔OpenSSL byte vectors
  - Codec: [MS-XCA] spec examples, cabinet.dll golden streams and cross-decoding, fuzzing with 30,000 malformed streams, lossy codec PSNR and ffmpeg cross-checks
  - Host sessions end to end (settings, files, flow control, session replacement and reconnects), viewer reconnect policy and flood limits, launcher command line, JSON/Tailscale parsing
- Cross-machine tests (Windows 11 PC ↔ Ubuntu 24.04 server, Tailscale):
  - Windows viewer/probe → Linux virtual display host: handshake 28–84 ms, 30 fps, input, files (3 MiB, SHA-256 match), settings and sound packets verified
  - Linux probe and X11 viewer → Windows host (DXGI): all three quality modes, scaling, monitor switching, view-only policy rejections,
    uploads (SHA-256 match, Mark of the Web verified), and an attack that drags out the handshake one byte at a time being cut off at the deadline
  - Linux virtual display host: when the session program ends, the host stops and no Xvfb process or cookie is left behind
- Android app on an emulator (Android 15, x86_64) → Linux virtual display host: crypto self-test (NIST and cross-backend
  vectors through Conscrypt), handshake with a Keystore key, drawing, typing from a hardware keyboard, the app's keyboard,
  rotation, pausing and locking in the background, reconnecting after a host restart or a lost link, files in both directions
  (SHA-256 match), the picture moving above the keyboard, the bar's settings and handle; 57 unit tests of the app's gesture, view
  and key logic and of the code it shares with the desktop programs run on the desktop.
  It is in use on a real phone; the camera QR scan, sound, a stylus and the split keyboard have not been tested there yet
- Linux X11 viewer → Linux virtual display host: reconnecting after the host was killed and restarted, and after it froze past
  the I/O timeout; drops and hotkeys in an Xvfb test; typing goes on while either end's disk takes 20 seconds to save a file
- **Not tried for real yet**: service mode (needs administrator rights), turning the privacy screen on with a real monitor,
  listening to the sound, multiple monitors and HDR displays, a host on a real GNOME/Xorg desktop.

## License

MIT ([LICENSE](LICENSE))
