//! Clean-room CommonCrypto (`libcommonCrypto`, re-exported by libSystem).
//!
//! Darwin hosts resolve these imports against the real CommonCrypto; Linux
//! hosts have no equivalent, so this module provides the subset iOS games
//! import: one-shot + streaming digests (MD5/SHA-1/SHA-2), HMAC, PBKDF2,
//! `CCRandomGenerateBytes` and AES (ECB/CBC/CTR/CFB/OFB) through `CCCrypt` and
//! the `CCCryptor*` object API.
//!
//! References: RFC 1321 (MD5), FIPS 180-4 (SHA), RFC 2104 (HMAC), RFC 8018
//! (PBKDF2), FIPS 197 (AES), NIST SP 800-38A (modes) and the public
//! `CommonDigest.h` / `CommonHMAC.h` / `CommonCryptor.h` /
//! `CommonKeyDerivation.h` headers for the C ABI (context sizes, enum values,
//! status codes).

use std::ffi::c_void;

// ---------------------------------------------------------------------------
// Digests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Md5 {
    h: [u32; 4],
    len: u64,
    buf: [u8; 64],
}

fn md5_k() -> &'static [u32; 64] {
    static K: std::sync::OnceLock<[u32; 64]> = std::sync::OnceLock::new();
    K.get_or_init(|| std::array::from_fn(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32))
}

impl Md5 {
    pub fn new() -> Self {
        Md5 { h: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476], len: 0, buf: [0; 64] }
    }
    fn block(h: &mut [u32; 4], b: &[u8]) {
        const S: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
            14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15,
            21, 6, 10, 15, 21,
        ];
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
        let (mut a, mut bb, mut c, mut d) = (h[0], h[1], h[2], h[3]);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((bb & c) | (!bb & d), i),
                1 => ((d & bb) | (!d & c), (5 * i + 1) % 16),
                2 => (bb ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (bb | !d), (7 * i) % 16),
            };
            let k = md5_k()[i];
            let t = d;
            d = c;
            c = bb;
            bb = bb.wrapping_add(a.wrapping_add(f).wrapping_add(k).wrapping_add(m[g]).rotate_left(S[i]));
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(bb);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
    }
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = (self.len % 64) as usize;
            let take = (64 - n).min(data.len());
            self.buf[n..n + take].copy_from_slice(&data[..take]);
            self.len = self.len.wrapping_add(take as u64);
            data = &data[take..];
            if n + take == 64 {
                let b = self.buf;
                Self::block(&mut self.h, &b);
            }
        }
    }
    pub fn finish(mut self) -> [u8; 16] {
        let bits = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.len % 64 != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_le_bytes());
        let mut out = [0u8; 16];
        for (i, w) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Sha1 {
    h: [u32; 5],
    len: u64,
    buf: [u8; 64],
}

impl Sha1 {
    pub fn new() -> Self {
        Sha1 { h: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0], len: 0, buf: [0; 64] }
    }
    fn block(h: &mut [u32; 5], b: &[u8]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut bb, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i / 20 {
                0 => ((bb & c) | (!bb & d), 0x5A827999),
                1 => (bb ^ c ^ d, 0x6ED9EBA1),
                2 => ((bb & c) | (bb & d) | (c & d), 0x8F1BBCDC),
                _ => (bb ^ c ^ d, 0xCA62C1D6u32),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = bb.rotate_left(30);
            bb = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, bb, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = (self.len % 64) as usize;
            let take = (64 - n).min(data.len());
            self.buf[n..n + take].copy_from_slice(&data[..take]);
            self.len = self.len.wrapping_add(take as u64);
            data = &data[take..];
            if n + take == 64 {
                let b = self.buf;
                Self::block(&mut self.h, &b);
            }
        }
    }
    pub fn finish(mut self) -> [u8; 20] {
        let bits = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.len % 64 != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out = [0u8; 20];
        for (i, w) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
    0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
    0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
    0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
    0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
    0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
    0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Sha256 {
    h: [u32; 8],
    len: u64,
    buf: [u8; 64],
}

impl Sha256 {
    pub fn new() -> Self {
        Sha256 {
            h: [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19],
            len: 0,
            buf: [0; 64],
        }
    }
    pub fn new224() -> Self {
        Sha256 {
            h: [0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939, 0xffc00b31, 0x68581511, 0x64f98fa7, 0xbefa4fa4],
            len: 0,
            buf: [0; 64],
        }
    }
    fn block(h: &mut [u32; 8], b: &[u8]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = *h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for (x, y) in h.iter_mut().zip(v) {
            *x = x.wrapping_add(y);
        }
    }
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = (self.len % 64) as usize;
            let take = (64 - n).min(data.len());
            self.buf[n..n + take].copy_from_slice(&data[..take]);
            self.len = self.len.wrapping_add(take as u64);
            data = &data[take..];
            if n + take == 64 {
                let b = self.buf;
                Self::block(&mut self.h, &b);
            }
        }
    }
    pub fn finish(mut self, out_len: usize) -> Vec<u8> {
        let bits = self.len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.len % 64 != 56 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out: Vec<u8> = self.h.iter().flat_map(|w| w.to_be_bytes()).collect();
        out.truncate(out_len);
        out
    }
}

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc, 0x3956c25bf348b538,
    0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118, 0xd807aa98a3030242, 0x12835b0145706fbe,
    0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2, 0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235,
    0xc19bf174cf692694, 0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5, 0x983e5152ee66dfab,
    0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4, 0xc6e00bf33da88fc2, 0xd5a79147930aa725,
    0x06ca6351e003826f, 0x142929670a0e6e70, 0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df, 0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30, 0xd192e819d6ef5218,
    0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8, 0x19a4c116b8d2d0c8, 0x1e376c085141ab53,
    0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8, 0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3, 0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b, 0xca273eceea26619c,
    0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178, 0x06f067aa72176fba, 0x0a637dc5a2c898a6,
    0x113f9804bef90dae, 0x1b710b35131c471b, 0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c, 0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Sha512 {
    h: [u64; 8],
    len: u64,
    buf: [u8; 128],
}

