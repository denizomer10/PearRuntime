# Changelog

## Unreleased

- Linux ARM64: a libSystem portability layer in `pear-runtime` replaces the
  host-libc fallthrough that only matched on macOS. Darwin-only APIs (Mach
  thread suspension and semaphores, VM regions, OSAtomic, getsectiondata,
  dyld image callbacks, strhash, unw_*, CommonCrypto) are emulated, and glibc
  calls with a different ABI are translated (errno, stack-passed variadics,
  stat/dirent/statfs, sigaction contexts, jmp_buf, pthread_once/rwlock
  initializers, sockets, locales, sysconf/rlimit, MADV_DONTNEED, malloc size
  classes). Genshin Impact reports 0 missing symbols on Linux and boots to the
  Unity engine with Metal rendering. `--list-host-passthrough`,
  `PEAR_CALL_TRACE` and related knobs help find the remaining differences.
- Security: `SecKey` performs real RSA (PKCS#1/SPKI/PKCS#8 keys, PKCS#1 v1.5
  and OAEP encryption, PKCS#1 v1.5 signatures) instead of copying data and
  accepting every signature. Genshin's 4204 after dispatch is the server
  returning `retcode = -1` for client 7.2.0, not a runtime fault
  (`PEAR_NET_DUMP_DIR`, `PEAR_SEC_TRACE`).
- Linux: string-carrying libc++ entry points use Apple's alternate
  `std::string` layout (`libcxx_abi.rs`); Genshin Impact now reaches its
  title screen and dispatch request on Linux. Texture uploads size
  block-compressed sources exactly (no over-read) and skip formats without
  a CPU decoder; lock ownership no longer uses `std::thread::current()`.
- `pthread_cond_timedwait` returns Darwin `ETIMEDOUT` (60), detached guest
  threads are created detached on macOS, and `memcpy` tolerates overlap as
  Apple's does.

- The Mac Catalyst runtime is Rust end to end (`rust/crates/pear-catalyst`):
  the remaining Objective-C++ modules (core bootstrap and logging, keymapper,
  GameController bridge, virtual gamepad, touch synthesis, consent and cloud
  compatibility, and the whole ANGLE/EAGL/GLKit graphics-gl stack) were
  ported with log and hook parity against the Objective-C++ build.
- `libPearOpenGLES.dylib` is a Rust bridge (`rust/crates/pear-opengles`): one
  register-preserving trampoline per GLES prototype in ANGLE's headers,
  replacing the generator that needed an unpinned Khronos registry.
  `libcxxcompat.dylib` is Rust as well.
- Build: the runtime build fails on unresolved flat-namespace imports (one
  such import made dyld drop every interpose tuple), links IOKit explicitly,
  and supports Rust 1.99 (stable C variadics).
- ANGLE tests link the built runtime (`PEAR_RUNTIME_BUILD`); exclusivity is
  checked on what the client resolves, since macOS 27's iOSSupport UIKit maps
  the system OpenGLES image itself.

## 0.8.0

- PearRuntime is now its own repository, split from PearSilicon's `runtime/`
  folder with its history.
- Modules: sources are grouped into `core`, `input`, `graphics`, `device`,
  `storage` and `services`. Modules can be switched off at launch with
  `PEAR_RUNTIME_DISABLE` / `PEAR_RUNTIME_ONLY`.
- Apple silicon: optimized build (`-O2 -mcpu=apple-m1`, previously unoptimized),
  parallel per-module compilation, dead-strip.
- Controllers: removed the 3-second re-post of controller connects that put the pad
  into a second player slot in Unreal/Unity games (GTA: Vice City Definitive
  Edition, Genshin Impact). Missed connects are delivered only to late
  observers. Pad-to-touch translation stops once a game drives
  controllers itself. Game pad handlers are kept per controller.
- Controller queries no longer block the main thread for 1.2 s each time the list is empty.
