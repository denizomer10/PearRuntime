//! Clean-room hardware rasterization backend on Vulkan.
//!
//! The Metal layer still derives screen-space triangles on the CPU (vertex
//! fetch + transform heuristics, see `objc_metal::rasterize_draw`), but the
//! per-pixel work — rasterization, nearest/repeat texture sampling, vertex
//! colour modulation and source-over blending — runs on the GPU. Draws are
//! batched per render encoder and executed as one Vulkan render pass when the
//! encoder ends; the result is copied back into the Metal texture's CPU
//! backing store so blits, `getBytes` and presentation keep working.
//!
//! Source textures stay resident on the GPU and are only re-uploaded when the
//! CPU copy's version changes.

use crate::objc_metal::TexPixels;
use crate::spirv::SpirvBuilder;
use crate::vk::VkContext;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::sync::{Arc, Mutex, OnceLock, Weak};

// ---------------------------------------------------------------------------
// Vulkan constants and structures (only what this renderer needs).
// ---------------------------------------------------------------------------

const VK_SUCCESS: i32 = 0;

const ST_SUBMIT_INFO: u32 = 4;
const ST_MEMORY_ALLOCATE_INFO: u32 = 5;
const ST_FENCE_CREATE_INFO: u32 = 8;
const ST_BUFFER_CREATE_INFO: u32 = 12;
const ST_IMAGE_CREATE_INFO: u32 = 14;
const ST_IMAGE_VIEW_CREATE_INFO: u32 = 15;
const ST_SHADER_MODULE_CREATE_INFO: u32 = 16;
const ST_PIPELINE_SHADER_STAGE: u32 = 18;
const ST_PIPELINE_VERTEX_INPUT: u32 = 19;
const ST_PIPELINE_INPUT_ASSEMBLY: u32 = 20;
const ST_PIPELINE_VIEWPORT: u32 = 22;
const ST_PIPELINE_RASTERIZATION: u32 = 23;
const ST_PIPELINE_MULTISAMPLE: u32 = 24;
const ST_PIPELINE_COLOR_BLEND: u32 = 26;
const ST_PIPELINE_DYNAMIC: u32 = 27;
const ST_GRAPHICS_PIPELINE: u32 = 28;
const ST_PIPELINE_LAYOUT: u32 = 30;
const ST_SAMPLER: u32 = 31;
const ST_DESCRIPTOR_SET_LAYOUT: u32 = 32;
const ST_DESCRIPTOR_POOL: u32 = 33;
const ST_DESCRIPTOR_SET_ALLOCATE: u32 = 34;
const ST_WRITE_DESCRIPTOR_SET: u32 = 35;
const ST_FRAMEBUFFER: u32 = 37;
const ST_RENDER_PASS: u32 = 38;
const ST_COMMAND_POOL: u32 = 39;
const ST_COMMAND_BUFFER_ALLOCATE: u32 = 40;
const ST_COMMAND_BUFFER_BEGIN: u32 = 42;
const ST_RENDER_PASS_BEGIN: u32 = 43;
const ST_IMAGE_MEMORY_BARRIER: u32 = 45;
const ST_MEMORY_BARRIER: u32 = 46;

const FMT_R8_UNORM: u32 = 9;
const FMT_R8G8B8A8_UNORM: u32 = 37;
const FMT_B8G8R8A8_UNORM: u32 = 44;
const FMT_R32G32_SFLOAT: u32 = 103;
const FMT_R32G32B32A32_SFLOAT: u32 = 109;

const IMG_USAGE_TRANSFER_SRC: u32 = 0x1;
const IMG_USAGE_TRANSFER_DST: u32 = 0x2;
const IMG_USAGE_SAMPLED: u32 = 0x4;
const IMG_USAGE_COLOR_ATTACHMENT: u32 = 0x10;

const BUF_USAGE_TRANSFER_SRC: u32 = 0x1;
const BUF_USAGE_TRANSFER_DST: u32 = 0x2;
const BUF_USAGE_VERTEX: u32 = 0x80;

const LAYOUT_UNDEFINED: u32 = 0;
const LAYOUT_COLOR_ATTACHMENT: u32 = 2;
const LAYOUT_SHADER_READ_ONLY: u32 = 5;
const LAYOUT_TRANSFER_SRC: u32 = 6;
const LAYOUT_TRANSFER_DST: u32 = 7;

const ACCESS_SHADER_READ: u32 = 0x20;
const ACCESS_COLOR_ATTACHMENT_READ: u32 = 0x80;
const ACCESS_COLOR_ATTACHMENT_WRITE: u32 = 0x100;
const ACCESS_TRANSFER_READ: u32 = 0x800;
const ACCESS_TRANSFER_WRITE: u32 = 0x1000;
const ACCESS_HOST_READ: u32 = 0x2000;

const STAGE_TOP_OF_PIPE: u32 = 0x1;
const STAGE_FRAGMENT_SHADER: u32 = 0x80;
const STAGE_COLOR_ATTACHMENT_OUTPUT: u32 = 0x400;
const STAGE_TRANSFER: u32 = 0x1000;
const STAGE_HOST: u32 = 0x4000;

const MEM_DEVICE_LOCAL: u32 = 0x1;
const MEM_HOST_VISIBLE: u32 = 0x2;
const MEM_HOST_COHERENT: u32 = 0x4;

const ASPECT_COLOR: u32 = 0x1;
const SHADER_STAGE_VERTEX: u32 = 0x1;
const SHADER_STAGE_FRAGMENT: u32 = 0x10;
const DESCRIPTOR_COMBINED_IMAGE_SAMPLER: u32 = 1;
const QUEUE_FAMILY_IGNORED: u32 = u32::MAX;

/// Bytes per batched vertex: NDC position (2 f32), UV (2 f32), RGBA (4 f32).
const VERTEX_BYTES: usize = 32;

type Handle = u64;
type Dev = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent3D {
    width: u32,
    height: u32,
    depth: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Offset3D {
    x: i32,
    y: i32,
    z: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SubresourceRange {
    aspect_mask: u32,
    base_mip_level: u32,
    level_count: u32,
    base_array_layer: u32,
    layer_count: u32,
}

const COLOR_RANGE: SubresourceRange = SubresourceRange {
    aspect_mask: ASPECT_COLOR,
    base_mip_level: 0,
    level_count: 1,
    base_array_layer: 0,
    layer_count: 1,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct SubresourceLayers {
    aspect_mask: u32,
    mip_level: u32,
    base_array_layer: u32,
    layer_count: u32,
}

const COLOR_LAYERS: SubresourceLayers =
    SubresourceLayers { aspect_mask: ASPECT_COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };

#[repr(C)]
struct ImageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    image_type: u32,
    format: u32,
    extent: Extent3D,
    mip_levels: u32,
    array_layers: u32,
    samples: u32,
    tiling: u32,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
    initial_layout: u32,
}

#[repr(C)]
#[derive(Default)]
struct MemoryRequirements {
    size: u64,
    alignment: u64,
    memory_type_bits: u32,
}

#[repr(C)]
struct MemoryAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    allocation_size: u64,
    memory_type_index: u32,
}

#[repr(C)]
struct ComponentMapping {
    r: u32,
    g: u32,
    b: u32,
    a: u32,
}

#[repr(C)]
struct ImageViewCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    image: Handle,
    view_type: u32,
    format: u32,
    components: ComponentMapping,
    subresource_range: SubresourceRange,
}

#[repr(C)]
struct SamplerCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    mag_filter: u32,
    min_filter: u32,
    mipmap_mode: u32,
    address_mode_u: u32,
    address_mode_v: u32,
    address_mode_w: u32,
    mip_lod_bias: f32,
    anisotropy_enable: u32,
    max_anisotropy: f32,
    compare_enable: u32,
    compare_op: u32,
    min_lod: f32,
    max_lod: f32,
    border_color: u32,
    unnormalized_coordinates: u32,
}

#[repr(C)]
struct BufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    size: u64,
    usage: u32,
    sharing_mode: u32,
    queue_family_index_count: u32,
    p_queue_family_indices: *const u32,
}

#[repr(C)]
struct AttachmentDescription {
    flags: u32,
    format: u32,
    samples: u32,
    load_op: u32,
    store_op: u32,
    stencil_load_op: u32,
    stencil_store_op: u32,
    initial_layout: u32,
    final_layout: u32,
}

#[repr(C)]
struct AttachmentReference {
    attachment: u32,
    layout: u32,
}

#[repr(C)]
struct SubpassDescription {
    flags: u32,
    pipeline_bind_point: u32,
    input_attachment_count: u32,
    p_input_attachments: *const AttachmentReference,
    color_attachment_count: u32,
    p_color_attachments: *const AttachmentReference,
    p_resolve_attachments: *const AttachmentReference,
    p_depth_stencil_attachment: *const AttachmentReference,
    preserve_attachment_count: u32,
    p_preserve_attachments: *const u32,
}

#[repr(C)]
struct SubpassDependency {
    src_subpass: u32,
    dst_subpass: u32,
    src_stage_mask: u32,
    dst_stage_mask: u32,
    src_access_mask: u32,
    dst_access_mask: u32,
    dependency_flags: u32,
}

#[repr(C)]
struct RenderPassCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    attachment_count: u32,
    p_attachments: *const AttachmentDescription,
    subpass_count: u32,
    p_subpasses: *const SubpassDescription,
    dependency_count: u32,
    p_dependencies: *const c_void,
}

#[repr(C)]
struct FramebufferCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    render_pass: Handle,
    attachment_count: u32,
    p_attachments: *const Handle,
    width: u32,
    height: u32,
    layers: u32,
}

#[repr(C)]
struct DescriptorSetLayoutBinding {
    binding: u32,
    descriptor_type: u32,
    descriptor_count: u32,
    stage_flags: u32,
    p_immutable_samplers: *const Handle,
}

#[repr(C)]
struct DescriptorSetLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    binding_count: u32,
    p_bindings: *const DescriptorSetLayoutBinding,
}

#[repr(C)]
struct PipelineLayoutCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    set_layout_count: u32,
    p_set_layouts: *const Handle,
    push_constant_range_count: u32,
    p_push_constant_ranges: *const c_void,
}

#[repr(C)]
struct DescriptorPoolSize {
    ty: u32,
    descriptor_count: u32,
}

#[repr(C)]
struct DescriptorPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    max_sets: u32,
    pool_size_count: u32,
    p_pool_sizes: *const DescriptorPoolSize,
}

#[repr(C)]
struct DescriptorSetAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    descriptor_pool: Handle,
    descriptor_set_count: u32,
    p_set_layouts: *const Handle,
}

#[repr(C)]
struct DescriptorImageInfo {
    sampler: Handle,
    image_view: Handle,
    image_layout: u32,
}

#[repr(C)]
struct WriteDescriptorSet {
    s_type: u32,
    p_next: *const c_void,
    dst_set: Handle,
    dst_binding: u32,
    dst_array_element: u32,
    descriptor_count: u32,
    descriptor_type: u32,
    p_image_info: *const DescriptorImageInfo,
    p_buffer_info: *const c_void,
    p_texel_buffer_view: *const Handle,
}

#[repr(C)]
struct ShaderModuleCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    code_size: usize,
    p_code: *const u32,
}

#[repr(C)]
struct PipelineShaderStageCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage: u32,
    module: Handle,
    p_name: *const c_char,
    p_specialization_info: *const c_void,
}

#[repr(C)]
struct VertexInputBindingDescription {
    binding: u32,
    stride: u32,
    input_rate: u32,
}

#[repr(C)]
struct VertexInputAttributeDescription {
    location: u32,
    binding: u32,
    format: u32,
    offset: u32,
}

#[repr(C)]
struct PipelineVertexInputStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    vertex_binding_description_count: u32,
    p_vertex_binding_descriptions: *const VertexInputBindingDescription,
    vertex_attribute_description_count: u32,
    p_vertex_attribute_descriptions: *const VertexInputAttributeDescription,
}

#[repr(C)]
struct PipelineInputAssemblyStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    topology: u32,
    primitive_restart_enable: u32,
}

#[repr(C)]
struct PipelineViewportStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    viewport_count: u32,
    p_viewports: *const Viewport,
    scissor_count: u32,
    p_scissors: *const Rect2D,
}

