//! Clean-room LLVM bitcode reader for Metal AIR shader payloads.
//!
//! Implements the publicly documented LLVM bitstream container (abbrevs,
//! BLOCKINFO, VBR/char6/array/blob operands) and decodes the module-level IR
//! needed for shader translation: types, global values, constants, metadata
//! (strings, nodes, named metadata) and function bodies with their
//! instructions. Value operands are resolved to absolute value ids.

use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Bitstream layer.
// ---------------------------------------------------------------------------

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize, // in bits
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn bits_left(&self) -> usize {
        (self.data.len() * 8).saturating_sub(self.pos)
    }

    fn read(&mut self, n: u32) -> Result<u64, String> {
        if n == 0 {
            return Ok(0);
        }
        if n > 64 || self.bits_left() < n as usize {
            return Err(format!("bitstream: read of {n} bits past end"));
        }
        let mut v = 0u64;
        let mut got = 0u32;
        while got < n {
            let byte = self.data[self.pos / 8] as u64;
            let bit = (self.pos % 8) as u32;
            let take = (8 - bit).min(n - got);
            let chunk = (byte >> bit) & ((1u64 << take) - 1);
            v |= chunk << got;
            got += take;
            self.pos += take as usize;
        }
        Ok(v)
    }

    fn read_vbr(&mut self, n: u32) -> Result<u64, String> {
        if n < 2 {
            return Err("bitstream: vbr width < 2".into());
        }
        let hi = 1u64 << (n - 1);
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let piece = self.read(n)?;
            if shift < 64 {
                v |= (piece & (hi - 1)) << shift;
            }
            if piece & hi == 0 {
                return Ok(v);
            }
            shift += n - 1;
            if shift > 70 {
                return Err("bitstream: vbr too long".into());
            }
        }
    }

    fn align32(&mut self) {
        self.pos = (self.pos + 31) & !31;
    }
}

#[derive(Clone, Debug)]
enum AbbrevOp {
    Literal(u64),
    Fixed(u32),
    Vbr(u32),
    Array,
    Char6,
    Blob,
}

type Abbrev = Vec<AbbrevOp>;

#[derive(Clone, Debug, Default)]
pub struct Record {
    pub code: u32,
    pub ops: Vec<u64>,
    pub blob: Option<Vec<u8>>,
}

#[derive(Clone, Debug)]
pub enum Entry {
    Record(Record),
    Block(Block),
}

#[derive(Clone, Debug, Default)]
pub struct Block {
    pub id: u32,
    pub entries: Vec<Entry>,
}

impl Block {
    pub fn records(&self) -> impl Iterator<Item = &Record> {
        self.entries.iter().filter_map(|e| if let Entry::Record(r) = e { Some(r) } else { None })
    }
    pub fn blocks(&self, id: u32) -> impl Iterator<Item = &Block> {
        self.entries.iter().filter_map(move |e| match e {
            Entry::Block(b) if b.id == id => Some(b),
            _ => None,
        })
    }
}

fn read_scalar(r: &mut BitReader, op: &AbbrevOp) -> Result<u64, String> {
    match op {
        AbbrevOp::Literal(v) => Ok(*v),
        AbbrevOp::Fixed(w) => r.read(*w),
        AbbrevOp::Vbr(w) => r.read_vbr(*w),
        AbbrevOp::Char6 => {
            let v = r.read(6)? as u8;
            Ok(match v {
                0..=25 => (b'a' + v) as u64,
                26..=51 => (b'A' + v - 26) as u64,
                52..=61 => (b'0' + v - 52) as u64,
                62 => b'.' as u64,
                _ => b'_' as u64,
            })
        }
        _ => Err("bitstream: non-scalar abbrev operand".into()),
    }
}

fn read_abbrev_record(r: &mut BitReader, abbrev: &Abbrev) -> Result<Record, String> {
    let mut vals: Vec<u64> = Vec::new();
    let mut blob = None;
    let mut i = 0;
    while i < abbrev.len() {
        match &abbrev[i] {
            AbbrevOp::Array => {
                let elt = abbrev.get(i + 1).ok_or("bitstream: array without element type")?;
                let n = r.read_vbr(6)?;
                for _ in 0..n {
                    vals.push(read_scalar(r, elt)?);
                }
                i += 2;
                continue;
            }
            AbbrevOp::Blob => {
                let n = r.read_vbr(6)? as usize;
                r.align32();
                let start = r.pos / 8;
                let end = start.checked_add(n).filter(|&e| e <= r.data.len()).ok_or("bitstream: blob past end")?;
                blob = Some(r.data[start..end].to_vec());
                r.pos = end * 8;
                r.align32();
            }
            op => vals.push(read_scalar(r, op)?),
        }
        i += 1;
    }
    if vals.is_empty() {
        return Err("bitstream: abbreviated record without code".into());
    }
    let code = vals.remove(0) as u32;
    Ok(Record { code, ops: vals, blob })
}

fn read_define_abbrev(r: &mut BitReader) -> Result<Abbrev, String> {
    let n = r.read_vbr(5)?;
    let mut ops = Vec::with_capacity(n as usize);
    let mut i = 0;
    while i < n {
        if r.read(1)? == 1 {
            ops.push(AbbrevOp::Literal(r.read_vbr(8)?));
        } else {
            match r.read(3)? {
                1 => ops.push(AbbrevOp::Fixed(r.read_vbr(5)? as u32)),
                2 => ops.push(AbbrevOp::Vbr(r.read_vbr(5)? as u32)),
                3 => ops.push(AbbrevOp::Array),
                4 => ops.push(AbbrevOp::Char6),
                5 => ops.push(AbbrevOp::Blob),
                e => return Err(format!("bitstream: unknown abbrev encoding {e}")),
            }
        }
        i += 1;
    }
    Ok(ops)
}

struct StreamParser {
    blockinfo: HashMap<u32, Vec<Abbrev>>,
}

