//! macOS backend: CommonCrypto (libSystem) for random bytes, SHA-256, HMAC and AES-GCM, and the
//! Security framework's SecKey for P-256 ECDH. Both are corecrypto inside, Apple's validated
//! module.
//!
//! AES-GCM comes from `CCCryptorGCMOneshotEncrypt`/`Decrypt`, exported by libcommonCrypto since
//! macOS 10.13 but declared in its SPI header: CryptoKit, the documented alternative, is Swift only.

use super::{NONCE_LEN, PUBKEY_LEN, TAG_LEN};
use crate::bail;
use crate::platform::cf::{self, CFDataRef, CFErrorRef, CFStringRef, CFTypeRef, Cf};
use crate::util::{Result, Secret};
use std::ffi::c_void;

const K_CC_SUCCESS: i32 = 0;
const K_CC_ALGORITHM_AES: u32 = 0;
const K_CC_HMAC_ALG_SHA256: u32 = 2;
/// `CC_LONG` is 32 bits: longer inputs go in pieces.
const MAX_PIECE: usize = 1 << 30;

#[repr(C)]
struct ShaCtx {
    count: [u32; 2],
    hash: [u32; 8],
    wbuf: [u32; 16],
}

#[repr(C)]
struct HmacCtx {
    ctx: [u32; 96],
}

type SecKeyRef = *const c_void;

unsafe extern "C" {
    fn CCRandomGenerateBytes(bytes: *mut c_void, count: usize) -> i32;
    fn CC_SHA256_Init(c: *mut ShaCtx) -> i32;
    fn CC_SHA256_Update(c: *mut ShaCtx, data: *const c_void, len: u32) -> i32;
    fn CC_SHA256_Final(md: *mut u8, c: *mut ShaCtx) -> i32;
    fn CCHmacInit(c: *mut HmacCtx, alg: u32, key: *const c_void, key_len: usize);
    fn CCHmacUpdate(c: *mut HmacCtx, data: *const c_void, len: usize);
    fn CCHmacFinal(c: *mut HmacCtx, mac: *mut c_void);
    #[allow(clippy::too_many_arguments)]
    fn CCCryptorGCMOneshotEncrypt(
        alg: u32,
        key: *const c_void,
        key_len: usize,
        iv: *const c_void,
        iv_len: usize,
        aad: *const c_void,
        aad_len: usize,
        data_in: *const c_void,
        data_len: usize,
        data_out: *mut c_void,
        tag_out: *mut c_void,
        tag_len: usize,
    ) -> i32;
    #[allow(clippy::too_many_arguments)]
    fn CCCryptorGCMOneshotDecrypt(
        alg: u32,
        key: *const c_void,
        key_len: usize,
        iv: *const c_void,
        iv_len: usize,
        aad: *const c_void,
        aad_len: usize,
        data_in: *const c_void,
        data_len: usize,
        data_out: *mut c_void,
        tag_in: *const c_void,
        tag_len: usize,
    ) -> i32;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecAttrKeyType: CFStringRef;
    static kSecAttrKeyTypeECSECPrimeRandom: CFStringRef;
    static kSecAttrKeySizeInBits: CFStringRef;
    static kSecAttrKeyClass: CFStringRef;
    #[cfg(test)]
    static kSecAttrKeyClassPrivate: CFStringRef;
    static kSecAttrKeyClassPublic: CFStringRef;
    static kSecKeyAlgorithmECDHKeyExchangeStandard: CFStringRef;

    fn SecKeyCreateRandomKey(params: CFTypeRef, error: *mut CFErrorRef) -> SecKeyRef;
    fn SecKeyCreateWithData(data: CFDataRef, attrs: CFTypeRef, error: *mut CFErrorRef) -> SecKeyRef;
    fn SecKeyCopyPublicKey(key: SecKeyRef) -> SecKeyRef;
    fn SecKeyCopyExternalRepresentation(key: SecKeyRef, error: *mut CFErrorRef) -> CFDataRef;
    fn SecKeyCopyKeyExchangeResult(
        private: SecKeyRef,
        alg: CFStringRef,
        public: SecKeyRef,
        params: CFTypeRef,
        error: *mut CFErrorRef,
    ) -> CFDataRef;
}

pub fn random(buf: &mut [u8]) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    if unsafe { CCRandomGenerateBytes(buf.as_mut_ptr().cast(), buf.len()) } != K_CC_SUCCESS {
        bail!("CCRandomGenerateBytes failed");
    }
    Ok(())
}

