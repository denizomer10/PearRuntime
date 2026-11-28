//! Clean-room Swift 5 ABI runtime & ObjC interop layer for PearRuntime.
//! Zero crates.io dependencies; registers `_TtCs12_SwiftObject` onto `pear-libobjc`.

pub mod metadata;
pub mod overlays;
pub mod runtime;

use pear_libobjc::abi::ClassT;

/// Initializes Swift runtime support (`_TtCs12_SwiftObject` root class).
pub fn init() {
    runtime::register_swift_object_class();
    runtime::touch_runtime_init();
}

pub fn swift_object_class() -> *const ClassT {
    runtime::swift_object_class()
}

pub fn swift_object_metaclass() -> *const ClassT {
    runtime::swift_object_metaclass()
}

/// Resolves Swift runtime (`_swift_*`, `__swift*`), `_TtCs12_SwiftObject`,
/// value witness tables, or stdlib/overlay mangled (`_$s*`) symbols.
pub fn symbol(library: Option<&str>, name: &str) -> Option<usize> {
    init();
    if let Some(addr) = runtime::runtime_symbol(name) {
        return Some(addr);
    }
    if let Some(addr) = metadata::metadata_symbol(name) {
        return Some(addr);
    }
    if let Some(lib) = library {
        if overlays::is_swift_library_path(lib) {
            if let Some(addr) = overlays::resolve_mangled_symbol(Some(lib), name) {
                return Some(addr);
            }
        }
    } else if let Some(addr) = overlays::resolve_mangled_symbol(None, name) {
        return Some(addr);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pear_libobjc::abi::{ClassRo, ClassT, Id, Imp, Sel};
    use pear_libobjc::object::EMPTY_CACHE;
    use pear_libobjc::runtime as objc_rt;
    use std::ffi::{c_void, CStr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    unsafe fn send0(obj: Id, sel_name: &str) -> Id {
        let s = objc_rt::sel(sel_name);
        let d = pear_libobjc::message::lookup_for_send(obj, s);
        let f: extern "C" fn(Id, Sel) -> Id = std::mem::transmute(d.imp);
        f(d.receiver, s)
    }

    unsafe fn send1_ptr(obj: Id, sel_name: &str, arg: *const c_void) -> bool {
        let s = objc_rt::sel(sel_name);
        let d = pear_libobjc::message::lookup_for_send(obj, s);
        let f: extern "C" fn(Id, Sel, *const c_void) -> bool = std::mem::transmute(d.imp);
        f(d.receiver, s, arg)
    }

    #[test]
    fn swift_object_root_class_and_subclass_realize() {
        init();
        let cls = swift_object_class();
        let meta = swift_object_metaclass();
        assert!(!cls.is_null() && !meta.is_null());
        assert_eq!(
            symbol(Some("/usr/lib/swift/libswiftCore.dylib"), "_OBJC_CLASS_$__TtCs12_SwiftObject"),
            Some(cls as usize)
        );
        assert_eq!(
            symbol(Some("/usr/lib/swift/libswiftCore.dylib"), "_OBJC_METACLASS_$__TtCs12_SwiftObject"),
            Some(meta as usize)
        );

        unsafe {
            let inst = send0(cls as Id, "new");
            assert!(!inst.is_null());
            assert!(send1_ptr(inst, "isKindOfClass:", cls as *const c_void));
            assert_eq!(send0(inst, "class"), cls as Id);

            // Realize a synthetic ObjC subclass whose superclass is _TtCs12_SwiftObject
            let sub_name = c"_TtC4Test10MySwiftBox";
            let mut sub_ro = ClassRo {
                flags: 0,
                instance_start: 16,
                instance_size: 24,
                reserved: 0,
                ivar_layout: std::ptr::null(),
                name: sub_name.as_ptr(),
                base_methods: std::ptr::null(),
                base_protocols: std::ptr::null(),
                ivars: std::ptr::null(),
                weak_ivar_layout: std::ptr::null(),
                base_properties: std::ptr::null(),
            };
            let mut sub_meta_ro = ClassRo {
                flags: 1,
                instance_start: 40,
                instance_size: 40,
                reserved: 0,
                ivar_layout: std::ptr::null(),
                name: sub_name.as_ptr(),
                base_methods: std::ptr::null(),
                base_protocols: std::ptr::null(),
                ivars: std::ptr::null(),
                weak_ivar_layout: std::ptr::null(),
                base_properties: std::ptr::null(),
            };
            let sub_meta = Box::leak(Box::new(ClassT {
                isa: meta,
                superclass: meta,
                cache: &raw const EMPTY_CACHE as *const c_void,
                vtable: std::ptr::null(),
                bits: (&raw mut sub_meta_ro as usize) | pear_libobjc::abi::FAST_IS_SWIFT_STABLE,
            }));
            let sub_cls = Box::leak(Box::new(ClassT {
                isa: sub_meta,
                superclass: cls,
                cache: &raw const EMPTY_CACHE as *const c_void,
                vtable: std::ptr::null(),
                bits: (&raw mut sub_ro as usize) | pear_libobjc::abi::FAST_IS_SWIFT_STABLE,
            }));
            assert!(objc_rt::realize(sub_cls));
            assert!(objc_rt::is_swift_class(sub_cls));
            assert_eq!(
                CStr::from_ptr((*objc_rt::ro(sub_cls)).name).to_str().unwrap(),
                "_TtC4Test10MySwiftBox"
            );
            let sub_inst = send0(sub_cls as *const ClassT as Id, "alloc");
            assert!(send1_ptr(sub_inst, "isKindOfClass:", cls as *const c_void));
            let s_rel = objc_rt::sel("release");
            let d_rel = pear_libobjc::message::lookup_for_send(sub_inst, s_rel);
            let f_rel: extern "C" fn(Id, Sel) = std::mem::transmute(d_rel.imp);
            f_rel(d_rel.receiver, s_rel);
            let d_rel2 = pear_libobjc::message::lookup_for_send(inst, s_rel);
            let f_rel2: extern "C" fn(Id, Sel) = std::mem::transmute(d_rel2.imp);
            f_rel2(d_rel2.receiver, s_rel);
        }
    }

    #[test]
    fn swift_arc_weak_unowned_box_and_once_work() {
        init();
        let obj = runtime::swift_alloc_object(swift_object_class(), 32, 7);
        assert!(!obj.is_null());
        assert!(runtime::swift_is_uniquely_referenced_native(obj));
        assert!(runtime::swift_is_uniquely_referenced_bridge(obj));

        runtime::swift_retain_n(obj, 2);
        assert!(!runtime::swift_is_uniquely_referenced_native(obj));

        let mut weak_slot: Id = std::ptr::null_mut();
        runtime::swift_weak_init(&mut weak_slot, obj);
        let loaded = runtime::swift_weak_load_strong(&mut weak_slot);
        assert_eq!(loaded, obj);
        runtime::swift_release(loaded);

        let mut unowned_slot: Id = std::ptr::null_mut();
        runtime::swift_unknown_object_unowned_init(&mut unowned_slot, obj);
        let u_strong = runtime::swift_unknown_object_unowned_load_strong(&mut unowned_slot);
        assert_eq!(u_strong, obj);
        runtime::swift_release(u_strong);
        runtime::swift_unknown_object_unowned_destroy(&mut unowned_slot);

        runtime::swift_release_n(obj, 2);
        assert!(runtime::swift_is_uniquely_referenced_native(obj));
        runtime::swift_release(obj);
        // Weak reference must now return null cleanly after dealloc
        assert!(runtime::swift_weak_load_strong(&mut weak_slot).is_null());
        runtime::swift_weak_destroy(&mut weak_slot);

        // Box allocation and projection
        let bp = runtime::swift_alloc_box(metadata::anyobject_metadata());
        assert!(!bp.heap_object.is_null() && !bp.buffer.is_null());
        assert_eq!(runtime::swift_project_box(bp.heap_object), bp.buffer);
        runtime::swift_release(bp.heap_object);

        // swift_once
        static HITS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn bump(_ctx: *mut c_void) {
            HITS.fetch_add(1, Ordering::SeqCst);
        }
        let mut pred: usize = 0;
        runtime::swift_once(&mut pred, bump, std::ptr::null_mut());
        runtime::swift_once(&mut pred, bump, std::ptr::null_mut());
        assert_eq!(pred, usize::MAX);
        assert_eq!(HITS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn metadata_vwt_casting_and_arrays_work() {
        init();
        let mut a: u64 = 42;
        let mut b: u64 = 0;
        let i64_ty = overlays::lookup_builtin_type_by_name("Si").unwrap();
        let src = [&raw mut a as *mut c_void; 1];
        let _ = src;
        metadata::swift_array_init_with_copy(
            &raw mut b as *mut c_void,
            &raw mut a as *mut c_void,
            1,
            i64_ty,
        );
        assert_eq!(b, 42);

        let wrapped = metadata::swift_get_objc_class_metadata(swift_object_class());
        assert_eq!(metadata::swift_get_objc_class_from_metadata(wrapped), swift_object_class());

        let meta_of_int = metadata::swift_get_metatype_metadata(i64_ty);
        assert!(!meta_of_int.is_null());
        let fn0 = metadata::swift_get_function_type_metadata0(0, i64_ty);
        assert!(!fn0.is_null());
        let tup = metadata::swift_get_tuple_type_metadata2(0, i64_ty, i64_ty, std::ptr::null(), std::ptr::null());
        assert_eq!(tup.state, 0);
        assert!(!tup.value.is_null());

        let inst = runtime::swift_alloc_object(swift_object_class(), 16, 7);
        assert_eq!(metadata::swift_dynamic_cast_class(inst, swift_object_class()), inst);
        runtime::swift_release(inst);
    }

    #[test]
    fn resolves_all_genshin_non_mangled_swift_symbols_and_overlays() {
        init();
        const ALL_116: &[&str] = &[
            "__swiftEmptyArrayStorage",
            "__swiftEmptyDictionarySingleton",
            "__swiftEmptySetSingleton",
            "__swift_stdlib_operatingSystemVersion",
            "__swift_stdlib_reportUnimplementedInitializer",
            "__swift_stdlib_strtod_clocale",
            "__swift_stdlib_strtof_clocale",
            "_swift_allocBox",
            "_swift_allocError",
            "_swift_allocObject",
            "_swift_allocateGenericClassMetadata",
            "_swift_allocateGenericValueMetadata",
            "_swift_arrayAssignWithTake",
            "_swift_arrayDestroy",
            "_swift_arrayInitWithCopy",
            "_swift_arrayInitWithTakeBackToFront",
            "_swift_arrayInitWithTakeFrontToBack",
            "_swift_beginAccess",
            "_swift_bridgeObjectRelease",
            "_swift_bridgeObjectRelease_n",
            "_swift_bridgeObjectRetain",
            "_swift_bridgeObjectRetain_n",
            "_swift_checkMetadataState",
            "_swift_conformsToProtocol",
            "_swift_deallocClassInstance",
            "_swift_deallocObject",
            "_swift_deallocPartialClassInstance",
            "_swift_deallocUninitializedObject",
            "_swift_deletedMethodError",
            "_swift_dynamicCast",
            "_swift_dynamicCastClass",
            "_swift_dynamicCastMetatype",
            "_swift_dynamicCastObjCClass",
            "_swift_dynamicCastObjCProtocolConditional",
            "_swift_dynamicCastTypeToObjCProtocolConditional",
            "_swift_dynamicCastUnknownClassUnconditional",
            "_swift_endAccess",
            "_swift_errorRelease",
            "_swift_errorRetain",
            "_swift_getAssociatedConformanceWitness",
            "_swift_getAssociatedTypeWitness",
            "_swift_getAtKeyPath",
            "_swift_getDynamicType",
            "_swift_getEnumCaseMultiPayload",
            "_swift_getEnumTagSinglePayloadGeneric",
            "_swift_getErrorValue",
            "_swift_getExistentialTypeMetadata",
            "_swift_getForeignTypeMetadata",
            "_swift_getFunctionTypeMetadata0",
            "_swift_getFunctionTypeMetadata1",
            "_swift_getGenericMetadata",
            "_swift_getInitializedObjCClass",
            "_swift_getKeyPath",
            "_swift_getMetatypeMetadata",
            "_swift_getObjCClassFromMetadata",
            "_swift_getObjCClassMetadata",
            "_swift_getObjectType",
            "_swift_getSingletonMetadata",
            "_swift_getTupleTypeLayout2",
            "_swift_getTupleTypeMetadata",
            "_swift_getTupleTypeMetadata2",
            "_swift_getTupleTypeMetadata3",
            "_swift_getTypeByMangledNameInContext",
            "_swift_getWitnessTable",
            "_swift_initClassMetadata2",
            "_swift_initEnumMetadataMultiPayload",
            "_swift_initEnumMetadataSinglePayload",
            "_swift_initStackObject",
            "_swift_initStaticObject",
            "_swift_initStructMetadata",
            "_swift_isClassType",
            "_swift_isEscapingClosureAtFileLocation",
            "_swift_isUniquelyReferencedNonObjC_nonNull_bridgeObject",
            "_swift_isUniquelyReferenced_nonNull_native",
            "_swift_isaMask",
            "_swift_lookUpClassMethod",
            "_swift_makeBoxUnique",
            "_swift_once",
            "_swift_projectBox",
            "_swift_readAtKeyPath",
            "_swift_release",
            "_swift_release_n",
            "_swift_retain",
            "_swift_retain_n",
            "_swift_setAtReferenceWritableKeyPath",
            "_swift_setDeallocating",
            "_swift_slowAlloc",
            "_swift_slowDealloc",
            "_swift_stdlib_random",
            "_swift_storeEnumTagMultiPayload",
            "_swift_storeEnumTagSinglePayloadGeneric",
            "_swift_unexpectedError",
            "_swift_unknownObjectRelease",
            "_swift_unknownObjectRelease_n",
            "_swift_unknownObjectRetain",
            "_swift_unknownObjectRetain_n",
            "_swift_unknownObjectUnownedDestroy",
            "_swift_unknownObjectUnownedInit",
            "_swift_unknownObjectUnownedLoadStrong",
            "_swift_unknownObjectWeakAssign",
            "_swift_unknownObjectWeakCopyAssign",
            "_swift_unknownObjectWeakCopyInit",
            "_swift_unknownObjectWeakDestroy",
            "_swift_unknownObjectWeakInit",
            "_swift_unknownObjectWeakLoadStrong",
            "_swift_unknownObjectWeakTakeAssign",
            "_swift_unknownObjectWeakTakeInit",
            "_swift_unownedRelease",
            "_swift_unownedRetain",
            "_swift_unownedRetainStrong",
            "_swift_updateClassMetadata2",
            "_swift_weakAssign",
            "_swift_weakDestroy",
            "_swift_weakInit",
            "_swift_weakLoadStrong",
            "_swift_willThrow",
        ];
        assert_eq!(ALL_116.len(), 116);
        for &sym in ALL_116 {
            let res = symbol(Some("/usr/lib/swift/libswiftCore.dylib"), sym);
            assert!(res.is_some() && res.unwrap() != 0, "missing core symbol: {sym}");
        }

        for (lib, sym) in [
            ("/usr/lib/swift/libswiftCore.dylib", "_$sBOWV"),
            ("/usr/lib/swift/libswiftCore.dylib", "_$sSSN"),
            ("/usr/lib/swift/libswiftCore.dylib", "_$sSD4KeysVMn"),
            ("/usr/lib/swift/libswiftFoundation.dylib", "_$s10Foundation10URLRequestVMa"),
            ("/usr/lib/swift/libswiftDispatch.dylib", "_$s8Dispatch0A4TimeV3nowACyFZ"),
            ("/usr/lib/swift/libswiftObjectiveC.dylib", "_$s10ObjectiveC8SelectorVyACSScfC"),
            ("/usr/lib/swift/libswiftCoreGraphics.dylib", "_$s12CoreGraphics7CGFloatVN"),
            ("/usr/lib/swift/libswiftCoreFoundation.dylib", "_$s15CoreFoundation9_CFObjectMp"),
            ("/usr/lib/swift/libswiftDarwin.dylib", "_$s6Darwin5errnos5Int32Vvg"),
            ("/usr/lib/swift/libswiftos.dylib", "_$s2os9OSLogTypeV5debugACvgZ"),
            ("/System/Library/Frameworks/SwiftUI.framework/SwiftUI", "_$s7SwiftUI4TextVMn"),
        ] {
            let res = symbol(Some(lib), sym);
            assert!(res.is_some() && res.unwrap() != 0, "missing overlay symbol: {lib} :: {sym}");
        }
        let _imp_check: Imp = std::ptr::null();
        let _ = _imp_check;
    }

    #[test]
    fn phase5_20_swift_untracked_retain_release_no_recursion() {
        runtime::register_swift_object_class();
        unsafe {
            // 1. Immortal static Swift singleton not in SWIFT_OBJECTS
            let empty_arr = &raw const runtime::EMPTY_ARRAY_STORAGE as Id;
            assert_eq!(pear_libobjc::object::retain(empty_arr), empty_arr);
            pear_libobjc::object::release(empty_arr);
            assert_eq!(runtime::swift_retain(empty_arr), empty_arr);
            runtime::swift_release(empty_arr);

            // 2. Stack / static initialized Swift object
            let mut static_buf = [0usize; 4];
            let s_obj = runtime::swift_init_static_object(
                runtime::swift_object_class(),
                static_buf.as_mut_ptr() as Id,
            );
            assert_eq!(pear_libobjc::object::retain(s_obj), s_obj);
            pear_libobjc::object::release(s_obj);
            assert_eq!(runtime::swift_retain(s_obj), s_obj);
            runtime::swift_release(s_obj);

            // 3. ObjC-allocated _TtCs12_SwiftObject instance
            let objc_alloc = pear_libobjc::object::alloc(runtime::swift_object_class());
            assert!(!objc_alloc.is_null());
            assert_eq!(pear_libobjc::object::retain(objc_alloc), objc_alloc);
            assert_eq!(runtime::swift_retain(objc_alloc), objc_alloc);
            runtime::swift_release(objc_alloc);
            pear_libobjc::object::release(objc_alloc);
        }
    }

    #[test]
    fn phase5_21_swift_dict_set_storage_and_hasher() {
        runtime::register_swift_object_class();
        unsafe {
            // 1. Verify EmptySingletonStorage tail size >= 0x58 bytes (fits header + first bitmap word)
            assert!(
                std::mem::size_of::<runtime::EmptySingletonStorage>() >= 0x58,
                "EmptySingletonStorage too small for empty dict/set bitmap reads"
            );

            // 2. Allocate DictionaryStorage(capacity: 10) -> scale >= 4 (16 buckets), capacity >= 10
            let meta = runtime::swift_object_class() as usize;
            let dict_obj = overlays::swift_dict_storage_allocate_impl(10, meta);
            assert!(!dict_obj.is_null());
            let hdr = &*(dict_obj as *const overlays::SwiftDictStorageHeader);
            assert!(hdr.scale >= 4, "expected scale >= 4, got {}", hdr.scale);
            assert!(hdr.capacity >= 10, "expected capacity >= 10, got {}", hdr.capacity);
            assert!(!hdr.raw_keys.is_null() && (hdr.raw_keys as usize) % 16 == 0);
            assert!(!hdr.raw_values.is_null() && (hdr.raw_values as usize) % 16 == 0);
            assert_ne!(hdr.raw_keys, hdr.raw_values);

            // Seed a bitmap bit and key word, then verify copy() clones them into distinct storage
            let bitmap_ptr = (dict_obj as *mut u8).add(std::mem::size_of::<overlays::SwiftDictStorageHeader>()) as *mut u64;
            assert_eq!(*bitmap_ptr, 0);
            *bitmap_ptr = 1;
            *(hdr.raw_keys as *mut u64) = 0xDEAD_BEEF_CAFE_BABEu64;
            (*(dict_obj as *mut overlays::SwiftDictStorageHeader)).count = 1;

            let dict_copy = overlays::swift_dict_storage_copy_impl(dict_obj, meta);
            assert!(!dict_copy.is_null());
            assert_ne!(dict_copy, dict_obj);
            let copy_hdr = &*(dict_copy as *const overlays::SwiftDictStorageHeader);
            assert_eq!(copy_hdr.count, 1);
            assert_ne!(copy_hdr.raw_keys, hdr.raw_keys);
            assert_eq!(*(copy_hdr.raw_keys as *const u64), 0xDEAD_BEEF_CAFE_BABEu64);
            let copy_bitmap = (dict_copy as *const u8).add(std::mem::size_of::<overlays::SwiftDictStorageHeader>()) as *const u64;
            assert_eq!(*copy_bitmap, 1);

            runtime::swift_release(dict_copy);
            runtime::swift_release(dict_obj);

            // 3. Allocate SetStorage(capacity: 6) -> scale >= 3 (8 buckets), aligned raw_elements
            let set_obj = overlays::swift_set_storage_allocate_impl(6, meta);
            assert!(!set_obj.is_null());
            let set_hdr = &*(set_obj as *const overlays::SwiftSetStorageHeader);
            assert!(set_hdr.scale >= 3);
            assert!(set_hdr.capacity >= 6);
            assert!(!set_hdr.raw_elements.is_null() && (set_hdr.raw_elements as usize) % 16 == 0);
            runtime::swift_release(set_obj);

            // 4. Swift 5 small string encoding ("channel_id" = 10 bytes): w0 = first 8 bytes, w1 = 2 bytes | (0xEA << 56)
            let mk_small = |s: &[u8]| -> (u64, u64) {
                assert!(s.len() <= 15);
                let mut buf = [0u8; 16];
                buf[..s.len()].copy_from_slice(s);
                let mut w0_bytes = [0u8; 8];
                let mut w1_bytes = [0u8; 8];
                w0_bytes.copy_from_slice(&buf[..8]);
                w1_bytes.copy_from_slice(&buf[8..]);
                let w0 = u64::from_le_bytes(w0_bytes);
                let w1 = (u64::from_le_bytes(w1_bytes) & 0x00FF_FFFF_FFFF_FFFF)
                    | 0x2000_0000_0000_0000
                    | (((s.len() as u64) & 0x0F) << 56);
                (w0, w1)
            };
            let (cw0, cw1) = mk_small(b"channel_id");
            let (ow0, ow1) = mk_small(b"other");
            assert!(overlays::swift_string_compare_with_smol_check(cw0, cw1, cw0, cw1, 0));
            assert!(!overlays::swift_string_compare_with_smol_check(cw0, cw1, ow0, ow1, 0));
            assert!(overlays::swift_string_compare_with_smol_check(cw0, cw1, ow0, ow1, 1)); // 'c' < 'o'

            // 5. Hasher seed determinism & seed sensitivity
            let mut h1 = overlays::swift_hasher_init_seed(42);
            overlays::swift_string_hash_into(&raw mut h1, cw0, cw1);
            let fin1 = overlays::swift_hasher_finalize_impl(&raw mut h1);

            let mut h2 = overlays::swift_hasher_init_seed(42);
            overlays::swift_string_hash_into(&raw mut h2, cw0, cw1);
            let fin2 = overlays::swift_hasher_finalize_impl(&raw mut h2);

            let mut h3 = overlays::swift_hasher_init_seed(99);
            overlays::swift_string_hash_into(&raw mut h3, cw0, cw1);
            let fin3 = overlays::swift_hasher_finalize_impl(&raw mut h3);

            assert_eq!(fin1, fin2);
            assert_ne!(fin1, fin3);
        }
    }

    #[test]
    fn phase5_21_any_anyhashable_metadata_cast_and_bridge() {
        runtime::register_swift_object_class();
        pear_foundation::init_foundation();
        unsafe {
            // 1. Verify _$sypN, _$syXlN, _$sytN are FullMetadata pointers whose offset 0 is a VWT ptr
            let any_full = symbol(Some("/usr/lib/swift/libswiftCore.dylib"), "_$sypN").unwrap();
            let anyobj_full = symbol(Some("/usr/lib/swift/libswiftCore.dylib"), "_$syXlN").unwrap();
            let void_full = symbol(Some("/usr/lib/swift/libswiftCore.dylib"), "_$sytN").unwrap();

            let check_full = |addr: usize, expected_size: usize, expected_kind: usize| {
                let vwt = *(addr as *const *const metadata::ValueWitnessTable);
                assert!(!vwt.is_null());
                assert_eq!((*vwt).size, expected_size);
                assert_eq!(*((addr as *const usize).add(1)), expected_kind);
            };
            check_full(any_full, 32, metadata::KIND_EXISTENTIAL);
            check_full(anyobj_full, 8, metadata::KIND_EXISTENTIAL);
            check_full(void_full, 0, metadata::KIND_TUPLE);

            // 2. Verify _$sSSN has 16-byte VWT and _$ss11AnyHashableVN has 40-byte VWT
            let str_meta = symbol(Some("/usr/lib/swift/libswiftCore.dylib"), "_$sSSN").unwrap() as *const c_void;
            let ah_meta = symbol(Some("/usr/lib/swift/libswiftCore.dylib"), "_$ss11AnyHashableVN").unwrap() as *const c_void;
            let any_meta = metadata::any_metadata();
            assert_eq!((*metadata::metadata_vwt(str_meta)).size, 16);
            assert_eq!((*metadata::metadata_vwt(str_meta)).stride, 16);
            assert_eq!((*metadata::metadata_vwt(ah_meta)).size, 40);
            assert_eq!((*metadata::metadata_vwt(ah_meta)).stride, 40);

            // 3. String -> Any & String -> AnyHashable boxing + unboxing via swift_dynamic_cast
            let key_ns = pear_foundation::nsstring_from_rust("channel_id");
            let val_ns = pear_foundation::nsstring_from_rust("https://dispatchosglobal.yuanshen.com/query_region_list");
            let key_pair = overlays::swift_string_uncond_bridge_from_objc(key_ns);
            let val_pair = overlays::swift_string_uncond_bridge_from_objc(val_ns);

            // Verify String bridging round-trip for both small (<=15) and large (>15) strings
            let key_back = overlays::swift_string_bridge_to_objc(key_pair.w0, key_pair.w1);
            let val_back = overlays::swift_string_bridge_to_objc(val_pair.w0, val_pair.w1);
            assert_eq!(pear_foundation::rust_str_from_nsstring(key_back).as_deref(), Some("channel_id"));
            assert_eq!(
                pear_foundation::rust_str_from_nsstring(val_back).as_deref(),
                Some("https://dispatchosglobal.yuanshen.com/query_region_list")
            );

            let mut src_key = key_pair;
            let mut boxed_any = [0usize; 4];
            let mut boxed_ah = overlays::SwiftAnyHashable::default();
            assert!(metadata::swift_dynamic_cast(
                boxed_any.as_mut_ptr() as *mut c_void,
                (&raw mut src_key) as *mut c_void,
                str_meta,
                any_meta,
                0,
            ));
            assert_eq!(boxed_any[3], str_meta as usize);
            assert!(metadata::swift_dynamic_cast(
                (&raw mut boxed_ah) as *mut c_void,
                (&raw mut src_key) as *mut c_void,
                str_meta,
                ah_meta,
                0,
            ));
            assert_eq!(boxed_ah.words[3], str_meta as usize);

            let mut unboxed = overlays::SwiftStringPair::default();
            assert!(metadata::swift_dynamic_cast(
                (&raw mut unboxed) as *mut c_void,
                boxed_any.as_mut_ptr() as *mut c_void,
                any_meta,
                str_meta,
                0,
            ));
            let unboxed_back = overlays::swift_string_bridge_to_objc(unboxed.w0, unboxed.w1);
            assert_eq!(pear_foundation::rust_str_from_nsstring(unboxed_back).as_deref(), Some("channel_id"));

            // 4. AnyHashable hashing & equality
            let mut src_val = val_pair;
            let ah_key_init = overlays::swift_anyhashable_init(
                (&raw mut src_key) as *mut c_void,
                str_meta,
                std::ptr::null(),
            );
            let ah_other = overlays::swift_anyhashable_init(
                (&raw mut src_val) as *mut c_void,
                str_meta,
                std::ptr::null(),
            );
            assert!(overlays::swift_anyhashable_eq(&raw const boxed_ah, &raw const ah_key_init));
            assert!(!overlays::swift_anyhashable_eq(&raw const boxed_ah, &raw const ah_other));
            assert_eq!(
                overlays::swift_anyhashable_raw_hash_impl(77, &raw const boxed_ah),
                overlays::swift_anyhashable_raw_hash_impl(77, &raw const ah_key_init)
            );

            // 5. Dictionary<AnyHashable, Any> -> NSDictionary bridging
            let meta = runtime::swift_object_class() as usize;
            let dict_storage = overlays::swift_dict_storage_allocate_impl(4, meta);
            assert!(!dict_storage.is_null());
            let hdr = &mut *(dict_storage as *mut overlays::SwiftDictStorageHeader);
            let bitmap = (dict_storage as *mut u8).add(std::mem::size_of::<overlays::SwiftDictStorageHeader>()) as *mut u64;
            let mut val_any = [0usize; 4];
            assert!(metadata::swift_dynamic_cast(
                val_any.as_mut_ptr() as *mut c_void,
                (&raw mut src_val) as *mut c_void,
                str_meta,
                any_meta,
                0,
            ));
            *bitmap = 1 << 2;
            hdr.count = 1;
            let k_slot = (hdr.raw_keys as *mut u8).add(2 * 40) as *mut overlays::SwiftAnyHashable;
            let v_slot = (hdr.raw_values as *mut u8).add(2 * 32) as *mut [usize; 4];
            *k_slot = ah_key_init;
            *v_slot = val_any;

            let nsdict = overlays::swift_dict_bridge_to_objc(dict_storage, ah_meta, any_meta, std::ptr::null());
            assert!(!nsdict.is_null());
            let looked_up = pear_foundation::nsdict_lookup_str(nsdict, "channel_id");
            assert!(looked_up.is_some());
            assert_eq!(
                pear_foundation::rust_str_from_nsstring(looked_up.unwrap()).as_deref(),
                Some("https://dispatchosglobal.yuanshen.com/query_region_list")
            );
            runtime::swift_release(dict_storage);
        }
    }

    #[test]
    fn phase5_21_url_data_json_decoder_and_error_overlays() {
        runtime::register_swift_object_class();
        pear_foundation::init_foundation();
        unsafe {
            // 1. Swift URL init + path round-trip + VWT release
            let ns_path = pear_foundation::nsstring_from_rust("/tmp/pear_config.json");
            let pair = overlays::swift_string_uncond_bridge_from_objc(ns_path);
            let mut url_out: Id = std::ptr::null_mut();
            overlays::swift_url_init_file_path_impl(pair.w0, pair.w1, &raw mut url_out);
            assert!(!url_out.is_null());
            let back = overlays::swift_url_path_impl(&raw const url_out);
            let back_ns = overlays::swift_string_bridge_to_objc(back.w0, back.w1);
            assert_eq!(
                pear_foundation::rust_str_from_nsstring(back_ns).as_deref(),
                Some("/tmp/pear_config.json")
            );
            runtime::swift_release(url_out);

            // 2. Swift Data(contentsOf:options:) returns valid empty representation (top 2 bits == 0)
            let d = overlays::swift_data_init_contents_of(&raw const url_out, 0);
            assert_eq!(d.w0, 0);
            assert_eq!(d.w1, 0);

            // 3. JSONDecoder class metadata (+0x30 instance_size, +0x34 instance_align_mask) & alloc
            let resp = overlays::ma_json_decoder(0);
            assert!(!resp.value.is_null());
            let inst_size = *((resp.value as *const u8).add(0x30) as *const u32);
            let inst_align = *((resp.value as *const u8).add(0x34) as *const u16);
            assert_eq!(inst_size, 64);
            assert_eq!(inst_align, 7);
            let dec = overlays::swift_json_decoder_alloc_init();
            assert!(!dec.is_null());
            runtime::swift_release(dec);

            // 4. Swift Error box + getErrorValue + localizedDescription + errorRelease
            let err = overlays::swift_make_unsupported_error();
            assert!(!err.is_null());
            let mut scratch: *mut c_void = std::ptr::null_mut();
            let mut out = runtime::ErrorValueOut {
                value: std::ptr::null(),
                ty: std::ptr::null(),
                witness: std::ptr::null(),
            };
            runtime::swift_get_error_value(err, &raw mut scratch, &raw mut out);
            assert!(!out.ty.is_null());
            let desc = overlays::swift_error_localized_description();
            let desc_ns = overlays::swift_string_bridge_to_objc(desc.w0, desc.w1);
            assert_eq!(
                pear_foundation::rust_str_from_nsstring(desc_ns).as_deref(),
                Some("PearSwiftError")
            );
            runtime::swift_error_release(err);
        }
    }
}
