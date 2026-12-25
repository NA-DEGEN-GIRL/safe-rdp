//! The pointer the app draws over the remote screen (the host sends only the cursor's shape):
//! a few classic shapes, white with a black outline so they show on any background.

use crate::proto::Cursor;

/// An RGBA sprite and its hot spot.
pub struct Sprite {
    pub w: usize,
    pub h: usize,
    pub hot: (usize, usize),
    pub rgba: Vec<u8>,
}

/// 'B' black, 'W' white, anything else transparent.
const ARROW: &[&str] = &[
    "B",
    "BB",
    "BWB",
    "BWWB",
    "BWWWB",
    "BWWWWB",
    "BWWWWWB",
    "BWWWWWWB",
    "BWWWWWWWB",
    "BWWWWWWWWB",
    "BWWWWWWWWWB",
    "BWWWWWWBBBBB",
    "BWWWBWWB",
    "BWWB BWWB",
    "BWB  BWWB",
    "BB    BWWB",
    "B     BWWB",
    "       BWWB",
    "       BBB",
];

const IBEAM: &[&str] = &[
    "BBBB BBBB",
    "BWWWBWWWB",
    "BBBBWBBBB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "   BWB",
    "BBBBWBBBB",
    "BWWWBWWWB",
    "BBBB BBBB",
];

const CROSS: &[&str] = &[
    "    BBB",
    "    BWB",
    "    BWB",
    "    BWB",
    "BBBBBWBBBBB",
    "BWWWWWWWWWB",
    "BBBBBWBBBBB",
    "    BWB",
    "    BWB",
    "    BWB",
    "    BBB",
];

/// Left and right; up and down is this one turned.
const SIZE_WE: &[&str] = &[
    "   BBB       BBB",
    "  BBWB       BWBB",
    " BBWWB       BWWBB",
    "BBWWWBBBBBBBBBWWWBB",
    "BWWWWWWWWWWWWWWWWWB",
    "BBWWWBBBBBBBBBWWWBB",
    " BBWWB       BWWBB",
    "  BBWB       BWBB",
    "   BBB       BBB",
];

/// From top left to bottom right; the other diagonal is this one mirrored.
const SIZE_NWSE: &[&str] = &[
    "BBBBBBBB",
    "BWWWWWWB",
    "BWWWWWBB",
    "BWWWWBB",
    "BWWWWWBB",
    "BWWBWWWBB",
    "BWBBBWWWBB",
    "BBB BBWWWBB BBB",
    "     BBWWWBBBWB",
    "      BBWWWBWWB",
    "       BBWWWWWB",
    "        BBWWWWB",
    "       BBWWWWWB",
    "       BWWWWWWB",
    "       BBBBBBBB",
];

const SIZE_ALL: &[&str] = &[
    "         BBB",
    "        BBWBB",
    "       BBWWWBB",
    "      BBWWWWWBB",
    "      BWWWWWWWB",
    "      BBBBWBBBB",
    "   BBB   BWB   BBB",
    "  BBWB   BWB   BWBB",
    " BBWWB   BWB   BWWBB",
    "BBWWWBBBBBWBBBBBWWWBB",
    "BWWWWWWWWWWWWWWWWWWWB",
    "BBWWWBBBBBWBBBBBWWWBB",
    " BBWWB   BWB   BWWBB",
    "  BBWB   BWB   BWBB",
    "   BBB   BWB   BBB",
    "      BBBBWBBBB",
    "      BWWWWWWWB",
    "      BBWWWWWBB",
    "       BBWWWBB",
    "        BBWBB",
    "         BBB",
];

