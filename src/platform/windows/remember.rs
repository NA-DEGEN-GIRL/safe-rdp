//! What the viewer remembers of each host it showed: where its window was, and what was chosen on
//! its bar. `%APPDATA%\safe-rdp\viewer.txt` has a line per host, the latest first:
//!
//! `192.0.2.7;window=80,60,1280,760,0;fullscreen=1;pinned=0;actual=0;quality=2;downscale=1;monitor=254`
//!
//! The viewer writes it when its window closes. It takes back only what the command line does not
//! say: the window's place, the pin and the view. The rest the launcher shows among its options
//! once the host is picked, and passes on. What was turned on for the clipboard, the sound and the
//! privacy screen is not kept: each session has to be asked for those.

use super::launcher::{read_data_file, valid_host, write_data_file};
use crate::proto::{MONITOR_DEFAULT, QUALITY_DEFAULT};
use std::fmt;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const FILE: &str = "viewer.txt";
/// Hosts remembered at most.
const MAX_HOSTS: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub struct Remembered {
    pub place: Option<Place>,
    pub fullscreen: bool,
    /// The full-screen bar stays on screen.
    pub pinned: bool,
    /// The remote screen is shown 1:1 rather than fitted to the window.
    pub actual: bool,
    /// What the user chose, as the hello has it (`proto::QUALITY_DEFAULT`, `proto::MONITOR_DEFAULT`: nothing).
    pub quality: u8,
    pub downscale: u8,
    pub monitor: u8,
}

impl Default for Remembered {
    fn default() -> Self {
        let (quality, downscale, monitor) = (QUALITY_DEFAULT, 1, MONITOR_DEFAULT);
        Remembered { place: None, fullscreen: false, pinned: false, actual: false, quality, downscale, monitor }
    }
}

impl Remembered {
    fn line(&self, host: &str) -> String {
        let place = self.place.map(|p| format!(";window={p}")).unwrap_or_default();
        let flags = [("fullscreen", self.fullscreen), ("pinned", self.pinned), ("actual", self.actual)];
        let flags: String = flags.iter().map(|(name, on)| format!(";{name}={}", *on as u8)).collect();
        format!("{host}{place}{flags};quality={};downscale={};monitor={}", self.quality, self.downscale, self.monitor)
    }

    /// Reads a host's line; unknown names and values that make no sense are passed over.
    fn parse(line: &str) -> Option<(&str, Remembered)> {
        let mut parts = line.trim().split(';');
        let host = parts.next().filter(|h| valid_host(h))?;
        let mut r = Remembered::default();
        for (name, value) in parts.filter_map(|p| p.split_once('=')) {
            match (name, value.parse::<u8>()) {
                ("window", _) => r.place = Place::parse(value),
                ("fullscreen", Ok(n)) => r.fullscreen = n == 1,
                ("pinned", Ok(n)) => r.pinned = n == 1,
                ("actual", Ok(n)) => r.actual = n == 1,
                ("quality", Ok(n)) => r.quality = n,
                ("downscale", Ok(n)) => r.downscale = n,
                ("monitor", Ok(n)) => r.monitor = n,
                _ => {}
            }
        }
        Some((host, r))
    }
}

/// Everything remembered, by host, the latest first.
pub fn all() -> Vec<(String, Remembered)> {
    read_data_file(FILE).lines().filter_map(Remembered::parse).map(|(host, r)| (host.to_string(), r)).collect()
}

/// What is remembered of `host`, as the viewer is told it on its command line.
pub fn recall(host: &str) -> Option<Remembered> {
    all().into_iter().find(|(h, _)| h.eq_ignore_ascii_case(host)).map(|(_, r)| r)
}

pub fn remember(host: &str, r: &Remembered) {
    if valid_host(host) {
        write_data_file(FILE, &changed(&read_data_file(FILE), |h| !h.eq_ignore_ascii_case(host), Some(r.line(host))));
    }
}

/// Forgets the hosts for which `is` holds.
pub fn forget(is: impl Fn(&str) -> bool) {
    let old = read_data_file(FILE);
    let new = changed(&old, |h| !is(h), None);
    if new != old {
        write_data_file(FILE, &new);
    }
}

