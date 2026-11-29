//! Pre-shared key format (portable). Storage is per platform (`platform::keystore`).
//!
//! The key is 32 random bytes, written as `srdp1-` + 64 hex digits. It is never derived
//! from a password, so the handshake cannot be attacked offline with a dictionary.

use crate::bail;
use crate::util::{Result, Secret, hex_decode_into, hex_encode, hex_push, wipe};

pub const KEY_PREFIX: &str = "srdp1-";
/// What the fingerprint is an HMAC of. The handshake only ever feeds HMAC under the key a
/// 32-byte ECDH secret, which this can never be.
#[cfg_attr(not(windows), allow(dead_code))] // compared with the service's key
const FINGERPRINT_LABEL: &[u8] = b"safe-rdp/1 key fingerprint";

pub fn generate() -> Result<Secret<32>> {
    let mut k = Secret::<32>::zero();
    crate::crypto::random(&mut k.0)?;
    Ok(k)
}

/// The key as text, for the caller to wipe. Written where it stays: nothing of it is left in a
/// string freed on the way.
pub fn format_key(k: &Secret<32>) -> String {
    let mut s = String::with_capacity(KEY_PREFIX.len() + 64);
    s.push_str(KEY_PREFIX);
    hex_push(&mut s, &k.0);
    s
}

/// Longest address `pairing_text` adds: with the key it stays within what `key qr` and the
/// launcher put in a QR code (version 10 at level M holds 213 bytes).
pub const MAX_PAIRING_ADDRESS: usize = 128;

/// Whether `a` can follow the key in a pairing code: a host name or IPv4 address and an optional
/// `:port`, in plain host characters only (no '@', no spaces), so the app splits it off as it is.
pub fn valid_pairing_address(a: &str) -> bool {
    let (host, port) = match a.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (a, None),
    };
    !host.is_empty()
        && a.len() <= MAX_PAIRING_ADDRESS
        && !host.starts_with(['-', '.'])
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
        && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|p| p != 0) && p.bytes().all(|b| b.is_ascii_digit()))
}

/// What the Android app scans: the key, followed by `@<address>` when where to reach this PC is
/// known (`srdp1-<hex>@pc.example.ts.net`), so that one scan stores the key and adds the host. The
/// address is no secret; one `valid_pairing_address` refuses is left out. For the caller to wipe,
/// and written where it stays, as `format_key` does.
pub fn pairing_text(k: &Secret<32>, address: Option<&str>) -> String {
    let address = address.filter(|a| valid_pairing_address(a));
    let mut s = String::with_capacity(KEY_PREFIX.len() + 64 + 1 + address.map_or(0, str::len));
    s.push_str(KEY_PREFIX);
    hex_push(&mut s, &k.0);
    if let Some(a) = address {
        s.push('@');
        s.push_str(a);
    }
    s
}

/// Reads key text; a pairing code's `@<address>` (`pairing_text`) is no part of the key and is
/// ignored, so the text of a scanned code can be pasted as it is.
pub fn parse_key(s: &str) -> Result<Secret<32>> {
    let s = s.trim();
    let s = s.split_once('@').map_or(s, |(key, _)| key);
    let Some(hex) = s.strip_prefix(KEY_PREFIX) else {
        bail!("not a safe-rdp key (expected '{KEY_PREFIX}...'; create one with `safe-rdp keygen`)");
    };
    if !hex.len().is_multiple_of(2) || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("key is not valid hex");
    }
    // Decoded where it stays: a buffer on the way would be freed with the key in it.
    let mut k = Secret::<32>::zero();
    if !hex_decode_into(hex, &mut k.0) {
        bail!("key must be 32 bytes");
    }
    Ok(k)
}

/// A non-secret name for a key, to tell whether two places hold the same one: the first 8
/// bytes of HMAC-SHA256(key, label) as 16 lowercase hex digits. Nothing about the key can be
/// learnt from it.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn fingerprint(k: &Secret<32>) -> String {
    hex_encode(&crate::crypto::hmac_sha256(&k.0, &[FINGERPRINT_LABEL])[..8])
}

/// Whether `s` is written the way `fingerprint` writes one.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_fingerprint(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reads a key from a text file containing `srdp1-...`.
pub fn load_key_file(path: &str) -> Result<Secret<32>> {
    let mut text = std::fs::read_to_string(path).map_err(|e| format!("cannot read key file {path}: {e}"))?;
    let k = parse_key(&text);
    unsafe { wipe(text.as_bytes_mut()) };
    k
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_text_roundtrip() {
        let k = generate().unwrap();
        let s = format_key(&k);
        assert!(s.starts_with(KEY_PREFIX) && s.len() == KEY_PREFIX.len() + 64);
        assert_eq!(parse_key(&format!("  {s}\r\n")).unwrap().0, k.0);
        assert!(parse_key("hunter2").is_err());
        assert!(parse_key("srdp1-abcd").is_err());
    }

    #[test]
    fn pairing_codes_carry_the_key_and_an_address() {
        let k = generate().unwrap();
        let plain = format_key(&k);
        assert_eq!(pairing_text(&k, None), plain);
        let code = pairing_text(&k, Some("pc.example.ts.net"));
        assert_eq!(code, format!("{plain}@pc.example.ts.net"));
        assert_eq!(parse_key(&code).unwrap().0, k.0);
        assert_eq!(pairing_text(&k, Some("100.64.0.7:47301")), format!("{plain}@100.64.0.7:47301"));
        // What the app could not take as an address is left out rather than sent.
        for bad in ["", "pc example", "a@b", "-pc", ".pc", "pc:", "pc:0", "pc:70000", "pc:+80", "fd7a::1", "pc/x", "ü.example"] {
            assert!(!valid_pairing_address(bad), "{bad}");
            assert_eq!(pairing_text(&k, Some(bad)), plain, "{bad}");
        }
        let long = "a".repeat(MAX_PAIRING_ADDRESS + 1);
        assert_eq!(pairing_text(&k, Some(&long)), plain);
        // The longest one still fits the QR codes that show it.
        let longest = "a".repeat(MAX_PAIRING_ADDRESS - 6) + ":47301";
        let code = pairing_text(&k, Some(&longest));
        assert!(code.ends_with(&longest));
        assert!(crate::qr::encode(code.as_bytes(), crate::qr::Ecc::M).is_ok());
    }

    #[test]
    fn fingerprints_name_keys_without_revealing_them() {
        let mut k = Secret::<32>::zero();
        for (i, b) in k.0.iter_mut().enumerate() {
            *b = i as u8;
        }
        // Fixed for good: the service records it and later versions compare with it.
        assert_eq!(fingerprint(&k), "891d3768f5c4f960");
        let other = generate().unwrap();
        let fp = fingerprint(&other);
        assert!(is_fingerprint(&fp), "{fp}");
        assert_eq!(fp, fingerprint(&other));
        assert_ne!(fp, fingerprint(&k));
        for bad in ["", "891d3768f5c4f96", "891d3768f5c4f9600", "891D3768F5C4F960", "891d3768f5c4f96g", "891d3768 5c4f960"] {
            assert!(!is_fingerprint(bad), "{bad}");
        }
    }
}