impl Sha512 {
    pub fn new() -> Self {
        Sha512 {
            h: [
                0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1, 0x510e527fade682d1,
                0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
            ],
            len: 0,
            buf: [0; 128],
        }
    }
    pub fn new384() -> Self {
        Sha512 {
            h: [
                0xcbbb9d5dc1059ed8, 0x629a292a367cd507, 0x9159015a3070dd17, 0x152fecd8f70e5939, 0x67332667ffc00b31,
                0x8eb44a8768581511, 0xdb0c2e0d64f98fa7, 0x47b5481dbefa4fa4,
            ],
            len: 0,
            buf: [0; 128],
        }
    }
    fn block(h: &mut [u64; 8], b: &[u8]) {
        let mut w = [0u64; 80];
        for i in 0..16 {
            let mut x = [0u8; 8];
            x.copy_from_slice(&b[i * 8..i * 8 + 8]);
            w[i] = u64::from_be_bytes(x);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = *h;
        for i in 0..80 {
            let s1 = v[4].rotate_right(14) ^ v[4].rotate_right(18) ^ v[4].rotate_right(41);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA512_K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(28) ^ v[0].rotate_right(34) ^ v[0].rotate_right(39);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for (x, y) in h.iter_mut().zip(v) {
            *x = x.wrapping_add(y);
        }
    }
    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = (self.len % 128) as usize;
            let take = (128 - n).min(data.len());
            self.buf[n..n + take].copy_from_slice(&data[..take]);
            self.len = self.len.wrapping_add(take as u64);
            data = &data[take..];
            if n + take == 128 {
                let b = self.buf;
                Self::block(&mut self.h, &b);
            }
        }
    }
    pub fn finish(mut self, out_len: usize) -> Vec<u8> {
        let bits = (self.len as u128).wrapping_mul(8);
        self.update(&[0x80]);
        while self.len % 128 != 112 {
            self.update(&[0]);
        }
        self.update(&bits.to_be_bytes());
        let mut out: Vec<u8> = self.h.iter().flat_map(|w| w.to_be_bytes()).collect();
        out.truncate(out_len);
        out
    }
}

/// A digest engine selected at runtime (HMAC / PBKDF2 PRFs).
#[derive(Clone, Copy)]
#[repr(C)]
pub enum Digest {
    Md5(Md5),
    Sha1(Sha1),
    Sha224(Sha256),
    Sha256(Sha256),
    Sha384(Sha512),
    Sha512(Sha512),
}

impl Digest {
    /// `kCCHmacAlg*` numbering: SHA1=0, MD5=1, SHA256=2, SHA384=3, SHA512=4, SHA224=5.
    pub fn for_hmac_alg(alg: u32) -> Option<Self> {
        Some(match alg {
            0 => Digest::Sha1(Sha1::new()),
            1 => Digest::Md5(Md5::new()),
            2 => Digest::Sha256(Sha256::new()),
            3 => Digest::Sha384(Sha512::new384()),
            4 => Digest::Sha512(Sha512::new()),
            5 => Digest::Sha224(Sha256::new224()),
            _ => return None,
        })
    }
    fn block_len(&self) -> usize {
        match self {
            Digest::Sha384(_) | Digest::Sha512(_) => 128,
            _ => 64,
        }
    }
    fn update(&mut self, d: &[u8]) {
        match self {
            Digest::Md5(h) => h.update(d),
            Digest::Sha1(h) => h.update(d),
            Digest::Sha224(h) | Digest::Sha256(h) => h.update(d),
            Digest::Sha384(h) | Digest::Sha512(h) => h.update(d),
        }
    }
    fn finish(self) -> Vec<u8> {
        match self {
            Digest::Md5(h) => h.finish().to_vec(),
            Digest::Sha1(h) => h.finish().to_vec(),
            Digest::Sha224(h) => h.finish(28),
            Digest::Sha256(h) => h.finish(32),
            Digest::Sha384(h) => h.finish(48),
            Digest::Sha512(h) => h.finish(64),
        }
    }
}

/// HMAC state stored inline in the guest's `CCHmacContext` (384 bytes): the
/// running inner digest plus the outer pad; the outer digest is recomputed
/// at finish.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Hmac {
    inner: Digest,
    alg: u32,
    opad: [u8; 128],
}

const _: () = assert!(std::mem::size_of::<Hmac>() <= 384);
const _: () = assert!(std::mem::size_of::<Md5>() <= 92);

