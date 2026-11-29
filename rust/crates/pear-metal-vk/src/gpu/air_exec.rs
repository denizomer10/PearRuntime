//! Executes Metal draws with translated AIR shaders on Vulkan.
//!
//! Draw calls are recorded per render encoder (resources are captured at draw
//! time; buffer *contents* are read when the encoder ends, matching Metal,
//! where the GPU reads buffers after commit). At `endEncoding` the draws run
//! as one Vulkan render pass:
//! * colour targets live on the GPU in their real formats (HDR included) and
//!   are copied back into the texture's CPU bytes (8-bit, the CPU
//!   representation) so presentation, blits and `getBytes` keep working;
//! * depth/stencil attachments are GPU-only;
//! * sampled textures come from the GPU copy of a render target when it is
//!   current, otherwise from an upload of the CPU bytes (cached by version).

use super::*;
use crate::air::{Resource, TexKind, Translated};
use crate::objc_metal::{self as om, DepthStencilInfo, MTLViewport, PassInfo, PipelineStateInfo, SamplerInfo, TexSnap};
use std::collections::HashSet;

const IMG_USAGE_DEPTH_STENCIL: u32 = 0x20;
const LAYOUT_DEPTH_ATTACHMENT: u32 = 3;
const ASPECT_DEPTH: u32 = 0x2;
const ASPECT_STENCIL: u32 = 0x4;
const FMT_D16: u32 = 124;
const FMT_D32: u32 = 126;
const FMT_D32S8: u32 = 130;
const FMT_R8G8B8A8_SRGB: u32 = 43;
const FMT_B8G8R8A8_SRGB: u32 = 50;
const FMT_R16G16B16A16_SFLOAT: u32 = 97;
const BUF_USAGE_STORAGE: u32 = 0x20;
const BUF_USAGE_INDEX: u32 = 0x40;
const ST_PIPELINE_DEPTH_STENCIL: u32 = 25;
const ACCESS_ALL: u32 = 0x8000 | 0x10000; // MEMORY_READ | MEMORY_WRITE
const STAGE_ALL: u32 = 0x10000; // ALL_COMMANDS
const SLOT_ALIGN: usize = 256;
const MAX_BUFFER_COPY: usize = 64 << 20;
/// Storage (constant/argument) buffers are copied from their bound offset
/// up to this size; vertex/index buffers are copied whole, once per pass.
const MAX_STORAGE_COPY: usize = 256 << 10;

#[repr(C)]
struct DescriptorBufferInfo {
    buffer: Handle,
    offset: u64,
    range: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct StencilOpState {
    fail_op: u32,
    pass_op: u32,
    depth_fail_op: u32,
    compare_op: u32,
    compare_mask: u32,
    write_mask: u32,
    reference: u32,
}

#[repr(C)]
struct PipelineDepthStencilStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    depth_test_enable: u32,
    depth_write_enable: u32,
    depth_compare_op: u32,
    depth_bounds_test_enable: u32,
    stencil_test_enable: u32,
    front: StencilOpState,
    back: StencilOpState,
    min_depth_bounds: f32,
    max_depth_bounds: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct ClearValue {
    v: [u32; 4],
}

// ---------------------------------------------------------------------------
// Format tables (Metal → Vulkan).
// ---------------------------------------------------------------------------

/// Vulkan format of a render target texture (its real format).
fn color_target_format(pf: usize) -> u32 {
    match pf {
        10 => 9,
        11 => 15,
        12 => 10,
        13 => 13,
        14 => 14,
        20 => 70,
        22 => 71,
        23 => 74,
        24 => 75,
        25 => 76,
        30 => 16,
        31 => 22,
        32 => 17,
        33 => 20,
        34 => 21,
        53 => 98,
        54 => 99,
        55 => 100,
        60 => 77,
        62 => 78,
        63 => 81,
        64 => 82,
        65 => 83,
        70 => FMT_R8G8B8A8_UNORM,
        71 => FMT_R8G8B8A8_SRGB,
        72 => 38,
        73 => 41,
        74 => 42,
        80 => FMT_B8G8R8A8_UNORM,
        81 => FMT_B8G8R8A8_SRGB,
        90 => 64,
        92 => 122,
        93 => 123,
        94 => 58,
        103 => 101,
        104 => 102,
        105 => 103,
        110 => 91,
        112 => 92,
        113 => 95,
        114 => 96,
        115 => FMT_R16G16B16A16_SFLOAT,
        123 => 107,
        124 => 108,
        125 => 109,
        _ => FMT_R8G8B8A8_UNORM,
    }
}

fn depth_format(pf: usize) -> u32 {
    match pf {
        250 => FMT_D16,
        252 => FMT_D32,
        _ => FMT_D32S8, // 253 Stencil8, 255 Depth24Stencil8, 260 Depth32Float_Stencil8
    }
}

fn is_depth_pf(pf: usize) -> bool {
    matches!(pf, 250 | 252 | 253 | 255 | 260)
}

/// Format of the CPU representation (4 bytes per texel).
fn cpu_texture_format(pf: usize) -> u32 {
    match pf {
        80 => FMT_B8G8R8A8_UNORM,
        81 => FMT_B8G8R8A8_SRGB,
        71 | 11 | 186..=200 => FMT_R8G8B8A8_SRGB,
        _ => FMT_R8G8B8A8_UNORM,
    }
}

/// Metal vertex format → Vulkan format.
fn vertex_format(f: usize) -> u32 {
    match f {
        1 => 20,
        2 => 27,
        3 => 41,
        4 => 21,
        5 => 28,
        6 => 42,
        7 => 16,
        8 => 23,
        9 => 37,
        10 => 17,
        11 => 24,
        12 => 38,
        13 => 81,
        14 => 88,
        15 => 95,
        16 => 82,
        17 => 89,
        18 => 96,
        19 => 77,
        20 => 84,
        21 => 91,
        22 => 78,
        23 => 85,
        24 => 92,
        25 => 83,
        26 => 90,
        27 => 97,
        28 => 100,
        29 => 103,
        30 => 106,
        31 => 109,
        32 => 99,
        33 => 102,
        34 => 105,
        35 => 108,
        36 => 98,
        37 => 101,
        38 => 104,
        39 => 107,
        40 => 65,
        41 => 64,
        42 => FMT_B8G8R8A8_UNORM,
        45 => 13,
        46 => 14,
        47 => 9,
        48 => 10,
        49 => 74,
        50 => 75,
        51 => 70,
        52 => 71,
        53 => 76,
        _ => 109,
    }
}

fn blend_factor(f: usize) -> u32 {
    match f {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 6,
        5 => 7,
        6 => 4,
        7 => 5,
        8 => 8,
        9 => 9,
        10 => 14,
        11 => 10,
        12 => 11,
        13 => 12,
        14 => 13,
        _ => 1,
    }
}

fn write_mask(m: usize) -> u32 {
    // Metal: R=8 G=4 B=2 A=1; Vulkan: R=1 G=2 B=4 A=8.
    ((m >> 3) & 1 | ((m >> 2) & 1) << 1 | ((m >> 1) & 1) << 2 | (m & 1) << 3) as u32
}

fn stencil_state(s: Option<om::StencilInfo>, reference: u32) -> StencilOpState {
    match s {
        Some(s) => StencilOpState {
            fail_op: s.fail as u32,
            pass_op: s.pass as u32,
            depth_fail_op: s.depth_fail as u32,
            compare_op: s.compare as u32,
            compare_mask: s.read_mask,
            write_mask: s.write_mask,
            reference,
        },
        None => StencilOpState { compare_op: 7, compare_mask: 0xFF, write_mask: 0, ..Default::default() },
    }
}

/// Constexpr sampler state word (observed layout): address modes in bits
/// 0–8 (1 clamp-to-edge, 2 repeat, 3 mirrored repeat), mag/min/mip filters
/// in bits 9–14.
fn decode_const_sampler(state: u64, compare: bool) -> SamplerInfo {
    let addr = |v: u64| match v & 7 {
        1 => 0,
        2 => 2,
        3 => 3,
        _ => 4,
    };
    SamplerInfo {
        s: addr(state),
        t: addr(state >> 3),
        r: addr(state >> 6),
        mag: ((state >> 9) & 3) as usize,
        min: ((state >> 11) & 3) as usize,
        mip: ((state >> 13) & 3) as usize,
        compare: if compare { 6 } else { 0 },
        max_aniso: 1,
        lod_min: 0.0,
        lod_max: f32::MAX,
    }
}

// ---------------------------------------------------------------------------
// Recording.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub(crate) struct DrawArgs {
    pub ptype: usize,
    pub start: usize,
    pub count: usize,
    pub instances: usize,
    pub base_instance: usize,
    /// (index buffer, offset, MTLIndexType)
    pub index: Option<(usize, usize, usize)>,
    pub base_vertex: isize,
}

