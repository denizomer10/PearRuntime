//! Darwin -> Linux (glibc, aarch64) ABI translation for libSystem imports.
//!
//! These guest imports *exist* in glibc under the same name, so a plain
//! `dlsym` "works" - but with a different ABI: struct layouts (`stat`,
//! `dirent`, `sigaction`, `jmp_buf`, `addrinfo`, `msghdr`, `passwd`,
//! `utsname`, ...), flag/constant values (`O_*`, `F_*`, `SA_*`, `SO_*`,
//! `AF_INET6`, signal and errno numbers, locale categories) and calling
//! convention (Darwin arm64 passes *all* variadic arguments on the stack, so
//! `open(path, flags, mode)` / `fcntl(fd, cmd, arg)` read garbage from x2 in
//! glibc). Every wrapper below converts at the boundary.
//!
//! Layouts and constants were measured from the public macOS SDK and Debian
//! glibc headers (see `tools/darwin-linux-abi`); the iOS arm64 ABI matches the
//! macOS arm64 one for all of them.

#![allow(clippy::missing_safety_doc, clippy::too_many_arguments)]

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};

use crate::darwin_abi_tables as tab;
use crate::darwin_libc::{d2l, errno_d2l, errno_l2d, flags_map, l2d, sig_d2l, sig_l2d};

extern "C" {
    fn __errno_location() -> *mut c_int;
    fn syscall(n: i64, ...) -> i64;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn openat(dirfd: c_int, path: *const c_char, flags: c_int, ...) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, req: u64, ...) -> c_int;
    fn flock(fd: c_int, op: c_int) -> c_int;
    fn fsync(fd: c_int) -> c_int;
    fn ftruncate(fd: c_int, len: i64) -> c_int;
    fn readlink(path: *const c_char, buf: *mut c_char, len: usize) -> isize;
    fn readdir(d: *mut c_void) -> *const u8;
    fn closedir(d: *mut c_void) -> c_int;
    fn statfs(path: *const c_char, buf: *mut LStatfs) -> c_int;
    fn fstatfs(fd: c_int, buf: *mut LStatfs) -> c_int;
    fn statvfs(path: *const c_char, buf: *mut LStatvfs) -> c_int;
    fn fstatvfs(fd: c_int, buf: *mut LStatvfs) -> c_int;
    fn gethostname(buf: *mut c_char, len: usize) -> c_int;
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn fchown(fd: c_int, uid: u32, gid: u32) -> c_int;
    fn malloc(n: usize) -> *mut c_void;
    fn free(p: *mut c_void);
    fn setlocale(cat: c_int, name: *const c_char) -> *mut c_char;
    fn newlocale(mask: c_int, name: *const c_char, base: *mut c_void) -> *mut c_void;
    fn freelocale(loc: *mut c_void);
    fn uselocale(loc: *mut c_void) -> *mut c_void;
    fn strtod_l(s: *const c_char, end: *mut *mut c_char, loc: *mut c_void) -> f64;
    fn strtof_l(s: *const c_char, end: *mut *mut c_char, loc: *mut c_void) -> f32;
    fn strtoll_l(s: *const c_char, end: *mut *mut c_char, base: c_int, loc: *mut c_void) -> i64;
    fn strtoull_l(s: *const c_char, end: *mut *mut c_char, base: c_int, loc: *mut c_void) -> u64;
    fn strftime_l(s: *mut c_char, max: usize, fmt: *const c_char, tm: *const c_void, loc: *mut c_void) -> usize;
    fn mbrtowc(pwc: *mut u32, s: *const c_char, n: usize, ps: *mut c_void) -> usize;
    fn mbrlen(s: *const c_char, n: usize, ps: *mut c_void) -> usize;
    fn mbsnrtowcs(dst: *mut u32, src: *mut *const c_char, nms: usize, len: usize, ps: *mut c_void) -> usize;
    fn mbsrtowcs(dst: *mut u32, src: *mut *const c_char, len: usize, ps: *mut c_void) -> usize;
    fn mbtowc(pwc: *mut u32, s: *const c_char, n: usize) -> c_int;
    fn wcrtomb(s: *mut c_char, wc: u32, ps: *mut c_void) -> usize;
    fn wcsnrtombs(dst: *mut c_char, src: *mut *const u32, nwc: usize, len: usize, ps: *mut c_void) -> usize;
    fn fnmatch(pat: *const c_char, s: *const c_char, flags: c_int) -> c_int;
    fn sysconf(name: c_int) -> i64;
    fn clock_gettime(id: c_int, ts: *mut [i64; 2]) -> c_int;
    fn getrlimit(res: c_int, rl: *mut [u64; 2]) -> c_int;
    fn setrlimit(res: c_int, rl: *const [u64; 2]) -> c_int;
    fn madvise(addr: *mut c_void, len: usize, adv: c_int) -> c_int;
    fn msync(addr: *mut c_void, len: usize, flags: c_int) -> c_int;
    fn select(n: c_int, r: *mut c_void, w: *mut c_void, e: *mut c_void, tv: *mut [i64; 2]) -> c_int;
    fn poll(fds: *mut PollFd, n: u64, timeout: c_int) -> c_int;
    fn futimes(fd: c_int, tv: *const [i64; 4]) -> c_int;
    fn utimes(path: *const c_char, tv: *const [i64; 4]) -> c_int;
    fn getxattr(path: *const c_char, name: *const c_char, v: *mut c_void, n: usize) -> isize;
    fn lgetxattr(path: *const c_char, name: *const c_char, v: *mut c_void, n: usize) -> isize;
    fn setxattr(path: *const c_char, name: *const c_char, v: *const c_void, n: usize, f: c_int) -> c_int;
    fn lsetxattr(path: *const c_char, name: *const c_char, v: *const c_void, n: usize, f: c_int) -> c_int;
    fn listxattr(path: *const c_char, list: *mut c_char, n: usize) -> isize;
    fn llistxattr(path: *const c_char, list: *mut c_char, n: usize) -> isize;
    fn removexattr(path: *const c_char, name: *const c_char) -> c_int;
    fn lremovexattr(path: *const c_char, name: *const c_char) -> c_int;
    fn strerror(e: c_int) -> *const c_char;
    fn __xpg_strerror_r(e: c_int, buf: *mut c_char, len: usize) -> c_int;
    fn gai_strerror(e: c_int) -> *const c_char;
    fn fseeko(f: *mut c_void, off: i64, whence: c_int) -> c_int;
    fn ftello(f: *mut c_void) -> i64;
    fn getentropy(buf: *mut c_void, len: usize) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn getpid() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn raise(sig: c_int) -> c_int;
    fn pthread_kill(t: usize, sig: c_int) -> c_int;
    fn sigaction(sig: c_int, act: *const LSigaction, old: *mut LSigaction) -> c_int;
    fn sigprocmask(how: c_int, set: *const [u64; 16], old: *mut [u64; 16]) -> c_int;
    fn pthread_sigmask(how: c_int, set: *const [u64; 16], old: *mut [u64; 16]) -> c_int;
    fn sigaltstack(ss: *const LStack, old: *mut LStack) -> c_int;
    fn pthread_rwlock_init(l: *mut c_void, attr: *const c_void) -> c_int;
    fn pthread_rwlock_rdlock(l: *mut c_void) -> c_int;
    fn pthread_rwlock_wrlock(l: *mut c_void) -> c_int;
    fn pthread_rwlock_tryrdlock(l: *mut c_void) -> c_int;
    fn pthread_rwlock_trywrlock(l: *mut c_void) -> c_int;
    fn pthread_rwlock_unlock(l: *mut c_void) -> c_int;
    fn pthread_rwlock_destroy(l: *mut c_void) -> c_int;
    fn pthread_key_create(k: *mut u32, dtor: usize) -> c_int;
    fn __cxa_atexit(f: usize, arg: *mut c_void, dso: *mut c_void) -> c_int;
    fn socket(d: c_int, t: c_int, p: c_int) -> c_int;
    fn socketpair(d: c_int, t: c_int, p: c_int, sv: *mut c_int) -> c_int;
    fn bind(fd: c_int, sa: *const u8, len: u32) -> c_int;
    fn connect(fd: c_int, sa: *const u8, len: u32) -> c_int;
    fn accept(fd: c_int, sa: *mut u8, len: *mut u32) -> c_int;
    fn getsockname(fd: c_int, sa: *mut u8, len: *mut u32) -> c_int;
    fn getpeername(fd: c_int, sa: *mut u8, len: *mut u32) -> c_int;
    fn send(fd: c_int, b: *const c_void, n: usize, f: c_int) -> isize;
    fn recv(fd: c_int, b: *mut c_void, n: usize, f: c_int) -> isize;
    fn sendto(fd: c_int, b: *const c_void, n: usize, f: c_int, sa: *const u8, len: u32) -> isize;
    fn recvfrom(fd: c_int, b: *mut c_void, n: usize, f: c_int, sa: *mut u8, len: *mut u32) -> isize;
    fn sendmsg(fd: c_int, m: *const LMsghdr, f: c_int) -> isize;
    fn recvmsg(fd: c_int, m: *mut LMsghdr, f: c_int) -> isize;
    fn setsockopt(fd: c_int, lvl: c_int, name: c_int, v: *const c_void, len: u32) -> c_int;
    fn getsockopt(fd: c_int, lvl: c_int, name: c_int, v: *mut c_void, len: *mut u32) -> c_int;
    fn getaddrinfo(n: *const c_char, s: *const c_char, h: *const LAddrinfo, r: *mut *mut LAddrinfo) -> c_int;
    fn freeaddrinfo(r: *mut LAddrinfo);
    fn getnameinfo(sa: *const u8, len: u32, h: *mut c_char, hl: u32, s: *mut c_char, sl: u32, f: c_int) -> c_int;
    fn inet_pton(af: c_int, src: *const c_char, dst: *mut c_void) -> c_int;
    fn inet_ntop(af: c_int, src: *const c_void, dst: *mut c_char, size: u32) -> *const c_char;
    fn getifaddrs(r: *mut *mut LIfaddrs) -> c_int;
    fn freeifaddrs(r: *mut LIfaddrs);
}

// ---------------------------------------------------------------------------
// errno
// ---------------------------------------------------------------------------

thread_local! {
    /// [guest-visible Darwin errno, host errno it was derived from].
    static DERRNO: UnsafeCell<[c_int; 2]> = const { UnsafeCell::new([0, 0]) };
}

/// Guest `__error()`: returns a per-thread cell holding the Darwin number for
/// the host's current errno. A value the guest stored there since the last
/// call (`errno = 0;` before `strtol`) is pushed back to the host first.
pub extern "C" fn darwin_errno_location() -> *mut c_int {
    DERRNO.with(|c| unsafe {
        let cell = &mut *c.get();
        let host = *__errno_location();
        if host != cell[1] {
            cell[1] = host;
            cell[0] = errno_l2d(host);
        } else if cell[0] != errno_l2d(cell[1]) {
            let l = errno_d2l(cell[0]);
            *__errno_location() = l;
            cell[1] = l;
        }
        cell.as_mut_ptr()
    })
}

/// Sets errno as the guest will observe it (Darwin numbering).
pub fn set_errno(d: c_int) {
    let l = errno_d2l(d);
    unsafe { *__errno_location() = l };
    DERRNO.with(|c| unsafe { *c.get() = [d, l] });
}

fn fail(d_errno: c_int) -> c_int {
    set_errno(d_errno);
    -1
}

const D_EINVAL: c_int = 22;
const D_ENOTSUP: c_int = 45;
const D_EPERM: c_int = 1;
const D_ENOTTY: c_int = 25;
const D_ENOSYS: c_int = 78;
const D_EAFNOSUPPORT: c_int = 47;
const D_ENOPROTOOPT: c_int = 42;

pub fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        // iOS apps rely on SO_NOSIGPIPE / F_SETNOSIGPIPE, which have no Linux
        // per-socket equivalent: ignore SIGPIPE process-wide (EPIPE instead).
        let act = LSigaction { handler: 1, mask: [0; 16], flags: 0, _pad: 0, restorer: 0 };
        sigaction(13, &act, std::ptr::null_mut());
    });
}

// ---------------------------------------------------------------------------
// Darwin variadic calls: every variadic argument lives on the stack.
// ---------------------------------------------------------------------------

macro_rules! stack_vararg {
    ($name:ident => $imp:path, $insn:literal) => {
        #[unsafe(naked)]
        unsafe extern "C" fn $name() {
            core::arch::naked_asm!($insn, "b {dst}", dst = sym $imp);
        }
    };
}

stack_vararg!(open_tramp => open_impl, "ldr x2, [sp]");
stack_vararg!(openat_tramp => openat_impl, "ldr x3, [sp]");
stack_vararg!(fcntl_tramp => fcntl_impl, "ldr x2, [sp]");
stack_vararg!(ioctl_tramp => ioctl_impl, "ldr x2, [sp]");
stack_vararg!(syscall_tramp => syscall_impl, "mov x1, sp");
stack_vararg!(asprintf_tramp => asprintf_va, "mov x2, sp");
stack_vararg!(snprintf_l_tramp => snprintf_l_va, "mov x4, sp");
stack_vararg!(asprintf_l_tramp => asprintf_l_va, "mov x3, sp");
stack_vararg!(sscanf_l_tramp => sscanf_l_va, "mov x3, sp");

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

const D_O_SHLOCK: c_int = 0x10;
const D_O_EXLOCK: c_int = 0x20;
const D_O_SYMLINK: c_int = 0x20_0000;

pub fn oflags_d2l(d: c_int) -> c_int {
    let mut l = (d & 3) | flags_map(tab::OFLAG, (d & !3) as i64, true) as c_int;
    if d & D_O_SYMLINK != 0 {
        l |= 0x20_0000 | 0x8000; // O_PATH | O_NOFOLLOW
    }
    l
}

pub fn oflags_l2d(l: c_int) -> c_int {
    (l & 3) | flags_map(tab::OFLAG, (l & !3) as i64, false) as c_int
}

unsafe fn post_open_lock(fd: c_int, d: c_int) {
    if fd >= 0 && d & (D_O_SHLOCK | D_O_EXLOCK) != 0 {
        let op = if d & D_O_EXLOCK != 0 { 2 } else { 1 } | if d & 4 != 0 { 4 } else { 0 };
        flock(fd, op);
    }
}

pub fn io_trace() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PEAR_IO_TRACE").is_some())
}

unsafe extern "C" fn open_impl(path: *const c_char, dflags: c_int, mode: u32) -> c_int {
    let fd = open(path, oflags_d2l(dflags), mode & 0o7777);
    post_open_lock(fd, dflags);
    if io_trace() && !path.is_null() {
        eprintln!("[PearRuntime][io] open({}, {dflags:#x}) = {fd}", CStr::from_ptr(path).to_string_lossy());
    }
    fd
}

fn at_fd(d: c_int) -> c_int {
    if d == -2 { -100 } else { d } // AT_FDCWD
}

unsafe extern "C" fn openat_impl(dirfd: c_int, path: *const c_char, dflags: c_int, mode: u32) -> c_int {
    let fd = openat(at_fd(dirfd), path, oflags_d2l(dflags), mode & 0o7777);
    post_open_lock(fd, dflags);
    fd
}

#[repr(C)]
struct DFlock {
    l_start: i64,
    l_len: i64,
    l_pid: i32,
    l_type: i16,
    l_whence: i16,
}
#[repr(C)]
struct LFlock {
    l_type: i16,
    l_whence: i16,
    l_start: i64,
    l_len: i64,
    l_pid: i32,
}

fn lock_type_d2l(t: i16) -> i16 {
    d2l(tab::FCNTL.iter().filter(|r| r.0.ends_with("LCK")).copied().collect::<Vec<_>>().as_slice(), t as i64)
        .unwrap_or(t as i64) as i16
}
fn lock_type_l2d(t: i16) -> i16 {
    l2d(tab::FCNTL.iter().filter(|r| r.0.ends_with("LCK")).copied().collect::<Vec<_>>().as_slice(), t as i64)
        .unwrap_or(t as i64) as i16
}