/// The file with `first` before those of its lines whose host is to `stay`.
fn changed(text: &str, stay: impl Fn(&str) -> bool, first: Option<String>) -> String {
    let others = text.lines().filter(|l| Remembered::parse(l).is_some_and(|(h, _)| stay(h))).map(str::to_string);
    first.into_iter().chain(others).take(MAX_HOSTS).map(|l| l + "\n").collect()
}

/// Where a window is, as `WINDOWPLACEMENT` has it: its place while it is neither maximised nor
/// minimised, and whether it is maximised. In the files: `x,y,width,height,maximised`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    pub maximized: bool,
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{},{},{},{},{}", self.x, self.y, self.w, self.h, self.maximized as u8)
    }
}

impl From<&WINDOWPLACEMENT> for Place {
    fn from(p: &WINDOWPLACEMENT) -> Place {
        let r = &p.rcNormalPosition;
        let maximized =
            p.showCmd == SW_SHOWMAXIMIZED as u32 || p.showCmd == SW_SHOWMINIMIZED as u32 && p.flags & WPF_RESTORETOMAXIMIZED != 0;
        Place { x: r.left, y: r.top, w: r.right - r.left, h: r.bottom - r.top, maximized }
    }
}

impl Place {
    pub fn parse(s: &str) -> Option<Place> {
        // (No screen reaches beyond what 16 bits hold.)
        let n = s.split(',').map(|n| n.trim().parse::<i16>().map(i32::from)).collect::<Result<Vec<_>, _>>().ok()?;
        let [x, y, w, h, maximized] = n[..] else { return None };
        (w > 0 && h > 0).then_some(Place { x, y, w, h, maximized: maximized == 1 })
    }

    pub fn of(hwnd: HWND) -> Place {
        let mut p: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        p.length = size_of::<WINDOWPLACEMENT>() as u32;
        unsafe { GetWindowPlacement(hwnd, &mut p) };
        Place::from(&p)
    }