impl Hmac {
    pub fn new(alg: u32, key: &[u8]) -> Option<Self> {
        let proto = Digest::for_hmac_alg(alg)?;
        let bl = proto.block_len();
        let mut k = [0u8; 128];
        if key.len() > bl {
            let mut d = proto;
            d.update(key);
            let dk = d.finish();
            k[..dk.len()].copy_from_slice(&dk);
        } else {
            k[..key.len()].copy_from_slice(key);
        }
        let mut inner = proto;
        let ipad: Vec<u8> = k[..bl].iter().map(|b| b ^ 0x36).collect();
        inner.update(&ipad);
        let mut opad = [0u8; 128];
        for (o, b) in opad.iter_mut().zip(&k[..bl]) {
            *o = b ^ 0x5c;
        }
        Some(Hmac { inner, alg, opad })
    }
    pub fn update(&mut self, d: &[u8]) {
        self.inner.update(d);
    }
    pub fn finish(self) -> Vec<u8> {
        let ih = self.inner.finish();
        let Some(mut o) = Digest::for_hmac_alg(self.alg) else { return ih };
        let bl = o.block_len();
        o.update(&self.opad[..bl]);
        o.update(&ih);
        o.finish()
    }
}

pub fn pbkdf2(prf_hmac_alg: u32, password: &[u8], salt: &[u8], rounds: u32, out: &mut [u8]) -> bool {
    let Some(base) = Hmac::new(prf_hmac_alg, password) else { return false };
    let mut block_idx = 1u32;
    let mut off = 0;
    while off < out.len() {
        let mut h = base;
        h.update(salt);
        h.update(&block_idx.to_be_bytes());
        let mut u = h.finish();
        let mut t = u.clone();
        for _ in 1..rounds.max(1) {
            let mut h = base;
            h.update(&u);
            u = h.finish();
            for (a, b) in t.iter_mut().zip(&u) {
                *a ^= b;
            }
        }
        let take = t.len().min(out.len() - off);
        out[off..off + take].copy_from_slice(&t[..take]);
        off += take;
        block_idx += 1;
    }
    true
}

// ---------------------------------------------------------------------------
// AES (FIPS 197)
// ---------------------------------------------------------------------------

const SBOX: [u8; 256] = {
    let mut s = [0u8; 256];
    let mut p: u8 = 1;
    let mut q: u8 = 1;
    loop {
        // p * 3 in GF(2^8)
        p = p ^ (p << 1) ^ if p & 0x80 != 0 { 0x1b } else { 0 };
        // q / 3
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        let x = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4);
        s[p as usize] = x ^ 0x63;
        if p == 1 {
            break;
        }
    }
    s[0] = 0x63;
    s
};

const INV_SBOX: [u8; 256] = {
    let mut inv = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        inv[SBOX[i] as usize] = i as u8;
        i += 1;
    }
    inv
};

fn xtime(x: u8) -> u8 {
    (x << 1) ^ if x & 0x80 != 0 { 0x1b } else { 0 }
}

fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    while b != 0 {
        if b & 1 != 0 {
            p ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    p
}

#[derive(Clone)]
pub struct Aes {
    rk: Vec<[u8; 16]>,
}

impl Aes {
    pub fn new(key: &[u8]) -> Option<Self> {
        let nk = match key.len() {
            16 => 4,
            24 => 6,
            32 => 8,
            _ => return None,
        };
        let nr = nk + 6;
        let total = 4 * (nr + 1);
        let mut w: Vec<[u8; 4]> = Vec::with_capacity(total);
        for i in 0..nk {
            w.push([key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]]);
        }
        let mut rcon = 1u8;
        for i in nk..total {
            let mut t = w[i - 1];
            if i % nk == 0 {
                t = [SBOX[t[1] as usize] ^ rcon, SBOX[t[2] as usize], SBOX[t[3] as usize], SBOX[t[0] as usize]];
                rcon = xtime(rcon);
            } else if nk > 6 && i % nk == 4 {
                t = [SBOX[t[0] as usize], SBOX[t[1] as usize], SBOX[t[2] as usize], SBOX[t[3] as usize]];
            }
            let p = w[i - nk];
            w.push([p[0] ^ t[0], p[1] ^ t[1], p[2] ^ t[2], p[3] ^ t[3]]);
        }
        let rk = w
            .chunks(4)
            .map(|c| {
                let mut k = [0u8; 16];
                for (j, word) in c.iter().enumerate() {
                    k[j * 4..j * 4 + 4].copy_from_slice(word);
                }
                k
            })
            .collect();
        Some(Aes { rk })
    }

    pub fn encrypt_block(&self, b: &mut [u8; 16]) {
        let nr = self.rk.len() - 1;
        xor16(b, &self.rk[0]);
        for r in 1..=nr {
            for x in b.iter_mut() {
                *x = SBOX[*x as usize];
            }
            // ShiftRows (column-major state)
            let s = *b;
            for c in 0..4 {
                for row in 0..4 {
                    b[c * 4 + row] = s[((c + row) % 4) * 4 + row];
                }
            }
            if r != nr {
                for c in 0..4 {
                    let col = [b[c * 4], b[c * 4 + 1], b[c * 4 + 2], b[c * 4 + 3]];
                    b[c * 4] = xtime(col[0]) ^ (xtime(col[1]) ^ col[1]) ^ col[2] ^ col[3];
                    b[c * 4 + 1] = col[0] ^ xtime(col[1]) ^ (xtime(col[2]) ^ col[2]) ^ col[3];
                    b[c * 4 + 2] = col[0] ^ col[1] ^ xtime(col[2]) ^ (xtime(col[3]) ^ col[3]);
                    b[c * 4 + 3] = (xtime(col[0]) ^ col[0]) ^ col[1] ^ col[2] ^ xtime(col[3]);
                }
            }
            xor16(b, &self.rk[r]);
        }
    }

    pub fn decrypt_block(&self, b: &mut [u8; 16]) {
        let nr = self.rk.len() - 1;
        xor16(b, &self.rk[nr]);
        for r in (0..nr).rev() {
            let s = *b;
            for c in 0..4 {
                for row in 0..4 {
                    b[((c + row) % 4) * 4 + row] = s[c * 4 + row];
                }
            }
            for x in b.iter_mut() {
                *x = INV_SBOX[*x as usize];
            }
            xor16(b, &self.rk[r]);
            if r != 0 {
                for c in 0..4 {
                    let col = [b[c * 4], b[c * 4 + 1], b[c * 4 + 2], b[c * 4 + 3]];
                    for row in 0..4 {
                        b[c * 4 + row] = gmul(col[row], 14)
                            ^ gmul(col[(row + 1) % 4], 11)
                            ^ gmul(col[(row + 2) % 4], 13)
                            ^ gmul(col[(row + 3) % 4], 9);
                    }
                }
            }
        }
    }
}

