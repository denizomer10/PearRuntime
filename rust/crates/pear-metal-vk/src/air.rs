//! Clean-room Metal AIR → SPIR-V (Vulkan) shader translator.
//!
//! Input is a [`bitcode::Module`] decoded from an `MTLB` function payload.
//! Entry points are found through the `air.vertex` / `air.fragment` named
//! metadata; their argument/return descriptors become Vulkan interface
//! variables and descriptor bindings.
//!
//! Translation scheme:
//! * Buffers (`air.buffer`) become `StorageBuffer` blocks wrapping a runtime
//!   array of the pointee type (explicit Metal layout via `Offset` /
//!   `ArrayStride`), so every typed GEP maps onto `OpAccessChain`.
//! * `half` stays 16-bit (`Float16`, `StorageBuffer16BitAccess`); stage
//!   interface variables are 32-bit and converted at the boundary.
//! * Single-block functions translate straight to SSA. Multi-block functions
//!   use a loop + switch dispatcher (one case per LLVM block, phis and
//!   cross-block values in Function variables), which is valid structured
//!   control flow for any CFG, loops included.
//! * Metal clip space has +Y up; the vertex position's Y is negated.
//!
//! Descriptor layout (set 0 = vertex stage, set 1 = fragment stage):
//! textures at binding `slot`, samplers at `32 + slot`, buffers at
//! `48 + slot`, constexpr samplers at `80 + n`.

use crate::bitcode::{self, BinOp, Const, Function, Inst, Module, Op, Type, TypeId, ValueId, ValueKind};
use std::collections::HashMap;

pub const BINDING_SAMPLER_BASE: u32 = 32;
pub const BINDING_BUFFER_BASE: u32 = 48;
pub const BINDING_CONST_SAMPLER_BASE: u32 = 80;

// ---------------------------------------------------------------------------
// Reflection.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Vertex,
    Fragment,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TexKind {
    Tex2D,
    Tex2DArray,
    Tex2DMS,
    Tex3D,
    Cube,
    CubeArray,
    Depth2D,
    Depth2DArray,
    DepthCube,
    Other(String),
}

#[derive(Clone, Debug)]
pub enum ArgKind {
    Buffer { slot: u32, writable: bool },
    VertexInput { location: u32 },
    StageIn { user: String, flat: bool, centroid: bool, no_perspective: bool },
    Position,
    FrontFacing,
    VertexId,
    InstanceId,
    Texture { slot: u32, kind: TexKind, write: bool },
    Sampler { slot: u32 },
    Unsupported(String),
}

#[derive(Clone, Debug)]
pub enum OutKind {
    Position,
    PointSize,
    Varying(String),
    RenderTarget(u32),
    Depth,
    ClipDistance,
    Unsupported(String),
}

#[derive(Clone, Debug)]
pub struct EntryInfo {
    pub stage: Stage,
    pub function: usize,
    pub args: Vec<ArgKind>,
    pub outputs: Vec<OutKind>,
}

fn md_strings(m: &Module, node: &[Option<u32>]) -> Vec<String> {
    node.iter().filter_map(|x| x.and_then(|i| m.md_str(i)).map(str::to_string)).collect()
}

/// Integer value following key `key` in an AIR descriptor node.
fn md_after_int(m: &Module, node: &[Option<u32>], key: &str) -> Option<i64> {
    let pos = node.iter().position(|x| x.and_then(|i| m.md_str(i)) == Some(key))?;
    node.get(pos + 1)?.and_then(|i| m.md_int(i))
}

fn md_after_str<'a>(m: &'a Module, node: &[Option<u32>], key: &str) -> Option<&'a str> {
    let pos = node.iter().position(|x| x.and_then(|i| m.md_str(i)) == Some(key))?;
    node.get(pos + 1)?.and_then(|i| m.md_str(i))
}

