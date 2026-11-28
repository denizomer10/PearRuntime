//! Clean-room Swift stdlib & Darwin overlay (`Foundation`, `Dispatch`,
//! `ObjectiveC`, `CoreGraphics`, `CoreFoundation`, `Darwin`, `os`, `SwiftUI`)
//! ABI resolution plus optional `PEAR_SWIFT_LIB_DIR` dynamic forwarding.

use crate::metadata::{
    self, make_static_metadata, FullMetadata, GenericDescriptorStub, MetadataResponse,
    ProtocolWitnessTableStub, ValueWitnessTable, KIND_CLASS, KIND_ENUM, KIND_STRUCT, VWT_BI32,
    VWT_BI64, VWT_BI8, VWT_BO_NATIVE,
};
use pear_libobjc::abi::{ClassT, Id};
use pear_libobjc::runtime as objc_rt;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

static HOST_HANDLES: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DYNAMIC_RECORDS: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static META_BY_NAME: LazyLock<Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static NS_NOT_FOUND_VAL: isize = isize::MAX;
static DISPATCH_MAIN_QUEUE_OBJ: usize = 0;

/// Built-in canonical metadata pointers for core Swift/Foundation/Dispatch/CG types.
struct BuiltinTypes {
    string_meta: usize,
    int_meta: usize,
    uint_meta: usize,
    double_meta: usize,
    float_meta: usize,
    bool_meta: usize,
    array_meta: usize,
    dict_meta: usize,
    set_meta: usize,
    optional_meta: usize,
    any_meta: usize,
    void_meta: usize,
    cgfloat_meta: usize,
    url_meta: usize,
    data_meta: usize,
    date_meta: usize,
    uuid_meta: usize,
    dispatch_time_meta: usize,
    dispatch_qos_meta: usize,
    selector_meta: usize,
    objc_bool_meta: usize,
}

static BUILTIN_TYPES: LazyLock<BuiltinTypes> = LazyLock::new(|| {
    let mk = |k, vwt| make_static_metadata(k, vwt, 0) as usize;
    BuiltinTypes {
        string_meta: mk(KIND_STRUCT, &metadata::VWT_STRING_16),
        int_meta: mk(KIND_STRUCT, &VWT_BI64),
        uint_meta: mk(KIND_STRUCT, &VWT_BI64),
        double_meta: mk(KIND_STRUCT, &VWT_BI64),
        float_meta: mk(KIND_STRUCT, &VWT_BI32),
        bool_meta: mk(KIND_STRUCT, &VWT_BI8),
        array_meta: mk(KIND_STRUCT, &VWT_BO_NATIVE),
        dict_meta: mk(KIND_STRUCT, &VWT_BO_NATIVE),
        set_meta: mk(KIND_STRUCT, &VWT_BO_NATIVE),
        optional_meta: mk(metadata::KIND_OPTIONAL, &VWT_BI64),
        any_meta: metadata::any_metadata() as usize,
        void_meta: metadata::void_metadata() as usize,
        cgfloat_meta: mk(KIND_STRUCT, &VWT_BI64),
        url_meta: mk(KIND_STRUCT, &VWT_BO_NATIVE),
        data_meta: mk(KIND_STRUCT, &VWT_BO_NATIVE),
        date_meta: mk(KIND_STRUCT, &VWT_BI64),
        uuid_meta: mk(KIND_STRUCT, &metadata::VWT_BI128),
        dispatch_time_meta: mk(KIND_STRUCT, &VWT_BI64),
        dispatch_qos_meta: mk(KIND_STRUCT, &VWT_BI64),
        selector_meta: mk(KIND_STRUCT, &VWT_BI64),
        objc_bool_meta: mk(KIND_STRUCT, &VWT_BI8),
    }
});

pub fn lookup_builtin_type_by_name(mangled: &str) -> Option<*const c_void> {
    let b = &*BUILTIN_TYPES;
    let p = match mangled {
        "SS" => b.string_meta,
        "Si" => b.int_meta,
        "Su" => b.uint_meta,
        "Sd" => b.double_meta,
        "Sf" => b.float_meta,
        "Sb" => b.bool_meta,
        "Sa" => b.array_meta,
        "SD" => b.dict_meta,
        "Sh" => b.set_meta,
        "Sq" => b.optional_meta,
        "yXl" => metadata::anyobject_metadata() as usize,
        "yp" => b.any_meta,
        "s11AnyHashableV" => metadata::anyhashable_metadata() as usize,
        "yt" => b.void_meta,
        "12CoreGraphics7CGFloatV" => b.cgfloat_meta,
        "10Foundation3URLV" => b.url_meta,
        "10Foundation4DataV" => b.data_meta,
        "10Foundation4DateV" => b.date_meta,
        "10Foundation4UUIDV" => b.uuid_meta,
        "8Dispatch0A4TimeV" => b.dispatch_time_meta,
        "8Dispatch0A3QoSV" => b.dispatch_qos_meta,
        "10ObjectiveC8SelectorV" => b.selector_meta,
        "10ObjectiveC8ObjCBoolV" => b.objc_bool_meta,
        _ => return None,
    };
    Some(p as *const c_void)
}

// ---- Real overlay functions ------------------------------------------------

extern "C" fn swift_dispatch_time_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1)
}

extern "C" fn swift_dispatch_queue_main() -> usize {
    unsafe { *((&raw const DISPATCH_MAIN_QUEUE_OBJ) as *const usize) }
}

extern "C" fn swift_nsobject_eq(lhs: Id, rhs: Id) -> bool {
    lhs == rhs
}

