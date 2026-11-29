//! Apple-ABI `std::basic_string` entry points for hosts whose libc++ uses a
//! different string layout.
//!
//! Apple's arm64 libc++ uses the *alternate* string layout: a long string is
//! `{T* data; size_t size; size_t cap | 1<<63}` and a short one stores its
//! characters inline from offset 0 with the size in byte 23 (high bit clear).
//! Guest code inlines those accessors, so every out-of-line libc++ function
//! that reads or produces a `std::string`/`std::wstring` must agree with it.
//! Linux's libc++ uses the standard layout (`{cap|1, size, data}` /
//! `{size<<1, chars…}`), so these imports are implemented here instead of
//! resolving to the host library.
//!
//! References: libc++ `<string>` (`_LIBCPP_ABI_ALTERNATE_STRING_LAYOUT`,
//! `__grow_by`, `__recommend`) and the Itanium C++ ABI.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_void, CStr};

extern "C" {
    fn malloc(n: usize) -> *mut c_void;
    fn free(p: *mut c_void);
}

const LONG_MASK: usize = 1 << 63;

#[repr(C)]
pub struct AppleString {
    words: [usize; 3],
}

/// Element type of a `basic_string` (`char` or 32-bit `wchar_t`).
pub trait Elem: Copy + Default + PartialEq + 'static {
    /// Inline capacity including the terminator (`__min_cap`).
    const MIN_CAP: usize;
}
impl Elem for u8 {
    const MIN_CAP: usize = 23;
}
impl Elem for u32 {
    const MIN_CAP: usize = 5;
}

unsafe fn is_long(s: *const AppleString) -> bool {
    *(s as *const u8).add(23) & 0x80 != 0
}

pub unsafe fn data<T: Elem>(s: *const AppleString) -> *mut T {
    if is_long(s) { (*s).words[0] as *mut T } else { s as *mut T }
}

pub unsafe fn len(s: *const AppleString) -> usize {
    if is_long(s) { (*s).words[1] } else { *(s as *const u8).add(23) as usize }
}

/// Usable capacity (excluding the terminator).
pub unsafe fn capacity<T: Elem>(s: *const AppleString) -> usize {
    if is_long(s) { ((*s).words[2] & !LONG_MASK) - 1 } else { T::MIN_CAP - 1 }
}

pub unsafe fn slice<'a, T: Elem>(s: *const AppleString) -> &'a [T] {
    let n = len(s);
    if n == 0 { &[] } else { std::slice::from_raw_parts(data::<T>(s), n) }
}

/// libc++ `__recommend`: allocation size (in elements, minus one) for `n`.
fn recommend<T: Elem>(n: usize) -> usize {
    if n < T::MIN_CAP {
        return T::MIN_CAP - 1;
    }
    let align = (16 / std::mem::size_of::<T>()).max(1);
    (n + 1).div_ceil(align) * align - 1
}

unsafe fn alloc<T: Elem>(cap_plus_one: usize) -> *mut T {
    malloc(cap_plus_one * std::mem::size_of::<T>()) as *mut T
}

/// Replaces the contents with `src` (which must not alias the string).
pub unsafe fn set<T: Elem>(s: *mut AppleString, src: &[T]) {
    let n = src.len();
    if n <= capacity::<T>(s) {
        let d = data::<T>(s);
        std::ptr::copy(src.as_ptr(), d, n);
        *d.add(n) = T::default();
        set_len(s, n);
        return;
    }
    let cap = recommend::<T>(n);
    let p = alloc::<T>(cap + 1);
    std::ptr::copy_nonoverlapping(src.as_ptr(), p, n);
    *p.add(n) = T::default();
    if is_long(s) {
        free((*s).words[0] as *mut c_void);
    }
    (*s).words = [p as usize, n, (cap + 1) | LONG_MASK];
}

unsafe fn set_len(s: *mut AppleString, n: usize) {
    if is_long(s) {
        (*s).words[1] = n;
    } else {
        *(s as *mut u8).add(23) = n as u8;
    }
}

unsafe fn init_empty(s: *mut AppleString) {
    (*s).words = [0; 3];
}