pub fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finish()
}

pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut c = HmacCtx { ctx: [0; 96] };
    let mut out = [0u8; 32];
    unsafe {
        CCHmacInit(&mut c, K_CC_HMAC_ALG_SHA256, key.as_ptr().cast(), key.len());
        for p in parts {
            CCHmacUpdate(&mut c, p.as_ptr().cast(), p.len());
        }
        CCHmacFinal(&mut c, out.as_mut_ptr().cast());
    }
    // The context holds the key's pads.
    crate::util::wipe(unsafe { std::slice::from_raw_parts_mut(c.ctx.as_mut_ptr().cast::<u8>(), size_of::<HmacCtx>()) });
    out
}

/// Incremental SHA-256 (for file transfers).
pub struct Sha256(Box<ShaCtx>);

impl Sha256 {
    pub fn new() -> Self {
        let mut c = Box::new(ShaCtx { count: [0; 2], hash: [0; 8], wbuf: [0; 16] });
        unsafe { CC_SHA256_Init(&mut *c) };
        Sha256(c)
    }

    pub fn update(&mut self, data: &[u8]) {
        for piece in data.chunks(MAX_PIECE) {
            unsafe { CC_SHA256_Update(&mut *self.0, piece.as_ptr().cast(), piece.len() as u32) };
        }
    }

    pub fn finish(mut self) -> [u8; 32] {
        let mut out = [0u8; 32];
        unsafe { CC_SHA256_Final(out.as_mut_ptr(), &mut *self.0) };
        out
    }
}

/// A SecKey this code owns.
struct Key(Cf);

impl Key {
    fn ptr(&self) -> SecKeyRef {
        self.0.get()
    }
}

fn sec_error(what: &str, e: CFErrorRef) -> crate::util::Error {
    crate::util::Error::msg(format!("{what}: {}", unsafe { cf::take_error(e) }))
}

/// Attributes of a P-256 key of class `class`.
fn ec_attrs(class: CFStringRef) -> Cf {
    let bits = cf::number_i32(256);
    unsafe {
        cf::dictionary(&[
            (kSecAttrKeyType, kSecAttrKeyTypeECSECPrimeRandom),
            (kSecAttrKeySizeInBits, bits.get()),
            (kSecAttrKeyClass, class),
        ])
    }
}

/// Imports an EC key from its X9.63 form (04 || X || Y, then D for a private key).
fn import(x963: &[u8], class: CFStringRef) -> Result<Key> {
    let d = cf::data(x963);
    let attrs = ec_attrs(class);
    let mut err: CFErrorRef = std::ptr::null();
    let k = unsafe { SecKeyCreateWithData(d.get(), attrs.get(), &mut err) };
    match Cf::new(k) {
        Some(k) => Ok(Key(k)),
        None => Err(sec_error("importing a P-256 key", err)),
    }
}

/// Ephemeral ECDH P-256 key pair.
pub struct EcdhKey(Key);

// SecKey objects are immutable and may be used from any thread.
unsafe impl Send for EcdhKey {}

impl EcdhKey {
    pub fn generate() -> Result<Self> {
        let bits = cf::number_i32(256);
        let attrs = unsafe { cf::dictionary(&[(kSecAttrKeyType, kSecAttrKeyTypeECSECPrimeRandom), (kSecAttrKeySizeInBits, bits.get())]) };
        let mut err: CFErrorRef = std::ptr::null();
        let k = unsafe { SecKeyCreateRandomKey(attrs.get(), &mut err) };
        match Cf::new(k) {
            Some(k) => Ok(EcdhKey(Key(k))),
            None => Err(sec_error("SecKeyCreateRandomKey", err)),
        }
    }

    /// Imports a known key pair (private scalar `d`, public point `q`); used by known-answer tests.
    #[cfg(test)]
    pub fn from_private(d: &[u8; 32], q: &[u8; PUBKEY_LEN]) -> Result<Self> {
        let mut blob = [0u8; 1 + PUBKEY_LEN + 32];
        blob[0] = 4;
        blob[1..1 + PUBKEY_LEN].copy_from_slice(q);
        blob[1 + PUBKEY_LEN..].copy_from_slice(d);
        let k = import(&blob, unsafe { kSecAttrKeyClassPrivate });
        crate::util::wipe(&mut blob);
        Ok(EcdhKey(k?))
    }