#[repr(C)]
struct PipelineRasterizationStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    depth_clamp_enable: u32,
    rasterizer_discard_enable: u32,
    polygon_mode: u32,
    cull_mode: u32,
    front_face: u32,
    depth_bias_enable: u32,
    depth_bias_constant_factor: f32,
    depth_bias_clamp: f32,
    depth_bias_slope_factor: f32,
    line_width: f32,
}

#[repr(C)]
struct PipelineMultisampleStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    rasterization_samples: u32,
    sample_shading_enable: u32,
    min_sample_shading: f32,
    p_sample_mask: *const u32,
    alpha_to_coverage_enable: u32,
    alpha_to_one_enable: u32,
}

#[repr(C)]
struct PipelineColorBlendAttachmentState {
    blend_enable: u32,
    src_color_blend_factor: u32,
    dst_color_blend_factor: u32,
    color_blend_op: u32,
    src_alpha_blend_factor: u32,
    dst_alpha_blend_factor: u32,
    alpha_blend_op: u32,
    color_write_mask: u32,
}

#[repr(C)]
struct PipelineColorBlendStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    logic_op_enable: u32,
    logic_op: u32,
    attachment_count: u32,
    p_attachments: *const PipelineColorBlendAttachmentState,
    blend_constants: [f32; 4],
}

#[repr(C)]
struct PipelineDynamicStateCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    dynamic_state_count: u32,
    p_dynamic_states: *const u32,
}

#[repr(C)]
struct GraphicsPipelineCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    stage_count: u32,
    p_stages: *const PipelineShaderStageCreateInfo,
    p_vertex_input_state: *const PipelineVertexInputStateCreateInfo,
    p_input_assembly_state: *const PipelineInputAssemblyStateCreateInfo,
    p_tessellation_state: *const c_void,
    p_viewport_state: *const PipelineViewportStateCreateInfo,
    p_rasterization_state: *const PipelineRasterizationStateCreateInfo,
    p_multisample_state: *const PipelineMultisampleStateCreateInfo,
    p_depth_stencil_state: *const c_void,
    p_color_blend_state: *const PipelineColorBlendStateCreateInfo,
    p_dynamic_state: *const PipelineDynamicStateCreateInfo,
    layout: Handle,
    render_pass: Handle,
    subpass: u32,
    base_pipeline_handle: Handle,
    base_pipeline_index: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Viewport {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    min_depth: f32,
    max_depth: f32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect2D {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[repr(C)]
struct RenderPassBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    render_pass: Handle,
    framebuffer: Handle,
    render_area: Rect2D,
    clear_value_count: u32,
    p_clear_values: *const c_void,
}

#[repr(C)]
struct ImageMemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
    old_layout: u32,
    new_layout: u32,
    src_queue_family_index: u32,
    dst_queue_family_index: u32,
    image: Handle,
    subresource_range: SubresourceRange,
}

#[repr(C)]
struct MemoryBarrier {
    s_type: u32,
    p_next: *const c_void,
    src_access_mask: u32,
    dst_access_mask: u32,
}

#[repr(C)]
struct BufferImageCopy {
    buffer_offset: u64,
    buffer_row_length: u32,
    buffer_image_height: u32,
    image_subresource: SubresourceLayers,
    image_offset: Offset3D,
    image_extent: Extent3D,
}

#[repr(C)]
struct CommandPoolCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    queue_family_index: u32,
}

#[repr(C)]
struct CommandBufferAllocateInfo {
    s_type: u32,
    p_next: *const c_void,
    command_pool: Handle,
    level: u32,
    command_buffer_count: u32,
}

#[repr(C)]
struct CommandBufferBeginInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_inheritance_info: *const c_void,
}

#[repr(C)]
struct FenceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
}

#[repr(C)]
struct SubmitInfo {
    s_type: u32,
    p_next: *const c_void,
    wait_semaphore_count: u32,
    p_wait_semaphores: *const Handle,
    p_wait_dst_stage_mask: *const u32,
    command_buffer_count: u32,
    p_command_buffers: *const *mut c_void,
    signal_semaphore_count: u32,
    p_signal_semaphores: *const Handle,
}

type Alloc = *const c_void;

/// Device-level entry points, loaded once through `vkGetDeviceProcAddr`.
struct Fns {
    create_image: unsafe extern "C" fn(Dev, *const ImageCreateInfo, Alloc, *mut Handle) -> i32,
    destroy_image: unsafe extern "C" fn(Dev, Handle, Alloc),
    image_mem_reqs: unsafe extern "C" fn(Dev, Handle, *mut MemoryRequirements),
    bind_image_memory: unsafe extern "C" fn(Dev, Handle, Handle, u64) -> i32,
    create_image_view: unsafe extern "C" fn(Dev, *const ImageViewCreateInfo, Alloc, *mut Handle) -> i32,
    destroy_image_view: unsafe extern "C" fn(Dev, Handle, Alloc),
    create_sampler: unsafe extern "C" fn(Dev, *const SamplerCreateInfo, Alloc, *mut Handle) -> i32,
    create_buffer: unsafe extern "C" fn(Dev, *const BufferCreateInfo, Alloc, *mut Handle) -> i32,
    destroy_buffer: unsafe extern "C" fn(Dev, Handle, Alloc),
    buffer_mem_reqs: unsafe extern "C" fn(Dev, Handle, *mut MemoryRequirements),
    bind_buffer_memory: unsafe extern "C" fn(Dev, Handle, Handle, u64) -> i32,
    alloc_memory: unsafe extern "C" fn(Dev, *const MemoryAllocateInfo, Alloc, *mut Handle) -> i32,
    free_memory: unsafe extern "C" fn(Dev, Handle, Alloc),
    map_memory: unsafe extern "C" fn(Dev, Handle, u64, u64, u32, *mut *mut c_void) -> i32,
    create_render_pass: unsafe extern "C" fn(Dev, *const RenderPassCreateInfo, Alloc, *mut Handle) -> i32,
    create_framebuffer: unsafe extern "C" fn(Dev, *const FramebufferCreateInfo, Alloc, *mut Handle) -> i32,
    destroy_framebuffer: unsafe extern "C" fn(Dev, Handle, Alloc),
    create_dsl: unsafe extern "C" fn(Dev, *const DescriptorSetLayoutCreateInfo, Alloc, *mut Handle) -> i32,
    create_pipeline_layout: unsafe extern "C" fn(Dev, *const PipelineLayoutCreateInfo, Alloc, *mut Handle) -> i32,
    create_descriptor_pool: unsafe extern "C" fn(Dev, *const DescriptorPoolCreateInfo, Alloc, *mut Handle) -> i32,
    alloc_descriptor_sets: unsafe extern "C" fn(Dev, *const DescriptorSetAllocateInfo, *mut Handle) -> i32,
    update_descriptor_sets: unsafe extern "C" fn(Dev, u32, *const WriteDescriptorSet, u32, *const c_void),
    create_shader_module: unsafe extern "C" fn(Dev, *const ShaderModuleCreateInfo, Alloc, *mut Handle) -> i32,
    create_graphics_pipelines:
        unsafe extern "C" fn(Dev, Handle, u32, *const GraphicsPipelineCreateInfo, Alloc, *mut Handle) -> i32,
    create_command_pool: unsafe extern "C" fn(Dev, *const CommandPoolCreateInfo, Alloc, *mut Handle) -> i32,
    alloc_command_buffers: unsafe extern "C" fn(Dev, *const CommandBufferAllocateInfo, *mut *mut c_void) -> i32,
    begin_command_buffer: unsafe extern "C" fn(*mut c_void, *const CommandBufferBeginInfo) -> i32,
    end_command_buffer: unsafe extern "C" fn(*mut c_void) -> i32,
    reset_command_buffer: unsafe extern "C" fn(*mut c_void, u32) -> i32,
    create_fence: unsafe extern "C" fn(Dev, *const FenceCreateInfo, Alloc, *mut Handle) -> i32,
    wait_for_fences: unsafe extern "C" fn(Dev, u32, *const Handle, u32, u64) -> i32,
    reset_fences: unsafe extern "C" fn(Dev, u32, *const Handle) -> i32,
    queue_submit: unsafe extern "C" fn(*mut c_void, u32, *const SubmitInfo, Handle) -> i32,
    cmd_pipeline_barrier: unsafe extern "C" fn(
        *mut c_void,
        u32,
        u32,
        u32,
        u32,
        *const c_void,
        u32,
        *const c_void,
        u32,
        *const ImageMemoryBarrier,
    ),
    cmd_copy_buffer_to_image: unsafe extern "C" fn(*mut c_void, Handle, Handle, u32, u32, *const BufferImageCopy),
    cmd_copy_image_to_buffer: unsafe extern "C" fn(*mut c_void, Handle, u32, Handle, u32, *const BufferImageCopy),
    cmd_begin_render_pass: unsafe extern "C" fn(*mut c_void, *const RenderPassBeginInfo, u32),
    cmd_end_render_pass: unsafe extern "C" fn(*mut c_void),
    cmd_bind_pipeline: unsafe extern "C" fn(*mut c_void, u32, Handle),
    cmd_bind_descriptor_sets:
        unsafe extern "C" fn(*mut c_void, u32, Handle, u32, u32, *const Handle, u32, *const u32),
    cmd_bind_vertex_buffers: unsafe extern "C" fn(*mut c_void, u32, u32, *const Handle, *const u64),
    cmd_set_viewport: unsafe extern "C" fn(*mut c_void, u32, u32, *const Viewport),
    cmd_set_scissor: unsafe extern "C" fn(*mut c_void, u32, u32, *const Rect2D),
    cmd_draw: unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32),
    cmd_draw_indexed: unsafe extern "C" fn(*mut c_void, u32, u32, u32, i32, u32),
    cmd_bind_index_buffer: unsafe extern "C" fn(*mut c_void, Handle, u64, u32),
    cmd_set_stencil_reference: unsafe extern "C" fn(*mut c_void, u32, u32),
    cmd_clear_depth_stencil_image: unsafe extern "C" fn(*mut c_void, Handle, u32, *const [u32; 2], u32, *const SubresourceRange),
    reset_descriptor_pool: unsafe extern "C" fn(Dev, Handle, u32) -> i32,
}

impl Fns {
    fn load(ctx: &VkContext) -> Option<Self> {
        macro_rules! f {
            ($name:literal) => {{
                let p = ctx.device_proc(unsafe { CStr::from_bytes_with_nul_unchecked(concat!($name, "\0").as_bytes()) });
                if p.is_null() {
                    gpu_log(&format!("missing Vulkan entry point {}", $name));
                    return None;
                }
                unsafe { std::mem::transmute::<*mut c_void, _>(p) }
            }};
        }
        Some(Self {
            create_image: f!("vkCreateImage"),
            destroy_image: f!("vkDestroyImage"),
            image_mem_reqs: f!("vkGetImageMemoryRequirements"),
            bind_image_memory: f!("vkBindImageMemory"),
            create_image_view: f!("vkCreateImageView"),
            destroy_image_view: f!("vkDestroyImageView"),
            create_sampler: f!("vkCreateSampler"),
            create_buffer: f!("vkCreateBuffer"),
            destroy_buffer: f!("vkDestroyBuffer"),
            buffer_mem_reqs: f!("vkGetBufferMemoryRequirements"),
            bind_buffer_memory: f!("vkBindBufferMemory"),
            alloc_memory: f!("vkAllocateMemory"),
            free_memory: f!("vkFreeMemory"),
            map_memory: f!("vkMapMemory"),
            create_render_pass: f!("vkCreateRenderPass"),
            create_framebuffer: f!("vkCreateFramebuffer"),
            destroy_framebuffer: f!("vkDestroyFramebuffer"),
            create_dsl: f!("vkCreateDescriptorSetLayout"),
            create_pipeline_layout: f!("vkCreatePipelineLayout"),
            create_descriptor_pool: f!("vkCreateDescriptorPool"),
            alloc_descriptor_sets: f!("vkAllocateDescriptorSets"),
            update_descriptor_sets: f!("vkUpdateDescriptorSets"),
            create_shader_module: f!("vkCreateShaderModule"),
            create_graphics_pipelines: f!("vkCreateGraphicsPipelines"),
            create_command_pool: f!("vkCreateCommandPool"),
            alloc_command_buffers: f!("vkAllocateCommandBuffers"),
            begin_command_buffer: f!("vkBeginCommandBuffer"),
            end_command_buffer: f!("vkEndCommandBuffer"),
            reset_command_buffer: f!("vkResetCommandBuffer"),
            create_fence: f!("vkCreateFence"),
            wait_for_fences: f!("vkWaitForFences"),
            reset_fences: f!("vkResetFences"),
            queue_submit: f!("vkQueueSubmit"),
            cmd_pipeline_barrier: f!("vkCmdPipelineBarrier"),
            cmd_copy_buffer_to_image: f!("vkCmdCopyBufferToImage"),
            cmd_copy_image_to_buffer: f!("vkCmdCopyImageToBuffer"),
            cmd_begin_render_pass: f!("vkCmdBeginRenderPass"),
            cmd_end_render_pass: f!("vkCmdEndRenderPass"),
            cmd_bind_pipeline: f!("vkCmdBindPipeline"),
            cmd_bind_descriptor_sets: f!("vkCmdBindDescriptorSets"),
            cmd_bind_vertex_buffers: f!("vkCmdBindVertexBuffers"),
            cmd_set_viewport: f!("vkCmdSetViewport"),
            cmd_set_scissor: f!("vkCmdSetScissor"),
            cmd_draw: f!("vkCmdDraw"),
            cmd_draw_indexed: f!("vkCmdDrawIndexed"),
            cmd_bind_index_buffer: f!("vkCmdBindIndexBuffer"),
            cmd_set_stencil_reference: f!("vkCmdSetStencilReference"),
            cmd_clear_depth_stencil_image: f!("vkCmdClearDepthStencilImage"),
            reset_descriptor_pool: f!("vkResetDescriptorPool"),
        })
    }
}