pub unsafe fn make<T: Elem>(src: &[T]) -> AppleString {
    let mut out = AppleString { words: [0; 3] };
    set::<T>(&mut out, src);
    out
}

// ---- __grow_by --------------------------------------------------------------

/// Reallocates to fit `old_cap + delta_cap`, keeping `[0, n_copy)` and moving
/// the tail after `n_del` deleted elements to `n_copy + n_add`. The caller
/// writes the new elements and the size.
unsafe fn grow_by<T: Elem>(
    s: *mut AppleString,
    old_cap: usize,
    delta_cap: usize,
    old_sz: usize,
    n_copy: usize,
    n_del: usize,
    n_add: usize,
) {
    let old_p = data::<T>(s);
    let cap = recommend::<T>((old_cap + delta_cap).max(2 * old_cap));
    let p = alloc::<T>(cap + 1);
    if n_copy != 0 {
        std::ptr::copy_nonoverlapping(old_p, p, n_copy);
    }
    let sec = old_sz - n_del - n_copy;
    if sec != 0 {
        std::ptr::copy_nonoverlapping(old_p.add(n_copy + n_del), p.add(n_copy + n_add), sec);
    }
    if is_long(s) {
        free(old_p as *mut c_void);
    }
    (*s).words[0] = p as usize;
    (*s).words[2] = (cap + 1) | LONG_MASK;
}

pub unsafe extern "C" fn str_grow_by(
    s: *mut AppleString,
    old_cap: usize,
    delta: usize,
    old_sz: usize,
    n_copy: usize,
    n_del: usize,
    n_add: usize,
) {
    grow_by::<u8>(s, old_cap, delta, old_sz, n_copy, n_del, n_add)
}

pub unsafe extern "C" fn wstr_grow_by(
    s: *mut AppleString,
    old_cap: usize,
    delta: usize,
    old_sz: usize,
    n_copy: usize,
    n_del: usize,
    n_add: usize,
) {
    grow_by::<u32>(s, old_cap, delta, old_sz, n_copy, n_del, n_add)
}

// ---- std::string ------------------------------------------------------------

/// `replace(pos, n1, const char*)`.
pub unsafe extern "C" fn str_replace_cstr(s: *mut AppleString, pos: usize, n1: usize, cs: *const c_char) -> *mut AppleString {
    let cur = slice::<u8>(s);
    if pos > cur.len() {
        crate::cxx_throw_abort("basic_string::replace: out_of_range");
    }
    let n1 = n1.min(cur.len() - pos);
    let ins = if cs.is_null() { &[][..] } else { CStr::from_ptr(cs).to_bytes() };
    let mut v = Vec::with_capacity(cur.len() - n1 + ins.len());
    v.extend_from_slice(&cur[..pos]);
    v.extend_from_slice(ins);
    v.extend_from_slice(&cur[pos + n1..]);
    set::<u8>(s, &v);
    s
}

// ---- std::wstring -----------------------------------------------------------

unsafe fn wlen(p: *const u32) -> usize {
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    n
}

pub unsafe extern "C" fn wstr_copy_ctor(this: *mut AppleString, other: *const AppleString) -> *mut AppleString {
    init_empty(this);
    let v = slice::<u32>(other).to_vec();
    set::<u32>(this, &v);
    this
}

pub unsafe extern "C" fn wstr_assign_cstr(s: *mut AppleString, p: *const u32) -> *mut AppleString {
    let v = if p.is_null() { Vec::new() } else { std::slice::from_raw_parts(p, wlen(p)).to_vec() };
    set::<u32>(s, &v);
    s
}

pub unsafe extern "C" fn wstr_append(s: *mut AppleString, p: *const u32, n: usize) -> *mut AppleString {
    let mut v = slice::<u32>(s).to_vec();
    if n != 0 && !p.is_null() {
        v.extend_from_slice(std::slice::from_raw_parts(p, n));
    }
    set::<u32>(s, &v);
    s
}

pub unsafe extern "C" fn wstr_resize(s: *mut AppleString, n: usize, c: u32) {
    let mut v = slice::<u32>(s).to_vec();
    v.resize(n, c);
    set::<u32>(s, &v);
}

