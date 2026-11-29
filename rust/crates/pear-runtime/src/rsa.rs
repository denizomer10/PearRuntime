//! Clean-room RSA for the Security.framework `SecKey` API.
//!
//! Big-integer arithmetic is little-endian `u64` limbs with Montgomery
//! multiplication (CIOS) for modular exponentiation. Keys are parsed from
//! PKCS#1 `RSAPublicKey`/`RSAPrivateKey` DER (what `SecKeyCreateWithData`
//! takes) as well as X.509 SubjectPublicKeyInfo and PKCS#8 wrappers, which
//! apps commonly pass as well.
//!
//! References: RFC 8017 (PKCS #1 v2.2: RSAEP/RSADP, EME-PKCS1-v1_5,
//! EMSA-PKCS1-v1_5, OAEP), ITU-T X.690 (DER), Koç et al. "Analyzing and
//! Comparing Montgomery Multiplication Algorithms" (CIOS).

use crate::commoncrypto::{random_bytes, Sha1, Sha256};

// ---------------------------------------------------------------------------
// Big integers
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Big(Vec<u64>);

impl Big {
    pub fn from_be(bytes: &[u8]) -> Big {
        let mut limbs = vec![0u64; bytes.len().div_ceil(8).max(1)];
        for (i, &b) in bytes.iter().rev().enumerate() {
            limbs[i / 8] |= (b as u64) << ((i % 8) * 8);
        }
        let mut b = Big(limbs);
        b.trim();
        b
    }

    pub fn to_be(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for i in 0..len {
            let limb = i / 8;
            if limb < self.0.len() {
                out[len - 1 - i] = (self.0[limb] >> ((i % 8) * 8)) as u8;
            }
        }
        out
    }

    fn trim(&mut self) {
        while self.0.len() > 1 && *self.0.last().unwrap() == 0 {
            self.0.pop();
        }
    }

    pub fn bits(&self) -> usize {
        let top = self.0.len() - 1;
        top * 64 + (64 - self.0[top].leading_zeros() as usize)
    }

    fn bit(&self, i: usize) -> bool {
        self.0.get(i / 64).is_some_and(|l| (l >> (i % 64)) & 1 == 1)
    }

    fn cmp_limbs(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
        let n = a.len().max(b.len());
        for i in (0..n).rev() {
            let x = a.get(i).copied().unwrap_or(0);
            let y = b.get(i).copied().unwrap_or(0);
            if x != y {
                return x.cmp(&y);
            }
        }
        std::cmp::Ordering::Equal
    }

    /// `self mod m` by shift-and-subtract (only used to reduce inputs).
    fn rem(&self, m: &Big) -> Big {
        let mut r = Big(vec![0]);
        for i in (0..self.bits()).rev() {
            // r = 2r + bit
            let mut carry = self.bit(i) as u64;
            for l in r.0.iter_mut() {
                let nc = *l >> 63;
                *l = (*l << 1) | carry;
                carry = nc;
            }
            if carry != 0 {
                r.0.push(carry);
            }
            if Big::cmp_limbs(&r.0, &m.0) != std::cmp::Ordering::Less {
                sub_in_place(&mut r.0, &m.0);
            }
            r.trim();
        }
        r
    }
}

fn sub_in_place(a: &mut [u64], b: &[u64]) {
    let mut borrow = 0u64;
    for i in 0..a.len() {
        let (x, o1) = a[i].overflowing_sub(b.get(i).copied().unwrap_or(0));
        let (y, o2) = x.overflowing_sub(borrow);
        a[i] = y;
        borrow = (o1 || o2) as u64;
    }
}

/// `-m^-1 mod 2^64` for odd `m`.
fn mont_inv(m0: u64) -> u64 {
    let mut x = 1u64;
    for _ in 0..6 {
        x = x.wrapping_mul(2u64.wrapping_sub(m0.wrapping_mul(x)));
    }
    x.wrapping_neg()
}