#[derive(Clone)]
enum BufSrc {
    Buf(usize, usize),
    Bytes(Arc<Vec<u8>>),
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum BufKey {
    Buf(usize, usize),
    Bytes(usize),
}

impl BufSrc {
    fn key(&self) -> BufKey {
        match self {
            BufSrc::Buf(id, off) => BufKey::Buf(*id, *off),
            BufSrc::Bytes(b) => BufKey::Bytes(Arc::as_ptr(b) as usize),
        }
    }
}

struct Program {
    vs: Arc<Translated>,
    fs: Option<Arc<Translated>>,
    info: PipelineStateInfo,
}

struct AirDraw {
    prog: Arc<Program>,
    pso: usize,
    args: DrawArgs,
    vbufs: HashMap<usize, BufSrc>,
    bufs: [HashMap<u32, BufSrc>; 2],
    tex: [HashMap<u32, TexSnap>; 2],
    samp: [HashMap<u32, SamplerInfo>; 2],
    viewport: Option<MTLViewport>,
    scissor: Option<[usize; 4]>,
    ds: Option<DepthStencilInfo>,
    stencil_ref: u32,
    cull: usize,
    winding: usize,
}

struct Pending {
    pass: Arc<PassInfo>,
    draws: Vec<AirDraw>,
}

fn pending() -> &'static Mutex<HashMap<usize, Pending>> {
    static P: OnceLock<Mutex<HashMap<usize, Pending>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

/// Encoders that already executed part of their draws (later parts load).
fn flushed() -> &'static Mutex<HashSet<usize>> {
    static P: OnceLock<Mutex<HashSet<usize>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

fn enabled() -> bool {
    static E: OnceLock<bool> = OnceLock::new();
    *E.get_or_init(|| std::env::var("PEAR_AIR").map(|v| v != "0").unwrap_or(true))
}

fn translated(fn_id: usize) -> Option<Arc<Translated>> {
    static C: OnceLock<Mutex<HashMap<usize, Option<Arc<Translated>>>>> = OnceLock::new();
    let cache = C.get_or_init(Default::default);
    if let Some(v) = cache.lock().unwrap().get(&fn_id) {
        return v.clone();
    }
    let builtin = || om::function_name(fn_id).and_then(|n| crate::air::builtin_shader(&n)).map(Arc::new);
    let result = om::function_bitcode(fn_id).map_or_else(builtin, |bc| match crate::air::translate_bitcode(&bc) {
        Ok(t) => Some(Arc::new(t)),
        Err(e) => {
            if gpu_trace() {
                gpu_log(&format!("AIR translation failed for function {fn_id:#x}: {e}"));
            }
            None
        }
    });
    cache.lock().unwrap().insert(fn_id, result.clone());
    result
}

fn program_for(pso: usize) -> Option<Arc<Program>> {
    static C: OnceLock<Mutex<HashMap<usize, (usize, usize, Option<Arc<Program>>)>>> = OnceLock::new();
    let cache = C.get_or_init(Default::default);
    let info = om::pipeline_info(pso)?;
    if let Some((v, f, p)) = cache.lock().unwrap().get(&pso) {
        if *v == info.vertex_fn && *f == info.fragment_fn {
            return p.clone();
        }
    }
    let prog = (|| {
        let vs = translated(info.vertex_fn)?;
        let fs = if info.fragment_fn != 0 { Some(translated(info.fragment_fn)?) } else { None };
        Some(Arc::new(Program { vs, fs, info: info.clone() }))
    })();
    cache.lock().unwrap().insert(pso, (info.vertex_fn, info.fragment_fn, prog.clone()));
    prog
}

/// Record a draw for encoder `enc` on the AIR path. Returns `false` when
/// the caller should use the fallback rasterizer.
pub(crate) fn record_draw(enc: usize, args: DrawArgs) -> bool {
    if !enabled() || !available() {
        return false;
    }
    let reject = |why: &str| {
        if gpu_trace() {
            gpu_log(&format!("fallback draw: {why}"));
        }
        false
    };
    let Some(es) = om::encoder_state(enc) else { return reject("no encoder state") };
    if es.pipeline == 0 || args.ptype == 0 || args.ptype > 4 {
        return reject(&format!("pipeline {:#x} primitive {}", es.pipeline, args.ptype));
    }
    let Some(prog) = program_for(es.pipeline) else {
        let info = om::pipeline_info(es.pipeline);
        return reject(&format!(
            "no AIR program (vs {:?} fs {:?})",
            info.as_ref().and_then(|i| om::function_name(i.vertex_fn)),
            info.as_ref().and_then(|i| om::function_name(i.fragment_fn))
        ));
    };
    if es.pass.colors.iter().all(|c| c.0 == 0) && es.pass.depth.is_none() && es.pass.stencil.is_none() {
        return reject("pass without attachments");
    }
    // Keep ordering with draws queued on the fallback path.
    super::flush_encoder(enc);

    let src = |bufs: &HashMap<usize, (usize, usize)>, bytes: &HashMap<usize, Vec<u8>>, idx: usize| -> Option<BufSrc> {
        if let Some(b) = bytes.get(&idx) {
            return Some(BufSrc::Bytes(Arc::new(b.clone())));
        }
        bufs.get(&idx).filter(|(id, _)| *id != 0).map(|&(id, off)| BufSrc::Buf(id, off))
    };
    let mut vbufs = HashMap::new();
    for vi in &prog.vs.vertex_inputs {
        if let Some(a) = prog.info.attrs.iter().find(|a| a.index == vi.location as usize) {
            if let Some(s) = src(&es.vertex_buffers, &es.vertex_bytes, a.buffer_idx) {
                vbufs.insert(a.buffer_idx, s);
            }
        }
    }
    let mut bufs: [HashMap<u32, BufSrc>; 2] = Default::default();
    let mut tex: [HashMap<u32, TexSnap>; 2] = Default::default();
    let mut samp: [HashMap<u32, SamplerInfo>; 2] = Default::default();
    let stages: [Option<&Arc<Translated>>; 2] = [Some(&prog.vs), prog.fs.as_ref()];
    for (si, t) in stages.iter().enumerate() {
        let Some(t) = t else { continue };
        let (sb, sbytes, stex, ssamp) = if si == 0 {
            (&es.vertex_buffers, &es.vertex_bytes, &es.vertex_textures, &es.vertex_samplers)
        } else {
            (&es.fragment_buffers, &es.fragment_bytes, &es.fragment_textures, &es.fragment_samplers)
        };
        for r in &t.resources {
            match r {
                Resource::Buffer { slot, .. } => {
                    if let Some(s) = src(sb, sbytes, *slot as usize) {
                        bufs[si].insert(*slot, s);
                    }
                }
                Resource::Texture { slot, .. } => {
                    if let Some(snap) = stex.get(&(*slot as usize)).and_then(|&id| om::tex_snapshot(id)) {
                        tex[si].insert(*slot, snap);
                    }
                }
                Resource::Sampler { slot, .. } => {
                    let info = ssamp.get(&(*slot as usize)).and_then(|&id| om::sampler_info(id)).unwrap_or_default();
                    samp[si].insert(*slot, info);
                }
                Resource::ConstSampler { .. } => {}
            }
        }
    }
    let draw = AirDraw {
        prog,
        pso: es.pipeline,
        args,
        vbufs,
        bufs,
        tex,
        samp,
        viewport: es.viewport,
        scissor: es.scissor,
        ds: om::depth_stencil_info(es.depth_stencil),
        stencil_ref: es.stencil_ref,
        cull: es.cull,
        winding: es.winding,
    };
    let mut map = pending().lock().unwrap();
    map.entry(enc).or_insert_with(|| Pending { pass: Arc::clone(&es.pass), draws: Vec::new() }).draws.push(draw);
    true
}

/// Execute what is queued for `enc` (mid-encoder: later parts load).
pub(crate) fn flush_encoder(enc: usize) {
    let p = pending().lock().unwrap().remove(&enc);
    if let Some(p) = p {
        let first = flushed().lock().unwrap().insert(enc);
        execute(p, first);
    }
}

/// `endEncoding`: execute and forget the encoder.
pub(crate) fn end_encoder(enc: usize) {
    flush_encoder(enc);
    flushed().lock().unwrap().remove(&enc);
}

fn execute(p: Pending, first: bool) {
    let Some(r) = renderer() else { return };
    let mut r = r.lock().unwrap();
    let start = std::time::Instant::now();
    let n = p.draws.len();
    let res = unsafe { r.air_render(&p, first) };
    if gpu_trace() || res.is_err() {
        gpu_log(&format!(
            "AIR pass: {n} draws, {:?} in {:.2} ms",
            res.as_ref().map(|_| "ok").map_err(|e| e.as_str()),
            start.elapsed().as_secs_f64() * 1000.0
        ));
    }
}

// ---------------------------------------------------------------------------
// GPU state.
// ---------------------------------------------------------------------------

struct AirImage {
    owner: Weak<TexPixels>,
    image: Handle,
    memory: Handle,
    view: Handle,
    /// Depth-aspect view (depth targets) or the plain view.
    sample_view: Handle,
    array_view: Handle,
    format: u32,
    width: u32,
    height: u32,
    layout: u32,
    aspect: u32,
    version: u64,
    gpu_only: bool,
    depth: bool,
    fresh: bool,
    /// GPU content newer than the CPU bytes (GPU-only formats).
    dirty: bool,
    /// Attachment views in other (size-compatible) formats, for texture
    /// views sharing this storage (e.g. sRGB views of a UNORM drawable).
    fmt_views: HashMap<u32, Handle>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Shape {
    Flat,
    Cube,
    Volume,
}

struct AirTex {
    owner: Weak<TexPixels>,
    image: Handle,
    memory: Handle,
    views: HashMap<u8, Handle>,
    width: u32,
    height: u32,
    depth: u32,
    layers: u32,
    layout: u32,
    version: u64,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct PipeKey {
    pso: usize,
    colors: Vec<u32>,
    depth: u32,
    topology: u32,
    cull: u32,
    front: u32,
    ds: Option<DepthStencilInfo>,
}

#[derive(Clone, Copy)]
struct Pipe {
    pipeline: Handle,
    layout: Handle,
    sets: [Handle; 2],
}

#[derive(Default)]
pub(crate) struct AirState {
    targets: HashMap<(usize, u32), AirImage>,
    texes: HashMap<(usize, Shape, u32), AirTex>,
    samplers: HashMap<[u32; 10], Handle>,
    pipelines: HashMap<PipeKey, Option<Pipe>>,
    render_passes: HashMap<(Vec<u32>, u32, Vec<u32>, u32, u32), Handle>,
    modules: HashMap<usize, Handle>,
    arena: Option<HostBuffer>,
    staging: Option<HostBuffer>,
    readback: Option<HostBuffer>,
    pool: Handle,
    whites: HashMap<u8, (Handle, Handle, Handle)>, // kind → (image, memory, view)
    white_ready: HashSet<u8>,
    dummy_depth: Option<(Handle, Handle, Handle, bool)>,
    frame: u64,
}

fn kind_id(k: &TexKind) -> u8 {
    match k {
        TexKind::Tex2D | TexKind::Tex2DMS | TexKind::Other(_) => 0,
        TexKind::Tex2DArray => 1,
        TexKind::Cube => 2,
        TexKind::CubeArray => 3,
        TexKind::Tex3D => 4,
        TexKind::Depth2D => 5,
        TexKind::Depth2DArray => 6,
        TexKind::DepthCube => 7,
    }
}

fn shape_of(kind: u8) -> Shape {
    match kind {
        2 | 3 | 7 => Shape::Cube,
        4 => Shape::Volume,
        _ => Shape::Flat,
    }
}

fn view_type_of(kind: u8) -> u32 {
    match kind {
        1 | 6 => 5, // 2D_ARRAY
        2 | 7 => 3, // CUBE
        3 => 6,     // CUBE_ARRAY
        4 => 2,     // 3D
        _ => 1,     // 2D
    }
}

fn range(aspect: u32, layers: u32) -> SubresourceRange {
    SubresourceRange { aspect_mask: aspect, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: layers }
}

impl GpuRenderer {
    unsafe fn ensure_host(&self, slot: &mut Option<HostBuffer>, size: usize, usage: u32) -> Result<(), String> {
        if slot.as_ref().is_some_and(|b| b.size >= size) {
            return Ok(());
        }
        let fresh = self.host_buffer(size.next_power_of_two().max(4 << 20), usage).ok_or("host buffer allocation failed")?;
        if let Some(old) = slot.replace(fresh) {
            (self.f.destroy_buffer)(self.device, old.buffer, std::ptr::null());
            (self.f.free_memory)(self.device, old.memory, std::ptr::null());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn make_image(
        &self,
        w: u32,
        h: u32,
        d: u32,
        layers: u32,
        format: u32,
        usage: u32,
        flags: u32,
        image_type: u32,
    ) -> Result<(Handle, Handle), String> {
        let ci = ImageCreateInfo {
            s_type: ST_IMAGE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags,
            image_type,
            format,
            extent: Extent3D { width: w.max(1), height: h.max(1), depth: d.max(1) },
            mip_levels: 1,
            array_layers: layers.max(1),
            samples: 1,
            tiling: 0,
            usage,
            sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: std::ptr::null(),
            initial_layout: LAYOUT_UNDEFINED,
        };
        let mut image = 0;
        let rc = (self.f.create_image)(self.device, &ci, std::ptr::null(), &mut image);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateImage({w}x{h}x{d}, fmt {format}) failed ({rc})"));
        }
        let mut req = MemoryRequirements::default();
        (self.f.image_mem_reqs)(self.device, image, &mut req);
        let mt = self.memory_type(req.memory_type_bits, MEM_DEVICE_LOCAL).ok_or("no memory type")?;
        let ai = MemoryAllocateInfo {
            s_type: ST_MEMORY_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            allocation_size: req.size,
            memory_type_index: mt,
        };
        let mut memory = 0;
        let rc = (self.f.alloc_memory)(self.device, &ai, std::ptr::null(), &mut memory);
        if rc != VK_SUCCESS {
            (self.f.destroy_image)(self.device, image, std::ptr::null());
            return Err(format!("vkAllocateMemory failed ({rc})"));
        }
        (self.f.bind_image_memory)(self.device, image, memory, 0);
        Ok((image, memory))
    }

    unsafe fn make_view(&self, image: Handle, format: u32, view_type: u32, aspect: u32, layers: u32) -> Result<Handle, String> {
        let vci = ImageViewCreateInfo {
            s_type: ST_IMAGE_VIEW_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            image,
            view_type,
            format,
            components: ComponentMapping { r: 0, g: 0, b: 0, a: 0 },
            subresource_range: range(aspect, layers),
        };
        let mut v = 0;
        let rc = (self.f.create_image_view)(self.device, &vci, std::ptr::null(), &mut v);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateImageView failed ({rc})"));
        }
        Ok(v)
    }

