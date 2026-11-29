//! Darwin libSystem portability layer.
//!
//! On a macOS host every guest libSystem import that pear-runtime does not
//! implement itself falls through to the host's own libSystem, which shares
//! the iOS arm64 ABI. On Linux that fallthrough lands in glibc instead, where
//! Darwin-only APIs (Mach, `OSAtomic`, `getsectiondata`, CommonCrypto, ...)
//! do not exist. This module supplies those as clean-room implementations:
//!
//! * [`emu_symbol`]: Darwin-only APIs that are pure computation or that can be
//!   expressed over portable primitives. Active on Linux; on macOS only with
//!   `PEAR_PORTABLE_LIBSYSTEM=1` (used to exercise this layer on a Mac).
//! * [`mach_linux`]: Mach thread control (`thread_suspend`/`thread_get_state`
//!   for stop-the-world GCs), semaphores, VM regions, host/task statistics.
//!
//! ABI translation of functions that *do* exist in glibc but with different
//! layouts/constants lives in [`crate::darwin_linux`].
//!
//! References: the public Mach / libSystem headers (`mach/*.h`,
//! `mach-o/getsect.h`, `mach-o/dyld.h`, `libkern/OSAtomic.h`,
//! `libunwind.h`), the Linux `futex(2)`, `pthread_sigqueue(3)`,
//! `process_vm_readv(2)`, `memfd_create(2)` and `proc(5)` man pages.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering};
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicUsize;

use crate::darwin_abi_tables as tab;

// ---------------------------------------------------------------------------
// Constant tables
// ---------------------------------------------------------------------------

pub fn d2l(t: &[(&str, i64, i64)], v: i64) -> Option<i64> {
    t.iter().find(|r| r.1 == v).map(|r| r.2)
}

pub fn l2d(t: &[(&str, i64, i64)], v: i64) -> Option<i64> {
    t.iter().find(|r| r.2 == v).map(|r| r.1)
}

/// Translates a bit set. Multi-bit masks are matched first so that e.g.
/// Linux `O_SYNC` (which contains `O_DSYNC`) maps back as one flag.
pub fn flags_map(t: &[(&str, i64, i64)], mut v: i64, to_linux: bool) -> i64 {
    let mut rows: Vec<(i64, i64)> = t
        .iter()
        .map(|r| if to_linux { (r.1, r.2) } else { (r.2, r.1) })
        .filter(|r| r.0 != 0)
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.0.count_ones()));
    let mut out = 0;
    for (from, to) in rows {
        if v & from == from {
            out |= to;
            v &= !from;
        }
    }
    out
}

pub fn errno_l2d(e: i32) -> i32 {
    match e {
        0 => 0,
        61 => 93, // Linux ENODATA: xattr "no such attribute" -> Darwin ENOATTR
        _ => l2d(tab::ERRNO, e as i64).map(|v| v as i32).unwrap_or(5 /* EIO */),
    }
}

pub fn errno_d2l(e: i32) -> i32 {
    match e {
        0 => 0,
        93 => 61,
        _ => d2l(tab::ERRNO, e as i64).map(|v| v as i32).unwrap_or(5),
    }
}

pub fn sig_d2l(s: i32) -> Option<i32> {
    if s == 0 {
        return Some(0);
    }
    d2l(tab::SIG, s as i64).map(|v| v as i32)
}

pub fn sig_l2d(s: i32) -> Option<i32> {
    if s == 0 {
        return Some(0);
    }
    l2d(tab::SIG, s as i64).map(|v| v as i32)
}