    /// Uncompressed public point, X || Y (big-endian coordinates).
    pub fn public_bytes(&self) -> Result<[u8; PUBKEY_LEN]> {
        let public = Cf::new(unsafe { SecKeyCopyPublicKey(self.0.ptr()) }).ok_or("SecKeyCopyPublicKey failed")?;
        let mut err: CFErrorRef = std::ptr::null();
        let d = Cf::new(unsafe { SecKeyCopyExternalRepresentation(public.get(), &mut err) }).ok_or_else(|| sec_error("exporting the public key", err))?;
        let b = unsafe { cf::bytes(d.get()) };
        if b.len() != 1 + PUBKEY_LEN || b[0] != 4 {
            bail!("unexpected public key form ({} bytes)", b.len());
        }
        let mut out = [0u8; PUBKEY_LEN];
        out.copy_from_slice(&b[1..]);
        Ok(out)
    }

    /// ECDH shared secret with `peer`: the X coordinate, big-endian. A peer point that is not on
    /// the curve, or written with a coordinate of p or more, is refused.
    pub fn agree(&self, peer: &[u8; PUBKEY_LEN]) -> Result<Secret<32>> {
        // Checked here first: Security takes coordinates of p or more (reducing them) and stops
        // the process on a point off the curve.
        if !p256::on_curve(peer[..32].try_into().unwrap(), peer[32..].try_into().unwrap()) {
            bail!("the peer's public key is not a P-256 point");
        }
        let mut blob = [0u8; 1 + PUBKEY_LEN];
        blob[0] = 4;
        blob[1..].copy_from_slice(peer);
        let public = import(&blob, unsafe { kSecAttrKeyClassPublic })?;
        let params = cf::dictionary(&[]);
        let mut err: CFErrorRef = std::ptr::null();
        let d = Cf::new(unsafe {
            SecKeyCopyKeyExchangeResult(self.0.ptr(), kSecKeyAlgorithmECDHKeyExchangeStandard, public.ptr(), params.get(), &mut err)
        })
        .ok_or_else(|| sec_error("ECDH", err))?;
        let b = unsafe { cf::bytes(d.get()) };
        if b.len() != 32 {
            bail!("unexpected ECDH secret length {}", b.len());
        }
        let mut out = Secret::<32>::zero();
        out.0.copy_from_slice(b);
        if out.0.iter().all(|&b| b == 0) {
            bail!("degenerate ECDH secret");
        }
        Ok(out)
    }
}

/// AES-256-GCM key.
pub struct Aead(Secret<32>);

impl Aead {
    pub fn new(key: &[u8; 32]) -> Result<Self> {
        Ok(Aead(Secret(*key)))
    }

    /// Encrypts `data` in place and returns the authentication tag.
    pub fn seal(&self, nonce: &[u8; NONCE_LEN], aad: &[u8], data: &mut [u8]) -> Result<[u8; TAG_LEN]> {
        let mut tag = [0u8; TAG_LEN];
        let p = data.as_mut_ptr().cast::<c_void>();
        let st = unsafe {
            CCCryptorGCMOneshotEncrypt(
                K_CC_ALGORITHM_AES,
                self.0.0.as_ptr().cast(),
                32,
                nonce.as_ptr().cast(),
                NONCE_LEN,
                aad.as_ptr().cast(),
                aad.len(),
                p,
                data.len(),
                p,
                tag.as_mut_ptr().cast(),
                TAG_LEN,
            )
        };
        if st != K_CC_SUCCESS {
            bail!("AES-GCM encrypt failed ({st})");
        }
        Ok(tag)
    }

    /// Decrypts `data` in place; fails (and wipes `data`) if the tag does not verify.
    pub fn open(&self, nonce: &[u8; NONCE_LEN], aad: &[u8], data: &mut [u8], tag: &[u8; TAG_LEN]) -> Result<()> {
        let p = data.as_mut_ptr().cast::<c_void>();
        let st = unsafe {
            CCCryptorGCMOneshotDecrypt(
                K_CC_ALGORITHM_AES,
                self.0.0.as_ptr().cast(),
                32,
                nonce.as_ptr().cast(),
                NONCE_LEN,
                aad.as_ptr().cast(),
                aad.len(),
                p,
                data.len(),
                p,
                tag.as_ptr().cast(),
                TAG_LEN,
            )
        };
        if st != K_CC_SUCCESS {
            crate::util::wipe(data);
            bail!("record authentication failed");
        }
        Ok(())
    }
}