fn xor16(a: &mut [u8; 16], b: &[u8; 16]) {
    for (x, y) in a.iter_mut().zip(b) {
        *x ^= y;
    }
}

// ---------------------------------------------------------------------------
// CCCryptor
// ---------------------------------------------------------------------------

pub const K_CC_SUCCESS: i32 = 0;
pub const K_CC_PARAM_ERROR: i32 = -4300;
pub const K_CC_BUFFER_TOO_SMALL: i32 = -4301;
pub const K_CC_ALIGNMENT_ERROR: i32 = -4303;
pub const K_CC_DECODE_ERROR: i32 = -4304;
pub const K_CC_UNIMPLEMENTED: i32 = -4305;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Ecb,
    Cbc,
    Cfb,
    Ctr,
    Ofb,
}

pub struct Cryptor {
    aes: Aes,
    encrypt: bool,
    mode: Mode,
    pkcs7: bool,
    iv: [u8; 16],
    pending: Vec<u8>,
    /// Keystream bytes left over in stream modes (CTR/CFB/OFB).
    ks: [u8; 16],
    ks_pos: usize,
}

impl Cryptor {
    pub fn new(encrypt: bool, mode: Mode, pkcs7: bool, key: &[u8], iv: Option<&[u8]>) -> Result<Self, i32> {
        let aes = Aes::new(key).ok_or(K_CC_PARAM_ERROR)?;
        let mut ivb = [0u8; 16];
        if let Some(iv) = iv {
            let n = iv.len().min(16);
            ivb[..n].copy_from_slice(&iv[..n]);
        }
        let stream = matches!(mode, Mode::Cfb | Mode::Ctr | Mode::Ofb);
        Ok(Cryptor { aes, encrypt, mode, pkcs7: pkcs7 && !stream, iv: ivb, pending: Vec::new(), ks: [0; 16], ks_pos: 16 })
    }

    fn is_stream(&self) -> bool {
        matches!(self.mode, Mode::Cfb | Mode::Ctr | Mode::Ofb)
    }

    pub fn output_length(&self, input: usize, last: bool) -> usize {
        if self.is_stream() {
            return input;
        }
        let total = self.pending.len() + input;
        if !last {
            // Decrypt with padding retains one block for Final.
            if !self.encrypt && self.pkcs7 && total % 16 == 0 && total > 0 {
                return total - 16;
            }
            return total / 16 * 16;
        }
        if self.encrypt && self.pkcs7 {
            (total / 16 + 1) * 16
        } else {
            total.div_ceil(16) * 16
        }
    }

    fn process_block(&mut self, blk: &mut [u8; 16]) {
        match self.mode {
            Mode::Ecb => {
                if self.encrypt {
                    self.aes.encrypt_block(blk)
                } else {
                    self.aes.decrypt_block(blk)
                }
            }
            Mode::Cbc => {
                if self.encrypt {
                    xor16(blk, &self.iv);
                    self.aes.encrypt_block(blk);
                    self.iv = *blk;
                } else {
                    let c = *blk;
                    self.aes.decrypt_block(blk);
                    xor16(blk, &self.iv);
                    self.iv = c;
                }
            }
            _ => unreachable!(),
        }
    }

    fn stream_byte(&mut self, b: u8) -> u8 {
        if self.ks_pos == 16 {
            let mut k = self.iv;
            self.aes.encrypt_block(&mut k);
            self.ks = k;
            self.ks_pos = 0;
            match self.mode {
                Mode::Ctr => {
                    for i in (0..16).rev() {
                        self.iv[i] = self.iv[i].wrapping_add(1);
                        if self.iv[i] != 0 {
                            break;
                        }
                    }
                }
                Mode::Ofb => self.iv = k,
                _ => {}
            }
        }
        let out = b ^ self.ks[self.ks_pos];
        if self.mode == Mode::Cfb {
            // Full-block CFB: the ciphertext becomes the next register.
            self.iv[self.ks_pos] = if self.encrypt { out } else { b };
        }
        self.ks_pos += 1;
        out
    }