fn portable_enabled() -> bool {
    if cfg!(not(target_os = "macos")) {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PEAR_PORTABLE_LIBSYSTEM").as_deref() == Ok("1"))
}

/// Entry point used by the libSystem resolver after its explicit table.
pub fn symbol(sym: &str) -> Option<usize> {
    if portable_enabled() {
        if let Some(p) = crate::commoncrypto::symbol(sym).or_else(|| emu_symbol(sym)) {
            return Some(p);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(p) = mach_linux::symbol(sym).or_else(|| crate::darwin_linux::symbol(sym)) {
            return Some(p);
        }
    }
    None
}

macro_rules! fptr {
    ($f:expr) => {
        Some($f as *const () as usize)
    };
}

pub fn emu_symbol(sym: &str) -> Option<usize> {
    match sym {
        "_OSAtomicAdd32" | "_OSAtomicAdd32Barrier" => fptr!(os_atomic_add32),
        "_OSAtomicAdd64" | "_OSAtomicAdd64Barrier" => fptr!(os_atomic_add64),
        "_OSAtomicIncrement32" | "_OSAtomicIncrement32Barrier" => fptr!(os_atomic_inc32),
        "_OSAtomicDecrement32" | "_OSAtomicDecrement32Barrier" => fptr!(os_atomic_dec32),
        "_OSAtomicIncrement64" | "_OSAtomicIncrement64Barrier" => fptr!(os_atomic_inc64),
        "_OSAtomicDecrement64" | "_OSAtomicDecrement64Barrier" => fptr!(os_atomic_dec64),
        "_OSAtomicCompareAndSwap32" | "_OSAtomicCompareAndSwap32Barrier" | "_OSAtomicCompareAndSwapInt"
        | "_OSAtomicCompareAndSwapIntBarrier" => fptr!(os_atomic_cas32),
        "_OSAtomicCompareAndSwap64" | "_OSAtomicCompareAndSwap64Barrier" | "_OSAtomicCompareAndSwapPtr"
        | "_OSAtomicCompareAndSwapPtrBarrier" | "_OSAtomicCompareAndSwapLong"
        | "_OSAtomicCompareAndSwapLongBarrier" => fptr!(os_atomic_cas64),
        "_OSMemoryBarrier" => fptr!(os_memory_barrier),
        "_OSSpinLockLock" => fptr!(os_spin_lock_lock),
        "_OSSpinLockTry" => fptr!(os_spin_lock_try),
        "_OSSpinLockUnlock" => fptr!(os_spin_lock_unlock),
        "_NXGetLocalArchInfo" => fptr!(nx_get_local_arch_info),
        "_getsectbynamefromheader_64" => fptr!(getsectbynamefromheader_64),
        "_getsectiondata" => fptr!(getsectiondata),
        "_getsegmentdata" => fptr!(getsegmentdata),
        "__dyld_register_func_for_add_image" => fptr!(dyld_register_add_image),
        "__dyld_register_func_for_remove_image" => fptr!(dyld_register_remove_image),
        "__os_log_error_impl" | "__os_log_fault_impl" | "__os_log_debug_impl"
        | "__os_signpost_emit_with_name_impl" => fptr!(os_noop),
        "_os_signpost_enabled" | "_os_signpost_id_generate" | "_os_signpost_id_make_with_pointer" => {
            fptr!(os_zero)
        }
        "_os_proc_available_memory" => fptr!(os_proc_available_memory),
        "_voucher_adopt" | "_voucher_copy" => fptr!(os_zero),
        "_getprogname" => fptr!(getprogname),
        "_reallocf" => fptr!(reallocf),
        "_uuid_generate" | "_uuid_generate_random" => fptr!(uuid_generate),
        "___assert_rtn" => fptr!(assert_rtn),
        "___atomic_load" => fptr!(atomic_load_generic),
        "___atomic_store" => fptr!(atomic_store_generic),
        "___darwin_check_fd_set_overflow" => fptr!(check_fd_set_overflow),
        "___exp10f" => fptr!(exp10f),
        "_clock_gettime_nsec_np" => fptr!(clock_gettime_nsec_np),
        "_mach_continuous_time" | "_mach_approximate_time" | "_mach_continuous_approximate_time" => {
            fptr!(crate::mach_absolute_time_impl)
        }
        "__res" => Some(&raw const RES_STATE as usize),
        "_rand" => fptr!(darwin_rand),
        "_srand" => fptr!(darwin_srand),
        "_rand_r" => fptr!(darwin_rand_r),
        "_arc4random_uniform" => fptr!(arc4random_uniform),
        "_arc4random_buf" => fptr!(arc4random_buf),
        "_fsctl" | "_ffsctl" => fptr!(fsctl),
        "_hash_create" => fptr!(strhash::hash_create),
        "_hash_destroy" => fptr!(strhash::hash_destroy),
        "_hash_search" => fptr!(strhash::hash_search),
        "_hash_traverse" => fptr!(strhash::hash_traverse),
        "_hash_purge" => fptr!(strhash::hash_purge),
        "_unw_getcontext" => fptr!(unw::unw_getcontext),
        "_unw_init_local" => fptr!(unw::unw_init_local),
        "_unw_step" => fptr!(unw::unw_step),
        "_unw_get_reg" => fptr!(unw::unw_get_reg),
        #[cfg(target_arch = "aarch64")]
        "___chkstk_darwin" => fptr!(chkstk_darwin),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// libkern/OSAtomic.h
// ---------------------------------------------------------------------------

unsafe extern "C" fn os_atomic_add32(amount: i32, v: *const AtomicI32) -> i32 {
    (*v).fetch_add(amount, Ordering::SeqCst).wrapping_add(amount)
}
unsafe extern "C" fn os_atomic_add64(amount: i64, v: *const AtomicI64) -> i64 {
    (*v).fetch_add(amount, Ordering::SeqCst).wrapping_add(amount)
}
unsafe extern "C" fn os_atomic_inc32(v: *const AtomicI32) -> i32 {
    os_atomic_add32(1, v)
}
unsafe extern "C" fn os_atomic_dec32(v: *const AtomicI32) -> i32 {
    os_atomic_add32(-1, v)
}
unsafe extern "C" fn os_atomic_inc64(v: *const AtomicI64) -> i64 {
    os_atomic_add64(1, v)
}
unsafe extern "C" fn os_atomic_dec64(v: *const AtomicI64) -> i64 {
    os_atomic_add64(-1, v)
}
unsafe extern "C" fn os_atomic_cas32(old: i32, new: i32, v: *const AtomicI32) -> bool {
    (*v).compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_ok()
}
unsafe extern "C" fn os_atomic_cas64(old: i64, new: i64, v: *const AtomicI64) -> bool {
    (*v).compare_exchange(old, new, Ordering::SeqCst, Ordering::SeqCst).is_ok()
}
extern "C" fn os_memory_barrier() {
    std::sync::atomic::fence(Ordering::SeqCst);
}
unsafe extern "C" fn os_spin_lock_try(l: *const AtomicI32) -> bool {
    (*l).compare_exchange(0, -1, Ordering::Acquire, Ordering::Relaxed).is_ok()
}
unsafe extern "C" fn os_spin_lock_lock(l: *const AtomicI32) {
    let mut spins = 0u32;
    while !os_spin_lock_try(l) {
        spins += 1;
        if spins < 64 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}
unsafe extern "C" fn os_spin_lock_unlock(l: *const AtomicI32) {
    (*l).store(0, Ordering::Release);
}

// ---------------------------------------------------------------------------
// mach-o/arch.h, mach-o/getsect.h, mach-o/dyld.h
// ---------------------------------------------------------------------------

#[repr(C)]
struct NxArchInfo {
    name: *const c_char,
    cputype: i32,
    cpusubtype: i32,
    byteorder: i32,
    description: *const c_char,
}
#[allow(dead_code)] // only its address is handed out
struct SyncArch(NxArchInfo);
unsafe impl Sync for SyncArch {}
static ARM64_ARCH: SyncArch = SyncArch(NxArchInfo {
    name: c"arm64".as_ptr(),
    cputype: 0x0100_000c,
    cpusubtype: 0,
    byteorder: 1, // NX_LittleEndian
    description: c"arm64 v8".as_ptr(),
});
extern "C" fn nx_get_local_arch_info() -> *const c_void {
    &raw const ARM64_ARCH as *const c_void
}

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_SEGMENT_64: u32 = 0x19;

#[derive(Clone, Copy)]
struct SegView {
    cmd: *const u8,
    vmaddr: u64,
    vmsize: u64,
    nsects: u32,
}

unsafe fn name16_eq(p: *const u8, want: &CStr) -> bool {
    let w = want.to_bytes();
    if w.len() > 16 {
        return false;
    }
    let have = std::slice::from_raw_parts(p, 16);
    let hl = have.iter().position(|&b| b == 0).unwrap_or(16);
    &have[..hl] == w
}

/// Iterates the `LC_SEGMENT_64` commands of an in-memory 64-bit Mach-O header.
unsafe fn segments(mh: *const u8) -> Vec<SegView> {
    let mut out = Vec::new();
    if mh.is_null() || (mh as *const u32).read_unaligned() != MH_MAGIC_64 {
        return out;
    }
    let ncmds = (mh.add(16) as *const u32).read_unaligned();
    let sizeofcmds = (mh.add(20) as *const u32).read_unaligned() as usize;
    let mut p = mh.add(32);
    let end = p.add(sizeofcmds);
    for _ in 0..ncmds {
        if p.add(8) > end {
            break;
        }
        let cmd = (p as *const u32).read_unaligned();
        let size = (p.add(4) as *const u32).read_unaligned() as usize;
        if size < 8 {
            break;
        }
        if cmd == LC_SEGMENT_64 && size >= 72 {
            out.push(SegView {
                cmd: p,
                vmaddr: (p.add(24) as *const u64).read_unaligned(),
                vmsize: (p.add(32) as *const u64).read_unaligned(),
                nsects: (p.add(64) as *const u32).read_unaligned(),
            });
        }
        p = p.add(size);
    }
    out
}

/// ASLR slide of an image: header address minus its `__TEXT` vmaddr.
unsafe fn image_slide(mh: *const u8) -> isize {
    for s in segments(mh) {
        if name16_eq(s.cmd.add(8), c"__TEXT") {
            return (mh as isize).wrapping_sub(s.vmaddr as isize);
        }
    }
    0
}

unsafe fn find_section(mh: *const u8, seg: &CStr, sect: &CStr) -> *const u8 {
    for s in segments(mh) {
        if !name16_eq(s.cmd.add(8), seg) {
            continue;
        }
        let mut sp = s.cmd.add(72);
        for _ in 0..s.nsects {
            if name16_eq(sp, sect) {
                return sp;
            }
            sp = sp.add(80);
        }
    }
    std::ptr::null()
}

unsafe extern "C" fn getsectbynamefromheader_64(
    mh: *const u8,
    seg: *const c_char,
    sect: *const c_char,
) -> *const c_void {
    if seg.is_null() || sect.is_null() {
        return std::ptr::null();
    }
    find_section(mh, CStr::from_ptr(seg), CStr::from_ptr(sect)) as *const c_void
}

unsafe extern "C" fn getsectiondata(
    mh: *const u8,
    seg: *const c_char,
    sect: *const c_char,
    size: *mut usize,
) -> *mut u8 {
    if seg.is_null() || sect.is_null() {
        return std::ptr::null_mut();
    }
    let s = find_section(mh, CStr::from_ptr(seg), CStr::from_ptr(sect));
    if s.is_null() {
        if !size.is_null() {
            *size = 0;
        }
        return std::ptr::null_mut();
    }
    let addr = (s.add(32) as *const u64).read_unaligned();
    let len = (s.add(40) as *const u64).read_unaligned();
    if !size.is_null() {
        *size = len as usize;
    }
    (addr as isize).wrapping_add(image_slide(mh)) as *mut u8
}

unsafe extern "C" fn getsegmentdata(mh: *const u8, seg: *const c_char, size: *mut usize) -> *mut u8 {
    if seg.is_null() {
        return std::ptr::null_mut();
    }
    let want = CStr::from_ptr(seg);
    for s in segments(mh) {
        if name16_eq(s.cmd.add(8), want) {
            if !size.is_null() {
                *size = s.vmsize as usize;
            }
            return (s.vmaddr as isize).wrapping_add(image_slide(mh)) as *mut u8;
        }
    }
    if !size.is_null() {
        *size = 0;
    }
    std::ptr::null_mut()
}

type ImageCallback = extern "C" fn(*const c_void, isize);
static ADD_IMAGE_CBS: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
static REMOVE_IMAGE_CBS: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

fn loaded_images() -> Vec<(usize, isize)> {
    crate::LOADED_IMAGES.lock().map(|g| g.iter().map(|i| (i.header, i.slide)).collect()).unwrap_or_default()
}

/// `_dyld_register_func_for_add_image`: dyld invokes the callback for every
/// image already loaded, then for each image loaded later.
extern "C" fn dyld_register_add_image(cb: ImageCallback) {
    ADD_IMAGE_CBS.lock().unwrap().push(cb as usize);
    for (header, slide) in loaded_images() {
        cb(header as *const c_void, slide);
    }
}

extern "C" fn dyld_register_remove_image(cb: ImageCallback) {
    REMOVE_IMAGE_CBS.lock().unwrap().push(cb as usize);
}

/// Called by the image registry whenever a guest image is mapped after boot.
pub fn notify_image_added(header: usize, slide: isize) {
    let cbs = ADD_IMAGE_CBS.lock().map(|g| g.clone()).unwrap_or_default();
    for cb in cbs {
        let f: ImageCallback = unsafe { std::mem::transmute(cb) };
        f(header as *const c_void, slide);
    }
}

// ---------------------------------------------------------------------------
// Small libSystem leaves
// ---------------------------------------------------------------------------

extern "C" fn os_noop() {}
extern "C" fn os_zero() -> usize {
    0
}

extern "C" fn os_proc_available_memory() -> usize {
    #[cfg(target_os = "linux")]
    {
        if let Some(kb) = proc_meminfo_kb("MemAvailable:") {
            return (kb * 1024) as usize;
        }
    }
    2 << 30
}

#[cfg(target_os = "linux")]
pub(crate) fn proc_meminfo_kb(key: &str) -> Option<u64> {
    let s = std::fs::read_to_string("/proc/meminfo").ok()?;
    s.lines().find(|l| l.starts_with(key))?.split_whitespace().nth(1)?.parse().ok()
}

extern "C" fn getprogname() -> *const c_char {
    static NAME: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let from_image = crate::LOADED_IMAGES.lock().ok().and_then(|g| {
            g.first().map(|i| {
                let s = i.name.to_string_lossy().into_owned();
                s.rsplit('/').next().unwrap_or(&s).to_string()
            })
        });
        let name = from_image
            .or_else(|| std::env::args().next().map(|a| a.rsplit('/').next().unwrap_or(&a).to_string()))
            .unwrap_or_else(|| "PearGuest".into());
        std::ffi::CString::new(name).unwrap_or_else(|_| c"PearGuest".into())
    })
    .as_ptr()
}

unsafe extern "C" fn reallocf(p: *mut c_void, n: usize) -> *mut c_void {
    extern "C" {
        fn realloc(p: *mut c_void, n: usize) -> *mut c_void;
        fn free(p: *mut c_void);
    }
    #[cfg(target_os = "linux")]
    let r = crate::darwin_linux::guest_realloc(p, n);
    #[cfg(not(target_os = "linux"))]
    let r = realloc(p, n);
    if r.is_null() && n != 0 {
        free(p);
    }
    r
}

unsafe extern "C" fn uuid_generate(out: *mut u8) {
    if out.is_null() {
        return;
    }
    let mut b = [0u8; 16];
    crate::commoncrypto::random_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    std::ptr::copy_nonoverlapping(b.as_ptr(), out, 16);
}

unsafe extern "C" fn assert_rtn(func: *const c_char, file: *const c_char, line: c_int, expr: *const c_char) -> ! {
    let s = |p: *const c_char| if p.is_null() { "?".into() } else { CStr::from_ptr(p).to_string_lossy() };
    eprintln!("Assertion failed: ({}), function {}, file {}, line {}.", s(expr), s(func), s(file), line);
    crate::guest_abort()
}

static GENERIC_ATOMIC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
unsafe extern "C" fn atomic_load_generic(size: usize, src: *const u8, dst: *mut u8, _order: c_int) {
    let _g = GENERIC_ATOMIC_LOCK.lock();
    std::ptr::copy_nonoverlapping(src, dst, size);
}
unsafe extern "C" fn atomic_store_generic(size: usize, dst: *mut u8, src: *const u8, _order: c_int) {
    let _g = GENERIC_ATOMIC_LOCK.lock();
    std::ptr::copy_nonoverlapping(src, dst, size);
}

extern "C" fn check_fd_set_overflow(fd: c_int, _set: *const c_void, unlimited: c_int) -> c_int {
    (unlimited != 0 || (0..1024).contains(&fd)) as c_int
}

extern "C" fn exp10f(x: f32) -> f32 {
    10f32.powf(x)
}

/// Darwin `clockid_t` -> host clock id.
pub fn darwin_clock_to_host(id: c_int) -> c_int {
    if cfg!(target_os = "macos") {
        return id;
    }
    match id {
        0 => 0,            // CLOCK_REALTIME
        4 | 5 | 8 | 9 => 4, // MONOTONIC_RAW(_APPROX), UPTIME_RAW(_APPROX) -> CLOCK_MONOTONIC_RAW
        6 => 1,            // CLOCK_MONOTONIC (includes sleep on Darwin) -> CLOCK_MONOTONIC
        12 => 2,           // CLOCK_PROCESS_CPUTIME_ID
        16 => 3,           // CLOCK_THREAD_CPUTIME_ID
        other => other,
    }
}

extern "C" fn clock_gettime_nsec_np(id: c_int) -> u64 {
    extern "C" {
        fn clock_gettime(id: c_int, ts: *mut [i64; 2]) -> c_int;
    }
    let mut ts = [0i64; 2];
    if unsafe { clock_gettime(darwin_clock_to_host(id), &mut ts) } != 0 {
        return 0;
    }
    (ts[0] as u64).wrapping_mul(1_000_000_000).wrapping_add(ts[1] as u64)
}

/// Opaque `struct __res_state` storage (libresolv's legacy `_res`).
static RES_STATE: [u64; 96] = [0; 96];

/// Darwin malloc size classes (libmalloc xzone, measured on macOS arm64):
/// ≤128 B in 16 B steps; (2^k, 2^(k+1)] up to 32 KiB in four equal steps;
/// larger blocks in 16 KiB pages. `malloc(0)` yields a 16-byte block.
pub fn darwin_size_class(n: usize) -> usize {
    if n <= 128 {
        return n.max(1).div_ceil(16) * 16;
    }
    if n <= 32768 {
        let k = usize::BITS - (n - 1).leading_zeros(); // 2^(k-1) < n <= 2^k
        let step = 1usize << (k - 3);
        return n.div_ceil(step) * step;
    }
    n.div_ceil(16384) * 16384
}

/// Largest Darwin size class not above `usable` (0 if none).
pub fn darwin_size_class_floor(usable: usize) -> usize {
    if usable < 16 {
        return 0;
    }
    if usable <= 128 {
        return usable / 16 * 16;
    }
    if usable <= 32768 {
        let k = usize::BITS - usable.leading_zeros(); // 2^(k-1) <= usable < 2^k
        let step = 1usize << (k - 3);
        let f = usable / step * step;
        return if f > 128 { f } else { 128 };
    }
    (usable / 16384 * 16384).max(32768)
}

/// Darwin `rand(3)`: Park & Miller "minimal standard" generator
/// (x' = 16807·x mod 2^31−1, Schrage's method, seed 0 remapped), which differs
/// from glibc's additive-feedback `rand()`; games that derive data from a
/// seeded `rand()` sequence need the device's exact sequence.
pub fn park_miller_step(mut x: i64) -> i64 {
    if x == 0 {
        x = 123_459_876;
    }
    let hi = x / 127_773;
    let lo = x % 127_773;
    x = 16_807 * lo - 2_836 * hi;
    if x < 0 {
        x += 0x7fff_ffff;
    }
    x
}

static RAND_NEXT: AtomicI64 = AtomicI64::new(1);

extern "C" fn darwin_rand() -> c_int {
    let x = park_miller_step(RAND_NEXT.load(Ordering::Relaxed));
    RAND_NEXT.store(x, Ordering::Relaxed);
    (x % 0x8000_0000) as c_int
}

extern "C" fn darwin_srand(seed: u32) {
    RAND_NEXT.store(seed as i64, Ordering::Relaxed);
}

unsafe extern "C" fn darwin_rand_r(ctx: *mut u32) -> c_int {
    if ctx.is_null() {
        return 0;
    }
    let x = park_miller_step(*ctx as i64);
    *ctx = x as u32;
    (x % 0x8000_0000) as c_int
}

extern "C" fn arc4random_uniform(bound: u32) -> u32 {
    if bound < 2 {
        return 0;
    }
    let min = bound.wrapping_neg() % bound;
    loop {
        let mut b = [0u8; 4];
        crate::commoncrypto::random_bytes(&mut b);
        let r = u32::from_ne_bytes(b);
        if r >= min {
            return r % bound;
        }
    }
}

unsafe extern "C" fn arc4random_buf(buf: *mut u8, n: usize) {
    if !buf.is_null() && n > 0 {
        crate::commoncrypto::random_bytes(std::slice::from_raw_parts_mut(buf, n));
    }
}

extern "C" fn fsctl() -> c_int {
    set_darwin_errno(45); // ENOTSUP
    -1
}

/// Sets the guest-visible errno (Darwin numbering).
pub fn set_darwin_errno(e: c_int) {
    #[cfg(target_os = "linux")]
    crate::darwin_linux::set_errno(e);
    #[cfg(not(target_os = "linux"))]
    unsafe {
        *crate::tls_errno_ptr() = e;
    }
}

/// `___chkstk_darwin`: probes every page of a large stack allocation so a
/// frame bigger than the guard gap faults on the guard instead of skipping
/// it. Apple clang passes the allocation size in bytes in x9 (observed:
/// `mov w9, #size; blr x16` before `sub sp, sp, #size`); only the IP0/IP1
/// scratch registers x16/x17 (and flags, as for any call) are clobbered.
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn chkstk_darwin() {
    core::arch::naked_asm!(
        "mov x16, x9",
        "mov x17, sp",
        "1:",
        "subs x16, x16, #4096",
        "b.lo 2f",
        "sub x17, x17, #4096",
        "ldr xzr, [x17]",
        "b 1b",
        "2:",
        "sub x17, sp, x9",
        "ldr xzr, [x17]",
        "ret",
    );
}

/// libc `<strhash.h>` string-keyed hash tables. The table and node structs
/// are public in the header, so their layout is kept exactly:
/// `hash_table { int size; hash_node **buckets; }`,
/// `hash_node { char *key; void *data; hash_node *next; }`.
pub mod strhash {
    use std::ffi::{c_char, c_int, c_void, CStr};

    extern "C" {
        fn malloc(n: usize) -> *mut c_void;
        fn calloc(n: usize, m: usize) -> *mut c_void;
        fn free(p: *mut c_void);
        fn strdup(s: *const c_char) -> *mut c_char;
    }

    #[repr(C)]
    pub struct Node {
        key: *mut c_char,
        data: *mut c_void,
        next: *mut Node,
    }
    #[repr(C)]
    pub struct Table {
        size: c_int,
        buckets: *mut *mut Node,
    }

    const HASH_SZ: c_int = 97;

    unsafe fn bucket(t: *const Table, key: *const c_char) -> usize {
        let mut h: u32 = 0;
        for &b in CStr::from_ptr(key).to_bytes() {
            h = h.wrapping_mul(31).wrapping_add(b as u32);
        }
        (h % (*t).size.max(1) as u32) as usize
    }

    unsafe fn eq(a: *const c_char, b: *const c_char) -> bool {
        CStr::from_ptr(a) == CStr::from_ptr(b)
    }

    pub unsafe extern "C" fn hash_create(size: c_int) -> *mut Table {
        let size = if size <= 0 { HASH_SZ } else { size };
        let t = malloc(std::mem::size_of::<Table>()) as *mut Table;
        if t.is_null() {
            return t;
        }
        let b = calloc(size as usize, std::mem::size_of::<*mut Node>()) as *mut *mut Node;
        if b.is_null() {
            free(t as *mut c_void);
            return std::ptr::null_mut();
        }
        *t = Table { size, buckets: b };
        t
    }

    /// Returns the existing datum for a lookup (`datum == NULL`); replaces it
    /// (after `replace(old)`) when found; inserts a copy of `key` otherwise
    /// and returns the new node (non-NULL means success).
    pub unsafe extern "C" fn hash_search(
        t: *mut Table,
        key: *const c_char,
        datum: *mut c_void,
        replace: Option<unsafe extern "C" fn(*mut c_void)>,
    ) -> *mut c_void {
        if t.is_null() || key.is_null() {
            return std::ptr::null_mut();
        }
        let slot = (*t).buckets.add(bucket(t, key));
        let mut n = *slot;
        while !n.is_null() {
            if eq((*n).key, key) {
                if datum.is_null() {
                    return (*n).data;
                }
                if let Some(f) = replace {
                    f((*n).data);
                }
                (*n).data = datum;
                return std::ptr::null_mut();
            }
            n = (*n).next;
        }
        if datum.is_null() {
            return std::ptr::null_mut();
        }
        let node = malloc(std::mem::size_of::<Node>()) as *mut Node;
        let k = strdup(key);
        if node.is_null() || k.is_null() {
            free(node as *mut c_void);
            free(k as *mut c_void);
            return std::ptr::null_mut();
        }
        *node = Node { key: k, data: datum, next: *slot };
        *slot = node;
        node as *mut c_void
    }

    /// With `key`: delete that entry. Without: free the whole table.
    pub unsafe extern "C" fn hash_destroy(
        t: *mut Table,
        key: *const c_char,
        nuke: Option<unsafe extern "C" fn(*mut c_char, *mut c_void)>,
    ) {
        if t.is_null() {
            return;
        }
        if !key.is_null() {
            let mut link = (*t).buckets.add(bucket(t, key));
            while !(*link).is_null() {
                let n = *link;
                if eq((*n).key, key) {
                    *link = (*n).next;
                    if let Some(f) = nuke {
                        f((*n).key, (*n).data);
                    }
                    free((*n).key as *mut c_void);
                    free(n as *mut c_void);
                    return;
                }
                link = &mut (*n).next;
            }
            return;
        }
        hash_purge(t, nuke);
        free((*t).buckets as *mut c_void);
        free(t as *mut c_void);
    }

    pub unsafe extern "C" fn hash_traverse(
        t: *mut Table,
        func: Option<unsafe extern "C" fn(*mut c_char, *mut c_void, *mut c_void) -> c_int>,
        arg: *mut c_void,
    ) {
        let (Some(f), false) = (func, t.is_null()) else { return };
        for i in 0..(*t).size.max(0) as usize {
            let mut n = *(*t).buckets.add(i);
            while !n.is_null() {
                if f((*n).key, (*n).data, arg) == 0 {
                    return;
                }
                n = (*n).next;
            }
        }
    }

    pub unsafe extern "C" fn hash_purge(t: *mut Table, purge: Option<unsafe extern "C" fn(*mut c_char, *mut c_void)>) {
        if t.is_null() {
            return;
        }
        for i in 0..(*t).size.max(0) as usize {
            let slot = (*t).buckets.add(i);
            let mut n = *slot;
            while !n.is_null() {
                let next = (*n).next;
                if let Some(f) = purge {
                    f((*n).key, (*n).data);
                }
                free((*n).key as *mut c_void);
                free(n as *mut c_void);
                n = next;
            }
            *slot = std::ptr::null_mut();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn insert_lookup_replace_delete() {
            unsafe {
                let t = hash_create(0);
                assert_eq!((*t).size, 97);
                let v1 = 1usize as *mut c_void;
                let v2 = 2usize as *mut c_void;
                assert!(!hash_search(t, c"alpha".as_ptr(), v1, None).is_null());
                assert_eq!(hash_search(t, c"alpha".as_ptr(), std::ptr::null_mut(), None), v1);
                assert!(hash_search(t, c"alpha".as_ptr(), v2, None).is_null());
                assert_eq!(hash_search(t, c"alpha".as_ptr(), std::ptr::null_mut(), None), v2);
                assert!(hash_search(t, c"beta".as_ptr(), std::ptr::null_mut(), None).is_null());
                hash_destroy(t, c"alpha".as_ptr(), None);
                assert!(hash_search(t, c"alpha".as_ptr(), std::ptr::null_mut(), None).is_null());
                hash_destroy(t, std::ptr::null(), None);
            }
        }
    }
}

/// libSystem call tracer (`PEAR_CALL_TRACE=<path substring>`), for
/// differential debugging between hosts: once the guest `open`s/`fopen`s a
/// path containing the substring, the next calls into libSystem are logged
/// with their first four integer arguments. Every resolved libSystem
/// function gets a 40-byte stub that touches only x16/x17 and a shared
/// tracer that preserves x0-x8, q0-q7 and the stack arguments.
pub mod calltrace {
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::Mutex;

    static BUDGET: AtomicI32 = AtomicI32::new(0);

    fn filter() -> Option<&'static str> {
        static F: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        F.get_or_init(|| std::env::var("PEAR_CALL_TRACE").ok().filter(|s| !s.is_empty())).as_deref()
    }

    fn only() -> Option<&'static [String]> {
        static O: std::sync::OnceLock<Option<Vec<String>>> = std::sync::OnceLock::new();
        O.get_or_init(|| {
            std::env::var("PEAR_CALL_TRACE_ONLY").ok().map(|v| v.split(',').map(str::to_string).collect())
        })
        .as_deref()
    }

    extern "C" fn log(name: *const c_char, a0: u64, a1: u64, a2: u64, a3: u64, lr: u64) {
        let n = unsafe { CStr::from_ptr(name) }.to_bytes();
        if let Some(names) = only() {
            // `PEAR_CALL_TRACE=*` with an allow-list traces from process start.
            // posix_memalign's result is reported at the thread's next traced call.
            thread_local! { static PENDING: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
            let pend = PENDING.with(|p| p.replace(0));
            if pend != 0 {
                eprintln!("[PearRuntime][call]   -> {:#x}", unsafe { *(pend as *const u64) });
            }
            let range = std::env::var("PEAR_CALL_TRACE_SIZE").ok().and_then(|v| {
                let (lo, hi) = v.split_once('-')?;
                Some((u64::from_str_radix(lo, 16).ok()?, u64::from_str_radix(hi, 16).ok()?))
            });
            let size = if n == b"posix_memalign" { a2 } else { a0 };
            let in_range = range.is_none_or(|(lo, hi)| (lo..=hi).contains(&size));
            if names.iter().any(|x| x.as_bytes() == n) && filter() == Some("*") && in_range {
                eprintln!(
                    "[PearRuntime][call] {} {a0:#x} {a1:#x} {a2:#x} {a3:#x} <- {}",
                    String::from_utf8_lossy(n),
                    crate::describe_guest_addr(lr as usize)
                );
                if n == b"posix_memalign" {
                    PENDING.with(|p| p.set(a0));
                }
            }
            if filter() == Some("*") {
                return;
            }
        }
        if BUDGET.load(Ordering::Relaxed) <= 0 {
            if (n == b"open" || n == b"fopen") && a0 != 0 {
                let path = unsafe { CStr::from_ptr(a0 as *const c_char) }.to_string_lossy();
                if filter().is_some_and(|f| path.contains(f)) {
                    BUDGET.store(4000, Ordering::Relaxed);
                }
            }
            if BUDGET.load(Ordering::Relaxed) <= 0 {
                return;
            }
        }
        BUDGET.fetch_sub(1, Ordering::Relaxed);
        eprintln!(
            "[PearRuntime][call] {} {a0:#x} {a1:#x} {a2:#x} {a3:#x} <- {}",
            String::from_utf8_lossy(n),
            crate::describe_guest_addr(lr as usize)
        );
    }

    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn shared() {
        core::arch::naked_asm!(
            "stp x29, x30, [sp, #-16]!",
            "mov x29, sp",
            "sub sp, sp, #224",
            "stp x0, x1, [sp, #0]",
            "stp x2, x3, [sp, #16]",
            "stp x4, x5, [sp, #32]",
            "stp x6, x7, [sp, #48]",
            "stp x8, x16, [sp, #64]",
            "stp q0, q1, [sp, #96]",
            "stp q2, q3, [sp, #128]",
            "stp q4, q5, [sp, #160]",
            "stp q6, q7, [sp, #192]",
            "mov x5, x30",
            "mov x4, x3",
            "mov x3, x2",
            "mov x2, x1",
            "mov x1, x0",
            "ldr x0, [x16, #8]",
            "bl {log}",
            "ldp q6, q7, [sp, #192]",
            "ldp q4, q5, [sp, #160]",
            "ldp q2, q3, [sp, #128]",
            "ldp q0, q1, [sp, #96]",
            "ldp x8, x16, [sp, #64]",
            "ldp x6, x7, [sp, #48]",
            "ldp x4, x5, [sp, #32]",
            "ldp x2, x3, [sp, #16]",
            "ldp x0, x1, [sp, #0]",
            "add sp, sp, #224",
            "ldp x29, x30, [sp], #16",
            "ldr x16, [x16]",
            "br x16",
            log = sym log,
        );
    }

    // ---- allocation-site history (`PEAR_ALLOC_SITES=1`) -------------------

    static SITES: std::sync::LazyLock<Mutex<std::collections::HashMap<u64, Vec<(u64, Vec<u64>)>>>> =
        std::sync::LazyLock::new(Default::default);
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn alloc_sites_on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("PEAR_ALLOC_SITES").is_some())
    }

    /// Records `ptr` as allocated by guest code at `lr`.
    extern "C" fn record_alloc(name: *const c_char, ret: u64, arg0: u64, lr: u64, fp: u64) {
        let n = unsafe { CStr::from_ptr(name) }.to_bytes();
        let ptr = if n == b"posix_memalign" {
            if ret != 0 || arg0 == 0 { return; }
            unsafe { *(arg0 as *const u64) }
        } else {
            ret
        };
        if ptr == 0 {
            return;
        }
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut frames = vec![lr];
        let mut f = fp;
        for _ in 0..8 {
            if f == 0 || f % 8 != 0 {
                break;
            }
            let (next, ret) = unsafe { (*(f as *const u64), *((f + 8) as *const u64)) };
            if ret == 0 {
                break;
            }
            frames.push(ret);
            if next <= f {
                break;
            }
            f = next;
        }
        let mut m = SITES.lock().unwrap();
        let v = m.entry(ptr).or_default();
        if v.len() >= 4 {
            v.remove(0);
        }
        v.push((seq, frames));
    }

    /// Guest call stacks that most recently received `ptr` from malloc.
    pub fn alloc_history(ptr: u64) -> Vec<(u64, Vec<u64>)> {
        SITES.lock().map(|m| m.get(&ptr).cloned().unwrap_or_default()).unwrap_or_default()
    }

    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn shared_ret() {
        core::arch::naked_asm!(
            "stp x29, x30, [sp, #-48]!",
            "mov x29, sp",
            "str x16, [sp, #16]",
            "str x0, [sp, #32]",
            "ldr x16, [x16]",
            "blr x16",
            "str x0, [sp, #24]",
            "mov x1, x0",
            "ldr x16, [sp, #16]",
            "ldr x0, [x16, #8]",
            "ldr x2, [sp, #32]",
            "ldr x3, [x29, #8]",
            "ldr x4, [x29]",
            "bl {rec}",
            "ldr x0, [sp, #24]",
            "ldp x29, x30, [sp], #48",
            "ret",
            rec = sym record_alloc,
        );
    }

    #[cfg(target_os = "linux")]
    fn is_code(addr: usize) -> bool {
        let Ok(maps) = std::fs::read_to_string("/proc/self/maps") else { return false };
        super::mach_linux::parse_maps(&maps).iter().any(|m| addr >= m.start && addr < m.end && m.prot & 4 != 0)
    }
    #[cfg(target_os = "macos")]
    fn is_code(addr: usize) -> bool {
        extern "C" {
            static mach_task_self_: u32;
            fn mach_vm_region_recurse(
                task: u32,
                addr: *mut u64,
                size: *mut u64,
                depth: *mut u32,
                info: *mut i32,
                count: *mut u32,
            ) -> i32;
        }
        // Descend through submaps (the dyld shared cache is one).
        let mut depth = 0u32;
        for _ in 0..8 {
            let mut a = addr as u64;
            let mut size = 0u64;
            let mut info = [0i32; 19];
            let mut count = 19u32;
            let rc = unsafe {
                mach_vm_region_recurse(mach_task_self_, &mut a, &mut size, &mut depth, info.as_mut_ptr(), &mut count)
            };
            if rc != 0 || (a as usize) > addr {
                return false;
            }
            if info[12] != 0 {
                depth += 1;
                continue;
            }
            return info[0] & 4 != 0;
        }
        false
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn is_code(_addr: usize) -> bool {
        false
    }

    /// Wraps a resolved libSystem function when tracing is enabled.
    pub fn wrap(sym: &str, addr: usize) -> usize {
        // ___chkstk_darwin takes its argument in x9 and must keep every register.
        let alloc_fn = matches!(sym, "_malloc" | "_calloc" | "_realloc" | "_posix_memalign");
        let want = filter().is_some() || (alloc_sites_on() && alloc_fn);
        if !cfg!(target_arch = "aarch64") || !want || sym == "___chkstk_darwin" {
            return addr;
        }
        if !is_code(addr) {
            if std::env::var_os("PEAR_CALL_TRACE_DEBUG").is_some() {
                eprintln!("[PearRuntime][call] not wrapping data symbol {sym}");
            }
            return addr;
        }
        #[cfg(target_arch = "aarch64")]
        {
            static PAGE: Mutex<(usize, usize)> = Mutex::new((0, 0));
            extern "C" {
                fn mmap(a: *mut c_void, l: usize, p: i32, f: i32, fd: i32, o: i64) -> *mut c_void;
                fn mprotect(a: *mut c_void, l: usize, p: i32) -> i32;
            }
            const CHUNK: usize = 1 << 20;
            let anon = if cfg!(target_os = "macos") { 0x1002 } else { 0x22 };
            let mut pg = PAGE.lock().unwrap();
            if pg.0 == 0 || pg.1 + 40 > CHUNK {
                let p = unsafe { mmap(std::ptr::null_mut(), CHUNK, 3, anon, -1, 0) };
                if p as isize == -1 {
                    return addr;
                }
                *pg = (p as usize, 0);
            }
            let stub = pg.0 + pg.1;
            pg.1 += 40;
            let name = std::ffi::CString::new(sym.trim_start_matches('_')).unwrap_or_default().into_raw() as u64;
            // adr x16, lit ; ldr x17, [x16, #16] ; br x17 ; nop ; lit: target, name, shared
            let words: [u32; 4] = [0x1000_0090, 0xF940_0A11, 0xD61F_0220, 0xD503_201F];
            unsafe {
                // W^X: write while RW, then flip the page(s) to RX.
                extern "C" {
                    fn getpagesize() -> i32;
                }
                let ps = getpagesize() as usize;
                let page = stub & !(ps - 1);
                let span = (stub + 40).div_ceil(ps) * ps - page;
                mprotect(page as *mut c_void, span, 3);
                let w = stub as *mut u32;
                for (i, v) in words.iter().enumerate() {
                    *w.add(i) = *v;
                }
                let q = (stub + 16) as *mut u64;
                *q = addr as u64;
                *q.add(1) = name;
                *q.add(2) = if alloc_sites_on() && alloc_fn { shared_ret as *const () as u64 } else { shared as *const () as u64 };
                mprotect(page as *mut c_void, span, 5);
                crate::pear_dyld_flush_icache(stub as *mut u8, 40);
            }
            stub
        }
    }
}

/// Minimal frame-pointer `libunwind` local-unwind API (`unw_*`), enough for
/// crash/profiling backtraces in guest code built with frame pointers
/// (mandatory in the arm64 Darwin ABI).
pub mod unw {
    use std::ffi::c_int;

    #[repr(C)]
    struct Cursor {
        magic: u64,
        fp: u64,
        lr: u64,
        sp: u64,
        pc: u64,
    }
    const MAGIC: u64 = 0x5045_4152_554e_5731;

    /// Captures the caller's fp/lr/sp; the caller's resume pc is lr.
    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    pub unsafe extern "C" fn unw_getcontext(_ctx: *mut u64) -> c_int {
        core::arch::naked_asm!(
            "str x29, [x0, #0]",
            "str x30, [x0, #8]",
            "mov x9, sp",
            "str x9, [x0, #16]",
            "mov x0, #0",
            "ret",
        );
    }
    #[cfg(not(target_arch = "aarch64"))]
    pub unsafe extern "C" fn unw_getcontext(ctx: *mut u64) -> c_int {
        *ctx = 0;
        0
    }

    pub unsafe extern "C" fn unw_init_local(cursor: *mut u64, ctx: *const u64) -> c_int {
        if cursor.is_null() || ctx.is_null() {
            return -6540; // UNW_EINVAL
        }
        let c = cursor as *mut Cursor;
        (*c).magic = MAGIC;
        (*c).fp = *ctx;
        (*c).lr = *ctx.add(1);
        (*c).sp = *ctx.add(2);
        (*c).pc = *ctx.add(1);
        0
    }

    fn plausible(fp: u64, prev: u64) -> bool {
        fp != 0 && fp % 8 == 0 && fp > prev && fp - prev < (64 << 20)
    }

    pub unsafe extern "C" fn unw_step(cursor: *mut u64) -> c_int {
        let c = cursor as *mut Cursor;
        if c.is_null() || (*c).magic != MAGIC {
            return -6540;
        }
        let fp = (*c).fp;
        if fp == 0 || !plausible(fp, (*c).sp.saturating_sub(1)) {
            return 0;
        }
        let next_fp = *(fp as *const u64);
        let ret = *((fp + 8) as *const u64);
        if ret == 0 {
            return 0;
        }
        (*c).sp = fp + 16;
        (*c).pc = ret & 0x0000_ffff_ffff_ffff;
        (*c).fp = if plausible(next_fp, fp) { next_fp } else { 0 };
        1
    }

    pub unsafe extern "C" fn unw_get_reg(cursor: *mut u64, reg: c_int, out: *mut u64) -> c_int {
        let c = cursor as *mut Cursor;
        if c.is_null() || out.is_null() || (*c).magic != MAGIC {
            return -6540;
        }
        *out = match reg {
            -1 | 32 => (*c).pc, // UNW_REG_IP / UNW_ARM64_PC
            -2 | 31 => (*c).sp, // UNW_REG_SP / UNW_ARM64_SP
            29 => (*c).fp,
            30 => (*c).lr,
            _ => return -6544, // UNW_EBADREG
        };
        0
    }
}

// ---------------------------------------------------------------------------
// Mach on Linux
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub mod mach_linux {
    use super::*;
    use std::cell::UnsafeCell;
    use std::collections::HashMap;
    use std::sync::atomic::AtomicU32;
    use std::sync::{Arc, Condvar, LazyLock, Mutex};

    const KERN_SUCCESS: i32 = 0;
    const KERN_INVALID_ADDRESS: i32 = 1;
    const KERN_PROTECTION_FAILURE: i32 = 2;
    const KERN_NO_SPACE: i32 = 3;
    const KERN_INVALID_ARGUMENT: i32 = 4;
    const KERN_FAILURE: i32 = 5;
    const KERN_OPERATION_TIMED_OUT: i32 = 49;

    extern "C" {
        fn syscall(n: i64, ...) -> i64;
        fn pthread_self() -> usize;
        fn pthread_sigqueue(t: usize, sig: c_int, val: usize) -> c_int;
        fn pthread_getattr_np(t: usize, attr: *mut c_void) -> c_int;
        fn pthread_attr_getstack(attr: *const c_void, addr: *mut *mut c_void, size: *mut usize) -> c_int;
        fn pthread_attr_destroy(attr: *mut c_void) -> c_int;
        fn pthread_getcpuclockid(t: usize, id: *mut c_int) -> c_int;
        fn pthread_exit(v: *mut c_void) -> !;
        fn clock_gettime(id: c_int, ts: *mut [i64; 2]) -> c_int;
        fn sigaction(sig: c_int, act: *const LinuxSigaction, old: *mut LinuxSigaction) -> c_int;
        fn __libc_current_sigrtmin() -> c_int;
        fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, len: usize) -> c_int;
        fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
        fn ftruncate(fd: c_int, len: i64) -> c_int;
        fn close(fd: c_int) -> c_int;
        fn getpid() -> c_int;
        fn getrusage(who: c_int, ru: *mut [i64; 18]) -> c_int;
    }

    const SYS_FUTEX: i64 = 98;
    const SYS_GETTID: i64 = 178;
    const SYS_MEMFD_CREATE: i64 = 279;
    const SYS_PROCESS_VM_READV: i64 = 270;
    const FUTEX_WAIT_PRIVATE: i64 = 128;
    const FUTEX_WAKE_PRIVATE: i64 = 129;

    #[repr(C)]
    pub struct LinuxSigaction {
        pub handler: usize,
        pub mask: [u64; 16],
        pub flags: c_int,
        pub _pad: c_int,
        pub restorer: usize,
    }
    pub const L_SA_SIGINFO: c_int = 4;
    pub const L_SA_RESTART: c_int = 0x1000_0000;

    /// Host MMU page size: what mmap/munmap/mprotect alignment is checked against.
    fn page() -> usize {
        static PAGE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *PAGE.get_or_init(|| {
            extern "C" {
                fn getpagesize() -> c_int;
            }
            (unsafe { getpagesize() } as usize).max(4096)
        })
    }
    fn round_up(n: usize) -> usize {
        let p = page();
        n.div_ceil(p) * p
    }
    pub fn gettid() -> i32 {
        unsafe { syscall(SYS_GETTID) as i32 }
    }

    pub fn symbol(sym: &str) -> Option<usize> {
        match sym {
            "_mach_thread_self" => fptr!(mach_thread_self),
            "_pthread_from_mach_thread_np" => fptr!(pthread_from_mach_thread_np),
            "_pthread_main_np" => fptr!(pthread_main_np),
            "_pthread_get_stackaddr_np" => fptr!(pthread_get_stackaddr_np),
            "_pthread_get_stacksize_np" => fptr!(pthread_get_stacksize_np),
            "_pthread_introspection_hook_install" => fptr!(pthread_introspection_hook_install),
            "_thread_suspend" => fptr!(thread_suspend),
            "_thread_resume" => fptr!(thread_resume),
            "_thread_get_state" => fptr!(thread_get_state),
            "_thread_info" => fptr!(thread_info),
            "_thread_terminate" => fptr!(thread_terminate),
            "_task_threads" => fptr!(task_threads),
            "_semaphore_create" => fptr!(semaphore_create),
            "_semaphore_destroy" => fptr!(semaphore_destroy),
            "_semaphore_signal" => fptr!(semaphore_signal),
            "_semaphore_signal_all" => fptr!(semaphore_signal_all),
            "_semaphore_wait" => fptr!(semaphore_wait),
            "_semaphore_timedwait" => fptr!(semaphore_timedwait),
            "_vm_allocate" | "_mach_vm_allocate" => fptr!(vm_allocate),
            "_vm_deallocate" | "_mach_vm_deallocate" => fptr!(vm_deallocate),
            "_vm_protect" | "_mach_vm_protect" => fptr!(vm_protect),
            "_vm_read_overwrite" | "_mach_vm_read_overwrite" => fptr!(vm_read_overwrite),
            "_vm_region_64" | "_mach_vm_region" => fptr!(vm_region_64),
            "_vm_region_recurse_64" | "_mach_vm_region_recurse" => fptr!(vm_region_recurse_64),
            "_mach_make_memory_entry_64" => fptr!(mach_make_memory_entry_64),
            "_vm_map" | "_mach_vm_map" => fptr!(vm_map),
            "_vm_page_mask" => {
                VM_PAGE_MASK.store(page() - 1, Ordering::Relaxed);
                Some(&raw const VM_PAGE_MASK as usize)
            }
            "_host_page_size" => fptr!(host_page_size),
            "_host_processor_info" => fptr!(host_processor_info),
            "_host_statistics" | "_host_statistics64" => fptr!(host_statistics),
            "_task_info" => fptr!(task_info),
            "_mach_port_insert_right" | "_mach_port_move_member" => fptr!(kern_ok),
            "_mach_port_request_notification" => fptr!(mach_port_request_notification),
            "_task_get_exception_ports" | "_thread_get_exception_ports" => fptr!(get_exception_ports),
            "_task_set_exception_ports" | "_thread_set_exception_ports" => fptr!(kern_ok),
            "_task_swap_exception_ports" | "_thread_swap_exception_ports" => fptr!(swap_exception_ports),
            "_exception_raise" | "_exception_raise_state" | "_exception_raise_state_identity" => {
                fptr!(kern_failure)
            }
            "_mig_get_reply_port" => fptr!(mig_get_reply_port),
            "_mig_dealloc_reply_port" | "_mig_put_reply_port" => fptr!(kern_ok),
            "_NDR_record" => Some(&raw const NDR_RECORD as usize),
            _ => None,
        }
    }

    static VM_PAGE_MASK: AtomicUsize = AtomicUsize::new(4095);
    /// `NDR_record_t` for little-endian ASCII IEEE (mach/ndr.h).
    static NDR_RECORD: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];

    extern "C" fn kern_ok() -> i32 {
        KERN_SUCCESS
    }
    extern "C" fn kern_failure() -> i32 {
        KERN_FAILURE
    }

    // ---- thread ports ------------------------------------------------------

    pub struct ThreadSlot {
        pub pthread: usize,
        tid: AtomicI32,
        /// Darwin `arm_thread_state64_t`: x0-x28, fp, lr, sp, pc, cpsr.
        regs: UnsafeCell<[u64; 34]>,
        acked: AtomicU32,
        resume_gen: AtomicU32,
        suspend_count: AtomicI32,
        owned: std::sync::atomic::AtomicBool,
    }
    unsafe impl Sync for ThreadSlot {}
    unsafe impl Send for ThreadSlot {}

    const THREAD_PORT_BASE: u32 = 0x5000_0000;
    static NEXT_THREAD_PORT: AtomicU32 = AtomicU32::new(THREAD_PORT_BASE + 1);

    #[derive(Default)]
    struct Registry {
        by_port: HashMap<u32, Arc<ThreadSlot>>,
        by_pthread: HashMap<usize, u32>,
    }
    static THREADS: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);

    struct OwnGuard(u32);
    impl Drop for OwnGuard {
        fn drop(&mut self) {
            if let Ok(mut r) = THREADS.lock() {
                if let Some(slot) = r.by_port.remove(&self.0) {
                    r.by_pthread.remove(&slot.pthread);
                }
            }
        }
    }
    thread_local! {
        static OWN_PORT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        static OWN_GUARD: std::cell::RefCell<Option<OwnGuard>> = const { std::cell::RefCell::new(None) };
    }

    fn new_slot(pthread: usize) -> Arc<ThreadSlot> {
        Arc::new(ThreadSlot {
            pthread,
            tid: AtomicI32::new(0),
            regs: UnsafeCell::new([0; 34]),
            acked: AtomicU32::new(0),
            resume_gen: AtomicU32::new(0),
            suspend_count: AtomicI32::new(0),
            owned: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Mach port name for a pthread (stable for the thread's lifetime).
    pub fn port_for_pthread(t: usize) -> u32 {
        let me = unsafe { pthread_self() };
        if t == me {
            return self_port();
        }
        let mut r = THREADS.lock().unwrap();
        if let Some(&p) = r.by_pthread.get(&t) {
            return p;
        }
        let p = NEXT_THREAD_PORT.fetch_add(1, Ordering::Relaxed);
        r.by_pthread.insert(t, p);
        r.by_port.insert(p, new_slot(t));
        p
    }

    /// Registers the calling thread (port + exit cleanup) and returns its port.
    pub fn self_port() -> u32 {
        let cached = OWN_PORT.with(|c| c.get());
        if cached != 0 {
            return cached;
        }
        let me = unsafe { pthread_self() };
        let port = {
            let mut r = THREADS.lock().unwrap();
            let p = match r.by_pthread.get(&me) {
                Some(&p) => p,
                None => {
                    let p = NEXT_THREAD_PORT.fetch_add(1, Ordering::Relaxed);
                    r.by_pthread.insert(me, p);
                    r.by_port.insert(p, new_slot(me));
                    p
                }
            };
            if let Some(s) = r.by_port.get(&p) {
                s.tid.store(gettid(), Ordering::Relaxed);
                s.owned.store(true, Ordering::Relaxed);
            }
            p
        };
        OWN_PORT.with(|c| c.set(port));
        // During thread teardown the guard's TLS slot may already be gone.
        let _ = OWN_GUARD.try_with(|g| {
            if let Ok(mut g) = g.try_borrow_mut() {
                *g = Some(OwnGuard(port));
            }
        });
        port
    }

    fn slot(port: u32) -> Option<Arc<ThreadSlot>> {
        THREADS.lock().ok()?.by_port.get(&port).cloned()
    }

    extern "C" fn mach_thread_self() -> u32 {
        self_port()
    }

    extern "C" fn pthread_from_mach_thread_np(port: u32) -> usize {
        slot(port).map(|s| s.pthread).unwrap_or(0)
    }

    extern "C" fn pthread_main_np() -> c_int {
        (gettid() == unsafe { getpid() }) as c_int
    }

    fn stack_bounds(t: usize) -> Option<(usize, usize)> {
        let mut attr = [0u64; 8];
        unsafe {
            if pthread_getattr_np(t, attr.as_mut_ptr() as *mut c_void) != 0 {
                return None;
            }
            let mut addr = std::ptr::null_mut();
            let mut size = 0usize;
            let rc = pthread_attr_getstack(attr.as_ptr() as *const c_void, &mut addr, &mut size);
            pthread_attr_destroy(attr.as_mut_ptr() as *mut c_void);
            (rc == 0).then_some((addr as usize, size))
        }
    }

    /// Darwin returns the *top* (highest address) of the stack.
    extern "C" fn pthread_get_stackaddr_np(t: usize) -> usize {
        stack_bounds(t).map(|(a, s)| a + s).unwrap_or(0)
    }
    extern "C" fn pthread_get_stacksize_np(t: usize) -> usize {
        stack_bounds(t).map(|(_, s)| s).unwrap_or(512 << 10)
    }

    static INTROSPECTION_HOOK: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn pthread_introspection_hook_install(hook: usize) -> usize {
        INTROSPECTION_HOOK.swap(hook, Ordering::AcqRel)
    }

    // ---- stop-the-world thread suspension ---------------------------------

    fn futex_wait(addr: &AtomicU32, val: u32, timeout_ms: Option<u64>) {
        let ts;
        let tsp = match timeout_ms {
            Some(ms) => {
                ts = [(ms / 1000) as i64, ((ms % 1000) * 1_000_000) as i64];
                &ts as *const [i64; 2]
            }
            None => std::ptr::null(),
        };
        unsafe {
            syscall(SYS_FUTEX, addr as *const AtomicU32, FUTEX_WAIT_PRIVATE, val as i64, tsp);
        }
    }
    fn futex_wake(addr: &AtomicU32) {
        unsafe {
            syscall(SYS_FUTEX, addr as *const AtomicU32, FUTEX_WAKE_PRIVATE, i32::MAX as i64);
        }
    }

    pub fn suspend_signal() -> c_int {
        unsafe { __libc_current_sigrtmin() + 3 }
    }

    /// Runs on the target thread: snapshot registers, acknowledge, then park
    /// until the matching `thread_resume`. Only atomics and raw futex calls.
    unsafe extern "C" fn suspend_handler(_sig: c_int, info: *mut u8, uc: *mut u8) {
        let slot = *(info.add(24) as *const usize) as *const ThreadSlot; // si_value.sival_ptr
        if slot.is_null() || uc.is_null() {
            return;
        }
        let slot = &*slot;
        let mc = uc.add(176); // ucontext_t.uc_mcontext
        let regs = &mut *slot.regs.get();
        for (i, r) in regs.iter_mut().enumerate().take(31) {
            *r = *(mc.add(8 + i * 8) as *const u64);
        }
        regs[31] = *(mc.add(256) as *const u64); // sp
        regs[32] = *(mc.add(264) as *const u64); // pc
        regs[33] = *(mc.add(272) as *const u64); // pstate
        let gen = slot.resume_gen.load(Ordering::Acquire);
        slot.acked.store(1, Ordering::Release);
        futex_wake(&slot.acked);
        while slot.resume_gen.load(Ordering::Acquire) == gen {
            futex_wait(&slot.resume_gen, gen, None);
        }
    }

    fn install_suspend_handler() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let act = LinuxSigaction {
                handler: suspend_handler as *const () as usize,
                mask: [!0u64; 16],
                flags: L_SA_SIGINFO | L_SA_RESTART,
                _pad: 0,
                restorer: 0,
            };
            sigaction(suspend_signal(), &act, std::ptr::null_mut());
        });
    }

    extern "C" fn thread_suspend(port: u32) -> i32 {
        let Some(s) = slot(port) else { return KERN_INVALID_ARGUMENT };
        install_suspend_handler();
        if s.suspend_count.fetch_add(1, Ordering::AcqRel) > 0 {
            return KERN_SUCCESS;
        }
        s.acked.store(0, Ordering::Release);
        let rc = unsafe { pthread_sigqueue(s.pthread, suspend_signal(), Arc::as_ptr(&s) as usize) };
        if rc != 0 {
            s.suspend_count.fetch_sub(1, Ordering::AcqRel);
            return KERN_INVALID_ARGUMENT;
        }
        let mut waited = 0u64;
        while s.acked.load(Ordering::Acquire) == 0 {
            futex_wait(&s.acked, 0, Some(100));
            waited += 100;
            if waited >= 10_000 {
                eprintln!("[pear-runtime] thread_suspend: port {port:#x} did not stop within 10s");
                waited = 0;
            }
        }
        KERN_SUCCESS
    }

    extern "C" fn thread_resume(port: u32) -> i32 {
        let Some(s) = slot(port) else { return KERN_INVALID_ARGUMENT };
        let prev = s.suspend_count.fetch_sub(1, Ordering::AcqRel);
        if prev <= 0 {
            s.suspend_count.fetch_add(1, Ordering::AcqRel);
            return KERN_FAILURE;
        }
        if prev == 1 {
            s.resume_gen.fetch_add(1, Ordering::AcqRel);
            futex_wake(&s.resume_gen);
        }
        KERN_SUCCESS
    }

    #[cfg(target_arch = "aarch64")]
    fn current_regs() -> [u64; 34] {
        let (fp, lr, sp): (u64, u64, u64);
        unsafe {
            core::arch::asm!("mov {0}, x29", "mov {1}, x30", "mov {2}, sp", out(reg) fp, out(reg) lr, out(reg) sp);
        }
        let mut r = [0u64; 34];
        r[29] = fp;
        r[30] = lr;
        r[31] = sp;
        r[32] = lr;
        r
    }
    #[cfg(not(target_arch = "aarch64"))]
    fn current_regs() -> [u64; 34] {
        [0; 34]
    }

    const ARM_UNIFIED_THREAD_STATE: i32 = 1;
    const ARM_THREAD_STATE64: i32 = 6;
    const ARM_THREAD_STATE64_COUNT: u32 = 68;

    unsafe fn write_state64(regs: &[u64; 34], out: *mut u32) {
        let o = out as *mut u64;
        for i in 0..33 {
            *o.add(i) = regs[i];
        }
        *out.add(66) = regs[33] as u32; // cpsr
        *out.add(67) = 0; // __pad / flags
    }

    unsafe extern "C" fn thread_get_state(port: u32, flavor: i32, out: *mut u32, count: *mut u32) -> i32 {
        if out.is_null() || count.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let regs = if port == self_port() {
            current_regs()
        } else {
            let Some(s) = slot(port) else { return KERN_INVALID_ARGUMENT };
            *s.regs.get()
        };
        match flavor {
            ARM_THREAD_STATE64 => {
                if *count < ARM_THREAD_STATE64_COUNT {
                    return KERN_INVALID_ARGUMENT;
                }
                write_state64(&regs, out);
                *count = ARM_THREAD_STATE64_COUNT;
            }
            ARM_UNIFIED_THREAD_STATE => {
                if *count < ARM_THREAD_STATE64_COUNT + 2 {
                    return KERN_INVALID_ARGUMENT;
                }
                *out = ARM_THREAD_STATE64 as u32;
                *out.add(1) = ARM_THREAD_STATE64_COUNT;
                write_state64(&regs, out.add(2));
                *count = ARM_THREAD_STATE64_COUNT + 2;
            }
            _ => {
                // Exception / NEON / debug state: report an all-zero snapshot.
                std::ptr::write_bytes(out, 0, (*count).min(260) as usize);
            }
        }
        KERN_SUCCESS
    }

    unsafe extern "C" fn thread_info(port: u32, flavor: i32, out: *mut i32, count: *mut u32) -> i32 {
        if out.is_null() || count.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let Some(s) = slot(port) else { return KERN_INVALID_ARGUMENT };
        let n = (*count).min(64) as usize;
        std::ptr::write_bytes(out, 0, n);
        match flavor {
            3 => {
                // THREAD_BASIC_INFO
                let mut clk = 0;
                let mut ts = [0i64; 2];
                if pthread_getcpuclockid(s.pthread, &mut clk) == 0 && clock_gettime(clk, &mut ts) == 0 && n >= 10 {
                    *out = ts[0] as i32; // user_time.seconds
                    *out.add(1) = (ts[1] / 1000) as i32; // user_time.microseconds
                }
                if n >= 10 {
                    *out.add(5) = 1; // policy POLICY_TIMESHARE
                    *out.add(6) = if s.suspend_count.load(Ordering::Relaxed) > 0 { 2 } else { 1 }; // run_state
                    *out.add(8) = s.suspend_count.load(Ordering::Relaxed);
                }
                *count = n.min(10) as u32;
            }
            4 => {
                // THREAD_IDENTIFIER_INFO: thread_id, thread_handle, dispatch_qaddr
                if n >= 6 {
                    let o = out as *mut u64;
                    let tid = s.tid.load(Ordering::Relaxed);
                    *o = if tid != 0 { tid as u64 } else { port as u64 };
                    *o.add(1) = s.pthread as u64;
                }
                *count = n.min(6) as u32;
            }
            _ => {}
        }
        KERN_SUCCESS
    }

    extern "C" fn thread_terminate(port: u32) -> i32 {
        if port == self_port() {
            unsafe { pthread_exit(std::ptr::null_mut()) }
        }
        KERN_FAILURE
    }

    unsafe fn vm_alloc_anon(bytes: usize) -> *mut c_void {
        let p = arena::map(std::ptr::null_mut(), round_up(bytes.max(1)), 3, 0x22, -1, 0);
        if p as isize == -1 { std::ptr::null_mut() } else { p }
    }

    unsafe extern "C" fn task_threads(_task: u32, list: *mut *mut u32, count: *mut u32) -> i32 {
        if list.is_null() || count.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        self_port();
        let ports: Vec<u32> = {
            let r = THREADS.lock().unwrap();
            let mut v: Vec<u32> =
                r.by_port.iter().filter(|(_, s)| s.owned.load(Ordering::Relaxed)).map(|(&p, _)| p).collect();
            v.sort_unstable();
            v
        };
        let buf = vm_alloc_anon(ports.len() * 4) as *mut u32;
        if buf.is_null() {
            return KERN_NO_SPACE;
        }
        std::ptr::copy_nonoverlapping(ports.as_ptr(), buf, ports.len());
        *list = buf;
        *count = ports.len() as u32;
        KERN_SUCCESS
    }

    // ---- semaphores -------------------------------------------------------

    type Sem = Arc<(Mutex<i64>, Condvar)>;
    static SEMS: LazyLock<Mutex<HashMap<u32, Sem>>> = LazyLock::new(Default::default);
    static NEXT_SEM: AtomicU32 = AtomicU32::new(0x6000_0001);

    fn sem(port: u32) -> Option<Sem> {
        SEMS.lock().ok()?.get(&port).cloned()
    }

    unsafe extern "C" fn semaphore_create(_task: u32, out: *mut u32, _policy: i32, value: i32) -> i32 {
        if out.is_null() || value < 0 {
            return KERN_INVALID_ARGUMENT;
        }
        let p = NEXT_SEM.fetch_add(1, Ordering::Relaxed);
        SEMS.lock().unwrap().insert(p, Arc::new((Mutex::new(value as i64), Condvar::new())));
        *out = p;
        KERN_SUCCESS
    }
    extern "C" fn semaphore_destroy(_task: u32, s: u32) -> i32 {
        if SEMS.lock().unwrap().remove(&s).is_some() { KERN_SUCCESS } else { KERN_INVALID_ARGUMENT }
    }
    extern "C" fn semaphore_signal(s: u32) -> i32 {
        let Some(e) = sem(s) else { return KERN_INVALID_ARGUMENT };
        *e.0.lock().unwrap() += 1;
        e.1.notify_one();
        KERN_SUCCESS
    }
    extern "C" fn semaphore_signal_all(s: u32) -> i32 {
        let Some(e) = sem(s) else { return KERN_INVALID_ARGUMENT };
        let mut v = e.0.lock().unwrap();
        if *v < 0 {
            *v = 0;
        }
        e.1.notify_all();
        KERN_SUCCESS
    }
    fn sem_wait(s: u32, timeout: Option<std::time::Duration>) -> i32 {
        let Some(e) = sem(s) else { return KERN_INVALID_ARGUMENT };
        let mut v = e.0.lock().unwrap();
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        while *v <= 0 {
            match deadline {
                None => v = e.1.wait(v).unwrap(),
                Some(d) => {
                    let now = std::time::Instant::now();
                    if now >= d {
                        return KERN_OPERATION_TIMED_OUT;
                    }
                    v = e.1.wait_timeout(v, d - now).unwrap().0;
                }
            }
        }
        *v -= 1;
        KERN_SUCCESS
    }
    extern "C" fn semaphore_wait(s: u32) -> i32 {
        sem_wait(s, None)
    }
    /// `mach_timespec_t` (u32 sec, i32 nsec) arrives packed in one register.
    extern "C" fn semaphore_timedwait(s: u32, ts: u64) -> i32 {
        let sec = ts as u32 as u64;
        let nsec = ((ts >> 32) as i32).clamp(0, 999_999_999) as u32;
        sem_wait(s, Some(std::time::Duration::new(sec, nsec)))
    }

    // ---- guest address-space arena ---------------------------------------
    //
    // iOS user space ends below 2^36 (MACH_VM_MAX_ADDRESS), and engines size
    // address-indexed tables (segment maps, page bitmaps) for that. Linux
    // places mmap() near 2^48, so anonymous/file mappings requested by the
    // guest are carved from a reserved low window instead.

    pub mod arena {
        use super::*;
        use std::collections::BTreeMap;

        pub const BASE: usize = 0x4_0000_0000;
        pub const END: usize = 0xF_C000_0000;
        const PROT_NONE: c_int = 0;
        const MAP_PRIVATE: c_int = 0x02;
        const MAP_FIXED: c_int = 0x10;
        const MAP_ANON: c_int = 0x20;
        const MAP_NORESERVE: c_int = 0x4000;
        const MAP_FIXED_NOREPLACE: c_int = 0x10_0000;

        /// Free ranges, start -> length (page multiples, coalesced).
        pub struct Free(pub BTreeMap<usize, usize>);

        impl Free {
            pub fn alloc(&mut self, len: usize) -> Option<usize> {
                let (&start, &flen) = self.0.iter().find(|(_, &l)| l >= len)?;
                self.0.remove(&start);
                if flen > len {
                    self.0.insert(start + len, flen - len);
                }
                Some(start)
            }
            /// Marks `[a, a+len)` used (MAP_FIXED into the window).
            pub fn carve(&mut self, a: usize, len: usize) {
                let end = a + len;
                let hits: Vec<(usize, usize)> =
                    self.0.range(..end).filter(|(&s, &l)| s + l > a).map(|(&s, &l)| (s, l)).collect();
                for (s, l) in hits {
                    self.0.remove(&s);
                    if s < a {
                        self.0.insert(s, a - s);
                    }
                    if s + l > end {
                        self.0.insert(end, s + l - end);
                    }
                }
            }
            pub fn release(&mut self, a: usize, len: usize) {
                self.carve(a, len); // idempotent for double frees
                let mut start = a;
                let mut l = len;
                if let Some((&ps, &pl)) = self.0.range(..a).next_back() {
                    if ps + pl == a {
                        self.0.remove(&ps);
                        start = ps;
                        l += pl;
                    }
                }
                if let Some(&nl) = self.0.get(&(a + len)) {
                    self.0.remove(&(a + len));
                    l += nl;
                }
                self.0.insert(start, l);
            }
        }

        static FREE: LazyLock<Mutex<Option<Free>>> = LazyLock::new(|| {
            let p = unsafe {
                mmap(
                    BASE as *mut c_void,
                    END - BASE,
                    PROT_NONE,
                    MAP_PRIVATE | MAP_ANON | MAP_NORESERVE | MAP_FIXED_NOREPLACE,
                    -1,
                    0,
                )
            };
            if p as usize != BASE {
                if p as isize != -1 {
                    unsafe { munmap(p, END - BASE) };
                }
                eprintln!("[pear-runtime] guest VM arena unavailable; using host mmap placement");
                return Mutex::new(None);
            }
            Mutex::new(Some(Free(BTreeMap::from([(BASE, END - BASE)]))))
        });

        /// An 8 MiB thread stack (plus a guard page) inside the guest window.
        /// Stacks are not reclaimed: guest threads are long-lived.
        pub fn thread_stack() -> Option<(*mut c_void, usize)> {
            const SIZE: usize = 8 << 20;
            let guard = page();
            let base = unsafe { map(std::ptr::null_mut(), SIZE + guard, 3, MAP_PRIVATE | MAP_ANON, -1, 0) };
            if base as isize == -1 || !contains(base as usize, SIZE) {
                return None;
            }
            unsafe { mprotect(base, guard, 0) };
            Some((unsafe { (base as *mut u8).add(guard) } as *mut c_void, SIZE))
        }

        pub fn contains(a: usize, len: usize) -> bool {
            a >= BASE && a.saturating_add(len) <= END
        }

        /// `mmap` for guest requests. `lflags` are already Linux flags.
        pub unsafe fn map(addr: *mut c_void, len: usize, prot: c_int, lflags: c_int, fd: c_int, off: i64) -> *mut c_void {
            let len = round_up(len.max(1));
            if lflags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0 {
                let r = mmap(addr, len, prot, lflags, fd, off);
                if r as isize != -1 && contains(r as usize, len) {
                    if let Some(f) = FREE.lock().unwrap().as_mut() {
                        f.carve(r as usize, len);
                    }
                }
                return r;
            }
            let slot = FREE.lock().unwrap().as_mut().and_then(|f| f.alloc(len));
            let Some(a) = slot else { return mmap(addr, len, prot, lflags, fd, off) };
            let r = mmap(a as *mut c_void, len, prot, lflags | MAP_FIXED, fd, off);
            if r as isize == -1 {
                reserve(a, len);
                if let Some(f) = FREE.lock().unwrap().as_mut() {
                    f.release(a, len);
                }
            }
            r
        }

        unsafe fn reserve(a: usize, len: usize) {
            mmap(a as *mut c_void, len, PROT_NONE, MAP_PRIVATE | MAP_ANON | MAP_NORESERVE | MAP_FIXED, -1, 0);
        }

        /// `munmap` for guest requests: window pages go back to the arena.
        pub unsafe fn unmap(addr: *mut c_void, len: usize) -> c_int {
            let a = addr as usize;
            let len = round_up(len);
            if !contains(a, len) || FREE.lock().unwrap().is_none() {
                return munmap(addr, len);
            }
            reserve(a, len);
            if let Some(f) = FREE.lock().unwrap().as_mut() {
                f.release(a, len);
            }
            0
        }
    }

    pub unsafe extern "C" fn guest_munmap(addr: *mut c_void, len: usize) -> c_int {
        arena::unmap(addr, len)
    }

    // ---- virtual memory ---------------------------------------------------

    struct VmRegion {
        len: usize,
        fd: c_int,
    }
    static VM_REGIONS: LazyLock<Mutex<HashMap<usize, VmRegion>>> = LazyLock::new(Default::default);
    struct MemEntry {
        fd: c_int,
        off: usize,
    }
    static MEM_ENTRIES: LazyLock<Mutex<HashMap<u32, MemEntry>>> = LazyLock::new(Default::default);
    static NEXT_MEM_ENTRY: AtomicU32 = AtomicU32::new(0x7000_0001);

    /// `vm_allocate`: zero-filled pages. Backed by a memfd so that a later
    /// `mach_make_memory_entry_64` + `vm_map` can alias the same pages (the
    /// classic "virtual ring buffer" idiom).
    unsafe extern "C" fn vm_allocate(_task: u32, addr: *mut u64, size: usize, flags: c_int) -> i32 {
        if addr.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let len = round_up(size.max(1));
        let anywhere = flags & 1 != 0;
        let fd = syscall(SYS_MEMFD_CREATE, c"pear-vm".as_ptr(), 1i64 /* MFD_CLOEXEC */) as c_int;
        let (map_flags, use_fd) = if fd >= 0 && ftruncate(fd, len as i64) == 0 {
            (0x01, fd) // MAP_SHARED
        } else {
            if fd >= 0 {
                close(fd);
            }
            (0x22, -1) // MAP_PRIVATE | MAP_ANONYMOUS
        };
        let (hint, fixed) = if anywhere { (std::ptr::null_mut(), 0) } else { (*addr as *mut c_void, 0x10_0000) };
        let p = arena::map(hint, len, 3, map_flags | fixed, use_fd, 0);
        if p as isize == -1 {
            if use_fd >= 0 {
                close(use_fd);
            }
            return KERN_NO_SPACE;
        }
        VM_REGIONS.lock().unwrap().insert(p as usize, VmRegion { len, fd: use_fd });
        *addr = p as u64;
        KERN_SUCCESS
    }

    unsafe extern "C" fn vm_deallocate(_task: u32, addr: u64, size: usize) -> i32 {
        if size == 0 {
            return KERN_SUCCESS;
        }
        let a = addr as usize & !(page() - 1);
        let len = round_up(size + (addr as usize - a));
        if arena::unmap(a as *mut c_void, len) != 0 {
            return KERN_INVALID_ADDRESS;
        }
        let mut regs = VM_REGIONS.lock().unwrap();
        if let Some(r) = regs.get(&a) {
            if r.len <= len {
                if r.fd >= 0 {
                    close(r.fd);
                }
                regs.remove(&a);
            }
        }
        KERN_SUCCESS
    }

    unsafe extern "C" fn vm_protect(_task: u32, addr: u64, size: usize, set_max: c_int, prot: c_int) -> i32 {
        if set_max != 0 {
            return KERN_SUCCESS;
        }
        let a = addr as usize & !(page() - 1);
        let len = round_up(size + (addr as usize - a));
        if mprotect(a as *mut c_void, len, prot & 7) == 0 { KERN_SUCCESS } else { KERN_PROTECTION_FAILURE }
    }

    /// Fault-safe copy from our own address space (crash reporters probe
    /// arbitrary pointers through this).
    unsafe extern "C" fn vm_read_overwrite(_task: u32, addr: u64, size: usize, data: u64, out: *mut usize) -> i32 {
        if !safe_copy(addr as usize, data as usize, size) {
            return KERN_INVALID_ADDRESS;
        }
        if !out.is_null() {
            *out = size;
        }
        KERN_SUCCESS
    }

    /// Copies `size` bytes without faulting on unmapped source pages.
    /// `process_vm_readv` first; where seccomp/ptrace policy forbids it
    /// (containers), route the bytes through a pipe, where the kernel turns a
    /// bad source pointer into `EFAULT` instead of a signal.
    unsafe fn safe_copy(src: usize, dst: usize, size: usize) -> bool {
        extern "C" {
            fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
            fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
            fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
        }
        if size == 0 {
            return true;
        }
        let local = [dst, size];
        let remote = [src, size];
        let n = syscall(SYS_PROCESS_VM_READV, getpid() as i64, local.as_ptr(), 1i64, remote.as_ptr(), 1i64, 0i64);
        if n >= 0 {
            return n as usize == size;
        }
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err != 1 && err != 38 {
            return false; // EFAULT etc.: genuinely unreadable
        }
        static PIPE: std::sync::Mutex<[c_int; 2]> = std::sync::Mutex::new([-1, -1]);
        let mut p = PIPE.lock().unwrap();
        if p[0] < 0 && pipe2(p.as_mut_ptr(), 0o2000000 /* O_CLOEXEC */) != 0 {
            return false;
        }
        let mut done = 0;
        while done < size {
            let chunk = (size - done).min(4096);
            let w = write(p[1], (src + done) as *const c_void, chunk);
            if w <= 0 {
                return false;
            }
            let mut got = 0;
            while got < w as usize {
                let r = read(p[0], (dst + done + got) as *mut c_void, w as usize - got);
                if r <= 0 {
                    return false;
                }
                got += r as usize;
            }
            done += w as usize;
        }
        true
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct MapsEntry {
        pub start: usize,
        pub end: usize,
        pub prot: i32,
        pub shared: bool,
        pub offset: u64,
    }

    pub fn parse_maps(text: &str) -> Vec<MapsEntry> {
        text.lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                let range = it.next()?;
                let perms = it.next()?.as_bytes();
                let offset = u64::from_str_radix(it.next()?, 16).ok()?;
                let (s, e) = range.split_once('-')?;
                let mut prot = 0;
                if perms.first() == Some(&b'r') {
                    prot |= 1;
                }
                if perms.get(1) == Some(&b'w') {
                    prot |= 2;
                }
                if perms.get(2) == Some(&b'x') {
                    prot |= 4;
                }
                Some(MapsEntry {
                    start: usize::from_str_radix(s, 16).ok()?,
                    end: usize::from_str_radix(e, 16).ok()?,
                    prot,
                    shared: perms.get(3) == Some(&b's'),
                    offset,
                })
            })
            .collect()
    }

    fn region_at(addr: usize) -> Option<MapsEntry> {
        let text = std::fs::read_to_string("/proc/self/maps").ok()?;
        parse_maps(&text).into_iter().find(|e| e.end > addr)
    }

    /// `vm_region_64` with `VM_REGION_BASIC_INFO_64` (9 words, packed(4)).
    unsafe extern "C" fn vm_region_64(
        _task: u32,
        addr: *mut u64,
        size: *mut u64,
        _flavor: c_int,
        info: *mut u32,
        count: *mut u32,
        object: *mut u32,
    ) -> i32 {
        if addr.is_null() || size.is_null() || info.is_null() || count.is_null() || *count < 9 {
            return KERN_INVALID_ARGUMENT;
        }
        let Some(r) = region_at(*addr as usize) else { return KERN_INVALID_ADDRESS };
        *addr = r.start as u64;
        *size = (r.end - r.start) as u64;
        std::ptr::write_bytes(info, 0, 9);
        *info = r.prot as u32; // protection
        *info.add(1) = 7; // max_protection
        *info.add(2) = if r.shared { 0 } else { 1 }; // inheritance: SHARE / COPY
        *info.add(3) = r.shared as u32;
        (info.add(5) as *mut u64).write_unaligned(r.offset);
        *count = 9;
        if !object.is_null() {
            *object = 0;
        }
        KERN_SUCCESS
    }

    /// `vm_region_recurse_64` with `vm_region_submap_info_64` (19 words).
    unsafe extern "C" fn vm_region_recurse_64(
        _task: u32,
        addr: *mut u64,
        size: *mut u64,
        depth: *mut u32,
        info: *mut u32,
        count: *mut u32,
    ) -> i32 {
        if addr.is_null() || size.is_null() || info.is_null() || count.is_null() || *count < 16 {
            return KERN_INVALID_ARGUMENT;
        }
        let Some(r) = region_at(*addr as usize) else { return KERN_INVALID_ADDRESS };
        *addr = r.start as u64;
        *size = (r.end - r.start) as u64;
        let n = (*count).min(19) as usize;
        std::ptr::write_bytes(info, 0, n);
        *info = r.prot as u32;
        *info.add(1) = 7;
        *info.add(2) = if r.shared { 0 } else { 1 };
        (info.add(3) as *mut u64).write_unaligned(r.offset);
        *info.add(6) = ((r.end - r.start) / page()) as u32; // pages_resident (upper bound)
        *info.add(10) = 1; // ref_count
        *info.add(11) = if r.shared { 3 << 24 } else { 1 << 24 }; // share_mode SM_SHARED / SM_COW
        if !depth.is_null() {
            *depth = 0;
        }
        *count = n as u32;
        KERN_SUCCESS
    }

    unsafe extern "C" fn mach_make_memory_entry_64(
        _task: u32,
        size: *mut u64,
        offset: u64,
        _perm: c_int,
        handle: *mut u32,
        _parent: u32,
    ) -> i32 {
        if size.is_null() || handle.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let a = offset as usize;
        let regs = VM_REGIONS.lock().unwrap();
        let Some((&base, r)) = regs.iter().find(|(&b, r)| a >= b && a + (*size as usize) <= b + r.len) else {
            return KERN_INVALID_ARGUMENT;
        };
        if r.fd < 0 {
            return KERN_INVALID_ARGUMENT;
        }
        let h = NEXT_MEM_ENTRY.fetch_add(1, Ordering::Relaxed);
        MEM_ENTRIES.lock().unwrap().insert(h, MemEntry { fd: r.fd, off: a - base });
        *handle = h;
        KERN_SUCCESS
    }

    #[allow(clippy::too_many_arguments)]
    unsafe extern "C" fn vm_map(
        _task: u32,
        addr: *mut u64,
        size: usize,
        _mask: u64,
        flags: c_int,
        object: u32,
        offset: u64,
        _copy: c_int,
        cur_prot: c_int,
        _max_prot: c_int,
        _inherit: u32,
    ) -> i32 {
        if addr.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let entry = MEM_ENTRIES.lock().unwrap().get(&object).map(|e| (e.fd, e.off));
        let len = round_up(size.max(1));
        let fixed = if flags & 1 != 0 { 0 } else { 0x10 };
        let hint = if flags & 1 != 0 { std::ptr::null_mut() } else { *addr as *mut c_void };
        let p = match entry {
            Some((fd, off)) => arena::map(hint, len, cur_prot & 7, 0x01 | fixed, fd, (off as u64 + offset) as i64),
            None if object == 0 => arena::map(hint, len, cur_prot & 7, 0x22 | fixed, -1, 0),
            None => return KERN_INVALID_ARGUMENT,
        };
        if p as isize == -1 {
            return KERN_NO_SPACE;
        }
        *addr = p as u64;
        KERN_SUCCESS
    }

    // ---- host / task statistics -------------------------------------------

    unsafe extern "C" fn host_page_size(_host: u32, out: *mut usize) -> i32 {
        if out.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        *out = page();
        KERN_SUCCESS
    }

    /// `/proc/stat` per-CPU ticks as Darwin `[user, system, idle, nice]`.
    pub fn cpu_ticks(text: &str) -> Vec<[u32; 4]> {
        text.lines()
            .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(|b| b.is_ascii_digit()))
            .map(|l| {
                let v: Vec<u64> = l.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
                let g = |i: usize| v.get(i).copied().unwrap_or(0) as u32;
                [g(0), g(2), g(3), g(1)]
            })
            .collect()
    }

    unsafe extern "C" fn host_processor_info(
        _host: u32,
        flavor: c_int,
        out_count: *mut u32,
        info: *mut *mut i32,
        info_count: *mut u32,
    ) -> i32 {
        if out_count.is_null() || info.is_null() || info_count.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let ticks = cpu_ticks(&std::fs::read_to_string("/proc/stat").unwrap_or_default());
        let ncpu = ticks.len().max(1);
        let per = match flavor {
            1 => 5, // PROCESSOR_BASIC_INFO
            2 => 4, // PROCESSOR_CPU_LOAD_INFO
            _ => return KERN_INVALID_ARGUMENT,
        };
        let buf = vm_alloc_anon(ncpu * per * 4) as *mut i32;
        if buf.is_null() {
            return KERN_NO_SPACE;
        }
        for cpu in 0..ncpu {
            let o = buf.add(cpu * per);
            if per == 4 {
                let t = ticks.get(cpu).copied().unwrap_or([0; 4]);
                for (j, v) in t.iter().enumerate() {
                    *o.add(j) = *v as i32;
                }
            } else {
                *o = 0x0100_000c; // CPU_TYPE_ARM64
                *o.add(2) = 1; // running
                *o.add(3) = cpu as i32;
                *o.add(4) = (cpu == 0) as i32;
            }
        }
        *out_count = ncpu as u32;
        *info = buf;
        *info_count = (ncpu * per) as u32;
        KERN_SUCCESS
    }

    /// `host_statistics(64)`: HOST_VM_INFO(64) page counts and HOST_CPU_LOAD_INFO.
    unsafe extern "C" fn host_statistics(_host: u32, flavor: c_int, info: *mut u32, count: *mut u32) -> i32 {
        if info.is_null() || count.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let n = (*count).min(64) as usize;
        std::ptr::write_bytes(info, 0, n);
        let pg = page() as u64 / 1024;
        let kb = |k: &str| proc_meminfo_kb(k).unwrap_or(0) / pg.max(1);
        match flavor {
            2 | 4 if n >= 4 => {
                // free_count, active_count, inactive_count, wire_count
                *info = kb("MemFree:") as u32;
                *info.add(1) = kb("Active:") as u32;
                *info.add(2) = kb("Inactive:") as u32;
                *info.add(3) = (kb("Unevictable:") + kb("Mlocked:")) as u32;
            }
            3 if n >= 4 => {
                let all = cpu_ticks(&std::fs::read_to_string("/proc/stat").unwrap_or_default());
                for t in all {
                    for j in 0..4 {
                        *info.add(j) = (*info.add(j)).wrapping_add(t[j]);
                    }
                }
            }
            _ => {}
        }
        KERN_SUCCESS
    }

    fn status_kb(key: &str) -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with(key))?.split_whitespace().nth(1)?.parse().ok())
            .unwrap_or(0)
    }

    /// `task_info`: MACH_TASK_BASIC_INFO(20), TASK_BASIC_INFO_64(5),
    /// TASK_THREAD_TIMES_INFO(3) and TASK_VM_INFO(22); other flavors zeroed.
    unsafe extern "C" fn task_info(_task: u32, flavor: c_int, info: *mut u32, count: *mut u32) -> i32 {
        if info.is_null() || count.is_null() {
            return KERN_INVALID_ARGUMENT;
        }
        let n = (*count).min(128) as usize;
        std::ptr::write_bytes(info, 0, n);
        let b = info as *mut u8;
        let vsz = status_kb("VmSize:") * 1024;
        let rss = status_kb("VmRSS:") * 1024;
        let hwm = status_kb("VmHWM:") * 1024;
        let mut ru = [0i64; 18];
        getrusage(0, &mut ru);
        let put64 = |off: usize, v: u64| (b.add(off) as *mut u64).write_unaligned(v);
        let put32 = |off: usize, v: u32| (b.add(off) as *mut u32).write_unaligned(v);
        match flavor {
            20 if n >= 12 => {
                put64(0, vsz);
                put64(8, rss);
                put64(16, hwm);
                put32(24, ru[0] as u32);
                put32(28, ru[1] as u32);
                put32(32, ru[2] as u32);
                put32(36, ru[3] as u32);
                *count = 12;
            }
            5 if n >= 10 => {
                put64(4, vsz);
                put64(12, rss);
                put32(20, ru[0] as u32);
                put32(24, ru[1] as u32);
                put32(28, ru[2] as u32);
                put32(32, ru[3] as u32);
                *count = 10;
            }
            3 if n >= 4 => {
                put32(0, ru[0] as u32);
                put32(4, ru[1] as u32);
                put32(8, ru[2] as u32);
                put32(12, ru[3] as u32);
                *count = 4;
            }
            22 if n >= 10 => {
                let anon = status_kb("RssAnon:") * 1024;
                put64(0, vsz);
                put32(12, page() as u32);
                put64(16, rss);
                put64(24, hwm);
                put64(48, anon); // internal
                put64(56, anon);
                put64(64, rss.saturating_sub(anon)); // external
                if n >= 38 {
                    put64(144, anon); // phys_footprint
                }
            }
            _ => {}
        }
        KERN_SUCCESS
    }

    unsafe extern "C" fn mach_port_request_notification(
        _task: u32,
        _name: u32,
        _id: i32,
        _sync: u32,
        _notify: u32,
        _ty: u32,
        previous: *mut u32,
    ) -> i32 {
        if !previous.is_null() {
            *previous = 0;
        }
        KERN_SUCCESS
    }

    unsafe extern "C" fn get_exception_ports(
        _target: u32,
        _mask: u32,
        _masks: *mut u32,
        count: *mut u32,
        _handlers: *mut u32,
        _behaviors: *mut i32,
        _flavors: *mut i32,
    ) -> i32 {
        if !count.is_null() {
            *count = 0;
        }
        KERN_SUCCESS
    }

    #[allow(clippy::too_many_arguments)]
    unsafe extern "C" fn swap_exception_ports(
        _target: u32,
        _mask: u32,
        _new: u32,
        _behavior: i32,
        _flavor: i32,
        _masks: *mut u32,
        count: *mut u32,
        _handlers: *mut u32,
        _behaviors: *mut i32,
        _flavors: *mut i32,
    ) -> i32 {
        if !count.is_null() {
            *count = 0;
        }
        KERN_SUCCESS
    }

    extern "C" fn mig_get_reply_port() -> u32 {
        thread_local! { static PORT: std::cell::Cell<u32> = const { std::cell::Cell::new(0) }; }
        PORT.with(|p| {
            if p.get() == 0 {
                let mut name = 0u32;
                unsafe { crate::frameworks::linux_mach_kqueue::mach_port_allocate(0, 1, &mut name) };
                p.set(name);
            }
            p.get()
        })
    }

    /// Start routine trampoline used by `pthread_create` so every guest thread
    /// is registered (port + tid) before it runs guest code.
    pub struct Start {
        pub start: extern "C" fn(*mut c_void) -> *mut c_void,
        pub arg: *mut c_void,
    }
    pub extern "C" fn thread_start(p: *mut c_void) -> *mut c_void {
        let s = unsafe { Box::from_raw(p as *mut Start) };
        self_port();
        (s.start)(s.arg)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn arena_free_list_allocates_and_coalesces() {
            use std::collections::BTreeMap;
            let mut f = arena::Free(BTreeMap::from([(0x1000, 0x10000)]));
            let a = f.alloc(0x2000).unwrap();
            let b = f.alloc(0x3000).unwrap();
            assert_eq!((a, b), (0x1000, 0x3000));
            f.release(a, 0x2000);
            assert_eq!(f.alloc(0x1000), Some(0x1000));
            f.carve(0x8000, 0x1000);
            f.release(0x1000, 0x1000);
            f.release(b, 0x3000);
            f.release(0x8000, 0x1000);
            assert_eq!(f.0, BTreeMap::from([(0x1000, 0x10000)]));
            let p = unsafe { arena::map(std::ptr::null_mut(), 8192, 3, 0x22, -1, 0) } as usize;
            assert!(arena::contains(p, 8192), "guest mapping at {p:#x} is in the low window");
            unsafe {
                *(p as *mut u64) = 7;
                assert_eq!(arena::unmap(p as *mut c_void, 8192), 0);
            }
        }

        #[test]
        fn parses_proc_maps_and_stat() {
            let maps = "00400000-00452000 r-xp 00000000 08:02 173521 /usr/bin/dbus\n\
                        7f0000000000-7f0000021000 rw-s 00001000 00:00 0\n";
            let m = parse_maps(maps);
            assert_eq!(m.len(), 2);
            assert_eq!(m[0], MapsEntry { start: 0x400000, end: 0x452000, prot: 5, shared: false, offset: 0 });
            assert!(m[1].shared && m[1].prot == 3 && m[1].offset == 0x1000);
            let stat = "cpu  10 20 30 40 0 0\ncpu0 1 2 3 4 5\ncpu1 6 7 8 9\nintr 1\n";
            assert_eq!(cpu_ticks(stat), vec![[1, 3, 4, 2], [6, 8, 9, 7]]);
        }

        #[test]
        fn semaphores_count_and_time_out() {
            let mut s = 0u32;
            unsafe { assert_eq!(semaphore_create(0, &mut s, 0, 1), 0) };
            assert_eq!(semaphore_wait(s), 0);
            assert_eq!(semaphore_timedwait(s, 0 | (1_000_000u64 << 32)), KERN_OPERATION_TIMED_OUT);
            let t = std::thread::spawn(move || semaphore_signal(s));
            assert_eq!(semaphore_wait(s), 0);
            assert_eq!(t.join().unwrap(), 0);
            assert_eq!(semaphore_destroy(0, s), 0);
        }

        #[test]
        fn suspends_reads_state_and_resumes_a_thread() {
            use std::sync::atomic::AtomicBool;
            static STOP: AtomicBool = AtomicBool::new(false);
            static SPIN: AtomicUsize = AtomicUsize::new(0);
            let (tx, rx) = std::sync::mpsc::channel();
            let h = std::thread::spawn(move || {
                tx.send(self_port()).unwrap();
                while !STOP.load(Ordering::Relaxed) {
                    SPIN.fetch_add(1, Ordering::Relaxed);
                }
            });
            let port = rx.recv().unwrap();
            assert_eq!(thread_suspend(port), 0);
            let frozen = SPIN.load(Ordering::Relaxed);
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert_eq!(SPIN.load(Ordering::Relaxed), frozen, "thread kept running while suspended");
            let mut state = [0u32; 68];
            let mut count = 68u32;
            unsafe { assert_eq!(thread_get_state(port, ARM_THREAD_STATE64, state.as_mut_ptr(), &mut count), 0) };
            let sp = (state.as_ptr() as *const u64).wrapping_add(31);
            assert_ne!(unsafe { *sp }, 0, "sp captured");
            let mut list: *mut u32 = std::ptr::null_mut();
            let mut n = 0u32;
            unsafe { assert_eq!(task_threads(0, &mut list, &mut n), 0) };
            let ports = unsafe { std::slice::from_raw_parts(list, n as usize) };
            assert!(ports.contains(&port) && ports.contains(&self_port()));
            unsafe { vm_deallocate(0, list as u64, n as usize * 4) };
            assert_eq!(thread_resume(port), 0);
            std::thread::sleep(std::time::Duration::from_millis(10));
            assert!(SPIN.load(Ordering::Relaxed) > frozen, "thread resumed");
            STOP.store(true, Ordering::Relaxed);
            h.join().unwrap();
        }

        #[test]
        fn vm_entries_alias_pages() {
            let ps = page();
            let mut base = 0u64;
            unsafe {
                assert_eq!(vm_allocate(0, &mut base, ps, 1), 0);
                let mut size = ps as u64;
                let mut h = 0u32;
                assert_eq!(mach_make_memory_entry_64(0, &mut size, base, 3, &mut h, 0), 0);
                let mut mirror = 0u64;
                assert_eq!(vm_map(0, &mut mirror, ps, 0, 1, h, 0, 0, 3, 3, 0), 0);
                *(base as *mut u32) = 0xfeed_beef;
                assert_eq!(*(mirror as *const u32), 0xfeed_beef);
                let mut out = 0u32;
                let mut got = 0usize;
                assert_eq!(vm_read_overwrite(0, base, 4, &mut out as *mut u32 as u64, &mut got), 0);
                assert_eq!(out, 0xfeed_beef);
                assert_ne!(vm_read_overwrite(0, 8, 4, &mut out as *mut u32 as u64, &mut got), 0);
                assert_eq!(vm_deallocate(0, mirror, ps), 0);
                assert_eq!(vm_deallocate(0, base, ps), 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_round_trip_core_values() {
        assert_eq!(errno_l2d(11), 35); // EAGAIN
        assert_eq!(errno_l2d(115), 36); // EINPROGRESS
        assert_eq!(errno_d2l(60), 110); // ETIMEDOUT
        assert_eq!(errno_l2d(2), 2);
        assert_eq!(sig_d2l(10), Some(7)); // SIGBUS
        assert_eq!(sig_l2d(10), Some(30)); // SIGUSR1
        // O_CREAT|O_TRUNC|O_WRONLY|O_CLOEXEC
        let d = 0x200 | 0x400 | 1 | 0x0100_0000;
        assert_eq!(flags_map(tab::OFLAG, d, true) | (d & 3), 0x40 | 0x200 | 1 | 0x80000);
        // Linux O_SYNC (contains O_DSYNC) maps back to Darwin O_SYNC only.
        assert_eq!(flags_map(tab::OFLAG, 0x101000, false), 0x80);
    }

    #[test]
    fn macho_section_lookup_on_synthetic_header() {
        // mach_header_64 + one LC_SEGMENT_64(__DATA) with one section(__mod_init_func).
        let mut buf = vec![0u8; 32 + 72 + 80];
        let w32 = |b: &mut Vec<u8>, o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
        let w64 = |b: &mut Vec<u8>, o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        w32(&mut buf, 0, MH_MAGIC_64);
        w32(&mut buf, 16, 2);
        w32(&mut buf, 20, 72 + 80 + 72);
        // Seg 1: __TEXT at vmaddr 0x1000 (no sections) — appended after __DATA below.
        let seg = 32;
        w32(&mut buf, seg, LC_SEGMENT_64);
        w32(&mut buf, seg + 4, 72 + 80);
        buf[seg + 8..seg + 14].copy_from_slice(b"__DATA");
        w64(&mut buf, seg + 24, 0x5000);
        w64(&mut buf, seg + 32, 0x1000);
        w32(&mut buf, seg + 64, 1);
        let sect = seg + 72;
        buf[sect..sect + 15].copy_from_slice(b"__mod_init_func");
        buf[sect + 16..sect + 22].copy_from_slice(b"__DATA");
        w64(&mut buf, sect + 32, 0x5010);
        w64(&mut buf, sect + 40, 0x18);
        let mut text = vec![0u8; 72];
        text[0..4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        text[4..8].copy_from_slice(&72u32.to_le_bytes());
        text[8..14].copy_from_slice(b"__TEXT");
        text[24..32].copy_from_slice(&0x1000u64.to_le_bytes());
        buf.extend_from_slice(&text);
        let mh = buf.as_ptr();
        let slide = (mh as isize) - 0x1000;
        unsafe {
            let mut size = 0usize;
            let p = getsectiondata(mh, c"__DATA".as_ptr(), c"__mod_init_func".as_ptr(), &mut size);
            assert_eq!(size, 0x18);
            assert_eq!(p as isize, 0x5010 + slide);
            let p = getsegmentdata(mh, c"__DATA".as_ptr(), &mut size);
            assert_eq!((p as isize, size), (0x5000 + slide, 0x1000));
            assert!(getsectiondata(mh, c"__DATA".as_ptr(), c"__nope".as_ptr(), &mut size).is_null());
            assert!(!getsectbynamefromheader_64(mh, c"__DATA".as_ptr(), c"__mod_init_func".as_ptr()).is_null());
        }
    }

    #[test]
    fn size_classes_match_darwin_malloc_size() {
        // (request, malloc_size) measured on macOS arm64.
        for (n, m) in [
            (0, 16), (1, 16), (16, 16), (17, 32), (100, 112), (128, 128), (129, 160), (133, 160), (161, 192),
            (257, 320), (1008, 1024), (1025, 1280), (1500, 1536), (4097, 5120), (8193, 10240), (14337, 16384),
            (15360, 16384), (16385, 20480), (30000, 32768), (32768, 32768), (32769, 49152), (100000, 114688),
            (131073, 147456), (1000000, 1015808),
        ] {
            assert_eq!(darwin_size_class(n), m, "class({n})");
            // glibc usable size for a request of exactly `m` is m+8 (or page slack).
            assert_eq!(darwin_size_class_floor(m + 8), m, "floor({})", m + 8);
            assert_eq!(darwin_size_class_floor(m), m);
        }
    }

    #[test]
    fn rand_matches_darwin_sequence() {
        // Measured on macOS arm64 libSystem.
        darwin_srand(1);
        assert_eq!([darwin_rand(), darwin_rand(), darwin_rand()], [16807, 282475249, 1622650073]);
        darwin_srand(0);
        assert_eq!([darwin_rand(), darwin_rand()], [520932930, 28925691]);
        darwin_srand(3_000_000_000);
        assert_eq!([darwin_rand(), darwin_rand()], [231452087, 922341492]);
        let mut s = 5u32;
        unsafe { assert_eq!([darwin_rand_r(&mut s), darwin_rand_r(&mut s)], [84035, 1412376245]) };
    }

    #[test]
    fn osatomic_and_spinlock_semantics() {
        let v = AtomicI32::new(5);
        unsafe {
            assert_eq!(os_atomic_add32(3, &v), 8);
            assert!(os_atomic_cas32(8, 1, &v));
            assert!(!os_atomic_cas32(8, 2, &v));
            assert_eq!(os_atomic_dec32(&v), 0);
            let l = AtomicI32::new(0);
            assert!(os_spin_lock_try(&l));
            assert!(!os_spin_lock_try(&l));
            os_spin_lock_unlock(&l);
            os_spin_lock_lock(&l);
        }
        assert!(arc4random_uniform(10) < 10);
    }

    #[cfg(target_arch = "aarch64")]
    #[test]
    fn unw_walks_frame_pointer_chain() {
        #[inline(never)]
        fn depth() -> usize {
            let mut ctx = [0u64; 8];
            let mut cur = [0u64; 8];
            unsafe {
                unw::unw_getcontext(ctx.as_mut_ptr());
                unw::unw_init_local(cur.as_mut_ptr(), ctx.as_ptr());
                let mut n = 0;
                while unw::unw_step(cur.as_mut_ptr()) > 0 && n < 64 {
                    let mut ip = 0u64;
                    unw::unw_get_reg(cur.as_mut_ptr(), -1, &mut ip);
                    assert_ne!(ip, 0);
                    n += 1;
                }
                n
            }
        }
        assert!(depth() >= 2);
    }
}