    unsafe fn transition(&self, image: Handle, aspect: u32, layers: u32, old: u32, new: u32) {
        if old == new && old != LAYOUT_UNDEFINED {
            // Still order prior writes with later accesses.
        }
        let b = ImageMemoryBarrier {
            s_type: ST_IMAGE_MEMORY_BARRIER,
            p_next: std::ptr::null(),
            src_access_mask: ACCESS_ALL,
            dst_access_mask: ACCESS_ALL,
            old_layout: old,
            new_layout: new,
            src_queue_family_index: QUEUE_FAMILY_IGNORED,
            dst_queue_family_index: QUEUE_FAMILY_IGNORED,
            image,
            subresource_range: range(aspect, layers),
        };
        (self.f.cmd_pipeline_barrier)(
            self.command_buffer,
            STAGE_ALL,
            STAGE_ALL,
            0,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            1,
            &b,
        );
    }

    unsafe fn air_sampler(&mut self, s: &SamplerInfo) -> Result<Handle, String> {
        let key = [
            s.min as u32,
            s.mag as u32,
            s.mip as u32,
            s.s as u32,
            s.t as u32,
            s.r as u32,
            s.compare as u32,
            s.max_aniso as u32,
            s.lod_min.to_bits(),
            s.lod_max.to_bits(),
        ];
        if let Some(&h) = self.air.samplers.get(&key) {
            return Ok(h);
        }
        let addr = |m: usize| match m {
            0 => 2,
            1 => 4,
            2 => 0,
            3 => 1,
            _ => 3,
        };
        let aniso = s.max_aniso > 1;
        let ci = SamplerCreateInfo {
            s_type: ST_SAMPLER,
            p_next: std::ptr::null(),
            flags: 0,
            mag_filter: (s.mag == 1) as u32,
            min_filter: (s.min == 1) as u32,
            mipmap_mode: (s.mip == 2) as u32,
            address_mode_u: addr(s.s),
            address_mode_v: addr(s.t),
            address_mode_w: addr(s.r),
            mip_lod_bias: 0.0,
            anisotropy_enable: aniso as u32,
            max_anisotropy: (s.max_aniso as f32).clamp(1.0, 16.0),
            compare_enable: (s.compare != 0) as u32,
            compare_op: s.compare as u32,
            min_lod: 0.0,
            max_lod: 0.25,
            border_color: 0,
            unnormalized_coordinates: 0,
        };
        let mut h = 0;
        let rc = (self.f.create_sampler)(self.device, &ci, std::ptr::null(), &mut h);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateSampler failed ({rc})"));
        }
        self.air.samplers.insert(key, h);
        Ok(h)
    }

    unsafe fn air_module(&mut self, t: &Arc<Translated>) -> Result<Handle, String> {
        let key = Arc::as_ptr(t) as usize;
        if let Some(&m) = self.air.modules.get(&key) {
            return Ok(m);
        }
        let m = self.shader_module(&t.spirv).ok_or("vkCreateShaderModule failed")?;
        self.air.modules.insert(key, m);
        Ok(m)
    }

    /// Render pass for attachment formats (0 = unused colour slot) and load ops.
    unsafe fn air_render_pass(&mut self, colors: &[u32], depth: u32, color_ops: &[u32], depth_op: u32, stencil_op: u32) -> Result<Handle, String> {
        let key = (colors.to_vec(), depth, color_ops.to_vec(), depth_op, stencil_op);
        if let Some(&rp) = self.air.render_passes.get(&key) {
            return Ok(rp);
        }
        let mut atts = Vec::new();
        let mut refs = Vec::new();
        for (i, &f) in colors.iter().enumerate() {
            if f == 0 {
                refs.push(AttachmentReference { attachment: u32::MAX, layout: 0 });
                continue;
            }
            refs.push(AttachmentReference { attachment: atts.len() as u32, layout: LAYOUT_COLOR_ATTACHMENT });
            atts.push(AttachmentDescription {
                flags: 0,
                format: f,
                samples: 1,
                load_op: color_ops.get(i).copied().unwrap_or(0),
                store_op: 0,
                stencil_load_op: 2,
                stencil_store_op: 1,
                initial_layout: LAYOUT_COLOR_ATTACHMENT,
                final_layout: LAYOUT_COLOR_ATTACHMENT,
            });
        }
        let depth_ref = AttachmentReference { attachment: atts.len() as u32, layout: LAYOUT_DEPTH_ATTACHMENT };
        if depth != 0 {
            atts.push(AttachmentDescription {
                flags: 0,
                format: depth,
                samples: 1,
                load_op: depth_op,
                store_op: 0,
                stencil_load_op: stencil_op,
                stencil_store_op: 0,
                initial_layout: LAYOUT_DEPTH_ATTACHMENT,
                final_layout: LAYOUT_DEPTH_ATTACHMENT,
            });
        }
        let sub = SubpassDescription {
            flags: 0,
            pipeline_bind_point: 0,
            input_attachment_count: 0,
            p_input_attachments: std::ptr::null(),
            color_attachment_count: refs.len() as u32,
            p_color_attachments: refs.as_ptr(),
            p_resolve_attachments: std::ptr::null(),
            p_depth_stencil_attachment: if depth != 0 { &depth_ref } else { std::ptr::null() },
            preserve_attachment_count: 0,
            p_preserve_attachments: std::ptr::null(),
        };
        let ci = RenderPassCreateInfo {
            s_type: ST_RENDER_PASS,
            p_next: std::ptr::null(),
            flags: 0,
            attachment_count: atts.len() as u32,
            p_attachments: atts.as_ptr(),
            subpass_count: 1,
            p_subpasses: &sub,
            dependency_count: 0,
            p_dependencies: std::ptr::null(),
        };
        let mut rp = 0;
        let rc = (self.f.create_render_pass)(self.device, &ci, std::ptr::null(), &mut rp);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateRenderPass failed ({rc})"));
        }
        self.air.render_passes.insert(key, rp);
        Ok(rp)
    }

    unsafe fn air_pipeline_for(&mut self, d: &AirDraw, colors: &[u32], depth: u32) -> Result<Pipe, String> {
        let prog = &d.prog;
        let key = PipeKey {
            pso: d.pso,
            colors: colors.to_vec(),
            depth,
            topology: d.args.ptype as u32,
            cull: d.cull as u32,
            front: d.winding as u32,
            ds: if depth != 0 { d.ds } else { None },
        };
        if let Some(p) = self.air.pipelines.get(&key) {
            return p.ok_or_else(|| "pipeline previously failed".to_string());
        }
        let res = self.build_air_pipeline(prog, &key);
        self.air.pipelines.insert(key, res.as_ref().ok().copied());
        res
    }

    unsafe fn build_air_pipeline(&mut self, prog: &Program, key: &PipeKey) -> Result<Pipe, String> {
        let vs = self.air_module(&prog.vs)?;
        let fs = match &prog.fs {
            Some(f) => Some(self.air_module(f)?),
            None => None,
        };
        let sets = [
            self.set_layout_for(&prog.vs.resources, SHADER_STAGE_VERTEX)?,
            self.set_layout_for(prog.fs.as_ref().map_or(&[][..], |f| &f.resources[..]), SHADER_STAGE_FRAGMENT)?,
        ];
        let plci = PipelineLayoutCreateInfo {
            s_type: ST_PIPELINE_LAYOUT,
            p_next: std::ptr::null(),
            flags: 0,
            set_layout_count: 2,
            p_set_layouts: sets.as_ptr(),
            push_constant_range_count: 0,
            p_push_constant_ranges: std::ptr::null(),
        };
        let mut layout = 0;
        let rc = (self.f.create_pipeline_layout)(self.device, &plci, std::ptr::null(), &mut layout);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreatePipelineLayout failed ({rc})"));
        }
        let rp = self.air_render_pass(&key.colors, key.depth, &[], 0, 0)?;
        let mut stages = vec![PipelineShaderStageCreateInfo {
            s_type: ST_PIPELINE_SHADER_STAGE,
            p_next: std::ptr::null(),
            flags: 0,
            stage: SHADER_STAGE_VERTEX,
            module: vs,
            p_name: c"main".as_ptr(),
            p_specialization_info: std::ptr::null(),
        }];
        if let Some(fs) = fs {
            stages.push(PipelineShaderStageCreateInfo {
                s_type: ST_PIPELINE_SHADER_STAGE,
                p_next: std::ptr::null(),
                flags: 0,
                stage: SHADER_STAGE_FRAGMENT,
                module: fs,
                p_name: c"main".as_ptr(),
                p_specialization_info: std::ptr::null(),
            });
        }
        // Vertex input from the vertex descriptor, for the inputs the shader reads.
        let (vbs, vas) = vertex_layout(prog);
        let vbs: Vec<VertexInputBindingDescription> = vbs
            .iter()
            .map(|&(binding, stride, inst)| VertexInputBindingDescription { binding, stride, input_rate: inst as u32 })
            .collect();
        let vas: Vec<VertexInputAttributeDescription> = vas
            .iter()
            .map(|&(location, binding, format, offset)| VertexInputAttributeDescription { location, binding, format, offset })
            .collect();
        let vi = PipelineVertexInputStateCreateInfo {
            s_type: ST_PIPELINE_VERTEX_INPUT,
            p_next: std::ptr::null(),
            flags: 0,
            vertex_binding_description_count: vbs.len() as u32,
            p_vertex_binding_descriptions: vbs.as_ptr(),
            vertex_attribute_description_count: vas.len() as u32,
            p_vertex_attribute_descriptions: vas.as_ptr(),
        };
        let ia = PipelineInputAssemblyStateCreateInfo {
            s_type: ST_PIPELINE_INPUT_ASSEMBLY,
            p_next: std::ptr::null(),
            flags: 0,
            topology: key.topology,
            primitive_restart_enable: 0,
        };
        let vp = PipelineViewportStateCreateInfo {
            s_type: ST_PIPELINE_VIEWPORT,
            p_next: std::ptr::null(),
            flags: 0,
            viewport_count: 1,
            p_viewports: std::ptr::null(),
            scissor_count: 1,
            p_scissors: std::ptr::null(),
        };
        let rs = PipelineRasterizationStateCreateInfo {
            s_type: ST_PIPELINE_RASTERIZATION,
            p_next: std::ptr::null(),
            flags: 0,
            depth_clamp_enable: 0,
            rasterizer_discard_enable: 0,
            polygon_mode: 0,
            cull_mode: key.cull.min(2),
            // Metal clockwise (0) → Vulkan VK_FRONT_FACE_CLOCKWISE (1).
            front_face: if key.front == 0 { 1 } else { 0 },
            depth_bias_enable: 0,
            depth_bias_constant_factor: 0.0,
            depth_bias_clamp: 0.0,
            depth_bias_slope_factor: 0.0,
            line_width: 1.0,
        };
        let ms = PipelineMultisampleStateCreateInfo {
            s_type: ST_PIPELINE_MULTISAMPLE,
            p_next: std::ptr::null(),
            flags: 0,
            rasterization_samples: 1,
            sample_shading_enable: 0,
            min_sample_shading: 0.0,
            p_sample_mask: std::ptr::null(),
            alpha_to_coverage_enable: 0,
            alpha_to_one_enable: 0,
        };
        let atts: Vec<PipelineColorBlendAttachmentState> = key
            .colors
            .iter()
            .enumerate()
            .map(|(i, _)| {
                let c = prog.info.colors.get(i).copied();
                match c {
                    Some(c) if c.pixel_format != 0 => PipelineColorBlendAttachmentState {
                        blend_enable: c.enabled as u32,
                        src_color_blend_factor: blend_factor(c.src_rgb),
                        dst_color_blend_factor: blend_factor(c.dst_rgb),
                        color_blend_op: c.op_rgb as u32,
                        src_alpha_blend_factor: blend_factor(c.src_a),
                        dst_alpha_blend_factor: blend_factor(c.dst_a),
                        alpha_blend_op: c.op_a as u32,
                        color_write_mask: write_mask(c.write_mask),
                    },
                    _ => PipelineColorBlendAttachmentState {
                        blend_enable: 0,
                        src_color_blend_factor: 1,
                        dst_color_blend_factor: 0,
                        color_blend_op: 0,
                        src_alpha_blend_factor: 1,
                        dst_alpha_blend_factor: 0,
                        alpha_blend_op: 0,
                        color_write_mask: 0xF,
                    },
                }
            })
            .collect();
        let cb = PipelineColorBlendStateCreateInfo {
            s_type: ST_PIPELINE_COLOR_BLEND,
            p_next: std::ptr::null(),
            flags: 0,
            logic_op_enable: 0,
            logic_op: 0,
            attachment_count: atts.len() as u32,
            p_attachments: atts.as_ptr(),
            blend_constants: [0.0; 4],
        };
        let ds_info = key.ds.unwrap_or(DepthStencilInfo { depth_compare: 7, depth_write: false, front: None, back: None });
        let stencil_on = key.depth == FMT_D32S8 && (ds_info.front.is_some() || ds_info.back.is_some());
        let dss = PipelineDepthStencilStateCreateInfo {
            s_type: ST_PIPELINE_DEPTH_STENCIL,
            p_next: std::ptr::null(),
            flags: 0,
            depth_test_enable: (key.depth != 0) as u32,
            depth_write_enable: (key.depth != 0 && ds_info.depth_write) as u32,
            depth_compare_op: ds_info.depth_compare as u32,
            depth_bounds_test_enable: 0,
            stencil_test_enable: stencil_on as u32,
            front: stencil_state(ds_info.front.or(ds_info.back), 0),
            back: stencil_state(ds_info.back.or(ds_info.front), 0),
            min_depth_bounds: 0.0,
            max_depth_bounds: 1.0,
        };
        let dyn_states = [0u32, 1u32, 8u32]; // viewport, scissor, stencil reference
        let dsc = PipelineDynamicStateCreateInfo {
            s_type: ST_PIPELINE_DYNAMIC,
            p_next: std::ptr::null(),
            flags: 0,
            dynamic_state_count: dyn_states.len() as u32,
            p_dynamic_states: dyn_states.as_ptr(),
        };
        let ci = GraphicsPipelineCreateInfo {
            s_type: ST_GRAPHICS_PIPELINE,
            p_next: std::ptr::null(),
            flags: 0,
            stage_count: stages.len() as u32,
            p_stages: stages.as_ptr(),
            p_vertex_input_state: &vi,
            p_input_assembly_state: &ia,
            p_tessellation_state: std::ptr::null(),
            p_viewport_state: &vp,
            p_rasterization_state: &rs,
            p_multisample_state: &ms,
            p_depth_stencil_state: if key.depth != 0 { &dss as *const _ as *const c_void } else { std::ptr::null() },
            p_color_blend_state: &cb,
            p_dynamic_state: &dsc,
            layout,
            render_pass: rp,
            subpass: 0,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0;
        let rc = (self.f.create_graphics_pipelines)(self.device, 0, 1, &ci, std::ptr::null(), &mut pipeline);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateGraphicsPipelines failed ({rc})"));
        }
        Ok(Pipe { pipeline, layout, sets })
    }