    /// Puts a window that is still hidden there, or as near as the screens of today allow.
    /// Whoever shows it maximises it, if it is to be.
    pub fn apply(&self, hwnd: HWND) {
        unsafe {
            let mut p: WINDOWPLACEMENT = std::mem::zeroed();
            p.length = size_of::<WINDOWPLACEMENT>() as u32;
            p.showCmd = SW_HIDE as u32;
            p.rcNormalPosition = RECT { left: self.x, top: self.y, right: self.x + self.w, bottom: self.y + self.h };
            // Twice: on its way to a screen of another scale the window is resized for that.
            for _ in 0..2 {
                SetWindowPlacement(hwnd, &p);
            }
            let mut r: RECT = std::mem::zeroed();
            GetWindowRect(hwnd, &mut r);
            let on_screen = |(x, y)| !MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL).is_null();
            if grips(&r).into_iter().all(on_screen) {
                return;
            }
            let r = moved_into(&r, &work_area(hwnd));
            for _ in 0..2 {
                SetWindowPos(hwnd, null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }
}

/// What has to be on a screen for a window at `r` to be used and moved with the mouse: both ends
/// of its title bar and its lower edge.
fn grips(r: &RECT) -> [(i32, i32); 3] {
    const IN: i32 = 16;
    [(r.left + IN, r.top + IN), (r.right - IN, r.top + IN), ((r.left + r.right) / 2, r.bottom - IN)]
}

/// `r` moved, and made smaller if need be, to lie in `area`.
fn moved_into(r: &RECT, area: &RECT) -> RECT {
    let (w, h) = ((r.right - r.left).min(area.right - area.left), (r.bottom - r.top).min(area.bottom - area.top));
    let (x, y) = (r.left.clamp(area.left, area.right - w), r.top.clamp(area.top, area.bottom - h));
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

/// The screen the window is on, or nearest to, without its taskbar.
fn work_area(hwnd: HWND) -> RECT {
    unsafe {
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
        mi.rcWork
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_brings_back_what_it_was_made_of() {
        let r = Remembered {
            place: Some(Place { x: -1900, y: 40, w: 1280, h: 760, maximized: true }),
            fullscreen: true,
            pinned: false,
            actual: true,
            quality: 2,
            downscale: 3,
            monitor: 0xff,
        };
        let line = r.line("192.0.2.7:47000");
        assert_eq!(line, "192.0.2.7:47000;window=-1900,40,1280,760,1;fullscreen=1;pinned=0;actual=1;quality=2;downscale=3;monitor=255");
        assert_eq!(Remembered::parse(&line), Some(("192.0.2.7:47000", r)));
        assert_eq!(Remembered::parse(&Remembered::default().line("pc")), Some(("pc", Remembered::default())));
        // Nonsense counts as nothing said, and a host has to look like one.
        let odd = "pc;window=1,2,3;fullscreen=yes;pinned=7;quality=-1;downscale;later=1;monitor=2\r";
        assert_eq!(Remembered::parse(odd), Some(("pc", Remembered { monitor: 2, ..Remembered::default() })));
        for bad in ["", ";window=1,2,3,4,0", "--key;pinned=1", "a b;pinned=1"] {
            assert_eq!(Remembered::parse(bad), None, "{bad}");
        }
        for bad in ["", "1,2,3,4", "1,2,3,4,0,0", "1,2,0,4,0", "1,2,3,-4,0", "99999,2,3,4,0", "a,2,3,4,0"] {
            assert_eq!(Place::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_latest_host_comes_first_and_old_ones_drop_out() {
        let line = |host: &str| Remembered::default().line(host);
        let hosts = |text: &str| text.lines().map(|l| Remembered::parse(l).unwrap().0.to_string()).collect::<Vec<_>>();
        let mut text = "not a line at all\n".to_string();
        for n in 0..MAX_HOSTS + 3 {
            text = changed(&text, |_| true, Some(line(&format!("pc{n}"))));
        }
        assert_eq!((hosts(&text).len(), hosts(&text)[0].as_str()), (MAX_HOSTS, "pc34"));
        assert!(!hosts(&text).contains(&"pc2".to_string()) && hosts(&text).contains(&"pc3".to_string()));
        // Again: it moves up. What a later version may add to the others' lines stays.
        let text = changed("pc1;new=5\nPC2;pinned=1\n", |h| !h.eq_ignore_ascii_case("pc2"), Some(line("pc2")));
        assert_eq!(text, format!("{}\npc1;new=5\n", line("pc2")));
        assert_eq!(changed(&text, |h| h != "pc2", None), "pc1;new=5\n");
    }

    #[test]
    fn a_window_whose_screen_is_gone_moves_to_one_that_is_there() {
        let rect = |left, top, right, bottom| RECT { left, top, right, bottom };
        let same = |a: RECT, b: RECT| assert_eq!((a.left, a.top, a.right, a.bottom), (b.left, b.top, b.right, b.bottom));
        let work = rect(0, 0, 1920, 1040);
        same(moved_into(&rect(2000, 100, 3280, 860), &work), rect(640, 100, 1920, 860));
        same(moved_into(&rect(-900, -700, 100, 0), &work), rect(0, 0, 1000, 700));
        same(moved_into(&rect(100, 100, 3100, 1900), &work), rect(0, 0, 1920, 1040));
        same(moved_into(&rect(100, 100, 900, 700), &work), rect(100, 100, 900, 700));
        // Its title bar and its lower edge, not the corners in the shadow around it.
        let on_screen = |r: RECT| grips(&r).iter().all(|&(x, y)| (0..1920).contains(&x) && (0..1080).contains(&y));
        assert!(on_screen(rect(-8, -8, 1928, 1088)) && on_screen(rect(960, 0, 1920, 1080)));
        assert!(!on_screen(rect(1000, 100, 2280, 860)) && !on_screen(rect(100, 100, 900, 1200)) && !on_screen(rect(100, -300, 900, 300)));
    }

    #[test]
    fn a_minimised_window_comes_back_as_it_was() {
        let mut p: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
        p.rcNormalPosition = RECT { left: 10, top: 20, right: 810, bottom: 620 };
        let mut at = |show: SHOW_WINDOW_CMD, flags| {
            (p.showCmd, p.flags) = (show as u32, flags);
            Place::from(&p)
        };
        assert_eq!(at(SW_SHOWNORMAL, 0), Place { x: 10, y: 20, w: 800, h: 600, maximized: false });
        assert!(at(SW_SHOWMAXIMIZED, 0).maximized && at(SW_SHOWMINIMIZED, WPF_RESTORETOMAXIMIZED).maximized);
        assert!(!at(SW_SHOWMINIMIZED, 0).maximized && !at(SW_SHOWNORMAL, WPF_RESTORETOMAXIMIZED).maximized);
    }
}