// ---- conversions ------------------------------------------------------------

pub unsafe extern "C" fn to_string_i32(v: c_int) -> AppleString {
    make::<u8>(v.to_string().as_bytes())
}
pub unsafe extern "C" fn to_string_u32(v: u32) -> AppleString {
    make::<u8>(v.to_string().as_bytes())
}
pub unsafe extern "C" fn to_string_i64(v: i64) -> AppleString {
    make::<u8>(v.to_string().as_bytes())
}
pub unsafe extern "C" fn to_string_u64(v: u64) -> AppleString {
    make::<u8>(v.to_string().as_bytes())
}

extern "C" {
    fn strtol(s: *const c_char, end: *mut *mut c_char, base: c_int) -> i64;
    fn strtoul(s: *const c_char, end: *mut *mut c_char, base: c_int) -> u64;
}

unsafe fn parse<R>(s: *const AppleString, idx: *mut usize, what: &str, f: impl FnOnce(*const c_char, *mut *mut c_char) -> R) -> R {
    let mut buf = slice::<u8>(s).to_vec();
    buf.push(0);
    let mut end: *mut c_char = std::ptr::null_mut();
    let r = f(buf.as_ptr() as *const c_char, &mut end);
    let used = (end as usize).saturating_sub(buf.as_ptr() as usize);
    if used == 0 {
        crate::cxx_throw_abort(&format!("{what}: no conversion"));
    }
    if !idx.is_null() {
        *idx = used;
    }
    r
}

pub unsafe extern "C" fn stoi(s: *const AppleString, idx: *mut usize, base: c_int) -> c_int {
    let v = parse(s, idx, "stoi", |p, e| strtol(p, e, base));
    if v < c_int::MIN as i64 || v > c_int::MAX as i64 {
        crate::cxx_throw_abort("stoi: out of range");
    }
    v as c_int
}

pub unsafe extern "C" fn stoul(s: *const AppleString, idx: *mut usize, base: c_int) -> u64 {
    parse(s, idx, "stoul", |p, e| strtoul(p, e, base))
}

/// Converts a host (standard-layout libc++) `std::string` returned by value
/// into the Apple layout, releasing the host buffer.
#[cfg(target_os = "linux")]
unsafe fn from_host_std(h: &[usize; 3]) -> AppleString {
    let b = h.as_ptr() as *const u8;
    if *b & 1 == 0 {
        let n = (*b >> 1) as usize;
        make::<u8>(std::slice::from_raw_parts(b.add(1), n))
    } else {
        let out = make::<u8>(std::slice::from_raw_parts(h[2] as *const u8, h[1]));
        free(h[2] as *mut c_void);
        out
    }
}

#[cfg(target_os = "linux")]
unsafe fn host_fn(sym: &str) -> Option<usize> {
    crate::host_libcxx_symbol(sym)
}

/// `std::locale::name() const` (returns `std::string`, sret in x8).
#[cfg(target_os = "linux")]
pub unsafe extern "C" fn locale_name(this: *const c_void) -> AppleString {
    let Some(f) = host_fn("__ZNKSt3__16locale4nameEv") else { return make::<u8>(b"C") };
    let f: unsafe extern "C" fn(*const c_void) -> [usize; 3] = std::mem::transmute(f);
    from_host_std(&f(this))
}

/// `std::__get_collation_name(const char*)` (returns `std::string`).
#[cfg(target_os = "linux")]
pub unsafe extern "C" fn get_collation_name(s: *const c_char) -> AppleString {
    let Some(f) = host_fn("__ZNSt3__120__get_collation_nameEPKc") else { return make::<u8>(b"") };
    let f: unsafe extern "C" fn(*const c_char) -> [usize; 3] = std::mem::transmute(f);
    from_host_std(&f(s))
}