const HAND: &[&str] = &[
    "     BB",
    "    BWWB",
    "    BWWB",
    "    BWWB",
    "    BWWB",
    "    BWWBBB",
    "    BWWBWWBBB",
    "    BWWBWWBWWBB",
    "    BWWBWWBWWBWB",
    "BBB BWWBWWBWWBWWB",
    "BWWBBWWWWWWWWBWWB",
    "BWWWBWWWWWWWWWWWB",
    " BWWBWWWWWWWWWWWB",
    "  BWWWWWWWWWWWWWB",
    "  BWWWWWWWWWWWWB",
    "   BWWWWWWWWWWWB",
    "    BWWWWWWWWWB",
    "    BWWWWWWWWWB",
    "     BWWWWWWWB",
    "     BWWWWWWWB",
    "     BBBBBBBBB",
];

const WAIT: &[&str] = &[
    "BBBBBBBBBBBBB",
    "BWWWWWWWWWWWB",
    "BBBBBBBBBBBBB",
    " BWWWWWWWWWB",
    " BWWWWWWWWWB",
    " BWWBWBWBWWB",
    "  BWWBWBWWB",
    "   BWWBWWB",
    "    BWWWB",
    "     BWB",
    "    BWBWB",
    "   BWWWWWB",
    "  BWWWBWWWB",
    " BWWWWWWWWWB",
    " BWWWBWBWWWB",
    " BWWBWBWBWWB",
    "BBBBBBBBBBBBB",
    "BWWWWWWWWWWWB",
    "BBBBBBBBBBBBB",
];

/// The arrow, still to be used, and a small `WAIT`.
const APP_STARTING: &[&str] = &[
    "B",
    "BB",
    "BWB",
    "BWWB",
    "BWWWB        BBBBBBBBB",
    "BWWWWB       BWWWWWWWB",
    "BWWWWWB      BBBBBBBBB",
    "BWWWWWWB      BWWWWWB",
    "BWWWWWWWB     BWBWBWB",
    "BWWWWWWWWB     BWBWB",
    "BWWWWWWWWWB     BWB",
    "BWWWWWWBBBBB   BWBWB",
    "BWWWBWWB      BWWWWWB",
    "BWWB BWWB     BWBWBWB",
    "BWB  BWWB    BBBBBBBBB",
    "BB    BWWB   BWWWWWWWB",
    "B     BWWB   BBBBBBBBB",
    "       BWWB",
    "       BBB",
];

const NO: &[&str] = &[
    "      BBBBBBB",
    "    BBBWWWWWBBB",
    "   BBWWWWWWWWWBB",
    "  BBWWWWWWWWWWWBB",
    " BBWWWWBBBBBWWWWBB",
    " BWWWWWBB  BBWWWWB",
    "BBWWWWWWBB  BBWWWBB",
    "BWWWBBWWWBB  BBWWWB",
    "BWWWBBBWWWBB  BWWWB",
    "BWWWB BBWWWBB BWWWB",
    "BWWWB  BBWWWBBBWWWB",
    "BWWWBB  BBWWWBBWWWB",
    "BBWWWBB  BBWWWWWWBB",
    " BWWWWBB  BBWWWWWB",
    " BBWWWWBBBBBWWWWBB",
    "  BBWWWWWWWWWWWBB",
    "   BBWWWWWWWWWBB",
    "    BBBWWWWWBBB",
    "      BBBBBBB",
];

const HELP: &[&str] = &[
    "B",
    "BB",
    "BWB",
    "BWWB          BBBBB",
    "BWWWB        BWWWWWB",
    "BWWWWB      BWWBBBWWB",
    "BWWWWWB     BWWB BWWB",
    "BWWWWWWB     BB  BWWB",
    "BWWWWWWWB       BWWB",
    "BWWWWWWWWB     BWWB",
    "BWWWWWWWWWB   BWWB",
    "BWWWWWWBBBBB  BWWB",
    "BWWWBWWB       BB",
    "BWWB BWWB     BWWB",
    "BWB  BWWB     BWWB",
    "BB    BWWB     BB",
    "B     BWWB",
    "       BWWB",
    "       BBB",
];