    /// Render target image for `snap` in `format` (created on demand).
    /// Returns the target's key and the attachment view for `format`.
    unsafe fn air_target(&mut self, snap: &TexSnap, format: u32, depth: bool) -> Result<((usize, u32), Handle), String> {
        let ptr = Arc::as_ptr(&snap.pixels) as usize;
        let (w, h) = (snap.width as u32, snap.height as u32);
        // One GPU image per storage: texture views in other formats of the
        // same texel size share it (separate images would overwrite each
        // other's CPU copy on readback).
        let existing = self
            .air
            .targets
            .iter()
            .find(|(k, t)| {
                k.0 == ptr
                    && k.1 != format
                    && t.depth == depth
                    && t.width == w
                    && t.height == h
                    && !depth
                    && texel_bytes(k.1).is_some()
                    && texel_bytes(k.1) == texel_bytes(format)
            })
            .map(|(k, _)| *k);
        if let Some(k) = existing {
            let (image, have) = {
                let t = &self.air.targets[&k];
                (t.image, t.fmt_views.get(&format).copied())
            };
            let v = match have {
                Some(v) => v,
                None => {
                    let v = self.make_view(image, format, 1, ASPECT_COLOR, 1)?;
                    self.air.targets.get_mut(&k).unwrap().fmt_views.insert(format, v);
                    v
                }
            };
            return Ok((k, v));
        }
        // A differently-sized image for this storage is stale now.
        let others: Vec<(usize, u32)> = self.air.targets.keys().filter(|k| k.0 == ptr && k.1 != format).copied().collect();
        for k in others {
            let incompatible = self.air.targets.get(&k).is_some_and(|t| t.depth == depth && (t.width != w || t.height != h));
            if incompatible {
                if let Some(t) = self.air.targets.remove(&k) {
                    self.destroy_air_image(&t);
                }
            }
        }
        let key = (ptr, format);
        let stale = self.air.targets.get(&key).is_some_and(|t| t.width != w || t.height != h || t.owner.strong_count() == 0);
        if stale {
            if let Some(t) = self.air.targets.remove(&key) {
                self.destroy_air_image(&t);
            }
        }
        if !self.air.targets.contains_key(&key) {
            let aspect = if depth {
                if format == FMT_D32S8 { ASPECT_DEPTH | ASPECT_STENCIL } else { ASPECT_DEPTH }
            } else {
                ASPECT_COLOR
            };
            let usage = if depth {
                IMG_USAGE_DEPTH_STENCIL | IMG_USAGE_SAMPLED | IMG_USAGE_TRANSFER_DST
            } else {
                IMG_USAGE_COLOR_ATTACHMENT | IMG_USAGE_SAMPLED | IMG_USAGE_TRANSFER_SRC | IMG_USAGE_TRANSFER_DST
            };
            // MUTABLE_FORMAT so views in compatible formats can alias it.
            let flags = if depth { 0 } else { 0x8 };
            let (image, memory) = self.make_image(w, h, 1, 1, format, usage, flags, 1)?;
            let view = self.make_view(image, format, 1, aspect, 1)?;
            let sample_view = if depth { self.make_view(image, format, 1, ASPECT_DEPTH, 1)? } else { view };
            let array_view = self.make_view(image, format, 5, if depth { ASPECT_DEPTH } else { ASPECT_COLOR }, 1)?;
            let gpu_only = depth || !matches!(format, 37 | 43 | 44 | 50 | FMT_R16G16B16A16_SFLOAT);
            self.air.targets.insert(
                key,
                AirImage {
                    owner: Arc::downgrade(&snap.pixels),
                    image,
                    memory,
                    view,
                    sample_view,
                    array_view,
                    format,
                    width: w,
                    height: h,
                    layout: LAYOUT_UNDEFINED,
                    aspect,
                    version: 0,
                    gpu_only,
                    depth,
                    fresh: true,
                    dirty: false,
                    fmt_views: HashMap::new(),
                },
            );
        }
        let v = self.air.targets[&key].view;
        Ok((key, v))
    }

    unsafe fn destroy_air_image(&self, t: &AirImage) {
        for v in t.fmt_views.values() {
            (self.f.destroy_image_view)(self.device, *v, std::ptr::null());
        }
        if t.sample_view != t.view {
            (self.f.destroy_image_view)(self.device, t.sample_view, std::ptr::null());
        }
        (self.f.destroy_image_view)(self.device, t.view, std::ptr::null());
        (self.f.destroy_image_view)(self.device, t.array_view, std::ptr::null());
        (self.f.destroy_image)(self.device, t.image, std::ptr::null());
        (self.f.free_memory)(self.device, t.memory, std::ptr::null());
    }

    /// Release GPU copies whose textures were freed.
    unsafe fn air_evict(&mut self) {
        let dead: Vec<_> = self.air.targets.iter().filter(|(_, t)| t.owner.strong_count() == 0).map(|(k, _)| *k).collect();
        for k in dead {
            if let Some(t) = self.air.targets.remove(&k) {
                for v in t.fmt_views.values() {
                    (self.f.destroy_image_view)(self.device, *v, std::ptr::null());
                }
                if t.sample_view != t.view {
                    (self.f.destroy_image_view)(self.device, t.sample_view, std::ptr::null());
                }
                (self.f.destroy_image_view)(self.device, t.view, std::ptr::null());
                (self.f.destroy_image_view)(self.device, t.array_view, std::ptr::null());
                (self.f.destroy_image)(self.device, t.image, std::ptr::null());
                (self.f.free_memory)(self.device, t.memory, std::ptr::null());
            }
        }
        let dead: Vec<_> = self.air.texes.iter().filter(|(_, t)| t.owner.strong_count() == 0).map(|(k, _)| *k).collect();
        for k in dead {
            if let Some(t) = self.air.texes.remove(&k) {
                for v in t.views.values() {
                    (self.f.destroy_image_view)(self.device, *v, std::ptr::null());
                }
                (self.f.destroy_image)(self.device, t.image, std::ptr::null());
                (self.f.free_memory)(self.device, t.memory, std::ptr::null());
            }
        }
    }

    unsafe fn white_view(&mut self, kind: u8) -> Result<Handle, String> {
        if let Some(&(_, _, v)) = self.air.whites.get(&kind) {
            return Ok(v);
        }
        let shape = shape_of(kind);
        let (layers, flags, itype) = match shape {
            Shape::Cube => (6, 0x10, 1),
            Shape::Volume => (1, 0, 2),
            Shape::Flat => (1, 0, 1),
        };
        let (image, memory) = self.make_image(1, 1, 1, layers, FMT_R8G8B8A8_UNORM, IMG_USAGE_SAMPLED | IMG_USAGE_TRANSFER_DST, flags, itype)?;
        let view = self.make_view(image, FMT_R8G8B8A8_UNORM, view_type_of(kind), ASPECT_COLOR, if kind == 3 { 6 } else { layers })?;
        self.air.whites.insert(kind, (image, memory, view));
        Ok(view)
    }

    unsafe fn dummy_depth_view(&mut self) -> Result<Handle, String> {
        if let Some((_, _, v, _)) = self.air.dummy_depth {
            return Ok(v);
        }
        let (image, memory) = self.make_image(1, 1, 1, 1, FMT_D32, IMG_USAGE_SAMPLED | IMG_USAGE_TRANSFER_DST, 0, 1)?;
        let view = self.make_view(image, FMT_D32, 1, ASPECT_DEPTH, 1)?;
        self.air.dummy_depth = Some((image, memory, view, false));
        Ok(view)
    }
}

/// Vertex bindings `(binding, stride, per_instance)` and attributes
/// `(location, binding, format, offset)` for the inputs the shader reads.
fn vertex_layout(prog: &Program) -> (Vec<(u32, u32, bool)>, Vec<(u32, u32, u32, u32)>) {
    let mut bindings: Vec<(u32, u32, bool)> = Vec::new();
    let mut attrs = Vec::new();
    let used: HashSet<usize> = prog.info.attrs.iter().map(|a| a.buffer_idx).collect();
    let dummy = (0..31u32).rev().find(|b| !used.contains(&(*b as usize))).unwrap_or(30);
    for vi in &prog.vs.vertex_inputs {
        match prog.info.attrs.iter().find(|a| a.index == vi.location as usize) {
            Some(a) => {
                let b = a.buffer_idx as u32;
                if !bindings.iter().any(|x| x.0 == b) {
                    let stride = prog.info.strides.get(&a.buffer_idx).copied().unwrap_or(0) as u32;
                    let (step, _) = prog.info.steps.get(&a.buffer_idx).copied().unwrap_or((1, 1));
                    bindings.push((b, if step == 0 { 0 } else { stride }, step == 2));
                }
                attrs.push((vi.location, b, vertex_format(a.format), a.offset as u32));
            }
            None => {
                if !bindings.iter().any(|x| x.0 == dummy) {
                    bindings.push((dummy, 0, false));
                }
                attrs.push((vi.location, dummy, if vi.integer { 108 } else { 109 }, 0));
            }
        }
    }
    (bindings, attrs)
}

