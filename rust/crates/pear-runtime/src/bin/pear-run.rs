//! Clean-room: standalone `pearruntime` / `pear-run` CLI runner for loading
//! and booting 32-bit & 64-bit iOS Mach-O binaries or `.app` bundles on
//! `pear-runtime` (macOS & Linux, ARM64 native or x86_64 via `PearLegacyJIT`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

fn resolve_executable(input: &str) -> PathBuf {
    let p = Path::new(input);
    if p.is_dir() && input.ends_with(".app") {
        // Try matching bundle stem (e.g., MyGame.app -> MyGame).
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            let candidate = p.join(stem);
            if candidate.is_file() {
                return candidate;
            }
        }
        // Fallback: first non-hidden Mach-O file in `.app` root.
        if let Ok(entries) = fs::read_dir(p) {
            for ent in entries.flatten() {
                let ep = ent.path();
                let name = ent.file_name();
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
                if ep.is_file() && ep.extension().is_none() {
                    if let Ok(head) = fs::read(&ep).map(|b| b.into_iter().take(4).collect::<Vec<u8>>()) {
                        if head.len() == 4 && pear_macho::detect_guest_arch(&[head[0], head[1], head[2], head[3], 0, 0, 0, 0]).is_some()
                            || head == [0xCF, 0xFA, 0xED, 0xFE]
                            || head == [0xCE, 0xFA, 0xED, 0xFE]
                            || head == [0xCA, 0xFE, 0xBA, 0xBE]
                        {
                            return ep;
                        }
                    }
                }
            }
        }
    }
    p.to_path_buf()
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| a == "-h" || a == "--help") {
        eprintln!("Usage: pearruntime <macho-binary-or-.app> [--plan] [--inspect-only] [--check-load] [--list-missing] [--list-missing-summary] [--list-host-passthrough] [--window-test]");
        process::exit(if args.is_empty() { 2 } else { 0 });
    }
    if args.iter().any(|a| a == "--window-test") {
        pear_runtime::init();
        let host = pear_runtime::pear_host::host();
        host.initialize();
        let win = host.create_window(
            pear_runtime::pear_host::GuestObject(std::ptr::null_mut()),
            pear_runtime::pear_host::Rect { x: 80.0, y: 60.0, width: 960.0, height: 600.0 },
        );
        let layer = pear_runtime::pear_host::LayerRef(0x1234 as *mut std::ffi::c_void);
        host.set_root_layer(win, layer);
        host.show_window(win, true);
        let surf_info = host.surface(layer);
        println!("pearruntime: opened host window (DISPLAY={:?})", env::var("DISPLAY").ok());
        host.run(Box::new(move || {
            if let Some(info) = surf_info {
                if let pear_runtime::pear_host::NativeSurface::Xlib { display, window } = info.surface {
                    let w = info.pixels.width as i32;
                    let h = info.pixels.height as i32;
                    let dpy = display as usize;
                    std::thread::spawn(move || {
                        if let Some(egl) = pear_runtime::egl_bridge::EglSurfaceCtx::create_from_x11(dpy as *mut std::ffi::c_void, window) {
                            let start = std::time::Instant::now();
                            loop {
                                let t = start.elapsed().as_secs_f32();
                                egl.render_demo_frame(w, h, t);
                                std::thread::sleep(std::time::Duration::from_millis(16));
                            }
                        }
                    });
                }
            }
        }));
        return;
    }
    let exe_path = resolve_executable(&args[0]);
    let raw_p = Path::new(&args[0]);
    if raw_p.is_dir() && args[0].ends_with(".app") {
        let abs = fs::canonicalize(raw_p).unwrap_or_else(|_| raw_p.to_path_buf());
        env::set_var("PEAR_BUNDLE_PATH", abs);
    }
    let plan_only = args.iter().any(|a| a == "--plan");
    let inspect_only = args.iter().any(|a| a == "--inspect-only");
    let check_load = args.iter().any(|a| a == "--check-load");
    let list_missing = args.iter().any(|a| a == "--list-missing");
    let list_missing_summary = args.iter().any(|a| a == "--list-missing-summary");
    let list_passthrough = args.iter().any(|a| a == "--list-host-passthrough");

    let bytes = match fs::read(&exe_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("pearruntime: failed to read {}: {e}", exe_path.display());
            process::exit(1);
        }
    };

    let plan = pear_runtime::plan_execution(&bytes);
    if plan_only {
        match plan {
            Some(p) => {
                println!("ExecutionPlan: {}", p.summary());
                return;
            }
            None => {
                eprintln!("pearruntime: unsupported binary format in {}", exe_path.display());
                process::exit(1);
            }
        }
    }

    if inspect_only {
        if let Some(ref p) = plan {
            println!("ExecutionPlan: {}", p.summary());
        }
        match pear_macho::MachO::parse(&bytes) {
            Ok(m) => {
                println!(
                    "Mach-O: segments={} dylibs={} rpaths={:?} exports={}",
                    m.segments.len(),
                    m.dylibs.len(),
                    m.rpaths,
                    m.exports().map(|v| v.len()).unwrap_or(0),
                );
                return;
            }
            Err(e) => {
                eprintln!("pearruntime: Mach-O parse failed: {e:?}");
                process::exit(1);
            }
        }
    }

    // The whole executable can be hundreds of MB (GenshinImpact: 378 MB);
    // pear-dyld re-reads it, so release this copy before loading.
    drop(bytes);

    if let Some(ref p) = plan {
        if p.api_tier == pear_runtime::pear_jit::ApiTier::Ios32 {
            pear_runtime::api32::init(p);
            println!(
                "pearruntime: 32-bit iOS mode active ({}) -> handoff to PearLegacyEngine + PearLegacyJIT",
                p.summary()
            );
            if args.iter().any(|a| a == "--check-load" || a == "--list-missing") {
                return;
            }
            let legacy_bin = env::var("PEAR_LEGACY_ENGINE_BIN")
                .ok()
                .map(PathBuf::from)
                .filter(|b| b.is_file())
                .or_else(|| {
                    let exe_dir = env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf()));
                    let mut candidates: Vec<PathBuf> = Vec::new();
                    if let Some(dir) = exe_dir {
                        candidates.push(dir.join("touchHLE"));
                        candidates.push(dir.join("pear-legacy-engine"));
                    }
                    candidates.extend([
                        PathBuf::from("/tmp/pear-legacy-target/release/touchHLE"),
                        PathBuf::from("/tmp/pear-legacy-target/debug/touchHLE"),
                        PathBuf::from("/work/third_party/legacy-engine/target/release/touchHLE"),
                        PathBuf::from("/work/third_party/legacy-engine/target/debug/touchHLE"),
                        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../third_party/legacy-engine/target/release/touchHLE")),
                        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../../third_party/legacy-engine/target/debug/touchHLE")),
                    ]);
                    candidates.into_iter().find(|c| c.is_file())
                });
            let Some(bin) = legacy_bin else {
                eprintln!(
                    "pearruntime: PearLegacyEngine binary not found. Set PEAR_LEGACY_ENGINE_BIN or build third_party/legacy-engine."
                );
                process::exit(1);
            };
            let mut cmd = process::Command::new(&bin);
            #[cfg(target_os = "linux")]
            if env::var_os("ALSOFT_DRIVERS").is_none() && !Path::new("/dev/snd").exists() {
                cmd.env("ALSOFT_DRIVERS", "null");
            }
            if env::var_os("PEAR_LEGACY_RESOURCES_DIR").is_none() {
                for res_dir in [
                    PathBuf::from("/work/third_party/legacy-engine"),
                    PathBuf::from(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../../third_party/legacy-engine"
                    )),
                ] {
                    if res_dir.join("touchHLE_fonts").is_dir() {
                        cmd.env("PEAR_LEGACY_RESOURCES_DIR", &res_dir);
                        break;
                    }
                }
            }
            let target_arg = fs::canonicalize(&args[0]).unwrap_or_else(|_| PathBuf::from(&args[0]));
            cmd.arg(target_arg);
            for extra in args.iter().skip(1) {
                if !matches!(extra.as_str(), "--plan" | "--inspect-only" | "--check-load" | "--list-missing" | "--list-missing-summary" | "--list-host-passthrough" | "--window-test") {
                    cmd.arg(extra);
                }
            }
            match cmd.status() {
                Ok(st) => process::exit(st.code().unwrap_or(1)),
                Err(e) => {
                    eprintln!("pearruntime: failed to launch PearLegacyEngine ({}): {e}", bin.display());
                    process::exit(1);
                }
            }
        }
    }

    let opts = pear_dyld::Options {
        allow_missing: true,
    };
    if check_load || list_missing || list_missing_summary || list_passthrough {
        pear_runtime::init();
        if list_passthrough {
            pear_runtime::set_host_passthrough_trace(true);
        }
        let missing = std::sync::Mutex::new(std::collections::BTreeSet::<String>::new());
        let resolver = |lib: Option<&str>, sym: &str| {
            let r = pear_runtime::resolve_symbol(lib, sym);
            if r.is_none() && (list_missing || list_missing_summary) {
                missing.lock().unwrap().insert(format!("{} :: {}", lib.unwrap_or("<self>"), sym));
            }
            r
        };
        match pear_dyld::load_bundle(&exe_path, &resolver, opts) {
            Ok(set) => {
                let mut total_classes = 0usize;
                let mut total_categories = 0usize;
                let mut total_selectors = 0usize;
                let mut total_unrealized = Vec::new();
                for &idx in &set.init_order {
                    let report = unsafe { pear_libobjc::register_image(&set.images[idx]) };
                    total_classes += report.classes;
                    total_categories += report.categories;
                    total_selectors += report.selectors;
                    total_unrealized.extend(report.unrealized);
                }
                let loaded_names: Vec<String> = set
                    .images
                    .iter()
                    .map(|img| {
                        img.path
                            .as_deref()
                            .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
                            .unwrap_or("<image>")
                            .to_string()
                    })
                    .collect();
                println!(
                    "pearruntime --check-load: {} images={} ({:?}) classes={} unrealized={} categories={} selectors={}",
                    exe_path.display(),
                    set.image_count(),
                    loaded_names,
                    total_classes,
                    total_unrealized.len(),
                    total_categories,
                    total_selectors,
                );
                if !total_unrealized.is_empty() {
                    println!("unrealized: {:?}", total_unrealized);
                }
                if list_missing || list_missing_summary {
                    let truly_missing: std::collections::HashSet<&str> = set
                        .images
                        .iter()
                        .flat_map(|img| img.missing.iter().map(String::as_str))
                        .collect();
                    let m = missing.lock().unwrap();
                    let filtered: Vec<&String> = m
                        .iter()
                        .filter(|entry| {
                            let mut parts = entry.splitn(2, " :: ");
                            let lib = parts.next().unwrap_or("");
                            let sym = parts.next().unwrap_or("");
                            lib != "<self>" || truly_missing.contains(sym)
                        })
                        .collect();
                    println!("missing symbols ({}):", filtered.len());
                    if list_missing_summary {
                        let mut by_lib: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
                        for entry in &filtered {
                            let lib = entry.split(" :: ").next().unwrap_or(entry.as_str());
                            let base = lib.rsplit('/').next().unwrap_or(lib);
                            *by_lib.entry(base).or_default() += 1;
                        }
                        let mut ranked: Vec<(&str, usize)> = by_lib.into_iter().collect();
                        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
                        for (base, cnt) in ranked.iter().take(25) {
                            println!("  {cnt:4}  {base}");
                        }
                    }
                    if list_missing {
                        for entry in filtered.iter().take(60) {
                            println!("  {entry}");
                        }
                    }
                }
                if list_passthrough {
                    pear_runtime::set_host_passthrough_trace(false);
                    let pt = pear_runtime::host_passthrough_symbols();
                    let unresolved = pt.iter().filter(|(_, ok)| !ok).count();
                    println!("host libc passthrough ({}; unresolved on this host: {unresolved}):", pt.len());
                    for (sym, ok) in &pt {
                        println!("  {} {sym}", if *ok { "ok " } else { "MISSING" });
                    }
                    let risks = pear_runtime::libcxx_abi_risks();
                    println!("libc++ string-ABI risks ({}):", risks.len());
                    for r in &risks {
                        println!("  {r}");
                    }
                }
                return;
            }
            Err(e) => {
                eprintln!("pearruntime: load failed: {e:?}");
                process::exit(1);
            }
        }
    }

    if env::var("PEAR_STRICT_SELECTORS").as_deref() != Ok("1") {
        pear_runtime::pear_libobjc::message::set_soft_unrecognized(true);
    }
    pear_runtime::install_crash_diagnostics();
    eprintln!("[pearruntime] loading & running initializers for {}...", exe_path.display());
    match pear_runtime::load_bundle_and_boot(&exe_path, opts) {
        Ok((set, report)) => {
            if let Some(ref p) = plan {
                println!("pearruntime: {}", p.summary());
            }
            println!(
                "pearruntime: booted {} (images={} classes={} categories={} selectors={})",
                exe_path.display(),
                set.image_count(),
                report.classes,
                report.categories,
                report.selectors,
            );
            let main_img = set.main_image();
            if let Some(entry) = main_img.symbol("_main").or_else(|| main_img.entry()) {
                eprintln!("[pearruntime] entering guest _main at {:#x}...", entry as usize);
                // PEAR_DEBUG_DUMP=<unslid main-image vmaddr, hex>: once the pointer stored there
                // becomes non-NULL, dump the 256 bytes it points to (and, with PEAR_ALLOC_SITES=1,
                // the guest call stacks that malloc'ed that block).
                if let Ok(v) = env::var("PEAR_DEBUG_DUMP") {
                    let vm = u64::from_str_radix(v.trim_start_matches("0x"), 16).unwrap_or(0);
                    let slot = (vm as i64 + main_img.slide() as i64) as usize;
                    std::thread::spawn(move || loop {
                        let p = unsafe { std::ptr::read_volatile(slot as *const usize) };
                        if p != 0 {
                            let snap = |tag: &str| {
                                let b = unsafe { std::slice::from_raw_parts(p as *const u8, 256) };
                                let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
                                eprintln!("[pearruntime] DEBUG_DUMP {tag} {p:#x} {h}");
                            };
                            snap("t0");
                            for (seq, frames) in pear_runtime::darwin_libc::calltrace::alloc_history(p as u64) {
                                let fs: Vec<String> = frames.iter().map(|f| pear_runtime::describe_guest_addr(*f as usize)).collect();
                                eprintln!("[pearruntime] DEBUG_DUMP alloc-site #{seq} {}", fs.join(" <- "));
                            }
                            std::thread::sleep(std::time::Duration::from_millis(200));
                            snap("t1");
                            break;
                        }
                        std::hint::spin_loop();
                    });
                }
                let main_fn: extern "C" fn(i32, *const *const std::os::raw::c_char) -> i32 =
                    unsafe { std::mem::transmute(entry) };
                let arg0 = std::ffi::CString::new(exe_path.to_string_lossy().as_bytes())
                    .unwrap_or_default();
                let argv = [arg0.as_ptr(), std::ptr::null()];
                let rc = main_fn(1, argv.as_ptr());
                process::exit(rc);
            }
        }
        Err(e) => {
            eprintln!("pearruntime: load_bundle_and_boot failed: {e:?}");
            process::exit(1);
        }
    }
}
