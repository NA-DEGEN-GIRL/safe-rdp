//! Viewer chrome, custom-drawn with GDI: the connection bar (a slim strip docked at the top
//! of a window; in full screen a bar that slides in when the pointer touches the top edge),
//! its menus, hover hints, toasts and the centred status overlay. Everything is a child of
//! the viewer window, so it shares the window's capture exclusion. Text follows the user's
//! UI language: Korean when it is Korean, English otherwise (`SAFE_RDP_LANG=en|ko` picks one).

use crate::proto::{MONITOR_ALL, MonitorInfo};
use crate::util::{Error, Result, wide};
use crate::viewer::Failure;
use std::cell::RefCell;
use std::fmt::Display;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// Commands posted to the parent as `WM_COMMAND` (id in the low word of `wParam`).
pub const CMD_SAS: u16 = 1001;
pub const CMD_CLIPBOARD: u16 = 1002;
pub const CMD_SEND_FILES: u16 = 1003;
pub const CMD_GET_FILES: u16 = 1004;
pub const CMD_SOUND: u16 = 1005;
pub const CMD_PRIVACY: u16 = 1006;
pub const CMD_FULLSCREEN: u16 = 1007;
pub const CMD_DISCONNECT: u16 = 1008;
/// The overlay's button: give up connecting, do not wait for the next attempt, connect again.
pub const CMD_CANCEL: u16 = 1009;
pub const CMD_TRY_NOW: u16 = 1010;
pub const CMD_CONNECT: u16 = 1011;
pub const CMD_MINIMIZE: u16 = 1012;
/// Open the bar's menu (`Bar::open_menu`).
pub const CMD_MENU: u16 = 1013;
/// The menu's entry for the pin (handled by the bar).
const CMD_PIN: u16 = 1014;
/// `CMD_QUALITY + proto::QUALITY_*`.
pub const CMD_QUALITY: u16 = 1100;
/// `CMD_SCALE + downscale factor` (1 = full resolution).
pub const CMD_SCALE: u16 = 1200;
/// `CMD_MONITOR + monitor index`, or `CMD_MONITOR + proto::MONITOR_ALL`.
pub const CMD_MONITOR: u16 = 1300;
/// The remote screen fitted to the window, or shown 1:1 (a local choice; the host sends the same).
pub const CMD_VIEW_FIT: u16 = 1400;
pub const CMD_VIEW_ACTUAL: u16 = 1401;
/// Posted to the parent when a toast closed itself, so the others can be re-stacked.
pub const WM_CHROME: u32 = WM_APP + 40;

const WM_MOUSELEAVE: u32 = 0x02a3;

// ---------------------------------------------------------------------------------------
// Strings

macro_rules! texts {
    ($($name:ident => $en:literal, $ko:literal;)*) => {
        /// User-visible text; `tr` picks the language.
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Txt { $($name),* }

        impl Txt {
            #[cfg(test)]
            const ALL: &[Txt] = &[$(Txt::$name),*];

            fn pair(self) -> (&'static str, &'static str) {
                match self { $(Txt::$name => ($en, $ko)),* }
            }
        }
    };
}

texts! {
    PinHint => "Keep the bar visible", "연결 표시줄 항상 표시";
    UnpinHint => "Hide the bar automatically", "연결 표시줄 자동으로 숨기기";
    Monitor => "Monitor", "모니터";
    MonitorN => "Monitor {}", "모니터 {}";
    AllMonitors => "All monitors", "모든 모니터";
    Primary => "primary", "주 모니터";
    MonitorHint => "Choose which of the host's monitors to show (shortcuts: Ctrl+Alt+1, 2, … and Ctrl+Alt+0 for all).",
        "표시할 호스트 모니터를 고릅니다 (단축키: Ctrl+Alt+1, 2, …, 모두 보기는 Ctrl+Alt+0).";
    Quality => "Quality", "화질";
    Lossless => "Lossless", "무손실";
    Balanced => "Balanced", "균형";
    LowBandwidth => "Low bandwidth", "저대역폭";
    LosslessMenu => "Lossless – sharpest, needs a fast connection", "무손실 – 가장 선명함, 빠른 연결 필요";
    BalancedMenu => "Balanced – sharpens once the screen is still (recommended)", "균형 – 화면이 멈추면 선명해짐 (권장)";
    LowBandwidthMenu => "Low bandwidth – for slow connections", "저대역폭 – 느린 연결용";
    QualityHint => "Trade image quality for speed.", "화질과 속도의 균형을 조절합니다.";
    Scale => "Scale", "해상도";
    ScaleFull => "full resolution", "원본 해상도";
    ScaleHint => "Resolution the host sends (lower is faster on slow connections), and whether this window fits it or shows it 1:1.",
        "호스트가 보내는 해상도(낮을수록 느린 연결에서 빠름)와, 이 창에 맞춰 보일지 1:1로 보일지를 고릅니다.";
    ViewFit => "Fit to window", "창에 맞춤";
    ViewActual => "Actual size (1:1) – move the pointer toward an edge to see more", "실제 크기 (1:1) – 포인터를 가장자리로 옮기면 나머지가 보임";
    SasHint => "Send Ctrl+Alt+Del to the host (shortcut: Ctrl+Alt+End).", "호스트에 Ctrl+Alt+Del을 보냅니다 (단축키: Ctrl+Alt+End).";
    Clipboard => "Clipboard", "클립보드";
    ClipboardHint => "Share copied text with the host in both directions.", "복사한 텍스트를 호스트와 양방향으로 공유합니다.";
    SendFiles => "Send files…", "파일 보내기…";
    SendFilesHint => "Send files to the host's Downloads\\safe-rdp folder. You can also drop files onto this window.",
        "파일을 호스트의 다운로드\\safe-rdp 폴더로 보냅니다. 이 창에 파일을 끌어다 놓아도 됩니다.";
    GetFiles => "Get copied files", "복사한 파일 받기";
    GetFilesHint => "Copy files on the host (Ctrl+C), then click here to receive them in Downloads\\safe-rdp.",
        "호스트에서 파일을 복사(Ctrl+C)한 뒤 누르면 다운로드\\safe-rdp 폴더로 받습니다.";
    Sound => "Sound", "소리";
    SoundHint => "Play the host's sound on this computer.", "호스트의 소리를 이 컴퓨터에서 재생합니다.";
    Privacy => "Privacy screen", "화면 가리기";
    PrivacyHint => "Blank the host's monitor and block its local keyboard and mouse while you work.",
        "작업하는 동안 호스트 모니터를 가리고 호스트의 키보드와 마우스를 막습니다.";
    FullScreen => "Full screen", "전체 화면";
    ExitFullScreen => "Exit full screen", "전체 화면 종료";
    FullScreenHint => "Shortcut: Ctrl+Alt+Enter", "단축키: Ctrl+Alt+Enter";
    Minimize => "Minimize", "최소화";
    MinimizeHint => "The session goes on; the window is on the taskbar.", "세션은 유지되며, 창은 작업 표시줄에서 다시 열 수 있습니다.";
    Disconnect => "Disconnect", "연결 끊기";
    DisconnectHint => "End the session and close this window.", "세션을 끝내고 이 창을 닫습니다.";
    InfoHint => "Round-trip time · frames per second · incoming data rate.\nCtrl+Alt+Home opens everything on this bar as a menu.",
        "왕복 시간 · 초당 프레임 · 수신 속도.\nCtrl+Alt+Home을 누르면 이 표시줄의 모든 기능이 메뉴로 열립니다.";
    On => "on", "켜짐";
    Off => "off", "꺼짐";
    NotOnHost => "Not available on this host.", "이 호스트에서는 사용할 수 없습니다.";
    NotOnThisPc => "Not available on this computer.", "이 컴퓨터에서는 사용할 수 없습니다.";
    NeedsConnection => "Available once connected.", "연결되어 있을 때만 사용할 수 있습니다.";
    OpenFolder => "Open folder", "폴더 열기";
    HostMessage => "Message from the host", "호스트 메시지";
    // What hosts say in words of their own (`known_notice`).
    NoCopiedFiles => "No files are copied on that computer. Copy them there first, then get them here.",
        "그 PC에 복사해 둔 파일이 없습니다. 그 PC에서 먼저 파일을 복사한 다음 받으세요.";
    AlreadySending => "The files you asked for before are still on their way.", "먼저 요청한 파일을 아직 받는 중입니다.";
    MonitorGone => "The monitor shown is not available on that computer right now.", "표시하던 모니터를 지금 그 PC에서 사용할 수 없습니다.";
    OtherMonitor => "The monitor that computer is set to share is not connected. This is its primary monitor.",
        "그 PC에서 공유하도록 설정한 모니터가 연결되어 있지 않아 주 모니터를 표시합니다.";
    ConnectingTo => "Connecting to {}…", "{}에 연결하는 중…";
    Cancel => "Cancel", "취소";
    WaitingForPicture => "Waiting for the picture…", "화면을 기다리는 중…";
    ConnectedTo => "Connected to {}.", "{}에 연결되었습니다.";
    ScreenBlocked => "{} cannot show its screen right now", "{}의 화면을 지금은 표시할 수 없습니다";
    ScreenBlockedText => "It is locked, or asks for an administrator. The picture comes back when that is over. (The background service can \
        show these screens too.)",
        "잠겨 있거나 관리자 권한을 확인하는 창이 떠 있습니다. 그 상태가 끝나면 화면이 다시 표시됩니다. (백그라운드 서비스로 공유하면 이런 화면도 \
        볼 수 있습니다.)";
    Reconnecting => "Reconnecting to {}…", "{}에 다시 연결하는 중…";
    ReconnectingShort => "Reconnecting…", "다시 연결하는 중…";
    LostBecause => "Connection lost: {}", "연결이 끊어졌습니다: {}";
    AttemptFailed => "Attempt {} failed: {}", "{}번째 시도 실패: {}";
    NextAttempt => "Next attempt in {} s.", "{}초 후 다시 시도합니다.";
    Trying => "Connecting…", "연결하는 중…";
    TryNow => "Try now", "지금 시도";
    Reconnected => "Reconnected to {}", "{}에 다시 연결되었습니다";
    // The window without a session: what happened, and what connecting again would do.
    GaveUp => "Could not reconnect to {}", "{}에 다시 연결하지 못했습니다";
    CouldNotConnect => "Could not connect to {}", "{}에 연결하지 못했습니다";
    TakenOver => "Another viewer connected to {}", "다른 뷰어가 {}에 연결했습니다";
    InUse => "Another viewer is using {}", "다른 뷰어가 {}에 연결되어 있습니다";
    TakeBackText => "This window's session has ended. Taking it back disconnects the other viewer.",
        "이 창의 세션은 끝났습니다. 연결을 되찾으면 다른 뷰어의 연결이 끊어집니다.";
    ClosedAgain => "{} closed the connection again", "{}에서 연결을 다시 닫았습니다";
    ClosedAgainText => "It did so right after reconnecting: another viewer has probably connected. Reconnecting would disconnect that one.",
        "다시 연결하자마자 닫혔습니다. 다른 뷰어가 연결한 것 같습니다. 다시 연결하면 그 뷰어의 연결이 끊어집니다.";
    EndedByHost => "{} ended the session", "{}에서 세션을 끝냈습니다";
    SessionFailed => "The connection to {} failed", "{} 연결에 문제가 생겼습니다";
    TryAgain => "Try again", "다시 시도";
    Reconnect => "Reconnect", "다시 연결";
    TakeBack => "Take back", "연결 되찾기";
    NotConnectedShort => "Not connected", "연결 안 됨";
    HostClosed => "the host closed the connection", "호스트가 연결을 닫음";
    NoAnswer => "the host stopped responding", "호스트 응답 없음";
    LinkBroke => "the network connection broke off", "네트워크 연결이 끊김";
    Received => "Received {}", "{} 받음";
    SavedTo => "Saved to {}", "저장 위치: {}";
    ReceivedMany => "Received {} files", "파일 {}개 받음";
    ReceivedSome => "{} files: {} received, {} failed", "파일 {}개 중 {}개 받음, {}개 실패";
    Sent => "Sent {}", "{} 보냄";
    SentMany => "Sent {} files", "파일 {}개 보냄";
    SentSome => "{} files: {} sent, {} failed", "파일 {}개 중 {}개 보냄, {}개 실패";
    AndMore => "… and {} more", "… 외 {}개";
    SavedOnHost => "Saved on the host: {}", "호스트 저장 위치: {}";
    SendFailed => "Could not send {}", "{} 파일을 보내지 못했습니다";
    ReceiveFailed => "Could not receive {}", "{} 파일을 받지 못했습니다";
    PullExpired => "Some copied files were not received", "복사한 파일 일부를 받지 못했습니다";
    PullExpiredHint => "They arrived after the request had expired. Click Get copied files again.",
        "요청 시간이 지난 뒤에 도착했습니다. '복사한 파일 받기'를 다시 누르세요.";
    Interrupted => "The connection dropped during the transfer.", "전송 중에 연결이 끊어졌습니다.";
    StillTransferring => "Files are still on their way to or from {}.\n\nDisconnect anyway? A file that has not arrived completely is not kept.",
        "아직 파일을 주고받는 중입니다 ({}).\n\n그래도 연결을 끊을까요? 끝까지 전송되지 않은 파일은 저장되지 않습니다.";
    FoldersNotSupported => "Folders cannot be sent", "폴더는 보낼 수 없습니다";
    RequestedFiles => "Asked the host for its copied files", "호스트에 복사된 파일을 요청했습니다";
    RequestedFilesHint => "Files copied on the host (Ctrl+C) arrive in Downloads\\safe-rdp.",
        "호스트에서 복사(Ctrl+C)한 파일이 다운로드\\safe-rdp 폴더로 들어옵니다.";
    Uploading => "↑ {} {}% ({} of {})", "↑ {} {}% ({}/{})";
    Downloading => "↓ {} {}%", "↓ {} {}%";
    SoundUnavailable => "Sound cannot be played on this computer", "이 컴퓨터에서 소리를 재생할 수 없습니다";
    NotConnected => "Not connected. Try again once the connection is back.", "연결되어 있지 않습니다. 다시 연결된 뒤에 시도하세요.";
    NotResponding => "No response for {} s", "{}초 동안 응답 없음";
    SettingRefused => "{}: not available on this host", "{}: 이 호스트에서는 사용할 수 없습니다";
    NotBlanked => "The screen of {} is not blanked", "{}의 화면이 가려지지 않았습니다";
    NotBlankedText => "Whoever is at that computer can see what you do there.", "그 PC 앞에 있는 사람이 작업 내용을 볼 수 있습니다.";
    WishesRefused => "Not available on {}: {}", "{}에서 사용할 수 없는 기능: {}";
    AllowedThere => "That is set on the other computer: Share this PC → While sharing, allow.",
        "허용할 기능은 그 PC의 '이 PC 공유 → 공유 중 허용할 기능'에서 정합니다.";
    ViewOnly => "View only", "보기 전용";
    ViewOnlyChosen => "You chose to connect view only: your keyboard and mouse do nothing on {}.",
        "보기 전용으로 연결했습니다. {}의 화면을 볼 수만 있고, 키보드와 마우스로 조작할 수는 없습니다.";
    ViewOnlyThere => "You can watch {} but not control it: keyboard and mouse control is not allowed there.",
        "{}에서 키보드·마우스 조작을 허용하지 않아 화면을 볼 수만 있습니다.";
    ChooseFiles => "Send files to {}", "{}(으)로 보낼 파일";
    AllFiles => "All files", "모든 파일";
    TooManyFiles => "Too many files were selected at once.", "한 번에 너무 많은 파일을 선택했습니다.";
    TextNotTyped => "This host cannot take text typed by a program", "이 호스트에는 프로그램이 입력한 텍스트를 보낼 수 없습니다";
    TextNotTypedHint => "An auto-type tool or an input method sent characters instead of keys. The host needs a newer version of safe-rdp to type them.",
        "자동 입력 프로그램이나 입력기가 키 대신 문자를 보냈습니다. 호스트의 safe-rdp를 새 버전으로 바꾸면 입력할 수 있습니다.";
    SasDisabled => "Ctrl+Alt+Del forwarding is not enabled on this host.", "이 호스트에서는 Ctrl+Alt+Del 전달이 켜져 있지 않습니다.";
    // Why a connection failed, and on a second line what to do about it (`advice`).
    FailOffline => "{} is offline.\nTurn it on or wake it up, and check that Tailscale is connected there.",
        "{}이(가) 오프라인 상태입니다.\nPC를 켜거나 절전 모드를 해제하고, 그 PC에 Tailscale이 연결되어 있는지 확인하세요.";
    FailNoAnswer => "{} did not answer.\nIt may be off or asleep, or Tailscale may be disconnected on one of the two computers.",
        "{}에서 응답이 없습니다.\nPC가 꺼져 있거나 절전 모드일 수 있고, 두 PC 중 한쪽의 Tailscale 연결이 끊겨 있을 수도 있습니다.";
    FailNotSharing => "{} is not being shared.\nThe computer answered, but safe-rdp is not waiting for connections there. Start sharing \
        on it (Share this PC), or install its background service to reach it at any time.",
        "{}에서 공유가 켜져 있지 않습니다.\nPC는 응답했지만 safe-rdp가 접속을 기다리고 있지 않습니다. 그 PC의 '이 PC 공유'에서 공유를 \
        시작하거나, 언제든 접속할 수 있도록 백그라운드 서비스를 설치하세요.";
    FailNotFound => "There is no computer named {}.\nCheck the spelling, or use its Tailscale IP address. Device names are only found \
        while Tailscale is connected.",
        "{}(이)라는 이름의 PC를 찾지 못했습니다.\n이름을 확인하거나 Tailscale IP 주소를 입력하세요. 기기 이름은 Tailscale이 연결되어 있을 \
        때만 찾을 수 있습니다.";
    FailWrongKey => "{} does not have this computer's key, or something is impersonating it.\nBoth need the same key. Compare the key \
        fingerprints on their Key tabs: if they differ, import one computer's key on the other. If they match, its background service \
        may still have an earlier key (Share this PC, Update key).",
        "{}의 키가 이 PC의 키와 다르거나, 누군가 그 PC를 사칭하고 있습니다.\n두 PC의 키가 같아야 합니다. '보안 키' 탭에서 키 지문을 \
        비교해 다르면 한쪽의 키를 다른 쪽으로 가져오세요. 같다면 그 PC의 백그라운드 서비스가 이전 키를 쓰고 있을 수 있으니 '이 PC 공유'에서 \
        키를 업데이트하세요.";
    FailVersion => "{} has a version of safe-rdp that does not work with this one.\nInstall the same version on both computers.",
        "{}의 safe-rdp 버전이 이 PC의 버전과 호환되지 않습니다.\n두 PC에 같은 버전을 설치하세요.";
    FailNotSafeRdp => "Something other than safe-rdp answered on {}.\nCheck the address, and the port if you gave one.",
        "{}에서 safe-rdp가 아닌 프로그램이 응답했습니다.\n주소를 확인하고, 포트를 입력했다면 포트도 확인하세요.";
    FailTurnedAway => "{} closed the connection right away.\nIt may only accept other addresses, or be pausing after failed attempts: try \
        again in a minute. Its activity log tells why.",
        "{}에서 연결을 바로 닫았습니다.\n다른 주소의 접속만 받거나, 실패한 시도가 많아 잠시 막고 있을 수 있습니다. 잠시 후 다시 시도하세요. \
        자세한 이유는 그 PC의 활동 기록에 남습니다.";
    FailNoScreen => "{} has no screen to show.\nNo monitor is connected to it, or none is switched on. Connect one or switch it on, and \
        try again.",
        "{}에 보여 줄 화면이 없습니다.\n모니터가 연결되어 있지 않거나 모두 꺼져 있습니다. 모니터를 연결하거나 켠 뒤 다시 시도하세요.";
}