impl StreamParser {
    fn parse_block(&mut self, r: &mut BitReader, id: u32, width: u32, depth: u32) -> Result<Block, String> {
        if depth > 32 {
            return Err("bitstream: blocks nested too deeply".into());
        }
        let mut abbrevs: Vec<Abbrev> = self.blockinfo.get(&id).cloned().unwrap_or_default();
        let mut block = Block { id, entries: Vec::new() };
        let mut info_cur: Option<u32> = None;
        loop {
            if r.bits_left() < width as usize {
                // Top level may end without END_BLOCK.
                return if depth == 0 { Ok(block) } else { Err("bitstream: unterminated block".into()) };
            }
            let abbrev_id = r.read(width)?;
            match abbrev_id {
                0 => {
                    r.align32();
                    return Ok(block);
                }
                1 => {
                    let sub = r.read_vbr(8)? as u32;
                    let sub_width = r.read_vbr(4)? as u32;
                    r.align32();
                    let len_words = r.read(32)? as usize;
                    let end = r.pos + len_words * 32;
                    let b = self.parse_block(r, sub, sub_width, depth + 1)?;
                    if r.pos != end && end <= r.data.len() * 8 {
                        r.pos = end;
                    }
                    if sub != 0 {
                        block.entries.push(Entry::Block(b));
                    }
                }
                2 => {
                    let a = read_define_abbrev(r)?;
                    if id == 0 {
                        let target = info_cur.ok_or("bitstream: BLOCKINFO abbrev before SETBID")?;
                        self.blockinfo.entry(target).or_default().push(a);
                    } else {
                        abbrevs.push(a);
                    }
                }
                3 => {
                    let code = r.read_vbr(6)? as u32;
                    let n = r.read_vbr(6)?;
                    let mut ops = Vec::with_capacity(n as usize);
                    for _ in 0..n {
                        ops.push(r.read_vbr(6)?);
                    }
                    let rec = Record { code, ops, blob: None };
                    if id == 0 {
                        if rec.code == 1 {
                            info_cur = rec.ops.first().map(|&v| v as u32);
                        }
                    } else {
                        block.entries.push(Entry::Record(rec));
                    }
                }
                n => {
                    let a = abbrevs.get((n - 4) as usize).ok_or_else(|| format!("bitstream: unknown abbrev id {n}"))?.clone();
                    let rec = read_abbrev_record(r, &a)?;
                    if id == 0 {
                        if rec.code == 1 {
                            info_cur = rec.ops.first().map(|&v| v as u32);
                        }
                    } else {
                        block.entries.push(Entry::Record(rec));
                    }
                }
            }
        }
    }
}

/// Strip the optional bitcode wrapper and check the `BC\xC0\xDE` magic.
pub fn bitcode_payload(data: &[u8]) -> Result<&[u8], String> {
    let d = if data.len() >= 20 && data[..4] == [0xDE, 0xC0, 0x17, 0x0B] {
        let off = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
        let size = u32::from_le_bytes(data[12..16].try_into().unwrap()) as usize;
        data.get(off..off.checked_add(size).ok_or("bitcode: wrapper overflow")?).ok_or("bitcode: wrapper out of range")?
    } else {
        data
    };
    if d.len() < 8 || d[..4] != [b'B', b'C', 0xC0, 0xDE] {
        return Err("bitcode: bad magic".into());
    }
    Ok(d)
}

/// Parse the raw block tree of a bitcode file (top-level pseudo block id u32::MAX).
pub fn parse_stream(data: &[u8]) -> Result<Block, String> {
    let payload = bitcode_payload(data)?;
    let mut r = BitReader::new(&payload[4..]);
    let mut p = StreamParser { blockinfo: HashMap::new() };
    p.parse_block(&mut r, u32::MAX, 2, 0)
}

// ---------------------------------------------------------------------------
// IR layer.
// ---------------------------------------------------------------------------