    pub fn update(&mut self, input: &[u8]) -> Vec<u8> {
        if self.is_stream() {
            return input.iter().map(|&b| self.stream_byte(b)).collect();
        }
        self.pending.extend_from_slice(input);
        let mut keep = self.pending.len() % 16;
        if keep == 0 && !self.encrypt && self.pkcs7 && !self.pending.is_empty() {
            keep = 16;
        }
        let ready = self.pending.len() - keep;
        let mut out = self.pending[..ready].to_vec();
        self.pending.drain(..ready);
        for chunk in out.chunks_mut(16) {
            let mut b = [0u8; 16];
            b.copy_from_slice(chunk);
            self.process_block(&mut b);
            chunk.copy_from_slice(&b);
        }
        out
    }

    pub fn finish(&mut self) -> Result<Vec<u8>, i32> {
        if self.is_stream() {
            return Ok(Vec::new());
        }
        if self.encrypt {
            if self.pkcs7 {
                let pad = 16 - self.pending.len() % 16;
                let mut blk = [pad as u8; 16];
                blk[..self.pending.len()].copy_from_slice(&self.pending);
                self.pending.clear();
                self.process_block(&mut blk);
                return Ok(blk.to_vec());
            }
            if !self.pending.is_empty() {
                return Err(K_CC_ALIGNMENT_ERROR);
            }
            return Ok(Vec::new());
        }
        if self.pending.is_empty() {
            return if self.pkcs7 { Err(K_CC_DECODE_ERROR) } else { Ok(Vec::new()) };
        }
        if self.pending.len() != 16 {
            return Err(K_CC_ALIGNMENT_ERROR);
        }
        let mut blk = [0u8; 16];
        blk.copy_from_slice(&self.pending);
        self.pending.clear();
        self.process_block(&mut blk);
        if !self.pkcs7 {
            return Ok(blk.to_vec());
        }
        let pad = blk[15] as usize;
        if pad == 0 || pad > 16 || blk[16 - pad..].iter().any(|&b| b as usize != pad) {
            return Err(K_CC_DECODE_ERROR);
        }
        Ok(blk[..16 - pad].to_vec())
    }
}

// ---------------------------------------------------------------------------
// C ABI
// ---------------------------------------------------------------------------

unsafe fn slice<'a>(p: *const c_void, n: usize) -> &'a [u8] {
    if p.is_null() || n == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(p as *const u8, n)
    }
}

unsafe fn write_out(md: *mut u8, bytes: &[u8]) -> *mut u8 {
    if !md.is_null() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), md, bytes.len());
    }
    md
}

unsafe extern "C" fn cc_md5(data: *const c_void, len: u32, md: *mut u8) -> *mut u8 {
    let mut h = Md5::new();
    h.update(slice(data, len as usize));
    write_out(md, &h.finish())
}
unsafe extern "C" fn cc_md5_init(c: *mut Md5) -> i32 {
    std::ptr::write_unaligned(c, Md5::new());
    1
}
unsafe extern "C" fn cc_md5_update(c: *mut Md5, data: *const c_void, len: u32) -> i32 {
    let mut h = std::ptr::read_unaligned(c);
    h.update(slice(data, len as usize));
    std::ptr::write_unaligned(c, h);
    1
}
unsafe extern "C" fn cc_md5_final(md: *mut u8, c: *mut Md5) -> i32 {
    write_out(md, &std::ptr::read_unaligned(c).finish());
    1
}
unsafe extern "C" fn cc_sha1(data: *const c_void, len: u32, md: *mut u8) -> *mut u8 {
    let mut h = Sha1::new();
    h.update(slice(data, len as usize));
    write_out(md, &h.finish())
}
unsafe extern "C" fn cc_sha224(data: *const c_void, len: u32, md: *mut u8) -> *mut u8 {
    let mut h = Sha256::new224();
    h.update(slice(data, len as usize));
    write_out(md, &h.finish(28))
}
unsafe extern "C" fn cc_sha256(data: *const c_void, len: u32, md: *mut u8) -> *mut u8 {
    let mut h = Sha256::new();
    h.update(slice(data, len as usize));
    write_out(md, &h.finish(32))
}
unsafe extern "C" fn cc_sha384(data: *const c_void, len: u32, md: *mut u8) -> *mut u8 {
    let mut h = Sha512::new384();
    h.update(slice(data, len as usize));
    write_out(md, &h.finish(48))
}
unsafe extern "C" fn cc_sha512(data: *const c_void, len: u32, md: *mut u8) -> *mut u8 {
    let mut h = Sha512::new();
    h.update(slice(data, len as usize));
    write_out(md, &h.finish(64))
}