/// Korean when the user's UI language is (primary language 0x12); `SAFE_RDP_LANG` overrides.
pub fn korean() -> bool {
    static KO: OnceLock<bool> = OnceLock::new();
    *KO.get_or_init(|| match std::env::var("SAFE_RDP_LANG").as_deref() {
        Ok(l) if l.starts_with("ko") => true,
        Ok(l) if l.starts_with("en") => false,
        _ => unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() & 0x3ff == 0x12 },
    })
}

pub fn tr(t: Txt) -> &'static str {
    let (en, ko) = t.pair();
    if korean() { ko } else { en }
}

/// `tr` with each `{}` replaced by the next argument.
pub fn trf(t: Txt, args: &[&dyn Display]) -> String {
    fill(tr(t), args)
}

fn fill(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut args = args.iter();
    let mut rest = template;
    while let Some(i) = rest.find("{}") {
        out.push_str(&rest[..i]);
        if let Some(a) = args.next() {
            out.push_str(&a.to_string());
        }
        rest = &rest[i + 2..];
    }
    out.push_str(rest);
    out
}

/// What kept a connection to `host` from being made and what to do about it, for the failures
/// that have advice; the others say all there is in their own words. `offline`: Tailscale lists
/// the host as offline.
pub fn advice(f: Failure, host: &str, offline: bool) -> Option<(String, &'static str)> {
    let (what, how) = tr(advice_text(f, offline)?).split_once('\n')?;
    Some((fill(what, &[&host]), how))
}

fn advice_text(f: Failure, offline: bool) -> Option<Txt> {
    Some(match f {
        Failure::NoAnswer if offline => Txt::FailOffline,
        Failure::NoAnswer => Txt::FailNoAnswer,
        Failure::NotSharing => Txt::FailNotSharing,
        Failure::NotFound => Txt::FailNotFound,
        Failure::WrongKey => Txt::FailWrongKey,
        Failure::Version => Txt::FailVersion,
        Failure::NotSafeRdp => Txt::FailNotSafeRdp,
        Failure::TurnedAway => Txt::FailTurnedAway,
        Failure::NoScreen => Txt::FailNoScreen,
        Failure::Other => return None,
    })
}

/// Characters that change how the text around them is shown without being visible
/// themselves: bidirectional marks, embeddings, overrides and isolates, and the BOM.
fn is_format_char(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
}

/// Text from the host made safe to show: control and bidi-formatting characters are dropped
/// (so `a\u{202e}txt.exe` cannot pass for `aexe.txt`), tabs and, unless `multiline`, line
/// breaks become spaces; at most `max_chars` characters, trimmed.
pub fn clean_text(s: &str, multiline: bool, max_chars: usize) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' if multiline => Some('\n'),
            '\t' | '\n' => Some(' '),
            c if c.is_control() || is_format_char(c) => None,
            c => Some(c),
        })
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// At most `max_lines` lines (runs of blank lines count as one) and `max_chars` characters
/// of `s`, ending in "…" where something was cut.
fn shorten(s: &str, max_lines: usize, max_chars: usize) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut cut = false;
    for l in s.trim().lines().map(str::trim_end) {
        if l.is_empty() && lines.last().is_some_and(|p| p.is_empty()) {
            continue;
        }
        if lines.len() == max_lines {
            cut = true;
            break;
        }
        lines.push(l);
    }
    let mut out = lines.join("\n");
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
        cut = true;
    }
    if cut {
        out.truncate(out.trim_end().len());
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------------------
// Look

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    r as u32 | (g as u32) << 8 | (b as u32) << 16
}

const BG: COLORREF = rgb(0x1f, 0x1f, 0x1f);
const BG_PANEL: COLORREF = rgb(0x2b, 0x2b, 0x2b);
const BORDER: COLORREF = rgb(0x4a, 0x4a, 0x4a);
const FG: COLORREF = rgb(0xff, 0xff, 0xff);
const FG_DIM: COLORREF = rgb(0xc8, 0xc8, 0xc8);
const FG_DISABLED: COLORREF = rgb(0x74, 0x74, 0x74);
const HOVER: COLORREF = rgb(0x3d, 0x3d, 0x3d);
const PRESSED: COLORREF = rgb(0x55, 0x55, 0x55);
const ACCENT: COLORREF = rgb(0x00, 0x5f, 0xb8);
const ACCENT_HOVER: COLORREF = rgb(0x19, 0x75, 0xd2);
const ACCENT_OFF: COLORREF = rgb(0x24, 0x3a, 0x52);
const DANGER: COLORREF = rgb(0xc4, 0x2b, 0x1c);
const WARN: COLORREF = rgb(0xff, 0xc8, 0x3d);
const GOOD: COLORREF = rgb(0x6c, 0xcb, 0x5f);
const BAD: COLORREF = rgb(0xff, 0x78, 0x6b);
const INFO: COLORREF = rgb(0x60, 0xcd, 0xff);

const ICON_FACE: &str = "Segoe MDL2 Assets";
const G_PIN: u16 = 0xe718;
const G_MONITOR: u16 = 0xe7f4;
const G_QUALITY: u16 = 0xe9e9;
const G_SCALE: u16 = 0xe9a6;
const G_KEYBOARD: u16 = 0xe765;
const G_CLIPBOARD: u16 = 0xe77f;
const G_UPLOAD: u16 = 0xe898;
const G_DOWNLOAD: u16 = 0xe896;
const G_SOUND: u16 = 0xe767;
const G_MUTE: u16 = 0xe74f;
const G_PRIVACY: u16 = 0xe7ef;
const G_FULL: u16 = 0xe740;
const G_UNFULL: u16 = 0xe73f;
const G_MINIMIZE: u16 = 0xe921;
const G_CLOSE: u16 = 0xe711;
const G_CHEVRON: u16 = 0xe70d;
const G_INFO: u16 = 0xe946;
const G_CHECK: u16 = 0xe73e;
const G_WARN: u16 = 0xe7ba;
const G_ERROR: u16 = 0xe783;
const G_SYNC: u16 = 0xe72c;

/// Bar height at 96 DPI.
pub const BAR_HEIGHT: i32 = 34;
/// Widest status text the bar reserves room for (keeps the layout from jittering).
const STATUS_SAMPLE: &str = "9999 ms · 60 fps · 99.9 Mbit/s";
const STATUS_SHORT_SAMPLE: &str = "9999 ms";

