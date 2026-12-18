//! Key positions: Linux evdev codes (the wire's scancodes go through them) and the Mac's virtual
//! key codes (kVK_*) of an ANSI keyboard, both ways.

/// Mac virtual key codes (kVK_*) by evdev code, for an ANSI keyboard.
pub fn mac_key(evdev: u16) -> Option<u16> {
    Some(match evdev {
        1 => 0x35,  // Esc
        2 => 0x12,  // 1
        3 => 0x13,  // 2
        4 => 0x14,  // 3
        5 => 0x15,  // 4
        6 => 0x17,  // 5
        7 => 0x16,  // 6
        8 => 0x1a,  // 7
        9 => 0x1c,  // 8
        10 => 0x19, // 9
        11 => 0x1d, // 0
        12 => 0x1b, // -
        13 => 0x18, // =
        14 => 0x33, // Backspace
        15 => 0x30, // Tab
        16 => 0x0c, // Q
        17 => 0x0d, // W
        18 => 0x0e, // E
        19 => 0x0f, // R
        20 => 0x11, // T
        21 => 0x10, // Y
        22 => 0x20, // U
        23 => 0x22, // I
        24 => 0x1f, // O
        25 => 0x23, // P
        26 => 0x21, // [
        27 => 0x1e, // ]
        28 => 0x24, // Enter
        29 => 0x3b, // Left Ctrl: Control
        30 => 0x00, // A
        31 => 0x01, // S
        32 => 0x02, // D
        33 => 0x03, // F
        34 => 0x05, // G
        35 => 0x04, // H
        36 => 0x26, // J
        37 => 0x28, // K
        38 => 0x25, // L
        39 => 0x29, // ;
        40 => 0x27, // '
        41 => 0x32, // `
        42 => 0x38, // Left Shift
        43 => 0x2a, // \
        44 => 0x06, // Z
        45 => 0x07, // X
        46 => 0x08, // C
        47 => 0x09, // V
        48 => 0x0b, // B
        49 => 0x2d, // N
        50 => 0x2e, // M
        51 => 0x2b, // ,
        52 => 0x2f, // .
        53 => 0x2c, // /
        54 => 0x3c, // Right Shift
        55 => 0x43, // Keypad *
        56 => 0x3a, // Left Alt: Option
        57 => 0x31, // Space
        58 => 0x39, // Caps Lock
        59 => 0x7a, // F1
        60 => 0x78, // F2
        61 => 0x63, // F3
        62 => 0x76, // F4
        63 => 0x60, // F5
        64 => 0x61, // F6
        65 => 0x62, // F7
        66 => 0x64, // F8
        67 => 0x65, // F9
        68 => 0x6d, // F10
        69 => 0x47, // Num Lock: Keypad Clear
        70 => 0x6b, // Scroll Lock: F14, as Apple keyboards place it
        71 => 0x59, // Keypad 7
        72 => 0x5b, // Keypad 8
        73 => 0x5c, // Keypad 9
        74 => 0x4e, // Keypad -
        75 => 0x56, // Keypad 4
        76 => 0x57, // Keypad 5
        77 => 0x58, // Keypad 6
        78 => 0x45, // Keypad +
        79 => 0x53, // Keypad 1
        80 => 0x54, // Keypad 2
        81 => 0x55, // Keypad 3
        82 => 0x52, // Keypad 0
        83 => 0x41, // Keypad .
        86 => 0x0a, // ISO key beside Left Shift
        87 => 0x67, // F11
        88 => 0x6f, // F12
        96 => 0x4c, // Keypad Enter
        97 => 0x3e, // Right Ctrl
        98 => 0x4b, // Keypad /
        99 => 0x69, // Print Screen: F13
        100 => 0x3d, // Right Alt: Right Option
        102 => 0x73, // Home
        103 => 0x7e, // Up
        104 => 0x74, // Page Up
        105 => 0x7b, // Left
        106 => 0x7c, // Right
        107 => 0x77, // End
        108 => 0x7d, // Down
        109 => 0x79, // Page Down
        110 => 0x72, // Insert: Help
        111 => 0x75, // Delete (forward)
        113 => 0x4a, // Mute
        114 => 0x49, // Volume Down
        115 => 0x48, // Volume Up
        117 => 0x51, // Keypad =
        119 => 0x71, // Pause: F15
        125 => 0x37, // Left Win: Command
        126 => 0x36, // Right Win: Right Command
        183 => 0x69, // F13
        184 => 0x6b, // F14
        185 => 0x71, // F15
        186 => 0x6a, // F16
        187 => 0x40, // F17
        188 => 0x4f, // F18
        189 => 0x50, // F19
        190 => 0x5a, // F20
        _ => return None,
    })
}

/// The evdev code of a Mac key, if the wire has one (the reverse of `mac_key`; Print Screen,
/// Scroll Lock and Pause are F13 to F15 there, as on Apple keyboards).
pub fn evdev_of(mac: u16) -> Option<u16> {
    (1..=126u16).find(|&e| mac_key(e) == Some(mac)).or_else(|| (183..=190u16).find(|&e| mac_key(e) == Some(mac)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_ways() {
        for evdev in 1..=126u16 {
            if let Some(m) = mac_key(evdev) {
                assert_eq!(evdev_of(m), Some(evdev), "evdev {evdev}");
            }
        }
        assert_eq!(evdev_of(0x00), Some(30)); // A
        assert_eq!(evdev_of(0x37), Some(125)); // Command: Win
    }
}