// Streaming SHA-1/SHA-256 contexts (CC_SHA1_CTX 96 B, CC_SHA256_CTX 104 B).
const _: () = assert!(std::mem::size_of::<Sha1>() <= 96);
const _: () = assert!(std::mem::size_of::<Sha256>() <= 104);
unsafe extern "C" fn cc_sha1_init(c: *mut Sha1) -> i32 {
    std::ptr::write_unaligned(c, Sha1::new());
    1
}
unsafe extern "C" fn cc_sha1_update(c: *mut Sha1, data: *const c_void, len: u32) -> i32 {
    let mut h = std::ptr::read_unaligned(c);
    h.update(slice(data, len as usize));
    std::ptr::write_unaligned(c, h);
    1
}
unsafe extern "C" fn cc_sha1_final(md: *mut u8, c: *mut Sha1) -> i32 {
    write_out(md, &std::ptr::read_unaligned(c).finish());
    1
}
unsafe extern "C" fn cc_sha256_init(c: *mut Sha256) -> i32 {
    std::ptr::write_unaligned(c, Sha256::new());
    1
}
unsafe extern "C" fn cc_sha256_update(c: *mut Sha256, data: *const c_void, len: u32) -> i32 {
    let mut h = std::ptr::read_unaligned(c);
    h.update(slice(data, len as usize));
    std::ptr::write_unaligned(c, h);
    1
}
unsafe extern "C" fn cc_sha256_final(md: *mut u8, c: *mut Sha256) -> i32 {
    write_out(md, &std::ptr::read_unaligned(c).finish(32));
    1
}

unsafe extern "C" fn cc_hmac(
    alg: u32,
    key: *const c_void,
    key_len: usize,
    data: *const c_void,
    data_len: usize,
    out: *mut u8,
) {
    if let Some(mut h) = Hmac::new(alg, slice(key, key_len)) {
        h.update(slice(data, data_len));
        write_out(out, &h.finish());
    }
}
unsafe extern "C" fn cc_hmac_init(ctx: *mut Hmac, alg: u32, key: *const c_void, key_len: usize) {
    if let Some(h) = Hmac::new(alg, slice(key, key_len)) {
        std::ptr::write_unaligned(ctx, h);
    }
}
unsafe extern "C" fn cc_hmac_update(ctx: *mut Hmac, data: *const c_void, len: usize) {
    let mut h = std::ptr::read_unaligned(ctx);
    h.update(slice(data, len));
    std::ptr::write_unaligned(ctx, h);
}
unsafe extern "C" fn cc_hmac_final(ctx: *mut Hmac, out: *mut u8) {
    write_out(out, &std::ptr::read_unaligned(ctx).finish());
}