/// `v` device-independent pixels at `dpi`, rounded.
pub fn scale(v: i32, dpi: u32) -> i32 {
    ((v as i64 * dpi as i64 + 48) / 96) as i32
}

#[derive(Clone, Copy)]
struct Metrics(u32);

impl Metrics {
    fn px(self, v: i32) -> i32 {
        scale(v, self.0)
    }
}

fn dpi_of(hwnd: HWND) -> u32 {
    match unsafe { GetDpiForWindow(hwnd) } {
        0 => 96,
        d => d,
    }
}

fn client_size(hwnd: HWND) -> (i32, i32) {
    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
    unsafe { GetClientRect(hwnd, &mut r) };
    (r.right - r.left, r.bottom - r.top)
}

struct Fonts {
    dpi: u32,
    text: HFONT,
    bold: HFONT,
    icon: HFONT,
    small_icon: HFONT,
    /// The icon font exists; otherwise every button shows its label.
    icons: bool,
}

impl Fonts {
    fn new(dpi: u32) -> Fonts {
        let face = if korean() { "Malgun Gothic" } else { "Segoe UI" };
        let make = |px: i32, weight: u32, face: &str| unsafe {
            CreateFontW(
                -scale(px, dpi),
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                DEFAULT_PITCH as u32,
                wide(face).as_ptr(),
            )
        };
        let icon = make(16, FW_NORMAL, ICON_FACE);
        let icons = font_face_is(icon, ICON_FACE);
        Fonts {
            dpi,
            text: make(12, FW_NORMAL, face),
            bold: make(12, FW_SEMIBOLD, face),
            icon,
            small_icon: make(9, FW_NORMAL, ICON_FACE),
            icons,
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        for f in [self.text, self.bold, self.icon, self.small_icon] {
            if !f.is_null() {
                unsafe { DeleteObject(f) };
            }
        }
    }
}

fn font_face_is(font: HFONT, face: &str) -> bool {
    if font.is_null() {
        return false;
    }
    unsafe {
        let dc = GetDC(null_mut());
        if dc.is_null() {
            return false;
        }
        let old = SelectObject(dc, font);
        let mut name = [0u16; 64];
        let n = GetTextFaceW(dc, name.len() as i32, name.as_mut_ptr());
        SelectObject(dc, old);
        ReleaseDC(null_mut(), dc);
        n > 0 && crate::util::from_wide(&name).eq_ignore_ascii_case(face)
    }
}

thread_local! {
    static FONTS: RefCell<Option<Rc<Fonts>>> = const { RefCell::new(None) };
}

/// Fonts for `dpi`, shared by every chrome window of this thread.
fn fonts(dpi: u32) -> Rc<Fonts> {
    FONTS.with(|cell| {
        let mut cur = cell.borrow_mut();
        match cur.as_ref() {
            Some(f) if f.dpi == dpi => f.clone(),
            _ => {
                let f = Rc::new(Fonts::new(dpi));
                *cur = Some(f.clone());
                f
            }
        }
    })
}

/// Double-buffered painting of a whole client area.
struct Painter {
    hwnd: HWND,
    ps: PAINTSTRUCT,
    screen: HDC,
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    w: i32,
    h: i32,
}

impl Painter {
    fn begin(hwnd: HWND) -> Painter {
        unsafe {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let screen = BeginPaint(hwnd, &mut ps);
            let (w, h) = client_size(hwnd);
            let dc = CreateCompatibleDC(screen);
            let bmp = CreateCompatibleBitmap(screen, w.max(1), h.max(1));
            let old = SelectObject(dc, bmp);
            SetBkMode(dc, TRANSPARENT as i32);
            Painter { hwnd, ps, screen, dc, bmp, old, w, h }
        }
    }
}

impl Drop for Painter {
    fn drop(&mut self) {
        unsafe {
            BitBlt(self.screen, 0, 0, self.w, self.h, self.dc, 0, 0, SRCCOPY);
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
            EndPaint(self.hwnd, &self.ps);
        }
    }
}

fn fill_rect(dc: HDC, r: &RECT, color: COLORREF) {
    unsafe {
        let b = CreateSolidBrush(color);
        FillRect(dc, r, b);
        DeleteObject(b);
    }
}

/// Rounded rectangle with corner diameter `d`, optionally outlined.
fn round_rect(dc: HDC, r: &RECT, d: i32, fill: COLORREF, border: Option<COLORREF>) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = border.map(|c| CreatePen(PS_SOLID, 1, c));
        let old_brush = SelectObject(dc, brush);
        let old_pen = SelectObject(dc, pen.unwrap_or_else(|| GetStockObject(NULL_PEN)));
        // Without a pen RoundRect leaves the right and bottom edge unpainted.
        let e = border.is_none() as i32;
        RoundRect(dc, r.left, r.top, r.right + e, r.bottom + e, d, d);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        DeleteObject(brush);
        if let Some(p) = pen {
            DeleteObject(p);
        }
    }
}

fn line(dc: HDC, x0: i32, y0: i32, x1: i32, y1: i32, color: COLORREF) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, color);
        let old = SelectObject(dc, pen);
        MoveToEx(dc, x0, y0, null_mut());
        LineTo(dc, x1, y1);
        SelectObject(dc, old);
        DeleteObject(pen);
    }
}

fn draw_text(dc: HDC, font: HFONT, color: COLORREF, s: &str, r: RECT, flags: u32) {
    // DrawTextW reads the buffer even for a zero count: never hand it a dangling pointer.
    if s.is_empty() || r.right <= r.left || r.bottom <= r.top {
        return;
    }
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut r = r;
    unsafe {
        SelectObject(dc, font);
        SetTextColor(dc, color);
        DrawTextW(dc, w.as_ptr(), w.len() as i32, &mut r, flags | DT_NOPREFIX);
    }
}

fn draw_glyph(dc: HDC, font: HFONT, color: COLORREF, glyph: u16, r: RECT) {
    let mut r = r;
    unsafe {
        SelectObject(dc, font);
        SetTextColor(dc, color);
        DrawTextW(dc, &glyph, 1, &mut r, DT_SINGLELINE | DT_CENTER | DT_VCENTER | DT_NOPREFIX);
    }
}

/// Size of `s`: a single line, or wrapped at `wrap` pixels (long words are broken too).
fn text_size(dc: HDC, font: HFONT, s: &str, wrap: Option<i32>) -> (i32, i32) {
    if s.is_empty() {
        return (0, 0);
    }
    let w: Vec<u16> = s.encode_utf16().collect();
    let mut r = RECT { left: 0, top: 0, right: wrap.unwrap_or(0), bottom: 0 };
    let flags = match wrap {
        Some(_) => DT_CALCRECT | DT_WORDBREAK | DT_EDITCONTROL | DT_NOPREFIX,
        None => DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
    };
    unsafe {
        SelectObject(dc, font);
        DrawTextW(dc, w.as_ptr(), w.len() as i32, &mut r, flags);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// Runs `f` with a DC suitable for measuring text in `hwnd`.
fn with_dc<R>(hwnd: HWND, f: impl FnOnce(HDC) -> R) -> R {
    unsafe {
        let dc = GetDC(hwnd);
        let old = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
        let r = f(dc);
        SelectObject(dc, old);
        ReleaseDC(hwnd, dc);
        r
    }
}

fn register_classes() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let hinst = GetModuleHandleW(null());
        for (name, proc) in
            [("SafeRdpBar", bar_proc as unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT), ("SafeRdpPanel", panel_proc)]
        {
            let class = wide(name);
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(proc),
                hInstance: hinst,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                lpszClassName: class.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassExW(&wc);
        }
    });
}

fn create_child(parent: HWND, class: &str) -> Result<HWND> {
    register_classes();
    let class = wide(class);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOPARENTNOTIFY,
            class.as_ptr(),
            null(),
            WS_CHILD | WS_CLIPSIBLINGS,
            0,
            0,
            0,
            0,
            parent,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(Error::last_os("CreateWindowExW(chrome)"));
    }
    Ok(hwnd)
}

/// Window state behind `GWLP_USERDATA`. A `RefCell` turns re-entrant access (a window
/// message arriving while the state is in use) into a skipped message instead of aliasing.
fn attach<T>(hwnd: HWND, state: T) {
    let p = Box::into_raw(Box::new(RefCell::new(state)));
    unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, p as isize) };
}

fn with_state<T, R>(hwnd: HWND, f: impl FnOnce(&mut T) -> R) -> Option<R> {
    let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<T>;
    if p.is_null() {
        return None;
    }
    // SAFETY: set by `attach` with the same `T` (one type per window class) and freed only
    // on WM_NCDESTROY, after which the pointer is cleared.
    let cell = unsafe { &*p };
    cell.try_borrow_mut().ok().map(|mut s| f(&mut s))
}

fn detach<T>(hwnd: HWND) {
    unsafe {
        let p = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *mut RefCell<T>;
        if !p.is_null() {
            drop(Box::from_raw(p));
        }
    }
}

fn track_leave(hwnd: HWND) {
    let mut t = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
    unsafe { TrackMouseEvent(&mut t) };
}

fn point(lp: LPARAM) -> (i32, i32) {
    ((lp & 0xffff) as i16 as i32, ((lp >> 16) & 0xffff) as i16 as i32)
}

fn inside(r: &RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// True if the mouse pointer is over `hwnd`'s window rectangle.
fn pointer_over(hwnd: HWND) -> bool {
    unsafe {
        let mut p = POINT { x: 0, y: 0 };
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        GetCursorPos(&mut p) != 0 && GetWindowRect(hwnd, &mut r) != 0 && IsWindowVisible(hwnd) != 0 && inside(&r, p.x, p.y)
    }
}

// ---------------------------------------------------------------------------------------
// Bar model and layout

/// How a feature appears in the bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Feature {
    /// The host does not offer it: no button.
    #[default]
    Hidden,
    /// The host reported it unavailable: a disabled button with an explanation.
    Unavailable,
    /// This computer cannot do it (e.g. no audio device): disabled, with an explanation.
    NoLocal,
    /// Available and off (for actions: available).
    Off,
    On,
}

/// Everything the bar shows; the viewer rebuilds it and the bar redraws when it changes.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct BarModel {
    pub host: String,
    /// Link statistics, or the transfer in progress.
    pub status: String,
    /// The same in a few characters ("12 ms", "↑ 45%"), for narrow bars.
    pub status_short: String,
    /// Show `status` as a warning (not responding, not connected).
    pub warn: bool,
    /// Transfer progress, 0..=1.
    pub progress: Option<f32>,
    /// False without a session: its features are disabled.
    pub connected: bool,
    pub monitors: Vec<MonitorInfo>,
    pub monitor: u8,
    pub monitor_menu: Feature,
    pub quality: u8,
    pub quality_menu: Feature,
    pub downscale: u8,
    pub scale_menu: Feature,
    pub sas: Feature,
    pub clipboard: Feature,
    pub send_files: Feature,
    pub get_files: Feature,
    pub sound: Feature,
    pub privacy: Feature,
    pub fullscreen: bool,
    /// The remote screen is shown 1:1 rather than fitted to the window.
    pub actual_size: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Item {
    Pin,
    Info,
    Monitor,
    Quality,
    Scale,
    Sas,
    Clipboard,
    SendFiles,
    GetFiles,
    Sound,
    Privacy,
    Minimize,
    FullScreen,
    Disconnect,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Info,
    Toggle,
    Menu,
    Action,
}

#[derive(Clone, Debug, PartialEq)]
struct Spec {
    item: Item,
    /// Items of different groups are divided by a separator.
    group: u8,
    kind: Kind,
    glyph: u16,
    label: String,
    enabled: bool,
    on: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Slot {
    item: Item,
    x: i32,
    w: i32,
    label: bool,
}

#[derive(Clone, Debug, PartialEq, Default)]
struct Layout {
    width: i32,
    slots: Vec<Slot>,
    seps: Vec<i32>,
    /// Info block: host name width (0 = hidden) and status width.
    host_w: i32,
    status_w: i32,
    /// Show `BarModel::status_short` instead of `status`.
    short: bool,
    level: u8,
}

fn command(item: Item) -> Option<u16> {
    Some(match item {
        Item::Sas => CMD_SAS,
        Item::Clipboard => CMD_CLIPBOARD,
        Item::SendFiles => CMD_SEND_FILES,
        Item::GetFiles => CMD_GET_FILES,
        Item::Sound => CMD_SOUND,
        Item::Privacy => CMD_PRIVACY,
        Item::Minimize => CMD_MINIMIZE,
        Item::FullScreen => CMD_FULLSCREEN,
        Item::Disconnect => CMD_DISCONNECT,
        _ => return None,
    })
}

fn quality_label(q: u8) -> &'static str {
    match q as u32 {
        crate::proto::QUALITY_LOSSLESS => tr(Txt::Lossless),
        crate::proto::QUALITY_BALANCED => tr(Txt::Balanced),
        crate::proto::QUALITY_LOW => tr(Txt::LowBandwidth),
        _ => tr(Txt::Quality),
    }
}

fn scale_label(d: u8) -> String {
    format!("{}%", 100 / d.clamp(1, 4) as u32)
}