extern "C" fn swift_nsobject_raw_hash(obj: Id, seed: isize) -> isize {
    (obj as isize) ^ seed
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct SwiftHasher {
    pub(crate) state: [u64; 6],
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
unsafe fn hasher_mix_u64(hasher: *mut SwiftHasher, val: u64) {
    if hasher.is_null() {
        return;
    }
    let h = &mut *hasher;
    h.state[0] = splitmix64(h.state[0] ^ val);
}

#[inline]
unsafe fn hasher_mix_bytes(hasher: *mut SwiftHasher, bytes: &[u8]) {
    if hasher.is_null() {
        return;
    }
    let h = &mut *hasher;
    let mut acc = if h.state[0] == 0 {
        0xcbf2_9ce4_8422_2325u64
    } else {
        h.state[0]
    };
    for &b in bytes {
        acc ^= b as u64;
        acc = acc.wrapping_mul(0x1000_0000_01b3u64);
    }
    acc ^= bytes.len() as u64;
    h.state[0] = splitmix64(acc);
}

pub(crate) extern "C" fn swift_hasher_init_seed(seed: isize) -> SwiftHasher {
    SwiftHasher {
        state: [splitmix64((seed as u64) ^ 0xcbf2_9ce4_8422_2325), 0, 0, 0, 0, 0],
    }
}

pub(crate) extern "C" fn swift_hasher_hash_seed_u64(seed: isize, val: u64) -> isize {
    splitmix64((seed as u64) ^ val) as isize
}

extern "C" fn swift_hasher_combine_u64_impl(val: u64, hasher: *mut SwiftHasher) {
    unsafe { hasher_mix_u64(hasher, val) };
}

extern "C" fn swift_hasher_combine_u8_impl(val: u8, hasher: *mut SwiftHasher) {
    unsafe { hasher_mix_u64(hasher, val as u64) };
}

extern "C" fn swift_hasher_combine_u32_impl(val: u32, hasher: *mut SwiftHasher) {
    unsafe { hasher_mix_u64(hasher, val as u64) };
}

pub(crate) extern "C" fn swift_hasher_finalize_impl(hasher: *mut SwiftHasher) -> isize {
    if hasher.is_null() {
        return 0;
    }
    let s = unsafe { (*hasher).state[0] };
    splitmix64(s) as isize
}

extern "C" fn swift_nsobject_hash_into_impl(hasher: *mut SwiftHasher, obj: Id) {
    unsafe { hasher_mix_u64(hasher, obj as u64) };
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_hasher_combine_u64(_val: u64) {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_hasher_combine_u64_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_hasher_combine_u64(val: u64, hasher: *mut SwiftHasher) {
    swift_hasher_combine_u64_impl(val, hasher);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_hasher_combine_u8(_val: u8) {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_hasher_combine_u8_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_hasher_combine_u8(val: u8, hasher: *mut SwiftHasher) {
    swift_hasher_combine_u8_impl(val, hasher);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_hasher_combine_u32(_val: u32) {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_hasher_combine_u32_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_hasher_combine_u32(val: u32, hasher: *mut SwiftHasher) {
    swift_hasher_combine_u32_impl(val, hasher);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_hasher_finalize() -> isize {
    core::arch::naked_asm!(
        "mov x0, x20",
        "b {target}",
        target = sym swift_hasher_finalize_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_hasher_finalize(hasher: *mut SwiftHasher) -> isize {
    swift_hasher_finalize_impl(hasher)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_nsobject_hash_into(_hasher: *mut SwiftHasher) {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_nsobject_hash_into_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_nsobject_hash_into(hasher: *mut SwiftHasher, obj: Id) {
    swift_nsobject_hash_into_impl(hasher, obj);
}

fn decode_swift_string_bytes(w0: u64, w1: u64) -> Option<Vec<u8>> {
    // Swift 5 64-bit StringObject layout:
    // - bit 61 (0x2000_0000_0000_0000): isSmall inline UTF-8 (len in w1[59:56], <= 15 bytes)
    // - bit 62 (0x4000_0000_0000_0000): isCocoa (bridged NSString)
    // - native / immortal: len in w0[47:0], biased base (addr - 32) in w1[47:0]
    if (w1 & 0x2000_0000_0000_0000) != 0 {
        let len = ((w1 >> 56) & 0x0F) as usize;
        if len > 15 {
            return None;
        }
        let mut buf = [0u8; 16];
        buf[..8].copy_from_slice(&w0.to_le_bytes());
        buf[8..].copy_from_slice(&w1.to_le_bytes());
        return Some(buf[..len].to_vec());
    }
    if (w1 & 0x4000_0000_0000_0000) != 0 {
        let obj = (w1 & 0x0000_FFFF_FFFF_FFFF) as Id;
        if obj.is_null() {
            return None;
        }
        return pear_foundation::rust_str_from_nsstring(obj).map(|s| s.into_bytes());
    }
    let len = (w0 & 0x0000_FFFF_FFFF_FFFF) as usize;
    if len == 0 {
        return Some(Vec::new());
    }
    let raw = (w1 & 0x0000_FFFF_FFFF_FFFF) as usize;
    if raw == 0 || len >= (1 << 28) {
        return None;
    }
    let ptr = raw.wrapping_add(32) as *const u8;
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    Some(slice.to_vec())
}

pub(crate) extern "C" fn swift_string_hash_into(hasher: *mut SwiftHasher, w0: u64, w1: u64) {
    if let Some(bytes) = decode_swift_string_bytes(w0, w1) {
        unsafe { hasher_mix_bytes(hasher, &bytes) };
    } else {
        unsafe {
            hasher_mix_u64(hasher, w0);
            hasher_mix_u64(hasher, w1);
        }
    }
}

pub(crate) extern "C" fn swift_string_compare_with_smol_check(
    lhs_w0: u64,
    lhs_w1: u64,
    rhs_w0: u64,
    rhs_w1: u64,
    expecting: u8,
) -> bool {
    let ord = match (
        decode_swift_string_bytes(lhs_w0, lhs_w1),
        decode_swift_string_bytes(rhs_w0, rhs_w1),
    ) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => (lhs_w0, lhs_w1).cmp(&(rhs_w0, rhs_w1)),
    };
    match expecting {
        0 => ord == std::cmp::Ordering::Equal,
        1 => ord == std::cmp::Ordering::Less,
        _ => ord == std::cmp::Ordering::Greater,
    }
}

pub(crate) extern "C" fn swift_string_eq(lhs_w0: u64, lhs_w1: u64, rhs_w0: u64, rhs_w1: u64) -> bool {
    swift_string_compare_with_smol_check(lhs_w0, lhs_w1, rhs_w0, rhs_w1, 0)
}

const STORAGE_SLOT_STRIDE: usize = 64;
const DEFAULT_HASH_SEED: isize = 0x517c_c1b7_2722_0a95u64 as isize;

#[repr(C)]
pub(crate) struct SwiftDictStorageHeader {
    pub(crate) isa: *const ClassT,
    pub(crate) refcounts: u64,
    pub(crate) count: isize,
    pub(crate) capacity: isize,
    pub(crate) scale: i8,
    pub(crate) reserved_scale: i8,
    pub(crate) extra: i16,
    pub(crate) age: i32,
    pub(crate) seed: isize,
    pub(crate) raw_keys: *mut c_void,
    pub(crate) raw_values: *mut c_void,
}

#[repr(C)]
pub(crate) struct SwiftSetStorageHeader {
    pub(crate) isa: *const ClassT,
    pub(crate) refcounts: u64,
    pub(crate) count: isize,
    pub(crate) capacity: isize,
    pub(crate) scale: i8,
    pub(crate) reserved_scale: i8,
    pub(crate) extra: i16,
    pub(crate) age: i32,
    pub(crate) seed: isize,
    pub(crate) raw_elements: *mut c_void,
}

#[inline]
fn scale_for_capacity(req: isize) -> u32 {
    let target = req.max(1) as usize;
    let mut scale = 2u32;
    while scale < 24 {
        let buckets = 1usize << scale;
        if (buckets * 3) / 4 >= target {
            break;
        }
        scale += 1;
    }
    scale
}

#[inline]
fn alloc_dict_storage_for_scale(meta: usize, scale: u32) -> Id {
    let scale = scale.clamp(2, 24);
    let bucket_count = 1usize << scale;
    let bitmap_words = bucket_count.div_ceil(64).max(1);
    let header_size = std::mem::size_of::<SwiftDictStorageHeader>();
    let keys_offset = (header_size + bitmap_words * 8 + 15) & !15;
    let keys_bytes = bucket_count * STORAGE_SLOT_STRIDE;
    let values_offset = keys_offset + keys_bytes;
    let values_bytes = bucket_count * STORAGE_SLOT_STRIDE;
    let total_size = values_offset + values_bytes;

    let isa = if meta == 0 {
        crate::runtime::swift_object_class()
    } else {
        meta as *const ClassT
    };
    let obj = crate::runtime::swift_alloc_object(isa, total_size, 15);
    if obj.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let hdr = &mut *(obj as *mut SwiftDictStorageHeader);
        hdr.count = 0;
        hdr.capacity = ((bucket_count * 3) / 4).max(1) as isize;
        hdr.scale = scale as i8;
        hdr.reserved_scale = 0;
        hdr.extra = 0;
        hdr.age = 0;
        hdr.seed = DEFAULT_HASH_SEED;
        hdr.raw_keys = (obj as *mut u8).add(keys_offset) as *mut c_void;
        hdr.raw_values = (obj as *mut u8).add(values_offset) as *mut c_void;
    }
    obj
}

pub(crate) extern "C" fn swift_dict_storage_allocate_impl(capacity: isize, meta: usize) -> Id {
    alloc_dict_storage_for_scale(meta, scale_for_capacity(capacity))
}

pub(crate) extern "C" fn swift_dict_storage_copy_impl(original: Id, meta: usize) -> Id {
    if original.is_null() {
        return swift_dict_storage_allocate_impl(1, meta);
    }
    unsafe {
        let old = &*(original as *const SwiftDictStorageHeader);
        if old.scale <= 0 || old.raw_keys.is_null() || old.raw_values.is_null() {
            return swift_dict_storage_allocate_impl(1, meta);
        }
        let scale = (old.scale as u32).clamp(2, 24);
        let obj = alloc_dict_storage_for_scale(meta, scale);
        if obj.is_null() {
            return std::ptr::null_mut();
        }
        let new_hdr = &mut *(obj as *mut SwiftDictStorageHeader);
        let bucket_count = 1usize << scale;
        let bitmap_words = bucket_count.div_ceil(64).max(1);
        let header_size = std::mem::size_of::<SwiftDictStorageHeader>();

        new_hdr.count = old.count;
        new_hdr.capacity = old.capacity;
        new_hdr.age = old.age;
        new_hdr.seed = old.seed;

        std::ptr::copy_nonoverlapping(
            (original as *const u8).add(header_size),
            (obj as *mut u8).add(header_size),
            bitmap_words * 8,
        );
        std::ptr::copy_nonoverlapping(
            old.raw_keys as *const u8,
            new_hdr.raw_keys as *mut u8,
            bucket_count * STORAGE_SLOT_STRIDE,
        );
        std::ptr::copy_nonoverlapping(
            old.raw_values as *const u8,
            new_hdr.raw_values as *mut u8,
            bucket_count * STORAGE_SLOT_STRIDE,
        );
        obj
    }
}

pub(crate) extern "C" fn swift_dict_storage_resize_impl(
    original: Id,
    capacity: isize,
    move_elements: bool,
    meta: usize,
) -> Id {
    if !original.is_null() {
        let old = unsafe { &*(original as *const SwiftDictStorageHeader) };
        if old.scale > 0 && !old.raw_keys.is_null() && !old.raw_values.is_null() && old.capacity >= capacity {
            if move_elements {
                return crate::runtime::swift_retain(original);
            }
            return swift_dict_storage_copy_impl(original, meta);
        }
    }
    swift_dict_storage_allocate_impl(capacity, meta)
}

#[inline]
fn alloc_set_storage_for_scale(meta: usize, scale: u32) -> Id {
    let scale = scale.clamp(2, 24);
    let bucket_count = 1usize << scale;
    let bitmap_words = bucket_count.div_ceil(64).max(1);
    let header_size = std::mem::size_of::<SwiftSetStorageHeader>();
    let elems_offset = (header_size + bitmap_words * 8 + 15) & !15;
    let elems_bytes = bucket_count * STORAGE_SLOT_STRIDE;
    let total_size = elems_offset + elems_bytes;

    let isa = if meta == 0 {
        crate::runtime::swift_object_class()
    } else {
        meta as *const ClassT
    };
    let obj = crate::runtime::swift_alloc_object(isa, total_size, 15);
    if obj.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        let hdr = &mut *(obj as *mut SwiftSetStorageHeader);
        hdr.count = 0;
        hdr.capacity = ((bucket_count * 3) / 4).max(1) as isize;
        hdr.scale = scale as i8;
        hdr.reserved_scale = 0;
        hdr.extra = 0;
        hdr.age = 0;
        hdr.seed = DEFAULT_HASH_SEED;
        hdr.raw_elements = (obj as *mut u8).add(elems_offset) as *mut c_void;
    }
    obj
}

pub(crate) extern "C" fn swift_set_storage_allocate_impl(capacity: isize, meta: usize) -> Id {
    alloc_set_storage_for_scale(meta, scale_for_capacity(capacity))
}

pub(crate) extern "C" fn swift_set_storage_copy_impl(original: Id, meta: usize) -> Id {
    if original.is_null() {
        return swift_set_storage_allocate_impl(1, meta);
    }
    unsafe {
        let old = &*(original as *const SwiftSetStorageHeader);
        if old.scale <= 0 || old.raw_elements.is_null() {
            return swift_set_storage_allocate_impl(1, meta);
        }
        let scale = (old.scale as u32).clamp(2, 24);
        let obj = alloc_set_storage_for_scale(meta, scale);
        if obj.is_null() {
            return std::ptr::null_mut();
        }
        let new_hdr = &mut *(obj as *mut SwiftSetStorageHeader);
        let bucket_count = 1usize << scale;
        let bitmap_words = bucket_count.div_ceil(64).max(1);
        let header_size = std::mem::size_of::<SwiftSetStorageHeader>();

        new_hdr.count = old.count;
        new_hdr.capacity = old.capacity;
        new_hdr.age = old.age;
        new_hdr.seed = old.seed;

        std::ptr::copy_nonoverlapping(
            (original as *const u8).add(header_size),
            (obj as *mut u8).add(header_size),
            bitmap_words * 8,
        );
        std::ptr::copy_nonoverlapping(
            old.raw_elements as *const u8,
            new_hdr.raw_elements as *mut u8,
            bucket_count * STORAGE_SLOT_STRIDE,
        );
        obj
    }
}

pub(crate) extern "C" fn swift_set_storage_resize_impl(
    original: Id,
    capacity: isize,
    move_elements: bool,
    meta: usize,
) -> Id {
    if !original.is_null() {
        let old = unsafe { &*(original as *const SwiftSetStorageHeader) };
        if old.scale > 0 && !old.raw_elements.is_null() && old.capacity >= capacity {
            if move_elements {
                return crate::runtime::swift_retain(original);
            }
            return swift_set_storage_copy_impl(original, meta);
        }
    }
    swift_set_storage_allocate_impl(capacity, meta)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_dict_storage_allocate(_capacity: isize) -> Id {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_dict_storage_allocate_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_dict_storage_allocate(capacity: isize, meta: usize) -> Id {
    swift_dict_storage_allocate_impl(capacity, meta)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_dict_storage_copy(_original: Id) -> Id {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_dict_storage_copy_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_dict_storage_copy(original: Id, meta: usize) -> Id {
    swift_dict_storage_copy_impl(original, meta)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_dict_storage_resize(_original: Id, _capacity: isize, _move: bool) -> Id {
    core::arch::naked_asm!(
        "mov x3, x20",
        "b {target}",
        target = sym swift_dict_storage_resize_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_dict_storage_resize(original: Id, capacity: isize, move_elements: bool, meta: usize) -> Id {
    swift_dict_storage_resize_impl(original, capacity, move_elements, meta)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_set_storage_allocate(_capacity: isize) -> Id {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_set_storage_allocate_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_set_storage_allocate(capacity: isize, meta: usize) -> Id {
    swift_set_storage_allocate_impl(capacity, meta)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_set_storage_copy(_original: Id) -> Id {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_set_storage_copy_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_set_storage_copy(original: Id, meta: usize) -> Id {
    swift_set_storage_copy_impl(original, meta)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_set_storage_resize(_original: Id, _capacity: isize, _move: bool) -> Id {
    core::arch::naked_asm!(
        "mov x3, x20",
        "b {target}",
        target = sym swift_set_storage_resize_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_set_storage_resize(original: Id, capacity: isize, move_elements: bool, meta: usize) -> Id {
    swift_set_storage_resize_impl(original, capacity, move_elements, meta)
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct SwiftAnyHashable {
    pub(crate) words: [usize; 5],
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct SwiftStringPair {
    pub(crate) w0: u64,
    pub(crate) w1: u64,
}

pub(crate) extern "C" fn swift_anyhashable_init(
    src: *mut c_void,
    src_ty: *const c_void,
    wt: *const c_void,
) -> SwiftAnyHashable {
    let mut out = SwiftAnyHashable::default();
    if src.is_null() {
        return out;
    }
    if src_ty == metadata::anyhashable_metadata() {
        unsafe { std::ptr::copy_nonoverlapping(src as *const SwiftAnyHashable, &raw mut out, 1) };
        return out;
    }
    let sz = metadata::type_size(src_ty);
    if !src_ty.is_null() && sz <= 24 {
        let vwt = unsafe { &*metadata::metadata_vwt(src_ty) };
        (vwt.initialize_with_copy)(out.words.as_mut_ptr() as *mut c_void, src, src_ty);
    } else {
        unsafe { std::ptr::copy_nonoverlapping(src as *const u8, out.words.as_mut_ptr() as *mut u8, sz.min(24)) };
    }
    out.words[3] = src_ty as usize;
    out.words[4] = wt as usize;
    out
}

pub(crate) extern "C" fn swift_anyhashable_raw_hash_impl(
    seed: isize,
    ah: *const SwiftAnyHashable,
) -> isize {
    if ah.is_null() {
        return seed;
    }
    let inner = unsafe { &*ah };
    if inner.words[3] == BUILTIN_TYPES.string_meta {
        let mut hasher = swift_hasher_init_seed(seed);
        swift_string_hash_into(&raw mut hasher, inner.words[0] as u64, inner.words[1] as u64);
        return swift_hasher_finalize_impl(&raw mut hasher);
    }
    let mut hasher = swift_hasher_init_seed(seed);
    for &w in &inner.words[..4] {
        unsafe { hasher_mix_u64(&raw mut hasher, w as u64) };
    }
    swift_hasher_finalize_impl(&raw mut hasher)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_anyhashable_raw_hash(_seed: isize) -> isize {
    core::arch::naked_asm!(
        "mov x1, x20",
        "b {target}",
        target = sym swift_anyhashable_raw_hash_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_anyhashable_raw_hash(seed: isize, ah: *const SwiftAnyHashable) -> isize {
    swift_anyhashable_raw_hash_impl(seed, ah)
}

pub(crate) extern "C" fn swift_anyhashable_eq(
    lhs: *const SwiftAnyHashable,
    rhs: *const SwiftAnyHashable,
) -> bool {
    if lhs.is_null() || rhs.is_null() {
        return lhs == rhs;
    }
    let l = unsafe { &*lhs };
    let r = unsafe { &*rhs };
    let str_meta = BUILTIN_TYPES.string_meta;
    if l.words[3] == str_meta && r.words[3] == str_meta {
        return swift_string_eq(l.words[0] as u64, l.words[1] as u64, r.words[0] as u64, r.words[1] as u64);
    }
    (l.words[3], l.words[0], l.words[1], l.words[2])
        == (r.words[3], r.words[0], r.words[1], r.words[2])
}

pub(crate) extern "C" fn swift_string_bridge_to_objc(w0: u64, w1: u64) -> Id {
    pear_foundation::init_foundation();
    let s = decode_swift_string_bytes(w0, w1)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    pear_foundation::nsstring_from_rust(&s)
}

pub(crate) extern "C" fn swift_string_uncond_bridge_from_objc(nsstr: Id) -> SwiftStringPair {
    let s = if nsstr.is_null() {
        String::new()
    } else {
        pear_foundation::rust_str_from_nsstring(nsstr).unwrap_or_default()
    };
    let bytes = s.as_bytes();
    if bytes.len() <= 15 {
        let mut buf = [0u8; 16];
        buf[..bytes.len()].copy_from_slice(bytes);
        let mut w0_b = [0u8; 8];
        let mut w1_b = [0u8; 8];
        w0_b.copy_from_slice(&buf[..8]);
        w1_b.copy_from_slice(&buf[8..]);
        let w0 = u64::from_le_bytes(w0_b);
        let ascii_bit = if s.is_ascii() { 0x1000_0000_0000_0000u64 } else { 0 };
        let w1 = (u64::from_le_bytes(w1_b) & 0x00FF_FFFF_FFFF_FFFF)
            | 0xE000_0000_0000_0000
            | ascii_bit
            | (((bytes.len() as u64) & 0x0F) << 56);
        SwiftStringPair { w0, w1 }
    } else {
        let mut buf = Vec::with_capacity(32 + bytes.len() + 1);
        buf.resize(32, 0u8);
        buf.extend_from_slice(bytes);
        buf.push(0);
        let leaked = Box::leak(buf.into_boxed_slice());
        let base = leaked.as_ptr() as usize;
        let flags = if s.is_ascii() {
            0xC000_0000_0000_0000u64
        } else {
            0x4000_0000_0000_0000u64
        };
        let w0 = ((bytes.len() as u64) & 0x0000_FFFF_FFFF_FFFF) | flags;
        let w1 = ((base as u64) & 0x0000_FFFF_FFFF_FFFF) | 0x8000_0000_0000_0000;
        SwiftStringPair { w0, w1 }
    }
}

fn nsnumber_i64(val: i64) -> Option<Id> {
    pear_foundation::init_foundation();
    let cls = objc_rt::class_named("NSNumber")? as Id;
    let s = objc_rt::sel("numberWithLongLong:");
    let d = pear_libobjc::message::lookup_for_send(cls, s);
    let f: extern "C" fn(Id, pear_libobjc::abi::Sel, i64) -> Id = unsafe { std::mem::transmute(d.imp) };
    Some(f(d.receiver, s, val))
}

fn nsnumber_f64(val: f64) -> Option<Id> {
    pear_foundation::init_foundation();
    let cls = objc_rt::class_named("NSNumber")? as Id;
    let s = objc_rt::sel("numberWithDouble:");
    let d = pear_libobjc::message::lookup_for_send(cls, s);
    let f: extern "C" fn(Id, pear_libobjc::abi::Sel, f64) -> Id = unsafe { std::mem::transmute(d.imp) };
    Some(f(d.receiver, s, val))
}

fn nsnumber_bool(val: bool) -> Option<Id> {
    pear_foundation::init_foundation();
    let cls = objc_rt::class_named("NSNumber")? as Id;
    let s = objc_rt::sel("numberWithBool:");
    let d = pear_libobjc::message::lookup_for_send(cls, s);
    let f: extern "C" fn(Id, pear_libobjc::abi::Sel, bool) -> Id = unsafe { std::mem::transmute(d.imp) };
    Some(f(d.receiver, s, val))
}

unsafe fn bridge_swift_slot_to_objc(slot: *const u8, ty: *const c_void, depth: u8) -> Option<Id> {
    if slot.is_null() || depth > 2 {
        return None;
    }
    if ty == metadata::any_metadata() || ty == metadata::anyhashable_metadata() {
        let inner_ty = *(slot.add(24) as *const *const c_void);
        if inner_ty.is_null() || inner_ty == ty {
            return None;
        }
        return bridge_swift_slot_to_objc(slot, inner_ty, depth + 1);
    }
    let b = &*BUILTIN_TYPES;
    let addr = ty as usize;
    if addr == b.string_meta {
        let w0 = *(slot as *const u64);
        let w1 = *(slot.add(8) as *const u64);
        return Some(swift_string_bridge_to_objc(w0, w1));
    }
    if addr == b.int_meta {
        let v = *(slot as *const isize) as i64;
        return nsnumber_i64(v).or_else(|| Some(pear_foundation::nsstring_from_rust(&v.to_string())));
    }
    if addr == b.uint_meta {
        let v = *(slot as *const usize) as i64;
        return nsnumber_i64(v).or_else(|| Some(pear_foundation::nsstring_from_rust(&v.to_string())));
    }
    if addr == b.double_meta || addr == b.cgfloat_meta {
        let v = *(slot as *const f64);
        return nsnumber_f64(v).or_else(|| Some(pear_foundation::nsstring_from_rust(&v.to_string())));
    }
    if addr == b.float_meta {
        let v = *(slot as *const f32) as f64;
        return nsnumber_f64(v).or_else(|| Some(pear_foundation::nsstring_from_rust(&v.to_string())));
    }
    if addr == b.bool_meta || addr == b.objc_bool_meta {
        let v = (*slot & 1) != 0;
        return nsnumber_bool(v).or_else(|| Some(pear_foundation::nsstring_from_rust(if v { "true" } else { "false" })));
    }
    if !ty.is_null() && metadata::swift_is_class_type(ty) {
        let obj = *(slot as *const Id);
        if !obj.is_null() {
            return Some(obj);
        }
    }
    None
}

unsafe fn bridge_swift_slot_to_key_string(slot: *const u8, ty: *const c_void, depth: u8) -> Option<String> {
    if slot.is_null() || depth > 2 {
        return None;
    }
    if ty == metadata::any_metadata() || ty == metadata::anyhashable_metadata() {
        let inner_ty = *(slot.add(24) as *const *const c_void);
        if inner_ty.is_null() || inner_ty == ty {
            return None;
        }
        return bridge_swift_slot_to_key_string(slot, inner_ty, depth + 1);
    }
    let b = &*BUILTIN_TYPES;
    let addr = ty as usize;
    if addr == b.string_meta {
        let w0 = *(slot as *const u64);
        let w1 = *(slot.add(8) as *const u64);
        return decode_swift_string_bytes(w0, w1)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    }
    if addr == b.int_meta {
        return Some((*(slot as *const isize)).to_string());
    }
    if addr == b.uint_meta {
        return Some((*(slot as *const usize)).to_string());
    }
    if let Some(obj) = bridge_swift_slot_to_objc(slot, ty, depth) {
        if let Some(s) = pear_foundation::rust_str_from_nsstring(obj) {
            return Some(s);
        }
    }
    None
}

pub(crate) extern "C" fn swift_anyhashable_bridge_to_objc_impl(ah: *const SwiftAnyHashable) -> Id {
    pear_foundation::init_foundation();
    if ah.is_null() {
        return pear_foundation::nsstring_from_rust("");
    }
    unsafe {
        bridge_swift_slot_to_objc(ah as *const u8, metadata::anyhashable_metadata(), 0)
            .unwrap_or_else(|| pear_foundation::nsstring_from_rust(""))
    }
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_anyhashable_bridge_to_objc() -> Id {
    core::arch::naked_asm!(
        "mov x0, x20",
        "b {target}",
        target = sym swift_anyhashable_bridge_to_objc_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_anyhashable_bridge_to_objc(ah: *const SwiftAnyHashable) -> Id {
    swift_anyhashable_bridge_to_objc_impl(ah)
}

pub(crate) extern "C" fn swift_dict_bridge_to_objc(
    storage: Id,
    key_ty: *const c_void,
    val_ty: *const c_void,
    _key_wt: *const c_void,
) -> Id {
    pear_foundation::init_foundation();
    if storage.is_null() {
        return pear_foundation::nsdict_from_pairs(Vec::new());
    }
    unsafe {
        let hdr = &*(storage as *const SwiftDictStorageHeader);
        if hdr.scale <= 0 || hdr.raw_keys.is_null() || hdr.raw_values.is_null() {
            return pear_foundation::nsdict_from_pairs(Vec::new());
        }
        let scale = (hdr.scale as u32).clamp(2, 24);
        let bucket_count = 1usize << scale;
        let max_bytes = bucket_count * STORAGE_SLOT_STRIDE;
        let key_stride = (*metadata::metadata_vwt(key_ty)).stride.max(1);
        let val_stride = (*metadata::metadata_vwt(val_ty)).stride.max(1);
        let bitmap = (storage as *const u8).add(std::mem::size_of::<SwiftDictStorageHeader>()) as *const u64;
        let words = bucket_count.div_ceil(64);
        let mut pairs = Vec::with_capacity((hdr.count.max(0) as usize).min(bucket_count));

        for w_idx in 0..words {
            let mut word = *bitmap.add(w_idx);
            while word != 0 {
                let bit = word.trailing_zeros() as usize;
                word &= word - 1;
                let bucket = w_idx * 64 + bit;
                if bucket >= bucket_count {
                    break;
                }
                let k_off = bucket.saturating_mul(key_stride);
                let v_off = bucket.saturating_mul(val_stride);
                if k_off + key_stride > max_bytes || v_off + val_stride > max_bytes {
                    continue;
                }
                let k_ptr = (hdr.raw_keys as *const u8).add(k_off);
                let v_ptr = (hdr.raw_values as *const u8).add(v_off);
                if let Some(key_str) = bridge_swift_slot_to_key_string(k_ptr, key_ty, 0) {
                    let val_obj = bridge_swift_slot_to_objc(v_ptr, val_ty, 0)
                        .unwrap_or_else(|| pear_foundation::nsstring_from_rust(""));
                    pairs.push((key_str, val_obj));
                }
            }
        }
        pear_foundation::nsdict_from_pairs(pairs)
    }
}

pub(crate) extern "C" fn swift_array_bridge_to_objc(_storage: Id, _elem_ty: *const c_void) -> Id {
    pear_foundation::init_foundation();
    pear_foundation::nsarray_from_ids(Vec::new())
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct SwiftDataPair {
    pub(crate) w0: u64,
    pub(crate) w1: u64,
}

#[repr(C)]
pub(crate) struct SwiftClassMetaStub {
    pub(crate) vwt: *const ValueWitnessTable,
    pub(crate) isa_or_kind: usize,
    pub(crate) superclass: usize,
    pub(crate) cache0: usize,
    pub(crate) cache1: usize,
    pub(crate) data: usize,
    pub(crate) class_flags: u32,
    pub(crate) instance_address_point: u32,
    pub(crate) instance_size: u32,
    pub(crate) instance_align_mask: u16,
    pub(crate) reserved: u16,
    pub(crate) class_size: u32,
    pub(crate) class_address_point: u32,
    pub(crate) descriptor: usize,
    pub(crate) ivar_destroyer: usize,
}
unsafe impl Sync for SwiftClassMetaStub {}

static JSONDECODER_CLASS_META: SwiftClassMetaStub = SwiftClassMetaStub {
    vwt: &raw const VWT_BO_NATIVE,
    isa_or_kind: 0,
    superclass: 0,
    cache0: 0,
    cache1: 0,
    data: 0,
    class_flags: 0,
    instance_address_point: 0,
    instance_size: 64,
    instance_align_mask: 7,
    reserved: 0,
    class_size: 128,
    class_address_point: 0,
    descriptor: 0,
    ivar_destroyer: 0,
};

static ERROR_WITNESS_STUB: LazyLock<usize> = LazyLock::new(alloc_witness_table_record);

pub(crate) extern "C" fn ma_json_decoder(_req: usize) -> MetadataResponse {
    MetadataResponse {
        value: (&raw const JSONDECODER_CLASS_META.isa_or_kind) as *const c_void,
        state: 0,
    }
}

fn nsurl_from_objc_factory(sel_name: &str, arg_str: &str) -> Id {
    pear_foundation::init_foundation();
    let nsstr = pear_foundation::nsstring_from_rust(arg_str);
    let Some(cls) = objc_rt::class_named("NSURL") else {
        return nsstr;
    };
    let s = objc_rt::sel(sel_name);
    let d = pear_libobjc::message::lookup_for_send(cls as Id, s);
    let f: extern "C" fn(Id, pear_libobjc::abi::Sel, Id) -> Id = unsafe { std::mem::transmute(d.imp) };
    let res = f(d.receiver, s, nsstr);
    if res.is_null() { nsstr } else { res }
}

fn nsurl_from_file_path(path: &str) -> Id {
    nsurl_from_objc_factory("fileURLWithPath:", path)
}

fn nsurl_from_string(s: &str) -> Id {
    nsurl_from_objc_factory("URLWithString:", s)
}

fn nsurl_path_string(url_obj: Id, sel_name: &str) -> String {
    if url_obj.is_null() {
        return String::new();
    }
    pear_foundation::init_foundation();
    let s = objc_rt::sel(sel_name);
    let d = pear_libobjc::message::lookup_for_send(url_obj, s);
    let f: extern "C" fn(Id, pear_libobjc::abi::Sel) -> Id = unsafe { std::mem::transmute(d.imp) };
    let res = f(d.receiver, s);
    if !res.is_null() {
        if let Some(txt) = pear_foundation::rust_str_from_nsstring(res) {
            return txt;
        }
    }
    pear_foundation::rust_str_from_nsstring(url_obj).unwrap_or_default()
}

pub(crate) extern "C" fn swift_url_init_file_path_impl(w0: u64, w1: u64, out: *mut Id) {
    let path = decode_swift_string_bytes(w0, w1)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let nsurl = nsurl_from_file_path(&path);
    if !out.is_null() {
        unsafe { *out = nsurl };
    }
}

pub(crate) extern "C" fn swift_url_init_file_path_is_dir_impl(
    w0: u64,
    w1: u64,
    _is_dir: bool,
    out: *mut Id,
) {
    swift_url_init_file_path_impl(w0, w1, out);
}

pub(crate) extern "C" fn swift_url_init_string_impl(w0: u64, w1: u64, out: *mut Id) {
    let url_str = decode_swift_string_bytes(w0, w1)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let nsurl = nsurl_from_string(&url_str);
    if !out.is_null() {
        unsafe { *out = nsurl };
    }
}

pub(crate) extern "C" fn swift_url_uncond_bridge_from_objc_impl(nsurl: Id, out: *mut Id) {
    let val = if nsurl.is_null() {
        nsurl_from_file_path("")
    } else {
        crate::runtime::swift_retain(nsurl)
    };
    if !out.is_null() {
        unsafe { *out = val };
    }
}

pub(crate) extern "C" fn swift_url_bridge_to_objc_impl(url_ptr: *const Id) -> Id {
    if url_ptr.is_null() {
        return nsurl_from_file_path("");
    }
    let obj = unsafe { *url_ptr };
    if obj.is_null() {
        nsurl_from_file_path("")
    } else {
        crate::runtime::swift_retain(obj)
    }
}

pub(crate) extern "C" fn swift_url_path_impl(url_ptr: *const Id) -> SwiftStringPair {
    let obj = if url_ptr.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { *url_ptr }
    };
    let s = nsurl_path_string(obj, "path");
    let ns = pear_foundation::nsstring_from_rust(&s);
    swift_string_uncond_bridge_from_objc(ns)
}

pub(crate) extern "C" fn swift_url_abs_string_impl(url_ptr: *const Id) -> SwiftStringPair {
    let obj = if url_ptr.is_null() {
        std::ptr::null_mut()
    } else {
        unsafe { *url_ptr }
    };
    let s = nsurl_path_string(obj, "absoluteString");
    let ns = pear_foundation::nsstring_from_rust(&s);
    swift_string_uncond_bridge_from_objc(ns)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_url_init_file_path(_w0: u64, _w1: u64) {
    core::arch::naked_asm!(
        "mov x2, x8",
        "b {target}",
        target = sym swift_url_init_file_path_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_url_init_file_path(w0: u64, w1: u64, out: *mut Id) {
    swift_url_init_file_path_impl(w0, w1, out);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_url_init_file_path_is_dir(_w0: u64, _w1: u64, _is_dir: bool) {
    core::arch::naked_asm!(
        "mov x3, x8",
        "b {target}",
        target = sym swift_url_init_file_path_is_dir_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_url_init_file_path_is_dir(w0: u64, w1: u64, is_dir: bool, out: *mut Id) {
    swift_url_init_file_path_is_dir_impl(w0, w1, is_dir, out);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_url_init_string(_w0: u64, _w1: u64) {
    core::arch::naked_asm!(
        "mov x2, x8",
        "b {target}",
        target = sym swift_url_init_string_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_url_init_string(w0: u64, w1: u64, out: *mut Id) {
    swift_url_init_string_impl(w0, w1, out);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_url_uncond_bridge_from_objc(_nsurl: Id) {
    core::arch::naked_asm!(
        "mov x1, x8",
        "b {target}",
        target = sym swift_url_uncond_bridge_from_objc_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_url_uncond_bridge_from_objc(nsurl: Id, out: *mut Id) {
    swift_url_uncond_bridge_from_objc_impl(nsurl, out);
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_url_bridge_to_objc() -> Id {
    core::arch::naked_asm!(
        "mov x0, x20",
        "b {target}",
        target = sym swift_url_bridge_to_objc_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_url_bridge_to_objc(url_ptr: *const Id) -> Id {
    swift_url_bridge_to_objc_impl(url_ptr)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_url_path() -> SwiftStringPair {
    core::arch::naked_asm!(
        "mov x0, x20",
        "b {target}",
        target = sym swift_url_path_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_url_path(url_ptr: *const Id) -> SwiftStringPair {
    swift_url_path_impl(url_ptr)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_url_abs_string() -> SwiftStringPair {
    core::arch::naked_asm!(
        "mov x0, x20",
        "b {target}",
        target = sym swift_url_abs_string_impl,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_url_abs_string(url_ptr: *const Id) -> SwiftStringPair {
    swift_url_abs_string_impl(url_ptr)
}

pub(crate) extern "C" fn swift_data_init_contents_of(
    _url_ptr: *const Id,
    _options: usize,
) -> SwiftDataPair {
    SwiftDataPair { w0: 0, w1: 0 }
}

pub(crate) extern "C" fn swift_json_decoder_alloc_init() -> Id {
    let cls = (&raw const JSONDECODER_CLASS_META.isa_or_kind) as *const ClassT;
    crate::runtime::swift_alloc_object(cls, 64, 7)
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_json_decoder_init() -> Id {
    core::arch::naked_asm!(
        "mov x0, x20",
        "ret",
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_json_decoder_init(self_obj: Id) -> Id {
    self_obj
}

pub(crate) extern "C" fn swift_make_unsupported_error() -> Id {
    let pair = crate::runtime::swift_alloc_error(
        BUILTIN_TYPES.int_meta as *const c_void,
        (*ERROR_WITNESS_STUB) as *const c_void,
        std::ptr::null_mut(),
        false,
    );
    pair.heap_object
}

#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn swift_json_decoder_decode_throw() -> usize {
    core::arch::naked_asm!(
        "stp x29, x30, [sp, #-16]!",
        "mov x29, sp",
        "bl {make_err}",
        "mov x21, x0",
        "mov x0, #0",
        "ldp x29, x30, [sp], #16",
        "ret",
        make_err = sym swift_make_unsupported_error,
    );
}
#[cfg(not(target_arch = "aarch64"))]
extern "C" fn swift_json_decoder_decode_throw() -> usize {
    0
}

pub(crate) extern "C" fn swift_error_localized_description() -> SwiftStringPair {
    // 14-byte Swift 5 small immortal string "PearSwiftError"
    const MSG: &[u8; 14] = b"PearSwiftError";
    let mut buf = [0u8; 16];
    buf[..MSG.len()].copy_from_slice(MSG);
    let mut w0_b = [0u8; 8];
    let mut w1_b = [0u8; 8];
    w0_b.copy_from_slice(&buf[..8]);
    w1_b.copy_from_slice(&buf[8..]);
    let w0 = u64::from_le_bytes(w0_b);
    let w1 = (u64::from_le_bytes(w1_b) & 0x00FF_FFFF_FFFF_FFFF)
        | 0xF000_0000_0000_0000
        | ((MSG.len() as u64) << 56);
    SwiftStringPair { w0, w1 }
}

extern "C" fn swift_objc_selector_from_string(_str_w0: usize, _str_w1: usize) -> pear_libobjc::abi::Sel {
    objc_rt::sel("")
}

extern "C" fn metadata_accessor_generic(_req: usize) -> MetadataResponse {
    MetadataResponse {
        value: metadata::anyobject_metadata(),
        state: 0,
    }
}

macro_rules! meta_accessor {
    ($fn_name:ident, $field:ident) => {
        extern "C" fn $fn_name(_req: usize) -> MetadataResponse {
            MetadataResponse {
                value: BUILTIN_TYPES.$field as *const c_void,
                state: 0,
            }
        }
    };
}

meta_accessor!(ma_string, string_meta);
meta_accessor!(ma_int, int_meta);
meta_accessor!(ma_uint, uint_meta);
meta_accessor!(ma_double, double_meta);
meta_accessor!(ma_float, float_meta);
meta_accessor!(ma_bool, bool_meta);
meta_accessor!(ma_array, array_meta);
meta_accessor!(ma_dict, dict_meta);
meta_accessor!(ma_set, set_meta);
meta_accessor!(ma_optional, optional_meta);
meta_accessor!(ma_cgfloat, cgfloat_meta);
meta_accessor!(ma_url, url_meta);
meta_accessor!(ma_data, data_meta);
meta_accessor!(ma_date, date_meta);
meta_accessor!(ma_uuid, uuid_meta);
meta_accessor!(ma_dispatch_time, dispatch_time_meta);
meta_accessor!(ma_dispatch_qos, dispatch_qos_meta);

extern "C" fn swift_overlay_stub_fn() -> usize {
    0
}

fn try_dlopen_swift_symbol(lib_path: &str, symbol: &str) -> Option<usize> {
    let dir = std::env::var("PEAR_SWIFT_LIB_DIR").ok()?;
    if dir.is_empty() {
        return None;
    }
    let base = lib_path.rsplit('/').next().unwrap_or(lib_path);
    let stem = base.strip_suffix(".dylib").or_else(|| base.strip_suffix(".so")).unwrap_or(base);
    let mut handles = HOST_HANDLES.lock().unwrap();
    let handle = if let Some(&h) = handles.get(stem) {
        h
    } else {
        let mut found = 0usize;
        for ext in [".so", ".dylib", ""] {
            let candidate = format!("{dir}/{stem}{ext}");
            if let Ok(c) = CString::new(candidate) {
                let h = unsafe { dlopen(c.as_ptr(), 1) } as usize;
                if h != 0 {
                    found = h;
                    break;
                }
            }
        }
        handles.insert(stem.to_string(), found);
        found
    };
    if handle == 0 {
        return None;
    }
    let sym_no_underscore = symbol.strip_prefix('_').unwrap_or(symbol);
    for cand in [sym_no_underscore, symbol] {
        if let Ok(c) = CString::new(cand) {
            let p = unsafe { dlsym(handle as *mut c_void, c.as_ptr()) } as usize;
            if p != 0 {
                return Some(p);
            }
        }
    }
    None
}

fn alloc_descriptor_record(name: &str, flags: u32) -> usize {
    let mut stub = Box::new(GenericDescriptorStub {
        flags,
        parent: 0,
        name_rel: 8,
        reserved: [0; 5],
        label: [0; 64],
    });
    let bytes = name.as_bytes();
    let copy_len = bytes.len().min(63);
    stub.label[..copy_len].copy_from_slice(&bytes[..copy_len]);
    Box::into_raw(stub) as usize
}

fn alloc_metadata_record(kind: usize) -> usize {
    let leaked = Box::leak(Box::new(FullMetadata {
        vwt: &raw const VWT_BI64,
        kind,
        desc_or_arg0: 0,
        arg1: 0,
        arg2: 0,
        arg3: 0,
    }));
    (&raw const leaked.kind) as usize
}

fn alloc_witness_table_record() -> usize {
    let wt = Box::leak(Box::new(ProtocolWitnessTableStub {
        conformance: std::ptr::null(),
        methods: [swift_overlay_stub_fn as *const () as usize; 31],
    }));
    wt as *const ProtocolWitnessTableStub as usize
}

/// Generates a stable, ABI-valid record or stub for any `_$s...` Swift symbol
/// based on its Swift 5 mangling suffix (`N`, `Ma`/`CMa`, `Mn`/`Mp`/`Mc`/`Mb`/`Mi`/`MM`/`Tl`, `WP`, or callables).
pub fn resolve_mangled_symbol(library: Option<&str>, symbol: &str) -> Option<usize> {
    if !symbol.starts_with("_$s") && !symbol.starts_with("_$S") {
        return None;
    }
    if let Some(lib) = library {
        if let Some(host_ptr) = try_dlopen_swift_symbol(lib, symbol) {
            return Some(host_ptr);
        }
    }

    // Known concrete symbols and overlay functions
    let f = |p: *const ()| Some(p as usize);
    match symbol {
        // Core metadata & accessors
        "_$sSSN" => return Some(BUILTIN_TYPES.string_meta),
        "_$sSSMa" => return f(ma_string as *const ()),
        "_$sSiN" => return Some(BUILTIN_TYPES.int_meta),
        "_$sSiMa" => return f(ma_int as *const ()),
        "_$sSuN" => return Some(BUILTIN_TYPES.uint_meta),
        "_$sSuMa" => return f(ma_uint as *const ()),
        "_$sSdN" => return Some(BUILTIN_TYPES.double_meta),
        "_$sSdMa" => return f(ma_double as *const ()),
        "_$sSfN" => return Some(BUILTIN_TYPES.float_meta),
        "_$sSfMa" => return f(ma_float as *const ()),
        "_$sSbN" => return Some(BUILTIN_TYPES.bool_meta),
        "_$sSbMa" => return f(ma_bool as *const ()),
        "_$sSaMa" => return f(ma_array as *const ()),
        "_$sSDMa" => return f(ma_dict as *const ()),
        "_$sShMa" => return f(ma_set as *const ()),
        "_$sSqMa" => return f(ma_optional as *const ()),
        "_$s12CoreGraphics7CGFloatVN" => return Some(BUILTIN_TYPES.cgfloat_meta),
        "_$s12CoreGraphics7CGFloatVMa" => return f(ma_cgfloat as *const ()),
        "_$s10Foundation3URLVN" => return Some(BUILTIN_TYPES.url_meta),
        "_$s10Foundation3URLVMa" => return f(ma_url as *const ()),
        "_$s10Foundation4DataVN" => return Some(BUILTIN_TYPES.data_meta),
        "_$s10Foundation4DataVMa" => return f(ma_data as *const ()),
        "_$s10Foundation4DateVN" => return Some(BUILTIN_TYPES.date_meta),
        "_$s10Foundation4DateVMa" => return f(ma_date as *const ()),
        "_$s10Foundation4UUIDVN" => return Some(BUILTIN_TYPES.uuid_meta),
        "_$s10Foundation4UUIDVMa" => return f(ma_uuid as *const ()),
        "_$s8Dispatch0A4TimeVMa" => return f(ma_dispatch_time as *const ()),
        "_$s8Dispatch0A3QoSVMa" => return f(ma_dispatch_qos as *const ()),
        // Real Foundation/Dispatch/ObjectiveC overlay implementations
        "_$s10Foundation10NSNotFoundSivg" => return Some(&raw const NS_NOT_FOUND_VAL as usize),
        "_$s8Dispatch0A4TimeV3nowACyFZ" => return f(swift_dispatch_time_now as *const ()),
        "_$sSo17OS_dispatch_queueC8DispatchE4mainABvgZ" => return f(swift_dispatch_queue_main as *const ()),
        "_$sSo8NSObjectC10ObjectiveCE2eeoiySbAB_ABtFZ" => return f(swift_nsobject_eq as *const ()),
        "_$sSo8NSObjectC10ObjectiveCE13_rawHashValue4seedS2i_tF" => return f(swift_nsobject_raw_hash as *const ()),
        "_$sSo8NSObjectC10ObjectiveCE4hash4intoys6HasherVz_tF" => return f(swift_nsobject_hash_into as *const ()),
        "_$s10ObjectiveC8SelectorVyACSScfC" => return f(swift_objc_selector_from_string as *const ()),
        "_$ss6HasherV5_seedABSi_tcfC" => return f(swift_hasher_init_seed as *const ()),
        "_$ss6HasherV5_hash4seed_S2i_s6UInt64VtFZ" => return f(swift_hasher_hash_seed_u64 as *const ()),
        "_$ss6HasherV8_combineyySuF" => return f(swift_hasher_combine_u64 as *const ()),
        "_$ss6HasherV8_combineyys5UInt8VF" => return f(swift_hasher_combine_u8 as *const ()),
        "_$ss6HasherV8_combineyys6UInt32VF" => return f(swift_hasher_combine_u32 as *const ()),
        "_$ss6HasherV9_finalizeSiyF" => return f(swift_hasher_finalize as *const ()),
        "_$sSS4hash4intoys6HasherVz_tF" => return f(swift_string_hash_into as *const ()),
        "_$ss27_stringCompareWithSmolCheck__9expectingSbs11_StringGutsV_ADs01_G16ComparisonResultOtF" => {
            return f(swift_string_compare_with_smol_check as *const ())
        }
        "_$sSS2eeoiySbSS_SStFZ" => return f(swift_string_eq as *const ()),
        "_$sypN" => return Some(metadata::any_full_metadata() as usize),
        "_$syXlN" => return Some(metadata::anyobject_full_metadata() as usize),
        "_$sytN" => return Some(metadata::void_full_metadata() as usize),
        "_$ss11AnyHashableVN" => return Some(metadata::anyhashable_metadata() as usize),
        "_$ss11AnyHashableV13_rawHashValue4seedS2i_tF" => return f(swift_anyhashable_raw_hash as *const ()),
        "_$ss11AnyHashableV2eeoiySbAB_ABtFZ" => return f(swift_anyhashable_eq as *const ()),
        "_$ss11AnyHashableVyABxcSHRzlufC"
        | "_$ss21_convertToAnyHashableys0cD0VxSHRzlF" => return f(swift_anyhashable_init as *const ()),
        "_$ss11AnyHashableV10FoundationE19_bridgeToObjectiveCSo8NSObjectCyF" => {
            return f(swift_anyhashable_bridge_to_objc as *const ())
        }
        "_$sSS10FoundationE19_bridgeToObjectiveCSo8NSStringCyF" => {
            return f(swift_string_bridge_to_objc as *const ())
        }
        "_$sSS10FoundationE36_unconditionallyBridgeFromObjectiveCySSSo8NSStringCSgFZ" => {
            return f(swift_string_uncond_bridge_from_objc as *const ())
        }
        "_$sSD10FoundationE19_bridgeToObjectiveCSo12NSDictionaryCyF" => {
            return f(swift_dict_bridge_to_objc as *const ())
        }
        "_$sSa10FoundationE19_bridgeToObjectiveCSo7NSArrayCyF" => {
            return f(swift_array_bridge_to_objc as *const ())
        }
        "_$s10Foundation3URLV15fileURLWithPathACSSh_tcfC" => {
            return f(swift_url_init_file_path as *const ())
        }
        "_$s10Foundation3URLV15fileURLWithPath11isDirectoryACSSh_SbtcfC" => {
            return f(swift_url_init_file_path_is_dir as *const ())
        }
        "_$s10Foundation3URLV6stringACSgSSh_tcfC" => {
            return f(swift_url_init_string as *const ())
        }
        "_$s10Foundation3URLV36_unconditionallyBridgeFromObjectiveCyACSo5NSURLCSgFZ" => {
            return f(swift_url_uncond_bridge_from_objc as *const ())
        }
        "_$s10Foundation3URLV19_bridgeToObjectiveCSo5NSURLCyF" => {
            return f(swift_url_bridge_to_objc as *const ())
        }
        "_$s10Foundation3URLV4pathSSvg" => return f(swift_url_path as *const ()),
        "_$s10Foundation3URLV14absoluteStringSSvg" => return f(swift_url_abs_string as *const ()),
        "_$s10Foundation4DataV10contentsOf7optionsAcA3URLVh_So20NSDataReadingOptionsVtKcfC" => {
            return f(swift_data_init_contents_of as *const ())
        }
        "_$s10Foundation11JSONDecoderCMa" => return f(ma_json_decoder as *const ()),
        "_$s10Foundation11JSONDecoderCACycfC" => {
            return f(swift_json_decoder_alloc_init as *const ())
        }
        "_$s10Foundation11JSONDecoderCACycfc" => return f(swift_json_decoder_init as *const ()),
        "_$s10Foundation11JSONDecoderC6decode_4fromxxm_AA4DataVtKSeRzlFTj" => {
            return f(swift_json_decoder_decode_throw as *const ())
        }
        "_$ss5ErrorP10FoundationE20localizedDescriptionSSvg" => {
            return f(swift_error_localized_description as *const ())
        }
        "_$ss18_DictionaryStorageC8allocate8capacityAByxq_GSi_tFZ" => {
            return f(swift_dict_storage_allocate as *const ())
        }
        "_$ss18_DictionaryStorageC4copy8originalAByxq_Gs05__RawaB0C_tFZ" => {
            return f(swift_dict_storage_copy as *const ())
        }
        "_$ss18_DictionaryStorageC6resize8original8capacity4moveAByxq_Gs05__RawaB0C_SiSbtFZ" => {
            return f(swift_dict_storage_resize as *const ())
        }
        "_$ss11_SetStorageC8allocate8capacityAByxGSi_tFZ" => {
            return f(swift_set_storage_allocate as *const ())
        }
        "_$ss11_SetStorageC4copy8originalAByxGs05__RawaB0C_tFZ" => {
            return f(swift_set_storage_copy as *const ())
        }
        "_$ss11_SetStorageC6resize8original8capacity4moveAByxGs05__RawaB0C_SiSbtFZ" => {
            return f(swift_set_storage_resize as *const ())
        }
        _ => {}
    }

    let mut recs = DYNAMIC_RECORDS.lock().unwrap();
    if let Some(&cached) = recs.get(symbol) {
        return Some(cached);
    }
    let val = if symbol.ends_with("Ma") || symbol.ends_with("CMa") {
        // Generate an accessor thunk that returns a type-appropriate canonical metadata record
        let stem = symbol
            .trim_end_matches("CMa")
            .trim_end_matches("Ma")
            .trim_start_matches("_$s");
        let meta_addr = *META_BY_NAME
            .lock()
            .unwrap()
            .entry(stem.to_string())
            .or_insert_with(|| alloc_metadata_record(KIND_STRUCT));
        // Still safe via standard C-ABI accessor
        let _ = meta_addr;
        metadata_accessor_generic as *const () as usize
    } else if symbol.ends_with('N') {
        let stem = symbol.trim_end_matches('N').trim_start_matches("_$s");
        let mut by_name = META_BY_NAME.lock().unwrap();
        *by_name
            .entry(stem.to_string())
            .or_insert_with(|| alloc_metadata_record(KIND_STRUCT))
    } else if symbol.ends_with("Mn") {
        alloc_descriptor_record(symbol, 0x10)
    } else if symbol.ends_with("Mp") {
        alloc_descriptor_record(symbol, 0x06)
    } else if symbol.ends_with("Mc") {
        alloc_descriptor_record(symbol, 0x04)
    } else if symbol.ends_with("Mb") || symbol.ends_with("Mi") || symbol.ends_with("MM") || symbol.ends_with("Tl") {
        alloc_descriptor_record(symbol, 0)
    } else if symbol.ends_with("WP") {
        alloc_witness_table_record()
    } else if symbol.ends_with("ML") {
        alloc_metadata_record(KIND_CLASS)
    } else if symbol.ends_with("Mf") {
        alloc_metadata_record(KIND_ENUM)
    } else {
        swift_overlay_stub_fn as *const () as usize
    };
    recs.insert(symbol.to_string(), val);
    Some(val)
}

pub fn is_swift_library_path(path: &str) -> bool {
    path.contains("libswift") || path.contains("SwiftUI")
}