fn gpu_log(msg: &str) {
    eprintln!("[PearRuntime][gpu] {msg}");
}

fn gpu_trace() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| std::env::var("PEAR_GPU_TRACE").map(|v| v != "0").unwrap_or(false))
}

// ---------------------------------------------------------------------------
// SPIR-V for the fixed rasterization shaders.
// ---------------------------------------------------------------------------

mod op {
    pub const EXT_INST_IMPORT: u16 = 11;
    pub const MEMORY_MODEL: u16 = 14;
    pub const ENTRY_POINT: u16 = 15;
    pub const EXECUTION_MODE: u16 = 16;
    pub const CAPABILITY: u16 = 17;
    pub const TYPE_VOID: u16 = 19;
    pub const TYPE_FLOAT: u16 = 22;
    pub const TYPE_VECTOR: u16 = 23;
    pub const TYPE_IMAGE: u16 = 25;
    pub const TYPE_SAMPLED_IMAGE: u16 = 27;
    pub const TYPE_POINTER: u16 = 32;
    pub const TYPE_FUNCTION: u16 = 33;
    pub const CONSTANT: u16 = 43;
    pub const FUNCTION: u16 = 54;
    pub const FUNCTION_END: u16 = 56;
    pub const VARIABLE: u16 = 59;
    pub const LOAD: u16 = 61;
    pub const STORE: u16 = 62;
    pub const DECORATE: u16 = 71;
    pub const COMPOSITE_CONSTRUCT: u16 = 80;
    pub const COMPOSITE_EXTRACT: u16 = 81;
    pub const IMAGE_SAMPLE_IMPLICIT_LOD: u16 = 87;
    pub const FMUL: u16 = 133;
    pub const LABEL: u16 = 248;
    pub const RETURN: u16 = 253;
}

const DECORATION_BUILTIN: u32 = 11;
const DECORATION_LOCATION: u32 = 30;
const DECORATION_BINDING: u32 = 33;
const DECORATION_DESCRIPTOR_SET: u32 = 34;
const BUILTIN_POSITION: u32 = 0;
const SC_UNIFORM_CONSTANT: u32 = 0;
const SC_INPUT: u32 = 1;
const SC_OUTPUT: u32 = 3;

/// `gl_Position = vec4(in_pos, 0, 1); out_uv = in_uv; out_col = in_col;`
pub fn emit_raster_vertex_spirv() -> Vec<u32> {
    let mut b = SpirvBuilder::new();
    let glsl = b.alloc_id();
    let main = b.alloc_id();
    let (t_void, t_fn, t_f32, t_v2, t_v4) = (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());
    let (p_in_v2, p_in_v4, p_out_v2, p_out_v4) = (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());
    let (c0, c1) = (b.alloc_id(), b.alloc_id());
    let (in_pos, in_uv, in_col, out_uv, out_col, out_pos) =
        (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());

    b.emit(op::CAPABILITY, &[1]); // Shader
    b.emit_string(op::EXT_INST_IMPORT, &[glsl], "GLSL.std.450", &[]);
    b.emit(op::MEMORY_MODEL, &[0, 1]); // Logical, GLSL450
    b.emit_string(op::ENTRY_POINT, &[0, main], "main", &[in_pos, in_uv, in_col, out_uv, out_col, out_pos]);
    b.emit(op::DECORATE, &[in_pos, DECORATION_LOCATION, 0]);
    b.emit(op::DECORATE, &[in_uv, DECORATION_LOCATION, 1]);
    b.emit(op::DECORATE, &[in_col, DECORATION_LOCATION, 2]);
    b.emit(op::DECORATE, &[out_uv, DECORATION_LOCATION, 0]);
    b.emit(op::DECORATE, &[out_col, DECORATION_LOCATION, 1]);
    b.emit(op::DECORATE, &[out_pos, DECORATION_BUILTIN, BUILTIN_POSITION]);
    b.emit(op::TYPE_VOID, &[t_void]);
    b.emit(op::TYPE_FUNCTION, &[t_fn, t_void]);
    b.emit(op::TYPE_FLOAT, &[t_f32, 32]);
    b.emit(op::TYPE_VECTOR, &[t_v2, t_f32, 2]);
    b.emit(op::TYPE_VECTOR, &[t_v4, t_f32, 4]);
    b.emit(op::TYPE_POINTER, &[p_in_v2, SC_INPUT, t_v2]);
    b.emit(op::TYPE_POINTER, &[p_in_v4, SC_INPUT, t_v4]);
    b.emit(op::TYPE_POINTER, &[p_out_v2, SC_OUTPUT, t_v2]);
    b.emit(op::TYPE_POINTER, &[p_out_v4, SC_OUTPUT, t_v4]);
    b.emit(op::CONSTANT, &[t_f32, c0, 0.0f32.to_bits()]);
    b.emit(op::CONSTANT, &[t_f32, c1, 1.0f32.to_bits()]);
    b.emit(op::VARIABLE, &[p_in_v2, in_pos, SC_INPUT]);
    b.emit(op::VARIABLE, &[p_in_v2, in_uv, SC_INPUT]);
    b.emit(op::VARIABLE, &[p_in_v4, in_col, SC_INPUT]);
    b.emit(op::VARIABLE, &[p_out_v2, out_uv, SC_OUTPUT]);
    b.emit(op::VARIABLE, &[p_out_v4, out_col, SC_OUTPUT]);
    b.emit(op::VARIABLE, &[p_out_v4, out_pos, SC_OUTPUT]);

    let lbl = b.alloc_id();
    let (pos, uv, col, px, py, pos4) =
        (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());
    b.emit(op::FUNCTION, &[t_void, main, 0, t_fn]);
    b.emit(op::LABEL, &[lbl]);
    b.emit(op::LOAD, &[t_v2, pos, in_pos]);
    b.emit(op::LOAD, &[t_v2, uv, in_uv]);
    b.emit(op::LOAD, &[t_v4, col, in_col]);
    b.emit(op::COMPOSITE_EXTRACT, &[t_f32, px, pos, 0]);
    b.emit(op::COMPOSITE_EXTRACT, &[t_f32, py, pos, 1]);
    b.emit(op::COMPOSITE_CONSTRUCT, &[t_v4, pos4, px, py, c0, c1]);
    b.emit(op::STORE, &[out_pos, pos4]);
    b.emit(op::STORE, &[out_uv, uv]);
    b.emit(op::STORE, &[out_col, col]);
    b.emit(op::RETURN, &[]);
    b.emit(op::FUNCTION_END, &[]);
    b.build()
}

/// `out = texture(tex, uv) * col;` — R8 sources use an `(R,R,R,1)` view
/// swizzle and untextured draws bind a 1×1 white texture, which reproduces
/// the CPU rasterizer's colour rules without shader branches.
pub fn emit_raster_fragment_spirv() -> Vec<u32> {
    let mut b = SpirvBuilder::new();
    let glsl = b.alloc_id();
    let main = b.alloc_id();
    let (t_void, t_fn, t_f32, t_v2, t_v4) = (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());
    let (t_img, t_simg) = (b.alloc_id(), b.alloc_id());
    let (p_in_v2, p_in_v4, p_out_v4, p_simg) = (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());
    let (in_uv, in_col, out_color, tex) = (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());

    b.emit(op::CAPABILITY, &[1]);
    b.emit_string(op::EXT_INST_IMPORT, &[glsl], "GLSL.std.450", &[]);
    b.emit(op::MEMORY_MODEL, &[0, 1]);
    b.emit_string(op::ENTRY_POINT, &[4, main], "main", &[in_uv, in_col, out_color]);
    b.emit(op::EXECUTION_MODE, &[main, 7]); // OriginUpperLeft
    b.emit(op::DECORATE, &[in_uv, DECORATION_LOCATION, 0]);
    b.emit(op::DECORATE, &[in_col, DECORATION_LOCATION, 1]);
    b.emit(op::DECORATE, &[out_color, DECORATION_LOCATION, 0]);
    b.emit(op::DECORATE, &[tex, DECORATION_DESCRIPTOR_SET, 0]);
    b.emit(op::DECORATE, &[tex, DECORATION_BINDING, 0]);
    b.emit(op::TYPE_VOID, &[t_void]);
    b.emit(op::TYPE_FUNCTION, &[t_fn, t_void]);
    b.emit(op::TYPE_FLOAT, &[t_f32, 32]);
    b.emit(op::TYPE_VECTOR, &[t_v2, t_f32, 2]);
    b.emit(op::TYPE_VECTOR, &[t_v4, t_f32, 4]);
    // OpTypeImage %f32 2D depth=0 arrayed=0 ms=0 sampled=1 format=Unknown
    b.emit(op::TYPE_IMAGE, &[t_img, t_f32, 1, 0, 0, 0, 1, 0]);
    b.emit(op::TYPE_SAMPLED_IMAGE, &[t_simg, t_img]);
    b.emit(op::TYPE_POINTER, &[p_in_v2, SC_INPUT, t_v2]);
    b.emit(op::TYPE_POINTER, &[p_in_v4, SC_INPUT, t_v4]);
    b.emit(op::TYPE_POINTER, &[p_out_v4, SC_OUTPUT, t_v4]);
    b.emit(op::TYPE_POINTER, &[p_simg, SC_UNIFORM_CONSTANT, t_simg]);
    b.emit(op::VARIABLE, &[p_in_v2, in_uv, SC_INPUT]);
    b.emit(op::VARIABLE, &[p_in_v4, in_col, SC_INPUT]);
    b.emit(op::VARIABLE, &[p_out_v4, out_color, SC_OUTPUT]);
    b.emit(op::VARIABLE, &[p_simg, tex, SC_UNIFORM_CONSTANT]);

    let lbl = b.alloc_id();
    let (s, uv, t, c, r) = (b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id(), b.alloc_id());
    b.emit(op::FUNCTION, &[t_void, main, 0, t_fn]);
    b.emit(op::LABEL, &[lbl]);
    b.emit(op::LOAD, &[t_simg, s, tex]);
    b.emit(op::LOAD, &[t_v2, uv, in_uv]);
    b.emit(op::IMAGE_SAMPLE_IMPLICIT_LOD, &[t_v4, t, s, uv]);
    b.emit(op::LOAD, &[t_v4, c, in_col]);
    b.emit(op::FMUL, &[t_v4, r, t, c]);
    b.emit(op::STORE, &[out_color, r]);
    b.emit(op::RETURN, &[]);
    b.emit(op::FUNCTION_END, &[]);
    b.build()
}