fn sprite(art: &[&str], hot: (usize, usize)) -> Sprite {
    let w = art.iter().map(|r| r.len()).max().unwrap_or(0);
    let h = art.len();
    let mut rgba = vec![0u8; w * h * 4];
    for (y, row) in art.iter().enumerate() {
        for (x, c) in row.bytes().enumerate() {
            let px = match c {
                b'B' => [0, 0, 0, 255],
                b'W' => [255, 255, 255, 255],
                _ => continue,
            };
            rgba[(y * w + x) * 4..][..4].copy_from_slice(&px);
        }
    }
    Sprite { w, h, hot, rgba }
}

/// `s` with its columns for rows: what pointed to the side points up and down.
fn turned(s: Sprite) -> Sprite {
    let mut rgba = Vec::with_capacity(s.rgba.len());
    for x in 0..s.w {
        for y in 0..s.h {
            rgba.extend_from_slice(&s.rgba[(y * s.w + x) * 4..][..4]);
        }
    }
    Sprite { w: s.h, h: s.w, hot: (s.hot.1, s.hot.0), rgba }
}

/// `s` with left and right swapped.
fn mirrored(mut s: Sprite) -> Sprite {
    for row in s.rgba.chunks_mut(s.w * 4) {
        row.as_chunks_mut::<4>().0.reverse();
    }
    s.hot.0 = s.w - 1 - s.hot.0;
    s
}

/// The sprite for `c` (`None`: draw nothing).
pub fn sprite_for(c: Cursor) -> Option<Sprite> {
    Some(match c {
        Cursor::Hidden => return None,
        Cursor::Arrow | Cursor::UpArrow => sprite(ARROW, (0, 0)),
        Cursor::IBeam => sprite(IBEAM, (4, 8)),
        Cursor::Wait => sprite(WAIT, (6, 9)),
        Cursor::Cross => sprite(CROSS, (5, 5)),
        Cursor::SizeNwse => sprite(SIZE_NWSE, (7, 7)),
        Cursor::SizeNesw => mirrored(sprite(SIZE_NWSE, (7, 7))),
        Cursor::SizeWe => sprite(SIZE_WE, (9, 4)),
        Cursor::SizeNs => turned(sprite(SIZE_WE, (9, 4))),
        Cursor::SizeAll => sprite(SIZE_ALL, (10, 10)),
        Cursor::No => sprite(NO, (9, 9)),
        Cursor::Hand => sprite(HAND, (5, 0)),
        Cursor::AppStarting => sprite(APP_STARTING, (0, 0)),
        Cursor::Help => sprite(HELP, (0, 0)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sprites_are_well_formed() {
        for c in Cursor::ALL {
            let Some(s) = sprite_for(c) else { continue };
            assert_eq!(s.rgba.len(), s.w * s.h * 4);
            assert!(s.hot.0 < s.w && s.hot.1 < s.h);
            // The hot spot is drawn (the pointer's tip is visible).
            assert_eq!(s.rgba[(s.hot.1 * s.w + s.hot.0) * 4 + 3], 255, "{c:?}");
        }
        assert!(sprite_for(Cursor::Hidden).is_none());
    }

    #[test]
    fn arrows_turn_and_mirror() {
        let px = |s: &Sprite, x: usize, y: usize| s.rgba[(y * s.w + x) * 4..][..4].to_vec();
        let (we, ns) = (sprite_for(Cursor::SizeWe).unwrap(), sprite_for(Cursor::SizeNs).unwrap());
        assert_eq!((ns.w, ns.h, ns.hot), (we.h, we.w, (4, 9)));
        assert_eq!(px(&ns, 4, 1), px(&we, 1, 4));
        let (nwse, nesw) = (sprite_for(Cursor::SizeNwse).unwrap(), sprite_for(Cursor::SizeNesw).unwrap());
        assert_eq!(px(&nesw, 14, 0), px(&nwse, 0, 0));
        assert_eq!(px(&nesw, 0, 0)[3], 0, "the other corner is empty");
    }
}