/// P-256 point validation for public input: plain, not constant-time, arithmetic modulo p.
mod p256 {
    /// Little-endian 64-bit limbs.
    type U256 = [u64; 4];

    const P: U256 = [0xffff_ffff_ffff_ffff, 0x0000_0000_ffff_ffff, 0, 0xffff_ffff_0000_0001];
    const B: U256 = [0x3bce_3c3e_27d2_604b, 0x651d_06b0_cc53_b0f6, 0xb3eb_bd55_7698_86bc, 0x5ac6_35d8_aa3a_93e7];

    fn from_be(b: &[u8; 32]) -> U256 {
        let mut r = [0u64; 4];
        for (i, limb) in r.iter_mut().enumerate() {
            *limb = u64::from_be_bytes(b[24 - 8 * i..32 - 8 * i].try_into().unwrap());
        }
        r
    }

    fn lt(a: &U256, b: &U256) -> bool {
        for i in (0..4).rev() {
            if a[i] != b[i] {
                return a[i] < b[i];
            }
        }
        false
    }

    /// a - b, wrapping.
    fn sub(a: &U256, b: &U256) -> U256 {
        let mut r = [0u64; 4];
        let mut borrow = 0u64;
        for i in 0..4 {
            let (d, b1) = a[i].overflowing_sub(b[i]);
            let (d, b2) = d.overflowing_sub(borrow);
            r[i] = d;
            borrow = (b1 || b2) as u64;
        }
        r
    }

    /// a + b mod p, for a, b < p.
    fn add(a: &U256, b: &U256) -> U256 {
        let mut r = [0u64; 4];
        let mut carry = 0u64;
        for i in 0..4 {
            let (s, c1) = a[i].overflowing_add(b[i]);
            let (s, c2) = s.overflowing_add(carry);
            r[i] = s;
            carry = (c1 || c2) as u64;
        }
        if carry != 0 || !lt(&r, &P) { sub(&r, &P) } else { r }
    }

    /// a * b mod p, for a, b < p: the 512-bit product reduced bit by bit.
    fn mul(a: &U256, b: &U256) -> U256 {
        let mut prod = [0u64; 8];
        for i in 0..4 {
            let mut carry = 0u128;
            for j in 0..4 {
                let t = prod[i + j] as u128 + a[i] as u128 * b[j] as u128 + carry;
                prod[i + j] = t as u64;
                carry = t >> 64;
            }
            prod[i + 4] = carry as u64;
        }
        let mut r = [0u64; 4];
        for bit in (0..512).rev() {
            // r = 2r + bit, then back below p (r < p, so 2r + 1 < 2p).
            let top = r[3] >> 63;
            for i in (1..4).rev() {
                r[i] = (r[i] << 1) | (r[i - 1] >> 63);
            }
            r[0] = (r[0] << 1) | ((prod[bit / 64] >> (bit % 64)) & 1);
            if top != 0 || !lt(&r, &P) {
                r = sub(&r, &P);
            }
        }
        r
    }

    /// Whether (x, y) is on y^2 = x^3 - 3x + b with both coordinates below p.
    pub fn on_curve(x: &[u8; 32], y: &[u8; 32]) -> bool {
        let (x, y) = (from_be(x), from_be(y));
        if !lt(&x, &P) || !lt(&y, &P) {
            return false;
        }
        let x3 = mul(&mul(&x, &x), &x);
        let three_x = add(&add(&x, &x), &x);
        let rhs = add(&sub_mod(&x3, &three_x), &B);
        mul(&y, &y) == rhs
    }

    /// a - b mod p, for a, b < p.
    fn sub_mod(a: &U256, b: &U256) -> U256 {
        // a < b means b > 0, so p - b is below p.
        if lt(a, b) { add(a, &sub(&P, b)) } else { sub(a, b) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn known_points() {
            let h = |s: &str| -> [u8; 32] { crate::util::hex_decode(s).unwrap().try_into().unwrap() };
            // The generator.
            let gx = h("6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296");
            let gy = h("4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5");
            assert!(on_curve(&gx, &gy));
            let mut off = gy;
            off[31] ^= 1;
            assert!(!on_curve(&gx, &off));
            assert!(!on_curve(&[0; 32], &[0; 32]));
            assert!(on_curve(&[0; 32], &h("66485c780e2f83d72433bd5d84a06bb6541c2af31dae871728bf856a174f93f4")));
        }
    }
}