fn tex_kind_from_type(m: &Module, ty: TypeId) -> TexKind {
    let name = match m.ty(ty) {
        Type::Ptr { pointee: Some(p), .. } => match m.ty(*p) {
            Type::Opaque(Some(n)) => n.clone(),
            Type::Struct { name: Some(n), .. } => n.clone(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let n = name.trim_start_matches("struct.").trim_start_matches('_').trim_end_matches("_t");
    match n {
        "texture_2d" => TexKind::Tex2D,
        "texture_2d_array" => TexKind::Tex2DArray,
        "texture_2d_ms" => TexKind::Tex2DMS,
        "texture_3d" => TexKind::Tex3D,
        "texture_cube" => TexKind::Cube,
        "texture_cube_array" => TexKind::CubeArray,
        "depth_2d" => TexKind::Depth2D,
        "depth_2d_array" => TexKind::Depth2DArray,
        "depth_cube" => TexKind::DepthCube,
        other => TexKind::Other(other.to_string()),
    }
}

/// Find the AIR entry points of a module.
pub fn entry_points(m: &Module) -> Vec<EntryInfo> {
    let mut out = Vec::new();
    for (key, stage) in [("air.vertex", Stage::Vertex), ("air.fragment", Stage::Fragment)] {
        let Some(nodes) = m.named_metadata.get(key) else { continue };
        for &n in nodes {
            let Some(node) = m.md_node(n) else { continue };
            let Some(fv) = node.first().copied().flatten().and_then(|i| m.md_value(i)) else { continue };
            let Some(fi) = m.functions.iter().position(|f| f.value_id == fv) else { continue };
            let f = &m.functions[fi];
            let params = match m.ty(f.fn_ty) {
                Type::Function { params, .. } => params.clone(),
                _ => continue,
            };
            let outputs_node = node.get(1).copied().flatten().and_then(|i| m.md_node(i)).unwrap_or(&[]);
            let inputs_node = node.get(2).copied().flatten().and_then(|i| m.md_node(i)).unwrap_or(&[]);
            let mut outputs = Vec::new();
            for o in outputs_node.iter().filter_map(|x| x.and_then(|i| m.md_node(i))) {
                let s = md_strings(m, o);
                let first = s.first().map(String::as_str).unwrap_or("");
                outputs.push(match first {
                    "air.position" => OutKind::Position,
                    "air.point_size" => OutKind::PointSize,
                    "air.vertex_output" => OutKind::Varying(s.get(1).cloned().unwrap_or_default()),
                    "air.render_target" => {
                        OutKind::RenderTarget(o.get(1).copied().flatten().and_then(|i| m.md_int(i)).unwrap_or(0) as u32)
                    }
                    "air.depth" => OutKind::Depth,
                    "air.clip_distance" => OutKind::ClipDistance,
                    other => OutKind::Unsupported(other.to_string()),
                });
            }
            let mut args: Vec<ArgKind> = vec![ArgKind::Unsupported("missing".into()); params.len()];
            for a in inputs_node.iter().filter_map(|x| x.and_then(|i| m.md_node(i))) {
                let Some(idx) = a.first().copied().flatten().and_then(|i| m.md_int(i)) else { continue };
                let s = md_strings(m, a);
                let kind_s = s.first().map(String::as_str).unwrap_or("");
                let slot = md_after_int(m, a, "air.location_index").unwrap_or(0) as u32;
                let kind = match kind_s {
                    "air.buffer" => ArgKind::Buffer {
                        slot,
                        writable: s.iter().any(|x| x == "air.read_write" || x == "air.write"),
                    },
                    "air.vertex_input" => ArgKind::VertexInput { location: slot },
                    "air.fragment_input" => ArgKind::StageIn {
                        user: s.get(1).cloned().unwrap_or_default(),
                        flat: s.iter().any(|x| x == "air.flat"),
                        centroid: s.iter().any(|x| x == "air.centroid"),
                        no_perspective: s.iter().any(|x| x == "air.no_perspective"),
                    },
                    "air.position" => ArgKind::Position,
                    "air.front_facing" => ArgKind::FrontFacing,
                    "air.vertex_id" => ArgKind::VertexId,
                    "air.instance_id" => ArgKind::InstanceId,
                    "air.texture" => ArgKind::Texture {
                        slot,
                        kind: tex_kind_from_type(m, params[idx as usize]),
                        write: md_after_str(m, a, "air.access").is_some_and(|x| x != "sample" && x != "read")
                            || s.iter().any(|x| x == "air.write" || x == "air.read_write"),
                    },
                    "air.sampler" => ArgKind::Sampler { slot },
                    other => ArgKind::Unsupported(other.to_string()),
                };
                if let Some(slot) = args.get_mut(idx as usize) {
                    *slot = kind;
                }
            }
            out.push(EntryInfo { stage, function: fi, args, outputs });
        }
    }
    out
}

/// Stable location for a user varying name, shared by both stages.
pub fn varying_location(user: &str) -> u32 {
    let name = user.trim_start_matches("user(").trim_end_matches(')').to_ascii_uppercase();
    let split = name.find(|c: char| c.is_ascii_digit()).unwrap_or(name.len());
    let (base, num) = name.split_at(split);
    let n: u32 = num.parse().unwrap_or(0);
    match base {
        "TEXCOORD" if n < 16 => n,
        "COLOR" if n < 2 => 16 + n,
        "NORMAL" => 18,
        "TANGENT" => 19,
        _ => {
            // Remaining names: hash into 20..31.
            let h = name.bytes().fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
            20 + h % 12
        }
    }
}

// ---------------------------------------------------------------------------
// Translation result.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Resource {
    Buffer { slot: u32, binding: u32 },
    Texture { slot: u32, binding: u32, kind: TexKind },
    Sampler { slot: u32, binding: u32 },
    /// Constexpr sampler: raw AIR state word.
    ConstSampler { state: u64, binding: u32, compare: bool },
}

#[derive(Clone, Debug)]
pub struct VertexInputInfo {
    pub location: u32,
    /// Component count and whether the shader reads it as integer.
    pub components: u32,
    pub integer: bool,
}

#[derive(Clone, Debug)]
pub struct Translated {
    pub stage: Stage,
    pub spirv: Vec<u32>,
    pub set: u32,
    pub resources: Vec<Resource>,
    pub vertex_inputs: Vec<VertexInputInfo>,
    /// Render targets written by a fragment shader.
    pub render_targets: Vec<u32>,
    /// Fragment stage inputs: (location, components, integer).
    pub stage_inputs: Vec<(u32, u32, bool)>,
    pub uses_float16: bool,
    pub uses_int16: bool,
}

// ---------------------------------------------------------------------------
// SPIR-V module builder with sections and deduplication.
// ---------------------------------------------------------------------------

mod op {
    pub const UNDEF: u16 = 1;
    pub const NAME: u16 = 5;
    pub const EXT_INST_IMPORT: u16 = 11;
    pub const EXT_INST: u16 = 12;
    pub const MEMORY_MODEL: u16 = 14;
    pub const ENTRY_POINT: u16 = 15;
    pub const EXECUTION_MODE: u16 = 16;
    pub const CAPABILITY: u16 = 17;
    pub const TYPE_VOID: u16 = 19;
    pub const TYPE_BOOL: u16 = 20;
    pub const TYPE_INT: u16 = 21;
    pub const TYPE_FLOAT: u16 = 22;
    pub const TYPE_VECTOR: u16 = 23;
    pub const TYPE_IMAGE: u16 = 25;
    pub const TYPE_SAMPLER: u16 = 26;
    pub const TYPE_SAMPLED_IMAGE: u16 = 27;
    pub const TYPE_ARRAY: u16 = 28;
    pub const TYPE_RUNTIME_ARRAY: u16 = 29;
    pub const TYPE_STRUCT: u16 = 30;
    pub const TYPE_POINTER: u16 = 32;
    pub const TYPE_FUNCTION: u16 = 33;
    pub const CONSTANT_TRUE: u16 = 41;
    pub const CONSTANT_FALSE: u16 = 42;
    pub const CONSTANT: u16 = 43;
    pub const CONSTANT_COMPOSITE: u16 = 44;
    pub const CONSTANT_NULL: u16 = 46;
    pub const FUNCTION: u16 = 54;
    pub const FUNCTION_PARAMETER: u16 = 55;
    pub const FUNCTION_END: u16 = 56;
    pub const FUNCTION_CALL: u16 = 57;
    pub const VARIABLE: u16 = 59;
    pub const LOAD: u16 = 61;
    pub const STORE: u16 = 62;
    pub const ACCESS_CHAIN: u16 = 65;
    pub const DECORATE: u16 = 71;
    pub const MEMBER_DECORATE: u16 = 72;
    pub const VECTOR_EXTRACT_DYNAMIC: u16 = 77;
    pub const VECTOR_INSERT_DYNAMIC: u16 = 78;
    pub const VECTOR_SHUFFLE: u16 = 79;
    pub const COMPOSITE_CONSTRUCT: u16 = 80;
    pub const COMPOSITE_EXTRACT: u16 = 81;
    pub const COMPOSITE_INSERT: u16 = 82;
    pub const COPY_OBJECT: u16 = 83;
    pub const SAMPLED_IMAGE: u16 = 86;
    pub const IMAGE_SAMPLE_IMPLICIT_LOD: u16 = 87;
    pub const IMAGE_SAMPLE_EXPLICIT_LOD: u16 = 88;
    pub const IMAGE_SAMPLE_DREF_IMPLICIT_LOD: u16 = 89;
    pub const IMAGE_SAMPLE_DREF_EXPLICIT_LOD: u16 = 90;
    pub const IMAGE_FETCH: u16 = 95;
    pub const IMAGE_GATHER: u16 = 96;
    pub const IMAGE_READ: u16 = 98;
    pub const IMAGE_WRITE: u16 = 99;
    pub const IMAGE_QUERY_SIZE_LOD: u16 = 103;
    pub const IMAGE_QUERY_SIZE: u16 = 104;
    pub const CONVERT_F_TO_U: u16 = 109;
    pub const CONVERT_F_TO_S: u16 = 110;
    pub const CONVERT_S_TO_F: u16 = 111;
    pub const CONVERT_U_TO_F: u16 = 112;
    pub const U_CONVERT: u16 = 113;
    pub const S_CONVERT: u16 = 114;
    pub const F_CONVERT: u16 = 115;
    pub const BITCAST: u16 = 124;
    pub const F_NEGATE: u16 = 127;
    pub const I_ADD: u16 = 128;
    pub const F_ADD: u16 = 129;
    pub const I_SUB: u16 = 130;
    pub const F_SUB: u16 = 131;
    pub const I_MUL: u16 = 132;
    pub const F_MUL: u16 = 133;
    pub const U_DIV: u16 = 134;
    pub const S_DIV: u16 = 135;
    pub const F_DIV: u16 = 136;
    pub const U_MOD: u16 = 137;
    pub const S_REM: u16 = 138;
    pub const F_REM: u16 = 140;
    pub const DOT: u16 = 148;
    pub const LOGICAL_EQUAL: u16 = 164;
    pub const LOGICAL_NOT_EQUAL: u16 = 165;
    pub const LOGICAL_OR: u16 = 166;
    pub const LOGICAL_AND: u16 = 167;
    pub const SELECT: u16 = 169;
    pub const I_EQUAL: u16 = 170;
    pub const SHIFT_RIGHT_LOGICAL: u16 = 194;
    pub const SHIFT_RIGHT_ARITHMETIC: u16 = 195;
    pub const SHIFT_LEFT_LOGICAL: u16 = 196;
    pub const BITWISE_OR: u16 = 197;
    pub const BITWISE_XOR: u16 = 198;
    pub const BITWISE_AND: u16 = 199;
    pub const DPDX: u16 = 207;
    pub const DPDY: u16 = 208;
    pub const LOOP_MERGE: u16 = 246;
    pub const SELECTION_MERGE: u16 = 247;
    pub const LABEL: u16 = 248;
    pub const BRANCH: u16 = 249;
    pub const BRANCH_CONDITIONAL: u16 = 250;
    pub const SWITCH: u16 = 251;
    pub const KILL: u16 = 252;
    pub const RETURN: u16 = 253;
    pub const RETURN_VALUE: u16 = 254;
    pub const UNREACHABLE: u16 = 255;
}

const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_INPUT: u32 = 1;
const SC_OUTPUT: u32 = 3;
const SC_PRIVATE: u32 = 6;
const SC_FUNCTION: u32 = 7;
const SC_STORAGE_BUFFER: u32 = 12;

const DEC_BLOCK: u32 = 2;
const DEC_ARRAY_STRIDE: u32 = 6;
const DEC_BUILTIN: u32 = 11;
const DEC_NO_PERSPECTIVE: u32 = 13;
const DEC_FLAT: u32 = 14;
const DEC_CENTROID: u32 = 16;
const DEC_NON_WRITABLE: u32 = 24;
const DEC_LOCATION: u32 = 30;
const DEC_BINDING: u32 = 33;
const DEC_DESCRIPTOR_SET: u32 = 34;
const DEC_OFFSET: u32 = 35;

const GLSL_ROUND: u32 = 1;
const GLSL_TRUNC: u32 = 3;
const GLSL_FABS: u32 = 4;
const GLSL_SABS: u32 = 5;
const GLSL_FSIGN: u32 = 6;
const GLSL_FLOOR: u32 = 8;
const GLSL_CEIL: u32 = 9;
const GLSL_FRACT: u32 = 10;
const GLSL_SIN: u32 = 13;
const GLSL_COS: u32 = 14;
const GLSL_TAN: u32 = 15;
const GLSL_ASIN: u32 = 16;
const GLSL_ACOS: u32 = 17;
const GLSL_ATAN: u32 = 18;
const GLSL_ATAN2: u32 = 25;
const GLSL_POW: u32 = 26;
const GLSL_EXP: u32 = 27;
const GLSL_LOG: u32 = 28;
const GLSL_EXP2: u32 = 29;
const GLSL_LOG2: u32 = 30;
const GLSL_SQRT: u32 = 31;
const GLSL_INVERSE_SQRT: u32 = 32;
const GLSL_FMIN: u32 = 37;
const GLSL_UMIN: u32 = 38;
const GLSL_SMIN: u32 = 39;
const GLSL_FMAX: u32 = 40;
const GLSL_UMAX: u32 = 41;
const GLSL_SMAX: u32 = 42;
const GLSL_FCLAMP: u32 = 43;
const GLSL_UCLAMP: u32 = 44;
const GLSL_SCLAMP: u32 = 45;
const GLSL_FMIX: u32 = 46;
const GLSL_STEP: u32 = 48;
const GLSL_SMOOTHSTEP: u32 = 49;
const GLSL_FMA: u32 = 50;
const GLSL_LENGTH: u32 = 66;
const GLSL_DISTANCE: u32 = 67;
const GLSL_CROSS: u32 = 68;
const GLSL_NORMALIZE: u32 = 69;
const GLSL_REFLECT: u32 = 71;
const GLSL_FIND_ILSB: u32 = 73;
const GLSL_FIND_UMSB: u32 = 75;

#[derive(Default)]
struct Spv {
    next: u32,
    caps: Vec<u32>,
    exts: Vec<String>,
    entry: Vec<u32>,
    modes: Vec<u32>,
    names: Vec<u32>,
    annotations: Vec<u32>,
    globals: Vec<u32>,
    functions: Vec<u32>,
    type_cache: HashMap<Vec<u32>, u32>,
    const_cache: HashMap<Vec<u32>, u32>,
    glsl: u32,
}

fn emit_into(buf: &mut Vec<u32>, opcode: u16, ops: &[u32]) {
    buf.push(((1 + ops.len() as u32) << 16) | opcode as u32);
    buf.extend_from_slice(ops);
}

fn string_words(s: &str) -> Vec<u32> {
    let b = s.as_bytes();
    let n = (b.len() + 1).div_ceil(4);
    (0..n)
        .map(|w| (0..4).fold(0u32, |acc, k| acc | (*b.get(w * 4 + k).unwrap_or(&0) as u32) << (k * 8)))
        .collect()
}

impl Spv {
    fn new() -> Self {
        let mut s = Spv { next: 1, ..Default::default() };
        s.glsl = s.id();
        s
    }
    fn id(&mut self) -> u32 {
        let i = self.next;
        self.next += 1;
        i
    }
    fn cap(&mut self, c: u32) {
        if !self.caps.contains(&c) {
            self.caps.push(c);
        }
    }
    /// Deduplicated type declaration; `ops` excludes the result id.
    fn ty(&mut self, opcode: u16, ops: &[u32]) -> u32 {
        let mut key = vec![opcode as u32];
        key.extend_from_slice(ops);
        if let Some(&id) = self.type_cache.get(&key) {
            return id;
        }
        let id = self.id();
        let mut full = vec![id];
        full.extend_from_slice(ops);
        emit_into(&mut self.globals, opcode, &full);
        self.type_cache.insert(key, id);
        id
    }
    /// Unique (non-deduplicated) struct type, e.g. for decorated blocks.
    fn unique_struct(&mut self, members: &[u32]) -> u32 {
        let id = self.id();
        let mut full = vec![id];
        full.extend_from_slice(members);
        emit_into(&mut self.globals, op::TYPE_STRUCT, &full);
        id
    }
    fn constant(&mut self, opcode: u16, ty: u32, vals: &[u32]) -> u32 {
        let mut key = vec![opcode as u32, ty];
        key.extend_from_slice(vals);
        if let Some(&id) = self.const_cache.get(&key) {
            return id;
        }
        let id = self.id();
        let mut full = vec![ty, id];
        full.extend_from_slice(vals);
        emit_into(&mut self.globals, opcode, &full);
        self.const_cache.insert(key, id);
        id
    }
    fn t_void(&mut self) -> u32 {
        self.ty(op::TYPE_VOID, &[])
    }
    fn t_bool(&mut self) -> u32 {
        self.ty(op::TYPE_BOOL, &[])
    }
    fn t_int(&mut self, w: u32, signed: bool) -> u32 {
        match w {
            8 => self.cap(39),
            16 => self.cap(22),
            64 => self.cap(11),
            _ => {}
        }
        self.ty(op::TYPE_INT, &[w, signed as u32])
    }
    fn t_float(&mut self, w: u32) -> u32 {
        if w == 16 {
            self.cap(9);
        }
        if w == 64 {
            self.cap(10);
        }
        self.ty(op::TYPE_FLOAT, &[w])
    }
    fn t_vec(&mut self, elem: u32, n: u32) -> u32 {
        self.ty(op::TYPE_VECTOR, &[elem, n])
    }
    fn t_ptr(&mut self, sc: u32, pointee: u32) -> u32 {
        self.ty(op::TYPE_POINTER, &[sc, pointee])
    }
    fn c_u32(&mut self, v: u32) -> u32 {
        let t = self.t_int(32, false);
        self.constant(op::CONSTANT, t, &[v])
    }
    fn c_i32(&mut self, v: i32) -> u32 {
        let t = self.t_int(32, true);
        self.constant(op::CONSTANT, t, &[v as u32])
    }
    fn c_f32(&mut self, v: f32) -> u32 {
        let t = self.t_float(32);
        self.constant(op::CONSTANT, t, &[v.to_bits()])
    }
    fn decorate(&mut self, target: u32, dec: u32, extra: &[u32]) {
        let mut v = vec![target, dec];
        v.extend_from_slice(extra);
        emit_into(&mut self.annotations, op::DECORATE, &v);
    }
    fn member_decorate(&mut self, target: u32, member: u32, dec: u32, extra: &[u32]) {
        let mut v = vec![target, member, dec];
        v.extend_from_slice(extra);
        emit_into(&mut self.annotations, op::MEMBER_DECORATE, &v);
    }
    fn global_var(&mut self, ptr_ty: u32, sc: u32, init: Option<u32>) -> u32 {
        let id = self.id();
        let mut v = vec![ptr_ty, id, sc];
        if let Some(i) = init {
            v.push(i);
        }
        emit_into(&mut self.globals, op::VARIABLE, &v);
        id
    }
    fn name(&mut self, target: u32, s: &str) {
        let mut v = vec![target];
        v.extend(string_words(s));
        emit_into(&mut self.names, op::NAME, &v);
    }

    fn finish(mut self) -> Vec<u32> {
        let mut out = vec![0x0723_0203, 0x0001_0300, 0x5045_4152, self.next, 0];
        for c in &self.caps {
            emit_into(&mut out, op::CAPABILITY, &[*c]);
        }
        for e in std::mem::take(&mut self.exts) {
            emit_into(&mut out, 10, &string_words(&e));
        }
        let mut imp = vec![self.glsl];
        imp.extend(string_words("GLSL.std.450"));
        emit_into(&mut out, op::EXT_INST_IMPORT, &imp);
        emit_into(&mut out, op::MEMORY_MODEL, &[0, 1]);
        out.extend_from_slice(&self.entry);
        out.extend_from_slice(&self.modes);
        out.extend_from_slice(&self.names);
        out.extend_from_slice(&self.annotations);
        out.extend_from_slice(&self.globals);
        out.extend_from_slice(&self.functions);
        out
    }
}

// ---------------------------------------------------------------------------
// Type translation.
// ---------------------------------------------------------------------------

/// Metal / AIR data layout (size, alignment) of an LLVM type.
fn layout_of(m: &Module, t: TypeId) -> (u64, u64) {
    match m.ty(t) {
        Type::Int(1) | Type::Int(8) => (1, 1),
        Type::Int(16) | Type::Half | Type::BFloat => (2, 2),
        Type::Int(32) | Type::Float => (4, 4),
        Type::Int(64) | Type::Double | Type::Ptr { .. } => (8, 8),
        Type::Int(w) => (((*w as u64) + 7) / 8, ((*w as u64) + 7) / 8),
        Type::Vector(n, e) => {
            let (es, _) = layout_of(m, *e);
            let slots = if *n == 3 { 4 } else { *n as u64 };
            (es * slots, es * slots)
        }
        Type::Array(n, e) => {
            let (es, ea) = layout_of(m, *e);
            (es * n, ea)
        }
        Type::Struct { elems, packed, .. } => {
            let mut off = 0u64;
            let mut align = 1u64;
            for &e in elems {
                let (s, a) = layout_of(m, e);
                let a = if *packed { 1 } else { a };
                off = off.next_multiple_of(a);
                off += s;
                align = align.max(a);
            }
            (off.next_multiple_of(align), align)
        }
        _ => (0, 1),
    }
}

fn struct_offsets(m: &Module, elems: &[TypeId], packed: bool) -> Vec<u64> {
    let mut off = 0u64;
    let mut v = Vec::new();
    for &e in elems {
        let (s, a) = layout_of(m, e);
        let a = if packed { 1 } else { a };
        off = off.next_multiple_of(a);
        v.push(off);
        off += s;
    }
    v
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Plain,
    /// Explicitly laid out (buffer memory).
    Laid,
}

struct Tx<'m> {
    m: &'m Module,
    s: Spv,
    types: HashMap<(TypeId, Kind), u32>,
    uses_f16: bool,
    uses_i16: bool,
    err: Option<String>,
    fn_ids: HashMap<String, u32>,
    stage: Stage,
    compare_samplers: Vec<u32>,
}

impl<'m> Tx<'m> {
    fn fail<T: Default>(&mut self, msg: impl Into<String>) -> T {
        if self.err.is_none() {
            self.err = Some(msg.into());
        }
        T::default()
    }

    fn spv_type(&mut self, t: TypeId, kind: Kind) -> u32 {
        if let Some(&id) = self.types.get(&(t, kind)) {
            return id;
        }
        let m = self.m;
        let id = match m.ty(t).clone() {
            Type::Void => self.s.t_void(),
            Type::Int(1) => self.s.t_bool(),
            Type::Int(w) => {
                if w == 16 {
                    self.uses_i16 = true;
                    if kind == Kind::Laid {
                        self.s.cap(4433);
                    }
                }
                if w == 64 && kind == Kind::Plain {
                    // Shader-side 64-bit integers are index arithmetic in
                    // practice; keep them 32-bit (no Int64 dependency).
                    return {
                        let id = self.s.t_int(32, true);
                        self.types.insert((t, kind), id);
                        id
                    };
                }
                if w == 8 && kind == Kind::Laid {
                    self.s.cap(4448); // StorageBuffer8BitAccess
                    if !self.s.exts.iter().any(|e| e == "SPV_KHR_8bit_storage") {
                        self.s.exts.push("SPV_KHR_8bit_storage".into());
                    }
                }
                self.s.t_int(w, true)
            }
            Type::Half => {
                self.uses_f16 = true;
                if kind == Kind::Laid {
                    self.s.cap(4433); // StorageBuffer16BitAccess
                }
                self.s.t_float(16)
            }
            Type::Float => self.s.t_float(32),
            Type::Double => self.s.t_float(64),
            Type::Vector(n, e) => {
                let et = self.spv_type(e, kind);
                self.s.t_vec(et, n)
            }
            Type::Array(n, e) => {
                let et = self.spv_type(e, kind);
                let len = self.s.c_u32(n as u32);
                if kind == Kind::Laid {
                    let (es, _) = layout_of(m, e);
                    // Arrays need a distinct id per stride decoration.
                    let id = self.s.id();
                    emit_into(&mut self.s.globals, op::TYPE_ARRAY, &[id, et, len]);
                    self.s.decorate(id, DEC_ARRAY_STRIDE, &[es as u32]);
                    id
                } else {
                    self.s.ty(op::TYPE_ARRAY, &[et, len])
                }
            }
            Type::Struct { elems, packed, .. } => {
                let members: Vec<u32> = elems.iter().map(|&e| self.spv_type(e, kind)).collect();
                if kind == Kind::Laid {
                    let id = self.s.unique_struct(&members);
                    for (i, off) in struct_offsets(m, &elems, packed).into_iter().enumerate() {
                        self.s.member_decorate(id, i as u32, DEC_OFFSET, &[off as u32]);
                    }
                    id
                } else {
                    self.s.ty(op::TYPE_STRUCT, &members)
                }
            }
            other => self.fail(format!("unsupported type {other:?}")),
        };
        self.types.insert((t, kind), id);
        id
    }

    fn is_float(&self, t: TypeId) -> bool {
        let t = match self.m.ty(t) {
            Type::Vector(_, e) => *e,
            _ => t,
        };
        matches!(self.m.ty(t), Type::Half | Type::Float | Type::Double)
    }
    fn is_bool(&self, t: TypeId) -> bool {
        let t = match self.m.ty(t) {
            Type::Vector(_, e) => *e,
            _ => t,
        };
        matches!(self.m.ty(t), Type::Int(1))
    }
    fn scalar_bits(&self, t: TypeId) -> u32 {
        let t = match self.m.ty(t) {
            Type::Vector(_, e) => *e,
            _ => t,
        };
        match self.m.ty(t) {
            Type::Half => 16,
            Type::Float => 32,
            Type::Double => 64,
            Type::Int(64) => 32,
            Type::Int(w) => *w,
            _ => 0,
        }
    }
    fn vec_len(&self, t: TypeId) -> u32 {
        match self.m.ty(t) {
            Type::Vector(n, _) => *n,
            _ => 1,
        }
    }

    /// 32-bit interface type for a stage input/output of LLVM type `t`.
    fn interface_type(&mut self, t: TypeId) -> (u32, bool) {
        let n = self.vec_len(t);
        let float = self.is_float(t);
        let scalar = if float { self.s.t_float(32) } else { self.s.t_int(32, true) };
        (if n > 1 { self.s.t_vec(scalar, n) } else { scalar }, float)
    }

    // --- constants -------------------------------------------------------

    fn constant(&mut self, t: TypeId, c: &Const, values: &[bitcode::Value]) -> u32 {
        let st = self.spv_type(t, Kind::Plain);
        match c {
            Const::Null => {
                if self.is_bool(t) && self.vec_len(t) == 1 {
                    self.s.constant(op::CONSTANT_FALSE, st, &[])
                } else {
                    self.s.constant(op::CONSTANT_NULL, st, &[])
                }
            }
            Const::Undef | Const::Poison => self.s.constant(op::CONSTANT_NULL, st, &[]),
            Const::Int(v) => match self.m.ty(t) {
                Type::Int(1) => {
                    if *v != 0 {
                        self.s.constant(op::CONSTANT_TRUE, st, &[])
                    } else {
                        self.s.constant(op::CONSTANT_FALSE, st, &[])
                    }
                }
                Type::Int(64) => self.s.constant(op::CONSTANT, st, &[*v as u32]),
                Type::Int(w) => {
                    let mask = if *w >= 32 { u32::MAX } else { (1u32 << w) - 1 };
                    let raw = (*v as u32) & mask;
                    // Sign-extend narrow constants as SPIR-V requires.
                    let val = if *w < 32 && raw & (1 << (w - 1)) != 0 { raw | !mask } else { raw };
                    self.s.constant(op::CONSTANT, st, &[val])
                }
                _ => self.fail("integer constant of non-integer type"),
            },
            Const::Float(bits) => match self.m.ty(t) {
                Type::Half => self.s.constant(op::CONSTANT, st, &[*bits as u32 & 0xFFFF]),
                Type::Double => self.s.constant(op::CONSTANT, st, &[*bits as u32, (*bits >> 32) as u32]),
                _ => self.s.constant(op::CONSTANT, st, &[*bits as u32]),
            },
            Const::Aggregate(ids) => {
                let parts: Vec<u32> = ids
                    .iter()
                    .map(|&id| match values.get(id as usize) {
                        Some(bitcode::Value { ty, kind: ValueKind::Const(c) }) => {
                            let (ty, c) = (*ty, c.clone());
                            self.constant(ty, &c, values)
                        }
                        _ => self.fail("aggregate with non-constant element"),
                    })
                    .collect();
                self.s.constant(op::CONSTANT_COMPOSITE, st, &parts)
            }
            Const::Data(raw) => {
                let Some(e) = self.m.elem_ty(t) else { return self.fail("data constant without element type") };
                let parts: Vec<u32> = raw
                    .iter()
                    .map(|&v| {
                        let c = if self.is_float(e) { Const::Float(v) } else { Const::Int(v as i64) };
                        self.constant(e, &c, values)
                    })
                    .collect();
                self.s.constant(op::CONSTANT_COMPOSITE, st, &parts)
            }
            other => self.fail(format!("unsupported constant {other:?}")),
        }
    }
}

// ---------------------------------------------------------------------------
// Function translation.
// ---------------------------------------------------------------------------

/// What an LLVM value is bound to in SPIR-V.
#[derive(Clone, Copy, Debug)]
enum Bind {
    /// SSA value.
    Val(u32),
    /// Pointer to memory: SPIR-V pointer id, storage class, `Kind`, and
    /// whether the pointee is a buffer's runtime-array wrapper (GEP must add
    /// a leading 0 and keep its first index).
    Ptr { id: u32, sc: u32, kind: Kind, wrapped: bool, elem: TypeId },
    /// Opaque texture / sampler variable (loaded at use).
    Image { var: u32, ty: u32, depth: bool, kind_id: u8 },
    Sampler { var: u32 },
}

struct FnState {
    binds: HashMap<ValueId, Bind>,
    /// Per-value Function variable for cross-block values (dispatch mode).
    spill: HashMap<ValueId, u32>,
    phi_vars: HashMap<ValueId, u32>,
    /// Cache of loads of spilled values in the current SPIR-V block.
    loaded: HashMap<ValueId, u32>,
    body: Vec<u32>,
    vars: Vec<u32>,
}

struct EntryIo {
    /// Output variables per return member: (var, interface ty, llvm ty, is position, float).
    outputs: Vec<(u32, u32, TypeId, bool, bool)>,
}

impl<'m> Tx<'m> {
    fn emit(&mut self, f: &mut FnState, opcode: u16, ops: &[u32]) {
        emit_into(&mut f.body, opcode, ops);
    }
    fn res(&mut self, f: &mut FnState, opcode: u16, ty: u32, ops: &[u32]) -> u32 {
        let id = self.s.id();
        let mut v = vec![ty, id];
        v.extend_from_slice(ops);
        emit_into(&mut f.body, opcode, &v);
        id
    }
    fn ext(&mut self, f: &mut FnState, ty: u32, inst: u32, args: &[u32]) -> u32 {
        let glsl = self.s.glsl;
        let mut v = vec![glsl, inst];
        v.extend_from_slice(args);
        self.res(f, op::EXT_INST, ty, &v)
    }

    fn value(&mut self, func: &Function, f: &mut FnState, v: ValueId) -> u32 {
        if let Some(&id) = f.loaded.get(&v) {
            return id;
        }
        if let Some(&var) = f.spill.get(&v) {
            if !f.binds.contains_key(&v) || matches!(f.binds.get(&v), Some(Bind::Val(_))) {
                let ty = func.values[v as usize].ty;
                let st = self.spv_type(ty, Kind::Plain);
                let id = self.res(f, op::LOAD, st, &[var]);
                f.loaded.insert(v, id);
                return id;
            }
        }
        match f.binds.get(&v) {
            Some(Bind::Val(id)) => return *id,
            Some(Bind::Ptr { id, .. }) => return *id,
            Some(_) => return self.fail("opaque value used as data"),
            None => {}
        }
        let Some(val) = func.values.get(v as usize) else { return self.fail("value id out of range") };
        match &val.kind {
            ValueKind::Const(c) => {
                let (ty, c) = (val.ty, c.clone());
                self.constant(ty, &c, &func.values)
            }
            other => self.fail(format!("unbound value {other:?}")),
        }
    }

    fn bind_of(&mut self, func: &Function, f: &mut FnState, v: ValueId) -> Option<Bind> {
        if let Some(b) = f.binds.get(&v) {
            return Some(*b);
        }
        // Pointer casts of bound pointers (e.g. constexpr sampler bitcasts).
        if let Some(bitcode::Value { kind: ValueKind::Const(Const::Cast { op: 11, val }), .. }) = func.values.get(v as usize) {
            let inner = *val;
            return self.bind_of(func, f, inner);
        }
        None
    }

    /// Convert `id` of LLVM type `from` to SPIR-V type of LLVM type `to` (numeric only).
    fn convert_numeric(&mut self, f: &mut FnState, id: u32, from_float: bool, from_bits: u32, to: TypeId, to_ty: u32) -> u32 {
        let to_float = self.is_float(to);
        let to_bits = self.scalar_bits(to);
        if from_float && to_float {
            if from_bits == to_bits {
                id
            } else {
                self.res(f, op::F_CONVERT, to_ty, &[id])
            }
        } else if !from_float && to_float {
            self.res(f, op::CONVERT_S_TO_F, to_ty, &[id])
        } else if from_float && !to_float {
            self.res(f, op::CONVERT_F_TO_S, to_ty, &[id])
        } else if from_bits == to_bits {
            id
        } else {
            self.res(f, op::S_CONVERT, to_ty, &[id])
        }
    }

    fn translate_inst(
        &mut self,
        func: &Function,
        f: &mut FnState,
        inst: &Inst,
        io: Option<&EntryIo>,
        ret_var: Option<u32>,
        exit_label: Option<u32>,
    ) -> InstFlow {
        let m = self.m;
        let rty = inst.ty;
        let set = |tx: &mut Self, f: &mut FnState, id: u32| {
            if let Some(r) = inst.result {
                f.binds.insert(r, Bind::Val(id));
                if let Some(&var) = f.spill.get(&r) {
                    emit_into(&mut f.body, op::STORE, &[var, id]);
                }
            }
            let _ = tx;
        };
        match &inst.op {
            Op::Bin { op: bop, lhs, rhs } => {
                let ty = func.values[*lhs as usize].ty;
                let st = self.spv_type(rty, Kind::Plain);
                let a = self.value(func, f, *lhs);
                let b = self.value(func, f, *rhs);
                let opcode = if self.is_float(ty) {
                    match bop {
                        BinOp::Add => op::F_ADD,
                        BinOp::Sub => op::F_SUB,
                        BinOp::Mul => op::F_MUL,
                        BinOp::UDiv | BinOp::SDiv => op::F_DIV,
                        BinOp::URem | BinOp::SRem => op::F_REM,
                        _ => return self.fail(format!("float {bop:?}")),
                    }
                } else if self.is_bool(ty) {
                    match bop {
                        BinOp::And | BinOp::Mul => op::LOGICAL_AND,
                        BinOp::Or => op::LOGICAL_OR,
                        BinOp::Xor | BinOp::Add | BinOp::Sub => op::LOGICAL_NOT_EQUAL,
                        _ => return self.fail(format!("bool {bop:?}")),
                    }
                } else {
                    match bop {
                        BinOp::Add => op::I_ADD,
                        BinOp::Sub => op::I_SUB,
                        BinOp::Mul => op::I_MUL,
                        BinOp::UDiv => op::U_DIV,
                        BinOp::SDiv => op::S_DIV,
                        BinOp::URem => op::U_MOD,
                        BinOp::SRem => op::S_REM,
                        BinOp::Shl => op::SHIFT_LEFT_LOGICAL,
                        BinOp::LShr => op::SHIFT_RIGHT_LOGICAL,
                        BinOp::AShr => op::SHIFT_RIGHT_ARITHMETIC,
                        BinOp::And => op::BITWISE_AND,
                        BinOp::Or => op::BITWISE_OR,
                        BinOp::Xor => op::BITWISE_XOR,
                    }
                };
                let id = self.res(f, opcode, st, &[a, b]);
                set(self, f, id);
            }
            Op::FNeg(v) => {
                let st = self.spv_type(rty, Kind::Plain);
                let a = self.value(func, f, *v);
                let id = self.res(f, op::F_NEGATE, st, &[a]);
                set(self, f, id);
            }
            Op::Freeze(v) => {
                let a = self.value(func, f, *v);
                set(self, f, a);
            }
            Op::Cast { op: cop, val } => {
                let from = func.values[*val as usize].ty;
                if matches!(m.ty(from), Type::Ptr { .. }) {
                    // Pointer bitcast: reuse the binding when the pointee matches.
                    if let Some(b) = self.bind_of(func, f, *val) {
                        if let Some(r) = inst.result {
                            f.binds.insert(r, b);
                        }
                        return InstFlow::Next;
                    }
                    return self.fail("pointer cast of unbound pointer");
                }
                let st = self.spv_type(rty, Kind::Plain);
                let a = self.value(func, f, *val);
                let from_bool = self.is_bool(from);
                let to_bool = self.is_bool(rty);
                let id = match cop {
                    0 if to_bool => {
                        let one = self.int_splat(rty, from, 1);
                        let it = self.spv_type(from, Kind::Plain);
                        let masked = self.res(f, op::BITWISE_AND, it, &[a, one]);
                        let zero = self.int_splat(rty, from, 0);
                        self.res(f, 171, st, &[masked, zero]) // OpINotEqual
                    }
                    1 | 2 | 5 | 6 if from_bool => {
                        let one = if self.is_float(rty) {
                            self.float_splat(rty, 1.0)
                        } else if *cop == 2 {
                            self.int_splat_ty(rty, -1)
                        } else {
                            self.int_splat_ty(rty, 1)
                        };
                        let zero = self.null_of(rty);
                        self.res(f, op::SELECT, st, &[a, one, zero])
                    }
                    0..=2 if self.scalar_bits(from) == self.scalar_bits(rty) => a,
                    0 | 1 => self.res(f, op::U_CONVERT, st, &[a]),
                    2 => self.res(f, op::S_CONVERT, st, &[a]),
                    3 => self.res(f, op::CONVERT_F_TO_U, st, &[a]),
                    4 => self.res(f, op::CONVERT_F_TO_S, st, &[a]),
                    5 => self.res(f, op::CONVERT_U_TO_F, st, &[a]),
                    6 => self.res(f, op::CONVERT_S_TO_F, st, &[a]),
                    7 | 8 => self.res(f, op::F_CONVERT, st, &[a]),
                    11 => self.res(f, op::BITCAST, st, &[a]),
                    c => return self.fail(format!("cast op {c}")),
                };
                set(self, f, id);
            }
            Op::Cmp { pred, lhs, rhs } => {
                let st = self.spv_type(rty, Kind::Plain);
                let lt = func.values[*lhs as usize].ty;
                let a = self.value(func, f, *lhs);
                let b = self.value(func, f, *rhs);
                let id = if *pred < 32 {
                    let opcode: u16 = match pred {
                        1 => 180,
                        2 => 186,
                        3 => 190,
                        4 => 184,
                        5 => 188,
                        6 => 182,
                        9 => 181,
                        10 => 187,
                        11 => 191,
                        12 => 185,
                        13 => 189,
                        14 => 183,
                        0 | 15 | 7 | 8 => {
                            // false/true/ord/uno: rarely emitted; approximate.
                            let c = if *pred == 15 || *pred == 7 { op::CONSTANT_TRUE } else { op::CONSTANT_FALSE };
                            let bt = self.s.t_bool();
                            let v = self.s.constant(c, bt, &[]);
                            set(self, f, v);
                            return InstFlow::Next;
                        }
                        _ => return self.fail("fcmp predicate"),
                    };
                    self.res(f, opcode, st, &[a, b])
                } else if self.is_bool(lt) {
                    let opcode = match pred {
                        32 => op::LOGICAL_EQUAL,
                        33 => op::LOGICAL_NOT_EQUAL,
                        _ => return self.fail("ordered compare of bools"),
                    };
                    self.res(f, opcode, st, &[a, b])
                } else {
                    let opcode: u16 = match pred {
                        32 => 170,
                        33 => 171,
                        34 => 172,
                        35 => 174,
                        36 => 176,
                        37 => 178,
                        38 => 173,
                        39 => 175,
                        40 => 177,
                        41 => 179,
                        _ => return self.fail("icmp predicate"),
                    };
                    self.res(f, opcode, st, &[a, b])
                };
                set(self, f, id);
            }
            Op::Select { cond, t, f: fv } => {
                let st = self.spv_type(rty, Kind::Plain);
                let mut c = self.value(func, f, *cond);
                let ct = func.values[*cond as usize].ty;
                let n = self.vec_len(rty);
                if n > 1 && self.vec_len(ct) == 1 {
                    let bt = self.s.t_bool();
                    let bv = self.s.t_vec(bt, n);
                    c = self.res(f, op::COMPOSITE_CONSTRUCT, bv, &vec![c; n as usize]);
                }
                if matches!(m.ty(rty), Type::Ptr { .. }) {
                    return self.fail("select of pointers");
                }
                let a = self.value(func, f, *t);
                let b = self.value(func, f, *fv);
                let id = self.res(f, op::SELECT, st, &[c, a, b]);
                set(self, f, id);
            }
            Op::ExtractElt { vec, idx } => {
                let st = self.spv_type(rty, Kind::Plain);
                let v = self.value(func, f, *vec);
                let id = match const_int(func, *idx) {
                    Some(k) => self.res(f, op::COMPOSITE_EXTRACT, st, &[v, k as u32]),
                    None => {
                        let i = self.value(func, f, *idx);
                        self.res(f, op::VECTOR_EXTRACT_DYNAMIC, st, &[v, i])
                    }
                };
                set(self, f, id);
            }
            Op::InsertElt { vec, elt, idx } => {
                let st = self.spv_type(rty, Kind::Plain);
                let v = self.value(func, f, *vec);
                let e = self.value(func, f, *elt);
                let id = match const_int(func, *idx) {
                    Some(k) => self.res(f, op::COMPOSITE_INSERT, st, &[e, v, k as u32]),
                    None => {
                        let i = self.value(func, f, *idx);
                        self.res(f, op::VECTOR_INSERT_DYNAMIC, st, &[v, e, i])
                    }
                };
                set(self, f, id);
            }
            Op::Shuffle { a, b, mask } => {
                let st = self.spv_type(rty, Kind::Plain);
                let av = self.value(func, f, *a);
                let bv = self.value(func, f, *b);
                let n = self.vec_len(rty) as usize;
                let Some(lanes) = shuffle_mask(func, *mask, n) else { return self.fail("non-constant shuffle mask") };
                let mut ops = vec![av, bv];
                ops.extend(lanes);
                let id = self.res(f, op::VECTOR_SHUFFLE, st, &ops);
                set(self, f, id);
            }
            Op::ExtractVal { agg, idx } => {
                let st = self.spv_type(rty, Kind::Plain);
                let v = self.value(func, f, *agg);
                let mut ops = vec![v];
                ops.extend(idx.iter().copied());
                let id = self.res(f, op::COMPOSITE_EXTRACT, st, &ops);
                set(self, f, id);
            }
            Op::InsertVal { agg, val, idx } => {
                let st = self.spv_type(rty, Kind::Plain);
                let a = self.value(func, f, *agg);
                let v = self.value(func, f, *val);
                let mut ops = vec![v, a];
                ops.extend(idx.iter().copied());
                let id = self.res(f, op::COMPOSITE_INSERT, st, &ops);
                set(self, f, id);
            }
            Op::Alloca { ty } => {
                let st = self.spv_type(*ty, Kind::Plain);
                let pt = self.s.t_ptr(SC_FUNCTION, st);
                let id = self.s.id();
                emit_into(&mut f.vars, op::VARIABLE, &[pt, id, SC_FUNCTION]);
                if let Some(r) = inst.result {
                    f.binds.insert(r, Bind::Ptr { id, sc: SC_FUNCTION, kind: Kind::Plain, wrapped: false, elem: *ty });
                }
            }
            Op::Gep { src_ty, base, indices, .. } => {
                let Some(Bind::Ptr { id: base_id, sc, kind, wrapped, elem }) = self.bind_of(func, f, *base) else {
                    return self.fail("GEP on unbound pointer");
                };
                if elem != *src_ty && self.m.ty(elem) != self.m.ty(*src_ty) {
                    return self.fail("GEP through a reinterpreted pointer");
                }
                let mut chain: Vec<u32> = Vec::new();
                let first_zero = indices.first().map(|&i| const_int(func, i) == Some(0)).unwrap_or(true);
                if wrapped {
                    let z = self.s.c_u32(0);
                    chain.push(z);
                    let i0 = match indices.first() {
                        Some(&i) => self.index_value(func, f, i),
                        None => self.s.c_u32(0),
                    };
                    chain.push(i0);
                } else if !first_zero {
                    return self.fail("pointer arithmetic on non-buffer pointer");
                }
                let mut cur = *src_ty;
                for &i in indices.iter().skip(1) {
                    match m.ty(cur).clone() {
                        Type::Struct { elems, .. } => {
                            let Some(k) = const_int(func, i) else { return self.fail("dynamic struct index") };
                            let c = self.s.c_u32(k as u32);
                            chain.push(c);
                            cur = elems.get(k as usize).copied().unwrap_or(cur);
                        }
                        Type::Array(_, e) | Type::Vector(_, e) => {
                            let iv = self.index_value(func, f, i);
                            chain.push(iv);
                            cur = e;
                        }
                        _ => return self.fail("GEP into scalar"),
                    }
                }
                let pointee = self.spv_type(cur, kind);
                let pt = self.s.t_ptr(sc, pointee);
                let id = if chain.is_empty() {
                    base_id
                } else {
                    let mut ops = vec![base_id];
                    ops.extend(chain);
                    self.res(f, op::ACCESS_CHAIN, pt, &ops)
                };
                if let Some(r) = inst.result {
                    f.binds.insert(r, Bind::Ptr { id, sc, kind, wrapped: false, elem: cur });
                }
            }
            Op::Load { ptr } => {
                let Some(Bind::Ptr { id, kind, wrapped, sc, elem }) = self.bind_of(func, f, *ptr) else {
                    return self.fail("load through unbound pointer");
                };
                let (id, wrapped, elem) = self.descend_to(f, id, sc, kind, wrapped, elem, rty);
                let reinterpret = elem != rty && self.m.ty(elem) != self.m.ty(rty);
                if reinterpret && !self.bit_compatible(elem, rty) {
                    return self.fail("load of a reinterpreted pointer with a different size");
                }
                let mem_ty = if reinterpret { elem } else { rty };
                let lt = self.spv_type(mem_ty, kind);
                let pt = if wrapped {
                    // Load of the whole buffer pointee: element 0 of the runtime array.
                    let ptr_t = self.s.t_ptr(sc, lt);
                    let z = self.s.c_u32(0);
                    self.res(f, op::ACCESS_CHAIN, ptr_t, &[id, z, z])
                } else {
                    id
                };
                let raw = self.res(f, op::LOAD, lt, &[pt]);
                let v = if kind == Kind::Laid { self.relayout(f, raw, mem_ty, Kind::Laid, Kind::Plain) } else { raw };
                let v = if reinterpret {
                    let st = self.spv_type(rty, Kind::Plain);
                    self.res(f, op::BITCAST, st, &[v])
                } else {
                    v
                };
                set(self, f, v);
            }
            Op::Store { ptr, val } => {
                let Some(Bind::Ptr { id, kind, wrapped, sc, elem }) = self.bind_of(func, f, *ptr) else {
                    return self.fail("store through unbound pointer");
                };
                let vty = func.values[*val as usize].ty;
                let (id, wrapped, elem) = self.descend_to(f, id, sc, kind, wrapped, elem, vty);
                let mut v = self.value(func, f, *val);
                let reinterpret = elem != vty && self.m.ty(elem) != self.m.ty(vty);
                if reinterpret && !self.bit_compatible(elem, vty) {
                    return self.fail("store through a reinterpreted pointer with a different size");
                }
                let mem_ty = if reinterpret { elem } else { vty };
                if reinterpret {
                    let et = self.spv_type(elem, Kind::Plain);
                    v = self.res(f, op::BITCAST, et, &[v]);
                }
                let v = if kind == Kind::Laid { self.relayout(f, v, mem_ty, Kind::Plain, Kind::Laid) } else { v };
                let p = if wrapped {
                    let lt = self.spv_type(mem_ty, kind);
                    let ptr_t = self.s.t_ptr(sc, lt);
                    let z = self.s.c_u32(0);
                    self.res(f, op::ACCESS_CHAIN, ptr_t, &[id, z, z])
                } else {
                    id
                };
                self.emit(f, op::STORE, &[p, v]);
            }
            Op::Call { callee, args, .. } => {
                let name = match func.values.get(*callee as usize).map(|v| &v.kind) {
                    Some(ValueKind::Function(fi)) => m.functions[*fi].name.clone(),
                    _ => return self.fail("indirect call"),
                };
                return self.translate_call(func, f, inst, &name, args);
            }
            Op::Ret(v) => {
                if let Some(io) = io {
                    if let Some(v) = v {
                        let ty = func.values[*v as usize].ty;
                        let val = self.value(func, f, *v);
                        let is_struct = matches!(m.ty(ty), Type::Struct { .. });
                        for (k, &(var, ity, lty, is_pos, float)) in io.outputs.iter().enumerate() {
                            let lst = self.spv_type(lty, Kind::Plain);
                            let part = if is_struct { self.res(f, op::COMPOSITE_EXTRACT, lst, &[val, k as u32]) } else { val };
                            let mut out = self.convert_numeric(f, part, float, self.scalar_bits(lty), lty, lst);
                            // Interface type is 32-bit.
                            let from_bits = self.scalar_bits(lty);
                            if from_bits != 32 {
                                out = if float { self.res(f, op::F_CONVERT, ity, &[out]) } else { self.res(f, op::S_CONVERT, ity, &[out]) };
                            }
                            if is_pos {
                                // Metal clip space is Y-up; Vulkan is Y-down.
                                let ft = self.s.t_float(32);
                                let y = self.res(f, op::COMPOSITE_EXTRACT, ft, &[out, 1]);
                                let ny = self.res(f, op::F_NEGATE, ft, &[y]);
                                out = self.res(f, op::COMPOSITE_INSERT, ity, &[ny, out, 1]);
                            }
                            self.emit(f, op::STORE, &[var, out]);
                        }
                    }
                } else if let (Some(v), Some(rv)) = (v, ret_var) {
                    let val = self.value(func, f, *v);
                    self.emit(f, op::STORE, &[rv, val]);
                }
                return match exit_label {
                    Some(l) => InstFlow::Jump(l),
                    None => InstFlow::Return,
                };
            }
            Op::Br { .. } | Op::Switch { .. } | Op::Unreachable => return InstFlow::Terminator,
            Op::Phi { .. } => {} // handled by the dispatcher
            other => return self.fail(format!("unsupported instruction {other:?}")),
        }
        InstFlow::Next
    }

    /// A pointer cast to the type of an aggregate's leading element (e.g.
    /// `[8 x i32]*` read as `float*`) addresses that element: walk down.
    fn descend_to(&mut self, f: &mut FnState, mut id: u32, sc: u32, kind: Kind, mut wrapped: bool, mut elem: TypeId, want: TypeId) -> (u32, bool, TypeId) {
        let mut chain = Vec::new();
        if wrapped && elem != want && self.m.ty(elem) != self.m.ty(want) {
            let z = self.s.c_u32(0);
            chain.extend([z, z]);
            wrapped = false;
        }
        for _ in 0..8 {
            if elem == want || self.m.ty(elem) == self.m.ty(want) || self.bit_compatible(elem, want) {
                break;
            }
            let next = match self.m.ty(elem) {
                Type::Struct { elems, .. } => elems.first().copied(),
                Type::Array(_, e) => Some(*e),
                _ => None,
            };
            let Some(n) = next else { break };
            chain.push(self.s.c_u32(0));
            elem = n;
        }
        if chain.is_empty() {
            return (id, wrapped, elem);
        }
        if chain.len() == 2 && wrapped {
            return (id, wrapped, elem);
        }
        let pointee = self.spv_type(elem, kind);
        let pt = self.s.t_ptr(sc, pointee);
        let mut ops = vec![id];
        ops.extend(chain);
        id = self.res(f, op::ACCESS_CHAIN, pt, &ops);
        (id, wrapped, elem)
    }

    /// Same-size scalar/vector types that `OpBitcast` can convert between.
    fn bit_compatible(&self, a: TypeId, b: TypeId) -> bool {
        let simple = |t: TypeId| matches!(self.m.ty(t), Type::Int(_) | Type::Half | Type::Float | Type::Double | Type::Vector(..));
        simple(a)
            && simple(b)
            && !self.is_bool(a)
            && !self.is_bool(b)
            && self.scalar_bits(a) * self.vec_len(a) == self.scalar_bits(b) * self.vec_len(b)
    }

    fn index_value(&mut self, func: &Function, f: &mut FnState, i: ValueId) -> u32 {
        match const_int(func, i) {
            Some(k) => self.s.c_i32(k as i32),
            None => {
                let v = self.value(func, f, i);
                let it = func.values[i as usize].ty;
                let _ = it;
                v
            }
        }
    }

    fn null_of(&mut self, t: TypeId) -> u32 {
        let st = self.spv_type(t, Kind::Plain);
        self.s.constant(op::CONSTANT_NULL, st, &[])
    }
    fn float_splat(&mut self, t: TypeId, v: f32) -> u32 {
        let st = self.spv_type(t, Kind::Plain);
        let e = self.m.elem_ty(t).filter(|_| self.vec_len(t) > 1).unwrap_or(t);
        let es = self.spv_type(e, Kind::Plain);
        let c = if self.scalar_bits(e) == 16 {
            self.s.constant(op::CONSTANT, es, &[f32_to_f16(v) as u32])
        } else {
            self.s.constant(op::CONSTANT, es, &[v.to_bits()])
        };
        let n = self.vec_len(t);
        if n > 1 {
            self.s.constant(op::CONSTANT_COMPOSITE, st, &vec![c; n as usize])
        } else {
            c
        }
    }
    fn int_splat_ty(&mut self, t: TypeId, v: i64) -> u32 {
        let st = self.spv_type(t, Kind::Plain);
        let e = self.m.elem_ty(t).filter(|_| self.vec_len(t) > 1).unwrap_or(t);
        let c = self.constant(e, &Const::Int(v), &[]);
        let n = self.vec_len(t);
        if n > 1 {
            self.s.constant(op::CONSTANT_COMPOSITE, st, &vec![c; n as usize])
        } else {
            c
        }
    }
    fn int_splat(&mut self, _shape: TypeId, int_ty: TypeId, v: i64) -> u32 {
        self.int_splat_ty(int_ty, v)
    }

    /// Convert a composite between plain and laid-out type families.
    fn relayout(&mut self, f: &mut FnState, id: u32, t: TypeId, from: Kind, to: Kind) -> u32 {
        match self.m.ty(t).clone() {
            Type::Struct { elems, .. } => {
                let dst = self.spv_type(t, to);
                let parts: Vec<u32> = elems
                    .iter()
                    .enumerate()
                    .map(|(i, &e)| {
                        let et = self.spv_type(e, from);
                        let p = self.res(f, op::COMPOSITE_EXTRACT, et, &[id, i as u32]);
                        self.relayout(f, p, e, from, to)
                    })
                    .collect();
                self.res(f, op::COMPOSITE_CONSTRUCT, dst, &parts)
            }
            Type::Array(n, e) => {
                let dst = self.spv_type(t, to);
                let parts: Vec<u32> = (0..n as u32)
                    .map(|i| {
                        let et = self.spv_type(e, from);
                        let p = self.res(f, op::COMPOSITE_EXTRACT, et, &[id, i]);
                        self.relayout(f, p, e, from, to)
                    })
                    .collect();
                self.res(f, op::COMPOSITE_CONSTRUCT, dst, &parts)
            }
            _ => id,
        }
    }
}

#[derive(Default)]
enum InstFlow {
    #[default]
    Next,
    Terminator,
    Return,
    Jump(u32),
    Kill,
}

fn const_int(func: &Function, v: ValueId) -> Option<i64> {
    match &func.values.get(v as usize)?.kind {
        ValueKind::Const(Const::Int(k)) => Some(*k),
        ValueKind::Const(Const::Null) => Some(0),
        _ => None,
    }
}

fn shuffle_mask(func: &Function, v: ValueId, n: usize) -> Option<Vec<u32>> {
    match &func.values.get(v as usize)?.kind {
        ValueKind::Const(Const::Aggregate(ids)) => ids
            .iter()
            .map(|&i| match &func.values.get(i as usize)?.kind {
                ValueKind::Const(Const::Int(k)) => Some(*k as u32),
                ValueKind::Const(Const::Null) => Some(0),
                ValueKind::Const(Const::Undef | Const::Poison) => Some(0xFFFF_FFFF),
                _ => None,
            })
            .collect(),
        ValueKind::Const(Const::Data(raw)) => Some(raw.iter().map(|&k| k as u32).collect()),
        ValueKind::Const(Const::Null) => Some(vec![0; n]),
        ValueKind::Const(Const::Undef | Const::Poison) => Some(vec![0xFFFF_FFFF; n]),
        _ => None,
    }
}

fn f32_to_f16(v: f32) -> u16 {
    let b = v.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let exp = ((b >> 23) & 0xFF) as i32;
    let man = b & 0x7F_FFFF;
    if exp == 0xFF {
        return sign | 0x7C00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 31 {
        sign | 0x7C00
    } else if e <= 0 {
        if e < -10 {
            sign
        } else {
            let m = (man | 0x80_0000) >> (1 - e + 13);
            sign | m as u16
        }
    } else {
        sign | ((e as u16) << 10) | (man >> 13) as u16
    }
}

// ---------------------------------------------------------------------------
// Intrinsic calls.
// ---------------------------------------------------------------------------

impl<'m> Tx<'m> {
    fn translate_call(&mut self, func: &Function, f: &mut FnState, inst: &Inst, name: &str, args: &[ValueId]) -> InstFlow {
        let m = self.m;
        let rty = inst.ty;
        let set = |f: &mut FnState, id: u32| {
            if let Some(r) = inst.result {
                f.binds.insert(r, Bind::Val(id));
                if let Some(&var) = f.spill.get(&r) {
                    emit_into(&mut f.body, op::STORE, &[var, id]);
                }
            }
        };
        if name == "air.discard_fragment" {
            return InstFlow::Kill;
        }
        if let Some(rest) = name.strip_prefix("air.") {
            let parts: Vec<&str> = rest.split('.').collect();
            let base = parts[0].strip_prefix("fast_").unwrap_or(parts[0]);
            let base = base.strip_prefix("precise_").unwrap_or(base);
            let st = self.spv_type(rty, Kind::Plain);
            let float = self.is_float(rty);
            let signed = parts.get(1) == Some(&"s");
            let mut a = |tx: &mut Self, f: &mut FnState, i: usize| -> u32 {
                match args.get(i) {
                    Some(&v) => tx.value(func, f, v),
                    None => tx.fail("missing intrinsic argument"),
                }
            };
            let glsl1 = |code: u32| Some(code);
            let unary = match base {
                "fabs" | "abs" if float => glsl1(GLSL_FABS),
                "abs" => glsl1(GLSL_SABS),
                "floor" => glsl1(GLSL_FLOOR),
                "ceil" => glsl1(GLSL_CEIL),
                "trunc" => glsl1(GLSL_TRUNC),
                "round" | "rint" => glsl1(GLSL_ROUND),
                "fract" => glsl1(GLSL_FRACT),
                "sqrt" => glsl1(GLSL_SQRT),
                "rsqrt" => glsl1(GLSL_INVERSE_SQRT),
                "exp" => glsl1(GLSL_EXP),
                "exp2" => glsl1(GLSL_EXP2),
                "log" => glsl1(GLSL_LOG),
                "log2" => glsl1(GLSL_LOG2),
                "sin" => glsl1(GLSL_SIN),
                "cos" => glsl1(GLSL_COS),
                "tan" => glsl1(GLSL_TAN),
                "asin" => glsl1(GLSL_ASIN),
                "acos" => glsl1(GLSL_ACOS),
                "atan" => glsl1(GLSL_ATAN),
                "sign" => glsl1(GLSL_FSIGN),
                "normalize" => glsl1(GLSL_NORMALIZE),
                "length" => glsl1(GLSL_LENGTH),
                _ => None,
            };
            if let Some(code) = unary {
                let x = a(self, f, 0);
                let id = self.ext(f, st, code, &[x]);
                set(f, id);
                return InstFlow::Next;
            }
            let binary = match base {
                "fmax" | "max" if float => Some(GLSL_FMAX),
                "fmin" | "min" if float => Some(GLSL_FMIN),
                "max" if signed => Some(GLSL_SMAX),
                "max" => Some(GLSL_UMAX),
                "min" if signed => Some(GLSL_SMIN),
                "min" => Some(GLSL_UMIN),
                "pow" | "powr" => Some(GLSL_POW),
                "atan2" => Some(GLSL_ATAN2),
                "step" => Some(GLSL_STEP),
                "distance" => Some(GLSL_DISTANCE),
                "cross" => Some(GLSL_CROSS),
                "reflect" => Some(GLSL_REFLECT),
                _ => None,
            };
            if let Some(code) = binary {
                let x = a(self, f, 0);
                let y = a(self, f, 1);
                let id = self.ext(f, st, code, &[x, y]);
                set(f, id);
                return InstFlow::Next;
            }
            let ternary = match base {
                "fma" | "fmuladd" => Some(GLSL_FMA),
                "clamp" if float => Some(GLSL_FCLAMP),
                "clamp" if signed => Some(GLSL_SCLAMP),
                "clamp" => Some(GLSL_UCLAMP),
                "mix" => Some(GLSL_FMIX),
                "smoothstep" => Some(GLSL_SMOOTHSTEP),
                _ => None,
            };
            if let Some(code) = ternary {
                let x = a(self, f, 0);
                let y = a(self, f, 1);
                let z = a(self, f, 2);
                let id = self.ext(f, st, code, &[x, y, z]);
                set(f, id);
                return InstFlow::Next;
            }
            match base {
                "saturate" => {
                    let x = a(self, f, 0);
                    let zero = self.float_splat(rty, 0.0);
                    let one = self.float_splat(rty, 1.0);
                    let id = self.ext(f, st, GLSL_FCLAMP, &[x, zero, one]);
                    set(f, id);
                }
                "dot" => {
                    let x = a(self, f, 0);
                    let y = a(self, f, 1);
                    let id = self.res(f, op::DOT, st, &[x, y]);
                    set(f, id);
                }
                "dfdx" | "dfdy" => {
                    let x = a(self, f, 0);
                    let id = self.res(f, if base == "dfdx" { op::DPDX } else { op::DPDY }, st, &[x]);
                    set(f, id);
                }
                "ctz" => {
                    let x = a(self, f, 0);
                    let id = self.ext(f, st, GLSL_FIND_ILSB, &[x]);
                    set(f, id);
                }
                "clz" => {
                    let x = a(self, f, 0);
                    let msb = self.ext(f, st, GLSL_FIND_UMSB, &[x]);
                    let c31 = self.int_splat_ty(rty, 31);
                    let id = self.res(f, op::I_SUB, st, &[c31, msb]);
                    set(f, id);
                }
                "convert" => {
                    // air.convert.<dk>.<dt>.<sk>.<st>
                    let src = args.first().copied().unwrap_or(0);
                    let sty = func.values.get(src as usize).map(|v| v.ty).unwrap_or(0);
                    let x = a(self, f, 0);
                    let dk = parts.get(1).copied().unwrap_or("f");
                    let sk = parts.get(3).copied().unwrap_or("f");
                    let s_bool = self.is_bool(sty);
                    let id = if s_bool {
                        let one = if dk == "f" { self.float_splat(rty, 1.0) } else { self.int_splat_ty(rty, 1) };
                        let zero = self.null_of(rty);
                        self.res(f, op::SELECT, st, &[x, one, zero])
                    } else {
                        let sbits = self.scalar_bits(sty);
                        let dbits = self.scalar_bits(rty);
                        match (dk, sk) {
                            ("f", "f") if sbits == dbits => x,
                            ("f", "f") => self.res(f, op::F_CONVERT, st, &[x]),
                            ("f", "s") => self.res(f, op::CONVERT_S_TO_F, st, &[x]),
                            ("f", _) => self.res(f, op::CONVERT_U_TO_F, st, &[x]),
                            ("s", "f") => self.res(f, op::CONVERT_F_TO_S, st, &[x]),
                            (_, "f") => self.res(f, op::CONVERT_F_TO_U, st, &[x]),
                            _ if sbits == dbits => x,
                            ("s", _) => self.res(f, op::S_CONVERT, st, &[x]),
                            _ => self.res(f, op::U_CONVERT, st, &[x]),
                        }
                    };
                    set(f, id);
                }
                b if b.starts_with("sample_texture")
                    || b.starts_with("sample_compare")
                    || b.starts_with("sample_depth")
                    || b.starts_with("read_texture")
                    || b.starts_with("gather_texture")
                    || b.starts_with("get_width")
                    || b.starts_with("get_height")
                    || b.starts_with("write_texture") =>
                {
                    return self.translate_texture_call(func, f, inst, b, &parts, args);
                }
                other => return self.fail(format!("unsupported intrinsic air.{other}")),
            }
            return InstFlow::Next;
        }
        if let Some(rest) = name.strip_prefix("llvm.") {
            let base = rest.split('.').next().unwrap_or("");
            let st = self.spv_type(rty, Kind::Plain);
            let code = match base {
                "fabs" => GLSL_FABS,
                "floor" => GLSL_FLOOR,
                "ceil" => GLSL_CEIL,
                "trunc" => GLSL_TRUNC,
                "sqrt" => GLSL_SQRT,
                "exp2" => GLSL_EXP2,
                "log2" => GLSL_LOG2,
                "sin" => GLSL_SIN,
                "cos" => GLSL_COS,
                "maxnum" => GLSL_FMAX,
                "minnum" => GLSL_FMIN,
                "fma" | "fmuladd" => GLSL_FMA,
                "pow" => GLSL_POW,
                _ => return self.fail(format!("unsupported intrinsic {name}")),
            };
            let ops: Vec<u32> = args.iter().map(|&v| self.value(func, f, v)).collect();
            let id = self.ext(f, st, code, &ops);
            set(f, id);
            return InstFlow::Next;
        }
        // Call of a helper defined in the module.
        let Some(&fid) = self.fn_ids.get(name) else { return self.fail(format!("call of undefined function {name}")) };
        let st = self.spv_type(rty, Kind::Plain);
        let mut ops = vec![fid];
        for &v in args {
            if matches!(m.ty(func.values[v as usize].ty), Type::Ptr { .. }) {
                return self.fail("helper call with pointer argument");
            }
            ops.push(self.value(func, f, v));
        }
        let id = self.res(f, op::FUNCTION_CALL, st, &ops);
        set(f, id);
        InstFlow::Next
    }

    fn translate_texture_call(&mut self, func: &Function, f: &mut FnState, inst: &Inst, base: &str, parts: &[&str], args: &[ValueId]) -> InstFlow {
        let rty = inst.ty;
        let Some(Bind::Image { var, ty: img_ty, depth, kind_id }) = args.first().and_then(|&a| self.bind_of(func, f, a)) else {
            return self.fail("texture call on unbound texture");
        };
        let img = self.res(f, op::LOAD, img_ty, &[var]);
        let set = |f: &mut FnState, id: u32| {
            if let Some(r) = inst.result {
                f.binds.insert(r, Bind::Val(id));
                if let Some(&v) = f.spill.get(&r) {
                    emit_into(&mut f.body, op::STORE, &[v, id]);
                }
            }
        };
        let st = self.spv_type(rty, Kind::Plain);
        let f32t = self.s.t_float(32);
        let v4f = self.s.t_vec(f32t, 4);
        let sampled_is_int = parts.get(1).is_some_and(|p| *p == "u" || *p == "s");
        let i32t = self.s.t_int(32, true);
        let v4i = self.s.t_vec(i32t, 4);
        let raw_ty = if sampled_is_int { v4i } else { v4f };
        let to_result = |tx: &mut Self, f: &mut FnState, raw: u32| -> u32 {
            // vec4 f32/i32 → declared result type (e.g. half4 / ushort4).
            let bits = tx.scalar_bits(rty);
            if bits == 32 {
                raw
            } else if tx.is_float(rty) {
                tx.res(f, op::F_CONVERT, st, &[raw])
            } else {
                tx.res(f, op::S_CONVERT, st, &[raw])
            }
        };
        let _ = kind_id;
        if base.starts_with("get_width") || base.starts_with("get_height") {
            self.s.cap(50); // ImageQuery
            let v2i = self.s.t_vec(i32t, 2);
            let lod = match args.get(1) {
                Some(&l) => self.value(func, f, l),
                None => self.s.c_i32(0),
            };
            let size = self.res(f, op::IMAGE_QUERY_SIZE_LOD, v2i, &[img, lod]);
            let comp = if base.starts_with("get_width") { 0 } else { 1 };
            let id = self.res(f, op::COMPOSITE_EXTRACT, st, &[size, comp]);
            set(f, id);
            return InstFlow::Next;
        }
        if base.starts_with("read_texture") {
            // (tex, coord int2, lod/sample, ...)
            let c = self.value(func, f, args[1]);
            let lod = match args.get(2) {
                Some(&l) => self.value(func, f, l),
                None => self.s.c_i32(0),
            };
            let ms = base.ends_with("_ms");
            let raw = self.res(f, op::IMAGE_FETCH, raw_ty, &[img, c, if ms { 0x40 } else { 0x2 }, lod]);
            let id = to_result(self, f, raw);
            set(f, id);
            return InstFlow::Next;
        }
        if base.starts_with("write_texture") {
            return self.fail("texture writes are not supported yet");
        }
        // Sampling: (tex, sampler, coord, ...)
        let Some(Bind::Sampler { var: svar }) = args.get(1).and_then(|&a| self.bind_of(func, f, a)) else {
            return self.fail("sample with unbound sampler");
        };
        let samp_t = self.s.ty(op::TYPE_SAMPLER, &[]);
        let sampler = self.res(f, op::LOAD, samp_t, &[svar]);
        let si_t = self.s.ty(op::TYPE_SAMPLED_IMAGE, &[img_ty]);
        let si = self.res(f, op::SAMPLED_IMAGE, si_t, &[img, sampler]);
        let stage_fragment = self.stage == Stage::Fragment;
        if base.starts_with("sample_compare") {
            self.compare_samplers.push(svar);
            // (tex, sampler, i32 ?, coord, ref, i1, int2 offset, i1 is_lod, float lod, i32)
            let coord = self.value(func, f, args[3]);
            let dref = self.value(func, f, args[4]);
            let zero = self.s.c_f32(0.0);
            let id = self.res(f, op::IMAGE_SAMPLE_DREF_EXPLICIT_LOD, f32t, &[si, coord, dref, 0x2, zero]);
            let id = if self.scalar_bits(rty) == 16 { self.res(f, op::F_CONVERT, st, &[id]) } else { id };
            set(f, id);
            return InstFlow::Next;
        }
        if base.starts_with("gather_texture") {
            // (tex, sampler, coord, i1, int2 offset, i32 component, i32)
            let coord = self.value(func, f, args[2]);
            let comp = match args.get(5) {
                Some(&c) => const_int(func, c).map(|k| self.s.c_u32(k as u32)).unwrap_or_else(|| self.s.c_u32(0)),
                None => self.s.c_u32(0),
            };
            let raw = self.res(f, op::IMAGE_GATHER, raw_ty, &[si, coord, comp]);
            let id = to_result(self, f, raw);
            set(f, id);
            return InstFlow::Next;
        }
        // sample_texture_{2d,cube,3d,...}: (tex, sampler, coord, [array idx], i1, [offset], i1 is_lod, float lod/bias, i32)
        let coord = self.value(func, f, args[2]);
        let cube = base.contains("cube");
        let arrayed = base.contains("array");
        let mut coord = coord;
        let mut idx = 3;
        if arrayed {
            // Append the layer index to the coordinate.
            let layer = self.value(func, f, args[3]);
            let lf = self.res(f, op::CONVERT_U_TO_F, f32t, &[layer]);
            let n = if cube { 4 } else { 3 };
            let vt = self.s.t_vec(f32t, n);
            let mut comps = Vec::new();
            for k in 0..(n - 1) {
                comps.push(self.res(f, op::COMPOSITE_EXTRACT, f32t, &[coord, k]));
            }
            comps.push(lf);
            coord = self.res(f, op::COMPOSITE_CONSTRUCT, vt, &comps);
            idx = 4;
        }
        // Skip the i1 flag and the offset vector when present (cube has none).
        let has_offset = !cube;
        let is_lod_at = idx + 1 + has_offset as usize;
        let lod_at = is_lod_at + 1;
        let is_lod = args.get(is_lod_at).and_then(|&v| const_int(func, v)).map(|k| k != 0).unwrap_or(false);
        let lod_v = args.get(lod_at).copied();
        let lod_is_zero = lod_v.map(|v| matches!(&func.values[v as usize].kind, ValueKind::Const(Const::Null) | ValueKind::Const(Const::Float(0)))).unwrap_or(true);
        let raw = if is_lod || !stage_fragment {
            let lod = match lod_v {
                Some(v) if is_lod => self.value(func, f, v),
                _ => self.s.c_f32(0.0),
            };
            self.res(f, op::IMAGE_SAMPLE_EXPLICIT_LOD, raw_ty, &[si, coord, 0x2, lod])
        } else if !lod_is_zero {
            let bias = self.value(func, f, lod_v.unwrap());
            self.res(f, op::IMAGE_SAMPLE_IMPLICIT_LOD, raw_ty, &[si, coord, 0x1, bias])
        } else {
            self.res(f, op::IMAGE_SAMPLE_IMPLICIT_LOD, raw_ty, &[si, coord])
        };
        let _ = depth;
        let id = to_result(self, f, raw);
        set(f, id);
        InstFlow::Next
    }
}

// ---------------------------------------------------------------------------
// Driver.
// ---------------------------------------------------------------------------

impl<'m> Tx<'m> {
    /// Emit the body of `func` into `f`, using the dispatcher for multi-block CFGs.
    fn emit_body(&mut self, func: &Function, f: &mut FnState, io: Option<&EntryIo>, ret_ty: TypeId) {
        let m = self.m;
        let void = matches!(m.ty(ret_ty), Type::Void);
        if func.blocks.len() <= 1 {
            let mut terminated = false;
            for inst in func.blocks.first().map(|b| b.insts.as_slice()).unwrap_or(&[]) {
                match self.translate_inst(func, f, inst, io, None, None) {
                    InstFlow::Next => {}
                    InstFlow::Return => {
                        if io.is_some() || void {
                            emit_into(&mut f.body, op::RETURN, &[]);
                        } else if let Op::Ret(Some(v)) = &inst.op {
                            let val = self.value(func, f, *v);
                            emit_into(&mut f.body, op::RETURN_VALUE, &[val]);
                        }
                        terminated = true;
                        break;
                    }
                    InstFlow::Kill => {
                        emit_into(&mut f.body, op::KILL, &[]);
                        terminated = true;
                        break;
                    }
                    InstFlow::Terminator | InstFlow::Jump(_) => {
                        emit_into(&mut f.body, op::UNREACHABLE, &[]);
                        terminated = true;
                        break;
                    }
                }
                if self.err.is_some() {
                    return;
                }
            }
            if !terminated {
                emit_into(&mut f.body, op::RETURN, &[]);
            }
            return;
        }

        // --- Dispatcher for arbitrary CFGs ---------------------------------
        // Values used outside their defining block, and phis, live in
        // Function variables.
        let mut def_block: HashMap<ValueId, usize> = HashMap::new();
        for (bi, b) in func.blocks.iter().enumerate() {
            for i in &b.insts {
                if let Some(r) = i.result {
                    def_block.insert(r, bi);
                }
            }
        }
        let mut cross: Vec<ValueId> = Vec::new();
        for (bi, b) in func.blocks.iter().enumerate() {
            for i in &b.insts {
                for u in operands(&i.op) {
                    if let Some(&d) = def_block.get(&u) {
                        if d != bi && !cross.contains(&u) {
                            cross.push(u);
                        }
                    }
                }
                if let Op::Phi { incoming } = &i.op {
                    for (v, pb) in incoming {
                        if let Some(&d) = def_block.get(v) {
                            if d != *pb as usize && !cross.contains(v) {
                                cross.push(*v);
                            }
                        }
                    }
                }
            }
        }
        for &v in &cross {
            let ty = func.values[v as usize].ty;
            if matches!(m.ty(ty), Type::Ptr { .. }) {
                // Pointers stay bound (allocas/GEP chains are re-derived where
                // they dominate); only data values are spilled.
                continue;
            }
            let st = self.spv_type(ty, Kind::Plain);
            let pt = self.s.t_ptr(SC_FUNCTION, st);
            let var = self.s.id();
            emit_into(&mut f.vars, op::VARIABLE, &[pt, var, SC_FUNCTION]);
            f.spill.insert(v, var);
        }
        for b in &func.blocks {
            for i in &b.insts {
                if let (Op::Phi { .. }, Some(r)) = (&i.op, i.result) {
                    let st = self.spv_type(i.ty, Kind::Plain);
                    let pt = self.s.t_ptr(SC_FUNCTION, st);
                    let var = self.s.id();
                    emit_into(&mut f.vars, op::VARIABLE, &[pt, var, SC_FUNCTION]);
                    f.phi_vars.insert(r, var);
                }
            }
        }
        let i32t = self.s.t_int(32, true);
        let state_pt = self.s.t_ptr(SC_FUNCTION, i32t);
        let state = self.s.id();
        emit_into(&mut f.vars, op::VARIABLE, &[state_pt, state, SC_FUNCTION]);
        let ret_var = if !void && io.is_none() {
            let st = self.spv_type(ret_ty, Kind::Plain);
            let pt = self.s.t_ptr(SC_FUNCTION, st);
            let v = self.s.id();
            emit_into(&mut f.vars, op::VARIABLE, &[pt, v, SC_FUNCTION]);
            Some(v)
        } else {
            None
        };
        let (header, body, sw_merge, cont, exit) = (self.s.id(), self.s.id(), self.s.id(), self.s.id(), self.s.id());
        let case_labels: Vec<u32> = func.blocks.iter().map(|_| self.s.id()).collect();
        let c0 = self.s.c_i32(0);
        emit_into(&mut f.body, op::STORE, &[state, c0]);
        emit_into(&mut f.body, op::BRANCH, &[header]);
        emit_into(&mut f.body, op::LABEL, &[header]);
        emit_into(&mut f.body, op::LOOP_MERGE, &[exit, cont, 0]);
        emit_into(&mut f.body, op::BRANCH, &[body]);
        emit_into(&mut f.body, op::LABEL, &[body]);
        let s = self.res(f, op::LOAD, i32t, &[state]);
        emit_into(&mut f.body, op::SELECTION_MERGE, &[sw_merge, 0]);
        let mut sw = vec![s, sw_merge];
        for (i, &l) in case_labels.iter().enumerate() {
            sw.push(i as u32);
            sw.push(l);
        }
        emit_into(&mut f.body, op::SWITCH, &sw);

        // Where each pointer-producing instruction lives (for re-derivation).
        let mut ptr_defs: HashMap<ValueId, &Inst> = HashMap::new();
        for b in &func.blocks {
            for i in &b.insts {
                if let Some(r) = i.result {
                    if matches!(m.ty(i.ty), Type::Ptr { .. }) && matches!(i.op, Op::Gep { .. } | Op::Cast { .. }) {
                        ptr_defs.insert(r, i);
                    }
                }
            }
        }
        for (bi, b) in func.blocks.iter().enumerate() {
            emit_into(&mut f.body, op::LABEL, &[case_labels[bi]]);
            f.loaded.clear();
            // Pointers (access chains) cannot live in variables: re-derive
            // the ones defined in other blocks.
            let mut need: Vec<ValueId> = Vec::new();
            for i in &b.insts {
                let mut uses = operands(&i.op);
                if let Op::Phi { incoming } = &i.op {
                    uses.extend(incoming.iter().map(|x| x.0));
                }
                for u in uses {
                    if ptr_defs.contains_key(&u) && def_block.get(&u) != Some(&bi) {
                        need.push(u);
                    }
                }
            }
            // Also successors' phi inputs are evaluated in this block.
            let mut done: Vec<ValueId> = Vec::new();
            for v in need {
                self.rematerialize(func, f, v, &ptr_defs, &mut done);
            }
            // Phis: read their variables.
            for i in &b.insts {
                if let (Op::Phi { .. }, Some(r)) = (&i.op, i.result) {
                    let st = self.spv_type(i.ty, Kind::Plain);
                    let var = f.phi_vars[&r];
                    let id = self.res(f, op::LOAD, st, &[var]);
                    f.binds.insert(r, Bind::Val(id));
                    if let Some(&sv) = f.spill.get(&r) {
                        emit_into(&mut f.body, op::STORE, &[sv, id]);
                    }
                }
            }
            let mut ended = false;
            for inst in &b.insts {
                if matches!(inst.op, Op::Phi { .. }) {
                    continue;
                }
                match self.translate_inst(func, f, inst, io, ret_var, Some(exit)) {
                    InstFlow::Next => {}
                    InstFlow::Kill => {
                        emit_into(&mut f.body, op::KILL, &[]);
                        ended = true;
                        break;
                    }
                    InstFlow::Return | InstFlow::Jump(_) => {
                        emit_into(&mut f.body, op::BRANCH, &[exit]);
                        ended = true;
                        break;
                    }
                    InstFlow::Terminator => {
                        self.emit_transfer(func, f, bi, &inst.op, state);
                        emit_into(&mut f.body, op::BRANCH, &[sw_merge]);
                        ended = true;
                        break;
                    }
                }
                if self.err.is_some() {
                    return;
                }
            }
            if !ended {
                emit_into(&mut f.body, op::BRANCH, &[sw_merge]);
            }
        }
        emit_into(&mut f.body, op::LABEL, &[sw_merge]);
        emit_into(&mut f.body, op::BRANCH, &[cont]);
        emit_into(&mut f.body, op::LABEL, &[cont]);
        emit_into(&mut f.body, op::BRANCH, &[header]);
        emit_into(&mut f.body, op::LABEL, &[exit]);
        match ret_var {
            Some(rv) => {
                let st = self.spv_type(ret_ty, Kind::Plain);
                let v = self.res(f, op::LOAD, st, &[rv]);
                emit_into(&mut f.body, op::RETURN_VALUE, &[v]);
            }
            None => emit_into(&mut f.body, op::RETURN, &[]),
        }
    }

    fn rematerialize(&mut self, func: &Function, f: &mut FnState, v: ValueId, defs: &HashMap<ValueId, &Inst>, done: &mut Vec<ValueId>) {
        if done.contains(&v) {
            return;
        }
        let Some(inst) = defs.get(&v) else { return };
        let base = match &inst.op {
            Op::Gep { base, .. } => *base,
            Op::Cast { val, .. } => *val,
            _ => return,
        };
        self.rematerialize(func, f, base, defs, done);
        let _ = self.translate_inst(func, f, inst, None, None, None);
        done.push(v);
    }

    /// Store phi inputs of the successors and the next state.
    fn emit_transfer(&mut self, func: &Function, f: &mut FnState, bi: usize, term: &Op, state: u32) {
        let succs: Vec<u32> = match term {
            Op::Br { t, f: fl, .. } => {
                let mut v = vec![*t];
                if let Some(x) = fl {
                    v.push(*x);
                }
                v
            }
            Op::Switch { default, cases, .. } => {
                let mut v = vec![*default];
                v.extend(cases.iter().map(|c| c.1));
                v
            }
            _ => vec![],
        };
        // Phi values first (all loaded before any store).
        let mut stores = Vec::new();
        for &sb in &succs {
            let Some(block) = func.blocks.get(sb as usize) else { continue };
            for i in &block.insts {
                if let (Op::Phi { incoming }, Some(r)) = (&i.op, i.result) {
                    if let Some((v, _)) = incoming.iter().find(|(_, p)| *p as usize == bi) {
                        let val = self.value(func, f, *v);
                        stores.push((f.phi_vars[&r], val));
                    }
                }
            }
        }
        for (var, val) in stores {
            emit_into(&mut f.body, op::STORE, &[var, val]);
        }
        let i32t = self.s.t_int(32, true);
        let next = match term {
            Op::Br { cond: None, t, .. } => self.s.c_i32(*t as i32),
            Op::Br { cond: Some(c), t, f: Some(fl) } => {
                let cv = self.value(func, f, *c);
                let a = self.s.c_i32(*t as i32);
                let b = self.s.c_i32(*fl as i32);
                self.res(f, op::SELECT, i32t, &[cv, a, b])
            }
            Op::Switch { cond, default, cases } => {
                let cv = self.value(func, f, *cond);
                let bt = self.s.t_bool();
                let mut acc = self.s.c_i32(*default as i32);
                for &(cval, target) in cases.iter().rev() {
                    let k = self.value(func, f, cval);
                    let eq = self.res(f, op::I_EQUAL, bt, &[cv, k]);
                    let tv = self.s.c_i32(target as i32);
                    acc = self.res(f, op::SELECT, i32t, &[eq, tv, acc]);
                }
                acc
            }
            _ => self.s.c_i32(-1),
        };
        emit_into(&mut f.body, op::STORE, &[state, next]);
    }
}

fn operands(o: &Op) -> Vec<ValueId> {
    match o {
        Op::Bin { lhs, rhs, .. } => vec![*lhs, *rhs],
        Op::FNeg(v) | Op::Freeze(v) => vec![*v],
        Op::Cast { val, .. } => vec![*val],
        Op::Cmp { lhs, rhs, .. } => vec![*lhs, *rhs],
        Op::Select { cond, t, f } => vec![*cond, *t, *f],
        Op::ExtractElt { vec, idx } => vec![*vec, *idx],
        Op::InsertElt { vec, elt, idx } => vec![*vec, *elt, *idx],
        Op::Shuffle { a, b, mask } => vec![*a, *b, *mask],
        Op::ExtractVal { agg, .. } => vec![*agg],
        Op::InsertVal { agg, val, .. } => vec![*agg, *val],
        Op::Gep { base, indices, .. } => {
            let mut v = vec![*base];
            v.extend(indices);
            v
        }
        Op::Load { ptr } => vec![*ptr],
        Op::Store { ptr, val } => vec![*ptr, *val],
        Op::Call { args, .. } => args.clone(),
        Op::Ret(Some(v)) => vec![*v],
        Op::Br { cond: Some(c), .. } => vec![*c],
        Op::Switch { cond, .. } => vec![*cond],
        _ => vec![],
    }
}

/// Translate one AIR entry point of `m` to a SPIR-V module.
pub fn translate(m: &Module, entry: &EntryInfo) -> Result<Translated, String> {
    let mut tx = Tx {
        m,
        s: Spv::new(),
        types: HashMap::new(),
        uses_f16: false,
        uses_i16: false,
        err: None,
        fn_ids: HashMap::new(),
        stage: entry.stage,
        compare_samplers: Vec::new(),
    };
    let mut const_sampler_vars: Vec<(u32, usize)> = Vec::new();
    tx.s.cap(1); // Shader
    let set = if entry.stage == Stage::Vertex { 0 } else { 1 };
    let func = &m.functions[entry.function];

    // Helper functions first (they may be called from the entry).
    let helpers: Vec<usize> = m
        .functions
        .iter()
        .enumerate()
        .filter(|(i, f)| *i != entry.function && !f.is_proto)
        .map(|(i, _)| i)
        .collect();
    for &hi in &helpers {
        let id = tx.s.id();
        tx.fn_ids.insert(m.functions[hi].name.clone(), id);
    }
    for &hi in &helpers {
        let hf = &m.functions[hi];
        let (params, ret) = match m.ty(hf.fn_ty) {
            Type::Function { params, ret, .. } => (params.clone(), *ret),
            _ => return Err("helper without function type".into()),
        };
        if params.iter().any(|p| matches!(m.ty(*p), Type::Ptr { .. })) {
            continue; // only reachable through a call, which then fails clearly
        }
        let rt = tx.spv_type(ret, Kind::Plain);
        let pts: Vec<u32> = params.iter().map(|&p| tx.spv_type(p, Kind::Plain)).collect();
        let mut fty_ops = vec![rt];
        fty_ops.extend(&pts);
        let fty = tx.s.ty(op::TYPE_FUNCTION, &fty_ops);
        let fid = tx.fn_ids[&hf.name];
        let mut st = FnState {
            binds: HashMap::new(),
            spill: HashMap::new(),
            phi_vars: HashMap::new(),
            loaded: HashMap::new(),
            body: Vec::new(),
            vars: Vec::new(),
        };
        let mut head = Vec::new();
        emit_into(&mut head, op::FUNCTION, &[rt, fid, 0, fty]);
        for (i, &pt) in pts.iter().enumerate() {
            let pid = tx.s.id();
            emit_into(&mut head, op::FUNCTION_PARAMETER, &[pt, pid]);
            st.binds.insert(hf.first_arg + i as u32, Bind::Val(pid));
        }
        tx.emit_body(hf, &mut st, None, ret);
        if let Some(e) = tx.err.take() {
            return Err(format!("{}: {e}", hf.name));
        }
        let label = tx.s.id();
        tx.s.functions.extend(head);
        emit_into(&mut tx.s.functions, op::LABEL, &[label]);
        tx.s.functions.extend(st.vars);
        tx.s.functions.extend(st.body);
        emit_into(&mut tx.s.functions, op::FUNCTION_END, &[]);
    }

    // --- Entry interface -------------------------------------------------
    let params = match m.ty(func.fn_ty) {
        Type::Function { params, .. } => params.clone(),
        _ => return Err("entry without function type".into()),
    };
    let ret_ty = match m.ty(func.fn_ty) {
        Type::Function { ret, .. } => *ret,
        _ => unreachable!(),
    };
    let mut st = FnState {
        binds: HashMap::new(),
        spill: HashMap::new(),
        phi_vars: HashMap::new(),
        loaded: HashMap::new(),
        body: Vec::new(),
        vars: Vec::new(),
    };
    let mut interface: Vec<u32> = Vec::new();
    let mut resources = Vec::new();
    let mut vertex_inputs = Vec::new();
    let mut stage_inputs = Vec::new();
    let mut prologue: Vec<(ValueId, u32, u32, TypeId, bool)> = Vec::new(); // (arg, var, iface ty, llvm ty, float)

    // Texture usage: decide sampled component type per texture argument.
    let mut tex_int: HashMap<ValueId, bool> = HashMap::new();
    for b in &func.blocks {
        for i in &b.insts {
            if let Op::Call { callee, args, .. } = &i.op {
                if let Some(ValueKind::Function(fi)) = func.values.get(*callee as usize).map(|v| &v.kind) {
                    let n = &m.functions[*fi].name;
                    if n.starts_with("air.read_texture") || n.starts_with("air.sample_texture") || n.starts_with("air.gather_texture") {
                        let int = n.split('.').nth(2).is_some_and(|p| p == "u" || p == "s");
                        if let Some(&a) = args.first() {
                            tex_int.insert(a, int);
                        }
                    }
                }
            }
        }
    }

    for (i, kind) in entry.args.iter().enumerate() {
        let arg = func.first_arg + i as u32;
        let lty = params[i];
        match kind {
            ArgKind::Buffer { slot, writable } => {
                let pointee = match m.ty(lty) {
                    Type::Ptr { pointee: Some(p), .. } => *p,
                    _ => return Err("buffer argument without pointee".into()),
                };
                let elem = tx.spv_type(pointee, Kind::Laid);
                let (size, align) = layout_of(m, pointee);
                let stride = size.next_multiple_of(align.max(1)).max(4) as u32;
                let rt = tx.s.id();
                emit_into(&mut tx.s.globals, op::TYPE_RUNTIME_ARRAY, &[rt, elem]);
                tx.s.decorate(rt, DEC_ARRAY_STRIDE, &[stride]);
                let block = tx.s.unique_struct(&[rt]);
                tx.s.decorate(block, DEC_BLOCK, &[]);
                tx.s.member_decorate(block, 0, DEC_OFFSET, &[0]);
                if !writable {
                    tx.s.member_decorate(block, 0, DEC_NON_WRITABLE, &[]);
                }
                let pt = tx.s.t_ptr(SC_STORAGE_BUFFER, block);
                let var = tx.s.global_var(pt, SC_STORAGE_BUFFER, None);
                let binding = BINDING_BUFFER_BASE + slot;
                tx.s.decorate(var, DEC_DESCRIPTOR_SET, &[set]);
                tx.s.decorate(var, DEC_BINDING, &[binding]);
                tx.s.name(var, &format!("buffer{slot}"));
                st.binds.insert(arg, Bind::Ptr { id: var, sc: SC_STORAGE_BUFFER, kind: Kind::Laid, wrapped: true, elem: pointee });
                resources.push(Resource::Buffer { slot: *slot, binding });
            }
            ArgKind::Texture { slot, kind, write } => {
                if *write {
                    return Err("writable textures are not supported yet".into());
                }
                let int = tex_int.get(&arg).copied().unwrap_or(false);
                let sampled = if int { tx.s.t_int(32, true) } else { tx.s.t_float(32) };
                let (dim, depth, arrayed, ms) = match kind {
                    TexKind::Tex2D => (1, 0, 0, 0),
                    TexKind::Tex2DArray => (1, 0, 1, 0),
                    TexKind::Tex2DMS => (1, 0, 0, 1),
                    TexKind::Tex3D => (2, 0, 0, 0),
                    TexKind::Cube => (3, 0, 0, 0),
                    TexKind::CubeArray => {
                        tx.s.cap(45);
                        (3, 0, 1, 0)
                    }
                    TexKind::Depth2D => (1, 1, 0, 0),
                    TexKind::Depth2DArray => (1, 1, 1, 0),
                    TexKind::DepthCube => (3, 1, 0, 0),
                    TexKind::Other(n) => return Err(format!("texture type {n}")),
                };
                let img_ty = tx.s.ty(op::TYPE_IMAGE, &[sampled, dim, depth, arrayed, ms, 1, 0]);
                let pt = tx.s.t_ptr(SC_UNIFORM_CONSTANT, img_ty);
                let var = tx.s.global_var(pt, SC_UNIFORM_CONSTANT, None);
                tx.s.decorate(var, DEC_DESCRIPTOR_SET, &[set]);
                tx.s.decorate(var, DEC_BINDING, &[*slot]);
                tx.s.name(var, &format!("texture{slot}"));
                st.binds.insert(arg, Bind::Image { var, ty: img_ty, depth: depth == 1, kind_id: dim as u8 });
                resources.push(Resource::Texture { slot: *slot, binding: *slot, kind: kind.clone() });
            }
            ArgKind::Sampler { slot } => {
                let samp_t = tx.s.ty(op::TYPE_SAMPLER, &[]);
                let pt = tx.s.t_ptr(SC_UNIFORM_CONSTANT, samp_t);
                let var = tx.s.global_var(pt, SC_UNIFORM_CONSTANT, None);
                let binding = BINDING_SAMPLER_BASE + slot;
                tx.s.decorate(var, DEC_DESCRIPTOR_SET, &[set]);
                tx.s.decorate(var, DEC_BINDING, &[binding]);
                st.binds.insert(arg, Bind::Sampler { var });
                resources.push(Resource::Sampler { slot: *slot, binding });
            }
            ArgKind::VertexInput { location } => {
                let (ity, float) = tx.interface_type(lty);
                let pt = tx.s.t_ptr(SC_INPUT, ity);
                let var = tx.s.global_var(pt, SC_INPUT, None);
                tx.s.decorate(var, DEC_LOCATION, &[*location]);
                interface.push(var);
                prologue.push((arg, var, ity, lty, float));
                vertex_inputs.push(VertexInputInfo { location: *location, components: tx.vec_len(lty), integer: !float });
            }
            ArgKind::StageIn { user, flat, centroid, no_perspective } => {
                let (ity, float) = tx.interface_type(lty);
                let pt = tx.s.t_ptr(SC_INPUT, ity);
                let var = tx.s.global_var(pt, SC_INPUT, None);
                tx.s.decorate(var, DEC_LOCATION, &[varying_location(user)]);
                stage_inputs.push((varying_location(user), tx.vec_len(lty), !float));
                if *flat || !float {
                    tx.s.decorate(var, DEC_FLAT, &[]);
                }
                if *centroid {
                    tx.s.decorate(var, DEC_CENTROID, &[]);
                }
                if *no_perspective {
                    tx.s.decorate(var, DEC_NO_PERSPECTIVE, &[]);
                }
                interface.push(var);
                prologue.push((arg, var, ity, lty, float));
            }
            ArgKind::Position => {
                let (ity, float) = tx.interface_type(lty);
                let pt = tx.s.t_ptr(SC_INPUT, ity);
                let var = tx.s.global_var(pt, SC_INPUT, None);
                tx.s.decorate(var, DEC_BUILTIN, &[15]); // FragCoord
                interface.push(var);
                prologue.push((arg, var, ity, lty, float));
            }
            ArgKind::FrontFacing => {
                let bt = tx.s.t_bool();
                let pt = tx.s.t_ptr(SC_INPUT, bt);
                let var = tx.s.global_var(pt, SC_INPUT, None);
                tx.s.decorate(var, DEC_BUILTIN, &[17]);
                interface.push(var);
                prologue.push((arg, var, bt, lty, false));
            }
            ArgKind::VertexId | ArgKind::InstanceId => {
                let it = tx.s.t_int(32, true);
                let pt = tx.s.t_ptr(SC_INPUT, it);
                let var = tx.s.global_var(pt, SC_INPUT, None);
                tx.s.decorate(var, DEC_BUILTIN, &[if matches!(kind, ArgKind::VertexId) { 42 } else { 43 }]);
                interface.push(var);
                prologue.push((arg, var, it, lty, false));
            }
            ArgKind::Unsupported(n) => return Err(format!("unsupported argument kind {n}")),
        }
    }

    // Constexpr samplers: `__air_sampler_state` globals.
    let mut const_samplers = 0u32;
    for (gi, g) in m.globals.iter().enumerate() {
        if !g.name.starts_with("__air_sampler_state") {
            continue;
        }
        let state = g
            .init
            .and_then(|v| match &m.values.get(v as usize)?.kind {
                ValueKind::Const(Const::Int(k)) => Some(*k as u64),
                _ => None,
            })
            .unwrap_or(0);
        let samp_t = tx.s.ty(op::TYPE_SAMPLER, &[]);
        let pt = tx.s.t_ptr(SC_UNIFORM_CONSTANT, samp_t);
        let var = tx.s.global_var(pt, SC_UNIFORM_CONSTANT, None);
        let binding = BINDING_CONST_SAMPLER_BASE + const_samplers;
        const_samplers += 1;
        tx.s.decorate(var, DEC_DESCRIPTOR_SET, &[set]);
        tx.s.decorate(var, DEC_BINDING, &[binding]);
        let gv = m.values.iter().position(|v| v.kind == ValueKind::Global(gi)).unwrap_or(usize::MAX) as u32;
        st.binds.insert(gv, Bind::Sampler { var });
        const_sampler_vars.push((var, resources.len()));
        resources.push(Resource::ConstSampler { state, binding, compare: false });
    }
    // Other module globals: constant tables become Private variables.
    for (gi, g) in m.globals.iter().enumerate() {
        if g.name.starts_with("__air_sampler_state") {
            continue;
        }
        let gv = m.values.iter().position(|v| v.kind == ValueKind::Global(gi)).unwrap_or(usize::MAX) as u32;
        let ty = tx.spv_type(g.value_ty, Kind::Plain);
        let init = g.init.and_then(|v| match &m.values.get(v as usize)?.kind {
            ValueKind::Const(c) => Some((m.values[v as usize].ty, c.clone())),
            _ => None,
        });
        let init_id = init.map(|(t, c)| tx.constant(t, &c, &m.values));
        let pt = tx.s.t_ptr(SC_PRIVATE, ty);
        let var = tx.s.global_var(pt, SC_PRIVATE, init_id);
        st.binds.insert(gv, Bind::Ptr { id: var, sc: SC_PRIVATE, kind: Kind::Plain, wrapped: false, elem: g.value_ty });
    }

    // Outputs.
    let ret_members: Vec<TypeId> = match m.ty(ret_ty) {
        Type::Struct { elems, .. } => elems.clone(),
        Type::Void => vec![],
        _ => vec![ret_ty],
    };
    let mut io = EntryIo { outputs: Vec::new() };
    let mut render_targets = Vec::new();
    let mut depth_out = false;
    for (k, out) in entry.outputs.iter().enumerate() {
        let lty = *ret_members.get(k).ok_or("output without return member")?;
        let (ity, float) = tx.interface_type(lty);
        let pt = tx.s.t_ptr(SC_OUTPUT, ity);
        let var = tx.s.global_var(pt, SC_OUTPUT, None);
        let mut is_pos = false;
        match out {
            OutKind::Position => {
                tx.s.decorate(var, DEC_BUILTIN, &[0]);
                is_pos = true;
            }
            OutKind::PointSize => tx.s.decorate(var, DEC_BUILTIN, &[1]),
            OutKind::Varying(user) => {
                tx.s.decorate(var, DEC_LOCATION, &[varying_location(user)]);
                if !float {
                    tx.s.decorate(var, DEC_FLAT, &[]);
                }
            }
            OutKind::RenderTarget(i) => {
                tx.s.decorate(var, DEC_LOCATION, &[*i]);
                render_targets.push(*i);
            }
            OutKind::Depth => {
                tx.s.decorate(var, DEC_BUILTIN, &[22]);
                depth_out = true;
            }
            OutKind::ClipDistance => return Err("clip distance outputs are not supported yet".into()),
            OutKind::Unsupported(n) => return Err(format!("unsupported output {n}")),
        }
        interface.push(var);
        io.outputs.push((var, ity, lty, is_pos, float));
    }

    // Entry prologue: load and convert stage inputs.
    for &(arg, var, ity, lty, float) in &prologue {
        let raw = tx.res(&mut st, op::LOAD, ity, &[var]);
        let lt = tx.spv_type(lty, Kind::Plain);
        let v = if matches!(m.ty(lty), Type::Int(1)) {
            raw
        } else if tx.scalar_bits(lty) != 32 {
            if float {
                tx.res(&mut st, op::F_CONVERT, lt, &[raw])
            } else {
                tx.res(&mut st, op::S_CONVERT, lt, &[raw])
            }
        } else {
            raw
        };
        st.binds.insert(arg, Bind::Val(v));
    }
    tx.emit_body(func, &mut st, Some(&io), ret_ty);
    if let Some(e) = tx.err.take() {
        return Err(e);
    }
    let void = tx.s.t_void();
    let fty = tx.s.ty(op::TYPE_FUNCTION, &[void]);
    let main = tx.s.id();
    let label = tx.s.id();
    let mut fbuf = Vec::new();
    emit_into(&mut fbuf, op::FUNCTION, &[void, main, 0, fty]);
    emit_into(&mut fbuf, op::LABEL, &[label]);
    fbuf.extend(st.vars);
    fbuf.extend(st.body);
    emit_into(&mut fbuf, op::FUNCTION_END, &[]);
    tx.s.functions.extend(fbuf);

    let model = if entry.stage == Stage::Vertex { 0 } else { 4 };
    let mut ep = vec![model, main];
    ep.extend(string_words("main"));
    ep.extend(&interface);
    emit_into(&mut tx.s.entry, op::ENTRY_POINT, &ep);
    if entry.stage == Stage::Fragment {
        emit_into(&mut tx.s.modes, op::EXECUTION_MODE, &[main, 7]);
        if depth_out {
            emit_into(&mut tx.s.modes, op::EXECUTION_MODE, &[main, 12]);
        }
    }
    for (var, ri) in const_sampler_vars {
        if tx.compare_samplers.contains(&var) {
            if let Resource::ConstSampler { compare, .. } = &mut resources[ri] {
                *compare = true;
            }
        }
    }
    let (uses_float16, uses_int16) = (tx.uses_f16, tx.uses_i16);
    let _ = (op::UNDEF, op::COPY_OBJECT, op::IMAGE_READ, op::IMAGE_WRITE, op::IMAGE_QUERY_SIZE, op::IMAGE_SAMPLE_DREF_IMPLICIT_LOD, op::BRANCH_CONDITIONAL, op::RETURN_VALUE, SC_INPUT);
    Ok(Translated {
        stage: entry.stage,
        spirv: tx.s.finish(),
        set,
        resources,
        vertex_inputs,
        render_targets,
        stage_inputs,
        uses_float16,
        uses_int16,
    })
}

/// A vertex shader that writes `Position = 0` and zero to every given
/// varying; used to validate fragment shaders on their own.
pub fn emit_stub_vertex(varyings: &[(u32, u32, bool)]) -> Vec<u32> {
    let mut s = Spv::new();
    s.cap(1);
    let void = s.t_void();
    let fty = s.ty(op::TYPE_FUNCTION, &[void]);
    let f32t = s.t_float(32);
    let v4 = s.t_vec(f32t, 4);
    let pos_pt = s.t_ptr(SC_OUTPUT, v4);
    let pos = s.global_var(pos_pt, SC_OUTPUT, None);
    s.decorate(pos, DEC_BUILTIN, &[0]);
    let mut iface = vec![pos];
    let mut stores = Vec::new();
    let null4 = s.constant(op::CONSTANT_NULL, v4, &[]);
    stores.push((pos, null4));
    for &(loc, n, int) in varyings {
        let scalar = if int { s.t_int(32, true) } else { s.t_float(32) };
        let t = if n > 1 { s.t_vec(scalar, n) } else { scalar };
        let pt = s.t_ptr(SC_OUTPUT, t);
        let v = s.global_var(pt, SC_OUTPUT, None);
        s.decorate(v, DEC_LOCATION, &[loc]);
        if int {
            s.decorate(v, DEC_FLAT, &[]);
        }
        let z = s.constant(op::CONSTANT_NULL, t, &[]);
        iface.push(v);
        stores.push((v, z));
    }
    let main = s.id();
    let label = s.id();
    let mut body = Vec::new();
    emit_into(&mut body, op::FUNCTION, &[void, main, 0, fty]);
    emit_into(&mut body, op::LABEL, &[label]);
    for (v, z) in stores {
        emit_into(&mut body, op::STORE, &[v, z]);
    }
    emit_into(&mut body, op::RETURN, &[]);
    emit_into(&mut body, op::FUNCTION_END, &[]);
    s.functions = body;
    let mut ep = vec![0, main];
    ep.extend(string_words("main"));
    ep.extend(iface);
    emit_into(&mut s.entry, op::ENTRY_POINT, &ep);
    s.finish()
}

/// Fragment shader writing opaque white to render targets `0..n`.
pub fn emit_stub_fragment(targets: u32) -> Vec<u32> {
    let mut s = Spv::new();
    s.cap(1);
    let void = s.t_void();
    let fty = s.ty(op::TYPE_FUNCTION, &[void]);
    let f32t = s.t_float(32);
    let v4 = s.t_vec(f32t, 4);
    let pt = s.t_ptr(SC_OUTPUT, v4);
    let one = s.c_f32(1.0);
    let white = s.constant(op::CONSTANT_COMPOSITE, v4, &[one, one, one, one]);
    let mut iface = Vec::new();
    for i in 0..targets.max(1) {
        let v = s.global_var(pt, SC_OUTPUT, None);
        s.decorate(v, DEC_LOCATION, &[i]);
        iface.push(v);
    }
    let main = s.id();
    let label = s.id();
    let mut body = Vec::new();
    emit_into(&mut body, op::FUNCTION, &[void, main, 0, fty]);
    emit_into(&mut body, op::LABEL, &[label]);
    for &v in &iface {
        emit_into(&mut body, op::STORE, &[v, white]);
    }
    emit_into(&mut body, op::RETURN, &[]);
    emit_into(&mut body, op::FUNCTION_END, &[]);
    s.functions = body;
    let mut ep = vec![4, main];
    ep.extend(string_words("main"));
    ep.extend(iface);
    emit_into(&mut s.entry, op::ENTRY_POINT, &ep);
    emit_into(&mut s.modes, op::EXECUTION_MODE, &[main, 7]);
    s.finish()
}

/// Built-in SPIR-V for well-known engine shaders that apps compile from
/// MSL source at run time (no AIR bitcode available). Currently Unity's
/// render-target clear pair: `pos = VP * (ObjectToWorld * POSITION)`,
/// `COLOR0` passed through to render target 0.
pub fn builtin_shader(name: &str) -> Option<Translated> {
    match name {
        "mtlClearVertexShader" => Some(builtin_clear_vertex()),
        "mtlClearFragmentShader" => Some(builtin_clear_fragment()),
        _ => None,
    }
}

fn builtin_clear_vertex() -> Translated {
    let mut s = Spv::new();
    s.cap(1);
    let void = s.t_void();
    let fty = s.ty(op::TYPE_FUNCTION, &[void]);
    let f32t = s.t_float(32);
    let v4 = s.t_vec(f32t, 4);
    let in_pt = s.t_ptr(SC_INPUT, v4);
    let out_pt = s.t_ptr(SC_OUTPUT, v4);
    let in_pos = s.global_var(in_pt, SC_INPUT, None);
    s.decorate(in_pos, DEC_LOCATION, &[0]);
    let in_col = s.global_var(in_pt, SC_INPUT, None);
    s.decorate(in_col, DEC_LOCATION, &[1]);
    let out_pos = s.global_var(out_pt, SC_OUTPUT, None);
    s.decorate(out_pos, DEC_BUILTIN, &[0]);
    let out_col = s.global_var(out_pt, SC_OUTPUT, None);
    s.decorate(out_col, DEC_LOCATION, &[varying_location("user(COLOR0)")]);
    // Buffer 0: runtime array of float4 (two float4x4 as rows).
    let rt = s.id();
    emit_into(&mut s.globals, op::TYPE_RUNTIME_ARRAY, &[rt, v4]);
    s.decorate(rt, DEC_ARRAY_STRIDE, &[16]);
    let block = s.unique_struct(&[rt]);
    s.decorate(block, DEC_BLOCK, &[]);
    s.member_decorate(block, 0, DEC_OFFSET, &[0]);
    s.member_decorate(block, 0, DEC_NON_WRITABLE, &[]);
    let bpt = s.t_ptr(SC_STORAGE_BUFFER, block);
    let buf = s.global_var(bpt, SC_STORAGE_BUFFER, None);
    s.decorate(buf, DEC_DESCRIPTOR_SET, &[0]);
    s.decorate(buf, DEC_BINDING, &[BINDING_BUFFER_BASE]);
    let elem_pt = s.t_ptr(SC_STORAGE_BUFFER, v4);
    let c: Vec<u32> = (0..8).map(|i| s.c_u32(i)).collect();

    let main = s.id();
    let label = s.id();
    let mut b = Vec::new();
    let mut res = |s: &mut Spv, b: &mut Vec<u32>, opcode: u16, ty: u32, ops: &[u32]| -> u32 {
        let id = s.id();
        let mut v = vec![ty, id];
        v.extend_from_slice(ops);
        emit_into(b, opcode, &v);
        id
    };
    emit_into(&mut b, op::FUNCTION, &[void, main, 0, fty]);
    emit_into(&mut b, op::LABEL, &[label]);
    let p = res(&mut s, &mut b, op::LOAD, v4, &[in_pos]);
    let mut m = Vec::new();
    for i in 0..8 {
        let ptr = res(&mut s, &mut b, op::ACCESS_CHAIN, elem_pt, &[buf, c[0], c[i]]);
        m.push(res(&mut s, &mut b, op::LOAD, v4, &[ptr]));
    }
    let comp = |s: &mut Spv, b: &mut Vec<u32>, v: u32, k: u32| -> u32 {
        let id = s.id();
        emit_into(b, op::COMPOSITE_EXTRACT, &[f32t, id, v, k]);
        id
    };
    // w = m0*p.x + m1*p.y + m2*p.z + m3
    let px = comp(&mut s, &mut b, p, 0);
    let py = comp(&mut s, &mut b, p, 1);
    let pz = comp(&mut s, &mut b, p, 2);
    let t0 = res(&mut s, &mut b, 142, v4, &[m[0], px]); // OpVectorTimesScalar
    let t1 = res(&mut s, &mut b, 142, v4, &[m[1], py]);
    let t2 = res(&mut s, &mut b, 142, v4, &[m[2], pz]);
    let a0 = res(&mut s, &mut b, op::F_ADD, v4, &[t0, t1]);
    let a1 = res(&mut s, &mut b, op::F_ADD, v4, &[a0, t2]);
    let w = res(&mut s, &mut b, op::F_ADD, v4, &[a1, m[3]]);
    // clip = m4*w.x + m5*w.y + m6*w.z + m7*w.w
    let wx = comp(&mut s, &mut b, w, 0);
    let wy = comp(&mut s, &mut b, w, 1);
    let wz = comp(&mut s, &mut b, w, 2);
    let ww = comp(&mut s, &mut b, w, 3);
    let u0 = res(&mut s, &mut b, 142, v4, &[m[4], wx]);
    let u1 = res(&mut s, &mut b, 142, v4, &[m[5], wy]);
    let u2 = res(&mut s, &mut b, 142, v4, &[m[6], wz]);
    let u3 = res(&mut s, &mut b, 142, v4, &[m[7], ww]);
    let b0 = res(&mut s, &mut b, op::F_ADD, v4, &[u0, u1]);
    let b1 = res(&mut s, &mut b, op::F_ADD, v4, &[b0, u2]);
    let clip = res(&mut s, &mut b, op::F_ADD, v4, &[b1, u3]);
    // Metal clip space is Y-up.
    let cy = comp(&mut s, &mut b, clip, 1);
    let ny = res(&mut s, &mut b, op::F_NEGATE, f32t, &[cy]);
    let flipped = res(&mut s, &mut b, op::COMPOSITE_INSERT, v4, &[ny, clip, 1]);
    emit_into(&mut b, op::STORE, &[out_pos, flipped]);
    let col = res(&mut s, &mut b, op::LOAD, v4, &[in_col]);
    emit_into(&mut b, op::STORE, &[out_col, col]);
    emit_into(&mut b, op::RETURN, &[]);
    emit_into(&mut b, op::FUNCTION_END, &[]);
    s.functions = b;
    let mut ep = vec![0, main];
    ep.extend(string_words("main"));
    ep.extend([in_pos, in_col, out_pos, out_col]);
    emit_into(&mut s.entry, op::ENTRY_POINT, &ep);
    Translated {
        stage: Stage::Vertex,
        spirv: s.finish(),
        set: 0,
        resources: vec![Resource::Buffer { slot: 0, binding: BINDING_BUFFER_BASE }],
        vertex_inputs: vec![
            VertexInputInfo { location: 0, components: 4, integer: false },
            VertexInputInfo { location: 1, components: 4, integer: false },
        ],
        render_targets: vec![],
        stage_inputs: vec![],
        uses_float16: false,
        uses_int16: false,
    }
}

fn builtin_clear_fragment() -> Translated {
    let mut s = Spv::new();
    s.cap(1);
    let void = s.t_void();
    let fty = s.ty(op::TYPE_FUNCTION, &[void]);
    let f32t = s.t_float(32);
    let v4 = s.t_vec(f32t, 4);
    let in_pt = s.t_ptr(SC_INPUT, v4);
    let out_pt = s.t_ptr(SC_OUTPUT, v4);
    let loc = varying_location("user(COLOR0)");
    let input = s.global_var(in_pt, SC_INPUT, None);
    s.decorate(input, DEC_LOCATION, &[loc]);
    let out = s.global_var(out_pt, SC_OUTPUT, None);
    s.decorate(out, DEC_LOCATION, &[0]);
    let main = s.id();
    let label = s.id();
    let v = s.id();
    let mut b = Vec::new();
    emit_into(&mut b, op::FUNCTION, &[void, main, 0, fty]);
    emit_into(&mut b, op::LABEL, &[label]);
    emit_into(&mut b, op::LOAD, &[v4, v, input]);
    emit_into(&mut b, op::STORE, &[out, v]);
    emit_into(&mut b, op::RETURN, &[]);
    emit_into(&mut b, op::FUNCTION_END, &[]);
    s.functions = b;
    let mut ep = vec![4, main];
    ep.extend(string_words("main"));
    ep.extend([input, out]);
    emit_into(&mut s.entry, op::ENTRY_POINT, &ep);
    emit_into(&mut s.modes, op::EXECUTION_MODE, &[main, 7]);
    Translated {
        stage: Stage::Fragment,
        spirv: s.finish(),
        set: 1,
        resources: vec![],
        vertex_inputs: vec![],
        render_targets: vec![0],
        stage_inputs: vec![(loc, 4, false)],
        uses_float16: false,
        uses_int16: false,
    }
}

/// Parse + translate the first entry point of an AIR bitcode payload.
pub fn translate_bitcode(bc: &[u8]) -> Result<Translated, String> {
    let m = bitcode::parse_module(bc)?;
    let eps = entry_points(&m);
    let e = eps.first().ok_or("no AIR entry point")?;
    translate(&m, e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varying_locations_are_stable() {
        assert_eq!(varying_location("user(TEXCOORD0)"), 0);
        assert_eq!(varying_location("user(TEXCOORD7)"), 7);
        assert_eq!(varying_location("user(COLOR0)"), 16);
        assert_eq!(varying_location("user(FOO)"), varying_location("user(FOO)"));
    }

    #[test]
    fn translates_real_genshin_shader_if_present() {
        let p = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../build/host-apps/GenshinImpact.payload/Payload/GenshinImpact.app/Data/resources.assets"
        );
        let Ok(bytes) = std::fs::read(p) else { return };
        let mut translated = 0;
        let mut start = 0;
        while translated < 8 {
            let Some(pos) = bytes[start..].windows(4).position(|w| w == b"MTLB") else { break };
            let at = start + pos;
            start = at + 4;
            let Ok(lib) = crate::mtlb::parse_mtlb(&bytes[at..(at + 0x40000).min(bytes.len())]) else { continue };
            for func in lib.functions.iter().filter(|f| crate::mtlb::is_llvm_bitcode(&f.bitcode)) {
                let t = translate_bitcode(&func.bitcode).expect("translate");
                assert!(crate::spirv::validate_spirv_header(&t.spirv));
                translated += 1;
            }
        }
        assert!(translated > 0);
    }

    /// `PEAR_AIR_CORPUS=<dir> cargo test -p pear-metal-vk air_translate_corpus -- --nocapture`
    #[test]
    fn air_translate_corpus() {
        let Ok(dir) = std::env::var("PEAR_AIR_CORPUS") else { return };
        let mut ok = 0;
        let mut total = 0;
        let mut errs: HashMap<String, usize> = HashMap::new();
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).collect();
        files.sort();
        let out_dir = std::env::var("PEAR_AIR_SPV_OUT").ok();
        for p in &files {
            total += 1;
            match translate_bitcode(&std::fs::read(p).unwrap()) {
                Ok(t) => {
                    ok += 1;
                    assert!(crate::spirv::validate_spirv_header(&t.spirv));
                    if let Some(d) = &out_dir {
                        let name = p.file_stem().unwrap().to_string_lossy().to_string();
                        let bytes: Vec<u8> = t.spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
                        std::fs::write(format!("{d}/{name}.spv"), bytes).unwrap();
                    }
                }
                Err(e) => {
                    let key: String = e.chars().take(90).collect();
                    *errs.entry(key).or_default() += 1;
                }
            }
        }
        let mut v: Vec<_> = errs.into_iter().collect();
        if std::env::var("PEAR_AIR_SAMPLERS").is_ok() {
            let mut states: HashMap<(u64, bool), usize> = HashMap::new();
            for p in &files {
                if let Ok(t) = translate_bitcode(&std::fs::read(p).unwrap()) {
                    for r in &t.resources {
                        if let Resource::ConstSampler { state, compare, .. } = r {
                            *states.entry((*state, *compare)).or_default() += 1;
                        }
                    }
                }
            }
            let mut sv: Vec<_> = states.into_iter().collect();
            sv.sort_by(|a, b| b.1.cmp(&a.1));
            for ((st, cmp), c) in sv {
                eprintln!("sampler {st:#018x} {st:064b} compare={cmp} x{c}");
            }
        }
        v.sort_by(|a, b| b.1.cmp(&a.1));
        eprintln!("translated {ok}/{total}");
        for (e, c) in v.iter().take(25) {
            eprintln!("{c:6} {e}");
        }
    }
}