// ---------------------------------------------------------------------------
// Pass execution.
// ---------------------------------------------------------------------------

struct Slot {
    offset: usize,
    len: usize,
}

impl GpuRenderer {
    unsafe fn air_render(&mut self, p: &Pending, first: bool) -> Result<(), String> {
        self.air.frame += 1;
        if self.air.frame % 240 == 0 {
            self.air_evict();
        }
        if self.air.pool == 0 {
            let sizes = [
                DescriptorPoolSize { ty: 0, descriptor_count: 16384 },
                DescriptorPoolSize { ty: 2, descriptor_count: 16384 },
                DescriptorPoolSize { ty: 7, descriptor_count: 16384 },
            ];
            let ci = DescriptorPoolCreateInfo {
                s_type: ST_DESCRIPTOR_POOL,
                p_next: std::ptr::null(),
                flags: 0,
                max_sets: 8192,
                pool_size_count: 3,
                p_pool_sizes: sizes.as_ptr(),
            };
            let rc = (self.f.create_descriptor_pool)(self.device, &ci, std::ptr::null(), &mut self.air.pool);
            if rc != VK_SUCCESS {
                return Err(format!("vkCreateDescriptorPool failed ({rc})"));
            }
        }

        // ---- Attachments -------------------------------------------------
        let mut color_keys: Vec<Option<(usize, u32)>> = Vec::new();
        let mut color_formats: Vec<u32> = Vec::new();
        let mut color_ops: Vec<u32> = Vec::new();
        let mut clears: Vec<ClearValue> = Vec::new();
        let mut fb_views: Vec<Handle> = Vec::new();
        let mut extent: Option<(u32, u32)> = None;
        let mut upload_targets: Vec<(usize, u32)> = Vec::new();
        // Only attachments the pass's pipelines declare (Metal requires the
        // pipeline formats to match the pass; leftovers on reused
        // descriptors would otherwise clip the render area).
        let declared = |i: usize| p.draws.iter().any(|d| d.prog.info.colors.get(i).is_some_and(|c| c.pixel_format != 0));
        let depth_declared = p.draws.iter().any(|d| d.prog.info.depth_format != 0 || d.prog.info.stencil_format != 0);
        let stencil_declared = p.draws.iter().any(|d| d.prog.info.stencil_format != 0 || d.prog.info.depth_format == 260 || d.prog.info.depth_format == 255);
        let mut n_colors = p.pass.colors.len();
        while n_colors > 0 && !declared(n_colors - 1) {
            n_colors -= 1;
        }
        for (ci, &(tex, resolve, load, cc)) in p.pass.colors.iter().enumerate().take(n_colors.max(1)) {
            let id = if resolve != 0 { resolve } else { tex };
            let id = if declared(ci) || (ci == 0 && n_colors == 0 && !depth_declared) { id } else { 0 };
            let Some(snap) = (id != 0).then(|| om::tex_snapshot(id)).flatten() else {
                color_keys.push(None);
                color_formats.push(0);
                color_ops.push(0);
                continue;
            };
            let fmt = color_target_format(snap.pixel_format);
            let (key, att_view) = self.air_target(&snap, fmt, false)?;
            let t = &self.air.targets[&key];
            extent = Some(extent.map_or((t.width, t.height), |(w, h)| (w.min(t.width), h.min(t.height))));
            let cpu_version = snap.pixels.version();
            let op = if !first {
                0
            } else {
                match load {
                    2 => 1, // clear
                    1 => 0, // load
                    _ => 2, // dont care
                }
            };
            let op = if op == 0 && t.fresh && (t.gpu_only || !matches!(fmt, 37 | 43 | 44 | 50)) { 1 } else { op };
            if op == 0 && !t.gpu_only && !t.dirty && t.version != cpu_version && matches!(fmt, 37 | 43 | 44 | 50) {
                upload_targets.push(key);
            }
            color_keys.push(Some(key));
            color_formats.push(fmt);
            color_ops.push(op);
            fb_views.push(att_view);
            let mut v = [0u32; 4];
            for (k, c) in cc.iter().enumerate() {
                v[k] = (*c as f32).to_bits();
            }
            clears.push(ClearValue { v });
        }
        let mut depth_key = None;
        let mut depth_fmt = 0;
        let (mut depth_op, mut stencil_op) = (2u32, 2u32);
        let depth_src = p.pass.depth.map(|d| d.0).or(p.pass.stencil.map(|s| s.0)).filter(|_| depth_declared);
        if let Some(snap) = depth_src.and_then(om::tex_snapshot) {
            depth_fmt = if p.pass.stencil.is_some() || stencil_declared { FMT_D32S8 } else { depth_format(snap.pixel_format) };
            let (key, att_view) = self.air_target(&snap, depth_fmt, true)?;
            let t = &self.air.targets[&key];
            extent = Some(extent.map_or((t.width, t.height), |(w, h)| (w.min(t.width), h.min(t.height))));
            let to_op = |load: usize| if !first { 0 } else { match load { 2 => 1, 1 => 0, _ => 2 } };
            depth_op = p.pass.depth.map_or(2, |d| to_op(d.1));
            stencil_op = p.pass.stencil.map_or(2, |s| to_op(s.1));
            if t.fresh {
                if depth_op == 0 {
                    depth_op = 1;
                }
                if stencil_op == 0 {
                    stencil_op = 1;
                }
            }
            let clear_depth = p.pass.depth.map_or(1.0, |d| d.2) as f32;
            let clear_stencil = p.pass.stencil.map_or(0, |s| s.2);
            fb_views.push(att_view);
            clears.push(ClearValue { v: [clear_depth.to_bits(), clear_stencil, 0, 0] });
            depth_key = Some(key);
        }
        let Some((fw, fh)) = extent else { return Err("pass without attachments".into()) };
        let attachment_ptrs: HashSet<usize> = color_keys.iter().flatten().map(|k| k.0).chain(depth_key.map(|k| k.0)).collect();

        // ---- Buffer arena --------------------------------------------------
        let mut staged: Vec<u8> = Vec::new();
        let mut slots: HashMap<BufKey, Slot> = HashMap::new();
        let mut place = |staged: &mut Vec<u8>, bytes: &[u8]| -> Slot {
            let off = staged.len().next_multiple_of(SLOT_ALIGN);
            staged.resize(off, 0);
            staged.extend_from_slice(bytes);
            let len = bytes.len().max(16);
            staged.resize(off + len.next_multiple_of(16), 0);
            Slot { offset: off, len }
        };
        let zero = place(&mut staged, &[0u8; 256]);
        let mut add = |staged: &mut Vec<u8>, slots: &mut HashMap<BufKey, Slot>, src: &BufSrc, cap: usize| {
            let k = src.key();
            if slots.contains_key(&k) {
                return;
            }
            let bytes = match src {
                BufSrc::Buf(id, off) => om::buffer_bytes(*id, *off, cap).unwrap_or_default(),
                BufSrc::Bytes(b) => b.as_ref().clone(),
            };
            let s = place(staged, &bytes);
            slots.insert(k, s);
        };
        // Vertex and index buffers: whole buffer once, offsets applied at bind.
        let whole = |s: &BufSrc| match s {
            BufSrc::Buf(id, _) => BufSrc::Buf(*id, 0),
            other => other.clone(),
        };
        for d in &p.draws {
            for s in d.vbufs.values() {
                add(&mut staged, &mut slots, &whole(s), MAX_BUFFER_COPY);
            }
            for m in &d.bufs {
                for s in m.values() {
                    add(&mut staged, &mut slots, s, MAX_STORAGE_COPY);
                }
            }
            if let Some((ib, _, _)) = d.args.index {
                add(&mut staged, &mut slots, &BufSrc::Buf(ib, 0), MAX_BUFFER_COPY);
            }
        }
        let mut arena = self.air.arena.take();
        self.ensure_host(&mut arena, staged.len(), BUF_USAGE_STORAGE | BUF_USAGE_VERTEX | BUF_USAGE_INDEX)?;
        let arena_buf = arena.as_ref().unwrap();
        std::ptr::copy_nonoverlapping(staged.as_ptr(), arena_buf.mapped, staged.len());
        let arena_handle = arena_buf.buffer;
        self.air.arena = arena;

        // ---- Sampled textures --------------------------------------------
        // (tex key, shape, format) needing upload, and image layout fixes.
        let mut tex_uploads: Vec<((usize, Shape, u32), Arc<TexPixels>, u64)> = Vec::new();
        let mut views: HashMap<(usize, u8), Handle> = HashMap::new(); // (draw*2+stage)*1000+slot → view
        let mut sampled_targets: Vec<(usize, u32)> = Vec::new();
        let mut sampled_texes: Vec<(usize, Shape, u32)> = Vec::new();
        let mut need_dummy_depth = false;
        for (di, d) in p.draws.iter().enumerate() {
            let stages: [Option<&Arc<Translated>>; 2] = [Some(&d.prog.vs), d.prog.fs.as_ref()];
            for (si, t) in stages.iter().enumerate() {
                let Some(t) = t else { continue };
                for r in &t.resources {
                    let Resource::Texture { slot, kind, .. } = r else { continue };
                    let kid = kind_id(kind);
                    let vkey = ((di * 2 + si) * 1000 + *slot as usize, kid);
                    let depth_kind = matches!(kid, 5..=7);
                    let Some(snap) = d.tex[si].get(slot) else {
                        let v = if depth_kind {
                            need_dummy_depth = true;
                            self.dummy_depth_view()?
                        } else {
                            self.white_view(kid)?
                        };
                        views.insert(vkey, v);
                        continue;
                    };
                    let ptr = Arc::as_ptr(&snap.pixels) as usize;
                    // GPU render target content, when current.
                    if !attachment_ptrs.contains(&ptr) {
                        let found = self
                            .air
                            .targets
                            .iter()
                            .find(|((p2, _), t)| {
                                *p2 == ptr && (t.depth || t.gpu_only || t.dirty || t.version == snap.pixels.version()) && !t.fresh
                            })
                            .map(|(k, t)| (*k, t.depth));
                        if let Some((k, is_depth)) = found {
                            if (is_depth == depth_kind) || is_depth {
                                let t = &self.air.targets[&k];
                                let v = if matches!(kid, 1 | 6) { t.array_view } else { t.sample_view };
                                if matches!(kid, 0 | 1 | 5 | 6) {
                                    views.insert(vkey, v);
                                    if !sampled_targets.contains(&k) {
                                        sampled_targets.push(k);
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                    if depth_kind || is_depth_pf(snap.pixel_format) {
                        need_dummy_depth = true;
                        let v = self.dummy_depth_view()?;
                        views.insert(vkey, v);
                        continue;
                    }
                    let shape = shape_of(kid);
                    let fmt = cpu_texture_format(snap.pixel_format);
                    let tkey = (ptr, shape, fmt);
                    let (w, h, dd) = (snap.width as u32, snap.height as u32, snap.depth.max(1) as u32);
                    let stale = self
                        .air
                        .texes
                        .get(&tkey)
                        .is_some_and(|x| x.width != w || x.height != h || x.depth != dd || x.owner.strong_count() == 0);
                    if stale {
                        if let Some(x) = self.air.texes.remove(&tkey) {
                            for v in x.views.values() {
                                (self.f.destroy_image_view)(self.device, *v, std::ptr::null());
                            }
                            (self.f.destroy_image)(self.device, x.image, std::ptr::null());
                            (self.f.free_memory)(self.device, x.memory, std::ptr::null());
                        }
                    }
                    if !self.air.texes.contains_key(&tkey) {
                        let (layers, flags, itype, depth) = match shape {
                            Shape::Cube => (((snap.layers / 6).max(1) * 6) as u32, 0x10, 1, 1),
                            Shape::Volume => (1, 0, 2, dd),
                            Shape::Flat => (snap.layers.max(1) as u32, 0, 1, 1),
                        };
                        let (image, memory) =
                            self.make_image(w, h, depth, layers, fmt, IMG_USAGE_SAMPLED | IMG_USAGE_TRANSFER_DST, flags, itype)?;
                        self.air.texes.insert(
                            tkey,
                            AirTex {
                                owner: Arc::downgrade(&snap.pixels),
                                image,
                                memory,
                                views: HashMap::new(),
                                width: w,
                                height: h,
                                depth,
                                layers,
                                layout: LAYOUT_UNDEFINED,
                                version: 0,
                            },
                        );
                    }
                    let cpu_v = snap.pixels.version();
                    let needs = self.air.texes[&tkey].version != cpu_v;
                    if needs && !tex_uploads.iter().any(|u| u.0 == tkey) {
                        tex_uploads.push((tkey, Arc::clone(&snap.pixels), cpu_v));
                    }
                    let (image, layers) = {
                        let x = &self.air.texes[&tkey];
                        (x.image, x.layers)
                    };
                    let view = match self.air.texes[&tkey].views.get(&kid) {
                        Some(&v) => v,
                        None => {
                            // Plain 2D/3D views see layer 0 only; cube views take 6.
                            let view_layers = match kid {
                                0 | 4 => 1,
                                2 => 6,
                                _ => layers,
                            };
                            let v = self.make_view(image, fmt, view_type_of(kid), ASPECT_COLOR, view_layers)?;
                            self.air.texes.get_mut(&tkey).unwrap().views.insert(kid, v);
                            v
                        }
                    };
                    views.insert(vkey, view);
                    if !sampled_texes.contains(&tkey) {
                        sampled_texes.push(tkey);
                    }
                }
            }
        }

        // ---- Staging for texture / target uploads --------------------------
        let mut up_staged: Vec<u8> = Vec::new();
        let mut tex_up_offsets: Vec<usize> = Vec::new();
        // Each layer's bytes in order; layers missing from the CPU store
        // repeat layer 0.
        for (tkey, pixels, _) in &tex_uploads {
            let x = &self.air.texes[tkey];
            let plane = (x.width * x.height * x.depth) as usize * 4;
            let px = pixels.read().unwrap();
            let off = up_staged.len().next_multiple_of(16);
            up_staged.resize(off, 0);
            for l in 0..x.layers as usize {
                let src = if px.len() >= (l + 1) * plane {
                    &px[l * plane..(l + 1) * plane]
                } else if px.len() >= plane {
                    &px[..plane]
                } else {
                    &px[..]
                };
                let start = up_staged.len();
                up_staged.extend_from_slice(src);
                up_staged.resize(start + plane, 255);
            }
            tex_up_offsets.push(off);
        }
        let mut target_up_offsets: Vec<(usize, u32, u64)> = Vec::new();
        for key in &upload_targets {
            let t = &self.air.targets[key];
            let Some(owner) = t.owner.upgrade() else { continue };
            let bytes = (t.width * t.height) as usize * 4;
            let px = owner.read().unwrap();
            let v = owner.version();
            if px.len() < bytes {
                continue;
            }
            let off = up_staged.len().next_multiple_of(16);
            up_staged.resize(off, 0);
            up_staged.extend_from_slice(&px[..bytes]);
            target_up_offsets.push((off, key.1, v));
            if let Ok(dir) = std::env::var("PEAR_AIR_DUMP_DIR") {
                static UP_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
                let n = UP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut out = format!("P6\n{} {}\n255\n", t.width, t.height).into_bytes();
                for c in px[..bytes].chunks_exact(4) {
                    out.extend_from_slice(&[c[2], c[1], c[0]]);
                }
                let _ = std::fs::write(format!("{dir}/upload{:05}_v{v}_was{}.ppm", n % 100000, t.version), out);
            }
        }
        let white_needed: Vec<u8> = self.air.whites.keys().copied().filter(|k| !self.air.white_ready.contains(k)).collect();
        let white_off = if white_needed.is_empty() {
            None
        } else {
            let off = up_staged.len().next_multiple_of(16);
            up_staged.resize(off, 0);
            up_staged.extend_from_slice(&[255u8; 4]);
            Some(off)
        };
        let mut staging = self.air.staging.take();
        if !up_staged.is_empty() {
            self.ensure_host(&mut staging, up_staged.len(), BUF_USAGE_TRANSFER_SRC)?;
            std::ptr::copy_nonoverlapping(up_staged.as_ptr(), staging.as_ref().unwrap().mapped, up_staged.len());
        }
        let staging_handle = staging.as_ref().map_or(0, |s| s.buffer);
        self.air.staging = staging;

        // ---- Descriptor sets ------------------------------------------------
        (self.f.reset_descriptor_pool)(self.device, self.air.pool, 0);
        let default_sampler = self.air_sampler(&SamplerInfo { min: 1, mag: 1, ..Default::default() })?;
        let mut draw_pipes: Vec<Option<(Pipe, [Handle; 2])>> = Vec::with_capacity(p.draws.len());
        for (di, d) in p.draws.iter().enumerate() {
            let pipe = match self.air_pipeline_for(d, &color_formats, depth_fmt) {
                Ok(pp) => pp,
                Err(e) => {
                    if gpu_trace() {
                        gpu_log(&format!("draw skipped: {e}"));
                    }
                    draw_pipes.push(None);
                    continue;
                }
            };
            let ai = DescriptorSetAllocateInfo {
                s_type: ST_DESCRIPTOR_SET_ALLOCATE,
                p_next: std::ptr::null(),
                descriptor_pool: self.air.pool,
                descriptor_set_count: 2,
                p_set_layouts: pipe.sets.as_ptr(),
            };
            let mut sets = [0u64; 2];
            let rc = (self.f.alloc_descriptor_sets)(self.device, &ai, sets.as_mut_ptr());
            if rc != VK_SUCCESS {
                return Err(format!("vkAllocateDescriptorSets failed ({rc})"));
            }
            let stages: [Option<&Arc<Translated>>; 2] = [Some(&d.prog.vs), d.prog.fs.as_ref()];
            let mut buf_infos: Vec<DescriptorBufferInfo> = Vec::new();
            let mut img_infos: Vec<DescriptorImageInfo> = Vec::new();
            let mut writes: Vec<(usize, u32, u32, bool)> = Vec::new(); // (set, binding, type, is_buffer) with info index order
            for (si, t) in stages.iter().enumerate() {
                let Some(t) = t else { continue };
                for r in &t.resources {
                    match r {
                        Resource::Buffer { slot, binding } => {
                            let s = d.bufs[si].get(slot).and_then(|src| slots.get(&src.key())).unwrap_or(&zero);
                            buf_infos.push(DescriptorBufferInfo { buffer: arena_handle, offset: s.offset as u64, range: s.len as u64 });
                            writes.push((si, *binding, 7, true));
                        }
                        Resource::Texture { slot, binding, .. } => {
                            let kid = match r {
                                Resource::Texture { kind, .. } => kind_id(kind),
                                _ => 0,
                            };
                            let v = match views.get(&((di * 2 + si) * 1000 + *slot as usize, kid)) {
                                Some(&v) => v,
                                None => self.white_view(kid)?,
                            };
                            img_infos.push(DescriptorImageInfo { sampler: 0, image_view: v, image_layout: LAYOUT_SHADER_READ_ONLY });
                            writes.push((si, *binding, 2, false));
                        }
                        Resource::Sampler { slot, binding } => {
                            let info = d.samp[si].get(slot).copied().unwrap_or_default();
                            let h = self.air_sampler(&info).unwrap_or(default_sampler);
                            img_infos.push(DescriptorImageInfo { sampler: h, image_view: 0, image_layout: 0 });
                            writes.push((si, *binding, 0, false));
                        }
                        Resource::ConstSampler { state, binding, compare } => {
                            let h = self.air_sampler(&decode_const_sampler(*state, *compare)).unwrap_or(default_sampler);
                            img_infos.push(DescriptorImageInfo { sampler: h, image_view: 0, image_layout: 0 });
                            writes.push((si, *binding, 0, false));
                        }
                    }
                }
            }
            let (mut bi, mut ii) = (0usize, 0usize);
            let vk_writes: Vec<WriteDescriptorSet> = writes
                .iter()
                .map(|&(si, binding, ty, is_buf)| {
                    let w = WriteDescriptorSet {
                        s_type: ST_WRITE_DESCRIPTOR_SET,
                        p_next: std::ptr::null(),
                        dst_set: sets[si],
                        dst_binding: binding,
                        dst_array_element: 0,
                        descriptor_count: 1,
                        descriptor_type: ty,
                        p_image_info: if is_buf { std::ptr::null() } else { &img_infos[ii] },
                        p_buffer_info: if is_buf { &buf_infos[bi] as *const _ as *const c_void } else { std::ptr::null() },
                        p_texel_buffer_view: std::ptr::null(),
                    };
                    if is_buf {
                        bi += 1;
                    } else {
                        ii += 1;
                    }
                    w
                })
                .collect();
            if !vk_writes.is_empty() {
                (self.f.update_descriptor_sets)(self.device, vk_writes.len() as u32, vk_writes.as_ptr(), 0, std::ptr::null());
            }
            draw_pipes.push(Some((pipe, sets)));
        }

        // ---- Record ------------------------------------------------------------
        let render_pass = self.air_render_pass(&color_formats, depth_fmt, &color_ops, depth_op, stencil_op)?;
        let fbci = FramebufferCreateInfo {
            s_type: ST_FRAMEBUFFER,
            p_next: std::ptr::null(),
            flags: 0,
            render_pass,
            attachment_count: fb_views.len() as u32,
            p_attachments: fb_views.as_ptr(),
            width: fw,
            height: fh,
            layers: 1,
        };
        let mut framebuffer = 0;
        let rc = (self.f.create_framebuffer)(self.device, &fbci, std::ptr::null(), &mut framebuffer);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateFramebuffer failed ({rc})"));
        }
        let cb = self.command_buffer;
        (self.f.reset_command_buffer)(cb, 0);
        let bi = CommandBufferBeginInfo {
            s_type: ST_COMMAND_BUFFER_BEGIN,
            p_next: std::ptr::null(),
            flags: 1,
            p_inheritance_info: std::ptr::null(),
        };
        (self.f.begin_command_buffer)(cb, &bi);

        // Uploads.
        if let Some(off) = white_off {
            for k in &white_needed {
                let (image, _, _) = self.air.whites[k];
                let layers = if shape_of(*k) == Shape::Cube { 6 } else { 1 };
                self.transition(image, ASPECT_COLOR, layers, LAYOUT_UNDEFINED, LAYOUT_TRANSFER_DST);
                for l in 0..layers {
                    let region = BufferImageCopy {
                        buffer_offset: off as u64,
                        buffer_row_length: 0,
                        buffer_image_height: 0,
                        image_subresource: SubresourceLayers { aspect_mask: ASPECT_COLOR, mip_level: 0, base_array_layer: l, layer_count: 1 },
                        image_offset: Offset3D::default(),
                        image_extent: Extent3D { width: 1, height: 1, depth: 1 },
                    };
                    (self.f.cmd_copy_buffer_to_image)(cb, staging_handle, image, LAYOUT_TRANSFER_DST, 1, &region);
                }
                self.transition(image, ASPECT_COLOR, layers, LAYOUT_TRANSFER_DST, LAYOUT_SHADER_READ_ONLY);
                self.air.white_ready.insert(*k);
            }
        }
        if need_dummy_depth {
            if let Some((image, _, _, ready)) = self.air.dummy_depth.as_mut() {
                if !*ready {
                    let img = *image;
                    *ready = true;
                    self.transition(img, ASPECT_DEPTH, 1, LAYOUT_UNDEFINED, LAYOUT_TRANSFER_DST);
                    let r = range(ASPECT_DEPTH, 1);
                    let v = [1.0f32.to_bits(), 0];
                    (self.f.cmd_clear_depth_stencil_image)(cb, img, LAYOUT_TRANSFER_DST, &v, 1, &r);
                    self.transition(img, ASPECT_DEPTH, 1, LAYOUT_TRANSFER_DST, LAYOUT_SHADER_READ_ONLY);
                }
            }
        }
        for (i, (tkey, _, _)) in tex_uploads.iter().enumerate() {
            let x = &self.air.texes[tkey];
            self.transition(x.image, ASPECT_COLOR, x.layers, LAYOUT_UNDEFINED, LAYOUT_TRANSFER_DST);
            let plane = (x.width * x.height * x.depth) as u64 * 4;
            for l in 0..x.layers {
                let region = BufferImageCopy {
                    buffer_offset: tex_up_offsets[i] as u64 + l as u64 * plane,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: SubresourceLayers { aspect_mask: ASPECT_COLOR, mip_level: 0, base_array_layer: l, layer_count: 1 },
                    image_offset: Offset3D::default(),
                    image_extent: Extent3D { width: x.width, height: x.height, depth: x.depth },
                };
                (self.f.cmd_copy_buffer_to_image)(cb, staging_handle, x.image, LAYOUT_TRANSFER_DST, 1, &region);
            }
            self.air.texes.get_mut(tkey).unwrap().layout = LAYOUT_TRANSFER_DST;
        }
        for (i, key) in upload_targets.iter().enumerate() {
            let Some(&(off, _, _)) = target_up_offsets.get(i) else { continue };
            let t = &self.air.targets[key];
            self.transition(t.image, t.aspect, 1, t.layout, LAYOUT_TRANSFER_DST);
            let region = BufferImageCopy {
                buffer_offset: off as u64,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: COLOR_LAYERS,
                image_offset: Offset3D::default(),
                image_extent: Extent3D { width: t.width, height: t.height, depth: 1 },
            };
            (self.f.cmd_copy_buffer_to_image)(cb, staging_handle, t.image, LAYOUT_TRANSFER_DST, 1, &region);
            self.air.targets.get_mut(key).unwrap().layout = LAYOUT_TRANSFER_DST;
        }
        // Layouts for this pass.
        for k in &sampled_texes {
            let x = self.air.texes.get_mut(k).unwrap();
            if x.layout != LAYOUT_SHADER_READ_ONLY {
                let (img, layers, old) = (x.image, x.layers, x.layout);
                x.layout = LAYOUT_SHADER_READ_ONLY;
                self.transition(img, ASPECT_COLOR, layers, old, LAYOUT_SHADER_READ_ONLY);
            }
        }
        for k in &sampled_targets {
            let t = self.air.targets.get_mut(k).unwrap();
            if t.layout != LAYOUT_SHADER_READ_ONLY {
                let (img, aspect, old) = (t.image, t.aspect, t.layout);
                t.layout = LAYOUT_SHADER_READ_ONLY;
                self.transition(img, aspect, 1, old, LAYOUT_SHADER_READ_ONLY);
            }
        }
        for k in color_keys.iter().flatten().chain(depth_key.iter()) {
            let t = self.air.targets.get_mut(k).unwrap();
            let want = if t.depth { LAYOUT_DEPTH_ATTACHMENT } else { LAYOUT_COLOR_ATTACHMENT };
            let (img, aspect, old) = (t.image, t.aspect, t.layout);
            t.layout = want;
            self.transition(img, aspect, 1, old, want);
        }

        let rbi = RenderPassBeginInfo {
            s_type: ST_RENDER_PASS_BEGIN,
            p_next: std::ptr::null(),
            render_pass,
            framebuffer,
            render_area: Rect2D { x: 0, y: 0, width: fw, height: fh },
            clear_value_count: clears.len() as u32,
            p_clear_values: clears.as_ptr() as *const c_void,
        };
        (self.f.cmd_begin_render_pass)(cb, &rbi, 0);
        let mut drawn = 0usize;
        if std::env::var("PEAR_AIR_DRAWS").is_ok() {
            for d in &p.draws {
                let texs: Vec<String> = d.tex[1].iter().map(|(k, t)| format!("t{k}:{}x{}/pf{}", t.width, t.height, t.pixel_format)).collect();
                gpu_log(&format!(
                    "  draw pso={:#x} prim={} n={} inst={} idx={} vp={:?} sc={:?} tex=[{}]",
                    d.pso,
                    d.args.ptype,
                    d.args.count,
                    d.args.instances,
                    d.args.index.is_some(),
                    d.viewport.map(|v| (v.origin_x, v.origin_y, v.width, v.height)),
                    d.scissor,
                    texs.join(" ")
                ));
            }
        }
        for (d, dp) in p.draws.iter().zip(&draw_pipes) {
            let Some((pipe, sets)) = dp else { continue };
            (self.f.cmd_bind_pipeline)(cb, 0, pipe.pipeline);
            let vp = d.viewport.map_or(
                Viewport { x: 0.0, y: 0.0, width: fw as f32, height: fh as f32, min_depth: 0.0, max_depth: 1.0 },
                |v| Viewport {
                    x: v.origin_x as f32,
                    y: v.origin_y as f32,
                    width: (v.width as f32).max(1.0),
                    height: (v.height as f32).max(1.0),
                    min_depth: v.znear as f32,
                    max_depth: v.zfar as f32,
                },
            );
            (self.f.cmd_set_viewport)(cb, 0, 1, &vp);
            let sc = match d.scissor {
                Some([x, y, w, h]) => {
                    let x0 = (x as u32).min(fw);
                    let y0 = (y as u32).min(fh);
                    Rect2D { x: x0 as i32, y: y0 as i32, width: (w as u32).min(fw - x0), height: (h as u32).min(fh - y0) }
                }
                None => Rect2D { x: 0, y: 0, width: fw, height: fh },
            };
            (self.f.cmd_set_scissor)(cb, 0, 1, &sc);
            (self.f.cmd_set_stencil_reference)(cb, 3, d.stencil_ref);
            (self.f.cmd_bind_descriptor_sets)(cb, 0, pipe.layout, 0, 2, sets.as_ptr(), 0, std::ptr::null());
            let (vbs, _) = vertex_layout(&d.prog);
            for (binding, _, _) in vbs {
                let off = d
                    .vbufs
                    .get(&(binding as usize))
                    .and_then(|s| {
                        let extra = if let BufSrc::Buf(_, o) = s { *o } else { 0 };
                        let w = match s {
                            BufSrc::Buf(id, _) => BufSrc::Buf(*id, 0),
                            other => other.clone(),
                        };
                        slots.get(&w.key()).filter(|sl| extra < sl.len).map(|sl| sl.offset + extra)
                    })
                    .unwrap_or(zero.offset);
                let o = off as u64;
                (self.f.cmd_bind_vertex_buffers)(cb, binding, 1, &arena_handle, &o);
            }
            let instances = d.args.instances.max(1) as u32;
            match d.args.index {
                Some((ib, ioff, itype)) => {
                    let Some(s) = slots.get(&BufKey::Buf(ib, 0)) else { continue };
                    let isize_bytes = if itype == 0 { 2 } else { 4 };
                    let available = s.len.saturating_sub(ioff) / isize_bytes;
                    let count = d.args.count.min(available) as u32;
                    if count == 0 {
                        continue;
                    }
                    (self.f.cmd_bind_index_buffer)(cb, arena_handle, (s.offset + ioff) as u64, itype as u32);
                    (self.f.cmd_draw_indexed)(cb, count, instances, 0, d.args.base_vertex as i32, d.args.base_instance as u32);
                }
                None => {
                    if d.args.count == 0 {
                        continue;
                    }
                    (self.f.cmd_draw)(cb, d.args.count as u32, instances, d.args.start as u32, d.args.base_instance as u32);
                }
            }
            drawn += 1;
        }
        (self.f.cmd_end_render_pass)(cb);

        // Readback of colour targets.
        let mut readbacks: Vec<((usize, u32), usize)> = Vec::new();
        let mut rb_size = 0usize;
        static PASS_SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let seq = PASS_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dump_dir = std::env::var("PEAR_AIR_DUMP_DIR").ok().filter(|_| {
            let from: usize = std::env::var("PEAR_AIR_DUMP_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
            seq >= from && seq < from + 64
        });
        for k in color_keys.iter().flatten() {
            let t = &self.air.targets[k];
            // Colour targets are copied to the CPU lazily (`sync_to_cpu`);
            // only the debug dump reads them back here.
            if dump_dir.is_none() || texel_bytes(t.format).is_none() {
                continue;
            }
            let bpp = match t.format {
                FMT_R16G16B16A16_SFLOAT => 8,
                _ => 4,
            };
            let off = rb_size.next_multiple_of(16);
            rb_size = off + (t.width * t.height) as usize * bpp;
            readbacks.push((*k, off));
        }
        let mut readback = self.air.readback.take();
        if rb_size > 0 {
            self.ensure_host(&mut readback, rb_size, BUF_USAGE_TRANSFER_DST)?;
            for (k, off) in &readbacks {
                let t = self.air.targets.get_mut(k).unwrap();
                let (img, aspect, old) = (t.image, t.aspect, t.layout);
                t.layout = LAYOUT_TRANSFER_SRC;
                let (w, h) = (t.width, t.height);
                self.transition(img, aspect, 1, old, LAYOUT_TRANSFER_SRC);
                let region = BufferImageCopy {
                    buffer_offset: *off as u64,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: COLOR_LAYERS,
                    image_offset: Offset3D::default(),
                    image_extent: Extent3D { width: w, height: h, depth: 1 },
                };
                (self.f.cmd_copy_image_to_buffer)(cb, img, LAYOUT_TRANSFER_SRC, readback.as_ref().unwrap().buffer, 1, &region);
            }
            let mb = MemoryBarrier { s_type: ST_MEMORY_BARRIER, p_next: std::ptr::null(), src_access_mask: ACCESS_TRANSFER_WRITE, dst_access_mask: ACCESS_HOST_READ };
            (self.f.cmd_pipeline_barrier)(cb, STAGE_TRANSFER, STAGE_HOST, 0, 1, &mb as *const _ as *const c_void, 0, std::ptr::null(), 0, std::ptr::null());
        }
        (self.f.end_command_buffer)(cb);
        let submit = {
            let _q = self.ctx.lock_queue();
            let si = SubmitInfo {
                s_type: ST_SUBMIT_INFO,
                p_next: std::ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: std::ptr::null(),
                p_wait_dst_stage_mask: std::ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &cb,
                signal_semaphore_count: 0,
                p_signal_semaphores: std::ptr::null(),
            };
            (self.f.queue_submit)(self.queue, 1, &si, self.fence)
        };
        let wait = if submit == VK_SUCCESS { (self.f.wait_for_fences)(self.device, 1, &self.fence, 1, 5_000_000_000) } else { submit };
        (self.f.reset_fences)(self.device, 1, &self.fence);
        (self.f.destroy_framebuffer)(self.device, framebuffer, std::ptr::null());
        if wait != VK_SUCCESS {
            self.air.readback = readback;
            return Err(format!("submit/wait failed ({wait})"));
        }

        // ---- Post: versions and CPU copies ---------------------------------
        for (tkey, _, v) in &tex_uploads {
            if let Some(x) = self.air.texes.get_mut(tkey) {
                x.version = *v;
            }
        }
        for (i, key) in upload_targets.iter().enumerate() {
            if let (Some(&(_, _, v)), Some(t)) = (target_up_offsets.get(i), self.air.targets.get_mut(key)) {
                t.version = v;
            }
        }
        for k in color_keys.iter().flatten().chain(depth_key.iter()) {
            if let Some(t) = self.air.targets.get_mut(k) {
                t.fresh = false;
                if !t.depth {
                    t.dirty = true;
                }
            }
        }
        if let (Some(rb), Some(dir)) = (readback.as_ref(), dump_dir.as_ref()) {
            for (ci, (k, off)) in readbacks.iter().enumerate() {
                let t = &self.air.targets[k];
                let n = (t.width * t.height) as usize;
                let bpp = if t.format == FMT_R16G16B16A16_SFLOAT { 8 } else { 4 };
                let src = std::slice::from_raw_parts(rb.mapped.add(*off), n * bpp);
                let mut rgb = Vec::with_capacity(n * 3);
                for i in 0..n {
                    let px = &src[i * bpp..i * bpp + bpp];
                    let f = |x: f32| (x.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    let (r, g, b) = match t.format {
                        44 | 50 => (px[2], px[1], px[0]),
                        FMT_R16G16B16A16_SFLOAT => (
                            f(half_to_f32(u16::from_le_bytes([px[0], px[1]]))),
                            f(half_to_f32(u16::from_le_bytes([px[2], px[3]]))),
                            f(half_to_f32(u16::from_le_bytes([px[4], px[5]]))),
                        ),
                        122 => {
                            let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                            let uf = |bits: u32, mbits: u32| {
                                let e = (bits >> mbits) as i32;
                                let m = (bits & ((1 << mbits) - 1)) as f32;
                                if e == 0 { m / (1 << mbits) as f32 * 2f32.powi(-14) } else { (1.0 + m / (1 << mbits) as f32) * 2f32.powi(e - 15) }
                            };
                            (f(uf(v & 0x7FF, 6)), f(uf((v >> 11) & 0x7FF, 6)), f(uf((v >> 22) & 0x3FF, 5)))
                        }
                        64 => {
                            let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                            ((((v & 0x3FF) * 255) / 1023) as u8, ((((v >> 10) & 0x3FF) * 255) / 1023) as u8, ((((v >> 20) & 0x3FF) * 255) / 1023) as u8)
                        }
                        100 => {
                            let x = f(f32::from_le_bytes([px[0], px[1], px[2], px[3]]));
                            (x, x, x)
                        }
                        _ => (px[0], px[1], px[2]),
                    };
                    rgb.extend_from_slice(&[r, g, b]);
                }
                let mut out = format!("P6\n{} {}\n255\n", t.width, t.height).into_bytes();
                out.extend(rgb);
                let _ = std::fs::write(format!("{dir}/pass{seq:05}_c{ci}_{}x{}_f{}.ppm", t.width, t.height, t.format), out);
            }
        }
        self.air.readback = readback;
        if gpu_trace() {
            gpu_log(&format!(
                "AIR pass {fw}x{fh} colors={:?} depth={depth_fmt}: drew {drawn}/{} (uploads {} tex, {} targets, arena {} KB)",
                color_formats,
                p.draws.len(),
                tex_uploads.len(),
                upload_targets.len(),
                staged.len() / 1024
            ));
        }
        Ok(())
    }
}

/// Decode one texel of a colour target format to RGBA floats.
fn decode_texel(format: u32, px: &[u8]) -> [f32; 4] {
    let u32le = |o: usize| u32::from_le_bytes([px[o], px[o + 1], px[o + 2], px[o + 3]]);
    match format {
        FMT_R16G16B16A16_SFLOAT => [
            half_to_f32(u16::from_le_bytes([px[0], px[1]])),
            half_to_f32(u16::from_le_bytes([px[2], px[3]])),
            half_to_f32(u16::from_le_bytes([px[4], px[5]])),
            half_to_f32(u16::from_le_bytes([px[6], px[7]])),
        ],
        122 => {
            let v = u32le(0);
            let uf = |bits: u32, mbits: u32| {
                let e = (bits >> mbits) as i32;
                let m = (bits & ((1 << mbits) - 1)) as f32 / (1 << mbits) as f32;
                if e == 0 { m * 2f32.powi(-14) } else { (1.0 + m) * 2f32.powi(e - 15) }
            };
            [uf(v & 0x7FF, 6), uf((v >> 11) & 0x7FF, 6), uf((v >> 22) & 0x3FF, 5), 1.0]
        }
        64 | 58 => {
            let v = u32le(0);
            let c = |s: u32| ((v >> s) & 0x3FF) as f32 / 1023.0;
            let a = (v >> 30) as f32 / 3.0;
            if format == 64 { [c(0), c(10), c(20), a] } else { [c(20), c(10), c(0), a] }
        }
        100 => {
            let x = f32::from_le_bytes([px[0], px[1], px[2], px[3]]);
            [x, x, x, 1.0]
        }
        76 => {
            let x = half_to_f32(u16::from_le_bytes([px[0], px[1]]));
            [x, x, x, 1.0]
        }
        83 => [half_to_f32(u16::from_le_bytes([px[0], px[1]])), half_to_f32(u16::from_le_bytes([px[2], px[3]])), 0.0, 1.0],
        44 | 50 => [px[2] as f32 / 255.0, px[1] as f32 / 255.0, px[0] as f32 / 255.0, px[3] as f32 / 255.0],
        _ => [px[0] as f32 / 255.0, px[1] as f32 / 255.0, px[2] as f32 / 255.0, px[3] as f32 / 255.0],
    }
}

fn texel_bytes(format: u32) -> Option<usize> {
    Some(match format {
        FMT_R16G16B16A16_SFLOAT => 8,
        122 | 64 | 58 | 100 | 37 | 43 | 44 | 50 | 83 => 4,
        76 => 2,
        _ => return None,
    })
}

/// The CPU just overwrote a texture completely (e.g. a clear): its GPU
/// copies are no longer authoritative.
pub(crate) fn discard_gpu_copy(pixels: &Arc<TexPixels>) {
    let ptr = Arc::as_ptr(pixels) as usize;
    let Some(r) = renderer() else { return };
    let mut r = r.lock().unwrap();
    for (k, t) in r.air.targets.iter_mut() {
        if k.0 == ptr && !t.depth {
            t.dirty = false;
        }
    }
}

/// Bring the CPU bytes of a texture up to date with GPU-only render
/// output before a CPU reader (blit, `getBytes`, buffer copy) uses them.
pub(crate) fn sync_to_cpu(pixels: &Arc<TexPixels>, bgra: bool) {
    let ptr = Arc::as_ptr(pixels) as usize;
    let Some(r) = renderer() else { return };
    let mut r = r.lock().unwrap();
    let keys: Vec<(usize, u32)> = r.air.targets.iter().filter(|(k, t)| k.0 == ptr && t.dirty && !t.depth).map(|(k, _)| *k).collect();
    for k in keys {
        if let Err(e) = unsafe { r.air_sync_target(k, bgra) } {
            gpu_log(&format!("GPU→CPU sync failed: {e}"));
        }
    }
}

impl GpuRenderer {
    unsafe fn air_sync_target(&mut self, key: (usize, u32), bgra: bool) -> Result<(), String> {
        let (image, aspect, layout, w, h, format, owner) = {
            let t = &self.air.targets[&key];
            (t.image, t.aspect, t.layout, t.width, t.height, t.format, t.owner.upgrade())
        };
        let Some(owner) = owner else { return Ok(()) };
        let Some(bpp) = texel_bytes(format) else {
            self.air.targets.get_mut(&key).unwrap().dirty = false;
            return Ok(());
        };
        let size = (w * h) as usize * bpp;
        let mut rb = self.air.readback.take();
        self.ensure_host(&mut rb, size, BUF_USAGE_TRANSFER_DST)?;
        let cb = self.command_buffer;
        (self.f.reset_command_buffer)(cb, 0);
        let bi = CommandBufferBeginInfo { s_type: ST_COMMAND_BUFFER_BEGIN, p_next: std::ptr::null(), flags: 1, p_inheritance_info: std::ptr::null() };
        (self.f.begin_command_buffer)(cb, &bi);
        self.transition(image, aspect, 1, layout, LAYOUT_TRANSFER_SRC);
        let region = BufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: 0,
            buffer_image_height: 0,
            image_subresource: COLOR_LAYERS,
            image_offset: Offset3D::default(),
            image_extent: Extent3D { width: w, height: h, depth: 1 },
        };
        (self.f.cmd_copy_image_to_buffer)(cb, image, LAYOUT_TRANSFER_SRC, rb.as_ref().unwrap().buffer, 1, &region);
        let mb = MemoryBarrier { s_type: ST_MEMORY_BARRIER, p_next: std::ptr::null(), src_access_mask: ACCESS_TRANSFER_WRITE, dst_access_mask: ACCESS_HOST_READ };
        (self.f.cmd_pipeline_barrier)(cb, STAGE_TRANSFER, STAGE_HOST, 0, 1, &mb as *const _ as *const c_void, 0, std::ptr::null(), 0, std::ptr::null());
        (self.f.end_command_buffer)(cb);
        let rc = {
            let _q = self.ctx.lock_queue();
            let si = SubmitInfo {
                s_type: ST_SUBMIT_INFO,
                p_next: std::ptr::null(),
                wait_semaphore_count: 0,
                p_wait_semaphores: std::ptr::null(),
                p_wait_dst_stage_mask: std::ptr::null(),
                command_buffer_count: 1,
                p_command_buffers: &cb,
                signal_semaphore_count: 0,
                p_signal_semaphores: std::ptr::null(),
            };
            (self.f.queue_submit)(self.queue, 1, &si, self.fence)
        };
        let wait = if rc == VK_SUCCESS { (self.f.wait_for_fences)(self.device, 1, &self.fence, 1, 5_000_000_000) } else { rc };
        (self.f.reset_fences)(self.device, 1, &self.fence);
        {
            let t = self.air.targets.get_mut(&key).unwrap();
            t.layout = LAYOUT_TRANSFER_SRC;
        }
        if wait != VK_SUCCESS {
            self.air.readback = rb;
            return Err(format!("submit/wait failed ({wait})"));
        }
        let n = (w * h) as usize;
        let src = std::slice::from_raw_parts(rb.as_ref().unwrap().mapped, size);
        let new_v = {
            let mut px = owner.write().unwrap();
            if px.len() >= n * 4 {
                let q = |x: f32| (x.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                let raw = matches!((format, bgra), (44 | 50, true) | (37 | 43, false));
                if raw {
                    px[..n * 4].copy_from_slice(&src[..n * 4]);
                }
                for i in (0..n).filter(|_| !raw) {
                    let c = decode_texel(format, &src[i * bpp..i * bpp + bpp]);
                    let o = &mut px[i * 4..i * 4 + 4];
                    if bgra {
                        o.copy_from_slice(&[q(c[2]), q(c[1]), q(c[0]), q(c[3])]);
                    } else {
                        o.copy_from_slice(&[q(c[0]), q(c[1]), q(c[2]), q(c[3])]);
                    }
                }
            }
            drop(px);
            owner.version()
        };
        self.air.readback = rb;
        let t = self.air.targets.get_mut(&key).unwrap();
        t.dirty = false;
        t.version = new_v;
        Ok(())
    }
}

fn half_to_f32(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = ((h >> 10) & 0x1F) as i32;
    let man = (h & 0x3FF) as f32;
    if exp == 0 {
        sign * man * 2f32.powi(-24)
    } else if exp == 31 {
        if man == 0.0 {
            sign * f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        sign * (1.0 + man / 1024.0) * 2f32.powi(exp - 15)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metal_write_mask_maps_to_vulkan() {
        assert_eq!(write_mask(0xF), 0xF);
        assert_eq!(write_mask(8), 1); // red
        assert_eq!(write_mask(1), 8); // alpha
    }

    #[test]
    fn const_sampler_words_decode() {
        let s = decode_const_sampler(0x807bff0000080a92, false);
        assert_eq!((s.s, s.t, s.r), (2, 2, 2)); // repeat
        assert_eq!((s.mag, s.min, s.mip), (1, 1, 0));
        let c = decode_const_sampler(0x807bff0000040a49, true);
        assert_eq!((c.s, c.compare), (0, 6));
    }

    #[test]
    fn half_conversion() {
        assert_eq!(half_to_f32(0x3C00), 1.0);
        assert_eq!(half_to_f32(0x0000), 0.0);
        assert_eq!(half_to_f32(0xC000), -2.0);
    }
}