unsafe extern "C" fn fcntl_impl(fd: c_int, cmd: c_int, arg: usize) -> c_int {
    if io_trace() {
        eprintln!("[PearRuntime][io] fcntl({fd}, {cmd}, {arg:#x})");
    }
    match cmd {
        0 | 1 | 2 => fcntl(fd, cmd, arg),
        67 => fcntl(fd, 1030, arg), // F_DUPFD_CLOEXEC
        3 => {
            let r = fcntl(fd, 3, 0);
            if r < 0 { r } else { oflags_l2d(r) }
        }
        4 => fcntl(fd, 4, oflags_d2l(arg as c_int) as usize),
        5 => fcntl(fd, 9, arg), // F_GETOWN
        6 => fcntl(fd, 8, arg), // F_SETOWN
        7..=9 => {
            let d = arg as *mut DFlock;
            if d.is_null() {
                return fail(D_EINVAL);
            }
            let mut l = LFlock {
                l_type: lock_type_d2l((*d).l_type),
                l_whence: (*d).l_whence,
                l_start: (*d).l_start,
                l_len: (*d).l_len,
                l_pid: (*d).l_pid,
            };
            let lcmd = [5, 6, 7][(cmd - 7) as usize];
            let r = fcntl(fd, lcmd, &mut l as *mut LFlock as usize);
            if r == 0 && cmd == 7 {
                (*d).l_type = lock_type_l2d(l.l_type);
                (*d).l_whence = l.l_whence;
                (*d).l_start = l.l_start;
                (*d).l_len = l.l_len;
                (*d).l_pid = l.l_pid;
            }
            r
        }
        // F_RDAHEAD, F_NOCACHE, F_GLOBAL_NOCACHE, F_SETNOSIGPIPE, F_SETBACKINGSTORE
        45 | 48 | 55 | 70 | 73 => 0,
        74 => 1, // F_GETNOSIGPIPE
        51 | 85 => fsync(fd), // F_FULLFSYNC / F_BARRIERFSYNC
        50 => {
            // F_GETPATH: buffer of MAXPATHLEN (1024)
            let buf = arg as *mut c_char;
            if buf.is_null() {
                return fail(D_EINVAL);
            }
            let link = std::ffi::CString::new(format!("/proc/self/fd/{fd}")).unwrap();
            let n = readlink(link.as_ptr(), buf, 1023);
            if n < 0 {
                return -1;
            }
            *buf.add(n as usize) = 0;
            0
        }
        43 => {
            // F_SETSIZE
            if arg == 0 { fail(D_EINVAL) } else { ftruncate(fd, *(arg as *const i64)) }
        }
        42 => {
            // F_PREALLOCATE: report nothing allocated; callers fall back to ftruncate.
            if arg != 0 {
                *((arg + 24) as *mut i64) = 0;
            }
            fail(D_ENOTSUP)
        }
        _ => fail(D_EINVAL),
    }
}

unsafe extern "C" fn ioctl_impl(fd: c_int, req: u64, arg: usize) -> c_int {
    let l: u64 = match req as u32 {
        0x4004_667f => 0x541b, // FIONREAD
        0x8004_667e => 0x5421, // FIONBIO
        0x2000_6601 => 0x5451, // FIOCLEX
        0x2000_6602 => 0x5450, // FIONCLEX
        0x8004_667d => 0x5452, // FIOASYNC
        0x4008_7468 => 0x5413, // TIOCGWINSZ
        _ => return fail(D_ENOTTY),
    };
    ioctl(fd, l, arg)
}

#[repr(C)]
#[derive(Default)]
pub struct LStat {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: u64,
    pad1: u64,
    pub st_size: i64,
    pub st_blksize: i32,
    pad2: i32,
    pub st_blocks: i64,
    pub st_atime: [i64; 2],
    pub st_mtime: [i64; 2],
    pub st_ctime: [i64; 2],
    unused: [i32; 2],
}

#[repr(C)]
#[derive(Default, Debug)]
pub struct DStat {
    pub st_dev: i32,
    pub st_mode: u16,
    pub st_nlink: u16,
    pub st_ino: u64,
    pub st_uid: u32,
    pub st_gid: u32,
    pub st_rdev: i32,
    pad: i32,
    pub st_atimespec: [i64; 2],
    pub st_mtimespec: [i64; 2],
    pub st_ctimespec: [i64; 2],
    pub st_birthtimespec: [i64; 2],
    pub st_size: i64,
    pub st_blocks: i64,
    pub st_blksize: i32,
    pub st_flags: u32,
    pub st_gen: u32,
    pub st_lspare: i32,
    pub st_qspare: [i64; 2],
}

const _: () = assert!(std::mem::size_of::<LStat>() == 128 && std::mem::size_of::<DStat>() == 144);

/// iOS apps always run as `mobile` (501:501).
const MOBILE_ID: u32 = 501;

fn guest_id(host_id: u32, host_self: u32) -> u32 {
    if host_id == host_self { MOBILE_ID } else { host_id }
}

pub fn stat_l2d(l: &LStat) -> DStat {
    let (uid, gid) = unsafe { (getuid(), getgid()) };
    DStat {
        st_dev: l.st_dev as i32,
        st_mode: l.st_mode as u16,
        st_nlink: l.st_nlink.min(u16::MAX as u32) as u16,
        st_ino: l.st_ino,
        st_uid: guest_id(l.st_uid, uid),
        st_gid: guest_id(l.st_gid, gid),
        st_rdev: l.st_rdev as i32,
        st_atimespec: l.st_atime,
        st_mtimespec: l.st_mtime,
        st_ctimespec: l.st_ctime,
        st_birthtimespec: l.st_ctime,
        st_size: l.st_size,
        st_blocks: l.st_blocks,
        st_blksize: l.st_blksize,
        ..Default::default()
    }
}

const SYS_NEWFSTATAT: i64 = 79;
const SYS_FSTAT: i64 = 80;

unsafe fn fstatat_raw(dirfd: c_int, path: *const c_char, out: *mut DStat, lflags: c_int) -> c_int {
    if out.is_null() {
        return fail(14); // EFAULT
    }
    let mut l = LStat::default();
    if syscall(SYS_NEWFSTATAT, dirfd as i64, path, &mut l as *mut LStat, lflags as i64) != 0 {
        return -1;
    }
    *out = stat_l2d(&l);
    0
}
unsafe extern "C" fn stat_impl(path: *const c_char, out: *mut DStat) -> c_int {
    fstatat_raw(-100, path, out, 0)
}
unsafe extern "C" fn lstat_impl(path: *const c_char, out: *mut DStat) -> c_int {
    fstatat_raw(-100, path, out, 0x100) // AT_SYMLINK_NOFOLLOW
}
unsafe extern "C" fn fstatat_impl(dirfd: c_int, path: *const c_char, out: *mut DStat, dflags: c_int) -> c_int {
    let lflags = if dflags & 0x20 != 0 { 0x100 } else { 0 };
    fstatat_raw(at_fd(dirfd), path, out, lflags)
}
unsafe extern "C" fn fstat_impl(fd: c_int, out: *mut DStat) -> c_int {
    if out.is_null() {
        return fail(14);
    }
    let mut l = LStat::default();
    if syscall(SYS_FSTAT, fd as i64, &mut l as *mut LStat) != 0 {
        return -1;
    }
    *out = stat_l2d(&l);
    0
}

unsafe extern "C" fn fchown_impl(fd: c_int, uid: u32, gid: u32) -> c_int {
    let u = if uid == MOBILE_ID { getuid() } else { uid };
    let g = if gid == MOBILE_ID { getgid() } else { gid };
    fchown(fd, u, g)
}

#[repr(C)]
pub struct DDirent {
    pub d_ino: u64,
    pub d_seekoff: u64,
    pub d_reclen: u16,
    pub d_namlen: u16,
    pub d_type: u8,
    pub d_name: [u8; 1024],
}
const _: () = assert!(std::mem::size_of::<DDirent>() == 1048);

static DIRENTS: LazyLock<Mutex<HashMap<usize, Box<DDirent>>>> = LazyLock::new(Default::default);

unsafe extern "C" fn readdir_impl(dir: *mut c_void) -> *mut DDirent {
    let l = readdir(dir);
    if l.is_null() {
        return std::ptr::null_mut();
    }
    // glibc dirent64: d_ino@0, d_off@8, d_reclen@16, d_type@18, d_name@19
    let name = CStr::from_ptr(l.add(19) as *const c_char).to_bytes();
    let mut map = DIRENTS.lock().unwrap();
    let e = map.entry(dir as usize).or_insert_with(|| {
        Box::new(DDirent { d_ino: 0, d_seekoff: 0, d_reclen: 0, d_namlen: 0, d_type: 0, d_name: [0; 1024] })
    });
    let n = name.len().min(1023);
    e.d_ino = (l as *const u64).read_unaligned();
    e.d_seekoff = (l.add(8) as *const u64).read_unaligned();
    e.d_type = *l.add(18);
    e.d_namlen = n as u16;
    e.d_reclen = ((21 + n + 1 + 7) & !7) as u16;
    e.d_name[..n].copy_from_slice(&name[..n]);
    e.d_name[n] = 0;
    &mut **e as *mut DDirent
}

unsafe extern "C" fn closedir_impl(dir: *mut c_void) -> c_int {
    DIRENTS.lock().unwrap().remove(&(dir as usize));
    closedir(dir)
}

#[repr(C)]
#[derive(Default)]
pub struct LStatfs {
    f_type: i64,
    f_bsize: i64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_namelen: i64,
    f_frsize: i64,
    f_flags: i64,
    f_spare: [i64; 4],
}

#[repr(C)]
pub struct DStatfs {
    f_bsize: u32,
    f_iosize: i32,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_fsid: [i32; 2],
    f_owner: u32,
    f_type: u32,
    f_flags: u32,
    f_fssubtype: u32,
    f_fstypename: [u8; 16],
    f_mntonname: [u8; 1024],
    f_mntfromname: [u8; 1024],
    f_flags_ext: u32,
    f_reserved: [u32; 7],
}
const _: () = assert!(std::mem::size_of::<LStatfs>() == 120 && std::mem::size_of::<DStatfs>() == 2168);

fn fstype_name(magic: i64) -> &'static [u8] {
    match magic as u32 {
        0xEF53 => b"ext4",
        0x0102_1994 => b"tmpfs",
        0x9123_683E => b"btrfs",
        0x5846_5342 => b"xfs",
        0x794c_7630 => b"overlay",
        0x6a65_6a63 => b"virtiofs",
        0x6573_5546 => b"fuse",
        _ => b"apfs",
    }
}

unsafe fn statfs_l2d(l: &LStatfs, out: *mut DStatfs) {
    std::ptr::write_bytes(out as *mut u8, 0, std::mem::size_of::<DStatfs>());
    let d = &mut *out;
    d.f_bsize = l.f_bsize as u32;
    d.f_iosize = (l.f_bsize as i32).max(4096) * 256;
    d.f_blocks = l.f_blocks;
    d.f_bfree = l.f_bfree;
    d.f_bavail = l.f_bavail;
    d.f_files = l.f_files;
    d.f_ffree = l.f_ffree;
    d.f_fsid = l.f_fsid;
    d.f_owner = MOBILE_ID;
    d.f_type = 0x1c;
    // ST_RDONLY -> MNT_RDONLY, ST_NOSUID -> MNT_NOSUID
    d.f_flags = (l.f_flags & 1) as u32 | if l.f_flags & 2 != 0 { 8 } else { 0 } | 0x0000_1000 /* MNT_LOCAL */;
    let n = fstype_name(l.f_type);
    d.f_fstypename[..n.len()].copy_from_slice(n);
    d.f_mntonname[0] = b'/';
    d.f_mntfromname[..4].copy_from_slice(b"pear");
}

unsafe extern "C" fn statfs_impl(path: *const c_char, out: *mut DStatfs) -> c_int {
    let mut l = LStatfs::default();
    if statfs(path, &mut l) != 0 {
        return -1;
    }
    statfs_l2d(&l, out);
    0
}
unsafe extern "C" fn fstatfs_impl(fd: c_int, out: *mut DStatfs) -> c_int {
    let mut l = LStatfs::default();
    if fstatfs(fd, &mut l) != 0 {
        return -1;
    }
    statfs_l2d(&l, out);
    0
}

#[repr(C)]
#[derive(Default)]
pub struct LStatvfs {
    f_bsize: u64,
    f_frsize: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: u64,
    f_flag: u64,
    f_namemax: u64,
    spare: [i32; 6],
}
#[repr(C)]
#[derive(Default, Debug)]
pub struct DStatvfs {
    pub f_bsize: u64,
    pub f_frsize: u64,
    pub f_blocks: u32,
    pub f_bfree: u32,
    pub f_bavail: u32,
    pub f_files: u32,
    pub f_ffree: u32,
    pub f_favail: u32,
    pub f_fsid: u64,
    pub f_flag: u64,
    pub f_namemax: u64,
}
const _: () = assert!(std::mem::size_of::<LStatvfs>() == 112 && std::mem::size_of::<DStatvfs>() == 64);

/// Darwin's `fsblkcnt_t` is 32-bit: grow the fragment size until counts fit.
pub fn statvfs_l2d(l: &LStatvfs) -> DStatvfs {
    let mut frsize = l.f_frsize.max(1);
    let (mut blocks, mut bfree, mut bavail) = (l.f_blocks, l.f_bfree, l.f_bavail);
    while blocks > u32::MAX as u64 {
        frsize *= 2;
        blocks /= 2;
        bfree /= 2;
        bavail /= 2;
    }
    let c = |v: u64| v.min(u32::MAX as u64) as u32;
    DStatvfs {
        f_bsize: l.f_bsize,
        f_frsize: frsize,
        f_blocks: blocks as u32,
        f_bfree: bfree as u32,
        f_bavail: bavail as u32,
        f_files: c(l.f_files),
        f_ffree: c(l.f_ffree),
        f_favail: c(l.f_favail),
        f_fsid: l.f_fsid,
        f_flag: l.f_flag & 3,
        f_namemax: l.f_namemax,
    }
}

unsafe extern "C" fn statvfs_impl(path: *const c_char, out: *mut DStatvfs) -> c_int {
    let mut l = LStatvfs::default();
    if statvfs(path, &mut l) != 0 {
        return -1;
    }
    *out = statvfs_l2d(&l);
    0
}
unsafe extern "C" fn fstatvfs_impl(fd: c_int, out: *mut DStatvfs) -> c_int {
    let mut l = LStatvfs::default();
    if fstatvfs(fd, &mut l) != 0 {
        return -1;
    }
    *out = statvfs_l2d(&l);
    0
}

/// Darwin `timeval.tv_usec` is 32-bit followed by padding the guest may
/// leave uninitialised; glibc reads all 64 bits.
unsafe fn tv_d2l(d: *const u8) -> [i64; 2] {
    [(d as *const i64).read_unaligned(), (d.add(8) as *const i32).read_unaligned() as i64]
}

unsafe fn tv_pair_d2l(d: *const u8) -> Option<[i64; 4]> {
    if d.is_null() {
        return None;
    }
    let a = tv_d2l(d);
    let b = tv_d2l(d.add(16));
    Some([a[0], a[1], b[0], b[1]])
}

unsafe extern "C" fn futimes_impl(fd: c_int, tv: *const u8) -> c_int {
    match tv_pair_d2l(tv) {
        Some(t) => futimes(fd, &t),
        None => futimes(fd, std::ptr::null()),
    }
}
unsafe extern "C" fn utimes_impl(path: *const c_char, tv: *const u8) -> c_int {
    match tv_pair_d2l(tv) {
        Some(t) => utimes(path, &t),
        None => utimes(path, std::ptr::null()),
    }
}

unsafe extern "C" fn select_impl(n: c_int, r: *mut c_void, w: *mut c_void, e: *mut c_void, tv: *mut u8) -> c_int {
    if tv.is_null() {
        return select(n, r, w, e, std::ptr::null_mut());
    }
    let mut l = tv_d2l(tv);
    let rc = select(n, r, w, e, &mut l);
    (tv as *mut i64).write_unaligned(l[0]);
    (tv.add(8) as *mut i32).write_unaligned(l[1] as i32);
    rc
}

#[repr(C)]
pub struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

unsafe extern "C" fn poll_impl(fds: *mut PollFd, n: u32, timeout: c_int) -> c_int {
    let fs = if fds.is_null() { &mut [][..] } else { std::slice::from_raw_parts_mut(fds, n as usize) };
    let saved: Vec<i16> = fs.iter().map(|f| f.events).collect();
    for f in fs.iter_mut() {
        f.events = flags_map(tab::POLL, f.events as u16 as i64, true) as i16;
    }
    let rc = poll(fds, n as u64, timeout);
    for (f, ev) in fs.iter_mut().zip(saved) {
        f.events = ev;
        f.revents = flags_map(tab::POLL, f.revents as u16 as i64, false) as i16;
    }
    rc
}

fn xattr_name(name: *const c_char) -> Option<std::ffi::CString> {
    if name.is_null() {
        return None;
    }
    let n = unsafe { CStr::from_ptr(name) }.to_bytes();
    let has_ns = [&b"user."[..], b"trusted.", b"security.", b"system."].iter().any(|p| n.starts_with(p));
    let mut v = if has_ns { Vec::new() } else { b"user.".to_vec() };
    v.extend_from_slice(n);
    std::ffi::CString::new(v).ok()
}

const D_XATTR_NOFOLLOW: c_int = 1;