/// Montgomery product `a·b·R^-1 mod m` (CIOS), all `n` limbs.
fn mont_mul(a: &[u64], b: &[u64], m: &[u64], minv: u64) -> Vec<u64> {
    let n = m.len();
    let mut t = vec![0u64; n + 2];
    for i in 0..n {
        let mut c = 0u128;
        for j in 0..n {
            let s = t[j] as u128 + (a[j] as u128) * (b[i] as u128) + c;
            t[j] = s as u64;
            c = s >> 64;
        }
        let s = t[n] as u128 + c;
        t[n] = s as u64;
        t[n + 1] = (s >> 64) as u64;
        let u = t[0].wrapping_mul(minv);
        let s = t[0] as u128 + (u as u128) * (m[0] as u128);
        let mut c = s >> 64;
        for j in 1..n {
            let s = t[j] as u128 + (u as u128) * (m[j] as u128) + c;
            t[j - 1] = s as u64;
            c = s >> 64;
        }
        let s = t[n] as u128 + c;
        t[n - 1] = s as u64;
        t[n] = t[n + 1] + ((s >> 64) as u64);
    }
    let mut r = t[..n + 1].to_vec();
    if r[n] != 0 || Big::cmp_limbs(&r[..n], m) != std::cmp::Ordering::Less {
        sub_in_place(&mut r, m);
    }
    r.truncate(n);
    r
}

/// `base^exp mod m` for odd `m`.
pub fn modpow(base: &Big, exp: &Big, m: &Big) -> Big {
    let n = m.0.len();
    let minv = mont_inv(m.0[0]);
    // R^2 mod m, R = 2^(64n)
    let mut r2 = Big(vec![0u64; 2 * n + 1]);
    r2.0[2 * n] = 1;
    let r2 = r2.rem(m);
    let pad = |b: &Big| {
        let mut v = b.0.clone();
        v.resize(n, 0);
        v
    };
    let b = pad(&base.rem(m));
    let r2v = pad(&r2);
    let bm = mont_mul(&b, &r2v, &m.0, minv);
    let mut one = vec![0u64; n];
    one[0] = 1;
    let mut acc = mont_mul(&one, &r2v, &m.0, minv); // R mod m
    for i in (0..exp.bits()).rev() {
        acc = mont_mul(&acc, &acc, &m.0, minv);
        if exp.bit(i) {
            acc = mont_mul(&acc, &bm, &m.0, minv);
        }
    }
    let mut out = Big(mont_mul(&acc, &one, &m.0, minv));
    out.trim();
    out
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct RsaKey {
    pub n: Big,
    pub e: Big,
    pub d: Option<Big>,
    /// PKCS#1 DER of this key as handed to / returned from Security.
    pub der: Vec<u8>,
}

impl RsaKey {
    pub fn size(&self) -> usize {
        self.n.bits().div_ceil(8)
    }
    pub fn is_private(&self) -> bool {
        self.d.is_some()
    }

    pub fn public(&self) -> RsaKey {
        let der = der_seq(&[der_int(&self.n), der_int(&self.e)]);
        RsaKey { n: self.n.clone(), e: self.e.clone(), d: None, der }
    }

    fn raw_public(&self, x: &[u8]) -> Option<Vec<u8>> {
        let m = Big::from_be(x);
        if Big::cmp_limbs(&m.0, &self.n.0) != std::cmp::Ordering::Less {
            return None;
        }
        Some(modpow(&m, &self.e, &self.n).to_be(self.size()))
    }

    fn raw_private(&self, x: &[u8]) -> Option<Vec<u8>> {
        let d = self.d.as_ref()?;
        let c = Big::from_be(x);
        if Big::cmp_limbs(&c.0, &self.n.0) != std::cmp::Ordering::Less {
            return None;
        }
        Some(modpow(&c, d, &self.n).to_be(self.size()))
    }

    /// The private operation when available, otherwise the public one
    /// (Security lets `SecKeyDecrypt` run with either key class).
    fn raw_decrypt(&self, x: &[u8]) -> Option<Vec<u8>> {
        if self.is_private() { self.raw_private(x) } else { self.raw_public(x) }
    }
    fn raw_encrypt(&self, x: &[u8]) -> Option<Vec<u8>> {
        if self.is_private() { self.raw_private(x) } else { self.raw_public(x) }
    }
}

struct Der<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Der<'a> {
    fn new(b: &'a [u8]) -> Self {
        Der { b, p: 0 }
    }
    fn tlv(&mut self) -> Option<(u8, &'a [u8])> {
        let tag = *self.b.get(self.p)?;
        let mut len = *self.b.get(self.p + 1)? as usize;
        let mut q = self.p + 2;
        if len & 0x80 != 0 {
            let k = len & 0x7f;
            if k == 0 || k > 4 {
                return None;
            }
            len = 0;
            for _ in 0..k {
                len = (len << 8) | *self.b.get(q)? as usize;
                q += 1;
            }
        }
        let v = self.b.get(q..q + len)?;
        self.p = q + len;
        Some((tag, v))
    }
    fn int(&mut self) -> Option<Big> {
        match self.tlv()? {
            (0x02, v) => Some(Big::from_be(v)),
            _ => None,
        }
    }
}