/// `kCCPRFHmacAlg*` (1=SHA1 … 5=SHA512) → `kCCHmacAlg*`.
fn prf_to_hmac(prf: u32) -> Option<u32> {
    Some(match prf {
        1 => 0,
        2 => 5,
        3 => 2,
        4 => 3,
        5 => 4,
        _ => return None,
    })
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn cc_key_derivation_pbkdf(
    algorithm: u32,
    password: *const c_void,
    password_len: usize,
    salt: *const c_void,
    salt_len: usize,
    prf: u32,
    rounds: u32,
    derived: *mut u8,
    derived_len: usize,
) -> i32 {
    let Some(alg) = prf_to_hmac(prf) else { return K_CC_PARAM_ERROR };
    if algorithm != 2 || derived.is_null() {
        return K_CC_PARAM_ERROR;
    }
    let out = std::slice::from_raw_parts_mut(derived, derived_len);
    if pbkdf2(alg, slice(password, password_len), slice(salt, salt_len), rounds, out) {
        K_CC_SUCCESS
    } else {
        K_CC_PARAM_ERROR
    }
}

pub fn random_bytes(out: &mut [u8]) -> bool {
    extern "C" {
        fn getentropy(buf: *mut c_void, len: usize) -> i32;
    }
    for chunk in out.chunks_mut(256) {
        if unsafe { getentropy(chunk.as_mut_ptr() as *mut c_void, chunk.len()) } != 0 {
            return false;
        }
    }
    true
}

unsafe extern "C" fn cc_random_generate_bytes(bytes: *mut u8, count: usize) -> i32 {
    if count == 0 {
        return K_CC_SUCCESS;
    }
    if bytes.is_null() {
        return K_CC_PARAM_ERROR;
    }
    if random_bytes(std::slice::from_raw_parts_mut(bytes, count)) {
        K_CC_SUCCESS
    } else {
        -4302
    }
}

const K_CC_ALGORITHM_AES: u32 = 0;

fn mode_from_cc(mode: u32) -> Option<Mode> {
    Some(match mode {
        1 => Mode::Ecb,
        2 => Mode::Cbc,
        3 => Mode::Cfb,
        4 => Mode::Ctr,
        7 => Mode::Ofb,
        _ => return None,
    })
}

unsafe fn emit(out: &[u8], data_out: *mut u8, avail: usize, moved: *mut usize) -> i32 {
    if !moved.is_null() {
        *moved = out.len();
    }
    if out.len() > avail || (data_out.is_null() && !out.is_empty()) {
        return K_CC_BUFFER_TOO_SMALL;
    }
    if !out.is_empty() {
        std::ptr::copy_nonoverlapping(out.as_ptr(), data_out, out.len());
    }
    K_CC_SUCCESS
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn cc_crypt(
    op: u32,
    alg: u32,
    options: u32,
    key: *const c_void,
    key_len: usize,
    iv: *const c_void,
    data_in: *const c_void,
    data_in_len: usize,
    data_out: *mut u8,
    out_avail: usize,
    moved: *mut usize,
) -> i32 {
    if alg != K_CC_ALGORITHM_AES {
        return K_CC_UNIMPLEMENTED;
    }
    let mode = if options & 2 != 0 { Mode::Ecb } else { Mode::Cbc };
    let ivs = if iv.is_null() { None } else { Some(slice(iv, 16)) };
    let mut c = match Cryptor::new(op == 0, mode, options & 1 != 0, slice(key, key_len), ivs) {
        Ok(c) => c,
        Err(e) => return e,
    };
    let need = c.output_length(data_in_len, true);
    if need > out_avail {
        if !moved.is_null() {
            *moved = need;
        }
        return K_CC_BUFFER_TOO_SMALL;
    }
    let mut out = c.update(slice(data_in, data_in_len));
    match c.finish() {
        Ok(tail) => out.extend_from_slice(&tail),
        Err(e) => return e,
    }
    emit(&out, data_out, out_avail, moved)
}

unsafe extern "C" fn cc_cryptor_create(
    op: u32,
    alg: u32,
    options: u32,
    key: *const c_void,
    key_len: usize,
    iv: *const c_void,
    out_ref: *mut *mut Cryptor,
) -> i32 {
    if alg != K_CC_ALGORITHM_AES {
        return K_CC_UNIMPLEMENTED;
    }
    if out_ref.is_null() {
        return K_CC_PARAM_ERROR;
    }
    let mode = if options & 2 != 0 { Mode::Ecb } else { Mode::Cbc };
    let ivs = if iv.is_null() { None } else { Some(slice(iv, 16)) };
    match Cryptor::new(op == 0, mode, options & 1 != 0, slice(key, key_len), ivs) {
        Ok(c) => {
            *out_ref = Box::into_raw(Box::new(c));
            K_CC_SUCCESS
        }
        Err(e) => e,
    }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "C" fn cc_cryptor_create_with_mode(
    op: u32,
    mode: u32,
    alg: u32,
    padding: u32,
    iv: *const c_void,
    key: *const c_void,
    key_len: usize,
    _tweak: *const c_void,
    _tweak_len: usize,
    _rounds: i32,
    _options: u32,
    out_ref: *mut *mut Cryptor,
) -> i32 {
    if alg != K_CC_ALGORITHM_AES {
        return K_CC_UNIMPLEMENTED;
    }
    let Some(m) = mode_from_cc(mode) else { return K_CC_UNIMPLEMENTED };
    if out_ref.is_null() {
        return K_CC_PARAM_ERROR;
    }
    let ivs = if iv.is_null() { None } else { Some(slice(iv, 16)) };
    match Cryptor::new(op == 0, m, padding == 1, slice(key, key_len), ivs) {
        Ok(c) => {
            *out_ref = Box::into_raw(Box::new(c));
            K_CC_SUCCESS
        }
        Err(e) => e,
    }
}

unsafe extern "C" fn cc_cryptor_update(
    c: *mut Cryptor,
    data_in: *const c_void,
    len: usize,
    data_out: *mut u8,
    avail: usize,
    moved: *mut usize,
) -> i32 {
    let Some(c) = c.as_mut() else { return K_CC_PARAM_ERROR };
    let need = c.output_length(len, false);
    if need > avail {
        if !moved.is_null() {
            *moved = need;
        }
        return K_CC_BUFFER_TOO_SMALL;
    }
    let out = c.update(slice(data_in, len));
    emit(&out, data_out, avail, moved)
}

unsafe extern "C" fn cc_cryptor_final(c: *mut Cryptor, data_out: *mut u8, avail: usize, moved: *mut usize) -> i32 {
    let Some(c) = c.as_mut() else { return K_CC_PARAM_ERROR };
    match c.finish() {
        Ok(out) => emit(&out, data_out, avail, moved),
        Err(e) => {
            if !moved.is_null() {
                *moved = 0;
            }
            e
        }
    }
}

unsafe extern "C" fn cc_cryptor_get_output_length(c: *const Cryptor, input: usize, last: bool) -> usize {
    c.as_ref().map(|c| c.output_length(input, last)).unwrap_or(0)
}

unsafe extern "C" fn cc_cryptor_release(c: *mut Cryptor) -> i32 {
    if !c.is_null() {
        drop(Box::from_raw(c));
    }
    K_CC_SUCCESS
}

pub fn symbol(sym: &str) -> Option<usize> {
    let p: *const () = match sym {
        "_CC_MD5" => cc_md5 as *const (),
        "_CC_MD5_Init" => cc_md5_init as *const (),
        "_CC_MD5_Update" => cc_md5_update as *const (),
        "_CC_MD5_Final" => cc_md5_final as *const (),
        "_CC_SHA1" => cc_sha1 as *const (),
        "_CC_SHA1_Init" => cc_sha1_init as *const (),
        "_CC_SHA1_Update" => cc_sha1_update as *const (),
        "_CC_SHA1_Final" => cc_sha1_final as *const (),
        "_CC_SHA224" => cc_sha224 as *const (),
        "_CC_SHA256" => cc_sha256 as *const (),
        "_CC_SHA256_Init" => cc_sha256_init as *const (),
        "_CC_SHA256_Update" => cc_sha256_update as *const (),
        "_CC_SHA256_Final" => cc_sha256_final as *const (),
        "_CC_SHA384" => cc_sha384 as *const (),
        "_CC_SHA512" => cc_sha512 as *const (),
        "_CCHmac" => cc_hmac as *const (),
        "_CCHmacInit" => cc_hmac_init as *const (),
        "_CCHmacUpdate" => cc_hmac_update as *const (),
        "_CCHmacFinal" => cc_hmac_final as *const (),
        "_CCKeyDerivationPBKDF" => cc_key_derivation_pbkdf as *const (),
        "_CCRandomGenerateBytes" => cc_random_generate_bytes as *const (),
        "_CCCrypt" => cc_crypt as *const (),
        "_CCCryptorCreate" => cc_cryptor_create as *const (),
        "_CCCryptorCreateWithMode" => cc_cryptor_create_with_mode as *const (),
        "_CCCryptorUpdate" => cc_cryptor_update as *const (),
        "_CCCryptorFinal" => cc_cryptor_final as *const (),
        "_CCCryptorGetOutputLength" => cc_cryptor_get_output_length as *const (),
        "_CCCryptorRelease" => cc_cryptor_release as *const (),
        _ => return None,
    };
    Some(p as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }
    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn digests_match_reference_vectors() {
        let mut m = Md5::new();
        m.update(b"abc");
        assert_eq!(hex(&m.finish()), "900150983cd24fb0d6963f7d28e17f72");
        let mut s = Sha1::new();
        s.update(b"abc");
        assert_eq!(hex(&s.finish()), "a9993e364706816aba3e25717850c26c9cd0d89d");
        let mut s = Sha256::new();
        s.update(b"abc");
        assert_eq!(hex(&s.finish(32)), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let mut s = Sha512::new384();
        s.update(b"abc");
        assert_eq!(
            hex(&s.finish(48)),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        // Multi-block streaming split at odd boundaries.
        let data = vec![b'a'; 1_000];
        let mut one = Sha256::new();
        one.update(&data);
        let mut split = Sha256::new();
        split.update(&data[..63]);
        split.update(&data[63..129]);
        split.update(&data[129..]);
        assert_eq!(one.finish(32), split.finish(32));
    }

    #[test]
    fn hmac_and_pbkdf2_match_rfc_vectors() {
        // RFC 4231 test case 2.
        let mut h = Hmac::new(2, b"Jefe").unwrap();
        h.update(b"what do ya want for nothing?");
        assert_eq!(hex(&h.finish()), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        // RFC 2202 HMAC-MD5 test case 2.
        let mut h = Hmac::new(1, b"Jefe").unwrap();
        h.update(b"what do ya want for nothing?");
        assert_eq!(hex(&h.finish()), "750c783e6ab0b503eaa86e310a5db738");
        // RFC 6070 PBKDF2-HMAC-SHA1, c=2.
        let mut out = [0u8; 20];
        assert!(pbkdf2(0, b"password", b"salt", 2, &mut out));
        assert_eq!(hex(&out), "ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957");
    }

    #[test]
    fn aes_matches_fips197_and_sp800_38a() {
        let aes = Aes::new(&unhex("000102030405060708090a0b0c0d0e0f")).unwrap();
        let mut b = [0u8; 16];
        b.copy_from_slice(&unhex("00112233445566778899aabbccddeeff"));
        aes.encrypt_block(&mut b);
        assert_eq!(hex(&b), "69c4e0d86a7b0430d8cdb78070b4c55a");
        aes.decrypt_block(&mut b);
        assert_eq!(hex(&b), "00112233445566778899aabbccddeeff");
        let aes256 =
            Aes::new(&unhex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")).unwrap();
        b.copy_from_slice(&unhex("00112233445566778899aabbccddeeff"));
        aes256.encrypt_block(&mut b);
        assert_eq!(hex(&b), "8ea2b7ca516745bfeafc49904b496089");

        // SP 800-38A F.2.1 CBC-AES128 (first two blocks), no padding.
        let key = unhex("2b7e151628aed2a6abf7158809cf4f3c");
        let iv = unhex("000102030405060708090a0b0c0d0e0f");
        let pt = unhex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let mut c = Cryptor::new(true, Mode::Cbc, false, &key, Some(&iv)).unwrap();
        let mut ct = c.update(&pt[..7]);
        ct.extend(c.update(&pt[7..]));
        ct.extend(c.finish().unwrap());
        assert_eq!(hex(&ct), "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2");

        // SP 800-38A F.5.1 CTR-AES128.
        let ctr_iv = unhex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
        let mut c = Cryptor::new(true, Mode::Ctr, false, &key, Some(&ctr_iv)).unwrap();
        let ct = c.update(&pt);
        assert_eq!(hex(&ct), "874d6191b620e3261bef6864990db6ce9806f66b7970fdff8617187bb9fffdff");
    }

    #[test]
    fn cbc_pkcs7_roundtrip_streams() {
        let key = [7u8; 32];
        let iv = [3u8; 16];
        for len in [0usize, 1, 15, 16, 17, 31, 32, 100] {
            let msg: Vec<u8> = (0..len as u8).collect();
            let mut e = Cryptor::new(true, Mode::Cbc, true, &key, Some(&iv)).unwrap();
            let mut ct = e.update(&msg);
            ct.extend(e.finish().unwrap());
            assert_eq!(ct.len(), (len / 16 + 1) * 16);
            let mut d = Cryptor::new(false, Mode::Cbc, true, &key, Some(&iv)).unwrap();
            let mut pt = Vec::new();
            for chunk in ct.chunks(5) {
                pt.extend(d.update(chunk));
            }
            pt.extend(d.finish().unwrap());
            assert_eq!(pt, msg, "len {len}");
        }
    }
}