unsafe extern "C" fn getxattr_impl(
    path: *const c_char,
    name: *const c_char,
    v: *mut c_void,
    n: usize,
    _pos: u32,
    opts: c_int,
) -> isize {
    let Some(nm) = xattr_name(name) else { return fail(D_EINVAL) as isize };
    if opts & D_XATTR_NOFOLLOW != 0 { lgetxattr(path, nm.as_ptr(), v, n) } else { getxattr(path, nm.as_ptr(), v, n) }
}

unsafe extern "C" fn setxattr_impl(
    path: *const c_char,
    name: *const c_char,
    v: *const c_void,
    n: usize,
    _pos: u32,
    opts: c_int,
) -> c_int {
    let Some(nm) = xattr_name(name) else { return fail(D_EINVAL) };
    let f = if opts & 2 != 0 { 1 } else { 0 } | if opts & 4 != 0 { 2 } else { 0 };
    if opts & D_XATTR_NOFOLLOW != 0 {
        lsetxattr(path, nm.as_ptr(), v, n, f)
    } else {
        setxattr(path, nm.as_ptr(), v, n, f)
    }
}

unsafe extern "C" fn removexattr_impl(path: *const c_char, name: *const c_char, opts: c_int) -> c_int {
    let Some(nm) = xattr_name(name) else { return fail(D_EINVAL) };
    if opts & D_XATTR_NOFOLLOW != 0 { lremovexattr(path, nm.as_ptr()) } else { removexattr(path, nm.as_ptr()) }
}

/// Lists only `user.` attributes, with the namespace prefix stripped.
unsafe extern "C" fn listxattr_impl(path: *const c_char, out: *mut c_char, size: usize, opts: c_int) -> isize {
    let lf = |b: *mut c_char, s: usize| {
        if opts & D_XATTR_NOFOLLOW != 0 { llistxattr(path, b, s) } else { listxattr(path, b, s) }
    };
    let need = lf(std::ptr::null_mut(), 0);
    if need <= 0 {
        return need;
    }
    let mut buf = vec![0u8; need as usize];
    let got = lf(buf.as_mut_ptr() as *mut c_char, buf.len());
    if got < 0 {
        return got;
    }
    let mut res = Vec::new();
    for name in buf[..got as usize].split(|&b| b == 0).filter(|n| !n.is_empty()) {
        if let Some(rest) = name.strip_prefix(b"user.") {
            res.extend_from_slice(rest);
            res.push(0);
        }
    }
    if out.is_null() || size == 0 {
        return res.len() as isize;
    }
    if res.len() > size {
        return fail(34) as isize; // ERANGE
    }
    std::ptr::copy_nonoverlapping(res.as_ptr(), out as *mut u8, res.len());
    res.len() as isize
}

unsafe extern "C" fn fsetpos_impl(f: *mut c_void, pos: *const i64) -> c_int {
    if pos.is_null() { fail(D_EINVAL) } else { fseeko(f, *pos, 0) }
}
unsafe extern "C" fn fgetpos_impl(f: *mut c_void, pos: *mut i64) -> c_int {
    if pos.is_null() {
        return fail(D_EINVAL);
    }
    let p = ftello(f);
    if p < 0 {
        return -1;
    }
    *pos = p;
    0
}

/// Darwin `MADV_DONTNEED` is a non-destructive hint (contents survive);
/// Linux `MADV_DONTNEED` drops the pages, which zero-fills anonymous memory
/// and reverts private file mappings to the file's bytes (e.g. undoing an
/// asset decrypted in place). It maps to `MADV_COLD` instead.
unsafe extern "C" fn madvise_impl(addr: *mut c_void, len: usize, adv: c_int) -> c_int {
    let l = match adv {
        0..=3 => adv,
        4 => {
            // MADV_COLD (Linux 5.4+); older kernels: ignore the hint.
            let r = madvise(addr, len, 20);
            return if r == 0 { 0 } else { set_errno(0); 0 };
        }
        5 | 7 => 8, // MADV_FREE, MADV_FREE_REUSABLE -> MADV_FREE (contents undefined on both)
        _ => return 0, // MADV_ZERO_WIRED_PAGES, MADV_FREE_REUSE, MADV_CAN_REUSE
    };
    madvise(addr, len, l)
}

unsafe extern "C" fn msync_impl(addr: *mut c_void, len: usize, flags: c_int) -> c_int {
    let mut l = flags & 3; // MS_ASYNC, MS_INVALIDATE
    if flags & 0x10 != 0 {
        l |= 4; // MS_SYNC
    }
    msync(addr, len, l)
}

// ---------------------------------------------------------------------------
// Process / system information
// ---------------------------------------------------------------------------

fn sysctl_string(name: &CStr) -> Vec<u8> {
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    let rc = crate::sysctlbyname_impl(
        name.as_ptr(),
        buf.as_mut_ptr() as *mut c_void,
        &mut len,
        std::ptr::null(),
        0,
    );
    if rc != 0 {
        return Vec::new();
    }
    let end = buf[..len.min(256)].iter().position(|&b| b == 0).unwrap_or(len.min(256));
    buf[..end].to_vec()
}

unsafe extern "C" fn uname_impl(out: *mut u8) -> c_int {
    if out.is_null() {
        return fail(14);
    }
    std::ptr::write_bytes(out, 0, 1280);
    let put = |idx: usize, v: &[u8]| {
        let n = v.len().min(255);
        std::ptr::copy_nonoverlapping(v.as_ptr(), out.add(idx * 256), n);
    };
    put(0, b"Darwin");
    let mut host = [0u8; 256];
    gethostname(host.as_mut_ptr() as *mut c_char, 255);
    put(1, &host[..host.iter().position(|&b| b == 0).unwrap_or(0)]);
    put(2, &sysctl_string(c"kern.osrelease"));
    put(3, &sysctl_string(c"kern.version"));
    put(4, &sysctl_string(c"hw.machine"));
    0
}

extern "C" fn mobile_id() -> u32 {
    MOBILE_ID
}

#[repr(C)]
pub struct DPasswd {
    pw_name: *const c_char,
    pw_passwd: *const c_char,
    pw_uid: u32,
    pw_gid: u32,
    pw_change: i64,
    pw_class: *const c_char,
    pw_gecos: *const c_char,
    pw_dir: *const c_char,
    pw_shell: *const c_char,
    pw_expire: i64,
}
const _: () = assert!(std::mem::size_of::<DPasswd>() == 72);

fn home_cstr() -> &'static CStr {
    static HOME: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
    HOME.get_or_init(|| std::ffi::CString::new(pear_foundation::container_home()).unwrap_or_default())
}

struct SyncPw(UnsafeCell<DPasswd>);
unsafe impl Sync for SyncPw {}
static MOBILE_PW: SyncPw = SyncPw(UnsafeCell::new(DPasswd {
    pw_name: c"mobile".as_ptr(),
    pw_passwd: c"*".as_ptr(),
    pw_uid: MOBILE_ID,
    pw_gid: MOBILE_ID,
    pw_change: 0,
    pw_class: c"".as_ptr(),
    pw_gecos: c"Mobile User".as_ptr(),
    pw_dir: std::ptr::null(),
    pw_shell: c"/bin/sh".as_ptr(),
    pw_expire: 0,
}));

unsafe extern "C" fn getpwuid_impl(_uid: u32) -> *mut DPasswd {
    let p = MOBILE_PW.0.get();
    (*p).pw_dir = home_cstr().as_ptr();
    p
}

unsafe extern "C" fn getpwuid_r_impl(
    uid: u32,
    pwd: *mut DPasswd,
    buf: *mut c_char,
    len: usize,
    result: *mut *mut DPasswd,
) -> c_int {
    if pwd.is_null() || result.is_null() {
        return D_EINVAL;
    }
    let src = &*getpwuid_impl(uid);
    let fields = [src.pw_name, src.pw_passwd, src.pw_class, src.pw_gecos, src.pw_dir, src.pw_shell];
    let total: usize = fields.iter().map(|f| CStr::from_ptr(*f).to_bytes().len() + 1).sum();
    if buf.is_null() || len < total {
        *result = std::ptr::null_mut();
        return 34; // ERANGE
    }
    let mut off = 0usize;
    let mut out = [std::ptr::null::<c_char>(); 6];
    for (i, f) in fields.iter().enumerate() {
        let b = CStr::from_ptr(*f).to_bytes_with_nul();
        std::ptr::copy_nonoverlapping(b.as_ptr() as *const c_char, buf.add(off), b.len());
        out[i] = buf.add(off);
        off += b.len();
    }
    *pwd = DPasswd {
        pw_name: out[0],
        pw_passwd: out[1],
        pw_uid: MOBILE_ID,
        pw_gid: MOBILE_ID,
        pw_change: 0,
        pw_class: out[2],
        pw_gecos: out[3],
        pw_dir: out[4],
        pw_shell: out[5],
        pw_expire: 0,
    };
    *result = pwd;
    0
}

/// Darwin `_SC_*` -> host `sysconf`.
pub extern "C" fn sysconf_impl(name: c_int) -> i64 {
    match name {
        29 => crate::VM_PAGE_SIZE_VAL.load(Ordering::Relaxed) as i64,
        57 | 58 => std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(4),
        _ => match d2l(tab::SC, name as i64) {
            Some(l) => unsafe { sysconf(l as c_int) },
            None => fail(D_EINVAL) as i64,
        },
    }
}

unsafe extern "C" fn confstr_impl(name: c_int, buf: *mut c_char, len: usize) -> usize {
    let tmp = std::env::temp_dir().to_string_lossy().trim_end_matches('/').to_string() + "/";
    let home = pear_foundation::container_home();
    let value = match name {
        1 => "/usr/bin:/bin:/usr/sbin:/sbin".to_string(), // _CS_PATH
        65536 => format!("{home}/"),                     // _CS_DARWIN_USER_DIR
        65537 => tmp,                                    // _CS_DARWIN_USER_TEMP_DIR
        65538 => format!("{home}/Library/Caches/"),      // _CS_DARWIN_USER_CACHE_DIR
        _ => {
            set_errno(D_EINVAL);
            return 0;
        }
    };
    if !buf.is_null() && len > 0 {
        let n = value.len().min(len - 1);
        std::ptr::copy_nonoverlapping(value.as_ptr() as *const c_char, buf, n);
        *buf.add(n) = 0;
    }
    value.len() + 1
}

unsafe extern "C" fn clock_gettime_impl(id: c_int, ts: *mut [i64; 2]) -> c_int {
    clock_gettime(crate::darwin_libc::darwin_clock_to_host(id), ts)
}

const D_RLIM_INFINITY: u64 = 0x7fff_ffff_ffff_ffff;

unsafe extern "C" fn getrlimit_impl(res: c_int, rl: *mut [u64; 2]) -> c_int {
    let Some(l) = d2l(tab::RLIMIT, res as i64) else { return fail(D_EINVAL) };
    let rc = getrlimit(l as c_int, rl);
    if rc == 0 && !rl.is_null() {
        for v in (*rl).iter_mut() {
            if *v == u64::MAX {
                *v = D_RLIM_INFINITY;
            }
        }
    }
    rc
}

unsafe extern "C" fn setrlimit_impl(res: c_int, rl: *const [u64; 2]) -> c_int {
    let Some(l) = d2l(tab::RLIMIT, res as i64) else { return fail(D_EINVAL) };
    if rl.is_null() {
        return fail(14);
    }
    let mut v = *rl;
    for x in v.iter_mut() {
        if *x >= D_RLIM_INFINITY {
            *x = u64::MAX;
        }
    }
    setrlimit(l as c_int, &v)
}

unsafe extern "C" fn strerror_impl(e: c_int) -> *const c_char {
    strerror(errno_d2l(e))
}
unsafe extern "C" fn strerror_r_impl(e: c_int, buf: *mut c_char, len: usize) -> c_int {
    let r = __xpg_strerror_r(errno_d2l(e), buf, len);
    if r == 0 { 0 } else { errno_l2d(if r > 0 { r } else { *__errno_location() }) }
}

/// POSIX `basename(3)` into a per-thread MAXPATHLEN buffer (Darwin never
/// modifies its argument; GNU's `basename` differs on trailing slashes).
unsafe extern "C" fn basename_impl(path: *const c_char) -> *mut c_char {
    thread_local! { static BUF: UnsafeCell<[u8; 1024]> = const { UnsafeCell::new([0; 1024]) }; }
    let s = if path.is_null() { &b""[..] } else { CStr::from_ptr(path).to_bytes() };
    let out: &[u8] = if s.is_empty() {
        b"."
    } else {
        let t = {
            let mut e = s.len();
            while e > 1 && s[e - 1] == b'/' {
                e -= 1;
            }
            &s[..e]
        };
        if t == b"/" { b"/" } else { t.rsplit(|&b| b == b'/').next().unwrap_or(t) }
    };
    BUF.with(|b| {
        let b = &mut *b.get();
        let n = out.len().min(1023);
        b[..n].copy_from_slice(&out[..n]);
        b[n] = 0;
        b.as_mut_ptr() as *mut c_char
    })
}

extern "C" fn eperm_minus1() -> c_int {
    fail(D_EPERM)
}
extern "C" fn enotsup_minus1() -> c_int {
    fail(D_ENOTSUP)
}
extern "C" fn enotty_minus1() -> c_int {
    fail(D_ENOTTY)
}
extern "C" fn noop() {}
extern "C" fn zero() -> c_int {
    0
}

unsafe extern "C" fn atexit_impl(f: usize) -> c_int {
    // `void (*)(void)` called with an ignored argument is ABI-compatible.
    __cxa_atexit(f, std::ptr::null_mut(), std::ptr::null_mut())
}

/// Darwin `syscall(2)` numbers for the calls apps actually issue directly.
unsafe extern "C" fn syscall_impl(num: c_int, args: *const u64) -> i64 {
    let a = |i: usize| if args.is_null() { 0 } else { *args.add(i) };
    match num {
        3 => read(a(0) as c_int, a(1) as *mut c_void, a(2) as usize) as i64,
        4 => write(a(0) as c_int, a(1) as *const c_void, a(2) as usize) as i64,
        5 => open_impl(a(0) as *const c_char, a(1) as c_int, a(2) as u32) as i64,
        6 => close(a(0) as c_int) as i64,
        20 => getpid() as i64,
        24 | 25 | 43 | 47 => MOBILE_ID as i64, // getuid / geteuid / getegid / getgid
        26 => 0,                               // ptrace(PT_DENY_ATTACH, ...): no debugger
        169 => {
            // csops(pid, CS_OPS_STATUS, &flags, size): report a valid signature.
            if a(2) != 0 && a(3) >= 4 {
                *(a(2) as *mut u32) = 0x0000_0001 | 0x0000_0200; // CS_VALID | CS_KILL
            }
            0
        }
        179 | 180 => 0, // kdebug_typefilter / kdebug_trace
        202 => crate::sysctl_impl(
            a(0) as *const i32,
            a(1) as u32,
            a(2) as *mut c_void,
            a(3) as *mut usize,
            a(4) as *const c_void,
            a(5) as usize,
        ) as i64,
        372 => crate::darwin_libc::mach_linux::gettid() as i64, // thread_selfid
        500 => getentropy(a(0) as *mut c_void, a(1) as usize) as i64,
        _ => fail(D_ENOSYS) as i64,
    }
}

unsafe extern "C" fn fnmatch_impl(pat: *const c_char, s: *const c_char, flags: c_int) -> c_int {
    fnmatch(pat, s, flags_map(tab::FNM, flags as i64, true) as c_int)
}

/// Darwin `hw.optional.*` CPU feature sysctls from the Linux auxv HWCAPs, so
/// engines pick the same SIMD/crypto code paths they use on a device.
pub fn hw_optional(name: &str) -> Option<i32> {
    extern "C" {
        fn getauxval(t: u64) -> u64;
    }
    let feat = name.strip_prefix("hw.optional.")?;
    let (h1, h2) = unsafe { (getauxval(16), getauxval(26)) }; // AT_HWCAP, AT_HWCAP2
    let b1 = |bit: u32| h1 & (1 << bit) != 0;
    let b2 = |bit: u32| h2 & (1 << bit) != 0;
    let on = match feat {
        "floatingpoint" | "arm.FEAT_FP" => b1(0),
        "neon" | "AdvSIMD" | "arm.AdvSIMD" | "arm64" => b1(1) || feat == "arm64",
        "arm.FEAT_AES" => b1(3),
        "arm.FEAT_PMULL" => b1(4),
        "arm.FEAT_SHA1" => b1(5),
        "arm.FEAT_SHA256" => b1(6),
        "armv8_crc32" | "arm.FEAT_CRC32" => b1(7),
        "armv8_1_atomics" | "arm.FEAT_LSE" => b1(8),
        "neon_hpfp" | "AdvSIMD_HPFPCvt" | "arm.FEAT_FP16" | "neon_fp16" => b1(9) && b1(10),
        "arm.FEAT_RDM" => b1(12),
        "arm.FEAT_JSCVT" => b1(13),
        "armv8_3_compnum" | "arm.FEAT_FCMA" => b1(14),
        "arm.FEAT_LRCPC" => b1(15),
        "arm.FEAT_DPB" => b1(16),
        "armv8_2_sha3" | "arm.FEAT_SHA3" => b1(17),
        "arm.FEAT_DotProd" => b1(20),
        "armv8_2_sha512" | "arm.FEAT_SHA512" => b1(21),
        "armv8_2_fhm" | "arm.FEAT_FHM" => b1(23),
        "arm.FEAT_DIT" => b1(24),
        "arm.FEAT_LSE2" => b1(25),
        "arm.FEAT_LRCPC2" => b1(26),
        "arm.FEAT_FlagM" => b1(27),
        "arm.FEAT_SSBS" => b1(28),
        "arm.FEAT_SB" => b1(29),
        "arm.FEAT_PAuth" => b1(30),
        "arm.FEAT_DPB2" => b2(0),
        "arm.FEAT_FRINTTS" => b2(8),
        "arm.FEAT_I8MM" => b2(13),
        "arm.FEAT_BF16" => b2(14),
        _ => false,
    };
    Some(on as i32)
}