fn monitor_label(m: &BarModel) -> String {
    match m.monitor {
        MONITOR_ALL => tr(Txt::AllMonitors).to_string(),
        i if (i as usize) < m.monitors.len() => trf(Txt::MonitorN, &[&(i as u32 + 1)]),
        _ => tr(Txt::Monitor).to_string(),
    }
}

fn specs(m: &BarModel, floating: bool, pinned: bool) -> Vec<Spec> {
    let mut v = Vec::with_capacity(13);
    let spec =
        |item, group, kind, glyph, label: &str, enabled, on| Spec { item, group, kind, glyph, label: label.to_string(), enabled, on };
    if floating {
        v.push(spec(Item::Pin, 0, Kind::Toggle, G_PIN, "", true, pinned));
    }
    v.push(spec(Item::Info, 1, Kind::Info, 0, "", true, false));
    let features = [
        (Item::Monitor, 2, Kind::Menu, G_MONITOR, monitor_label(m), m.monitor_menu),
        (Item::Quality, 2, Kind::Menu, G_QUALITY, quality_label(m.quality).to_string(), m.quality_menu),
        (Item::Scale, 2, Kind::Menu, G_SCALE, scale_label(m.downscale), m.scale_menu),
        (Item::Sas, 3, Kind::Action, G_KEYBOARD, "Ctrl+Alt+Del".to_string(), m.sas),
        (Item::Clipboard, 3, Kind::Toggle, G_CLIPBOARD, tr(Txt::Clipboard).to_string(), m.clipboard),
        (Item::SendFiles, 3, Kind::Action, G_UPLOAD, tr(Txt::SendFiles).to_string(), m.send_files),
        (Item::GetFiles, 3, Kind::Action, G_DOWNLOAD, tr(Txt::GetFiles).to_string(), m.get_files),
        (Item::Sound, 3, Kind::Toggle, if m.sound == Feature::On { G_SOUND } else { G_MUTE }, tr(Txt::Sound).to_string(), m.sound),
        (Item::Privacy, 3, Kind::Toggle, G_PRIVACY, tr(Txt::Privacy).to_string(), m.privacy),
    ];
    for (item, group, kind, glyph, label, f) in features {
        if f != Feature::Hidden {
            let enabled = m.connected && matches!(f, Feature::Off | Feature::On);
            v.push(spec(item, group, kind, glyph, &label, enabled, f == Feature::On));
        }
    }
    if floating {
        // (A window has a button of its own for it.)
        v.push(spec(Item::Minimize, 4, Kind::Action, G_MINIMIZE, tr(Txt::Minimize), true, false));
    }
    let (glyph, label) = if m.fullscreen { (G_UNFULL, Txt::ExitFullScreen) } else { (G_FULL, Txt::FullScreen) };
    v.push(spec(Item::FullScreen, 4, Kind::Action, glyph, tr(label), true, false));
    v.push(spec(Item::Disconnect, 4, Kind::Action, G_CLOSE, tr(Txt::Disconnect), true, false));
    v
}

/// Lays the items out at detail `level`: 0 = every label, 1 = labels on menus and
/// Disconnect only, 2 = icons only, 3 = no host name, 4 = short status, 5 = no info block.
/// `measure(bold, text)` returns a text width in pixels.
fn layout_level(specs: &[Spec], level: u8, m: Metrics, icons: bool, host: &str, measure: &dyn Fn(bool, &str) -> i32) -> Layout {
    let mut l = Layout { level, ..Layout::default() };
    let mut x = m.px(6);
    let mut prev = None;
    for sp in specs {
        if sp.item == Item::Info && level >= 5 {
            continue;
        }
        match prev {
            Some(g) if g != sp.group => {
                l.seps.push(x + m.px(6));
                x += m.px(13);
            }
            Some(_) => x += m.px(2),
            None => {}
        }
        prev = Some(sp.group);
        let (w, label) = if sp.kind == Kind::Info {
            l.host_w = if level <= 2 && !host.is_empty() { measure(true, host).min(m.px(200)) } else { 0 };
            l.short = level >= 4;
            l.status_w = measure(false, if l.short { STATUS_SHORT_SAMPLE } else { STATUS_SAMPLE });
            let host = if l.host_w > 0 { l.host_w + m.px(10) } else { 0 };
            (m.px(10) * 2 + host + l.status_w, false)
        } else {
            let label =
                !sp.label.is_empty() && (!icons || level == 0 || (level == 1 && (sp.kind == Kind::Menu || sp.item == Item::Disconnect)));
            let mut w = m.px(8) * 2 + if icons { m.px(16) } else { 0 };
            if label {
                w += measure(false, &sp.label) + if icons { m.px(6) } else { 0 };
            }
            if sp.kind == Kind::Menu {
                w += m.px(12);
            }
            (w, label)
        };
        l.slots.push(Slot { item: sp.item, x, w, label });
        x += w;
    }
    l.width = x + m.px(6);
    l
}

/// The most detailed layout that fits in `avail` pixels.
fn choose_layout(specs: &[Spec], avail: i32, m: Metrics, icons: bool, host: &str, measure: &dyn Fn(bool, &str) -> i32) -> Layout {
    let mut l = Layout::default();
    for level in 0..6 {
        l = layout_level(specs, level, m, icons, host, measure);
        if l.width <= avail {
            break;
        }
    }
    l
}

/// One entry of a popup menu.
#[derive(Clone, Debug, PartialEq)]
struct MenuEntry {
    /// 0: a separator, or an entry that opens the menu `sub`.
    id: u16,
    text: String,
    checked: bool,
    enabled: bool,
    sub: Vec<MenuEntry>,
}

impl MenuEntry {
    fn is_separator(&self) -> bool {
        self.id == 0 && self.sub.is_empty()
    }
}

/// The whole bar as a menu, for the keyboard: its toggles and actions with their shortcuts, and
/// its menus.
fn bar_menu(m: &BarModel, specs: &[Spec], pinned: bool) -> Vec<MenuEntry> {
    let mut v: Vec<MenuEntry> = Vec::new();
    let mut group = None;
    for sp in specs.iter().filter(|sp| sp.kind != Kind::Info) {
        if group.is_some_and(|g| g != sp.group) {
            v.push(MenuEntry { id: 0, text: String::new(), checked: false, enabled: true, sub: Vec::new() });
        }
        group = Some(sp.group);
        let (id, text) = match sp.item {
            Item::Pin => (CMD_PIN, tr(Txt::PinHint).to_string()),
            Item::Sas => (CMD_SAS, format!("{}\tCtrl+Alt+End", sp.label)),
            Item::FullScreen => (CMD_FULLSCREEN, format!("{}\tCtrl+Alt+Enter", sp.label)),
            // Their labels are the current choice, which says little without the bar's icon.
            Item::Monitor | Item::Quality | Item::Scale => (0, hint_text(m, sp.item, pinned).0),
            item => (command(item).unwrap_or(0), sp.label.clone()),
        };
        v.push(MenuEntry { id, text, checked: sp.on, enabled: sp.enabled, sub: menu_entries(m, sp.item) });
    }
    v
}

fn menu_entries(m: &BarModel, item: Item) -> Vec<MenuEntry> {
    let entry = |id: u16, text: String, checked: bool| MenuEntry { id, text, checked, enabled: true, sub: Vec::new() };
    match item {
        Item::Monitor => {
            let mut v: Vec<MenuEntry> = m
                .monitors
                .iter()
                .take(32)
                .enumerate()
                .map(|(i, mon)| {
                    let mut text = format!("{} – {} × {}", trf(Txt::MonitorN, &[&(i + 1)]), mon.width, mon.height);
                    if i == 0 {
                        text.push_str(&format!(" ({})", tr(Txt::Primary)));
                    }
                    if i < 9 {
                        text.push_str(&format!("\tCtrl+Alt+{}", i + 1));
                    }
                    entry(CMD_MONITOR + i as u16, text, m.monitor as usize == i)
                })
                .collect();
            v.push(entry(0, String::new(), false));
            v.push(entry(CMD_MONITOR + MONITOR_ALL as u16, format!("{}\tCtrl+Alt+0", tr(Txt::AllMonitors)), m.monitor == MONITOR_ALL));
            v
        }
        Item::Quality => [
            (Txt::LosslessMenu, crate::proto::QUALITY_LOSSLESS),
            (Txt::BalancedMenu, crate::proto::QUALITY_BALANCED),
            (Txt::LowBandwidthMenu, crate::proto::QUALITY_LOW),
        ]
        .into_iter()
        .map(|(t, q)| entry(CMD_QUALITY + q as u16, tr(t).to_string(), m.quality as u32 == q))
        .collect(),
        Item::Scale => {
            let mut v = vec![entry(CMD_SCALE + 1, format!("100% – {}", tr(Txt::ScaleFull)), m.downscale <= 1)];
            let mut factors = vec![2u8, 3];
            if m.downscale == 4 {
                factors.push(4);
            }
            v.extend(factors.into_iter().map(|d| entry(CMD_SCALE + d as u16, scale_label(d), m.downscale == d)));
            v.push(entry(0, String::new(), false));
            v.push(entry(CMD_VIEW_FIT, tr(Txt::ViewFit).to_string(), !m.actual_size));
            v.push(entry(CMD_VIEW_ACTUAL, tr(Txt::ViewActual).to_string(), m.actual_size));
            v
        }
        _ => Vec::new(),
    }
}

/// Hover hint for `item`: title and explanation.
fn hint_text(m: &BarModel, item: Item, pinned: bool) -> (String, String) {
    let state = |label: &str, f: Feature| format!("{label}: {}", tr(if f == Feature::On { Txt::On } else { Txt::Off }));
    let (title, body, feature) = match item {
        Item::Pin => (tr(if pinned { Txt::UnpinHint } else { Txt::PinHint }).to_string(), String::new(), Feature::Off),
        Item::Info => (m.host.clone(), tr(Txt::InfoHint).to_string(), Feature::Off),
        Item::Monitor => (format!("{}: {}", tr(Txt::Monitor), monitor_label(m)), tr(Txt::MonitorHint).to_string(), m.monitor_menu),
        Item::Quality => (format!("{}: {}", tr(Txt::Quality), quality_label(m.quality)), tr(Txt::QualityHint).to_string(), m.quality_menu),
        Item::Scale => (format!("{}: {}", tr(Txt::Scale), scale_label(m.downscale)), tr(Txt::ScaleHint).to_string(), m.scale_menu),
        Item::Sas => ("Ctrl+Alt+Del".to_string(), tr(Txt::SasHint).to_string(), m.sas),
        Item::Clipboard => (state(tr(Txt::Clipboard), m.clipboard), tr(Txt::ClipboardHint).to_string(), m.clipboard),
        Item::SendFiles => (tr(Txt::SendFiles).to_string(), tr(Txt::SendFilesHint).to_string(), m.send_files),
        Item::GetFiles => (tr(Txt::GetFiles).to_string(), tr(Txt::GetFilesHint).to_string(), m.get_files),
        Item::Sound => (state(tr(Txt::Sound), m.sound), tr(Txt::SoundHint).to_string(), m.sound),
        Item::Privacy => (state(tr(Txt::Privacy), m.privacy), tr(Txt::PrivacyHint).to_string(), m.privacy),
        Item::Minimize => (tr(Txt::Minimize).to_string(), tr(Txt::MinimizeHint).to_string(), Feature::Off),
        Item::FullScreen => (
            tr(if m.fullscreen { Txt::ExitFullScreen } else { Txt::FullScreen }).to_string(),
            tr(Txt::FullScreenHint).to_string(),
            Feature::Off,
        ),
        Item::Disconnect => (tr(Txt::Disconnect).to_string(), tr(Txt::DisconnectHint).to_string(), Feature::Off),
    };
    let session_item = !matches!(item, Item::Pin | Item::Info | Item::Minimize | Item::FullScreen | Item::Disconnect);
    let why = match feature {
        Feature::Unavailable => Some(Txt::NotOnHost),
        Feature::NoLocal => Some(Txt::NotOnThisPc),
        _ if session_item && !m.connected => Some(Txt::NeedsConnection),
        _ => None,
    };
    let body = match why {
        Some(w) if body.is_empty() => tr(w).to_string(),
        Some(w) => format!("{body}\n{}", tr(w)),
        None => body,
    };
    (title, body)
}

// ---------------------------------------------------------------------------------------
// Bar window

const T_ANIM: usize = 1;
const T_HIDE: usize = 2;
const T_HINT: usize = 3;

/// The connection bar. The window (and its state) is destroyed with its parent.
#[derive(Clone, Copy)]
pub struct Bar {
    hwnd: HWND,
}

struct BarState {
    parent: HWND,
    model: BarModel,
    floating: bool,
    pinned: bool,
    /// Never auto-hide (e.g. while reconnecting).
    keep: bool,
    menu_open: bool,
    /// Slide target: shown or hidden (floating only).
    show: bool,
    /// Vertical position in the parent: 0 = fully shown, -height = hidden.
    offset: i32,
    x: i32,
    specs: Vec<Spec>,
    layout: Layout,
    /// x of the layout inside the bar (centred when docked).
    origin: i32,
    hover: Option<Item>,
    pressed: Option<Item>,
    tracking: bool,
    hint: Option<HWND>,
}

