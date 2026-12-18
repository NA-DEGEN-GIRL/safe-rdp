//! There is no secure-desktop switching to follow on macOS; this keeps the host loop portable.

pub struct DesktopFollower;

impl DesktopFollower {
    pub fn new() -> DesktopFollower {
        DesktopFollower
    }

    pub fn sync(&mut self) -> bool {
        false
    }
}