// ---------------------------------------------------------------------------
// malloc: Darwin size classes
// ---------------------------------------------------------------------------
//
// `malloc_size()` is part of the Darwin malloc contract and engines size
// containers with it (Unity's allocator wrapper calls it on every block).
// Guest requests are rounded up to the Darwin size class before reaching
// glibc, so `malloc_size` can report exactly that class back.

use crate::darwin_libc::{darwin_size_class, darwin_size_class_floor};

extern "C" {
    fn calloc(n: usize, m: usize) -> *mut c_void;
    fn realloc(p: *mut c_void, n: usize) -> *mut c_void;
    fn posix_memalign(out: *mut *mut c_void, align: usize, n: usize) -> c_int;
    fn malloc_usable_size(p: *mut c_void) -> usize;
}

pub unsafe extern "C" fn guest_malloc(n: usize) -> *mut c_void {
    malloc(darwin_size_class(n))
}
pub unsafe extern "C" fn guest_calloc(a: usize, b: usize) -> *mut c_void {
    match a.checked_mul(b) {
        Some(n) => calloc(1, darwin_size_class(n)),
        None => {
            set_errno(12); // ENOMEM
            std::ptr::null_mut()
        }
    }
}
pub unsafe extern "C" fn guest_realloc(p: *mut c_void, n: usize) -> *mut c_void {
    if p.is_null() {
        return guest_malloc(n);
    }
    let old = malloc_size_impl(p);
    let class = darwin_size_class(n);
    if n != 0 && class == old {
        return p;
    }
    realloc(p, class)
}
unsafe fn aligned_class(align: usize, n: usize) -> (c_int, *mut c_void) {
    let mut p = std::ptr::null_mut();
    let rc = posix_memalign(&mut p, align, darwin_size_class(n));
    (rc, p)
}
pub unsafe extern "C" fn guest_posix_memalign(out: *mut *mut c_void, align: usize, n: usize) -> c_int {
    let (rc, p) = aligned_class(align, n);
    if rc == 0 && !out.is_null() {
        *out = p;
    }
    errno_l2d(rc)
}
pub unsafe extern "C" fn guest_valloc(n: usize) -> *mut c_void {
    let (rc, p) = aligned_class(16384, n);
    if rc != 0 { std::ptr::null_mut() } else { p }
}
pub unsafe extern "C" fn guest_aligned_alloc(align: usize, n: usize) -> *mut c_void {
    let (rc, p) = aligned_class(align.max(16), n);
    if rc != 0 { std::ptr::null_mut() } else { p }
}
pub unsafe extern "C" fn malloc_size_impl(p: *const c_void) -> usize {
    if p.is_null() {
        return 0;
    }
    darwin_size_class_floor(malloc_usable_size(p as *mut c_void))
}
pub extern "C" fn malloc_good_size_impl(n: usize) -> usize {
    darwin_size_class(n)
}

// ---------------------------------------------------------------------------
// Locale
// ---------------------------------------------------------------------------

fn c_locale() -> *mut c_void {
    static C: AtomicUsize = AtomicUsize::new(0);
    let v = C.load(Ordering::Acquire);
    if v != 0 {
        return v as *mut c_void;
    }
    let l = unsafe { newlocale(0x1fbf, c"C".as_ptr(), std::ptr::null_mut()) } as usize;
    match C.compare_exchange(0, l, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => l as *mut c_void,
        Err(existing) => {
            unsafe { freelocale(l as *mut c_void) };
            existing as *mut c_void
        }
    }
}

/// Darwin `locale_t`: NULL means the C locale, `LC_GLOBAL_LOCALE` (-1) the
/// process locale. glibc's `*_l` functions accept neither.
fn lloc(d: *mut c_void) -> *mut c_void {
    if d.is_null() || d as isize == -1 { c_locale() } else { d }
}

struct UseLocale(*mut c_void);
impl UseLocale {
    fn new(d: *mut c_void) -> Self {
        UseLocale(unsafe { uselocale(lloc(d)) })
    }
}
impl Drop for UseLocale {
    fn drop(&mut self) {
        unsafe { uselocale(self.0) };
    }
}