pub type TypeId = u32;
pub type ValueId = u32;
pub type MdId = u32;

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    Void,
    Half,
    BFloat,
    Float,
    Double,
    Label,
    Metadata,
    Token,
    Int(u32),
    /// `pointee` is `None` for opaque pointers.
    Ptr { pointee: Option<TypeId>, addrspace: u32 },
    Array(u64, TypeId),
    Vector(u32, TypeId),
    Struct { name: Option<String>, packed: bool, elems: Vec<TypeId> },
    Function { vararg: bool, ret: TypeId, params: Vec<TypeId> },
    Opaque(Option<String>),
    Unknown(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Const {
    Null,
    Undef,
    Poison,
    Int(i64),
    /// Raw IEEE bits in the constant's own width.
    Float(u64),
    Aggregate(Vec<ValueId>),
    Data(Vec<u64>),
    Str(Vec<u8>),
    Cast { op: u32, val: ValueId },
    Gep { src_ty: Option<TypeId>, base: ValueId, indices: Vec<ValueId> },
    BinOp { op: u32, lhs: ValueId, rhs: ValueId },
    Other(u32),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ValueKind {
    Global(usize),
    Function(usize),
    Const(Const),
    Arg(u32),
    Inst { block: u32, index: u32 },
    /// Forward reference never defined (malformed input).
    Missing,
}

#[derive(Clone, Debug)]
pub struct Value {
    pub ty: TypeId,
    pub kind: ValueKind,
}

#[derive(Clone, Debug)]
pub struct GlobalVar {
    pub name: String,
    /// Value type (not the pointer type).
    pub value_ty: TypeId,
    pub addrspace: u32,
    pub is_const: bool,
    pub init: Option<ValueId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Copy)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    UDiv,
    SDiv,
    URem,
    SRem,
    Shl,
    LShr,
    AShr,
    And,
    Or,
    Xor,
}

#[derive(Clone, Debug)]
pub enum Op {
    Bin { op: BinOp, lhs: ValueId, rhs: ValueId },
    FNeg(ValueId),
    Cast { op: u32, val: ValueId },
    Cmp { pred: u32, lhs: ValueId, rhs: ValueId },
    Select { cond: ValueId, t: ValueId, f: ValueId },
    ExtractElt { vec: ValueId, idx: ValueId },
    InsertElt { vec: ValueId, elt: ValueId, idx: ValueId },
    Shuffle { a: ValueId, b: ValueId, mask: ValueId },
    ExtractVal { agg: ValueId, idx: Vec<u32> },
    InsertVal { agg: ValueId, val: ValueId, idx: Vec<u32> },
    Gep { src_ty: TypeId, base: ValueId, indices: Vec<ValueId>, inbounds: bool },
    Alloca { ty: TypeId },
    Load { ptr: ValueId },
    Store { ptr: ValueId, val: ValueId },
    Call { callee: ValueId, fn_ty: TypeId, args: Vec<ValueId> },
    Phi { incoming: Vec<(ValueId, u32)> },
    Ret(Option<ValueId>),
    Br { cond: Option<ValueId>, t: u32, f: Option<u32> },
    Switch { cond: ValueId, default: u32, cases: Vec<(ValueId, u32)> },
    Unreachable,
    Freeze(ValueId),
    Unknown(u32),
}

#[derive(Clone, Debug)]
pub struct Inst {
    pub op: Op,
    /// Result type (`Void` type id for none).
    pub ty: TypeId,
    /// Value id of the result, if it produces one.
    pub result: Option<ValueId>,
}

#[derive(Clone, Debug, Default)]
pub struct BasicBlock {
    pub insts: Vec<Inst>,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub fn_ty: TypeId,
    pub is_proto: bool,
    pub value_id: ValueId,
    /// Filled for definitions: per-function value table (module values first).
    pub values: Vec<Value>,
    pub first_arg: ValueId,
    pub blocks: Vec<BasicBlock>,
}

#[derive(Clone, Debug)]
pub enum Metadata {
    Str(String),
    Node(Vec<Option<MdId>>),
    Value(TypeId, ValueId),
    Other(u32),
}

#[derive(Clone, Debug, Default)]
pub struct Module {
    pub types: Vec<Type>,
    pub values: Vec<Value>,
    pub globals: Vec<GlobalVar>,
    pub functions: Vec<Function>,
    pub metadata: Vec<Metadata>,
    pub named_metadata: HashMap<String, Vec<MdId>>,
    pub triple: String,
    void_ty: Option<TypeId>,
}

fn sign_vbr(v: u64) -> i64 {
    if v & 1 == 0 {
        (v >> 1) as i64
    } else if v == 1 {
        i64::MIN
    } else {
        -((v >> 1) as i64)
    }
}

fn record_string(ops: &[u64]) -> String {
    ops.iter().map(|&c| c as u8 as char).collect()
}

impl Module {
    pub fn ty(&self, id: TypeId) -> &Type {
        self.types.get(id as usize).unwrap_or(&Type::Void)
    }

    pub fn void_type(&self) -> TypeId {
        self.void_ty.unwrap_or(u32::MAX)
    }

    pub fn md_str(&self, id: MdId) -> Option<&str> {
        match self.metadata.get(id as usize)? {
            Metadata::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn md_node(&self, id: MdId) -> Option<&[Option<MdId>]> {
        match self.metadata.get(id as usize)? {
            Metadata::Node(n) => Some(n),
            _ => None,
        }
    }

    /// Integer constant behind a metadata `VALUE` entry.
    pub fn md_int(&self, id: MdId) -> Option<i64> {
        match self.metadata.get(id as usize)? {
            Metadata::Value(_, v) => match &self.values.get(*v as usize)?.kind {
                ValueKind::Const(Const::Int(i)) => Some(*i),
                ValueKind::Const(Const::Null) => Some(0),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn md_value(&self, id: MdId) -> Option<ValueId> {
        match self.metadata.get(id as usize)? {
            Metadata::Value(_, v) => Some(*v),
            _ => None,
        }
    }

    pub fn function_by_value(&self, v: ValueId) -> Option<&Function> {
        match self.values.get(v as usize)?.kind {
            ValueKind::Function(i) => self.functions.get(i),
            _ => None,
        }
    }

    fn int_type(&mut self, width: u32) -> TypeId {
        if let Some(i) = self.types.iter().position(|t| *t == Type::Int(width)) {
            return i as TypeId;
        }
        self.types.push(Type::Int(width));
        (self.types.len() - 1) as TypeId
    }

    /// Element type of a vector/array/pointer type.
    pub fn elem_ty(&self, t: TypeId) -> Option<TypeId> {
        match self.ty(t) {
            Type::Vector(_, e) | Type::Array(_, e) => Some(*e),
            Type::Ptr { pointee, .. } => *pointee,
            _ => None,
        }
    }
}

const BLOCK_MODULE: u32 = 8;
const BLOCK_PARAMATTR: u32 = 9;
const BLOCK_CONSTANTS: u32 = 11;
const BLOCK_FUNCTION: u32 = 12;
const BLOCK_VALUE_SYMTAB: u32 = 14;
const BLOCK_METADATA: u32 = 15;
const BLOCK_TYPE_NEW: u32 = 17;
const BLOCK_STRTAB: u32 = 23;

/// Parse an AIR/LLVM bitcode file into a [`Module`].
pub fn parse_module(data: &[u8]) -> Result<Module, String> {
    let top = parse_stream(data)?;
    let module_block = top.blocks(BLOCK_MODULE).next().ok_or("bitcode: no MODULE_BLOCK")?;
    let strtab: Vec<u8> = top
        .blocks(BLOCK_STRTAB)
        .next()
        .and_then(|b| b.records().find(|r| r.code == 1).and_then(|r| r.blob.clone()))
        .unwrap_or_default();
    let mut m = Module::default();
    let mut version = 0u64;
    let _ = BLOCK_PARAMATTR;

    // Pass 1: in-order walk of module entries (types, globals, functions,
    // constants and metadata depend on what came before them).
    let mut defined_fns: Vec<usize> = Vec::new();
    let mut fn_blocks: Vec<&Block> = Vec::new();
    for e in &module_block.entries {
        match e {
            Entry::Record(r) => match r.code {
                1 => version = r.ops.first().copied().unwrap_or(0),
                2 => m.triple = record_string(&r.ops),
                7 => parse_global(&mut m, r, version, &strtab)?,
                8 => {
                    let idx = parse_function_decl(&mut m, r, version, &strtab)?;
                    if !m.functions[idx].is_proto {
                        defined_fns.push(idx);
                    }
                }
                _ => {}
            },
            Entry::Block(b) => match b.id {
                BLOCK_TYPE_NEW => parse_types(&mut m, b)?,
                BLOCK_CONSTANTS => {
                    let mut vals = std::mem::take(&mut m.values);
                    parse_constants(&mut m, b, &mut vals)?;
                    m.values = vals;
                }
                BLOCK_METADATA => parse_metadata(&mut m, b)?,
                BLOCK_FUNCTION => fn_blocks.push(b),
                BLOCK_VALUE_SYMTAB => apply_vst(&mut m, b),
                _ => {}
            },
        }
    }
    if version == 0 {
        return Err("bitcode: absolute value ids (version 0) are not supported".into());
    }
    for (i, b) in fn_blocks.into_iter().enumerate() {
        let Some(&fi) = defined_fns.get(i) else { break };
        parse_function_body(&mut m, fi, b)?;
    }
    Ok(m)
}

fn strtab_name(strtab: &[u8], off: u64, size: u64) -> String {
    strtab
        .get(off as usize..(off + size) as usize)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .unwrap_or_default()
}

fn parse_types(m: &mut Module, b: &Block) -> Result<(), String> {
    let mut pending_name: Option<String> = None;
    for r in b.records() {
        let o = &r.ops;
        let g = |i: usize| o.get(i).copied().unwrap_or(0);
        let t = match r.code {
            1 => continue, // NUMENTRY
            2 => Type::Void,
            3 => Type::Float,
            4 => Type::Double,
            5 => Type::Label,
            6 => Type::Opaque(pending_name.take()),
            7 => Type::Int(g(0) as u32),
            8 => Type::Ptr { pointee: Some(g(0) as u32), addrspace: g(1) as u32 },
            10 => Type::Half,
            11 => Type::Array(g(0), g(1) as u32),
            12 => Type::Vector(g(0) as u32, g(1) as u32),
            16 => Type::Metadata,
            18 => Type::Struct { name: None, packed: g(0) != 0, elems: o.iter().skip(1).map(|&v| v as u32).collect() },
            19 => {
                pending_name = Some(record_string(o));
                continue;
            }
            20 => Type::Struct {
                name: pending_name.take(),
                packed: g(0) != 0,
                elems: o.iter().skip(1).map(|&v| v as u32).collect(),
            },
            21 => Type::Function {
                vararg: g(0) != 0,
                ret: g(1) as u32,
                params: o.iter().skip(2).map(|&v| v as u32).collect(),
            },
            9 => Type::Function {
                vararg: g(0) != 0,
                ret: g(2) as u32,
                params: o.iter().skip(3).map(|&v| v as u32).collect(),
            },
            22 => Type::Token,
            23 => Type::BFloat,
            25 => Type::Ptr { pointee: None, addrspace: g(0) as u32 },
            c => Type::Unknown(c),
        };
        if t == Type::Void && m.void_ty.is_none() {
            m.void_ty = Some(m.types.len() as u32);
        }
        m.types.push(t);
    }
    Ok(())
}

fn parse_global(m: &mut Module, r: &Record, version: u64, strtab: &[u8]) -> Result<(), String> {
    let (name, o) = if version >= 2 {
        (strtab_name(strtab, r.ops.first().copied().unwrap_or(0), r.ops.get(1).copied().unwrap_or(0)), &r.ops[2.min(r.ops.len())..])
    } else {
        (String::new(), &r.ops[..])
    };
    if o.len() < 3 {
        return Err("bitcode: short GLOBALVAR".into());
    }
    let ty = o[0] as u32;
    let flags = o[1];
    let explicit = flags & 2 != 0;
    let (value_ty, addrspace) = if explicit {
        (ty, (flags >> 2) as u32)
    } else {
        match m.ty(ty) {
            Type::Ptr { pointee: Some(p), addrspace } => (*p, *addrspace),
            _ => (ty, 0),
        }
    };
    let init = if o[2] == 0 { None } else { Some((o[2] - 1) as u32) };
    m.globals.push(GlobalVar { name, value_ty, addrspace, is_const: flags & 1 != 0, init });
    // The global's value is a pointer to its value type.
    let ptr_ty = find_or_add_ptr(m, value_ty, addrspace);
    m.values.push(Value { ty: ptr_ty, kind: ValueKind::Global(m.globals.len() - 1) });
    Ok(())
}

fn find_or_add_ptr(m: &mut Module, pointee: TypeId, addrspace: u32) -> TypeId {
    let opaque = m.types.iter().any(|t| matches!(t, Type::Ptr { pointee: None, .. }));
    let want = if opaque { Type::Ptr { pointee: None, addrspace } } else { Type::Ptr { pointee: Some(pointee), addrspace } };
    if let Some(i) = m.types.iter().position(|t| *t == want) {
        return i as TypeId;
    }
    m.types.push(want);
    (m.types.len() - 1) as TypeId
}

fn parse_function_decl(m: &mut Module, r: &Record, version: u64, strtab: &[u8]) -> Result<usize, String> {
    let (name, o) = if version >= 2 {
        (strtab_name(strtab, r.ops.first().copied().unwrap_or(0), r.ops.get(1).copied().unwrap_or(0)), &r.ops[2.min(r.ops.len())..])
    } else {
        (String::new(), &r.ops[..])
    };
    if o.len() < 3 {
        return Err("bitcode: short FUNCTION record".into());
    }
    let mut fn_ty = o[0] as u32;
    if let Type::Ptr { pointee: Some(p), .. } = m.ty(fn_ty) {
        fn_ty = *p;
    }
    let is_proto = o[2] != 0;
    let addrspace = o.get(16).copied().unwrap_or(0) as u32;
    let ptr_ty = find_or_add_ptr(m, fn_ty, addrspace);
    let value_id = m.values.len() as u32;
    m.functions.push(Function {
        name,
        fn_ty,
        is_proto,
        value_id,
        values: Vec::new(),
        first_arg: 0,
        blocks: Vec::new(),
    });
    m.values.push(Value { ty: ptr_ty, kind: ValueKind::Function(m.functions.len() - 1) });
    Ok(m.functions.len() - 1)
}

fn apply_vst(m: &mut Module, b: &Block) {
    for r in b.records() {
        let (id, name_ops) = match r.code {
            1 => (r.ops.first().copied(), r.ops.get(1..)),
            3 => (r.ops.first().copied(), r.ops.get(2..)),
            _ => continue,
        };
        let (Some(id), Some(name_ops)) = (id, name_ops) else { continue };
        let name = record_string(name_ops);
        match m.values.get(id as usize).map(|v| v.kind.clone()) {
            Some(ValueKind::Function(i)) => m.functions[i].name = name,
            Some(ValueKind::Global(i)) => m.globals[i].name = name,
            _ => {}
        }
    }
}

fn parse_constants(m: &mut Module, b: &Block, vals: &mut Vec<Value>) -> Result<(), String> {
    let mut cur_ty: TypeId = 0;
    for r in b.records() {
        let o = &r.ops;
        let g = |i: usize| o.get(i).copied().unwrap_or(0);
        let c = match r.code {
            1 => {
                cur_ty = g(0) as u32;
                continue;
            }
            2 => Const::Null,
            3 => Const::Undef,
            26 => Const::Poison,
            4 => Const::Int(sign_vbr(g(0))),
            5 => Const::Int(o.first().map(|&v| sign_vbr(v)).unwrap_or(0)),
            6 => Const::Float(g(0)),
            7 => Const::Aggregate(o.iter().map(|&v| v as u32).collect()),
            8 | 9 => Const::Str(o.iter().map(|&v| v as u8).collect()),
            22 => Const::Data(o.clone()),
            11 => Const::Cast { op: g(0) as u32, val: g(2) as u32 },
            10 => Const::BinOp { op: g(0) as u32, lhs: g(1) as u32, rhs: g(2) as u32 },
            12 | 20 | 24 | 30 | 31 | 32 => {
                let mut i = 0;
                let mut src_ty = None;
                if r.code == 24 || r.code == 32 || o.len() % 2 == 1 {
                    src_ty = Some(g(0) as u32);
                    i = 1;
                }
                if r.code == 24 || r.code == 31 || r.code == 32 {
                    i += 1; // flags / inrange
                }
                if r.code == 32 || r.code == 31 {
                    // CE_GEP_WITH_INRANGE (newer): [pointee, flags, inrange?...]
                }
                let mut ids = Vec::new();
                while i + 1 < o.len() {
                    ids.push(o[i + 1] as u32);
                    i += 2;
                }
                if ids.is_empty() {
                    Const::Other(r.code)
                } else {
                    let base = ids.remove(0);
                    Const::Gep { src_ty, base, indices: ids }
                }
            }
            c => Const::Other(c),
        };
        vals.push(Value { ty: cur_ty, kind: ValueKind::Const(c) });
    }
    let _ = m;
    Ok(())
}

fn parse_metadata(m: &mut Module, b: &Block) -> Result<(), String> {
    let mut pending_name: Option<String> = None;
    for r in b.records() {
        let o = &r.ops;
        match r.code {
            35 => {
                // STRINGS: [count, offset-to-chars] + blob(vbr6 lengths, chars)
                let count = o.first().copied().unwrap_or(0) as usize;
                let offset = o.get(1).copied().unwrap_or(0) as usize;
                let blob = r.blob.as_deref().unwrap_or(&[]);
                let mut lr = BitReader::new(&blob[..offset.min(blob.len())]);
                let mut chars = offset;
                for _ in 0..count {
                    let len = lr.read_vbr(6).unwrap_or(0) as usize;
                    let s = blob.get(chars..chars + len).map(|s| String::from_utf8_lossy(s).into_owned()).unwrap_or_default();
                    chars += len;
                    m.metadata.push(Metadata::Str(s));
                }
            }
            1 => m.metadata.push(Metadata::Str(record_string(o))),
            2 => m.metadata.push(Metadata::Value(
                o.first().copied().unwrap_or(0) as u32,
                o.get(1).copied().unwrap_or(0) as u32,
            )),
            3 | 5 => m.metadata.push(Metadata::Node(
                o.iter().map(|&v| if v == 0 { None } else { Some((v - 1) as u32) }).collect(),
            )),
            4 => pending_name = Some(record_string(o)),
            10 => {
                if let Some(n) = pending_name.take() {
                    m.named_metadata.insert(n, o.iter().map(|&v| v as u32).collect());
                }
            }
            6 | 11 | 36 | 38 | 39 | 46 => {}
            c => m.metadata.push(Metadata::Other(c)),
        }
    }
    Ok(())
}

struct FnCtx {
    values: Vec<Value>,
    fwd_types: HashMap<ValueId, TypeId>,
}

impl FnCtx {
    fn next_id(&self) -> u32 {
        self.values.len() as u32
    }
}

/// Reads operands of one instruction record with LLVM's relative encoding.
struct Ops<'a> {
    o: &'a [u64],
    i: usize,
    inst_num: u32,
}

impl Ops<'_> {
    fn has(&self) -> bool {
        self.i < self.o.len()
    }
    fn raw(&mut self) -> Result<u64, String> {
        let v = *self.o.get(self.i).ok_or("bitcode: instruction record too short")?;
        self.i += 1;
        Ok(v)
    }
    fn rel(&mut self) -> Result<ValueId, String> {
        let v = self.raw()?;
        Ok(self.inst_num.wrapping_sub(v as u32))
    }
    /// Value plus its type (explicit in the record for forward references).
    fn value_type(&mut self, cx: &mut FnCtx) -> Result<(ValueId, TypeId), String> {
        let id = self.rel()?;
        if id >= self.inst_num {
            let ty = self.raw()? as u32;
            cx.fwd_types.insert(id, ty);
            Ok((id, ty))
        } else {
            let ty = cx.values.get(id as usize).map(|v| v.ty).ok_or("bitcode: value id out of range")?;
            Ok((id, ty))
        }
    }
    /// Value whose type is known from context.
    fn value(&mut self, cx: &mut FnCtx, ty: TypeId) -> Result<ValueId, String> {
        let id = self.rel()?;
        if id >= self.inst_num {
            cx.fwd_types.insert(id, ty);
        }
        Ok(id)
    }
}

fn parse_function_body(m: &mut Module, fi: usize, b: &Block) -> Result<(), String> {
    let (params, _ret) = match m.ty(m.functions[fi].fn_ty).clone() {
        Type::Function { params, ret, .. } => (params, ret),
        _ => return Err("bitcode: function without function type".into()),
    };
    let mut cx = FnCtx { values: m.values.clone(), fwd_types: HashMap::new() };
    let first_arg = cx.next_id();
    for (i, &p) in params.iter().enumerate() {
        cx.values.push(Value { ty: p, kind: ValueKind::Arg(i as u32) });
    }
    let void_ty = m.void_type();
    let mut blocks: Vec<BasicBlock> = Vec::new();
    let mut cur_bb = 0u32;
    let mut declared = 0usize;

    for e in &b.entries {
        let r = match e {
            Entry::Block(sb) => {
                match sb.id {
                    BLOCK_CONSTANTS => {
                        let mut vals = std::mem::take(&mut cx.values);
                        parse_constants(m, sb, &mut vals)?;
                        cx.values = vals;
                    }
                    BLOCK_METADATA => {} // function-local metadata is not needed
                    _ => {}
                }
                continue;
            }
            Entry::Record(r) => r,
        };
        if r.code == 1 {
            declared = r.ops.first().copied().unwrap_or(0) as usize;
            blocks = vec![BasicBlock::default(); declared.max(1)];
            continue;
        }
        if matches!(r.code, 33 | 35 | 55 | 60) {
            continue; // debug locations, operand bundles, blockaddr users
        }
        let inst_num = cx.next_id();
        let mut ops = Ops { o: &r.ops, i: 0, inst_num };
        let (op, ty): (Op, TypeId) = match r.code {
            2 => {
                let (lhs, ty) = ops.value_type(&mut cx)?;
                let rhs = ops.value(&mut cx, ty)?;
                let opc = ops.raw()?;
                let op = match opc {
                    0 => BinOp::Add,
                    1 => BinOp::Sub,
                    2 => BinOp::Mul,
                    3 => BinOp::UDiv,
                    4 => BinOp::SDiv,
                    5 => BinOp::URem,
                    6 => BinOp::SRem,
                    7 => BinOp::Shl,
                    8 => BinOp::LShr,
                    9 => BinOp::AShr,
                    10 => BinOp::And,
                    11 => BinOp::Or,
                    _ => BinOp::Xor,
                };
                (Op::Bin { op, lhs, rhs }, ty)
            }
            56 => {
                let (v, ty) = ops.value_type(&mut cx)?;
                (Op::FNeg(v), ty)
            }
            3 => {
                let (v, _) = ops.value_type(&mut cx)?;
                let dest = ops.raw()? as u32;
                let opc = ops.raw()? as u32;
                (Op::Cast { op: opc, val: v }, dest)
            }
            9 | 28 => {
                let (lhs, lty) = ops.value_type(&mut cx)?;
                let rhs = ops.value(&mut cx, lty)?;
                let pred = ops.raw()? as u32;
                let i1 = m.int_type(1);
                let ty = match m.ty(lty).clone() {
                    Type::Vector(n, _) => {
                        let t = Type::Vector(n, i1);
                        match m.types.iter().position(|x| *x == t) {
                            Some(p) => p as u32,
                            None => {
                                m.types.push(t);
                                (m.types.len() - 1) as u32
                            }
                        }
                    }
                    _ => i1,
                };
                (Op::Cmp { pred, lhs, rhs }, ty)
            }
            29 => {
                let (t, ty) = ops.value_type(&mut cx)?;
                let f = ops.value(&mut cx, ty)?;
                let (cond, _) = ops.value_type(&mut cx)?;
                (Op::Select { cond, t, f }, ty)
            }
            5 => {
                let (t, ty) = ops.value_type(&mut cx)?;
                let f = ops.value(&mut cx, ty)?;
                let i1 = m.int_type(1);
                let cond = ops.value(&mut cx, i1)?;
                (Op::Select { cond, t, f }, ty)
            }
            6 => {
                let (vec, vty) = ops.value_type(&mut cx)?;
                let (idx, _) = ops.value_type(&mut cx)?;
                (Op::ExtractElt { vec, idx }, m.elem_ty(vty).unwrap_or(vty))
            }
            7 => {
                let (vec, vty) = ops.value_type(&mut cx)?;
                let ety = m.elem_ty(vty).unwrap_or(vty);
                let elt = ops.value(&mut cx, ety)?;
                let (idx, _) = ops.value_type(&mut cx)?;
                (Op::InsertElt { vec, elt, idx }, vty)
            }
            8 => {
                let (a, aty) = ops.value_type(&mut cx)?;
                let b2 = ops.value(&mut cx, aty)?;
                let (mask, mty) = ops.value_type(&mut cx)?;
                let n = match m.ty(mty) {
                    Type::Vector(n, _) => *n,
                    _ => 1,
                };
                let ety = m.elem_ty(aty).unwrap_or(aty);
                let t = Type::Vector(n, ety);
                let ty = match m.types.iter().position(|x| *x == t) {
                    Some(p) => p as u32,
                    None => {
                        m.types.push(t);
                        (m.types.len() - 1) as u32
                    }
                };
                (Op::Shuffle { a, b: b2, mask }, ty)
            }
            26 => {
                let (agg, mut ty) = ops.value_type(&mut cx)?;
                let mut idx = Vec::new();
                while ops.has() {
                    let k = ops.raw()? as u32;
                    idx.push(k);
                    ty = match m.ty(ty) {
                        Type::Struct { elems, .. } => elems.get(k as usize).copied().unwrap_or(ty),
                        Type::Array(_, e) | Type::Vector(_, e) => *e,
                        _ => ty,
                    };
                }
                (Op::ExtractVal { agg, idx }, ty)
            }
            27 => {
                let (agg, ty) = ops.value_type(&mut cx)?;
                let (val, _) = ops.value_type(&mut cx)?;
                let mut idx = Vec::new();
                while ops.has() {
                    idx.push(ops.raw()? as u32);
                }
                (Op::InsertVal { agg, val, idx }, ty)
            }
            43 => {
                let flags = ops.raw()?;
                let src_ty = ops.raw()? as u32;
                let (base, bty) = ops.value_type(&mut cx)?;
                let mut indices = Vec::new();
                while ops.has() {
                    indices.push(ops.value_type(&mut cx)?.0);
                }
                // Result: pointer in the base's address space.
                let addrspace = match m.ty(bty) {
                    Type::Ptr { addrspace, .. } => *addrspace,
                    _ => 0,
                };
                let res_elem = gep_result_elem(m, src_ty, &indices, &cx);
                let ty = find_or_add_ptr(m, res_elem, addrspace);
                (Op::Gep { src_ty, base, indices, inbounds: flags & 1 != 0 }, ty)
            }
            19 => {
                let ty = ops.raw()? as u32;
                let _opty = ops.raw()?;
                let _size = ops.raw()?;
                let _align = ops.raw().unwrap_or(0);
                let p = find_or_add_ptr(m, ty, 0);
                (Op::Alloca { ty }, p)
            }
            20 => {
                let (ptr, pty) = ops.value_type(&mut cx)?;
                let ty = if r.ops.len() == ops.i + 3 {
                    ops.raw()? as u32
                } else {
                    match m.ty(pty) {
                        Type::Ptr { pointee: Some(p), .. } => *p,
                        _ => return Err("bitcode: untyped load".into()),
                    }
                };
                (Op::Load { ptr }, ty)
            }
            44 => {
                let (ptr, _) = ops.value_type(&mut cx)?;
                let (val, _) = ops.value_type(&mut cx)?;
                (Op::Store { ptr, val }, void_ty)
            }
            34 => {
                let _attrs = ops.raw()?;
                let cc = ops.raw()?;
                if cc & (1 << 17) != 0 {
                    let _fmf = ops.raw()?;
                }
                let explicit_ty = if cc & (1 << 15) != 0 { Some(ops.raw()? as u32) } else { None };
                let (callee, cty) = ops.value_type(&mut cx)?;
                let fn_ty = match explicit_ty {
                    Some(t) => t,
                    None => match m.ty(cty) {
                        Type::Ptr { pointee: Some(p), .. } => *p,
                        _ => return Err("bitcode: call without function type".into()),
                    },
                };
                let (params, ret, vararg) = match m.ty(fn_ty).clone() {
                    Type::Function { params, ret, vararg } => (params, ret, vararg),
                    _ => return Err("bitcode: call of non-function type".into()),
                };
                let mut args = Vec::new();
                for p in &params {
                    if matches!(m.ty(*p), Type::Label) {
                        args.push(ops.raw()? as u32);
                    } else {
                        args.push(ops.value(&mut cx, *p)?);
                    }
                }
                if vararg {
                    while ops.has() {
                        args.push(ops.value_type(&mut cx)?.0);
                    }
                }
                (Op::Call { callee, fn_ty, args }, ret)
            }
            16 => {
                let ty = ops.raw()? as u32;
                let mut incoming = Vec::new();
                while ops.i + 1 < r.ops.len() {
                    let v = sign_vbr(ops.raw()?);
                    let id = (inst_num as i64 - v) as u32;
                    if id >= inst_num {
                        cx.fwd_types.insert(id, ty);
                    }
                    let bb = ops.raw()? as u32;
                    incoming.push((id, bb));
                }
                (Op::Phi { incoming }, ty)
            }
            10 => {
                if ops.has() {
                    let (v, _) = ops.value_type(&mut cx)?;
                    (Op::Ret(Some(v)), void_ty)
                } else {
                    (Op::Ret(None), void_ty)
                }
            }
            11 => {
                let t = ops.raw()? as u32;
                if ops.has() {
                    let f = ops.raw()? as u32;
                    let i1 = m.int_type(1);
                    let c = ops.value(&mut cx, i1)?;
                    (Op::Br { cond: Some(c), t, f: Some(f) }, void_ty)
                } else {
                    (Op::Br { cond: None, t, f: None }, void_ty)
                }
            }
            12 => {
                let opty = ops.raw()? as u32;
                let cond = ops.value(&mut cx, opty)?;
                let default = ops.raw()? as u32;
                let mut cases = Vec::new();
                while ops.i + 1 < r.ops.len() {
                    let v = ops.raw()? as u32;
                    let bb = ops.raw()? as u32;
                    cases.push((v, bb));
                }
                (Op::Switch { cond, default, cases }, void_ty)
            }
            15 => (Op::Unreachable, void_ty),
            58 => {
                let (v, ty) = ops.value_type(&mut cx)?;
                (Op::Freeze(v), ty)
            }
            c => (Op::Unknown(c), void_ty),
        };
        let produces = ty != void_ty
            && !matches!(op, Op::Store { .. } | Op::Br { .. } | Op::Ret(_) | Op::Switch { .. } | Op::Unreachable | Op::Unknown(_));
        let result = if produces {
            let id = cx.next_id();
            cx.values.push(Value {
                ty,
                kind: ValueKind::Inst { block: cur_bb, index: blocks.get(cur_bb as usize).map_or(0, |b| b.insts.len() as u32) },
            });
            Some(id)
        } else {
            None
        };
        let terminator = matches!(op, Op::Br { .. } | Op::Ret(_) | Op::Switch { .. } | Op::Unreachable);
        if blocks.is_empty() {
            blocks.push(BasicBlock::default());
        }
        let bbi = (cur_bb as usize).min(blocks.len() - 1);
        blocks[bbi].insts.push(Inst { op, ty, result });
        if terminator {
            cur_bb += 1;
        }
    }
    // Resolve forward-referenced values that were never defined.
    for (&id, &ty) in &cx.fwd_types {
        if id as usize >= cx.values.len() {
            cx.values.resize(id as usize + 1, Value { ty: void_ty, kind: ValueKind::Missing });
            cx.values[id as usize] = Value { ty, kind: ValueKind::Missing };
        }
    }
    let _ = declared;
    let f = &mut m.functions[fi];
    f.values = cx.values;
    f.first_arg = first_arg;
    f.blocks = blocks;
    Ok(())
}

/// Element type a GEP's result points at.
fn gep_result_elem(m: &Module, src_ty: TypeId, indices: &[ValueId], cx: &FnCtx) -> TypeId {
    let mut t = src_ty;
    for idx in indices.iter().skip(1) {
        t = match m.ty(t) {
            Type::Struct { elems, .. } => {
                let k = match cx.values.get(*idx as usize).map(|v| &v.kind) {
                    Some(ValueKind::Const(Const::Int(k))) => *k as usize,
                    _ => 0,
                };
                elems.get(k).copied().unwrap_or(t)
            }
            Type::Array(_, e) | Type::Vector(_, e) => *e,
            _ => t,
        };
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Corpus inventory: `PEAR_AIR_CORPUS=<dir of .bc files> cargo test -p pear-metal-vk air_corpus -- --nocapture`.
    #[test]
    fn air_corpus_inventory() {
        let Ok(dir) = std::env::var("PEAR_AIR_CORPUS") else { return };
        let mut ok = 0;
        let mut errs: HashMap<String, usize> = HashMap::new();
        let mut calls: HashMap<String, usize> = HashMap::new();
        let mut opcodes: HashMap<String, usize> = HashMap::new();
        let mut named: HashMap<String, usize> = HashMap::new();
        let mut multi_block = 0;
        let mut has_phi = 0;
        let mut triples: HashMap<String, usize> = HashMap::new();
        let mut opaque = 0;
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).collect();
        files.sort();
        for p in &files {
            let data = std::fs::read(p).unwrap();
            let m = match parse_module(&data) {
                Ok(m) => m,
                Err(e) => {
                    *errs.entry(e).or_default() += 1;
                    continue;
                }
            };
            ok += 1;
            *triples.entry(m.triple.clone()).or_default() += 1;
            if m.types.iter().any(|t| matches!(t, Type::Ptr { pointee: None, .. })) {
                opaque += 1;
            }
            for k in m.named_metadata.keys() {
                *named.entry(k.clone()).or_default() += 1;
            }
            for f in m.functions.iter().filter(|f| !f.is_proto) {
                if f.blocks.len() > 1 {
                    multi_block += 1;
                }
                let mut phi = false;
                for b in &f.blocks {
                    for i in &b.insts {
                        let name = match &i.op {
                            Op::Call { callee, .. } => {
                                let n = match f.values.get(*callee as usize).map(|v| &v.kind) {
                                    Some(ValueKind::Function(fi)) => m.functions[*fi].name.clone(),
                                    _ => "<indirect>".into(),
                                };
                                let key: String = n.split('.').take(3).collect::<Vec<_>>().join(".");
                                *calls.entry(key).or_default() += 1;
                                "call".to_string()
                            }
                            Op::Phi { .. } => {
                                phi = true;
                                "phi".into()
                            }
                            Op::Bin { op, .. } => format!("{op:?}"),
                            Op::Cast { op, .. } => format!("cast{op}"),
                            other => format!("{other:?}").split(|c: char| !c.is_alphanumeric()).next().unwrap().to_string(),
                        };
                        *opcodes.entry(name).or_default() += 1;
                    }
                }
                if phi {
                    has_phi += 1;
                }
            }
        }
        let top = |m: &HashMap<String, usize>, n: usize| {
            let mut v: Vec<_> = m.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1));
            v.into_iter().take(n).map(|(k, c)| format!("{c:6} {k}")).collect::<Vec<_>>().join("\n")
        };
        eprintln!("parsed {ok}/{} (opaque ptrs in {opaque}); multi-block fns {multi_block}, with phi {has_phi}", files.len());
        eprintln!("triples:\n{}", top(&triples, 5));
        eprintln!("errors:\n{}", top(&errs, 10));
        eprintln!("named metadata:\n{}", top(&named, 30));
        eprintln!("opcodes:\n{}", top(&opcodes, 40));
        eprintln!("calls:\n{}", top(&calls, 120));
    }

    #[test]
    fn bit_reader_reads_fixed_and_vbr() {
        // 0b1_0110 then vbr6 of 40 (=0b101000 -> chunks 01000|1, 00001|0)
        let mut w = Vec::new();
        let mut acc: u64 = 0;
        let mut n = 0;
        let mut push = |v: u64, bits: u32, acc: &mut u64, n: &mut u32| {
            *acc |= v << *n;
            *n += bits;
        };
        push(0b10110, 5, &mut acc, &mut n);
        push(0b101000, 6, &mut acc, &mut n); // 8 | continue(32)
        push(0b000001, 6, &mut acc, &mut n);
        for i in 0..4 {
            w.push((acc >> (i * 8)) as u8);
        }
        let mut r = BitReader::new(&w);
        assert_eq!(r.read(5).unwrap(), 0b10110);
        assert_eq!(r.read_vbr(6).unwrap(), 8 | (1 << 5));
    }

    #[test]
    fn signed_vbr_decodes() {
        assert_eq!(sign_vbr(4), 2);
        assert_eq!(sign_vbr(5), -2);
        assert_eq!(sign_vbr(0), 0);
    }
}

/// Human-readable dump of a module (debugging aid for translator work).
pub fn dump_module(m: &Module) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let tname = |t: TypeId| -> String { type_name(m, t, 0) };
    for (i, g) in m.globals.iter().enumerate() {
        let _ = writeln!(out, "@{} global#{i} : {} as{} const={} init={:?}", g.name, tname(g.value_ty), g.addrspace, g.is_const, g.init);
    }
    for (k, v) in &m.named_metadata {
        let _ = writeln!(out, "!{k} = {v:?}");
    }
    for (i, md) in m.metadata.iter().enumerate() {
        let s = match md {
            Metadata::Str(s) => format!("\"{s}\""),
            Metadata::Node(n) => format!("{{{}}}", n.iter().map(|x| x.map_or("null".into(), |v| format!("!{v}"))).collect::<Vec<_>>().join(", ")),
            Metadata::Value(t, v) => format!("{} %{v} {:?}", tname(*t), m.values.get(*v as usize).map(|x| &x.kind)),
            Metadata::Other(c) => format!("<md code {c}>"),
        };
        let _ = writeln!(out, "!{i} = {s}");
    }
    for f in &m.functions {
        let _ = writeln!(out, "{} {} : {}", if f.is_proto { "declare" } else { "define" }, f.name, tname(f.fn_ty));
        for (bi, b) in f.blocks.iter().enumerate() {
            let _ = writeln!(out, " bb{bi}:");
            for i in &b.insts {
                let res = i.result.map_or(String::new(), |r| format!("%{r} = "));
                let op = match &i.op {
                    Op::Call { callee, args, .. } => {
                        let n = match f.values.get(*callee as usize).map(|v| &v.kind) {
                            Some(ValueKind::Function(fi)) => m.functions[*fi].name.clone(),
                            _ => format!("%{callee}"),
                        };
                        format!("call {n}({})", args.iter().map(|a| val_str(m, f, *a)).collect::<Vec<_>>().join(", "))
                    }
                    other => {
                        let s = format!("{other:?}");
                        s
                    }
                };
                let _ = writeln!(out, "   {res}{op} : {}", tname(i.ty));
            }
        }
    }
    out
}

fn val_str(m: &Module, f: &Function, v: ValueId) -> String {
    match f.values.get(v as usize).map(|x| &x.kind) {
        Some(ValueKind::Const(c)) => format!("{c:?}"),
        Some(ValueKind::Global(g)) => format!("@{}", m.globals[*g].name),
        _ => format!("%{v}"),
    }
}

pub fn type_name(m: &Module, t: TypeId, depth: u32) -> String {
    if depth > 4 {
        return "..".into();
    }
    match m.ty(t) {
        Type::Void => "void".into(),
        Type::Half => "half".into(),
        Type::BFloat => "bfloat".into(),
        Type::Float => "float".into(),
        Type::Double => "double".into(),
        Type::Label => "label".into(),
        Type::Metadata => "metadata".into(),
        Type::Token => "token".into(),
        Type::Int(w) => format!("i{w}"),
        Type::Ptr { pointee, addrspace } => {
            format!("{} addrspace({addrspace})*", pointee.map_or("ptr".into(), |p| type_name(m, p, depth + 1)))
        }
        Type::Array(n, e) => format!("[{n} x {}]", type_name(m, *e, depth + 1)),
        Type::Vector(n, e) => format!("<{n} x {}>", type_name(m, *e, depth + 1)),
        Type::Struct { name, elems, .. } => match name {
            Some(n) if depth > 0 => format!("%{n}"),
            _ => format!(
                "{}{{{}}}",
                name.as_deref().map(|n| format!("%{n} = ")).unwrap_or_default(),
                elems.iter().map(|e| type_name(m, *e, depth + 1)).collect::<Vec<_>>().join(", ")
            ),
        },
        Type::Function { ret, params, .. } => format!(
            "{} ({})",
            type_name(m, *ret, depth + 1),
            params.iter().map(|p| type_name(m, *p, depth + 1)).collect::<Vec<_>>().join(", ")
        ),
        Type::Opaque(n) => format!("opaque {}", n.as_deref().unwrap_or("")),
        Type::Unknown(c) => format!("<type {c}>"),
    }
}

#[cfg(test)]
mod dump_tests {
    /// `PEAR_AIR_DUMP=<file.bc> cargo test -p pear-metal-vk air_dump -- --nocapture`
    #[test]
    fn air_dump() {
        let Ok(p) = std::env::var("PEAR_AIR_DUMP") else { return };
        let m = super::parse_module(&std::fs::read(p).unwrap()).unwrap();
        eprintln!("{}", super::dump_module(&m));
    }
}