// ---------------------------------------------------------------------------
// Public batching API used by `objc_metal`.
// ---------------------------------------------------------------------------

/// How the CPU bytes of a texture map onto a Vulkan format.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum TexelLayout {
    Bgra8,
    Rgba8,
    /// One byte per texel, sampled as `(r, r, r, 1)`.
    R8,
}

impl TexelLayout {
    pub(crate) fn from_metal_format(pf: usize) -> Self {
        match pf {
            80 | 81 => TexelLayout::Bgra8,
            10..=12 => TexelLayout::R8,
            _ => TexelLayout::Rgba8,
        }
    }
    fn bytes_per_texel(self) -> usize {
        if self == TexelLayout::R8 {
            1
        } else {
            4
        }
    }
    fn vk_format(self) -> u32 {
        match self {
            TexelLayout::Bgra8 => FMT_B8G8R8A8_UNORM,
            TexelLayout::Rgba8 => FMT_R8G8B8A8_UNORM,
            TexelLayout::R8 => FMT_R8_UNORM,
        }
    }
}

#[derive(Clone)]
pub(crate) struct GpuTexRef {
    pub pixels: Arc<TexPixels>,
    pub width: usize,
    pub height: usize,
    pub layout: TexelLayout,
}

pub(crate) struct GpuDraw {
    pub source: Option<GpuTexRef>,
    pub blend: bool,
    /// Interleaved `[ndc_x, ndc_y, u, v, r, g, b, a]` per vertex, 3 per triangle.
    pub verts: Vec<[f32; 8]>,
}

struct PendingPass {
    target: GpuTexRef,
    draws: Vec<GpuDraw>,
}

fn pending() -> &'static Mutex<HashMap<usize, PendingPass>> {
    static P: OnceLock<Mutex<HashMap<usize, PendingPass>>> = OnceLock::new();
    P.get_or_init(Default::default)
}

fn renderer() -> Option<&'static Mutex<GpuRenderer>> {
    static R: OnceLock<Option<Mutex<GpuRenderer>>> = OnceLock::new();
    R.get_or_init(|| {
        if std::env::var("PEAR_GPU").map(|v| v == "0").unwrap_or(false) {
            return None;
        }
        let ctx = crate::objc_metal::shared_vk_context()?;
        match unsafe { GpuRenderer::new(ctx) } {
            Some(r) => {
                gpu_log(&format!("hardware rasterizer active on {}", ctx.device_name()));
                Some(Mutex::new(r))
            }
            None => {
                gpu_log("hardware rasterizer unavailable; using the CPU rasterizer");
                None
            }
        }
    })
    .as_ref()
}

/// Description of a pipeline built from translated AIR shaders.
pub(crate) struct AirPipelineDesc<'a> {
    pub vs: &'a [u32],
    pub fs: &'a [u32],
    pub vs_resources: &'a [crate::air::Resource],
    pub fs_resources: &'a [crate::air::Resource],
    pub color_formats: Vec<u32>,
    /// (binding, stride, per-instance)
    pub vertex_bindings: Vec<(u32, u32, bool)>,
    /// (location, binding, VkFormat, offset)
    pub vertex_attrs: Vec<(u32, u32, u32, u32)>,
    pub blend: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AirPipeline {
    pub pipeline: u64,
    pub layout: u64,
    pub set_layouts: [u64; 2],
    pub render_pass: u64,
}

/// Build a Vulkan graphics pipeline from translated AIR shaders.
pub(crate) fn create_air_pipeline(desc: &AirPipelineDesc) -> Result<AirPipeline, String> {
    let r = renderer().ok_or("no GPU renderer")?;
    let mut r = r.lock().unwrap();
    unsafe { r.air_pipeline(desc) }
}

/// True when draws can be sent to the GPU.
pub(crate) fn available() -> bool {
    renderer().is_some()
}

/// Queue a draw for encoder `enc`. Returns `false` when the caller must
/// rasterize on the CPU instead (no GPU, or a target/source combination the
/// GPU path does not handle). Pending GPU draws for `enc` are flushed first
/// whenever `false` is returned, so CPU and GPU writes stay ordered.
pub(crate) mod air_exec;

pub(crate) fn queue_draw(enc: usize, target: &GpuTexRef, draw: GpuDraw) -> bool {
    air_exec::flush_encoder(enc);
    if !available() || target.layout == TexelLayout::R8 || target.width == 0 || target.height == 0 {
        flush_encoder(enc);
        return false;
    }
    if let Some(src) = &draw.source {
        if Arc::ptr_eq(&src.pixels, &target.pixels) {
            // Sampling the attachment being rendered: keep CPU semantics.
            flush_encoder(enc);
            return false;
        }
    }
    let mut map = pending().lock().unwrap();
    let pass = map.entry(enc).or_insert_with(|| PendingPass { target: target.clone(), draws: Vec::new() });
    if !Arc::ptr_eq(&pass.target.pixels, &target.pixels)
        || pass.target.width != target.width
        || pass.target.height != target.height
    {
        let old = map.remove(&enc).unwrap();
        drop(map);
        execute(old);
        pending().lock().unwrap().insert(enc, PendingPass { target: target.clone(), draws: vec![draw] });
        return true;
    }
    pass.draws.push(draw);
    true
}

/// Execute the queued draws of encoder `enc` (called from `endEncoding`).
pub(crate) fn flush_encoder(enc: usize) {
    let pass = pending().lock().unwrap().remove(&enc);
    if let Some(pass) = pass {
        execute(pass);
    }
}

fn execute(pass: PendingPass) {
    if pass.draws.is_empty() {
        return;
    }
    let Some(r) = renderer() else { return };
    let mut r = r.lock().unwrap();
    let draws = pass.draws.len();
    let start = std::time::Instant::now();
    let ok = unsafe { r.render(&pass.target, &pass.draws) };
    if gpu_trace() {
        gpu_log(&format!(
            "pass {}x{} {:?}: {} draws, {} verts, ok={} in {:.2} ms",
            pass.target.width,
            pass.target.height,
            pass.target.layout,
            draws,
            pass.draws.iter().map(|d| d.verts.len()).sum::<usize>(),
            ok,
            start.elapsed().as_secs_f64() * 1000.0
        ));
    }
    if !ok {
        gpu_log("GPU pass failed; frame content may be incomplete");
    }
}

// ---------------------------------------------------------------------------
// Renderer.
// ---------------------------------------------------------------------------

struct GpuImage {
    image: Handle,
    memory: Handle,
    view: Handle,
    width: usize,
    height: usize,
    layout: TexelLayout,
}

struct CachedTexture {
    owner: Weak<TexPixels>,
    version: u64,
    img: GpuImage,
    descriptor: Handle,
    last_used: u64,
}

struct Target {
    owner: Weak<TexPixels>,
    /// Version of the CPU bytes that match the GPU image contents.
    version: u64,
    img: GpuImage,
    framebuffer: Handle,
    last_used: u64,
}

struct HostBuffer {
    buffer: Handle,
    memory: Handle,
    mapped: *mut u8,
    size: usize,
}

struct GpuRenderer {
    f: Fns,
    device: Dev,
    queue: *mut c_void,
    ctx: &'static VkContext,
    mem_types: Vec<u32>,
    command_buffer: *mut c_void,
    fence: Handle,
    sampler: Handle,
    dsl: Handle,
    pipeline_layout: Handle,
    descriptor_pool: Handle,
    descriptor_pool_capacity: u32,
    descriptors_used: u32,
    /// Render pass and `[opaque, blended]` pipelines per target format.
    passes: HashMap<u32, (Handle, [Handle; 2])>,
    vert_module: Handle,
    frag_module: Handle,
    white: Option<(GpuImage, Handle)>,
    textures: HashMap<usize, CachedTexture>,
    targets: HashMap<usize, Target>,
    upload: Option<HostBuffer>,
    readback: Option<HostBuffer>,
    vertices: Option<HostBuffer>,
    frame: u64,
    air: air_exec::AirState,
}

unsafe impl Send for GpuRenderer {}

impl GpuRenderer {
    unsafe fn new(ctx: &'static VkContext) -> Option<Self> {
        if ctx.raw_queue().is_null() {
            return None;
        }
        let f = Fns::load(ctx)?;
        let device = ctx.raw_device();

        let mem_types = {
            let raw = ctx.instance_proc(c"vkGetPhysicalDeviceMemoryProperties");
            if raw.is_null() {
                return None;
            }
            let get: unsafe extern "C" fn(*mut c_void, *mut u8) = std::mem::transmute(raw);
            let mut buf = vec![0u8; 1024];
            get(ctx.raw_physical_device(), buf.as_mut_ptr());
            let count = u32::from_ne_bytes(buf[0..4].try_into().unwrap()).min(32) as usize;
            (0..count)
                .map(|i| u32::from_ne_bytes(buf[4 + i * 8..8 + i * 8].try_into().unwrap()))
                .collect::<Vec<u32>>()
        };

        let mut pool = 0;
        let pci = CommandPoolCreateInfo {
            s_type: ST_COMMAND_POOL,
            p_next: std::ptr::null(),
            flags: 0x2, // RESET_COMMAND_BUFFER
            queue_family_index: ctx.queue_family_index(),
        };
        if (f.create_command_pool)(device, &pci, std::ptr::null(), &mut pool) != VK_SUCCESS {
            return None;
        }
        let mut command_buffer = std::ptr::null_mut();
        let cai = CommandBufferAllocateInfo {
            s_type: ST_COMMAND_BUFFER_ALLOCATE,
            p_next: std::ptr::null(),
            command_pool: pool,
            level: 0,
            command_buffer_count: 1,
        };
        if (f.alloc_command_buffers)(device, &cai, &mut command_buffer) != VK_SUCCESS {
            return None;
        }
        let mut fence = 0;
        let fci = FenceCreateInfo { s_type: ST_FENCE_CREATE_INFO, p_next: std::ptr::null(), flags: 0 };
        if (f.create_fence)(device, &fci, std::ptr::null(), &mut fence) != VK_SUCCESS {
            return None;
        }

        // Nearest filtering + repeat addressing, like the CPU sampler.
        let sci = SamplerCreateInfo {
            s_type: ST_SAMPLER,
            p_next: std::ptr::null(),
            flags: 0,
            mag_filter: 0,
            min_filter: 0,
            mipmap_mode: 0,
            address_mode_u: 0,
            address_mode_v: 0,
            address_mode_w: 0,
            mip_lod_bias: 0.0,
            anisotropy_enable: 0,
            max_anisotropy: 1.0,
            compare_enable: 0,
            compare_op: 0,
            min_lod: 0.0,
            max_lod: 0.0,
            border_color: 0,
            unnormalized_coordinates: 0,
        };
        let mut sampler = 0;
        if (f.create_sampler)(device, &sci, std::ptr::null(), &mut sampler) != VK_SUCCESS {
            return None;
        }

        let binding = DescriptorSetLayoutBinding {
            binding: 0,
            descriptor_type: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            descriptor_count: 1,
            stage_flags: SHADER_STAGE_FRAGMENT,
            p_immutable_samplers: std::ptr::null(),
        };
        let dslci = DescriptorSetLayoutCreateInfo {
            s_type: ST_DESCRIPTOR_SET_LAYOUT,
            p_next: std::ptr::null(),
            flags: 0,
            binding_count: 1,
            p_bindings: &binding,
        };
        let mut dsl = 0;
        if (f.create_dsl)(device, &dslci, std::ptr::null(), &mut dsl) != VK_SUCCESS {
            return None;
        }
        let plci = PipelineLayoutCreateInfo {
            s_type: ST_PIPELINE_LAYOUT,
            p_next: std::ptr::null(),
            flags: 0,
            set_layout_count: 1,
            p_set_layouts: &dsl,
            push_constant_range_count: 0,
            p_push_constant_ranges: std::ptr::null(),
        };
        let mut pipeline_layout = 0;
        if (f.create_pipeline_layout)(device, &plci, std::ptr::null(), &mut pipeline_layout) != VK_SUCCESS {
            return None;
        }

        let mut me = Self {
            f,
            device,
            queue: ctx.raw_queue(),
            ctx,
            mem_types,
            command_buffer,
            fence,
            sampler,
            dsl,
            pipeline_layout,
            descriptor_pool: 0,
            descriptor_pool_capacity: 0,
            descriptors_used: 0,
            passes: HashMap::new(),
            vert_module: 0,
            frag_module: 0,
            white: None,
            textures: HashMap::new(),
            targets: HashMap::new(),
            upload: None,
            readback: None,
            vertices: None,
            frame: 0,
            air: air_exec::AirState::default(),
        };
        me.vert_module = me.shader_module(&emit_raster_vertex_spirv())?;
        me.frag_module = me.shader_module(&emit_raster_fragment_spirv())?;
        if !me.grow_descriptor_pool(1024) {
            return None;
        }
        // Build the BGRA pipelines up front so a broken driver/shader path is
        // detected at start-up instead of on the first frame.
        me.pass_for(FMT_B8G8R8A8_UNORM)?;
        Some(me)
    }