unsafe extern "C" fn setlocale_impl(cat: c_int, name: *const c_char) -> *mut c_char {
    match d2l(tab::LC, cat as i64) {
        Some(l) => setlocale(l as c_int, name),
        None => {
            set_errno(D_EINVAL);
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn newlocale_impl(mask: c_int, name: *const c_char, base: *mut c_void) -> *mut c_void {
    let lmask = flags_map(tab::LCMASK, mask as i64, true) as c_int;
    let b = if base as isize == -1 { std::ptr::null_mut() } else { base };
    newlocale(lmask, name, b)
}

unsafe extern "C" fn freelocale_impl(loc: *mut c_void) {
    if !loc.is_null() && loc as isize != -1 && loc != c_locale() {
        freelocale(loc);
    }
}

unsafe extern "C" fn strtod_l_impl(s: *const c_char, e: *mut *mut c_char, loc: *mut c_void) -> f64 {
    strtod_l(s, e, lloc(loc))
}
unsafe extern "C" fn strtof_l_impl(s: *const c_char, e: *mut *mut c_char, loc: *mut c_void) -> f32 {
    strtof_l(s, e, lloc(loc))
}
/// Darwin arm64 `long double` is `double`.
unsafe extern "C" fn strtold_l_impl(s: *const c_char, e: *mut *mut c_char, loc: *mut c_void) -> f64 {
    strtod_l(s, e, lloc(loc))
}
unsafe extern "C" fn strtoll_l_impl(s: *const c_char, e: *mut *mut c_char, b: c_int, loc: *mut c_void) -> i64 {
    strtoll_l(s, e, b, lloc(loc))
}
unsafe extern "C" fn strtoull_l_impl(s: *const c_char, e: *mut *mut c_char, b: c_int, loc: *mut c_void) -> u64 {
    strtoull_l(s, e, b, lloc(loc))
}
unsafe extern "C" fn strftime_l_impl(
    s: *mut c_char,
    max: usize,
    fmt: *const c_char,
    tm: *const c_void,
    loc: *mut c_void,
) -> usize {
    strftime_l(s, max, fmt, tm, lloc(loc))
}
unsafe extern "C" fn mbrtowc_l_impl(pwc: *mut u32, s: *const c_char, n: usize, ps: *mut c_void, loc: *mut c_void) -> usize {
    let _g = UseLocale::new(loc);
    mbrtowc(pwc, s, n, ps)
}
unsafe extern "C" fn mbrlen_l_impl(s: *const c_char, n: usize, ps: *mut c_void, loc: *mut c_void) -> usize {
    let _g = UseLocale::new(loc);
    mbrlen(s, n, ps)
}
unsafe extern "C" fn mbsnrtowcs_l_impl(
    d: *mut u32,
    src: *mut *const c_char,
    nms: usize,
    len: usize,
    ps: *mut c_void,
    loc: *mut c_void,
) -> usize {
    let _g = UseLocale::new(loc);
    mbsnrtowcs(d, src, nms, len, ps)
}
unsafe extern "C" fn mbsrtowcs_l_impl(d: *mut u32, src: *mut *const c_char, len: usize, ps: *mut c_void, loc: *mut c_void) -> usize {
    let _g = UseLocale::new(loc);
    mbsrtowcs(d, src, len, ps)
}
unsafe extern "C" fn mbtowc_l_impl(pwc: *mut u32, s: *const c_char, n: usize, loc: *mut c_void) -> c_int {
    let _g = UseLocale::new(loc);
    mbtowc(pwc, s, n)
}
unsafe extern "C" fn wcrtomb_l_impl(s: *mut c_char, wc: u32, ps: *mut c_void, loc: *mut c_void) -> usize {
    let _g = UseLocale::new(loc);
    wcrtomb(s, wc, ps)
}
unsafe extern "C" fn wcsnrtombs_l_impl(
    d: *mut c_char,
    src: *mut *const u32,
    nwc: usize,
    len: usize,
    ps: *mut c_void,
    loc: *mut c_void,
) -> usize {
    let _g = UseLocale::new(loc);
    wcsnrtombs(d, src, nwc, len, ps)
}

unsafe fn malloc_string(bytes: &[u8]) -> *mut c_char {
    let p = malloc(bytes.len() + 1) as *mut u8;
    if !p.is_null() {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        *p.add(bytes.len()) = 0;
    }
    p as *mut c_char
}

unsafe extern "C" fn asprintf_va(ret: *mut *mut c_char, fmt: *const c_char, va: *const u64) -> c_int {
    let out = crate::darwin_varargs::format_darwin_printf(fmt, va);
    let p = malloc_string(&out);
    if !ret.is_null() {
        *ret = p;
    }
    if p.is_null() { -1 } else { out.len() as c_int }
}
unsafe extern "C" fn asprintf_l_va(ret: *mut *mut c_char, _loc: *mut c_void, fmt: *const c_char, va: *const u64) -> c_int {
    asprintf_va(ret, fmt, va)
}
unsafe extern "C" fn snprintf_l_va(buf: *mut c_char, n: usize, _loc: *mut c_void, fmt: *const c_char, va: *const u64) -> c_int {
    crate::darwin_varargs::darwin_vsnprintf(buf, n, fmt, va)
}
unsafe extern "C" fn sscanf_l_va(s: *const c_char, _loc: *mut c_void, fmt: *const c_char, va: *const *mut c_void) -> c_int {
    crate::darwin_varargs::darwin_sscanf_va(s, fmt, va)
}

// ---------------------------------------------------------------------------
// Signals
// ---------------------------------------------------------------------------

#[repr(C)]
pub struct LSigaction {
    handler: usize,
    mask: [u64; 16],
    flags: c_int,
    _pad: c_int,
    restorer: usize,
}
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DSigaction {
    handler: usize,
    mask: u32,
    flags: c_int,
}
const _: () = assert!(std::mem::size_of::<LSigaction>() == 152 && std::mem::size_of::<DSigaction>() == 16);

pub fn sigset_d2l(d: u32) -> [u64; 16] {
    let mut l = [0u64; 16];
    for ds in 1..32 {
        if d & (1 << (ds - 1)) != 0 {
            if let Some(ls) = sig_d2l(ds) {
                l[0] |= 1 << (ls - 1);
            }
        }
    }
    l
}

pub fn sigset_l2d(l: &[u64; 16]) -> u32 {
    let mut d = 0u32;
    for ls in 1..32 {
        if l[0] & (1 << (ls - 1)) != 0 {
            if let Some(ds) = sig_l2d(ls) {
                d |= 1 << (ds - 1);
            }
        }
    }
    d
}

const D_SA_SIGINFO: c_int = 0x40;

fn sa_flags_d2l(d: c_int) -> c_int {
    flags_map(tab::SA, d as i64, true) as c_int
}
fn sa_flags_l2d(l: c_int) -> c_int {
    flags_map(tab::SA, l as u32 as i64, false) as c_int
}

/// Guest handlers indexed by Darwin signal number.
static GUEST_HANDLER: [AtomicUsize; 32] = [const { AtomicUsize::new(0) }; 32];
static GUEST_FLAGS: [AtomicI32; 32] = [const { AtomicI32::new(0) }; 32];
static GUEST_MASK: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

const FPSIMD_MAGIC: u32 = 0x4650_8001;
const ESR_MAGIC: u32 = 0x4553_5201;

/// Walks the `__reserved` context records of a Linux aarch64 `mcontext_t`.
unsafe fn find_ctx_record(mc: *mut u8, magic: u32) -> *mut u8 {
    let mut p = mc.add(288);
    let end = p.add(4096);
    while p.add(8) <= end {
        let m = (p as *const u32).read();
        let size = (p.add(4) as *const u32).read() as usize;
        if m == 0 || size < 8 {
            break;
        }
        if m == magic {
            return p;
        }
        p = p.add(size);
    }
    std::ptr::null_mut()
}

/// Host handler for every guest-installed handler: rebuilds Darwin
/// `siginfo_t` / `ucontext_t` / `__darwin_mcontext64`, runs the guest
/// handler, then writes back any register changes it made.
unsafe extern "C" fn sig_trampoline(lsig: c_int, linfo: *mut u8, luc: *mut u8) {
    let Some(dsig) = sig_l2d(lsig) else { return };
    let h = GUEST_HANDLER[dsig as usize].load(Ordering::Acquire);
    if h <= 1 {
        return;
    }
    let flags = GUEST_FLAGS[dsig as usize].load(Ordering::Acquire);
    if flags & D_SA_SIGINFO == 0 || linfo.is_null() || luc.is_null() {
        let f: extern "C" fn(c_int) = std::mem::transmute(h);
        f(dsig);
        return;
    }
    let mut dinfo = [0u8; 104];
    let mut duc = [0u64; 7];
    let mut dmc = [0u64; 102]; // 816 bytes
    let wi = |b: &mut [u8], o: usize, v: i32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let li = |o: usize| (linfo.add(o) as *const i32).read_unaligned();
    let lu = |o: usize| (linfo.add(o) as *const u64).read_unaligned();
    wi(&mut dinfo, 0, dsig);
    wi(&mut dinfo, 4, errno_l2d(li(4)));
    wi(&mut dinfo, 8, li(8));
    match dsig {
        4 | 5 | 8 | 10 | 11 => dinfo[24..32].copy_from_slice(&lu(16).to_le_bytes()), // si_addr
        _ => {
            wi(&mut dinfo, 12, li(16)); // si_pid
            wi(&mut dinfo, 16, li(20)); // si_uid
            if dsig == 20 {
                wi(&mut dinfo, 20, li(24)); // si_status
            }
            dinfo[32..40].copy_from_slice(&lu(24).to_le_bytes()); // si_value
        }
    }
    let lmc = luc.add(176);
    let mcb = dmc.as_mut_ptr() as *mut u8;
    // __es: far, esr
    *(mcb as *mut u64) = *(lmc as *const u64);
    let esr = find_ctx_record(lmc, ESR_MAGIC);
    if !esr.is_null() {
        *(mcb.add(8) as *mut u32) = *(esr.add(8) as *const u64) as u32;
    }
    // __ss: x0..x28, fp, lr, sp, pc, cpsr
    std::ptr::copy_nonoverlapping(lmc.add(8), mcb.add(16), 31 * 8);
    *(mcb.add(264) as *mut u64) = *(lmc.add(256) as *const u64);
    *(mcb.add(272) as *mut u64) = *(lmc.add(264) as *const u64);
    *(mcb.add(280) as *mut u32) = *(lmc.add(272) as *const u64) as u32;
    // __ns: v0..v31, fpsr, fpcr
    let fp = find_ctx_record(lmc, FPSIMD_MAGIC);
    if !fp.is_null() {
        std::ptr::copy_nonoverlapping(fp.add(16), mcb.add(288), 512);
        *(mcb.add(800) as *mut u32) = *(fp.add(8) as *const u32);
        *(mcb.add(804) as *mut u32) = *(fp.add(12) as *const u32);
    }
    let ucb = duc.as_mut_ptr() as *mut u8;
    *(ucb.add(4) as *mut u32) = sigset_l2d(&*(luc.add(40) as *const [u64; 16]));
    *(ucb.add(8) as *mut u64) = *(luc.add(16) as *const u64); // ss_sp
    *(ucb.add(16) as *mut u64) = *(luc.add(32) as *const u64); // ss_size
    *(ucb.add(24) as *mut i32) = if *(luc.add(24) as *const i32) & 1 != 0 { 1 } else { 0 };
    *(ucb.add(40) as *mut u64) = 816;
    *(ucb.add(48) as *mut u64) = mcb as u64;

    let f: extern "C" fn(c_int, *mut u8, *mut u8) = std::mem::transmute(h);
    f(dsig, dinfo.as_mut_ptr(), ucb);

    std::ptr::copy_nonoverlapping(mcb.add(16), lmc.add(8), 31 * 8);
    *(lmc.add(256) as *mut u64) = *(mcb.add(264) as *const u64);
    *(lmc.add(264) as *mut u64) = *(mcb.add(272) as *const u64);
    let pstate = (lmc.add(272) as *mut u64).read();
    *(lmc.add(272) as *mut u64) = (pstate & !0xf000_0000) | (*(mcb.add(280) as *const u32) as u64 & 0xf000_0000);
    if !fp.is_null() {
        std::ptr::copy_nonoverlapping(mcb.add(288), fp.add(16), 512);
    }
}

/// `PEAR_GUEST_CRASH_HANDLERS=0` keeps pear-runtime's own crash diagnostics
/// on fatal signals instead of the guest's crash reporter (debugging aid).
fn keep_host_crash_handler(dsig: c_int) -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    matches!(dsig, 10 | 11)
        && *OFF.get_or_init(|| std::env::var("PEAR_GUEST_CRASH_HANDLERS").as_deref() == Ok("0"))
}

unsafe fn install(dsig: c_int, act: &DSigaction, restart_default: bool) -> c_int {
    let Some(lsig) = sig_d2l(dsig) else { return fail(D_EINVAL) };
    if lsig == 9 || lsig == 19 || dsig as usize >= 32 {
        return fail(D_EINVAL);
    }
    if keep_host_crash_handler(dsig) {
        GUEST_HANDLER[dsig as usize].store(act.handler, Ordering::Release);
        GUEST_FLAGS[dsig as usize].store(act.flags, Ordering::Release);
        return 0;
    }
    let mut lflags = sa_flags_d2l(act.flags) & !4;
    if restart_default {
        lflags |= 0x1000_0000;
    }
    let mut lact = LSigaction { handler: act.handler, mask: sigset_d2l(act.mask), flags: lflags, _pad: 0, restorer: 0 };
    if act.handler > 1 {
        lact.handler = sig_trampoline as *const () as usize;
        lact.flags |= 4; // SA_SIGINFO: the trampoline always wants the context
    }
    GUEST_HANDLER[dsig as usize].store(act.handler, Ordering::Release);
    GUEST_FLAGS[dsig as usize].store(act.flags, Ordering::Release);
    GUEST_MASK[dsig as usize].store(act.mask as u64, Ordering::Release);
    sigaction(lsig, &lact, std::ptr::null_mut())
}

unsafe fn current(dsig: c_int) -> Option<DSigaction> {
    let lsig = sig_d2l(dsig)?;
    let mut old: LSigaction = std::mem::zeroed();
    if sigaction(lsig, std::ptr::null(), &mut old) != 0 {
        return None;
    }
    if old.handler == sig_trampoline as *const () as usize {
        let i = dsig as usize;
        return Some(DSigaction {
            handler: GUEST_HANDLER[i].load(Ordering::Acquire),
            mask: GUEST_MASK[i].load(Ordering::Acquire) as u32,
            flags: GUEST_FLAGS[i].load(Ordering::Acquire),
        });
    }
    Some(DSigaction { handler: old.handler, mask: sigset_l2d(&old.mask), flags: sa_flags_l2d(old.flags) })
}

unsafe extern "C" fn sigaction_impl(dsig: c_int, act: *const DSigaction, old: *mut DSigaction) -> c_int {
    if dsig <= 0 || dsig >= 32 || sig_d2l(dsig).is_none() {
        return fail(D_EINVAL);
    }
    if !old.is_null() {
        match current(dsig) {
            Some(o) => *old = o,
            None => return -1,
        }
    }
    if act.is_null() {
        return 0;
    }
    install(dsig, &*act, false)
}

unsafe extern "C" fn signal_impl(dsig: c_int, handler: usize) -> usize {
    let prev = current(dsig).map(|o| o.handler).unwrap_or(usize::MAX);
    let act = DSigaction { handler, mask: 0, flags: 0 };
    if install(dsig, &act, true) != 0 {
        return usize::MAX; // SIG_ERR
    }
    prev
}

fn how_d2l(h: c_int) -> Option<c_int> {
    d2l(tab::SIGHOW, h as i64).map(|v| v as c_int)
}

unsafe extern "C" fn sigprocmask_impl(how: c_int, set: *const u32, old: *mut u32) -> c_int {
    let lset = if set.is_null() { None } else { Some(sigset_d2l(*set)) };
    let lhow = match (lset.is_some(), how_d2l(how)) {
        (false, _) => 0,
        (true, Some(h)) => h,
        (true, None) => return fail(D_EINVAL),
    };
    let mut lold = [0u64; 16];
    let rc = sigprocmask(lhow, lset.as_ref().map_or(std::ptr::null(), |s| s as *const _), &mut lold);
    if rc == 0 && !old.is_null() {
        *old = sigset_l2d(&lold);
    }
    rc
}

unsafe extern "C" fn pthread_sigmask_impl(how: c_int, set: *const u32, old: *mut u32) -> c_int {
    let lset = if set.is_null() { None } else { Some(sigset_d2l(*set)) };
    let lhow = match (lset.is_some(), how_d2l(how)) {
        (false, _) => 0,
        (true, Some(h)) => h,
        (true, None) => return D_EINVAL,
    };
    let mut lold = [0u64; 16];
    let rc = pthread_sigmask(lhow, lset.as_ref().map_or(std::ptr::null(), |s| s as *const _), &mut lold);
    if rc == 0 && !old.is_null() {
        *old = sigset_l2d(&lold);
    }
    errno_l2d(rc)
}

#[repr(C)]
pub struct LStack {
    sp: usize,
    flags: c_int,
    size: usize,
}
#[repr(C)]
pub struct DStack {
    sp: usize,
    size: usize,
    flags: c_int,
}

unsafe extern "C" fn sigaltstack_impl(ss: *const DStack, old: *mut DStack) -> c_int {
    let lss = ss.as_ref().map(|d| LStack {
        sp: d.sp,
        size: d.size,
        flags: (d.flags & 1) | if d.flags & 4 != 0 { 2 } else { 0 },
    });
    let mut lold = LStack { sp: 0, flags: 0, size: 0 };
    let rc = sigaltstack(lss.as_ref().map_or(std::ptr::null(), |s| s as *const _), &mut lold);
    if rc == 0 && !old.is_null() {
        *old = DStack { sp: lold.sp, size: lold.size, flags: (lold.flags & 1) | if lold.flags & 2 != 0 { 4 } else { 0 } };
    }
    rc
}

unsafe extern "C" fn kill_impl(pid: c_int, dsig: c_int) -> c_int {
    match sig_d2l(dsig) {
        Some(l) => kill(pid, l),
        None => fail(D_EINVAL),
    }
}
unsafe extern "C" fn raise_impl(dsig: c_int) -> c_int {
    match sig_d2l(dsig) {
        Some(l) => raise(l),
        None => fail(D_EINVAL),
    }
}
unsafe extern "C" fn pthread_kill_impl(t: usize, dsig: c_int) -> c_int {
    match sig_d2l(dsig) {
        Some(l) => errno_l2d(pthread_kill(t, l)),
        None => D_EINVAL,
    }
}

/// SA_SIGINFO crash reporter: prints the faulting pc/lr/sp/far with guest
/// image offsets, then walks the frame-pointer chain from the faulting frame.
unsafe extern "C" fn crash_handler(sig: c_int, info: *mut u8, uc: *mut u8) {
    let mc = uc.add(176);
    let reg = |i: usize| *(mc.add(8 + i * 8) as *const u64) as usize;
    let pc = *(mc.add(264) as *const u64) as usize;
    let sp = *(mc.add(256) as *const u64) as usize;
    let far = *(info.add(16) as *const u64) as usize;
    eprintln!(
        "[PearRuntime][crash] signal {sig} (Darwin {}) code {} at pc={} lr={} sp={sp:#x} fault={far:#x}",
        sig_l2d(sig).unwrap_or(-1),
        *(info.add(8) as *const i32),
        crate::describe_guest_addr(pc),
        crate::describe_guest_addr(reg(30)),
    );
    for i in (0..29).step_by(4) {
        eprintln!(
            "  x{i:<2}={:#018x} x{:<2}={:#018x} x{:<2}={:#018x} x{:<2}={:#018x}",
            reg(i), i + 1, reg(i + 1), i + 2, reg(i + 2), i + 3, reg(i + 3)
        );
    }
    let mut fp = reg(29);
    for depth in 0..24 {
        if fp == 0 || fp % 8 != 0 || fp < sp.saturating_sub(1 << 20) {
            break;
        }
        let ret = *((fp + 8) as *const usize);
        if ret == 0 {
            break;
        }
        eprintln!("  #{depth:<2} {}", crate::describe_guest_addr(ret & 0x0000_ffff_ffff_ffff));
        let next = *(fp as *const usize);
        if next <= fp {
            break;
        }
        fp = next;
    }
    let dfl = LSigaction { handler: 0, mask: [0; 16], flags: 0, _pad: 0, restorer: 0 };
    sigaction(sig, &dfl, std::ptr::null_mut());
    raise(sig);
}

pub fn install_crash_diagnostics() -> bool {
    let act = LSigaction {
        handler: crash_handler as *const () as usize,
        mask: [0; 16],
        flags: 4 | 0x0800_0000, // SA_SIGINFO | SA_ONSTACK
        _pad: 0,
        restorer: 0,
    };
    for sig in [4, 5, 6, 7, 8, 11] {
        unsafe { sigaction(sig, &act, std::ptr::null_mut()) };
    }
    true
}

// ---------------------------------------------------------------------------
// setjmp / longjmp (Darwin jmp_buf is 192 bytes; glibc's is 312)
// ---------------------------------------------------------------------------
//
// Layout (8-byte slots): x19..x28 [0..10), x29 [10], x30 [11], sp [12],
// d8..d15 [13..21), mask-saved flag [21], Darwin signal mask [22].

unsafe extern "C" fn jmp_save_mask(env: *mut u64, save: c_int) -> c_int {
    *env.add(21) = (save != 0) as u64;
    if save != 0 {
        let mut cur = [0u64; 16];
        sigprocmask(0, std::ptr::null(), &mut cur);
        *env.add(22) = sigset_l2d(&cur) as u64;
    }
    0
}

unsafe extern "C" fn jmp_restore_mask(env: *const u64) {
    if *env.add(21) != 0 {
        let set = sigset_d2l(*env.add(22) as u32);
        sigprocmask(2, &set, std::ptr::null_mut());
    }
}

macro_rules! jmp_store {
    () => {
        concat!(
            "stp x19, x20, [x0, #0]\n",
            "stp x21, x22, [x0, #16]\n",
            "stp x23, x24, [x0, #32]\n",
            "stp x25, x26, [x0, #48]\n",
            "stp x27, x28, [x0, #64]\n",
            "stp x29, x30, [x0, #80]\n",
            "mov x9, sp\n",
            "str x9, [x0, #96]\n",
            "stp d8, d9, [x0, #104]\n",
            "stp d10, d11, [x0, #120]\n",
            "stp d12, d13, [x0, #136]\n",
            "stp d14, d15, [x0, #152]\n",
        )
    };
}

#[unsafe(naked)]
unsafe extern "C" fn darwin__setjmp(_env: *mut u64) -> c_int {
    core::arch::naked_asm!(jmp_store!(), "str xzr, [x0, #168]", "mov w0, #0", "ret");
}

#[unsafe(naked)]
unsafe extern "C" fn darwin_setjmp(_env: *mut u64) -> c_int {
    core::arch::naked_asm!(jmp_store!(), "mov w1, #1", "b {tail}", tail = sym jmp_save_mask);
}

#[unsafe(naked)]
unsafe extern "C" fn darwin_sigsetjmp(_env: *mut u64, _save: c_int) -> c_int {
    core::arch::naked_asm!(jmp_store!(), "b {tail}", tail = sym jmp_save_mask);
}

#[unsafe(naked)]
unsafe extern "C" fn darwin__longjmp(_env: *const u64, _val: c_int) -> ! {
    core::arch::naked_asm!(
        "ldp x19, x20, [x0, #0]",
        "ldp x21, x22, [x0, #16]",
        "ldp x23, x24, [x0, #32]",
        "ldp x25, x26, [x0, #48]",
        "ldp x27, x28, [x0, #64]",
        "ldp x29, x30, [x0, #80]",
        "ldr x9, [x0, #96]",
        "mov sp, x9",
        "ldp d8, d9, [x0, #104]",
        "ldp d10, d11, [x0, #120]",
        "ldp d12, d13, [x0, #136]",
        "ldp d14, d15, [x0, #152]",
        "cmp w1, #0",
        "csinc w0, w1, wzr, ne",
        "ret",
    );
}

/// `longjmp`/`siglongjmp`: restore the saved mask (if any), then jump.
#[unsafe(naked)]
unsafe extern "C" fn darwin_longjmp(_env: *const u64, _val: c_int) -> ! {
    core::arch::naked_asm!(
        "mov x19, x0",
        "mov x20, x1",
        "bl {restore}",
        "mov x0, x19",
        "mov x1, x20",
        "b {jump}",
        restore = sym jmp_restore_mask,
        jump = sym darwin__longjmp,
    );
}

// ---------------------------------------------------------------------------
// pthread
// ---------------------------------------------------------------------------

/// Darwin `pthread_once_t` is `{long sig = 0x30B1BCBA; char opaque[8]}`;
/// glibc's is a 4-byte int whose DONE bit the Darwin signature already sets,
/// so passing it through would silently skip every initializer.
unsafe extern "C" fn pthread_once_impl(once: *mut u64, f: extern "C" fn()) -> c_int {
    static LOCK: Mutex<()> = Mutex::new(());
    static CV: std::sync::Condvar = std::sync::Condvar::new();
    let state = &*(once.add(1) as *const AtomicU64);
    if state.load(Ordering::Acquire) == 2 {
        return 0;
    }
    if state.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_ok() {
        f();
        state.store(2, Ordering::Release);
        let _g = LOCK.lock();
        CV.notify_all();
        return 0;
    }
    let mut g = LOCK.lock().unwrap();
    while state.load(Ordering::Acquire) != 2 {
        g = CV.wait_timeout(g, std::time::Duration::from_millis(1)).unwrap().0;
    }
    0
}

const D_RWLOCK_SIG: u64 = 0x2DA8_B3B4;

/// Converts a statically initialised Darwin rwlock (`PTHREAD_RWLOCK_INITIALIZER`)
/// into a glibc one in place on first use (glibc's fits in Darwin's 200 bytes).
unsafe fn rw(l: *mut c_void) -> *mut c_void {
    static INIT: Mutex<()> = Mutex::new(());
    if !l.is_null() && (*(l as *const AtomicU64)).load(Ordering::Acquire) == D_RWLOCK_SIG {
        let _g = INIT.lock();
        if (*(l as *const AtomicU64)).load(Ordering::Acquire) == D_RWLOCK_SIG {
            pthread_rwlock_init(l, std::ptr::null());
        }
    }
    l
}
unsafe extern "C" fn rwlock_init(l: *mut c_void, _a: *const c_void) -> c_int {
    errno_l2d(pthread_rwlock_init(l, std::ptr::null()))
}
unsafe extern "C" fn rwlock_rdlock(l: *mut c_void) -> c_int {
    errno_l2d(pthread_rwlock_rdlock(rw(l)))
}
unsafe extern "C" fn rwlock_wrlock(l: *mut c_void) -> c_int {
    errno_l2d(pthread_rwlock_wrlock(rw(l)))
}
unsafe extern "C" fn rwlock_tryrdlock(l: *mut c_void) -> c_int {
    errno_l2d(pthread_rwlock_tryrdlock(rw(l)))
}
unsafe extern "C" fn rwlock_trywrlock(l: *mut c_void) -> c_int {
    errno_l2d(pthread_rwlock_trywrlock(rw(l)))
}
unsafe extern "C" fn rwlock_unlock(l: *mut c_void) -> c_int {
    errno_l2d(pthread_rwlock_unlock(rw(l)))
}
unsafe extern "C" fn rwlock_destroy(l: *mut c_void) -> c_int {
    errno_l2d(pthread_rwlock_destroy(rw(l)))
}

/// Darwin `pthread_key_t` is 8 bytes; glibc writes only 4.
unsafe extern "C" fn key_create(key: *mut u64, dtor: usize) -> c_int {
    let mut k = 0u32;
    let rc = pthread_key_create(&mut k, dtor);
    if rc == 0 && !key.is_null() {
        *key = k as u64;
    }
    errno_l2d(rc)
}

/// Scheduling attributes live in a side table: Darwin's numbering differs
/// and unprivileged Linux threads cannot use real-time policies anyway.
#[derive(Clone, Copy)]
struct SchedAttr {
    policy: c_int,
    prio: c_int,
    inherit: c_int,
}
static SCHED_ATTRS: LazyLock<Mutex<HashMap<usize, SchedAttr>>> = LazyLock::new(Default::default);
const DEFAULT_SCHED: SchedAttr = SchedAttr { policy: 1, prio: 31, inherit: 1 };

fn with_attr<R>(attr: *const c_void, f: impl FnOnce(&mut SchedAttr) -> R) -> R {
    let mut m = SCHED_ATTRS.lock().unwrap();
    f(m.entry(attr as usize).or_insert(DEFAULT_SCHED))
}
unsafe extern "C" fn attr_setschedparam(a: *mut c_void, p: *const c_int) -> c_int {
    if p.is_null() {
        return D_EINVAL;
    }
    with_attr(a, |s| s.prio = *p);
    0
}
unsafe extern "C" fn attr_getschedparam(a: *const c_void, p: *mut c_int) -> c_int {
    if p.is_null() {
        return D_EINVAL;
    }
    *p = with_attr(a, |s| s.prio);
    0
}
unsafe extern "C" fn attr_setschedpolicy(a: *mut c_void, pol: c_int) -> c_int {
    with_attr(a, |s| s.policy = pol);
    0
}
unsafe extern "C" fn attr_getschedpolicy(a: *const c_void, pol: *mut c_int) -> c_int {
    if !pol.is_null() {
        *pol = with_attr(a, |s| s.policy);
    }
    0
}
unsafe extern "C" fn attr_setinheritsched(a: *mut c_void, v: c_int) -> c_int {
    with_attr(a, |s| s.inherit = v);
    0
}
unsafe extern "C" fn attr_getinheritsched(a: *const c_void, v: *mut c_int) -> c_int {
    if !v.is_null() {
        *v = with_attr(a, |s| s.inherit);
    }
    0
}
unsafe extern "C" fn getschedparam(_t: usize, pol: *mut c_int, p: *mut c_int) -> c_int {
    if !pol.is_null() {
        *pol = 1; // SCHED_OTHER
    }
    if !p.is_null() {
        *p = 31;
    }
    0
}
extern "C" fn setschedparam(_t: usize, _pol: c_int, _p: *const c_int) -> c_int {
    0
}
extern "C" fn sched_prio_max(_pol: c_int) -> c_int {
    47
}
extern "C" fn sched_prio_min(_pol: c_int) -> c_int {
    15
}

// ---------------------------------------------------------------------------
// Sockets
// ---------------------------------------------------------------------------

const L_AF_INET6: u16 = 10;
const D_AF_INET6: u8 = 30;

fn af_d2l(d: c_int) -> Option<c_int> {
    match d {
        0..=2 => Some(d),
        30 => Some(L_AF_INET6 as c_int),
        _ => None,
    }
}
fn af_l2d(l: c_int) -> c_int {
    if l == L_AF_INET6 as c_int { D_AF_INET6 as c_int } else { l }
}

/// Darwin `sockaddr` (`u8 len, u8 family`) -> Linux (`u16 family`).
pub unsafe fn sa_d2l(sa: *const u8, len: u32, out: &mut [u8; 128]) -> u32 {
    if sa.is_null() || len < 2 {
        return 0;
    }
    let n = (len as usize).min(128);
    std::ptr::copy_nonoverlapping(sa, out.as_mut_ptr(), n);
    let fam = af_d2l(*sa.add(1) as c_int).unwrap_or(*sa.add(1) as c_int) as u16;
    out[..2].copy_from_slice(&fam.to_ne_bytes());
    n as u32
}

/// Linux sockaddr -> guest buffer, honouring the guest's buffer length.
pub unsafe fn sa_l2d(l: &[u8], llen: u32, out: *mut u8, outlen: *mut u32) {
    if out.is_null() || outlen.is_null() {
        return;
    }
    let fam = u16::from_ne_bytes([l[0], l[1]]) as c_int;
    let mut tmp = [0u8; 128];
    let n = (llen as usize).min(128);
    tmp[..n].copy_from_slice(&l[..n]);
    let dlen = if fam == 1 { n.min(106) } else { n };
    tmp[0] = dlen as u8;
    tmp[1] = af_l2d(fam) as u8;
    std::ptr::copy_nonoverlapping(tmp.as_ptr(), out, dlen.min(*outlen as usize));
    *outlen = dlen as u32;
}

fn msg_d2l(d: c_int) -> c_int {
    flags_map(tab::MSG, d as i64, true) as c_int
}

unsafe extern "C" fn socket_impl(d: c_int, ty: c_int, p: c_int) -> c_int {
    match af_d2l(d) {
        Some(l) => socket(l, ty, p),
        None => fail(D_EAFNOSUPPORT),
    }
}
unsafe extern "C" fn socketpair_impl(d: c_int, ty: c_int, p: c_int, sv: *mut c_int) -> c_int {
    match af_d2l(d) {
        Some(l) => socketpair(l, ty, p, sv),
        None => fail(D_EAFNOSUPPORT),
    }
}
unsafe extern "C" fn bind_impl(fd: c_int, sa: *const u8, len: u32) -> c_int {
    let mut b = [0u8; 128];
    let n = sa_d2l(sa, len, &mut b);
    bind(fd, b.as_ptr(), n)
}
unsafe extern "C" fn connect_impl(fd: c_int, sa: *const u8, len: u32) -> c_int {
    let mut b = [0u8; 128];
    let n = sa_d2l(sa, len, &mut b);
    connect(fd, b.as_ptr(), n)
}

type SaOut = unsafe extern "C" fn(c_int, *mut u8, *mut u32) -> c_int;
unsafe fn with_sa_out(fd: c_int, sa: *mut u8, len: *mut u32, f: SaOut) -> c_int {
    let mut b = [0u8; 128];
    let mut n = 128u32;
    let rc = f(fd, b.as_mut_ptr(), &mut n);
    if rc >= 0 {
        sa_l2d(&b, n, sa, len);
    }
    rc
}
unsafe extern "C" fn accept_impl(fd: c_int, sa: *mut u8, len: *mut u32) -> c_int {
    with_sa_out(fd, sa, len, accept)
}
unsafe extern "C" fn getsockname_impl(fd: c_int, sa: *mut u8, len: *mut u32) -> c_int {
    with_sa_out(fd, sa, len, getsockname)
}
unsafe extern "C" fn getpeername_impl(fd: c_int, sa: *mut u8, len: *mut u32) -> c_int {
    with_sa_out(fd, sa, len, getpeername)
}

const L_MSG_NOSIGNAL: c_int = 0x4000;

unsafe extern "C" fn send_impl(fd: c_int, b: *const c_void, n: usize, f: c_int) -> isize {
    send(fd, b, n, msg_d2l(f) | L_MSG_NOSIGNAL)
}
unsafe extern "C" fn recv_impl(fd: c_int, b: *mut c_void, n: usize, f: c_int) -> isize {
    recv(fd, b, n, msg_d2l(f))
}
unsafe extern "C" fn sendto_impl(fd: c_int, b: *const c_void, n: usize, f: c_int, sa: *const u8, len: u32) -> isize {
    let mut a = [0u8; 128];
    let an = sa_d2l(sa, len, &mut a);
    let ap = if an == 0 { std::ptr::null() } else { a.as_ptr() };
    sendto(fd, b, n, msg_d2l(f) | L_MSG_NOSIGNAL, ap, an)
}
unsafe extern "C" fn recvfrom_impl(fd: c_int, b: *mut c_void, n: usize, f: c_int, sa: *mut u8, len: *mut u32) -> isize {
    let mut a = [0u8; 128];
    let mut an = 128u32;
    let rc = recvfrom(fd, b, n, msg_d2l(f), a.as_mut_ptr(), &mut an);
    if rc >= 0 && !sa.is_null() {
        sa_l2d(&a, an, sa, len);
    }
    rc
}

#[repr(C)]
struct DMsghdr {
    name: *mut u8,
    namelen: u32,
    iov: *mut c_void,
    iovlen: c_int,
    control: *mut u8,
    controllen: u32,
    flags: c_int,
}
#[repr(C)]
pub struct LMsghdr {
    name: *mut u8,
    namelen: u32,
    iov: *mut c_void,
    iovlen: usize,
    control: *mut u8,
    controllen: usize,
    flags: c_int,
}

fn cmsg_level_d2l(l: c_int) -> c_int {
    if l == 0xffff { 1 } else { l }
}
fn cmsg_level_l2d(l: c_int) -> c_int {
    if l == 1 { 0xffff } else { l }
}
fn cmsg_type_map(level_l: c_int, ty: c_int, to_linux: bool) -> c_int {
    let pairs: &[(c_int, c_int)] = match level_l {
        1 => &[(1, 1), (2, 29)],              // SCM_RIGHTS, SCM_TIMESTAMP
        0 => &[(26, 8), (7, 8)],              // IP_PKTINFO (IP_RECVDSTADDR best-effort)
        41 => &[(46, 50), (47, 52), (36, 67)], // IPV6_PKTINFO, IPV6_HOPLIMIT, IPV6_TCLASS
        _ => &[],
    };
    pairs
        .iter()
        .find(|p| if to_linux { p.0 == ty } else { p.1 == ty })
        .map(|p| if to_linux { p.1 } else { p.0 })
        .unwrap_or(ty)
}

/// Darwin cmsghdr: {u32 len, i32 level, i32 type} + data aligned to 4.
/// Linux: {u64 len, i32 level, i32 type} + data aligned to 8.
pub unsafe fn cmsgs_d2l(d: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + 12 <= d.len() {
        let len = u32::from_ne_bytes(d[off..off + 4].try_into().unwrap()) as usize;
        if len < 12 || off + len > d.len() {
            break;
        }
        let level = i32::from_ne_bytes(d[off + 4..off + 8].try_into().unwrap());
        let ty = i32::from_ne_bytes(d[off + 8..off + 12].try_into().unwrap());
        let data = &d[off + 12..off + len];
        let ll = cmsg_level_d2l(level);
        out.extend_from_slice(&((16 + data.len()) as u64).to_ne_bytes());
        out.extend_from_slice(&ll.to_ne_bytes());
        out.extend_from_slice(&cmsg_type_map(ll, ty, true).to_ne_bytes());
        out.extend_from_slice(data);
        while out.len() % 8 != 0 {
            out.push(0);
        }
        off += (len + 3) & !3;
    }
    out
}

pub unsafe fn cmsgs_l2d(l: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + 16 <= l.len() {
        let len = u64::from_ne_bytes(l[off..off + 8].try_into().unwrap()) as usize;
        if len < 16 || off + len > l.len() {
            break;
        }
        let level = i32::from_ne_bytes(l[off + 8..off + 12].try_into().unwrap());
        let ty = i32::from_ne_bytes(l[off + 12..off + 16].try_into().unwrap());
        let data = &l[off + 16..off + len];
        out.extend_from_slice(&((12 + data.len()) as u32).to_ne_bytes());
        out.extend_from_slice(&cmsg_level_l2d(level).to_ne_bytes());
        out.extend_from_slice(&cmsg_type_map(level, ty, false).to_ne_bytes());
        out.extend_from_slice(data);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        off += (len + 7) & !7;
    }
    out
}

unsafe extern "C" fn sendmsg_impl(fd: c_int, m: *const DMsghdr, f: c_int) -> isize {
    let Some(m) = m.as_ref() else { return fail(D_EINVAL) as isize };
    let mut a = [0u8; 128];
    let an = sa_d2l(m.name, m.namelen, &mut a);
    let mut ctl = if m.control.is_null() || m.controllen == 0 {
        Vec::new()
    } else {
        cmsgs_d2l(std::slice::from_raw_parts(m.control, m.controllen as usize))
    };
    let lm = LMsghdr {
        name: if an == 0 { std::ptr::null_mut() } else { a.as_mut_ptr() },
        namelen: an,
        iov: m.iov,
        iovlen: m.iovlen.max(0) as usize,
        control: if ctl.is_empty() { std::ptr::null_mut() } else { ctl.as_mut_ptr() },
        controllen: ctl.len(),
        flags: 0,
    };
    sendmsg(fd, &lm, msg_d2l(f) | L_MSG_NOSIGNAL)
}

unsafe extern "C" fn recvmsg_impl(fd: c_int, m: *mut DMsghdr, f: c_int) -> isize {
    let Some(m) = m.as_mut() else { return fail(D_EINVAL) as isize };
    let mut a = [0u8; 128];
    let mut ctl = vec![0u8; (m.controllen as usize) * 2 + 64];
    let mut lm = LMsghdr {
        name: if m.name.is_null() { std::ptr::null_mut() } else { a.as_mut_ptr() },
        namelen: if m.name.is_null() { 0 } else { 128 },
        iov: m.iov,
        iovlen: m.iovlen.max(0) as usize,
        control: if m.control.is_null() { std::ptr::null_mut() } else { ctl.as_mut_ptr() },
        controllen: if m.control.is_null() { 0 } else { ctl.len() },
        flags: 0,
    };
    let rc = recvmsg(fd, &mut lm, msg_d2l(f));
    if rc < 0 {
        return rc;
    }
    if !m.name.is_null() {
        sa_l2d(&a, lm.namelen, m.name, &mut m.namelen);
    }
    let mut dflags = flags_map(tab::MSG, lm.flags as i64, false) as c_int;
    if !m.control.is_null() {
        let d = cmsgs_l2d(&ctl[..lm.controllen]);
        let n = d.len().min(m.controllen as usize);
        std::ptr::copy_nonoverlapping(d.as_ptr(), m.control, n);
        if n < d.len() {
            dflags |= 0x20; // MSG_CTRUNC
        }
        m.controllen = n as u32;
    } else {
        m.controllen = 0;
    }
    m.flags = dflags;
    rc
}

enum Opt {
    Map(c_int, c_int),
    Timeval(c_int, c_int),
    ErrorCode,
    Ioctl(u64),
    Accept,
}

const D_SOL_SOCKET: c_int = 0xffff;

fn sockopt_map(level: c_int, name: c_int) -> Option<Opt> {
    Some(match level {
        D_SOL_SOCKET => match name {
            0x1005 => Opt::Timeval(1, 21),            // SO_SNDTIMEO
            0x1006 => Opt::Timeval(1, 20),            // SO_RCVTIMEO
            0x1007 => Opt::ErrorCode,                 // SO_ERROR
            0x1020 => Opt::Ioctl(0x541b),             // SO_NREAD -> FIONREAD
            0x1024 => Opt::Ioctl(0x5411),             // SO_NWRITE -> SIOCOUTQ
            0x1080 => Opt::Map(1, 13),                // SO_LINGER_SEC -> SO_LINGER
            0x1022 | 0x1023 | 0x1025 | 0x1026 | 0x1082 | 0x1083 | 0x1086 | 0x1116 => Opt::Accept,
            _ => Opt::Map(1, d2l(tab::SO, name as i64)? as c_int),
        },
        6 => match name {
            0x10 => Opt::Map(6, 4),  // TCP_KEEPALIVE -> TCP_KEEPIDLE
            4 => Opt::Map(6, 3),     // TCP_NOPUSH -> TCP_CORK
            1 | 2 => Opt::Map(6, name),
            0x20 | 0x80 | 0x103 | 0x104 => Opt::Accept,
            _ => Opt::Map(6, d2l(tab::TCP, name as i64)? as c_int),
        },
        0 => match name {
            25 | 28 => Opt::Accept, // IP_BOUND_IF, IP_DONTFRAG
            _ => Opt::Map(0, d2l(tab::IP, name as i64)? as c_int),
        },
        41 => match name {
            125 => Opt::Accept, // IPV6_BOUND_IF
            _ => Opt::Map(41, d2l(tab::IPV6, name as i64)? as c_int),
        },
        _ => Opt::Map(level, name),
    })
}

unsafe extern "C" fn setsockopt_impl(fd: c_int, level: c_int, name: c_int, v: *const c_void, len: u32) -> c_int {
    match sockopt_map(level, name) {
        Some(Opt::Map(l, n)) => setsockopt(fd, l, n, v, len),
        Some(Opt::Timeval(l, n)) => {
            if v.is_null() || len < 12 {
                return fail(D_EINVAL);
            }
            let tv = tv_d2l(v as *const u8);
            setsockopt(fd, l, n, tv.as_ptr() as *const c_void, 16)
        }
        Some(Opt::Accept) => 0,
        Some(Opt::ErrorCode) | Some(Opt::Ioctl(_)) => fail(D_ENOPROTOOPT),
        None => 0, // Apple-specific knob without a Linux counterpart: best effort.
    }
}

unsafe extern "C" fn getsockopt_impl(fd: c_int, level: c_int, name: c_int, v: *mut c_void, len: *mut u32) -> c_int {
    if v.is_null() || len.is_null() {
        return fail(D_EINVAL);
    }
    match sockopt_map(level, name) {
        Some(Opt::Map(l, n)) => getsockopt(fd, l, n, v, len),
        Some(Opt::Timeval(l, n)) => {
            let mut tv = [0i64; 2];
            let mut tl = 16u32;
            let rc = getsockopt(fd, l, n, tv.as_mut_ptr() as *mut c_void, &mut tl);
            if rc == 0 && *len >= 16 {
                (v as *mut i64).write_unaligned(tv[0]);
                ((v as *mut u8).add(8) as *mut i64).write_unaligned(tv[1] as i32 as i64);
                *len = 16;
            }
            rc
        }
        Some(Opt::ErrorCode) => {
            let mut e: c_int = 0;
            let mut el = 4u32;
            let rc = getsockopt(fd, 1, 4, &mut e as *mut c_int as *mut c_void, &mut el);
            if rc == 0 && *len >= 4 {
                *(v as *mut c_int) = errno_l2d(e);
                *len = 4;
            }
            rc
        }
        Some(Opt::Ioctl(req)) => {
            let mut n: c_int = 0;
            let rc = ioctl(fd, req, &mut n as *mut c_int as usize);
            if rc == 0 && *len >= 4 {
                *(v as *mut c_int) = n;
                *len = 4;
            }
            rc
        }
        Some(Opt::Accept) => {
            if *len >= 4 {
                *(v as *mut c_int) = if level == D_SOL_SOCKET && name == 0x1022 { 1 } else { 0 };
                *len = 4;
            }
            0
        }
        None => fail(D_ENOPROTOOPT),
    }
}

#[repr(C)]
pub struct LAddrinfo {
    flags: c_int,
    family: c_int,
    socktype: c_int,
    protocol: c_int,
    addrlen: u32,
    addr: *mut u8,
    canonname: *mut c_char,
    next: *mut LAddrinfo,
}
#[repr(C)]
pub struct DAddrinfo {
    flags: c_int,
    family: c_int,
    socktype: c_int,
    protocol: c_int,
    addrlen: u32,
    canonname: *mut c_char,
    addr: *mut u8,
    next: *mut DAddrinfo,
}

fn ai_flags_d2l(d: c_int) -> c_int {
    let mut d = d & !0x1000_0000; // AI_UNUSABLE
    let mut l = 0;
    if d & 0x200 != 0 {
        l |= 8; // AI_V4MAPPED_CFG -> AI_V4MAPPED
        d &= !0x200;
    }
    l | flags_map(tab::AI, d as i64, true) as c_int
}

fn eai_l2d(l: c_int) -> c_int {
    if l == 0 { 0 } else { l2d(tab::EAI, l as i64).unwrap_or(4) as c_int }
}

unsafe extern "C" fn getaddrinfo_impl(
    node: *const c_char,
    service: *const c_char,
    hints: *const DAddrinfo,
    res: *mut *mut DAddrinfo,
) -> c_int {
    if res.is_null() {
        return 3; // EAI_BADFLAGS
    }
    let lh = hints.as_ref().map(|h| LAddrinfo {
        flags: ai_flags_d2l(h.flags),
        family: af_d2l(h.family).unwrap_or(h.family),
        socktype: h.socktype,
        protocol: h.protocol,
        addrlen: 0,
        addr: std::ptr::null_mut(),
        canonname: std::ptr::null_mut(),
        next: std::ptr::null_mut(),
    });
    let mut lres: *mut LAddrinfo = std::ptr::null_mut();
    let rc = getaddrinfo(node, service, lh.as_ref().map_or(std::ptr::null(), |h| h as *const _), &mut lres);
    if rc != 0 {
        return eai_l2d(rc);
    }
    let mut head: *mut DAddrinfo = std::ptr::null_mut();
    let mut tail: *mut *mut DAddrinfo = &mut head;
    let mut cur = lres;
    while !cur.is_null() {
        let c = &*cur;
        let canon = if c.canonname.is_null() { &b""[..] } else { CStr::from_ptr(c.canonname).to_bytes() };
        let block = malloc(48 + 128 + canon.len() + 1) as *mut u8;
        if block.is_null() {
            break;
        }
        std::ptr::write_bytes(block, 0, 48 + 128);
        let node = block as *mut DAddrinfo;
        let sa = block.add(48);
        let mut salen = 128u32;
        if !c.addr.is_null() {
            let l = std::slice::from_raw_parts(c.addr, c.addrlen.min(128) as usize);
            let mut tmp = [0u8; 128];
            tmp[..l.len()].copy_from_slice(l);
            sa_l2d(&tmp, c.addrlen, sa, &mut salen);
        } else {
            salen = 0;
        }
        let canon_p = if c.canonname.is_null() {
            std::ptr::null_mut()
        } else {
            let p = block.add(176);
            std::ptr::copy_nonoverlapping(canon.as_ptr(), p, canon.len());
            *p.add(canon.len()) = 0;
            p as *mut c_char
        };
        *node = DAddrinfo {
            flags: c.flags,
            family: af_l2d(c.family),
            socktype: c.socktype,
            protocol: c.protocol,
            addrlen: salen,
            canonname: canon_p,
            addr: if salen == 0 { std::ptr::null_mut() } else { sa },
            next: std::ptr::null_mut(),
        };
        *tail = node;
        tail = &mut (*node).next;
        cur = c.next;
    }
    freeaddrinfo(lres);
    *res = head;
    0
}

unsafe extern "C" fn freeaddrinfo_impl(mut ai: *mut DAddrinfo) {
    while !ai.is_null() {
        let next = (*ai).next;
        free(ai as *mut c_void);
        ai = next;
    }
}

unsafe extern "C" fn gai_strerror_impl(d: c_int) -> *const c_char {
    gai_strerror(d2l(tab::EAI, d as i64).unwrap_or(-4) as c_int)
}

unsafe extern "C" fn getnameinfo_impl(
    sa: *const u8,
    len: u32,
    host: *mut c_char,
    hl: u32,
    serv: *mut c_char,
    sl: u32,
    flags: c_int,
) -> c_int {
    let mut b = [0u8; 128];
    let n = sa_d2l(sa, len, &mut b);
    let lf = flags_map(tab::NI, (flags & !0x100) as i64, true) as c_int;
    let lb = if n == 0 { std::ptr::null() } else { b.as_ptr() };
    eai_l2d(getnameinfo(lb, n, host, hl, serv, sl, lf))
}

unsafe extern "C" fn inet_pton_impl(af: c_int, src: *const c_char, dst: *mut c_void) -> c_int {
    match af_d2l(af) {
        Some(l) => inet_pton(l, src, dst),
        None => fail(D_EAFNOSUPPORT),
    }
}
unsafe extern "C" fn inet_ntop_impl(af: c_int, src: *const c_void, dst: *mut c_char, size: u32) -> *const c_char {
    match af_d2l(af) {
        Some(l) => inet_ntop(l, src, dst, size),
        None => {
            set_errno(D_EAFNOSUPPORT);
            std::ptr::null()
        }
    }
}

#[repr(C)]
pub struct LIfaddrs {
    next: *mut LIfaddrs,
    name: *mut c_char,
    flags: u32,
    addr: *mut u8,
    netmask: *mut u8,
    dstaddr: *mut u8,
    data: *mut c_void,
}
#[repr(C)]
pub struct DIfaddrs {
    next: *mut DIfaddrs,
    name: *mut c_char,
    flags: u32,
    addr: *mut u8,
    netmask: *mut u8,
    dstaddr: *mut u8,
    data: *mut c_void,
}

unsafe fn sa_copy_l2d(l: *const u8, dst: *mut u8) -> *mut u8 {
    if l.is_null() {
        return std::ptr::null_mut();
    }
    let fam = u16::from_ne_bytes([*l, *l.add(1)]) as c_int;
    let len = match fam {
        2 => 16,
        10 => 28,
        _ => return std::ptr::null_mut(),
    };
    let mut tmp = [0u8; 128];
    std::ptr::copy_nonoverlapping(l, tmp.as_mut_ptr(), len);
    let mut out = 128u32;
    sa_l2d(&tmp, len as u32, dst, &mut out);
    dst
}

unsafe extern "C" fn getifaddrs_impl(res: *mut *mut DIfaddrs) -> c_int {
    if res.is_null() {
        return fail(D_EINVAL);
    }
    let mut l: *mut LIfaddrs = std::ptr::null_mut();
    if getifaddrs(&mut l) != 0 {
        return -1;
    }
    let mut head: *mut DIfaddrs = std::ptr::null_mut();
    let mut tail: *mut *mut DIfaddrs = &mut head;
    let mut cur = l;
    while !cur.is_null() {
        let c = &*cur;
        cur = c.next;
        let fam = if c.addr.is_null() { -1 } else { u16::from_ne_bytes([*c.addr, *c.addr.add(1)]) as c_int };
        if fam != 2 && fam != 10 {
            continue; // AF_PACKET has no AF_LINK equivalent here
        }
        let block = malloc(56 + 64 + 3 * 128) as *mut u8;
        if block.is_null() {
            break;
        }
        std::ptr::write_bytes(block, 0, 56 + 64 + 3 * 128);
        let node = block as *mut DIfaddrs;
        let name = block.add(56);
        if !c.name.is_null() {
            let n = CStr::from_ptr(c.name).to_bytes();
            std::ptr::copy_nonoverlapping(n.as_ptr(), name, n.len().min(63));
        }
        *node = DIfaddrs {
            next: std::ptr::null_mut(),
            name: name as *mut c_char,
            flags: flags_map(tab::IFF, c.flags as i64, false) as u32,
            addr: sa_copy_l2d(c.addr, block.add(120)),
            netmask: sa_copy_l2d(c.netmask, block.add(248)),
            dstaddr: sa_copy_l2d(c.dstaddr, block.add(376)),
            data: std::ptr::null_mut(),
        };
        *tail = node;
        tail = &mut (*node).next;
    }
    freeifaddrs(l);
    *res = head;
    0
}

unsafe extern "C" fn freeifaddrs_impl(mut p: *mut DIfaddrs) {
    while !p.is_null() {
        let next = (*p).next;
        free(p as *mut c_void);
        p = next;
    }
}

/// `connectx(2)`: connect to `sae_dstaddr`, optionally sending initial data.
unsafe extern "C" fn connectx_impl(
    fd: c_int,
    eps: *const u8,
    _assoc: u32,
    _flags: u32,
    iov: *const [usize; 2],
    iovcnt: u32,
    len: *mut usize,
    _connid: *mut u32,
) -> c_int {
    if eps.is_null() {
        return fail(D_EINVAL);
    }
    // sa_endpoints_t: u32 srcif; sockaddr* src; u32 srclen; sockaddr* dst; u32 dstlen
    let dst = *(eps.add(24) as *const *const u8);
    let dstlen = *(eps.add(32) as *const u32);
    let rc = connect_impl(fd, dst, dstlen);
    if rc != 0 {
        return rc;
    }
    let mut sent = 0usize;
    for i in 0..iovcnt as usize {
        let v = *iov.add(i);
        let n = send(fd, v[0] as *const c_void, v[1], L_MSG_NOSIGNAL);
        if n < 0 {
            break;
        }
        sent += n as usize;
    }
    if !len.is_null() {
        *len = sent;
    }
    0
}

// ---------------------------------------------------------------------------
// fenv (Darwin arm64 fenv_t = {u64 fpsr; u64 fpcr})
// ---------------------------------------------------------------------------

static FE_DFL_ENV: [u64; 2] = [0, 0];

unsafe extern "C" fn fegetenv_impl(env: *mut u64) -> c_int {
    let (sr, cr): (u64, u64);
    core::arch::asm!("mrs {0}, fpsr", "mrs {1}, fpcr", out(reg) sr, out(reg) cr);
    *env = sr;
    *env.add(1) = cr;
    0
}
unsafe extern "C" fn fesetenv_impl(env: *const u64) -> c_int {
    let (sr, cr) = if env.is_null() { (0, 0) } else { (*env, *env.add(1)) };
    core::arch::asm!("msr fpsr, {0}", "msr fpcr, {1}", in(reg) sr, in(reg) cr);
    0
}

// ---------------------------------------------------------------------------

macro_rules! f {
    ($e:expr) => {
        Some($e as *const () as usize)
    };
}

extern "C" {
    fn pread(fd: c_int, buf: *mut c_void, n: usize, off: i64) -> isize;
    fn lseek(fd: c_int, off: i64, whence: c_int) -> i64;
}

fn hex16(p: *const u8, n: isize) -> String {
    if p.is_null() || n <= 0 {
        return String::new();
    }
    let b = unsafe { std::slice::from_raw_parts(p, (n as usize).min(16)) };
    b.iter().map(|x| format!("{x:02x}")).collect()
}

unsafe extern "C" fn read_traced(fd: c_int, buf: *mut c_void, n: usize) -> isize {
    let r = read(fd, buf, n);
    eprintln!("[PearRuntime][io] read({fd}, {n:#x}) = {r} [{}]", hex16(buf as *const u8, r));
    r
}
unsafe extern "C" fn pread_traced(fd: c_int, buf: *mut c_void, n: usize, off: i64) -> isize {
    let r = pread(fd, buf, n, off);
    eprintln!("[PearRuntime][io] pread({fd}, {n:#x}, {off:#x}) = {r} [{}]", hex16(buf as *const u8, r));
    r
}
unsafe extern "C" fn lseek_traced(fd: c_int, off: i64, whence: c_int) -> i64 {
    let r = lseek(fd, off, whence);
    eprintln!("[PearRuntime][io] lseek({fd}, {off:#x}, {whence}) = {r:#x}");
    r
}

pub fn symbol(sym: &str) -> Option<usize> {
    if io_trace() {
        match sym {
            "_read" => return f!(read_traced),
            "_pread" => return f!(pread_traced),
            "_lseek" => return f!(lseek_traced),
            _ => {}
        }
    }
    match sym {
        // files
        "_open" | "_open$NOCANCEL" => f!(open_tramp),
        "_openat" | "_openat$NOCANCEL" => f!(openat_tramp),
        "_fcntl" | "_fcntl$NOCANCEL" => f!(fcntl_tramp),
        "_ioctl" => f!(ioctl_tramp),
        "_stat" => f!(stat_impl),
        "_lstat" => f!(lstat_impl),
        "_fstat" => f!(fstat_impl),
        "_fstatat" => f!(fstatat_impl),
        "_fchown" => f!(fchown_impl),
        "_readdir" => f!(readdir_impl),
        "_closedir" => f!(closedir_impl),
        "_statfs" => f!(statfs_impl),
        "_fstatfs" => f!(fstatfs_impl),
        "_statvfs" => f!(statvfs_impl),
        "_fstatvfs" => f!(fstatvfs_impl),
        "_futimes" => f!(futimes_impl),
        "_utimes" => f!(utimes_impl),
        "_select" | "_select$DARWIN_EXTSN" => f!(select_impl),
        "_poll" => f!(poll_impl),
        "_getxattr" => f!(getxattr_impl),
        "_setxattr" => f!(setxattr_impl),
        "_removexattr" => f!(removexattr_impl),
        "_listxattr" => f!(listxattr_impl),
        "_fsetpos" => f!(fsetpos_impl),
        "_fgetpos" => f!(fgetpos_impl),
        "_madvise" => f!(madvise_impl),
        "_posix_memalign" => f!(guest_posix_memalign),
        "_valloc" => f!(guest_valloc),
        "_aligned_alloc" => f!(guest_aligned_alloc),
        "_malloc_good_size" => f!(malloc_good_size_impl),
        "_munmap" => f!(crate::darwin_libc::mach_linux::guest_munmap),
        "_msync" => f!(msync_impl),
        // process / system
        "_uname" => f!(uname_impl),
        "_getuid" | "_geteuid" | "_getgid" | "_getegid" => f!(mobile_id),
        "_getpwuid" => f!(getpwuid_impl),
        "_getpwuid_r" => f!(getpwuid_r_impl),
        "_sysconf" => f!(sysconf_impl),
        "_confstr" => f!(confstr_impl),
        "_getpagesize" => f!(crate::darwin_linux::getpagesize_impl),
        "_clock_gettime" => f!(clock_gettime_impl),
        "_getrlimit" => f!(getrlimit_impl),
        "_setrlimit" => f!(setrlimit_impl),
        "_strerror" => f!(strerror_impl),
        "_strerror_r" => f!(strerror_r_impl),
        "_basename" => f!(basename_impl),
        "_fnmatch" => f!(fnmatch_impl),
        "_syscall" => f!(syscall_tramp),
        "_atexit" => f!(atexit_impl),
        "_pthread_atfork" => f!(zero),
        "_fork" | "_vfork" | "_execl" | "_execv" | "_execve" | "_execvp" | "_posix_spawn" => f!(eperm_minus1),
        "_getcontext" | "_setcontext" | "_swapcontext" => f!(enotsup_minus1),
        "_makecontext" => f!(noop),
        "_tcgetattr" | "_tcsetattr" | "_tcflush" => f!(enotty_minus1),
        // locale / formatted I/O
        "_setlocale" => f!(setlocale_impl),
        "_newlocale" => f!(newlocale_impl),
        "_freelocale" => f!(freelocale_impl),
        "_strtod_l" => f!(strtod_l_impl),
        "_strtof_l" => f!(strtof_l_impl),
        "_strtold_l" => f!(strtold_l_impl),
        "_strtoll_l" => f!(strtoll_l_impl),
        "_strtoull_l" => f!(strtoull_l_impl),
        "_strftime_l" => f!(strftime_l_impl),
        "_mbrtowc_l" => f!(mbrtowc_l_impl),
        "_mbrlen_l" => f!(mbrlen_l_impl),
        "_mbsnrtowcs_l" => f!(mbsnrtowcs_l_impl),
        "_mbsrtowcs_l" => f!(mbsrtowcs_l_impl),
        "_mbtowc_l" => f!(mbtowc_l_impl),
        "_wcrtomb_l" => f!(wcrtomb_l_impl),
        "_wcsnrtombs_l" => f!(wcsnrtombs_l_impl),
        "_asprintf" => f!(asprintf_tramp),
        "_asprintf_l" => f!(asprintf_l_tramp),
        "_snprintf_l" => f!(snprintf_l_tramp),
        "_sscanf_l" => f!(sscanf_l_tramp),
        "_vsscanf" => f!(crate::darwin_varargs::darwin_sscanf_va),
        "_vasprintf" => f!(asprintf_va),
        "___vsprintf_chk" => f!(crate::darwin_varargs::darwin_vsprintf_chk),
        // signals
        "_sigaction" => f!(sigaction_impl),
        "_signal" => f!(signal_impl),
        "_sigprocmask" => f!(sigprocmask_impl),
        "_pthread_sigmask" => f!(pthread_sigmask_impl),
        "_sigaltstack" => f!(sigaltstack_impl),
        "_kill" => f!(kill_impl),
        "_raise" => f!(raise_impl),
        "_pthread_kill" => f!(pthread_kill_impl),
        "__setjmp" => f!(darwin__setjmp),
        "_setjmp" => f!(darwin_setjmp),
        "_sigsetjmp" => f!(darwin_sigsetjmp),
        "__longjmp" => f!(darwin__longjmp),
        "_longjmp" | "_siglongjmp" => f!(darwin_longjmp),
        // pthread
        "_pthread_once" => f!(pthread_once_impl),
        "_pthread_rwlock_init" => f!(rwlock_init),
        "_pthread_rwlock_rdlock" => f!(rwlock_rdlock),
        "_pthread_rwlock_wrlock" => f!(rwlock_wrlock),
        "_pthread_rwlock_tryrdlock" => f!(rwlock_tryrdlock),
        "_pthread_rwlock_trywrlock" => f!(rwlock_trywrlock),
        "_pthread_rwlock_unlock" => f!(rwlock_unlock),
        "_pthread_rwlock_destroy" => f!(rwlock_destroy),
        "_pthread_key_create" => f!(key_create),
        "_pthread_attr_setschedparam" => f!(attr_setschedparam),
        "_pthread_attr_getschedparam" => f!(attr_getschedparam),
        "_pthread_attr_setschedpolicy" => f!(attr_setschedpolicy),
        "_pthread_attr_getschedpolicy" => f!(attr_getschedpolicy),
        "_pthread_attr_setinheritsched" => f!(attr_setinheritsched),
        "_pthread_attr_getinheritsched" => f!(attr_getinheritsched),
        "_pthread_getschedparam" => f!(getschedparam),
        "_pthread_setschedparam" => f!(setschedparam),
        "_sched_get_priority_max" => f!(sched_prio_max),
        "_sched_get_priority_min" => f!(sched_prio_min),
        // sockets
        "_socket" => f!(socket_impl),
        "_socketpair" => f!(socketpair_impl),
        "_bind" => f!(bind_impl),
        "_connect" | "_connect$NOCANCEL" => f!(connect_impl),
        "_connectx" => f!(connectx_impl),
        "_accept" | "_accept$NOCANCEL" => f!(accept_impl),
        "_getsockname" => f!(getsockname_impl),
        "_getpeername" => f!(getpeername_impl),
        "_send" | "_send$NOCANCEL" => f!(send_impl),
        "_recv" | "_recv$NOCANCEL" => f!(recv_impl),
        "_sendto" | "_sendto$NOCANCEL" => f!(sendto_impl),
        "_recvfrom" | "_recvfrom$NOCANCEL" => f!(recvfrom_impl),
        "_sendmsg" | "_sendmsg$NOCANCEL" => f!(sendmsg_impl),
        "_recvmsg" | "_recvmsg$NOCANCEL" => f!(recvmsg_impl),
        "_setsockopt" => f!(setsockopt_impl),
        "_getsockopt" => f!(getsockopt_impl),
        "_getaddrinfo" => f!(getaddrinfo_impl),
        "_freeaddrinfo" => f!(freeaddrinfo_impl),
        "_gai_strerror" => f!(gai_strerror_impl),
        "_getnameinfo" => f!(getnameinfo_impl),
        "_inet_pton" => f!(inet_pton_impl),
        "_inet_ntop" => f!(inet_ntop_impl),
        "_getifaddrs" => f!(getifaddrs_impl),
        "_freeifaddrs" => f!(freeifaddrs_impl),
        // fenv
        "_fegetenv" => f!(fegetenv_impl),
        "_fesetenv" => f!(fesetenv_impl),
        "__FE_DFL_ENV" => Some(&raw const FE_DFL_ENV as usize),
        _ => None,
    }
}

pub extern "C" fn getpagesize_impl() -> c_int {
    crate::VM_PAGE_SIZE_VAL.load(Ordering::Relaxed) as c_int
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_cell_tracks_host_and_guest_writes() {
        unsafe {
            *__errno_location() = 11; // host EAGAIN
            let p = darwin_errno_location();
            assert_eq!(*p, 35);
            *p = 0; // guest: errno = 0
            assert_eq!(*darwin_errno_location(), 0);
            assert_eq!(*__errno_location(), 0, "guest write propagated to host");
            *__errno_location() = 110;
            assert_eq!(*darwin_errno_location(), 60); // ETIMEDOUT
        }
    }

    #[test]
    fn stat_and_statvfs_convert() {
        let mut d = DStat::default();
        let path = c"/";
        unsafe { assert_eq!(stat_impl(path.as_ptr(), &mut d), 0) };
        assert_eq!(d.st_mode & 0o170000, 0o040000, "/ is a directory");
        assert!(d.st_mtimespec[0] > 0);
        let mut f = std::fs::File::create(std::env::temp_dir().join("pear-stat-test")).unwrap();
        use std::io::Write;
        f.write_all(b"12345").unwrap();
        let p = std::ffi::CString::new(std::env::temp_dir().join("pear-stat-test").to_str().unwrap()).unwrap();
        unsafe { assert_eq!(stat_impl(p.as_ptr(), &mut d), 0) };
        assert_eq!(d.st_size, 5);
        assert_eq!(d.st_uid, MOBILE_ID);
        let l = LStatvfs { f_bsize: 4096, f_frsize: 4096, f_blocks: 10_000_000_000, f_bfree: 6_000_000_000, ..Default::default() };
        let v = statvfs_l2d(&l);
        assert_eq!(v.f_frsize as u128 * v.f_blocks as u128, 4096u128 * 10_000_000_000 / 4 * 4);
        assert!(v.f_blocks as u64 <= u32::MAX as u64);
    }

    #[test]
    fn open_translates_flags_and_variadic_mode() {
        let path = std::env::temp_dir().join("pear-open-test");
        let _ = std::fs::remove_file(&path);
        let c = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        unsafe {
            // Darwin O_WRONLY|O_CREAT|O_EXCL
            let fd = open_impl(c.as_ptr(), 1 | 0x200 | 0x800, 0o600);
            assert!(fd >= 0);
            assert_eq!(fcntl_impl(fd, 3, 0) & 3, 1);
            assert_eq!(fcntl_impl(fd, 4, 4 /* O_NONBLOCK */), 0);
            assert_ne!(fcntl_impl(fd, 3, 0) & 4, 0, "F_GETFL reports Darwin O_NONBLOCK");
            close(fd);
            assert!(open_impl(c.as_ptr(), 1 | 0x200 | 0x800, 0o600) < 0);
            assert_eq!(*darwin_errno_location(), 17); // EEXIST
        }
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        use std::os::unix::fs::PermissionsExt;
    }

    #[test]
    fn setjmp_longjmp_round_trip() {
        static mut ENV: [u64; 25] = [0; 25];
        static mut HITS: u32 = 0;
        #[inline(never)]
        unsafe fn jump(v: c_int) {
            darwin_longjmp(&raw const ENV as *const u64, v);
        }
        unsafe {
            let r = darwin_sigsetjmp(&raw mut ENV as *mut u64, 1);
            HITS += 1;
            if r == 0 {
                jump(0); // val 0 must arrive as 1
            }
            assert_eq!(r, 1);
            assert_eq!(HITS, 2);
        }
    }

    #[test]
    fn pthread_once_with_darwin_initializer() {
        static mut ONCE: [u64; 2] = [0x30B1BCBA, 0];
        static COUNT: AtomicI32 = AtomicI32::new(0);
        extern "C" fn init() {
            COUNT.fetch_add(1, Ordering::SeqCst);
        }
        let hs: Vec<_> = (0..4)
            .map(|_| std::thread::spawn(|| unsafe { pthread_once_impl(&raw mut ONCE as *mut u64, init) }))
            .collect();
        for h in hs {
            assert_eq!(h.join().unwrap(), 0);
        }
        assert_eq!(COUNT.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn static_rwlock_initializer_works() {
        let mut l = [0u64; 25];
        l[0] = D_RWLOCK_SIG;
        let p = l.as_mut_ptr() as *mut c_void;
        unsafe {
            assert_eq!(rwlock_rdlock(p), 0);
            assert_eq!(rwlock_unlock(p), 0);
            assert_eq!(rwlock_wrlock(p), 0);
            assert_eq!(rwlock_trywrlock(p), 16); // EBUSY
            assert_eq!(rwlock_unlock(p), 0);
        }
    }

    #[test]
    fn signals_map_masks_and_deliver_with_context() {
        static GOT: AtomicI32 = AtomicI32::new(0);
        extern "C" fn h(sig: c_int, info: *mut u8, uc: *mut u8) {
            unsafe {
                let signo = *(info as *const i32);
                let mc = *(uc.add(48) as *const *const u8);
                let pc = *(mc.add(272) as *const u64);
                GOT.store(if signo == sig && pc != 0 { sig } else { -1 }, Ordering::SeqCst);
            }
        }
        unsafe {
            let act = DSigaction { handler: h as *const () as usize, mask: 0, flags: D_SA_SIGINFO };
            assert_eq!(sigaction_impl(30, &act, std::ptr::null_mut()), 0); // Darwin SIGUSR1
            let mut old = DSigaction { handler: 0, mask: 0, flags: 0 };
            assert_eq!(sigaction_impl(30, std::ptr::null(), &mut old), 0);
            assert_eq!(old.handler, h as *const () as usize);
            assert_eq!(old.flags & D_SA_SIGINFO, D_SA_SIGINFO);
            assert_eq!(raise_impl(30), 0);
            assert_eq!(GOT.load(Ordering::SeqCst), 30);
            // Block Darwin SIGUSR2 (31) and read it back.
            let set = 1u32 << 30;
            let mut prev = 0u32;
            assert_eq!(sigprocmask_impl(1, &set, &mut prev), 0);
            let mut now = 0u32;
            assert_eq!(sigprocmask_impl(1, std::ptr::null(), &mut now), 0);
            assert_ne!(now & set, 0);
            sigprocmask_impl(3, &prev, std::ptr::null_mut());
        }
    }

    #[test]
    fn sockaddr_and_addrinfo_round_trip() {
        unsafe {
            // Darwin sockaddr_in6 for ::1 port 80
            let mut d = [0u8; 28];
            d[0] = 28;
            d[1] = D_AF_INET6;
            d[2..4].copy_from_slice(&80u16.to_be_bytes());
            d[23] = 1;
            let mut l = [0u8; 128];
            assert_eq!(sa_d2l(d.as_ptr(), 28, &mut l), 28);
            assert_eq!(u16::from_ne_bytes([l[0], l[1]]), L_AF_INET6);
            let mut back = [0u8; 28];
            let mut bl = 28u32;
            sa_l2d(&l, 28, back.as_mut_ptr(), &mut bl);
            assert_eq!(back, d);

            let hints = DAddrinfo {
                flags: 4, // AI_NUMERICHOST
                family: 2,
                socktype: 1,
                protocol: 0,
                addrlen: 0,
                canonname: std::ptr::null_mut(),
                addr: std::ptr::null_mut(),
                next: std::ptr::null_mut(),
            };
            let mut res: *mut DAddrinfo = std::ptr::null_mut();
            assert_eq!(getaddrinfo_impl(c"127.0.0.1".as_ptr(), c"8080".as_ptr(), &hints, &mut res), 0);
            let r = &*res;
            assert_eq!(r.family, 2);
            assert_eq!(*r.addr, 16); // sa_len
            assert_eq!(*r.addr.add(1), 2);
            assert_eq!(u16::from_be_bytes([*r.addr.add(2), *r.addr.add(3)]), 8080);
            freeaddrinfo_impl(res);
            assert_eq!(getaddrinfo_impl(c"not a host!!".as_ptr(), std::ptr::null(), &hints, &mut res), 8); // EAI_NONAME
        }
    }

    #[test]
    fn cmsg_translation_round_trips() {
        unsafe {
            // Darwin SCM_RIGHTS with one fd
            let mut d = Vec::new();
            d.extend_from_slice(&16u32.to_ne_bytes());
            d.extend_from_slice(&0xffffi32.to_ne_bytes());
            d.extend_from_slice(&1i32.to_ne_bytes());
            d.extend_from_slice(&7i32.to_ne_bytes());
            let l = cmsgs_d2l(&d);
            assert_eq!(u64::from_ne_bytes(l[0..8].try_into().unwrap()), 20);
            assert_eq!(i32::from_ne_bytes(l[8..12].try_into().unwrap()), 1);
            assert_eq!(cmsgs_l2d(&l), d);
        }
    }

    #[test]
    fn madvise_dontneed_keeps_contents() {
        extern "C" {
            fn mmap(a: *mut c_void, l: usize, p: c_int, f: c_int, fd: c_int, o: i64) -> *mut c_void;
            fn munmap(a: *mut c_void, l: usize) -> c_int;
        }
        unsafe {
            let p = mmap(std::ptr::null_mut(), 4096, 3, 0x22, -1, 0) as *mut u8;
            *p = 0x5a;
            assert_eq!(madvise_impl(p as *mut c_void, 4096, 4), 0); // Darwin MADV_DONTNEED
            assert_eq!(*p, 0x5a, "Darwin MADV_DONTNEED must not discard data");
            munmap(p as *mut c_void, 4096);
        }
    }

    #[test]
    fn misc_libc_shims() {
        unsafe {
            assert_eq!(CStr::from_ptr(basename_impl(c"/a/b/".as_ptr())).to_bytes(), b"b");
            assert_eq!(CStr::from_ptr(basename_impl(c"/".as_ptr())).to_bytes(), b"/");
            assert_eq!(CStr::from_ptr(basename_impl(c"".as_ptr())).to_bytes(), b".");
            let mut u = [0u8; 1280];
            assert_eq!(uname_impl(u.as_mut_ptr()), 0);
            assert_eq!(&u[..6], b"Darwin");
            assert!(u[1024] != 0, "machine filled");
            assert_eq!(sysconf_impl(3), sysconf(2)); // _SC_CLK_TCK
            let mut ts = [0i64; 2];
            assert_eq!(clock_gettime_impl(6, &mut ts), 0); // Darwin CLOCK_MONOTONIC
            let mut rl = [0u64; 2];
            assert_eq!(getrlimit_impl(8, &mut rl), 0); // RLIMIT_NOFILE
            assert!(rl[0] > 0);
            let v = strtod_l_impl(c"2.5".as_ptr(), std::ptr::null_mut(), std::ptr::null_mut());
            assert_eq!(v, 2.5);
            let mut buf = [0 as c_char; 64];
            assert!(confstr_impl(65537, buf.as_mut_ptr(), 64) > 1);
            assert_eq!(fnmatch_impl(c"*.txt".as_ptr(), c"a.txt".as_ptr(), 0), 0);
            let pw = &*getpwuid_impl(0);
            assert_eq!(CStr::from_ptr(pw.pw_name).to_bytes(), b"mobile");
            assert_eq!(pw.pw_uid, 501);
            let mut env = [0u64; 2];
            assert_eq!(fegetenv_impl(env.as_mut_ptr()), 0);
            assert_eq!(fesetenv_impl(env.as_ptr()), 0);
        }
    }
}