impl Bar {
    pub fn create(parent: HWND) -> Result<Bar> {
        let hwnd = create_child(parent, "SafeRdpBar")?;
        attach(
            hwnd,
            BarState {
                parent,
                model: BarModel::default(),
                floating: false,
                pinned: false,
                keep: false,
                menu_open: false,
                show: true,
                offset: 0,
                x: 0,
                specs: Vec::new(),
                layout: Layout::default(),
                origin: 0,
                hover: None,
                pressed: None,
                tracking: false,
                hint: None,
            },
        );
        let bar = Bar { hwnd };
        bar.relayout();
        Ok(bar)
    }

    fn with<R>(&self, f: impl FnOnce(&mut BarState) -> R) -> Option<R> {
        with_state(self.hwnd, f)
    }

    /// Bar height at the current DPI.
    pub fn height(&self) -> i32 {
        scale(BAR_HEIGHT, dpi_of(self.hwnd))
    }

    /// Height the bar takes from the top of the window (0 while floating).
    pub fn docked_height(&self) -> i32 {
        if self.with(|s| s.floating).unwrap_or(false) { 0 } else { self.height() }
    }

    pub fn set_model(&self, model: &BarModel) {
        let hwnd = self.hwnd;
        self.with(|s| {
            if s.model != *model {
                let relayout = specs(model, s.floating, s.pinned) != s.specs || s.model.host != model.host;
                s.model = model.clone();
                if relayout {
                    place(hwnd, s);
                }
                unsafe { InvalidateRect(hwnd, null(), 0) };
            }
        });
    }

    /// Floating (full screen: slides in from the top edge) or docked (window).
    pub fn set_floating(&self, floating: bool) {
        let hwnd = self.hwnd;
        let h = self.height();
        self.with(|s| {
            if s.floating == floating {
                return;
            }
            s.floating = floating;
            s.show = !floating;
            s.offset = if floating { -h } else { 0 };
            hide_hint(s);
            unsafe {
                KillTimer(hwnd, T_ANIM);
                KillTimer(hwnd, T_HIDE);
            }
            place(hwnd, s);
        });
    }

    /// Whether the floating bar stays on screen.
    pub fn pinned(&self) -> bool {
        self.with(|s| s.pinned).unwrap_or(false)
    }

    pub fn set_pinned(&self, pinned: bool) {
        self.with(|s| s.pinned = pinned);
    }

    /// Re-measures and re-positions after the parent was resized or its DPI changed.
    pub fn relayout(&self) {
        let hwnd = self.hwnd;
        self.with(|s| place(hwnd, s));
    }

    /// Floating: slide in and hide again after `hold_ms` unless pinned or hovered.
    pub fn reveal(&self, hold_ms: u32) {
        let hwnd = self.hwnd;
        self.with(|s| {
            if !s.floating {
                return;
            }
            if !s.show {
                s.show = true;
                place(hwnd, s);
                unsafe { SetTimer(hwnd, T_ANIM, 15, None) };
            }
            arm_hide(hwnd, s, hold_ms);
        });
    }

    /// Keeps the bar on screen (and floating bars revealed) while `keep` is set.
    pub fn set_keep_visible(&self, keep: bool) {
        let changed = self.with(|s| std::mem::replace(&mut s.keep, keep) != keep).unwrap_or(false);
        if changed {
            if keep {
                self.reveal(0);
            } else {
                let hwnd = self.hwnd;
                self.with(|s| arm_hide(hwnd, s, 2000));
            }
        }
    }

    /// Opens everything the bar offers as a menu, and returns once it is closed.
    pub fn open_menu(self) {
        self.reveal(2000);
        open_menu(self.hwnd, None);
    }

    /// True if a pointer at `(x, y)` in parent coordinates, should it stay there, asks for the
    /// floating bar: it touches the top edge near the bar.
    pub fn in_reveal_zone(&self, x: i32, y: i32) -> bool {
        let m = Metrics(dpi_of(self.hwnd));
        self.with(|s| s.floating && !s.show && y <= m.px(1) && x >= s.x - m.px(80) && x < s.x + s.layout.width + m.px(80)).unwrap_or(false)
    }
}