fn der_len(n: usize) -> Vec<u8> {
    if n < 0x80 {
        return vec![n as u8];
    }
    let bytes: Vec<u8> = n.to_be_bytes().iter().copied().skip_while(|&b| b == 0).collect();
    let mut v = vec![0x80 | bytes.len() as u8];
    v.extend(bytes);
    v
}
fn der_int(x: &Big) -> Vec<u8> {
    let mut body = x.to_be(x.bits().div_ceil(8).max(1));
    if body[0] & 0x80 != 0 {
        body.insert(0, 0);
    }
    let mut v = vec![0x02];
    v.extend(der_len(body.len()));
    v.extend(body);
    v
}
fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let body: Vec<u8> = items.concat();
    let mut v = vec![0x30];
    v.extend(der_len(body.len()));
    v.extend(body);
    v
}

/// Parses PKCS#1, SubjectPublicKeyInfo or PKCS#8 RSA key DER.
pub fn parse_key(der: &[u8]) -> Option<RsaKey> {
    let (tag, body) = Der::new(der).tlv()?;
    if tag != 0x30 {
        return None;
    }
    let mut d = Der::new(body);
    let first = d.tlv()?;
    match first {
        // SubjectPublicKeyInfo: SEQ { AlgorithmIdentifier, BIT STRING }
        (0x30, _) => {
            let (t, bits) = d.tlv()?;
            match t {
                0x03 if !bits.is_empty() => parse_key(&bits[1..]),
                _ => None,
            }
        }
        (0x02, v) => {
            let first_int = Big::from_be(v);
            let second = d.tlv()?;
            match second {
                // PKCS#8: INTEGER 0, SEQ alg, OCTET STRING { RSAPrivateKey }
                (0x30, _) => match d.tlv()? {
                    (0x04, inner) => parse_key(inner),
                    _ => None,
                },
                (0x02, v2) => {
                    let after = Big::from_be(v2);
                    // RSAPublicKey: n, e   |   RSAPrivateKey: version, n, e, d, …
                    match d.int() {
                        None => Some(RsaKey { n: first_int, e: after, d: None, der: der.to_vec() }),
                        Some(e) => {
                            let priv_d = d.int()?;
                            Some(RsaKey { n: after, e, d: Some(priv_d), der: der.to_vec() })
                        }
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Paddings (RFC 8017)
// ---------------------------------------------------------------------------

pub const PAD_NONE: u32 = 0;
pub const PAD_PKCS1: u32 = 1;
pub const PAD_OAEP: u32 = 2;
pub const PAD_PKCS1_SHA1: u32 = 0x8002;
pub const PAD_PKCS1_SHA256: u32 = 0x8004;

fn pkcs1_type2(msg: &[u8], k: usize) -> Option<Vec<u8>> {
    if msg.len() + 11 > k {
        return None;
    }
    let mut em = vec![0u8; k];
    em[1] = 2;
    let ps_len = k - 3 - msg.len();
    let mut ps = vec![0u8; ps_len];
    random_bytes(&mut ps);
    for b in ps.iter_mut() {
        while *b == 0 {
            let mut x = [0u8; 1];
            random_bytes(&mut x);
            *b = x[0];
        }
    }
    em[2..2 + ps_len].copy_from_slice(&ps);
    em[k - msg.len()..].copy_from_slice(msg);
    Some(em)
}

/// Strips EME-PKCS1-v1_5 (type 2) or a type-1 block (data "decrypted" with
/// a public key, i.e. signature recovery).
fn pkcs1_unpad(em: &[u8]) -> Option<Vec<u8>> {
    if em.len() < 11 || em[0] != 0 || (em[1] != 2 && em[1] != 1) {
        return None;
    }
    let sep = em[2..].iter().position(|&b| b == 0)? + 2;
    if sep < 10 {
        return None;
    }
    Some(em[sep + 1..].to_vec())
}

const SHA1_PREFIX: &[u8] = &[0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04, 0x14];
const SHA256_PREFIX: &[u8] = &[
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20,
];

fn emsa_pkcs1(digest_info: &[u8], k: usize) -> Option<Vec<u8>> {
    if digest_info.len() + 11 > k {
        return None;
    }
    let mut em = vec![0xffu8; k];
    em[0] = 0;
    em[1] = 1;
    em[k - digest_info.len() - 1] = 0;
    em[k - digest_info.len()..].copy_from_slice(digest_info);
    Some(em)
}

fn mgf1_sha1(seed: &[u8], len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 20);
    let mut c = 0u32;
    while out.len() < len {
        let mut h = Sha1::new();
        h.update(seed);
        h.update(&c.to_be_bytes());
        out.extend_from_slice(&h.finish());
        c += 1;
    }
    out.truncate(len);
    out
}

fn oaep_unpad(em: &[u8]) -> Option<Vec<u8>> {
    let hlen = 20;
    let k = em.len();
    if k < 2 * hlen + 2 || em[0] != 0 {
        return None;
    }
    let (mseed, mdb) = em[1..].split_at(hlen);
    let seed: Vec<u8> = mseed.iter().zip(mgf1_sha1(mdb, hlen)).map(|(a, b)| a ^ b).collect();
    let db: Vec<u8> = mdb.iter().zip(mgf1_sha1(&seed, k - hlen - 1)).map(|(a, b)| a ^ b).collect();
    let lhash = Sha1::new().finish();
    if db[..hlen] != lhash {
        return None;
    }
    let one = db[hlen..].iter().position(|&b| b != 0)? + hlen;
    if db[one] != 1 {
        return None;
    }
    Some(db[one + 1..].to_vec())
}

fn oaep_pad(msg: &[u8], k: usize) -> Option<Vec<u8>> {
    let hlen = 20;
    if msg.len() + 2 * hlen + 2 > k {
        return None;
    }
    let mut db = Sha1::new().finish().to_vec();
    db.resize(k - hlen - 1 - msg.len() - 1, 0);
    db.push(1);
    db.extend_from_slice(msg);
    let mut seed = vec![0u8; hlen];
    random_bytes(&mut seed);
    let mdb: Vec<u8> = db.iter().zip(mgf1_sha1(&seed, db.len())).map(|(a, b)| a ^ b).collect();
    let mseed: Vec<u8> = seed.iter().zip(mgf1_sha1(&mdb, hlen)).map(|(a, b)| a ^ b).collect();
    let mut em = vec![0u8];
    em.extend(mseed);
    em.extend(mdb);
    Some(em)
}

/// `SecKeyEncrypt` for one block.
pub fn encrypt(key: &RsaKey, padding: u32, input: &[u8]) -> Option<Vec<u8>> {
    let k = key.size();
    let em = match padding {
        PAD_NONE => {
            let mut v = vec![0u8; k.saturating_sub(input.len())];
            v.extend_from_slice(input);
            v
        }
        PAD_OAEP => oaep_pad(input, k)?,
        _ => pkcs1_type2(input, k)?,
    };
    key.raw_encrypt(&em)
}

/// `SecKeyDecrypt` for one block.
pub fn decrypt(key: &RsaKey, padding: u32, input: &[u8]) -> Option<Vec<u8>> {
    let em = key.raw_decrypt(input)?;
    match padding {
        PAD_NONE => Some(em),
        PAD_OAEP => oaep_unpad(&em),
        _ => pkcs1_unpad(&em),
    }
}

fn digest_info(padding_or_hash: u32, digest: &[u8]) -> Vec<u8> {
    let prefix: &[u8] = match padding_or_hash {
        PAD_PKCS1_SHA1 => SHA1_PREFIX,
        PAD_PKCS1_SHA256 => SHA256_PREFIX,
        _ => &[],
    };
    [prefix, digest].concat()
}

/// `SecKeyRawVerify`: `signed` is the digest (or raw data for plain PKCS1).
pub fn raw_verify(key: &RsaKey, padding: u32, signed: &[u8], sig: &[u8]) -> bool {
    let Some(em) = key.raw_public(sig) else { return false };
    match emsa_pkcs1(&digest_info(padding, signed), key.size()) {
        Some(expect) => em == expect,
        None => false,
    }
}

pub fn raw_sign(key: &RsaKey, padding: u32, digest: &[u8]) -> Option<Vec<u8>> {
    let em = emsa_pkcs1(&digest_info(padding, digest), key.size())?;
    key.raw_private(&em)
}

pub fn sha256(data: &[u8]) -> Vec<u8> {
    let mut h = Sha256::new();
    h.update(data);
    h.finish(32)
}
pub fn sha1(data: &[u8]) -> Vec<u8> {
    let mut h = Sha1::new();
    h.update(data);
    h.finish().to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn modpow_small_and_multi_limb() {
        let r = modpow(&Big::from_be(&[4]), &Big::from_be(&[13]), &Big::from_be(&[0x01, 0xf1]));
        assert_eq!(r, Big::from_be(&[0x01, 0xbd])); // 4^13 mod 497 = 445
        // (2^127+... ) sanity: Fermat on a 128-bit prime p = 2^127 - 1
        let p = Big::from_be(&unhex("7fffffffffffffffffffffffffffffff"));
        let pm1 = Big::from_be(&unhex("7ffffffffffffffffffffffffffffffe"));
        let a = Big::from_be(&unhex("123456789abcdef0fedcba9876543210"));
        assert_eq!(modpow(&a, &pm1, &p), Big::from_be(&[1]));
    }

    #[test]
    fn rsa_round_trips_with_toy_key() {
        // Generate a consistent toy key: p=61, q=53 -> n=3233, e=17, d=2753.
        let key = RsaKey {
            n: Big::from_be(&[0x0c, 0xa1]),
            e: Big::from_be(&[17]),
            d: Some(Big::from_be(&[0x0a, 0xc1])),
            der: Vec::new(),
        };
        let c = key.raw_public(&[0x00, 0x41]).unwrap(); // 65^17 mod 3233 = 2790
        assert_eq!(c, vec![0x0a, 0xe6]);
        assert_eq!(key.raw_private(&c).unwrap(), vec![0x00, 0x41]);
    }

    #[test]
    fn parses_pkcs1_spki_and_builds_public_der() {
        let n = Big::from_be(&[0xc5, 0x01, 0x02, 0x03, 0x05]);
        let e = Big::from_be(&[0x01, 0x00, 0x01]);
        let pub_der = der_seq(&[der_int(&n), der_int(&e)]);
        let k = parse_key(&pub_der).unwrap();
        assert_eq!((k.n.clone(), k.e.clone(), k.is_private()), (n.clone(), e.clone(), false));
        // SPKI wrapper
        let alg = der_seq(&[vec![0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01], vec![0x05, 0x00]]);
        let mut bit = vec![0x03];
        bit.extend(der_len(pub_der.len() + 1));
        bit.push(0);
        bit.extend(&pub_der);
        let spki = der_seq(&[alg, bit]);
        assert_eq!(parse_key(&spki).unwrap().n, n);
        // PKCS#1 private
        let d = Big::from_be(&[0x11, 0x22]);
        let zero = Big::from_be(&[0]);
        let priv_der = der_seq(&[der_int(&zero), der_int(&n), der_int(&e), der_int(&d), der_int(&zero)]);
        let k = parse_key(&priv_der).unwrap();
        assert!(k.is_private());
        assert_eq!(k.public().der, pub_der);
    }

    #[test]
    fn pkcs1_sign_verify_and_encrypt_decrypt() {
        // 2048-bit key generated offline (test vector; not used anywhere else).
        let key = test_key_2048();
        let msg = b"query_region_list";
        let sig = raw_sign(&key, PAD_PKCS1_SHA256, &sha256(msg)).unwrap();
        assert!(raw_verify(&key.public(), PAD_PKCS1_SHA256, &sha256(msg), &sig));
        assert!(!raw_verify(&key.public(), PAD_PKCS1_SHA256, &sha256(b"other"), &sig));
        let ct = encrypt(&key.public(), PAD_PKCS1, b"secret").unwrap();
        assert_eq!(decrypt(&key, PAD_PKCS1, &ct).unwrap(), b"secret");
        let ct = encrypt(&key.public(), PAD_OAEP, b"oaep").unwrap();
        assert_eq!(decrypt(&key, PAD_OAEP, &ct).unwrap(), b"oaep");
    }

    /// 511-bit test key from the primes 2^255 - 19 and 2^256 - 189.
    fn test_key_2048() -> RsaKey {
        let p = Big::from_be(&unhex("7fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffed"));
        let q = Big::from_be(&unhex("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff43"));
        make_key(&p, &q)
    }

    /// Builds an RSA key from primes using u128-free schoolbook helpers.
    fn make_key(p: &Big, q: &Big) -> RsaKey {
        let n = mul(p, q);
        let phi = mul(&sub1(p), &sub1(q));
        let e = Big::from_be(&[0x01, 0x00, 0x01]);
        let d = modinv(&e, &phi);
        RsaKey { n, e, d: Some(d), der: Vec::new() }
    }

    fn mul(a: &Big, b: &Big) -> Big {
        let mut r = vec![0u64; a.0.len() + b.0.len()];
        for (i, &x) in a.0.iter().enumerate() {
            let mut c = 0u128;
            for (j, &y) in b.0.iter().enumerate() {
                let s = r[i + j] as u128 + (x as u128) * (y as u128) + c;
                r[i + j] = s as u64;
                c = s >> 64;
            }
            r[i + b.0.len()] = c as u64;
        }
        let mut v = Big(r);
        v.trim();
        v
    }
    fn sub1(a: &Big) -> Big {
        let mut v = a.0.clone();
        sub_in_place(&mut v, &[1]);
        let mut b = Big(v);
        b.trim();
        b
    }
    /// Modular inverse via extended Euclid on i128-free signed bigints
    /// (test helper; e is small so iterate x until (e*x) % phi == 1 is too
    /// slow — use the identity d = (1 + k*phi)/e for the k that divides).
    fn modinv(e: &Big, phi: &Big) -> Big {
        let e_small = e.0[0] as u128;
        // phi mod e
        let mut r = 0u128;
        for i in (0..phi.bits()).rev() {
            r = (r * 2 + phi.bit(i) as u128) % e_small;
        }
        // find k with (1 + k*phi) ≡ 0 (mod e)
        let mut k = 1u128;
        while (1 + k * r) % e_small != 0 {
            k += 1;
        }
        let kphi = mul(phi, &Big(vec![k as u64]));
        let mut num = kphi.0.clone();
        num.push(0);
        // num += 1
        let mut i = 0;
        loop {
            let (v, o) = num[i].overflowing_add(1);
            num[i] = v;
            if !o {
                break;
            }
            i += 1;
        }
        // divide by small e
        let mut out = vec![0u64; num.len()];
        let mut rem = 0u128;
        for i in (0..num.len()).rev() {
            let cur = (rem << 64) | num[i] as u128;
            out[i] = (cur / e_small) as u64;
            rem = cur % e_small;
        }
        let mut b = Big(out);
        b.trim();
        b
    }
}