/// Linux overrides for host libc++ string entry points.
#[cfg(target_os = "linux")]
pub fn symbol(sym: &str) -> Option<usize> {
    let p: *const () = match sym {
        "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE7replaceEmmPKc" => str_replace_cstr as *const (),
        "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE9__grow_byEmmmmmm" => str_grow_by as *const (),
        "__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE9__grow_byEmmmmmm" => wstr_grow_by as *const (),
        "__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE6appendEPKwm" => wstr_append as *const (),
        "__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE6assignEPKw" => wstr_assign_cstr as *const (),
        "__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE6resizeEmw" => wstr_resize as *const (),
        "__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEEC1ERKS5_"
        | "__ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEEC2ERKS5_" => wstr_copy_ctor as *const (),
        "__ZNSt3__19to_stringEi" => to_string_i32 as *const (),
        "__ZNSt3__19to_stringEj" => to_string_u32 as *const (),
        "__ZNSt3__19to_stringEl" | "__ZNSt3__19to_stringEx" => to_string_i64 as *const (),
        "__ZNSt3__19to_stringEm" | "__ZNSt3__19to_stringEy" => to_string_u64 as *const (),
        "__ZNSt3__14stoiERKNS_12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEEEPmi" => stoi as *const (),
        "__ZNSt3__15stoulERKNS_12basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEEEPmi" => stoul as *const (),
        "__ZNKSt3__16locale4nameEv" => locale_name as *const (),
        "__ZNSt3__120__get_collation_nameEPKc" => get_collation_name as *const (),
        _ => return None,
    };
    Some(p as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe fn guest_view(s: &AppleString) -> Vec<u8> {
        // Mirrors the accessors Apple-compiled guest code inlines.
        let b = s as *const AppleString as *const u8;
        if (*b.add(23) as i8) < 0 {
            std::slice::from_raw_parts(s.words[0] as *const u8, s.words[1]).to_vec()
        } else {
            std::slice::from_raw_parts(b, *b.add(23) as usize).to_vec()
        }
    }

    #[test]
    fn short_and_long_strings_use_apple_layout() {
        unsafe {
            let s = to_string_i64(-42);
            assert_eq!(guest_view(&s), b"-42");
            assert_eq!(*(&s as *const AppleString as *const u8).add(23), 3);
            let mut l = make::<u8>(b"0123456789012345678901234567890");
            assert_eq!(guest_view(&l), b"0123456789012345678901234567890");
            assert!(l.words[2] & LONG_MASK != 0);
            str_replace_cstr(&mut l, 1, 3, c"AB".as_ptr());
            assert_eq!(guest_view(&l), b"0AB456789012345678901234567890");
            let mut idx = 0usize;
            let n = make::<u8>(b"123xyz");
            assert_eq!(stoi(&n, &mut idx, 10), 123);
            assert_eq!(idx, 3);
            free(l.words[0] as *mut c_void);
        }
    }

    #[test]
    fn wide_strings_round_trip_and_grow() {
        unsafe {
            let src: Vec<u32> = "miHoYo Co.,Ltd.".chars().map(|c| c as u32).chain([0]).collect();
            let mut w = AppleString { words: [0; 3] };
            wstr_assign_cstr(&mut w, src.as_ptr());
            assert_eq!(len(&w), 15);
            assert!(is_long(&w));
            assert_eq!(slice::<u32>(&w), &src[..15]);
            let mut short = AppleString { words: [0; 3] };
            wstr_append(&mut short, src.as_ptr(), 4);
            assert!(!is_long(&short), "4 wide chars fit inline");
            assert_eq!(*(&short as *const AppleString as *const u8).add(23), 4);
            wstr_resize(&mut short, 6, 'x' as u32);
            assert_eq!(slice::<u32>(&short)[4..], ['x' as u32, 'x' as u32]);
            let mut copy = AppleString { words: [0; 3] };
            wstr_copy_ctor(&mut copy, &w);
            assert_eq!(slice::<u32>(&copy), slice::<u32>(&w));
            // __grow_by keeps the prefix and shifts the tail.
            let mut g = make::<u8>(b"abcdef");
            str_grow_by(&mut g, 22, 20, 6, 2, 1, 5);
            let p = data::<u8>(&g);
            assert_eq!(std::slice::from_raw_parts(p, 2), b"ab");
            assert_eq!(std::slice::from_raw_parts(p.add(7), 3), b"def");
        }
    }
}