/// Measures and positions the bar for the current parent size, mode and model.
fn place(hwnd: HWND, s: &mut BarState) {
    let dpi = dpi_of(hwnd);
    let m = Metrics(dpi);
    let h = m.px(BAR_HEIGHT);
    let (pw, _) = client_size(s.parent);
    let f = fonts(dpi);
    s.specs = specs(&s.model, s.floating, s.pinned);
    let avail = if s.floating { pw - m.px(48) } else { pw };
    s.layout = with_dc(hwnd, |dc| {
        let measure = |bold: bool, t: &str| text_size(dc, if bold { f.bold } else { f.text }, t, None).0;
        choose_layout(&s.specs, avail, m, f.icons, &s.model.host, &measure)
    });
    unsafe {
        if s.floating {
            let w = s.layout.width.min(pw).max(1);
            s.origin = 0;
            s.x = (pw - w) / 2;
            let visible = s.show || s.offset > -h;
            let flags = SWP_NOACTIVATE | if visible { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW };
            SetWindowPos(hwnd, HWND_TOP, s.x, s.offset, w, h, flags);
            let d = m.px(14);
            SetWindowRgn(hwnd, CreateRoundRectRgn(0, -d, w + 1, h + 1, d, d), 0);
        } else {
            s.offset = 0;
            s.x = 0;
            s.origin = ((pw - s.layout.width) / 2).max(0);
            SetWindowRgn(hwnd, null_mut(), 0);
            SetWindowPos(hwnd, HWND_TOP, 0, 0, pw.max(1), h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        InvalidateRect(hwnd, null(), 0);
    }
}

fn arm_hide(hwnd: HWND, s: &BarState, ms: u32) {
    unsafe {
        KillTimer(hwnd, T_HIDE);
        if s.floating && !s.pinned && !s.keep && !s.menu_open {
            SetTimer(hwnd, T_HIDE, ms.max(500), None);
        }
    }
}

fn animate(hwnd: HWND, s: &mut BarState) {
    let h = scale(BAR_HEIGHT, dpi_of(hwnd));
    let step = (h / 4).max(1);
    let target = if s.show { 0 } else { -h };
    s.offset = if s.offset < target { (s.offset + step).min(target) } else { (s.offset - step).max(target) };
    unsafe {
        SetWindowPos(hwnd, null_mut(), s.x, s.offset, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        if s.offset == target {
            KillTimer(hwnd, T_ANIM);
            if !s.show {
                ShowWindow(hwnd, SW_HIDE);
            }
        }
    }
}

/// The slot at (x, y) in a bar `height` high: none above or below it, where a captured mouse
/// can be (a press dragged off the bar is let go of there to cancel it).
fn slot_at(s: &BarState, x: i32, y: i32, height: i32) -> Option<Item> {
    if !(0..height).contains(&y) {
        return None;
    }
    s.layout.slots.iter().find(|sl| x >= s.origin + sl.x && x < s.origin + sl.x + sl.w).map(|sl| sl.item)
}

fn spec_of(s: &BarState, item: Item) -> Option<&Spec> {
    s.specs.iter().find(|sp| sp.item == item)
}

fn hide_hint(s: &mut BarState) {
    if let Some(h) = s.hint.take() {
        unsafe { DestroyWindow(h) };
    }
}

fn show_hint(hwnd: HWND, s: &mut BarState) {
    hide_hint(s);
    let Some(item) = s.hover else { return };
    let Some(slot) = s.layout.slots.iter().find(|sl| sl.item == item).copied() else { return };
    let (title, body) = hint_text(&s.model, item, s.pinned);
    let Some(h) = create_panel(s.parent, PanelKind::Hint, None, &title, &body, None) else { return };
    let m = Metrics(dpi_of(hwnd));
    let (w, ph) = panel_size(h);
    let (pw, _) = client_size(s.parent);
    let x = (s.x + s.origin + slot.x).min(pw - w - m.px(4)).max(m.px(4));
    let y = s.offset + m.px(BAR_HEIGHT) + m.px(6);
    unsafe { SetWindowPos(h, HWND_TOP, x, y, w, ph, SWP_NOACTIVATE | SWP_SHOWWINDOW) };
    s.hint = Some(h);
}

fn paint_bar(hwnd: HWND, s: &BarState) {
    let p = Painter::begin(hwnd);
    let dc = p.dc;
    let dpi = dpi_of(hwnd);
    let m = Metrics(dpi);
    let f = fonts(dpi);
    let (w, h) = (p.w, p.h);
    fill_rect(dc, &RECT { left: 0, top: 0, right: w, bottom: h }, BG);
    if s.floating {
        let d = m.px(14);
        round_rect(dc, &RECT { left: 0, top: -d, right: w, bottom: h }, d, BG, Some(BORDER));
    } else {
        line(dc, 0, h - 1, w, h - 1, BORDER);
    }
    for slot in &s.layout.slots {
        let Some(sp) = spec_of(s, slot.item) else { continue };
        let x = s.origin + slot.x;
        if sp.kind == Kind::Info {
            let mut tx = x + m.px(10);
            if s.layout.host_w > 0 {
                let r = RECT { left: tx, top: 0, right: tx + s.layout.host_w, bottom: h };
                draw_text(dc, f.bold, FG, &s.model.host, r, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                tx += s.layout.host_w + m.px(10);
            }
            let r = RECT { left: tx, top: 0, right: tx + s.layout.status_w, bottom: h };
            let status = if s.layout.short { &s.model.status_short } else { &s.model.status };
            draw_text(dc, f.text, if s.model.warn { WARN } else { FG_DIM }, status, r, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
            continue;
        }
        let r = RECT { left: x, top: m.px(4), right: x + slot.w, bottom: h - m.px(4) };
        let hover = s.hover == Some(sp.item) && sp.enabled;
        let pressed = hover && s.pressed == Some(sp.item);
        let bg = if sp.on {
            Some(if !sp.enabled {
                ACCENT_OFF
            } else if hover {
                ACCENT_HOVER
            } else {
                ACCENT
            })
        } else if pressed {
            Some(PRESSED)
        } else if hover && sp.item == Item::Disconnect {
            Some(DANGER)
        } else if hover {
            Some(HOVER)
        } else {
            None
        };
        if let Some(c) = bg {
            round_rect(dc, &r, m.px(8), c, None);
        }
        let fg = if sp.enabled { FG } else { FG_DISABLED };
        let mut cx = x + m.px(8);
        if f.icons {
            draw_glyph(dc, f.icon, fg, sp.glyph, RECT { left: cx, top: 0, right: cx + m.px(16), bottom: h });
            cx += m.px(16) + m.px(6);
        }
        if slot.label {
            let right = x + slot.w - m.px(8) - if sp.kind == Kind::Menu { m.px(12) } else { 0 };
            draw_text(dc, f.text, fg, &sp.label, RECT { left: cx, top: 0, right, bottom: h }, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
        }
        if sp.kind == Kind::Menu && f.icons {
            let right = x + slot.w - m.px(6);
            draw_glyph(
                dc,
                f.small_icon,
                if sp.enabled { FG_DIM } else { FG_DISABLED },
                G_CHEVRON,
                RECT { left: right - m.px(12), top: 0, right, bottom: h },
            );
        }
    }
    for &sx in &s.layout.seps {
        let x = s.origin + sx;
        line(dc, x, m.px(9), x, h - m.px(9), BORDER);
    }
    if let Some(frac) = s.model.progress {
        let pw = (w as f32 * frac.clamp(0.0, 1.0)) as i32;
        fill_rect(dc, &RECT { left: 0, top: h - m.px(3), right: pw, bottom: h - 1 }, INFO);
    }
}

/// The Win32 menu for `entries`, with the menus below it (null if there is no memory for it).
/// `choices`: each group between separators is a choice of one, unlike the toggles of the bar.
fn build_menu(entries: &[MenuEntry], choices: bool) -> HMENU {
    unsafe {
        let menu = CreatePopupMenu();
        for e in entries.iter().take_while(|_| !menu.is_null()) {
            let text = wide(&e.text);
            let state = if e.enabled { 0 } else { MF_GRAYED } | if e.checked { MF_CHECKED } else { 0 };
            if e.is_separator() {
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
            } else if e.sub.is_empty() {
                AppendMenuW(menu, MF_STRING | state, e.id as usize, text.as_ptr());
            } else {
                AppendMenuW(menu, MF_POPUP | state, build_menu(&e.sub, true) as usize, text.as_ptr());
            }
        }
        for group in entries.split(MenuEntry::is_separator).filter(|_| choices) {
            let ids = group.iter().map(|e| e.id as u32);
            let (first, last) = (ids.clone().min().unwrap_or(0), ids.max().unwrap_or(0));
            if let Some(c) = group.iter().find(|e| e.checked) {
                CheckMenuRadioItem(menu, first, last, c.id as u32, MF_BYCOMMAND);
            }
        }
        menu
    }
}

/// Opens the popup menu of a menu button, or that of the whole bar, and forwards the choice to
/// the parent.
fn open_menu(hwnd: HWND, item: Option<Item>) {
    let Some((parent, entries, anchor)) = with_state(hwnd, |s: &mut BarState| {
        s.menu_open = true;
        hide_hint(s);
        unsafe { KillTimer(hwnd, T_HIDE) };
        let slot = s.layout.slots.iter().find(|sl| item.is_none_or(|i| i == sl.item)).copied();
        // Below the bar, where that is once it has slid in.
        let mut pt = POINT { x: s.x + s.origin + slot.map_or(0, |sl| sl.x), y: scale(BAR_HEIGHT, dpi_of(hwnd)) };
        unsafe { ClientToScreen(s.parent, &mut pt) };
        let entries = item.map_or_else(|| bar_menu(&s.model, &s.specs, s.pinned), |i| menu_entries(&s.model, i));
        (s.parent, entries, pt)
    }) else {
        return;
    };
    let cmd = unsafe {
        let menu = build_menu(&entries, item.is_some());
        let r = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_LEFTBUTTON, anchor.x, anchor.y, 0, parent, null());
        DestroyMenu(menu);
        r
    };
    with_state(hwnd, |s: &mut BarState| {
        s.menu_open = false;
        s.pressed = None;
        if !pointer_over(hwnd) {
            s.hover = None;
            arm_hide(hwnd, s, 1500);
        }
        unsafe { InvalidateRect(hwnd, null(), 0) };
    });
    if cmd == CMD_PIN as i32 {
        activate(hwnd, Item::Pin);
    } else if cmd > 0 && cmd <= u16::MAX as i32 {
        unsafe { PostMessageW(parent, WM_COMMAND, cmd as usize, 0) };
    }
}

fn activate(hwnd: HWND, item: Item) {
    match item {
        Item::Pin => {
            with_state(hwnd, |s: &mut BarState| {
                s.pinned = !s.pinned;
                hide_hint(s);
                place(hwnd, s);
                arm_hide(hwnd, s, 2000);
            });
        }
        Item::Monitor | Item::Quality | Item::Scale => open_menu(hwnd, Some(item)),
        Item::Info => {}
        other => {
            if let (Some(cmd), Some(parent)) = (command(other), with_state(hwnd, |s: &mut BarState| s.parent)) {
                unsafe { PostMessageW(parent, WM_COMMAND, cmd as usize, 0) };
            }
        }
    }
}

unsafe extern "system" fn bar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                if with_state(hwnd, |s: &mut BarState| paint_bar(hwnd, s)).is_none() {
                    // Busy (re-entered): validate anyway and repaint later.
                    let mut ps: PAINTSTRUCT = std::mem::zeroed();
                    BeginPaint(hwnd, &mut ps);
                    EndPaint(hwnd, &ps);
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_ERASEBKGND => 1,
            WM_MOUSEMOVE => {
                let ((x, y), h) = (point(lp), client_size(hwnd).1);
                with_state(hwnd, |s: &mut BarState| {
                    if !s.tracking {
                        track_leave(hwnd);
                        s.tracking = true;
                    }
                    KillTimer(hwnd, T_HIDE);
                    let hit = slot_at(s, x, y, h);
                    if hit != s.hover {
                        s.hover = hit;
                        hide_hint(s);
                        KillTimer(hwnd, T_HINT);
                        if hit.is_some() && !s.menu_open {
                            SetTimer(hwnd, T_HINT, 450, None);
                        }
                        InvalidateRect(hwnd, null(), 0);
                    }
                });
                0
            }
            WM_MOUSELEAVE => {
                with_state(hwnd, |s: &mut BarState| {
                    s.tracking = false;
                    s.hover = None;
                    hide_hint(s);
                    KillTimer(hwnd, T_HINT);
                    arm_hide(hwnd, s, 2000);
                    InvalidateRect(hwnd, null(), 0);
                });
                0
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let ((x, y), h) = (point(lp), client_size(hwnd).1);
                with_state(hwnd, |s: &mut BarState| {
                    s.pressed = slot_at(s, x, y, h).filter(|&i| spec_of(s, i).is_some_and(|sp| sp.enabled && sp.kind != Kind::Info));
                    hide_hint(s);
                    KillTimer(hwnd, T_HINT);
                    InvalidateRect(hwnd, null(), 0);
                });
                SetCapture(hwnd);
                0
            }
            WM_LBUTTONUP => {
                let ((x, y), h) = (point(lp), client_size(hwnd).1);
                let item = with_state(hwnd, |s: &mut BarState| {
                    let pressed = s.pressed.take();
                    InvalidateRect(hwnd, null(), 0);
                    pressed.filter(|&p| slot_at(s, x, y, h) == Some(p))
                })
                .flatten();
                ReleaseCapture();
                if let Some(item) = item {
                    activate(hwnd, item);
                }
                0
            }
            WM_CAPTURECHANGED => {
                // Capture taken away mid-press (a menu, another window): that press is over, so
                // a later button-up here without a press of its own activates nothing.
                with_state(hwnd, |s: &mut BarState| {
                    if s.pressed.take().is_some() {
                        InvalidateRect(hwnd, null(), 0);
                    }
                });
                0
            }
            WM_TIMER => {
                match wp {
                    T_ANIM => {
                        with_state(hwnd, |s: &mut BarState| animate(hwnd, s));
                    }
                    T_HIDE => {
                        KillTimer(hwnd, T_HIDE);
                        with_state(hwnd, |s: &mut BarState| {
                            if !s.floating || s.pinned || s.keep || s.menu_open {
                                return;
                            }
                            if pointer_over(hwnd) {
                                SetTimer(hwnd, T_HIDE, 1000, None);
                            } else {
                                s.show = false;
                                hide_hint(s);
                                SetTimer(hwnd, T_ANIM, 15, None);
                            }
                        });
                    }
                    T_HINT => {
                        KillTimer(hwnd, T_HINT);
                        with_state(hwnd, |s: &mut BarState| show_hint(hwnd, s));
                    }
                    _ => {}
                }
                0
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => 0,
            WM_NCDESTROY => {
                with_state(hwnd, |s: &mut BarState| hide_hint(s));
                detach::<BarState>(hwnd);
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

// ---------------------------------------------------------------------------------------
// Panels: hints, toasts and the status overlay

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Info,
    Success,
    Warning,
    Error,
}

/// What a panel's button does.
#[derive(Clone, Debug, PartialEq)]
pub enum PanelAction {
    /// Show this folder in Explorer (never opens a file).
    OpenFolder(PathBuf),
    /// Posted to the parent as `WM_COMMAND`: the label, the command and whether it can be used now.
    Command(Txt, u16, bool),
}

impl PanelAction {
    fn label(&self) -> &'static str {
        match self {
            PanelAction::OpenFolder(_) => tr(Txt::OpenFolder),
            PanelAction::Command(label, ..) => tr(*label),
        }
    }

    fn enabled(&self) -> bool {
        !matches!(self, PanelAction::Command(_, _, false))
    }

    /// Whether both are the same button, usable or not.
    fn same(&self, other: &PanelAction) -> bool {
        match (self, other) {
            (PanelAction::Command(_, a, _), PanelAction::Command(_, b, _)) => a == b,
            _ => self == other,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PanelKind {
    Hint,
    Toast,
    Overlay,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    Action,
    Close,
}

const T_EXPIRE: usize = 1;
const MAX_TOASTS: usize = 4;
/// How long the overlay has to have shown a button before it takes a click, and before it takes
/// Enter: neither what was meant for the remote screen it came up over, nor what someone goes on
/// typing without looking, may press it.
const SETTLED_CLICK: Duration = Duration::from_millis(400);
const SETTLED_KEY: Duration = Duration::from_secs(2);
/// Toast and overlay text is cut to this many lines and characters before it is shown...
const MAX_TITLE_LINES: usize = 2;
const MAX_TITLE_CHARS: usize = 160;
const MAX_TEXT_LINES: usize = 6;
const MAX_TEXT_CHARS: usize = 400;
/// ...and its wrapped height to this many lines (fewer in a small window).
const MAX_TITLE_ROWS: i32 = 3;
const MAX_TEXT_ROWS: i32 = 8;

struct PanelState {
    kind: PanelKind,
    parent: HWND,
    tone: Option<Tone>,
    title: String,
    text: String,
    action: Option<PanelAction>,
    /// Since when it has had this `action`.
    since: Instant,
    w: i32,
    h: i32,
    icon_rc: RECT,
    title_rc: RECT,
    text_rc: RECT,
    action_rc: Option<RECT>,
    close_rc: Option<RECT>,
    hover: Option<Part>,
    pressed: Option<Part>,
    tracking: bool,
}

fn empty_rect() -> RECT {
    RECT { left: 0, top: 0, right: 0, bottom: 0 }
}

fn tone_glyph(kind: PanelKind, tone: Option<Tone>) -> Option<(u16, COLORREF)> {
    match tone {
        Some(Tone::Info) => Some((G_INFO, INFO)),
        Some(Tone::Success) => Some((G_CHECK, GOOD)),
        Some(Tone::Warning) => Some((G_WARN, WARN)),
        Some(Tone::Error) => Some((G_ERROR, BAD)),
        // The overlay while something is going on.
        None => (kind == PanelKind::Overlay).then_some((G_SYNC, WARN)),
    }
}

/// Computes the panel's size and part rectangles for its text, then sizes the window.
fn layout_panel(hwnd: HWND, s: &mut PanelState) {
    let dpi = dpi_of(hwnd);
    let m = Metrics(dpi);
    let f = fonts(dpi);
    let pad = m.px(if s.kind == PanelKind::Hint { 8 } else { 12 });
    let max_w = m.px(match s.kind {
        PanelKind::Hint => 320,
        PanelKind::Toast => 420,
        PanelKind::Overlay => 480,
    });
    let icon = if tone_glyph(s.kind, s.tone).is_some() && f.icons { m.px(20) } else { 0 };
    let left = pad + if icon > 0 { icon + m.px(10) } else { 0 };
    let close = if s.kind == PanelKind::Toast { m.px(28) } else { 0 };
    let wrap = (max_w - left - pad - close).max(m.px(80));
    let (tw, mut th, bw, mut bh, aw, rows) = with_dc(hwnd, |dc| {
        let (tw, th) = text_size(dc, f.bold, &s.title, Some(wrap));
        let (bw, bh) = text_size(dc, f.text, &s.text, Some(wrap));
        let aw = s.action.as_ref().map_or(0, |a| (text_size(dc, f.text, a.label(), None).0 + m.px(24)).max(m.px(80)));
        let rows = (text_size(dc, f.bold, "Ag", None).1.max(1), text_size(dc, f.text, "Ag", None).1.max(1));
        (tw.min(wrap), th, bw.min(wrap), bh, aw, rows)
    });
    if s.kind != PanelKind::Hint {
        // Whole lines only: DT_EDITCONTROL leaves out a partly visible last line.
        let (_, ph) = client_size(s.parent);
        th = th.min(rows.0 * MAX_TITLE_ROWS);
        bh = bh.min(rows.1 * (ph / 3 / rows.1).clamp(2, MAX_TEXT_ROWS));
    }
    let content = tw.max(bw).max(aw).max(if s.kind == PanelKind::Hint { 0 } else { m.px(160) });
    let mut y = pad;
    s.title_rc = RECT { left, top: y, right: left + content, bottom: y + th };
    y += th;
    if bh > 0 {
        if th > 0 {
            y += m.px(2);
        }
        s.text_rc = RECT { left, top: y, right: left + content, bottom: y + bh };
        y += bh;
    } else {
        s.text_rc = empty_rect();
    }
    s.action_rc = s.action.as_ref().map(|_| {
        y += m.px(10);
        let r = RECT { left: left + content - aw, top: y, right: left + content, bottom: y + m.px(28) };
        y += m.px(28);
        r
    });
    s.w = left + content + close + pad;
    s.h = (y + pad).max(pad * 2 + icon);
    s.icon_rc = RECT { left: pad, top: pad, right: pad + icon, bottom: pad + m.px(20) };
    s.close_rc = (close > 0).then(|| RECT { left: s.w - m.px(6) - m.px(24), top: m.px(6), right: s.w - m.px(6), bottom: m.px(30) });
    let d = m.px(12);
    unsafe {
        SetWindowPos(hwnd, null_mut(), 0, 0, s.w, s.h, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
        SetWindowRgn(hwnd, CreateRoundRectRgn(0, 0, s.w + 1, s.h + 1, d, d), 0);
        InvalidateRect(hwnd, null(), 0);
    }
}

/// Creates a hidden panel; the caller positions and shows it.
fn create_panel(parent: HWND, kind: PanelKind, tone: Option<Tone>, title: &str, text: &str, action: Option<PanelAction>) -> Option<HWND> {
    let hwnd = match create_child(parent, "SafeRdpPanel") {
        Ok(h) => h,
        Err(e) => {
            crate::log!("{e}");
            return None;
        }
    };
    attach(
        hwnd,
        PanelState {
            kind,
            parent,
            tone,
            title: title.to_string(),
            text: text.to_string(),
            action,
            since: Instant::now(),
            w: 0,
            h: 0,
            icon_rc: empty_rect(),
            title_rc: empty_rect(),
            text_rc: empty_rect(),
            action_rc: None,
            close_rc: None,
            hover: None,
            pressed: None,
            tracking: false,
        },
    );
    with_state(hwnd, |s: &mut PanelState| layout_panel(hwnd, s));
    Some(hwnd)
}

fn panel_size(hwnd: HWND) -> (i32, i32) {
    with_state(hwnd, |s: &mut PanelState| (s.w, s.h)).unwrap_or((0, 0))
}

fn paint_panel(hwnd: HWND, s: &PanelState) {
    let p = Painter::begin(hwnd);
    let dc = p.dc;
    let dpi = dpi_of(hwnd);
    let m = Metrics(dpi);
    let f = fonts(dpi);
    fill_rect(dc, &RECT { left: 0, top: 0, right: p.w, bottom: p.h }, BG_PANEL);
    round_rect(dc, &RECT { left: 0, top: 0, right: p.w, bottom: p.h }, m.px(12), BG_PANEL, Some(BORDER));
    if let (Some((glyph, color)), true) = (tone_glyph(s.kind, s.tone), f.icons) {
        draw_glyph(dc, f.icon, color, glyph, s.icon_rc);
    }
    let wrap = DT_WORDBREAK | DT_EDITCONTROL;
    draw_text(dc, f.bold, FG, &s.title, s.title_rc, wrap);
    draw_text(dc, f.text, FG_DIM, &s.text, s.text_rc, wrap);
    if let (Some(r), Some(a)) = (s.action_rc, s.action.as_ref()) {
        let (fill, fg) = match (a.enabled(), s.hover == Some(Part::Action)) {
            (false, _) => (ACCENT_OFF, FG_DISABLED),
            (true, true) => (ACCENT_HOVER, FG),
            (true, false) => (ACCENT, FG),
        };
        round_rect(dc, &r, m.px(8), fill, None);
        draw_text(dc, f.text, fg, a.label(), r, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
    }
    if let Some(r) = s.close_rc {
        if s.hover == Some(Part::Close) {
            round_rect(dc, &r, m.px(6), HOVER, None);
        }
        if f.icons {
            draw_glyph(dc, f.small_icon, FG_DIM, G_CLOSE, r);
        } else {
            draw_text(dc, f.text, FG_DIM, "×", r, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
        }
    }
}

fn part_at(s: &PanelState, x: i32, y: i32) -> Option<Part> {
    if s.action_rc.is_some_and(|r| inside(&r, x, y)) {
        Some(Part::Action)
    } else if s.close_rc.is_some_and(|r| inside(&r, x, y)) {
        Some(Part::Close)
    } else {
        None
    }
}

fn close_toast(hwnd: HWND) {
    let parent = with_state(hwnd, |s: &mut PanelState| s.parent);
    unsafe {
        DestroyWindow(hwnd);
        if let Some(p) = parent {
            PostMessageW(p, WM_CHROME, 0, 0);
        }
    }
}

fn run_action(parent: HWND, a: &PanelAction) {
    match a {
        PanelAction::OpenFolder(dir) => {
            // Explorer can take its time, and every key pressed on this PC waits for this thread
            // (the viewer's keyboard hook).
            let dir = dir.clone();
            std::thread::spawn(move || unsafe {
                CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
                let (verb, path) = (wide("explore"), wide(&dir.to_string_lossy()));
                let r = ShellExecuteW(null_mut(), verb.as_ptr(), path.as_ptr(), null(), null(), SW_SHOWNORMAL);
                if (r as isize) <= 32 {
                    crate::log!("could not open {}", dir.display());
                }
                CoUninitialize();
            });
        }
        PanelAction::Command(_, cmd, _) => unsafe {
            PostMessageW(parent, WM_COMMAND, *cmd as WPARAM, 0);
        },
    }
}

unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                if with_state(hwnd, |s: &mut PanelState| paint_panel(hwnd, s)).is_none() {
                    let mut ps: PAINTSTRUCT = std::mem::zeroed();
                    BeginPaint(hwnd, &mut ps);
                    EndPaint(hwnd, &ps);
                    InvalidateRect(hwnd, null(), 0);
                }
                0
            }
            WM_ERASEBKGND => 1,
            WM_MOUSEMOVE => {
                let (x, y) = point(lp);
                with_state(hwnd, |s: &mut PanelState| {
                    if !s.tracking {
                        track_leave(hwnd);
                        s.tracking = true;
                    }
                    let hit = part_at(s, x, y);
                    if hit != s.hover {
                        s.hover = hit;
                        InvalidateRect(hwnd, null(), 0);
                    }
                });
                0
            }
            WM_MOUSELEAVE => {
                with_state(hwnd, |s: &mut PanelState| {
                    s.tracking = false;
                    s.hover = None;
                    InvalidateRect(hwnd, null(), 0);
                });
                0
            }
            WM_LBUTTONDOWN => {
                let (x, y) = point(lp);
                with_state(hwnd, |s: &mut PanelState| {
                    let settled = s.kind != PanelKind::Overlay || s.since.elapsed() >= SETTLED_CLICK;
                    let usable = settled && s.action.as_ref().is_some_and(PanelAction::enabled);
                    s.pressed = part_at(s, x, y).filter(|&p| p != Part::Action || usable);
                });
                SetCapture(hwnd);
                0
            }
            WM_LBUTTONUP => {
                let (x, y) = point(lp);
                let clicked = with_state(hwnd, |s: &mut PanelState| {
                    let p = s.pressed.take().filter(|&p| part_at(s, x, y) == Some(p));
                    p.map(|p| (p, s.action.clone(), s.parent, s.kind))
                })
                .flatten();
                ReleaseCapture();
                if let Some((part, action, parent, kind)) = clicked {
                    if let (Part::Action, Some(a)) = (part, &action) {
                        run_action(parent, a);
                    }
                    if kind == PanelKind::Toast {
                        close_toast(hwnd);
                    }
                }
                0
            }
            WM_TIMER if wp == T_EXPIRE => {
                if pointer_over(hwnd) {
                    SetTimer(hwnd, T_EXPIRE, 1500, None);
                } else {
                    KillTimer(hwnd, T_EXPIRE);
                    close_toast(hwnd);
                }
                0
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => 0,
            WM_NCDESTROY => {
                detach::<PanelState>(hwnd);
                DefWindowProcW(hwnd, msg, wp, lp)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// Toasts, stacked at the bottom centre of the parent, newest at the bottom.
pub struct Toasts {
    parent: HWND,
    list: Vec<HWND>,
}

impl Toasts {
    pub fn new(parent: HWND) -> Toasts {
        Toasts { parent, list: Vec::new() }
    }

    /// Shows a toast. Its text may come from the host: it is cleaned and cut short here.
    pub fn show(&mut self, tone: Tone, title: &str, text: &str, action: Option<PanelAction>) {
        self.prune();
        while self.list.len() >= MAX_TOASTS {
            unsafe { DestroyWindow(self.list.remove(0)) };
        }
        let lifetime = match (tone, &action) {
            (_, Some(_)) => 12_000,
            (Tone::Warning | Tone::Error, _) => 10_000,
            _ => 6_000,
        };
        let (title, text) = panel_texts(title, text);
        if let Some(h) = create_panel(self.parent, PanelKind::Toast, Some(tone), &title, &text, action) {
            unsafe { SetTimer(h, T_EXPIRE, lifetime, None) };
            self.list.push(h);
        }
        self.relayout();
    }

    /// Drops closed toasts and re-stacks the rest (after a resize, DPI change or close).
    /// Older toasts that would reach the bar are closed, so they never cover it.
    pub fn relayout(&mut self) {
        self.prune();
        if unsafe { IsIconic(self.parent) } != 0 {
            return; // no room while minimised: keep them as they are
        }
        let (pw, ph) = client_size(self.parent);
        let m = Metrics(dpi_of(self.parent));
        let sizes: Vec<(i32, i32)> = self
            .list
            .iter()
            .rev()
            .map(|&h| {
                with_state(h, |s: &mut PanelState| layout_panel(h, s));
                panel_size(h)
            })
            .collect();
        let heights: Vec<i32> = sizes.iter().map(|&(_, th)| th).collect();
        let tops = stack(ph, m.px(24), m.px(8), m.px(BAR_HEIGHT + 8), &heights);
        let gone = self.list.len() - tops.len();
        for h in self.list.drain(..gone) {
            unsafe { DestroyWindow(h) };
        }
        for ((&h, &(w, th)), &y) in self.list.iter().rev().zip(&sizes).zip(&tops) {
            unsafe { SetWindowPos(h, HWND_TOP, (pw - w) / 2, y, w, th, SWP_NOACTIVATE | SWP_SHOWWINDOW) };
        }
    }

    fn prune(&mut self) {
        self.list.retain(|&h| unsafe { IsWindow(h) } != 0);
    }
}

/// A toast's or the overlay's title and text, cleaned and cut short.
fn panel_texts(title: &str, text: &str) -> (String, String) {
    (
        shorten(&clean_text(title, true, 4096), MAX_TITLE_LINES, MAX_TITLE_CHARS),
        shorten(&clean_text(text, true, 4096), MAX_TEXT_LINES, MAX_TEXT_CHARS),
    )
}

/// Tops of toasts stacked upwards from `margin` above the bottom of a `ph`-high parent,
/// `gap` apart (heights newest first). Only toasts that stay below `min_top` get a place,
/// except the newest: one too tall for that goes at `min_top`, or higher if it has to in
/// order to end inside the parent (never above 0), so its close button stays visible.
fn stack(ph: i32, margin: i32, gap: i32, min_top: i32, heights: &[i32]) -> Vec<i32> {
    let mut tops = Vec::with_capacity(heights.len());
    let mut y = ph - margin;
    for &h in heights {
        let top = y - h;
        if top < min_top {
            if tops.is_empty() {
                tops.push((ph - h).min(min_top).max(0));
            }
            break;
        }
        tops.push(top);
        y = top - gap;
    }
    tops
}

/// What the overlay says and offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    /// `None` while something is going on that ends by itself.
    pub tone: Option<Tone>,
    pub title: String,
    pub text: String,
    /// Its button: a `PanelAction::Command`.
    pub button: Option<PanelAction>,
}

/// A status panel centred over the remote screen (e.g. "Reconnecting...").
pub struct Overlay {
    parent: HWND,
    hwnd: Option<HWND>,
}

impl Overlay {
    pub fn new(parent: HWND) -> Overlay {
        Overlay { parent, hwnd: None }
    }

    pub fn show(&mut self, status: Status) {
        let (title, text) = panel_texts(&status.title, &status.text);
        let Status { tone, button, .. } = status;
        match self.hwnd {
            Some(h) => {
                let changed = with_state(h, |s: &mut PanelState| {
                    if (s.tone, &s.title, &s.text, &s.action) == (tone, &title, &text, &button) {
                        return false;
                    }
                    let same = matches!((&s.action, &button), (Some(a), Some(b)) if a.same(b));
                    if !same {
                        s.since = Instant::now();
                    }
                    if !same || !button.as_ref().is_some_and(PanelAction::enabled) {
                        s.pressed = None;
                    }
                    (s.tone, s.title, s.text, s.action) = (tone, title, text, button);
                    true
                });
                if changed != Some(true) {
                    return;
                }
            }
            None => self.hwnd = create_panel(self.parent, PanelKind::Overlay, tone, &title, &text, button),
        }
        self.relayout();
    }

    pub fn is_shown(&self) -> bool {
        self.hwnd.is_some()
    }

    /// The command of its button, for the keyboard (`SETTLED_KEY`).
    pub fn command(&self) -> Option<u16> {
        with_state(self.hwnd?, |s: &mut PanelState| match s.action {
            Some(PanelAction::Command(_, cmd, true)) if s.since.elapsed() >= SETTLED_KEY => Some(cmd),
            _ => None,
        })
        .flatten()
    }

    pub fn hide(&mut self) {
        if let Some(h) = self.hwnd.take() {
            unsafe { DestroyWindow(h) };
        }
    }

    pub fn relayout(&self) {
        let Some(h) = self.hwnd else { return };
        with_state(h, |s: &mut PanelState| layout_panel(h, s));
        let (pw, ph) = client_size(self.parent);
        let (w, oh) = panel_size(h);
        unsafe { SetWindowPos(h, HWND_TOP, (pw - w) / 2, (ph - oh) / 2, w, oh, SWP_NOACTIVATE | SWP_SHOWWINDOW) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_text_is_translated_with_the_same_placeholders() {
        for t in Txt::ALL {
            let (en, ko) = t.pair();
            assert!(!en.is_empty() && !ko.is_empty(), "{t:?}");
            assert_eq!(en.matches("{}").count(), ko.matches("{}").count(), "{t:?}");
        }
        assert_eq!(fill("{} of {}", &[&1, &"two"]), "1 of two");
        assert_eq!(fill("{}에 저장", &[&"C:\\x"]), "C:\\x에 저장");
        assert_eq!(fill("no args {}", &[]), "no args ");
        assert_eq!(fill("plain", &[&5]), "plain");
    }

    #[test]
    fn every_failure_has_advice() {
        use Failure::*;
        for f in [NoAnswer, NotSharing, NotFound, WrongKey, Version, NotSafeRdp, TurnedAway, NoScreen] {
            for offline in [false, true] {
                let (en, ko) = advice_text(f, offline).unwrap().pair();
                for text in [en, ko] {
                    // What happened, naming the host, and on a line of its own what to do.
                    let (what, how) = text.split_once('\n').unwrap();
                    assert!(what.contains("{}") && !how.contains("{}") && !how.contains('\n') && how.len() > 20, "{text}");
                    assert!(!text.contains("  "), "{text}");
                }
            }
            let (what, how) = advice(f, "desk", false).unwrap();
            assert!(what.contains("desk") && !what.contains('\n') && !how.is_empty());
        }
        assert_ne!(advice(NoAnswer, "desk", true), advice(NoAnswer, "desk", false));
        assert_eq!(advice(NotSharing, "desk", true), advice(NotSharing, "desk", false), "it answered: not offline");
        assert_eq!(advice(Other, "desk", true), None);
    }

    fn model() -> BarModel {
        BarModel {
            host: "desk".into(),
            status: "12 ms".into(),
            connected: true,
            monitors: vec![
                MonitorInfo { left: 0, top: 0, width: 2560, height: 1440 },
                MonitorInfo { left: 2560, top: 0, width: 1920, height: 1080 },
            ],
            monitor: 0,
            monitor_menu: Feature::Off,
            quality: 1,
            quality_menu: Feature::Off,
            downscale: 1,
            scale_menu: Feature::Off,
            sas: Feature::Off,
            clipboard: Feature::On,
            send_files: Feature::Off,
            get_files: Feature::Off,
            sound: Feature::Unavailable,
            privacy: Feature::Hidden,
            ..BarModel::default()
        }
    }

    fn measure(_bold: bool, s: &str) -> i32 {
        7 * s.chars().count() as i32
    }

    #[test]
    fn a_press_let_go_of_off_the_bar_hits_nothing() {
        let slot = Slot { item: Item::Disconnect, x: 100, w: 40, label: false };
        let s = BarState {
            parent: null_mut(),
            model: model(),
            floating: false,
            pinned: false,
            keep: false,
            menu_open: false,
            show: true,
            offset: 0,
            x: 0,
            specs: Vec::new(),
            layout: Layout { slots: vec![slot], ..Layout::default() },
            origin: 10,
            hover: None,
            pressed: None,
            tracking: false,
            hint: None,
        };
        assert_eq!(slot_at(&s, 115, 0, 40), Some(Item::Disconnect));
        assert_eq!(slot_at(&s, 149, 39, 40), Some(Item::Disconnect));
        assert_eq!(slot_at(&s, 150, 20, 40), None);
        // Captured, the mouse reports points below and above the bar too.
        assert_eq!(slot_at(&s, 120, 40, 40), None);
        assert_eq!(slot_at(&s, 120, 400, 40), None);
        assert_eq!(slot_at(&s, 120, -1, 40), None);
    }

    #[test]
    fn specs_follow_the_model() {
        let m = model();
        let items: Vec<Item> = specs(&m, false, false).iter().map(|s| s.item).collect();
        use Item::*;
        assert_eq!(items, [Info, Monitor, Quality, Scale, Sas, Clipboard, SendFiles, GetFiles, Sound, FullScreen, Disconnect]);
        let floating = specs(&m, true, true);
        assert_eq!(floating[0].item, Pin);
        assert!(floating[0].on);
        assert!(floating.iter().any(|s| s.item == Minimize), "no title bar to do it from");
        let sound = floating.iter().find(|s| s.item == Sound).unwrap();
        assert!(!sound.enabled && sound.glyph == G_MUTE);
        assert!(floating.iter().find(|s| s.item == Clipboard).unwrap().on);
        // While reconnecting session features are disabled, window controls are not.
        let offline = BarModel { connected: false, ..m };
        for s in specs(&offline, false, false) {
            assert_eq!(s.enabled, matches!(s.item, Info | FullScreen | Disconnect), "{:?}", s.item);
        }
    }

    #[test]
    fn layout_degrades_to_fit() {
        let m = model();
        let sp = specs(&m, true, false);
        let px = Metrics(96);
        let full = layout_level(&sp, 0, px, true, &m.host, &measure);
        let chosen = choose_layout(&sp, full.width, px, true, &m.host, &measure);
        assert_eq!(chosen.level, 0);
        assert!(chosen.slots.iter().filter(|s| s.item != Item::Info && s.item != Item::Pin).all(|s| s.label));
        let l1 = choose_layout(&sp, full.width - 1, px, true, &m.host, &measure);
        assert_eq!(l1.level, 1);
        assert!(l1.slots.iter().find(|s| s.item == Item::Quality).unwrap().label);
        assert!(!l1.slots.iter().find(|s| s.item == Item::Clipboard).unwrap().label);
        // Narrower: the host name goes first, then the status shrinks to the round trip.
        let l2 = layout_level(&sp, 2, px, true, &m.host, &measure);
        let l3 = choose_layout(&sp, l2.width - 1, px, true, &m.host, &measure);
        assert_eq!((l3.level, l3.host_w, l3.short), (3, 0, false));
        let l4 = layout_level(&sp, 4, px, true, &m.host, &measure);
        assert!(l4.short && l4.status_w < l3.status_w && l4.slots.iter().any(|s| s.item == Item::Info));
        let l5 = choose_layout(&sp, 10, px, true, &m.host, &measure);
        assert_eq!(l5.level, 5);
        assert!(l5.slots.iter().all(|s| s.item != Item::Info && !s.label));
        for l in [&full, &l1, &l2, &l3, &l4, &l5] {
            // Slots are ordered, never overlap and fit inside the bar.
            for w in l.slots.windows(2) {
                assert!(w[0].x + w[0].w <= w[1].x);
            }
            assert!(l.slots.last().unwrap().x + l.slots.last().unwrap().w < l.width);
        }
        // Group changes get a separator: pin | info | menus | features | window.
        assert_eq!(full.seps.len(), 4);
        // At 200% the icon-only bar is exactly twice as wide.
        let big = layout_level(&sp, 5, Metrics(192), true, &m.host, &measure);
        let small = layout_level(&sp, 5, px, true, &m.host, &measure);
        assert_eq!(big.width, small.width * 2);
        // Without the icon font every button keeps its label.
        let plain = choose_layout(&sp, 10, px, false, &m.host, &measure);
        assert!(plain.slots.iter().filter(|s| s.item != Item::Pin).all(|s| s.label));
    }

    #[test]
    fn menus_and_hints() {
        let mut m = model();
        let mon = menu_entries(&m, Item::Monitor);
        assert_eq!(mon.len(), 4);
        assert_eq!(mon[0].id, CMD_MONITOR);
        assert!(mon[0].checked && !mon[1].checked);
        assert_eq!(mon[2].id, 0);
        assert_eq!(mon[3].id, CMD_MONITOR + MONITOR_ALL as u16);
        m.monitor = MONITOR_ALL;
        assert!(menu_entries(&m, Item::Monitor)[3].checked);
        let q = menu_entries(&m, Item::Quality);
        assert_eq!(q.iter().map(|e| e.id).collect::<Vec<_>>(), [CMD_QUALITY, CMD_QUALITY + 1, CMD_QUALITY + 2]);
        assert!(q[1].checked);
        let s = menu_entries(&m, Item::Scale);
        assert_eq!(
            s.iter().map(|e| e.id).collect::<Vec<_>>(),
            [CMD_SCALE + 1, CMD_SCALE + 2, CMD_SCALE + 3, 0, CMD_VIEW_FIT, CMD_VIEW_ACTUAL]
        );
        assert!(s[4].checked && !s[5].checked, "fitted unless asked");
        m.downscale = 4;
        m.actual_size = true;
        let s = menu_entries(&m, Item::Scale);
        assert_eq!(s.len(), 7);
        assert!(s[3].checked);
        // Two choices: one checked in each group.
        assert!(!s[5].checked && s[6].checked);
        assert!(menu_entries(&m, Item::Sas).is_empty());

        let (_, body) = hint_text(&m, Item::Sound, false);
        assert!(body.ends_with(tr(Txt::NotOnHost)));
        let (title, _) = hint_text(&m, Item::Clipboard, false);
        assert!(title.ends_with(tr(Txt::On)));
        m.connected = false;
        assert!(hint_text(&m, Item::SendFiles, false).1.ends_with(tr(Txt::NeedsConnection)));
        assert!(!hint_text(&m, Item::Disconnect, false).1.contains(tr(Txt::NeedsConnection)));
        assert_eq!(command(Item::Disconnect), Some(CMD_DISCONNECT));
        assert_eq!(command(Item::Quality), None);
    }

    #[test]
    fn the_menu_has_everything_the_bar_has() {
        let m = model();
        let sp = specs(&m, true, true);
        let menu = bar_menu(&m, &sp, true);
        // One entry per button, and a separator between groups.
        let entries: Vec<&MenuEntry> = menu.iter().filter(|e| !e.is_separator()).collect();
        assert_eq!(entries.len(), sp.iter().filter(|s| s.kind != Kind::Info).count());
        assert_eq!(menu.len() - entries.len(), 3);
        assert!(!menu[0].is_separator() && !menu.last().unwrap().is_separator());
        for e in &entries {
            // Something to do or something to open, each with a text.
            assert!((e.id != 0) != !e.sub.is_empty() && !e.text.trim().is_empty(), "{e:?}");
        }
        let find = |id: u16| entries.iter().find(|e| e.id == id).unwrap();
        assert!(find(CMD_PIN).checked && find(CMD_CLIPBOARD).checked && !find(CMD_SEND_FILES).checked);
        assert!(!find(CMD_SOUND).enabled, "not available on this host");
        assert!(find(CMD_FULLSCREEN).text.ends_with("\tCtrl+Alt+Enter") && find(CMD_MINIMIZE).enabled);
        assert_eq!(entries.iter().filter(|e| !e.sub.is_empty()).count(), 3);
        // Without a session only the window's own entries are of use.
        let off = BarModel { connected: false, ..m };
        let menu = bar_menu(&off, &specs(&off, true, false), false);
        let usable: Vec<u16> = menu.iter().filter(|e| e.enabled && e.id != 0).map(|e| e.id).collect();
        assert_eq!(usable, [CMD_PIN, CMD_MINIMIZE, CMD_FULLSCREEN, CMD_DISCONNECT]);
    }

    #[test]
    fn host_text_is_cleaned_and_cut() {
        assert_eq!(clean_text("invoice\u{202e}fdp.exe", false, 255), "invoicefdp.exe");
        let tricks = " a\u{200e}\u{200f}\u{061c}\u{feff}\u{2066}b\u{2069}\u{202a}c\u{202c}\u{2067}\u{2068} ";
        assert_eq!(clean_text(tricks, false, 255), "abc");
        assert_eq!(clean_text("one\ntwo\tthree\r\u{7}\u{1b}[2J", false, 255), "one two three[2J");
        assert_eq!(clean_text("one\r\ntwo\n", true, 255), "one\ntwo");
        assert_eq!(clean_text("호스트 이름", false, 3), "호스트");
        // Joiners that emoji and some scripts need are kept.
        assert_eq!(clean_text("a\u{200d}b", false, 10), "a\u{200d}b");

        assert_eq!(shorten("short", 6, 400), "short");
        assert_eq!(shorten(&("\n".repeat(4000) + "x"), 6, 400), "x");
        assert_eq!(shorten(&format!("a{}b", "\n".repeat(4000)), 6, 400), "a\n\nb");
        let many: String = (0..20).map(|i| format!("line {i}\n\n\n")).collect();
        assert_eq!(shorten(&many, 6, 400), "line 0\n\nline 1\n\nline 2…");
        let long = shorten(&"word ".repeat(200), 6, 400);
        assert_eq!(long.chars().count(), 400);
        assert!(long.ends_with("word…"));
        let (title, text) = panel_texts(&"t".repeat(1000), &"x\n".repeat(1000));
        assert!(title.chars().count() <= MAX_TITLE_CHARS + 1 && text.lines().count() <= MAX_TEXT_LINES);
    }

    #[test]
    fn toasts_stack_below_the_bar() {
        // 600 px tall parent, 24 px margin, 8 px gap, nothing above 42 px.
        assert_eq!(stack(600, 24, 8, 42, &[100, 100]), [476, 368]);
        // The third would reach the bar: no place for it (it is closed).
        assert_eq!(stack(600, 24, 8, 42, &[200, 200, 200]), [376, 168]);
        // A newest toast too tall for the room left still shows its top and close button.
        assert_eq!(stack(600, 24, 8, 42, &[540]), [42]);
        assert_eq!(stack(600, 24, 8, 42, &[580]), [20]);
        assert_eq!(stack(100, 24, 8, 42, &[300]), [0]);
        assert!(stack(600, 24, 8, 42, &[]).is_empty());
    }

    #[test]
    fn scaling_rounds() {
        assert_eq!(scale(34, 96), 34);
        assert_eq!(scale(34, 144), 51);
        assert_eq!(scale(1, 120), 1);
        assert_eq!(scale(10, 120), 13);
    }
}