    unsafe fn set_layout_for(&self, res: &[crate::air::Resource], stage: u32) -> Result<Handle, String> {
        use crate::air::Resource;
        let bindings: Vec<DescriptorSetLayoutBinding> = res
            .iter()
            .map(|r| {
                let (binding, ty) = match r {
                    Resource::Buffer { binding, .. } => (*binding, 7),
                    Resource::Texture { binding, .. } => (*binding, 2),
                    Resource::Sampler { binding, .. } | Resource::ConstSampler { binding, .. } => (*binding, 0),
                };
                DescriptorSetLayoutBinding {
                    binding,
                    descriptor_type: ty,
                    descriptor_count: 1,
                    stage_flags: stage,
                    p_immutable_samplers: std::ptr::null(),
                }
            })
            .collect();
        let ci = DescriptorSetLayoutCreateInfo {
            s_type: ST_DESCRIPTOR_SET_LAYOUT,
            p_next: std::ptr::null(),
            flags: 0,
            binding_count: bindings.len() as u32,
            p_bindings: bindings.as_ptr(),
        };
        let mut l = 0;
        let rc = (self.f.create_dsl)(self.device, &ci, std::ptr::null(), &mut l);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateDescriptorSetLayout failed ({rc})"));
        }
        Ok(l)
    }

    unsafe fn multi_pass(&mut self, formats: &[u32]) -> Result<Handle, String> {
        let atts: Vec<AttachmentDescription> = formats
            .iter()
            .map(|&format| AttachmentDescription {
                flags: 0,
                format,
                samples: 1,
                load_op: 0,
                store_op: 0,
                stencil_load_op: 2,
                stencil_store_op: 1,
                initial_layout: LAYOUT_COLOR_ATTACHMENT,
                final_layout: LAYOUT_COLOR_ATTACHMENT,
            })
            .collect();
        let refs: Vec<AttachmentReference> =
            (0..formats.len() as u32).map(|i| AttachmentReference { attachment: i, layout: LAYOUT_COLOR_ATTACHMENT }).collect();
        let sub = SubpassDescription {
            flags: 0,
            pipeline_bind_point: 0,
            input_attachment_count: 0,
            p_input_attachments: std::ptr::null(),
            color_attachment_count: refs.len() as u32,
            p_color_attachments: refs.as_ptr(),
            p_resolve_attachments: std::ptr::null(),
            p_depth_stencil_attachment: std::ptr::null(),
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
        Ok(rp)
    }

    unsafe fn air_pipeline(&mut self, d: &AirPipelineDesc) -> Result<AirPipeline, String> {
        let vs = self.shader_module(d.vs).ok_or("vkCreateShaderModule (vertex) failed")?;
        let fs = self.shader_module(d.fs).ok_or("vkCreateShaderModule (fragment) failed")?;
        let set_layouts = [
            self.set_layout_for(d.vs_resources, SHADER_STAGE_VERTEX)?,
            self.set_layout_for(d.fs_resources, SHADER_STAGE_FRAGMENT)?,
        ];
        let plci = PipelineLayoutCreateInfo {
            s_type: ST_PIPELINE_LAYOUT,
            p_next: std::ptr::null(),
            flags: 0,
            set_layout_count: 2,
            p_set_layouts: set_layouts.as_ptr(),
            push_constant_range_count: 0,
            p_push_constant_ranges: std::ptr::null(),
        };
        let mut layout = 0;
        let rc = (self.f.create_pipeline_layout)(self.device, &plci, std::ptr::null(), &mut layout);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreatePipelineLayout failed ({rc})"));
        }
        let formats = if d.color_formats.is_empty() { vec![FMT_R8G8B8A8_UNORM] } else { d.color_formats.clone() };
        let render_pass = self.multi_pass(&formats)?;
        let stages = [
            PipelineShaderStageCreateInfo {
                s_type: ST_PIPELINE_SHADER_STAGE,
                p_next: std::ptr::null(),
                flags: 0,
                stage: SHADER_STAGE_VERTEX,
                module: vs,
                p_name: c"main".as_ptr(),
                p_specialization_info: std::ptr::null(),
            },
            PipelineShaderStageCreateInfo {
                s_type: ST_PIPELINE_SHADER_STAGE,
                p_next: std::ptr::null(),
                flags: 0,
                stage: SHADER_STAGE_FRAGMENT,
                module: fs,
                p_name: c"main".as_ptr(),
                p_specialization_info: std::ptr::null(),
            },
        ];
        let vbs: Vec<VertexInputBindingDescription> = d
            .vertex_bindings
            .iter()
            .map(|&(binding, stride, inst)| VertexInputBindingDescription { binding, stride, input_rate: inst as u32 })
            .collect();
        let vas: Vec<VertexInputAttributeDescription> = d
            .vertex_attrs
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
            topology: 3,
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
            cull_mode: 0,
            front_face: 0,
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
        let atts: Vec<PipelineColorBlendAttachmentState> = formats
            .iter()
            .map(|_| PipelineColorBlendAttachmentState {
                blend_enable: d.blend as u32,
                src_color_blend_factor: 6,
                dst_color_blend_factor: 7,
                color_blend_op: 0,
                src_alpha_blend_factor: 1,
                dst_alpha_blend_factor: 7,
                alpha_blend_op: 0,
                color_write_mask: 0xF,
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
        let dyn_states = [0u32, 1u32];
        let ds = PipelineDynamicStateCreateInfo {
            s_type: ST_PIPELINE_DYNAMIC,
            p_next: std::ptr::null(),
            flags: 0,
            dynamic_state_count: 2,
            p_dynamic_states: dyn_states.as_ptr(),
        };
        let ci = GraphicsPipelineCreateInfo {
            s_type: ST_GRAPHICS_PIPELINE,
            p_next: std::ptr::null(),
            flags: 0,
            stage_count: 2,
            p_stages: stages.as_ptr(),
            p_vertex_input_state: &vi,
            p_input_assembly_state: &ia,
            p_tessellation_state: std::ptr::null(),
            p_viewport_state: &vp,
            p_rasterization_state: &rs,
            p_multisample_state: &ms,
            p_depth_stencil_state: std::ptr::null(),
            p_color_blend_state: &cb,
            p_dynamic_state: &ds,
            layout,
            render_pass,
            subpass: 0,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut pipeline = 0;
        let rc = (self.f.create_graphics_pipelines)(self.device, 0, 1, &ci, std::ptr::null(), &mut pipeline);
        if rc != VK_SUCCESS {
            return Err(format!("vkCreateGraphicsPipelines failed ({rc})"));
        }
        Ok(AirPipeline { pipeline, layout, set_layouts, render_pass })
    }

    unsafe fn shader_module(&self, words: &[u32]) -> Option<Handle> {
        let ci = ShaderModuleCreateInfo {
            s_type: ST_SHADER_MODULE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            code_size: words.len() * 4,
            p_code: words.as_ptr(),
        };
        let mut m = 0;
        ((self.f.create_shader_module)(self.device, &ci, std::ptr::null(), &mut m) == VK_SUCCESS).then_some(m)
    }

    fn memory_type(&self, bits: u32, want: u32) -> Option<u32> {
        let pick = |need: u32| {
            self.mem_types
                .iter()
                .enumerate()
                .find(|(i, &flags)| bits & (1 << i) != 0 && flags & need == need)
                .map(|(i, _)| i as u32)
        };
        pick(want).or_else(|| if want == MEM_DEVICE_LOCAL { pick(0) } else { None })
    }

    unsafe fn grow_descriptor_pool(&mut self, capacity: u32) -> bool {
        let size = DescriptorPoolSize { ty: DESCRIPTOR_COMBINED_IMAGE_SAMPLER, descriptor_count: capacity };
        let ci = DescriptorPoolCreateInfo {
            s_type: ST_DESCRIPTOR_POOL,
            p_next: std::ptr::null(),
            flags: 0,
            max_sets: capacity,
            pool_size_count: 1,
            p_pool_sizes: &size,
        };
        let mut pool = 0;
        if (self.f.create_descriptor_pool)(self.device, &ci, std::ptr::null(), &mut pool) != VK_SUCCESS {
            return false;
        }
        // Old pools are kept alive (their sets are still referenced by
        // cached textures); they are tiny.
        self.descriptor_pool = pool;
        self.descriptor_pool_capacity = capacity;
        self.descriptors_used = 0;
        true
    }

    unsafe fn alloc_descriptor(&mut self, view: Handle) -> Option<Handle> {
        if self.descriptors_used >= self.descriptor_pool_capacity {
            let cap = self.descriptor_pool_capacity.max(512) * 2;
            if !self.grow_descriptor_pool(cap) {
                return None;
            }
        }
        let ai = DescriptorSetAllocateInfo {
            s_type: ST_DESCRIPTOR_SET_ALLOCATE,
            p_next: std::ptr::null(),
            descriptor_pool: self.descriptor_pool,
            descriptor_set_count: 1,
            p_set_layouts: &self.dsl,
        };
        let mut set = 0;
        if (self.f.alloc_descriptor_sets)(self.device, &ai, &mut set) != VK_SUCCESS {
            return None;
        }
        self.descriptors_used += 1;
        let info = DescriptorImageInfo { sampler: self.sampler, image_view: view, image_layout: LAYOUT_SHADER_READ_ONLY };
        let write = WriteDescriptorSet {
            s_type: ST_WRITE_DESCRIPTOR_SET,
            p_next: std::ptr::null(),
            dst_set: set,
            dst_binding: 0,
            dst_array_element: 0,
            descriptor_count: 1,
            descriptor_type: DESCRIPTOR_COMBINED_IMAGE_SAMPLER,
            p_image_info: &info,
            p_buffer_info: std::ptr::null(),
            p_texel_buffer_view: std::ptr::null(),
        };
        (self.f.update_descriptor_sets)(self.device, 1, &write, 0, std::ptr::null());
        Some(set)
    }

    unsafe fn pass_for(&mut self, format: u32) -> Option<(Handle, [Handle; 2])> {
        if let Some(p) = self.passes.get(&format) {
            return Some(*p);
        }
        let att = AttachmentDescription {
            flags: 0,
            format,
            samples: 1,
            load_op: 0,  // LOAD: the CPU contents were uploaded first
            store_op: 0, // STORE
            stencil_load_op: 2,
            stencil_store_op: 1,
            initial_layout: LAYOUT_COLOR_ATTACHMENT,
            final_layout: LAYOUT_TRANSFER_SRC,
        };
        let aref = AttachmentReference { attachment: 0, layout: LAYOUT_COLOR_ATTACHMENT };
        let sub = SubpassDescription {
            flags: 0,
            pipeline_bind_point: 0,
            input_attachment_count: 0,
            p_input_attachments: std::ptr::null(),
            color_attachment_count: 1,
            p_color_attachments: &aref,
            p_resolve_attachments: std::ptr::null(),
            p_depth_stencil_attachment: std::ptr::null(),
            preserve_attachment_count: 0,
            p_preserve_attachments: std::ptr::null(),
        };
        // External dependencies: uploads/previous copies before the pass,
        // and the readback copy after it.
        let deps = [
            SubpassDependency {
                src_subpass: u32::MAX,
                dst_subpass: 0,
                src_stage_mask: STAGE_TRANSFER,
                dst_stage_mask: STAGE_COLOR_ATTACHMENT_OUTPUT | STAGE_FRAGMENT_SHADER,
                src_access_mask: ACCESS_TRANSFER_WRITE | ACCESS_TRANSFER_READ,
                dst_access_mask: ACCESS_COLOR_ATTACHMENT_READ | ACCESS_COLOR_ATTACHMENT_WRITE | ACCESS_SHADER_READ,
                dependency_flags: 0,
            },
            SubpassDependency {
                src_subpass: 0,
                dst_subpass: u32::MAX,
                src_stage_mask: STAGE_COLOR_ATTACHMENT_OUTPUT,
                dst_stage_mask: STAGE_TRANSFER,
                src_access_mask: ACCESS_COLOR_ATTACHMENT_WRITE,
                dst_access_mask: ACCESS_TRANSFER_READ,
                dependency_flags: 0,
            },
        ];
        let rpci = RenderPassCreateInfo {
            s_type: ST_RENDER_PASS,
            p_next: std::ptr::null(),
            flags: 0,
            attachment_count: 1,
            p_attachments: &att,
            subpass_count: 1,
            p_subpasses: &sub,
            dependency_count: deps.len() as u32,
            p_dependencies: deps.as_ptr() as *const c_void,
        };
        let mut rp = 0;
        if (self.f.create_render_pass)(self.device, &rpci, std::ptr::null(), &mut rp) != VK_SUCCESS {
            gpu_log("vkCreateRenderPass failed");
            return None;
        }
        let opaque = self.pipeline(rp, false)?;
        let blended = self.pipeline(rp, true)?;
        self.passes.insert(format, (rp, [opaque, blended]));
        Some((rp, [opaque, blended]))
    }

    unsafe fn pipeline(&self, render_pass: Handle, blend: bool) -> Option<Handle> {
        let stages = [
            PipelineShaderStageCreateInfo {
                s_type: ST_PIPELINE_SHADER_STAGE,
                p_next: std::ptr::null(),
                flags: 0,
                stage: SHADER_STAGE_VERTEX,
                module: self.vert_module,
                p_name: c"main".as_ptr(),
                p_specialization_info: std::ptr::null(),
            },
            PipelineShaderStageCreateInfo {
                s_type: ST_PIPELINE_SHADER_STAGE,
                p_next: std::ptr::null(),
                flags: 0,
                stage: SHADER_STAGE_FRAGMENT,
                module: self.frag_module,
                p_name: c"main".as_ptr(),
                p_specialization_info: std::ptr::null(),
            },
        ];
        let vb = VertexInputBindingDescription { binding: 0, stride: VERTEX_BYTES as u32, input_rate: 0 };
        let attrs = [
            VertexInputAttributeDescription { location: 0, binding: 0, format: FMT_R32G32_SFLOAT, offset: 0 },
            VertexInputAttributeDescription { location: 1, binding: 0, format: FMT_R32G32_SFLOAT, offset: 8 },
            VertexInputAttributeDescription { location: 2, binding: 0, format: FMT_R32G32B32A32_SFLOAT, offset: 16 },
        ];
        let vi = PipelineVertexInputStateCreateInfo {
            s_type: ST_PIPELINE_VERTEX_INPUT,
            p_next: std::ptr::null(),
            flags: 0,
            vertex_binding_description_count: 1,
            p_vertex_binding_descriptions: &vb,
            vertex_attribute_description_count: attrs.len() as u32,
            p_vertex_attribute_descriptions: attrs.as_ptr(),
        };
        let ia = PipelineInputAssemblyStateCreateInfo {
            s_type: ST_PIPELINE_INPUT_ASSEMBLY,
            p_next: std::ptr::null(),
            flags: 0,
            topology: 3, // TRIANGLE_LIST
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
            cull_mode: 0,
            front_face: 0,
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
        // Source-over, matching the CPU path: rgb = s*a + d*(1-a),
        // alpha = a + d.a*(1-a).
        let att = PipelineColorBlendAttachmentState {
            blend_enable: blend as u32,
            src_color_blend_factor: 6,
            dst_color_blend_factor: 7,
            color_blend_op: 0,
            src_alpha_blend_factor: 1,
            dst_alpha_blend_factor: 7,
            alpha_blend_op: 0,
            color_write_mask: 0xF,
        };
        let cb = PipelineColorBlendStateCreateInfo {
            s_type: ST_PIPELINE_COLOR_BLEND,
            p_next: std::ptr::null(),
            flags: 0,
            logic_op_enable: 0,
            logic_op: 0,
            attachment_count: 1,
            p_attachments: &att,
            blend_constants: [0.0; 4],
        };
        let dyn_states = [0u32, 1u32]; // VIEWPORT, SCISSOR
        let ds = PipelineDynamicStateCreateInfo {
            s_type: ST_PIPELINE_DYNAMIC,
            p_next: std::ptr::null(),
            flags: 0,
            dynamic_state_count: 2,
            p_dynamic_states: dyn_states.as_ptr(),
        };
        let ci = GraphicsPipelineCreateInfo {
            s_type: ST_GRAPHICS_PIPELINE,
            p_next: std::ptr::null(),
            flags: 0,
            stage_count: 2,
            p_stages: stages.as_ptr(),
            p_vertex_input_state: &vi,
            p_input_assembly_state: &ia,
            p_tessellation_state: std::ptr::null(),
            p_viewport_state: &vp,
            p_rasterization_state: &rs,
            p_multisample_state: &ms,
            p_depth_stencil_state: std::ptr::null(),
            p_color_blend_state: &cb,
            p_dynamic_state: &ds,
            layout: self.pipeline_layout,
            render_pass,
            subpass: 0,
            base_pipeline_handle: 0,
            base_pipeline_index: -1,
        };
        let mut p = 0;
        let r = (self.f.create_graphics_pipelines)(self.device, 0, 1, &ci, std::ptr::null(), &mut p);
        if r != VK_SUCCESS {
            gpu_log(&format!("vkCreateGraphicsPipelines failed ({r})"));
            return None;
        }
        Some(p)
    }

    unsafe fn create_image(&self, w: usize, h: usize, layout: TexelLayout, usage: u32) -> Option<GpuImage> {
        let ci = ImageCreateInfo {
            s_type: ST_IMAGE_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            image_type: 1,
            format: layout.vk_format(),
            extent: Extent3D { width: w as u32, height: h as u32, depth: 1 },
            mip_levels: 1,
            array_layers: 1,
            samples: 1,
            tiling: 0,
            usage,
            sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: std::ptr::null(),
            initial_layout: LAYOUT_UNDEFINED,
        };
        let mut image = 0;
        if (self.f.create_image)(self.device, &ci, std::ptr::null(), &mut image) != VK_SUCCESS {
            return None;
        }
        let mut req = MemoryRequirements::default();
        (self.f.image_mem_reqs)(self.device, image, &mut req);
        let Some(mt) = self.memory_type(req.memory_type_bits, MEM_DEVICE_LOCAL) else {
            (self.f.destroy_image)(self.device, image, std::ptr::null());
            return None;
        };
        let ai = MemoryAllocateInfo {
            s_type: ST_MEMORY_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            allocation_size: req.size,
            memory_type_index: mt,
        };
        let mut memory = 0;
        if (self.f.alloc_memory)(self.device, &ai, std::ptr::null(), &mut memory) != VK_SUCCESS {
            (self.f.destroy_image)(self.device, image, std::ptr::null());
            return None;
        }
        (self.f.bind_image_memory)(self.device, image, memory, 0);
        let components = if layout == TexelLayout::R8 {
            ComponentMapping { r: 3, g: 3, b: 3, a: 2 } // (R, R, R, ONE)
        } else {
            ComponentMapping { r: 0, g: 0, b: 0, a: 0 }
        };
        let vci = ImageViewCreateInfo {
            s_type: ST_IMAGE_VIEW_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            image,
            view_type: 1,
            format: layout.vk_format(),
            components,
            subresource_range: COLOR_RANGE,
        };
        let mut view = 0;
        if (self.f.create_image_view)(self.device, &vci, std::ptr::null(), &mut view) != VK_SUCCESS {
            (self.f.destroy_image)(self.device, image, std::ptr::null());
            (self.f.free_memory)(self.device, memory, std::ptr::null());
            return None;
        }
        Some(GpuImage { image, memory, view, width: w, height: h, layout })
    }

    unsafe fn destroy_image(&self, img: &GpuImage) {
        (self.f.destroy_image_view)(self.device, img.view, std::ptr::null());
        (self.f.destroy_image)(self.device, img.image, std::ptr::null());
        (self.f.free_memory)(self.device, img.memory, std::ptr::null());
    }

    unsafe fn host_buffer(&self, size: usize, usage: u32) -> Option<HostBuffer> {
        let ci = BufferCreateInfo {
            s_type: ST_BUFFER_CREATE_INFO,
            p_next: std::ptr::null(),
            flags: 0,
            size: size as u64,
            usage,
            sharing_mode: 0,
            queue_family_index_count: 0,
            p_queue_family_indices: std::ptr::null(),
        };
        let mut buffer = 0;
        if (self.f.create_buffer)(self.device, &ci, std::ptr::null(), &mut buffer) != VK_SUCCESS {
            return None;
        }
        let mut req = MemoryRequirements::default();
        (self.f.buffer_mem_reqs)(self.device, buffer, &mut req);
        let Some(mt) = self.memory_type(req.memory_type_bits, MEM_HOST_VISIBLE | MEM_HOST_COHERENT) else {
            (self.f.destroy_buffer)(self.device, buffer, std::ptr::null());
            return None;
        };
        let ai = MemoryAllocateInfo {
            s_type: ST_MEMORY_ALLOCATE_INFO,
            p_next: std::ptr::null(),
            allocation_size: req.size,
            memory_type_index: mt,
        };
        let mut memory = 0;
        if (self.f.alloc_memory)(self.device, &ai, std::ptr::null(), &mut memory) != VK_SUCCESS {
            (self.f.destroy_buffer)(self.device, buffer, std::ptr::null());
            return None;
        }
        (self.f.bind_buffer_memory)(self.device, buffer, memory, 0);
        let mut mapped = std::ptr::null_mut();
        if (self.f.map_memory)(self.device, memory, 0, u64::MAX, 0, &mut mapped) != VK_SUCCESS {
            (self.f.destroy_buffer)(self.device, buffer, std::ptr::null());
            (self.f.free_memory)(self.device, memory, std::ptr::null());
            return None;
        }
        Some(HostBuffer { buffer, memory, mapped: mapped as *mut u8, size })
    }

    /// Make sure `slot` holds a host buffer of at least `size` bytes.
    unsafe fn ensure_buffer(&mut self, which: u8, size: usize, usage: u32) -> Option<()> {
        let slot = match which {
            0 => &self.upload,
            1 => &self.readback,
            _ => &self.vertices,
        };
        if slot.as_ref().is_some_and(|b| b.size >= size) {
            return Some(());
        }
        let new_size = size.next_power_of_two().max(1 << 20);
        let fresh = self.host_buffer(new_size, usage)?;
        let slot = match which {
            0 => &mut self.upload,
            1 => &mut self.readback,
            _ => &mut self.vertices,
        };
        if let Some(old) = slot.replace(fresh) {
            (self.f.destroy_buffer)(self.device, old.buffer, std::ptr::null());
            (self.f.free_memory)(self.device, old.memory, std::ptr::null());
        }
        Some(())
    }

    unsafe fn barrier(&self, image: Handle, src_access: u32, dst_access: u32, old: u32, new: u32, src_stage: u32, dst_stage: u32) {
        let b = ImageMemoryBarrier {
            s_type: ST_IMAGE_MEMORY_BARRIER,
            p_next: std::ptr::null(),
            src_access_mask: src_access,
            dst_access_mask: dst_access,
            old_layout: old,
            new_layout: new,
            src_queue_family_index: QUEUE_FAMILY_IGNORED,
            dst_queue_family_index: QUEUE_FAMILY_IGNORED,
            image,
            subresource_range: COLOR_RANGE,
        };
        (self.f.cmd_pipeline_barrier)(
            self.command_buffer,
            src_stage,
            dst_stage,
            0,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            1,
            &b,
        );
    }

    unsafe fn copy_to_image(&self, offset: usize, img: &GpuImage) {
        let region = BufferImageCopy {
            buffer_offset: offset as u64,
            buffer_row_length: 0,
            buffer_image_height: 0,
            image_subresource: COLOR_LAYERS,
            image_offset: Offset3D::default(),
            image_extent: Extent3D { width: img.width as u32, height: img.height as u32, depth: 1 },
        };
        let up = self.upload.as_ref().unwrap();
        (self.f.cmd_copy_buffer_to_image)(self.command_buffer, up.buffer, img.image, LAYOUT_TRANSFER_DST, 1, &region);
    }

    /// Drop GPU copies whose Metal texture is gone, and trim to a budget.
    unsafe fn evict(&mut self) {
        let dead_tex: Vec<usize> =
            self.textures.iter().filter(|(_, t)| t.owner.strong_count() == 0).map(|(k, _)| *k).collect();
        for k in dead_tex {
            if let Some(t) = self.textures.remove(&k) {
                self.destroy_image(&t.img);
            }
        }
        let dead_targets: Vec<usize> =
            self.targets.iter().filter(|(_, t)| t.owner.strong_count() == 0).map(|(k, _)| *k).collect();
        for k in dead_targets {
            if let Some(t) = self.targets.remove(&k) {
                (self.f.destroy_framebuffer)(self.device, t.framebuffer, std::ptr::null());
                self.destroy_image(&t.img);
            }
        }
        const BUDGET: usize = 1536 << 20;
        let mut total: usize = self
            .textures
            .values()
            .map(|t| t.img.width * t.img.height * t.img.layout.bytes_per_texel())
            .sum();
        if total <= BUDGET {
            return;
        }
        let mut by_age: Vec<(u64, usize)> = self.textures.iter().map(|(k, t)| (t.last_used, *k)).collect();
        by_age.sort_unstable();
        for (used, k) in by_age {
            if total <= BUDGET * 3 / 4 || used == self.frame {
                break;
            }
            if let Some(t) = self.textures.remove(&k) {
                total -= t.img.width * t.img.height * t.img.layout.bytes_per_texel();
                self.destroy_image(&t.img);
            }
        }
    }

    unsafe fn white_descriptor(&mut self) -> Option<Handle> {
        if let Some((_, d)) = &self.white {
            return Some(*d);
        }
        let img = self.create_image(1, 1, TexelLayout::Rgba8, IMG_USAGE_SAMPLED | IMG_USAGE_TRANSFER_DST)?;
        let d = self.alloc_descriptor(img.view)?;
        self.white = Some((img, d));
        Some(d)
    }

    /// Render `draws` into `target`, then copy the result back to its CPU bytes.
    unsafe fn render(&mut self, target: &GpuTexRef, draws: &[GpuDraw]) -> bool {
        self.frame += 1;
        let frame = self.frame;
        if frame % 120 == 0 {
            self.evict();
        }
        let (tw, th) = (target.width, target.height);
        let fmt = target.layout.vk_format();
        let Some((render_pass, pipelines)) = self.pass_for(fmt) else { return false };

        // --- Target image -------------------------------------------------
        let tkey = Arc::as_ptr(&target.pixels) as usize;
        let stale = self
            .targets
            .get(&tkey)
            .is_some_and(|t| t.img.width != tw || t.img.height != th || t.img.layout != target.layout || t.owner.strong_count() == 0);
        if stale {
            if let Some(t) = self.targets.remove(&tkey) {
                (self.f.destroy_framebuffer)(self.device, t.framebuffer, std::ptr::null());
                self.destroy_image(&t.img);
            }
        }
        if !self.targets.contains_key(&tkey) {
            let Some(img) = self.create_image(
                tw,
                th,
                target.layout,
                IMG_USAGE_COLOR_ATTACHMENT | IMG_USAGE_TRANSFER_SRC | IMG_USAGE_TRANSFER_DST,
            ) else {
                return false;
            };
            let fci = FramebufferCreateInfo {
                s_type: ST_FRAMEBUFFER,
                p_next: std::ptr::null(),
                flags: 0,
                render_pass,
                attachment_count: 1,
                p_attachments: &img.view,
                width: tw as u32,
                height: th as u32,
                layers: 1,
            };
            let mut fb = 0;
            if (self.f.create_framebuffer)(self.device, &fci, std::ptr::null(), &mut fb) != VK_SUCCESS {
                self.destroy_image(&img);
                return false;
            }
            self.targets.insert(
                tkey,
                Target { owner: Arc::downgrade(&target.pixels), version: 0, img, framebuffer: fb, last_used: frame },
            );
        }

        // --- Gather uploads (target first, then sources) -------------------
        let target_bytes = tw * th * 4;
        struct Upload {
            offset: usize,
            key: usize,
            is_target: bool,
            version: u64,
        }
        let mut uploads: Vec<Upload> = Vec::new();
        let mut staged: Vec<u8> = Vec::new();
        {
            let px = target.pixels.read().unwrap();
            let version = target.pixels.version();
            let t = self.targets.get_mut(&tkey).unwrap();
            t.last_used = frame;
            if t.version != version {
                if px.len() < target_bytes {
                    return false;
                }
                uploads.push(Upload { offset: 0, key: tkey, is_target: true, version });
                staged.extend_from_slice(&px[..target_bytes]);
            }
        }
        let mut source_keys: Vec<usize> = Vec::with_capacity(draws.len());
        for d in draws {
            let Some(src) = &d.source else {
                source_keys.push(0);
                continue;
            };
            let key = Arc::as_ptr(&src.pixels) as usize;
            source_keys.push(key);
            if uploads.iter().any(|u| u.key == key && !u.is_target) {
                continue;
            }
            let px = src.pixels.read().unwrap();
            let version = src.pixels.version();
            let cached = self.textures.get(&key);
            let reusable = cached.is_some_and(|c| {
                c.version == version
                    && c.img.width == src.width
                    && c.img.height == src.height
                    && c.img.layout == src.layout
                    && c.owner.strong_count() > 0
            });
            if reusable {
                self.textures.get_mut(&key).unwrap().last_used = frame;
                continue;
            }
            let bytes = src.width * src.height * src.layout.bytes_per_texel();
            if px.len() < bytes || src.width == 0 || src.height == 0 {
                // The CPU path treats undersized sources as white.
                *source_keys.last_mut().unwrap() = 0;
                continue;
            }
            let needs_new = cached.is_none_or(|c| {
                c.img.width != src.width || c.img.height != src.height || c.img.layout != src.layout
            });
            if needs_new {
                if let Some(old) = self.textures.remove(&key) {
                    self.destroy_image(&old.img);
                }
                let Some(img) =
                    self.create_image(src.width, src.height, src.layout, IMG_USAGE_SAMPLED | IMG_USAGE_TRANSFER_DST)
                else {
                    return false;
                };
                let Some(descriptor) = self.alloc_descriptor(img.view) else {
                    self.destroy_image(&img);
                    return false;
                };
                self.textures.insert(
                    key,
                    CachedTexture { owner: Arc::downgrade(&src.pixels), version: 0, img, descriptor, last_used: frame },
                );
            }
            let off = staged.len().next_multiple_of(16);
            staged.resize(off, 0);
            staged.extend_from_slice(&px[..bytes]);
            uploads.push(Upload { offset: off, key, is_target: false, version });
            self.textures.get_mut(&key).unwrap().last_used = frame;
        }
        // Untextured draws (and undersized sources) sample a 1x1 white texel.
        let mut white_offset = None;
        if source_keys.contains(&0) && self.white.is_none() {
            if self.white_descriptor().is_none() {
                return false;
            }
            let off = staged.len().next_multiple_of(16);
            staged.resize(off, 0);
            staged.extend_from_slice(&[255, 255, 255, 255]);
            white_offset = Some(off);
        }

        // --- Vertex data ----------------------------------------------------
        let vert_count: usize = draws.iter().map(|d| d.verts.len()).sum();
        if vert_count == 0 {
            return true;
        }
        if !staged.is_empty() && self.ensure_buffer(0, staged.len(), BUF_USAGE_TRANSFER_SRC).is_none() {
            return false;
        }
        if self.ensure_buffer(2, vert_count * VERTEX_BYTES, BUF_USAGE_VERTEX).is_none()
            || self.ensure_buffer(1, target_bytes, BUF_USAGE_TRANSFER_DST).is_none()
        {
            return false;
        }
        if !staged.is_empty() {
            let up = self.upload.as_ref().unwrap();
            std::ptr::copy_nonoverlapping(staged.as_ptr(), up.mapped, staged.len());
        }
        {
            let vb = self.vertices.as_ref().unwrap();
            let mut dst = vb.mapped as *mut f32;
            for d in draws {
                for v in &d.verts {
                    std::ptr::copy_nonoverlapping(v.as_ptr(), dst, 8);
                    dst = dst.add(8);
                }
            }
        }

        // --- Record ---------------------------------------------------------
        let cb = self.command_buffer;
        (self.f.reset_command_buffer)(cb, 0);
        let bi = CommandBufferBeginInfo {
            s_type: ST_COMMAND_BUFFER_BEGIN,
            p_next: std::ptr::null(),
            flags: 1,
            p_inheritance_info: std::ptr::null(),
        };
        if (self.f.begin_command_buffer)(cb, &bi) != VK_SUCCESS {
            return false;
        }
        if let (Some(off), Some((img, _))) = (white_offset, self.white.as_ref()) {
            self.barrier(img.image, 0, ACCESS_TRANSFER_WRITE, LAYOUT_UNDEFINED, LAYOUT_TRANSFER_DST, STAGE_TOP_OF_PIPE, STAGE_TRANSFER);
            self.copy_to_image(off, img);
            self.barrier(
                img.image,
                ACCESS_TRANSFER_WRITE,
                ACCESS_SHADER_READ,
                LAYOUT_TRANSFER_DST,
                LAYOUT_SHADER_READ_ONLY,
                STAGE_TRANSFER,
                STAGE_FRAGMENT_SHADER,
            );
        }
        let target_img = {
            let t = &self.targets[&tkey];
            (t.img.image, t.framebuffer)
        };
        let target_uploaded = uploads.iter().any(|u| u.is_target);
        for u in &uploads {
            if u.is_target {
                let t = &self.targets[&tkey];
                self.barrier(t.img.image, 0, ACCESS_TRANSFER_WRITE, LAYOUT_UNDEFINED, LAYOUT_TRANSFER_DST, STAGE_TOP_OF_PIPE, STAGE_TRANSFER);
                self.copy_to_image(u.offset, &t.img);
                self.barrier(
                    t.img.image,
                    ACCESS_TRANSFER_WRITE,
                    ACCESS_COLOR_ATTACHMENT_READ | ACCESS_COLOR_ATTACHMENT_WRITE,
                    LAYOUT_TRANSFER_DST,
                    LAYOUT_COLOR_ATTACHMENT,
                    STAGE_TRANSFER,
                    STAGE_COLOR_ATTACHMENT_OUTPUT,
                );
            } else {
                let img = &self.textures[&u.key].img;
                // Previous contents are discarded: the full level is rewritten.
                self.barrier(img.image, ACCESS_SHADER_READ, ACCESS_TRANSFER_WRITE, LAYOUT_UNDEFINED, LAYOUT_TRANSFER_DST, STAGE_FRAGMENT_SHADER, STAGE_TRANSFER);
                self.copy_to_image(u.offset, img);
                self.barrier(
                    img.image,
                    ACCESS_TRANSFER_WRITE,
                    ACCESS_SHADER_READ,
                    LAYOUT_TRANSFER_DST,
                    LAYOUT_SHADER_READ_ONLY,
                    STAGE_TRANSFER,
                    STAGE_FRAGMENT_SHADER,
                );
            }
        }
        if !target_uploaded {
            // The image still holds our last render (left in TRANSFER_SRC).
            self.barrier(
                target_img.0,
                ACCESS_TRANSFER_READ,
                ACCESS_COLOR_ATTACHMENT_READ | ACCESS_COLOR_ATTACHMENT_WRITE,
                LAYOUT_TRANSFER_SRC,
                LAYOUT_COLOR_ATTACHMENT,
                STAGE_TRANSFER,
                STAGE_COLOR_ATTACHMENT_OUTPUT,
            );
        }

        let rbi = RenderPassBeginInfo {
            s_type: ST_RENDER_PASS_BEGIN,
            p_next: std::ptr::null(),
            render_pass,
            framebuffer: target_img.1,
            render_area: Rect2D { x: 0, y: 0, width: tw as u32, height: th as u32 },
            clear_value_count: 0,
            p_clear_values: std::ptr::null(),
        };
        (self.f.cmd_begin_render_pass)(cb, &rbi, 0);
        let viewport = Viewport { x: 0.0, y: 0.0, width: tw as f32, height: th as f32, min_depth: 0.0, max_depth: 1.0 };
        let scissor = Rect2D { x: 0, y: 0, width: tw as u32, height: th as u32 };
        (self.f.cmd_set_viewport)(cb, 0, 1, &viewport);
        (self.f.cmd_set_scissor)(cb, 0, 1, &scissor);
        let vbuf = self.vertices.as_ref().unwrap().buffer;
        let zero = 0u64;
        (self.f.cmd_bind_vertex_buffers)(cb, 0, 1, &vbuf, &zero);
        let white_set = self.white.as_ref().map(|(_, d)| *d).unwrap_or(0);
        let mut bound_pipeline = 0;
        let mut bound_set = 0;
        let mut first = 0u32;
        for (d, &key) in draws.iter().zip(&source_keys) {
            let n = d.verts.len() as u32;
            if n == 0 {
                continue;
            }
            let pipe = pipelines[d.blend as usize];
            if pipe != bound_pipeline {
                (self.f.cmd_bind_pipeline)(cb, 0, pipe);
                bound_pipeline = pipe;
            }
            let set = if key == 0 { white_set } else { self.textures.get(&key).map_or(white_set, |t| t.descriptor) };
            if set != bound_set {
                (self.f.cmd_bind_descriptor_sets)(cb, 0, self.pipeline_layout, 0, 1, &set, 0, std::ptr::null());
                bound_set = set;
            }
            (self.f.cmd_draw)(cb, n, 1, first, 0);
            first += n;
        }
        (self.f.cmd_end_render_pass)(cb);
        // Make the colour writes visible to the readback copy.
        self.barrier(
            target_img.0,
            ACCESS_COLOR_ATTACHMENT_WRITE,
            ACCESS_TRANSFER_READ,
            LAYOUT_TRANSFER_SRC,
            LAYOUT_TRANSFER_SRC,
            STAGE_COLOR_ATTACHMENT_OUTPUT,
            STAGE_TRANSFER,
        );

        // Render pass leaves the target in TRANSFER_SRC.
        let region = BufferImageCopy {
            buffer_offset: 0,
            buffer_row_length: 0,
            buffer_image_height: 0,
            image_subresource: COLOR_LAYERS,
            image_offset: Offset3D::default(),
            image_extent: Extent3D { width: tw as u32, height: th as u32, depth: 1 },
        };
        let rb = self.readback.as_ref().unwrap();
        (self.f.cmd_copy_image_to_buffer)(cb, target_img.0, LAYOUT_TRANSFER_SRC, rb.buffer, 1, &region);
        let mb = MemoryBarrier {
            s_type: ST_MEMORY_BARRIER,
            p_next: std::ptr::null(),
            src_access_mask: ACCESS_TRANSFER_WRITE,
            dst_access_mask: ACCESS_HOST_READ,
        };
        (self.f.cmd_pipeline_barrier)(
            cb,
            STAGE_TRANSFER,
            STAGE_HOST,
            0,
            1,
            &mb as *const MemoryBarrier as *const c_void,
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
        );
        if (self.f.end_command_buffer)(cb) != VK_SUCCESS {
            return false;
        }

        // --- Submit + wait --------------------------------------------------
        {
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
            if (self.f.queue_submit)(self.queue, 1, &si, self.fence) != VK_SUCCESS {
                return false;
            }
        }
        let r = (self.f.wait_for_fences)(self.device, 1, &self.fence, 1, 5_000_000_000);
        (self.f.reset_fences)(self.device, 1, &self.fence);
        if r != VK_SUCCESS {
            gpu_log(&format!("vkWaitForFences returned {r}"));
            return false;
        }

        // Uploaded sources now match the CPU versions they were copied from.
        for u in &uploads {
            if !u.is_target {
                if let Some(t) = self.textures.get_mut(&u.key) {
                    t.version = u.version;
                }
            }
        }

        // --- Copy back --------------------------------------------------------
        let rb = self.readback.as_ref().unwrap();
        let new_version = {
            let mut px = target.pixels.write().unwrap();
            if px.len() < target_bytes {
                return false;
            }
            std::ptr::copy_nonoverlapping(rb.mapped, px.as_mut_ptr(), target_bytes);
            drop(px);
            target.pixels.version()
        };
        if let Some(t) = self.targets.get_mut(&tkey) {
            t.version = new_version;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raster_shaders_have_valid_headers() {
        let v = emit_raster_vertex_spirv();
        let f = emit_raster_fragment_spirv();
        assert!(crate::spirv::validate_spirv_header(&v));
        assert!(crate::spirv::validate_spirv_header(&f));
        // Every instruction's word count must walk exactly to the end.
        for words in [&v, &f] {
            let mut i = 5;
            while i < words.len() {
                let n = (words[i] >> 16) as usize;
                assert!(n > 0);
                i += n;
            }
            assert_eq!(i, words.len());
        }
    }

    #[test]
    fn texel_layouts_follow_metal_formats() {
        assert_eq!(TexelLayout::from_metal_format(80), TexelLayout::Bgra8);
        assert_eq!(TexelLayout::from_metal_format(70), TexelLayout::Rgba8);
        assert_eq!(TexelLayout::from_metal_format(10), TexelLayout::R8);
    }
}

#[cfg(test)]
mod gpu_device_tests {
    use super::*;

    /// Runs only when a Vulkan driver is reachable (e.g. `PEAR_VULKAN_LIB`).
    #[test]
    fn gpu_pass_matches_cpu_rules_when_a_device_exists() {
        if !available() {
            eprintln!("no Vulkan device; skipping");
            return;
        }
        let target = GpuTexRef {
            pixels: Arc::new(TexPixels::new(vec![0, 0, 0, 255].repeat(16))),
            width: 4,
            height: 4,
            layout: TexelLayout::Bgra8,
        };
        // Full-screen quad, untextured, red.
        let q = |x: f32, y: f32| [x, y, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0];
        let verts = vec![q(-1.0, -1.0), q(1.0, -1.0), q(1.0, 1.0), q(-1.0, -1.0), q(1.0, 1.0), q(-1.0, 1.0)];
        assert!(queue_draw(0xfeed, &target, GpuDraw { source: None, blend: false, verts }));
        flush_encoder(0xfeed);
        let px = target.pixels.read().unwrap().clone();
        eprintln!("result {:?}", &px[..16]);
        assert_eq!(&px[..4], &[0, 0, 255, 255]);

        // Textured: 2x2 RGBA green source, white vertex colour.
        let src = GpuTexRef {
            pixels: Arc::new(TexPixels::new([0u8, 255, 0, 255].repeat(4))),
            width: 2,
            height: 2,
            layout: TexelLayout::Rgba8,
        };
        let t = |x: f32, y: f32, u: f32, v: f32| [x, y, u, v, 1.0, 1.0, 1.0, 1.0];
        let verts = vec![
            t(-1.0, -1.0, 0.0, 0.0),
            t(1.0, -1.0, 1.0, 0.0),
            t(1.0, 1.0, 1.0, 1.0),
            t(-1.0, -1.0, 0.0, 0.0),
            t(1.0, 1.0, 1.0, 1.0),
            t(-1.0, 1.0, 0.0, 1.0),
        ];
        let fresh = GpuTexRef { pixels: Arc::new(TexPixels::new(vec![0, 0, 0, 255].repeat(16))), ..target.clone() };
        assert!(queue_draw(0xbeef, &fresh, GpuDraw { source: Some(src.clone()), blend: false, verts: verts.clone() }));
        flush_encoder(0xbeef);
        eprintln!("textured-fresh {:?}", &fresh.pixels.read().unwrap()[..8]);
        let untex: Vec<[f32; 8]> = verts.iter().map(|v| { let mut v = *v; v[4] = 0.0; v[5] = 1.0; v[6] = 1.0; v }).collect();
        assert!(queue_draw(0xbeef, &fresh, GpuDraw { source: None, blend: false, verts: untex }));
        flush_encoder(0xbeef);
        eprintln!("untextured-second {:?}", &fresh.pixels.read().unwrap()[..8]);
        assert!(queue_draw(0xfeed, &target, GpuDraw { source: Some(src.clone()), blend: false, verts: verts.clone() }));
        flush_encoder(0xfeed);
        let px = target.pixels.read().unwrap().clone();
        eprintln!("textured {:?}", &px[..16]);
        assert_eq!(&px[..4], &[0, 255, 0, 255]);

        // R8 source sampled as (r, r, r, 1) times the vertex colour.
        let r8 = GpuTexRef {
            pixels: Arc::new(TexPixels::new(vec![128u8; 4])),
            width: 2,
            height: 2,
            layout: TexelLayout::R8,
        };
        assert!(queue_draw(0xfeed, &target, GpuDraw { source: Some(r8), blend: false, verts }));
        flush_encoder(0xfeed);
        let px = target.pixels.read().unwrap().clone();
        eprintln!("r8 {:?}", &px[..4]);
        assert_eq!(&px[..4], &[128, 128, 128, 255]);
    }
}

#[cfg(test)]
mod air_device_tests {
    use super::*;
    use crate::air;

    /// `PEAR_VULKAN_LIB=... PEAR_AIR_CORPUS=<dir> cargo test -p pear-metal-vk air_corpus_on_gpu -- --nocapture`
    #[test]
    fn air_corpus_on_gpu() {
        let Ok(dir) = std::env::var("PEAR_AIR_CORPUS") else { return };
        if !available() {
            eprintln!("no Vulkan device; skipping");
            return;
        }
        let limit: usize = std::env::var("PEAR_AIR_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.path()).collect();
        files.sort();
        let (mut ok, mut total) = (0, 0);
        let mut errs: HashMap<String, Vec<String>> = HashMap::new();
        for p in files.iter().take(limit) {
            let Ok(t) = air::translate_bitcode(&std::fs::read(p).unwrap()) else { continue };
            total += 1;
            let (vs, fs, vres, fres, attrs, binds, rts) = match t.stage {
                air::Stage::Fragment => {
                    let vs = air::emit_stub_vertex(&t.stage_inputs);
                    (vs, t.spirv.clone(), vec![], t.resources.clone(), vec![], vec![], t.render_targets.clone())
                }
                air::Stage::Vertex => {
                    let attrs: Vec<(u32, u32, u32, u32)> = t
                        .vertex_inputs
                        .iter()
                        .map(|vi| {
                            let fmt = match (vi.integer, vi.components) {
                                (false, 1) => 100,
                                (false, 2) => 103,
                                (false, 3) => 106,
                                (false, _) => 109,
                                (true, 1) => 99,
                                (true, 2) => 102,
                                (true, 3) => 105,
                                (true, _) => 108,
                            };
                            (vi.location, vi.location, fmt, 0)
                        })
                        .collect();
                    let binds: Vec<(u32, u32, bool)> = t.vertex_inputs.iter().map(|vi| (vi.location, 16, false)).collect();
                    (t.spirv.clone(), air::emit_stub_fragment(1), t.resources.clone(), vec![], attrs, binds, vec![0])
                }
            };
            let n_rt = rts.iter().copied().max().map_or(1, |m| m + 1);
            let desc = AirPipelineDesc {
                vs: &vs,
                fs: &fs,
                vs_resources: &vres,
                fs_resources: &fres,
                color_formats: vec![FMT_R8G8B8A8_UNORM; n_rt as usize],
                vertex_bindings: binds,
                vertex_attrs: attrs,
                blend: false,
            };
            match create_air_pipeline(&desc) {
                Ok(_) => ok += 1,
                Err(e) => errs.entry(e).or_default().push(p.file_name().unwrap().to_string_lossy().into_owned()),
            }
        }
        eprintln!("GPU pipelines: {ok}/{total}");
        for (e, v) in &errs {
            eprintln!("{:5} {e}  {:?}", v.len(), v);
        }
    }
}
