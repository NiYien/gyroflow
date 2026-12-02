// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>

use super::wgpu_interop::*;
use crate::gpu::{BufferSource, Buffers, ProcessingDeviceInfo, ProcessingDeviceType};
use crate::stabilization::{KernelParams, KernelParamsFlags};
use crate::stabilization::distortion_models::DistortionModel;
use parking_lot::{Mutex, RwLock};
use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};
use wgpu::Adapter;
use wgpu::BufferUsages;
use wgpu::util::DeviceExt;

#[path = "wgpu_runtime.rs"]
mod runtime;
use runtime::BufferUnmapGuard;

#[derive(Debug)]
pub enum WgpuError {
    RequestDevice(wgpu::RequestDeviceError),
    ParamCheck,
    NoAvailableAdapter,
    Interop(String),
}

#[derive(Clone)]
enum PipelineType {
    None,
    Render(wgpu::RenderPipeline),
    Compute(wgpu::ComputePipeline),
}

// gpu-backend-reuse: everything that identifies a compiled pipeline variant.
// Sizes are deliberately absent — the kernel receives them via uniforms and the
// bind group layout uses runtime-validated (None) minimums for the
// size-dependent bindings, so one compiled pipeline serves every buffer size.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PipelineKey {
    device_instance_id: u64,
    device_key: (usize, u64),
    lens_id: String,
    digital_lens_id: String,
    scalar: String,
    format: wgpu::TextureFormat,
    uses_textures: bool,
    interpolation: i32,
    pix_element_count: i32,
    bytes_per_pixel: i32,
    flags: i32,
}

fn staging_buffer_size(
    metal_u16_buffer_compute: bool,
    output_data: &BufferSource,
    staging_size: i32,
) -> u64 {
    if !metal_u16_buffer_compute && matches!(output_data, BufferSource::Cpu { .. }) {
        staging_size.max(16) as u64
    } else {
        16
    }
}

// gpu-backend-reuse: NLE hosts interleave renders at several sizes (playback
// res + filmstrip thumbnails) on the same effect instance, so wrappers get
// rebuilt constantly. Device creation (100-400ms) and shader/pipeline
// compilation (50-150ms) are size-independent — share them process-wide so a
// rebuild only re-allocates the size-dependent resources (~ms).
fn shared_init_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let v = std::env::var("GYROFLOW_WGPU_SHARED_INIT").unwrap_or_default();
        let enabled = !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no");
        let source = if v.is_empty() { "default" } else { "env" };
        log::info!(target: "gpu", "wgpu shared init resolved: enabled={enabled} source={source}");
        enabled
    })
}

pub struct WgpuWrapper {
    staging_buffer: Option<wgpu::Buffer>,
    timestamps: Option<PassTimestamps>,
    device_name: String,
    #[allow(dead_code)]
    device_instance_id: u64,
    buf_matrices: Option<wgpu::Buffer>,
    buf_coeffs: Option<wgpu::Buffer>,
    buf_params: Option<wgpu::Buffer>,
    buf_mesh_data: Option<wgpu::Buffer>,
    buf_drawing: Option<wgpu::Buffer>,

    in_texture: TextureHolder,
    out_texture: TextureHolder,

    pipeline: PipelineType,
    bind_group: Option<wgpu::BindGroup>,

    queue: wgpu::Queue,
    pub device: wgpu::Device,

    pixel_format: wgpu::TextureFormat,
    padded_out_stride: u32,
    in_size: u64,
    out_size: u64,
    params_size: u64,
    drawing_size: u64,
    metal_u16_buffer_compute: bool,
}

fn metal_u16_buffers_eligible(buffers: &Buffers, params: &KernelParams, format: wgpu::TextureFormat) -> bool {
    if format != wgpu::TextureFormat::Rgba16Uint || params.bytes_per_pixel != 8 || params.pix_element_count != 4
        || !buffers.input.texture_copy || !buffers.output.texture_copy
        || buffers.input.size.2 % 8 != 0 || buffers.output.size.2 % 8 != 0
        || buffers.input.size.0 == 0 || buffers.input.size.1 == 0
        || buffers.output.size.0 == 0 || buffers.output.size.1 == 0
        || buffers.input.size.0.checked_mul(8).is_none_or(|size| size > buffers.input.size.2)
        || buffers.output.size.0.checked_mul(8).is_none_or(|size| size > buffers.output.size.2)
        || buffers.output.rect.is_some_and(|r| r != (0, 0, buffers.output.size.0, buffers.output.size.1))
        || params.output_rect != [0, 0, buffers.output.size.0 as i32, buffers.output.size.1 as i32] {
        return false;
    }
    #[cfg(target_os = "macos")]
    if let (BufferSource::MetalBuffer { buffer: input, command_queue: input_queue },
            BufferSource::MetalBuffer { buffer: output, command_queue: output_queue }) = (&buffers.input.data, &buffers.output.data) {
        return !input.is_null() && !output.is_null() && input != output
            && !input_queue.is_null() && input_queue == output_queue;
    }
    false
}

struct PassTimestamps {
    samples: super::timing::PassSamples,
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    mapped: wgpu::Buffer,
}

impl PassTimestamps {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            samples: super::timing::PassSamples::default(),
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("stabilization pass timing"), ty: wgpu::QueryType::Timestamp, count: 2,
            }),
            resolved: device.create_buffer(&wgpu::BufferDescriptor {
                label: None, size: 16,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            mapped: device.create_buffer(&wgpu::BufferDescriptor {
                label: None, size: 16,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
        }
    }
}
impl Drop for WgpuWrapper {
    fn drop(&mut self) {
        // Release bind group, pipeline, and wgpu texture handles before waiting on the
        // device, so GPU work and wgpu-hal image/dedicated memory destruction complete
        // prior to tearing down any external native handles.
        self.bind_group = None;
        self.pipeline = PipelineType::None;
        self.staging_buffer = None;
        self.timestamps = None;
        self.buf_matrices = None;
        self.buf_coeffs = None;
        self.buf_params = None;
        self.buf_mesh_data = None;
        self.buf_drawing = None;
        self.in_texture.wgpu_texture = None;
        self.in_texture.wgpu_buffer = None;
        self.out_texture.wgpu_texture = None;
        self.out_texture.wgpu_buffer = None;

        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: None,
        });

        self.in_texture.native_texture = None;
        self.out_texture.native_texture = None;
    }
}

lazy_static::lazy_static! {
    static ref INSTANCE: Mutex<wgpu::Instance> = Mutex::new(wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle()));
    static ref ADAPTERS: RwLock<Vec<Adapter>> = RwLock::new(Vec::new());
    static ref ADAPTER_INIT_LOCK: Mutex<()> = Mutex::new(());
    static ref ADAPTER: AtomicUsize = AtomicUsize::new(0);
    // Keyed by (adapter index, host command-queue ptr). wgpu handles are
    // internally ref-counted, so cloning shares the underlying device.
    // Stores `(device_instance_id, device, queue)` so cached pipelines stay
    // scoped to the exact device instance that compiled them.
    static ref SHARED_DEVICES: Mutex<std::collections::HashMap<(usize, u64), (u64, wgpu::Device, wgpu::Queue)>> = Mutex::new(Default::default());
    static ref SHARED_DEVICE_INIT_LOCK: Mutex<()> = Mutex::new(());
    static ref SHARED_PIPELINES: Mutex<std::collections::HashMap<PipelineKey, PipelineType>> = Mutex::new(Default::default());
}
static NEXT_DEVICE_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);

const EXCLUSIONS: &[&'static str] = &["Microsoft Basic Render Driver"];

impl WgpuWrapper {
    pub fn list_devices() -> Vec<ProcessingDeviceInfo> {
        if ADAPTERS.read().is_empty() {
            let _init_guard = ADAPTER_INIT_LOCK.lock();
            if ADAPTERS.read().is_empty() {
                let devices = std::panic::catch_unwind(|| -> Vec<Adapter> {
                    pollster::block_on(INSTANCE.lock().enumerate_adapters(wgpu::Backends::all()))
                        .into_iter()
                        .filter(|x| !EXCLUSIONS.iter().any(|e| x.get_info().name.contains(e)))
                        .collect()
                });
                match devices {
                    Ok(devices) => {
                        *ADAPTERS.write() = devices;
                    }
                    Err(e) => {
                        if let Some(s) = e.downcast_ref::<&str>() {
                            log::error!("Failed to initialize wgpu {}", s);
                        } else if let Some(s) = e.downcast_ref::<String>() {
                            log::error!("Failed to initialize wgpu {}", s);
                        } else {
                            log::error!("Failed to initialize wgpu {:?}", e);
                        }
                    }
                }
            }
        }

        ADAPTERS
            .read()
            .iter()
            .map(|x| {
                let x = x.get_info();
                let device_type = match x.device_type {
                    wgpu::DeviceType::DiscreteGpu => ProcessingDeviceType::Discrete,
                    wgpu::DeviceType::IntegratedGpu => ProcessingDeviceType::Integrated,
                    _ => ProcessingDeviceType::Unknown,
                };
                let vendor = match x.vendor {
                    0x10de => "NVIDIA".to_string(),
                    0x8086 => "Intel".to_string(),
                    0x1002 | 0x1022 => "AMD".to_string(),
                    vendor => format!("{vendor:#06x}"),
                };
                ProcessingDeviceInfo::new(
                    format!("[wgpu] {} ({:?})", x.name, x.backend),
                    x.name,
                    vendor,
                    device_type,
                    "wgpu",
                )
            })
            .collect()
    }

    pub fn set_device(index: usize) -> Option<()> {
        let mut i = 0;
        for a in ADAPTERS.read().iter() {
            if i == index {
                let info = a.get_info();
                log::debug!("WGPU adapter ({i}): {:?}", &info);

                ADAPTER.store(i, SeqCst);
                return Some(());
            }
            i += 1;
        }
        None
    }
    pub fn current_device_index() -> usize {
        ADAPTER.load(SeqCst)
    }
    pub fn get_info() -> Option<String> {
        let lock = ADAPTERS.read();
        if let Some(ref adapter) = lock.get(ADAPTER.load(SeqCst)) {
            let info = adapter.get_info();
            Some(format!("{} ({:?})", info.name, info.backend))
        } else {
            None
        }
    }

    /// A hardware compute adapter matching the selected processing device, or the best available hardware adapter.
    pub fn compute_adapter(selected: Option<usize>) -> Option<Adapter> {
        if ADAPTERS.read().is_empty() { Self::list_devices(); }
        let (entry, first_wgpu) = {
            let devices = crate::stabilization::GPU_LIST.read();
            (selected.and_then(|i| devices.get(i).cloned()), devices.iter().position(|d| d.starts_with("[wgpu]")))
        };
        let adapters = ADAPTERS.read();
        let same = entry.and_then(|entry| {
            if entry.starts_with("[wgpu]") {
                let a = adapters.get(selected?.checked_sub(first_wgpu?)?)?;
                let info = a.get_info();
                (entry == format!("[wgpu] {} ({:?})", info.name, info.backend)).then_some(a)
            } else if entry.starts_with("[OpenCL]") {
                // Match the whole device name, so an RTX 4070 cannot select an RTX 4070 Ti.
                adapters.iter().find(|a| { let name = a.get_info().name; !name.is_empty() && entry.contains(&format!(" {name}: ")) })
            } else { None }
        }).filter(|a| a.get_info().device_type != wgpu::DeviceType::Cpu);
        same.or_else(|| [wgpu::DeviceType::DiscreteGpu, wgpu::DeviceType::IntegratedGpu, wgpu::DeviceType::Other, wgpu::DeviceType::VirtualGpu].iter()
            .find_map(|t| adapters.iter().find(|a| a.get_info().device_type == *t))).cloned()
    }

    pub fn initialize_context() -> Option<(String, String)> {
        let instance = INSTANCE.lock();

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
        }))
        .ok()?;
        let info = adapter.get_info();
        log::debug!("WGPU adapter: {:?}", &info);
        if info.device_type == wgpu::DeviceType::Cpu {
            return None;
        }

        let name = info.name.clone();
        let list_name = format!("[wgpu] {} ({:?})", info.name, info.backend);

        let mut adapters = ADAPTERS.write();
        adapters.push(adapter);
        ADAPTER.store(adapters.len() - 1, SeqCst);

        Some((name, list_name))
    }

    pub fn new(
        params: &KernelParams,
        wgpu_format: (wgpu::TextureFormat, &str, bool),
        distortion_model: DistortionModel,
        digital_lens: Option<DistortionModel>,
        buffers: &Buffers,
        mut drawing_len: usize,
    ) -> Result<Self, WgpuError> {
        let max_matrix_count = 14
            * if (params.flags & 16) == 16 {
                params.width
            } else {
                params.height
            } as usize;

        if params.height < 4
            || params.output_height < 4
            || buffers.input.size.0 < 16
            || buffers.input.size.2 < 16
            || buffers.output.size.0 < 16
            || buffers.output.size.2 < 16
            || params.width > 16384
            || params.output_width > 16384
        {
            return Err(WgpuError::ParamCheck);
        }

        let output_height = buffers.output.size.1 as i32;
        let output_stride = buffers.output.size.2 as i32;
        let metal_u16_buffer_compute = params.flags & KernelParamsFlags::METAL_U16_BUFFER_COMPUTE.bits() != 0;
        if metal_u16_buffer_compute && !metal_u16_buffers_eligible(buffers, params, wgpu_format.0) {
            return Err(WgpuError::ParamCheck);
        }

        let in_size = (buffers.input.size.2 * buffers.input.size.1) as wgpu::BufferAddress;
        let out_size = (buffers.output.size.2 * buffers.output.size.1) as wgpu::BufferAddress;
        let params_size = (max_matrix_count * std::mem::size_of::<f32>()) as wgpu::BufferAddress;

        let drawing_enabled = (params.flags & 8) == 8;

        let mut adapter_id = ADAPTER.load(SeqCst);
        if ADAPTERS.read().get(adapter_id).is_none() {
            let _init_guard = ADAPTER_INIT_LOCK.lock();
            adapter_id = ADAPTER.load(SeqCst);
            if ADAPTERS.read().get(adapter_id).is_none() {
                Self::initialize_context();
            }
        }
        let lock = ADAPTERS.read();
        adapter_id = ADAPTER.load(SeqCst);

        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if let BufferSource::CUDABuffer { .. } = buffers.input.data {
            adapter_id = super::wgpu_interop_cuda::get_current_device_id_by_uuid(&lock);
        }

        if let Some(adapter) = lock.get(adapter_id) {
            let timing_features = runtime::timestamp_features(adapter.get_info().backend, adapter.features());
            log::debug!(
                "WGPU initializing adapter #{adapter_id}: {:?}",
                adapter.get_info()
            );
            // gpu-backend-reuse: reuse one Device/Queue per (adapter, host queue) —
            // `request_device` costs 100-400ms and is fully size-independent.
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let host_queue_key: u64 = match &buffers.input.data {
                BufferSource::Metal { command_queue, .. } | BufferSource::MetalBuffer { command_queue, .. } => *command_queue as u64,
                _ => 0,
            };
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let host_queue_key: u64 = 0;
            let device_key = (adapter_id, host_queue_key);
            let init_t_device = std::time::Instant::now();
            let create_device = || -> Result<(wgpu::Device, wgpu::Queue), WgpuError> {
                match &buffers.input.data {
                #[cfg(any(target_os = "macos", target_os = "ios"))]
                BufferSource::Metal { command_queue, .. }
                | BufferSource::MetalBuffer { command_queue, .. }
                    if !(*command_queue).is_null() =>
                unsafe {
                    use objc2::rc::Retained;
                    use objc2::runtime::ProtocolObject;
                    use objc2_metal::*;
                    use wgpu::hal::api::Metal;

                    let mtl_cq: Retained<ProtocolObject<dyn MTLCommandQueue>> = Retained::retain(
                        *command_queue as *mut ProtocolObject<dyn MTLCommandQueue>,
                    )
                    .unwrap();
                    let mtl_dev = mtl_cq.device();

                    let max_buffer_bits = if cfg!(any(target_os = "android", target_os = "ios")) {
                        29
                    } else {
                        31
                    };
                    let max_storage_buffer_bits =
                        if cfg!(any(target_os = "android", target_os = "ios")) {
                            27
                        } else {
                            31
                        };

                    let adapter_limits = adapter.limits();
                    let mut limits =
                        wgpu::Limits::default().using_resolution(adapter_limits.clone());

                    limits.max_storage_buffers_per_shader_stage =
                        6.min(adapter_limits.max_storage_buffers_per_shader_stage);
                    limits.max_storage_textures_per_shader_stage =
                        4.min(adapter_limits.max_storage_textures_per_shader_stage);
                    limits.max_buffer_size =
                        ((1 << max_buffer_bits) - 1).min(adapter_limits.max_buffer_size);
                    limits.max_storage_buffer_binding_size = ((1 << max_storage_buffer_bits) - 1
                        + 5)
                    .min(adapter_limits.max_storage_buffer_binding_size);

                    adapter
                        .create_device_from_hal(
                            wgpu::hal::OpenDevice::<Metal> {
                                device: <Metal as wgpu::hal::Api>::Device::device_from_raw(
                                    mtl_dev,
                                    timing_features,
                                ),
                                queue: <Metal as wgpu::hal::Api>::Queue::queue_from_raw(
                                    mtl_cq, 1.0,
                                ),
                            },
                            &wgpu::DeviceDescriptor {
                                label: None,
                                required_features: timing_features,
                                required_limits: limits,
                                memory_hints: wgpu::MemoryHints::Performance,
                                trace: wgpu::Trace::Off,
                                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                            },
                        )
                        .map_err(|e| WgpuError::RequestDevice(e))
                },
                _ => {
                    let max_buffer_bits = if cfg!(any(target_os = "android", target_os = "ios")) {
                        29
                    } else {
                        31
                    };
                    let max_storage_buffer_bits =
                        if cfg!(any(target_os = "android", target_os = "ios")) {
                            27
                        } else {
                            31
                        };
                    let adapter_limits = adapter.limits();

                    let mut limits =
                        wgpu::Limits::default().using_resolution(adapter_limits.clone());

                    limits.max_storage_buffers_per_shader_stage =
                        6.min(adapter_limits.max_storage_buffers_per_shader_stage);
                    limits.max_storage_textures_per_shader_stage =
                        4.min(adapter_limits.max_storage_textures_per_shader_stage);
                    limits.max_buffer_size =
                        ((1 << max_buffer_bits) - 1).min(adapter_limits.max_buffer_size);
                    limits.max_storage_buffer_binding_size = ((1 << max_storage_buffer_bits) - 1
                        + 5)
                    .min(adapter_limits.max_storage_buffer_binding_size);

                    let mut result = Err(WgpuError::NoAvailableAdapter);
                    for _ in 0..4 {
                        let device =
                            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                                label: None,
                                required_features: timing_features,
                                required_limits: limits.clone(),
                                memory_hints: wgpu::MemoryHints::Performance,
                                trace: wgpu::Trace::Off,
                                experimental_features: wgpu::ExperimentalFeatures::disabled(),
                            }));
                        if let Err(e) = &device {
                            let e_str = format!("{e:?}");
                            let re = regex::Regex::new("FailedLimit \\{ name: \"(.*?)\", requested: [0-9]+, allowed: ([0-9]+)").unwrap();
                            if let Some(captures) = re.captures(&e_str) {
                                log::debug!("Catching wgpu limit error: {e_str}");
                                let (_, [name, allowed]) = captures.extract();
                                match name {
                                    "max_storage_buffers_per_shader_stage" => {
                                        limits.max_storage_buffers_per_shader_stage =
                                            allowed.parse().unwrap();
                                        continue;
                                    }
                                    "max_storage_textures_per_shader_stage" => {
                                        limits.max_storage_textures_per_shader_stage =
                                            allowed.parse().unwrap();
                                        continue;
                                    }
                                    "max_buffer_size" => {
                                        limits.max_buffer_size = allowed.parse().unwrap();
                                        continue;
                                    }
                                    "max_storage_buffer_binding_size" => {
                                        limits.max_storage_buffer_binding_size =
                                            allowed.parse().unwrap();
                                        continue;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        result = device.map_err(|e| WgpuError::RequestDevice(e));
                        break;
                    }
                    result
                }
                }
            };
            let (device_shared, (device_instance_id, device, queue)) = if shared_init_enabled() {
                if let Some(dq) = SHARED_DEVICES.lock().get(&device_key).cloned() {
                    (true, dq)
                } else {
                    // Serialize cold device creation so concurrent threads share one Device/Queue.
                    let _device_init_guard = SHARED_DEVICE_INIT_LOCK.lock();
                    if let Some(dq) = SHARED_DEVICES.lock().get(&device_key).cloned() {
                        (true, dq)
                    } else {
                        let (device, queue) = create_device()?;
                        device.on_uncaptured_error(std::sync::Arc::new(|e| {
                            log::error!("Uncaptured device error: {e:?}");
                        }));
                        let device_instance_id = NEXT_DEVICE_INSTANCE_ID.fetch_add(1, SeqCst);
                        let entry = (device_instance_id, device.clone(), queue.clone());
                        SHARED_DEVICES.lock().insert(device_key, entry);
                        (false, (device_instance_id, device, queue))
                    }
                }
            } else {
                let (device, queue) = create_device()?;
                device.on_uncaptured_error(std::sync::Arc::new(|e| {
                    log::error!("Uncaptured device error: {e:?}");
                }));
                let device_instance_id = NEXT_DEVICE_INSTANCE_ID.fetch_add(1, SeqCst);
                (false, (device_instance_id, device, queue))
            };
            let device_ms = init_t_device.elapsed().as_millis() as u64;

            if !drawing_enabled {
                drawing_len = 16;
            }

            let init_t_alloc = std::time::Instant::now();
            let backend = adapter.get_info().backend;
            // Placeholder bindings avoid retaining a host image in the wrapper cache.
            let placeholder = || TextureHolder {
                wgpu_texture: None, native_texture: None,
                wgpu_buffer: Some(device.create_buffer(&wgpu::BufferDescriptor {
                    label: None, size: 16, usage: BufferUsages::STORAGE, mapped_at_creation: false,
                })),
            };
            let in_texture = if metal_u16_buffer_compute {
                placeholder()
            } else {
                init_texture(&device, backend, &buffers.input, wgpu_format.0, true).map_err(|e| {
                    log::error!(
                        target: "gpu",
                        "wgpu init_texture(input) failed on {} ({backend:?}): {e}",
                        adapter.get_info().name
                    );
                    WgpuError::Interop(e)
                })?
            };
            let out_texture = if metal_u16_buffer_compute {
                placeholder()
            } else {
                init_texture(&device, backend, &buffers.output, wgpu_format.0, false).map_err(|e| {
                    log::error!(
                        target: "gpu",
                        "wgpu init_texture(output) failed on {} ({backend:?}): {e}",
                        adapter.get_info().name
                    );
                    WgpuError::Interop(e)
                })?
            };

            let uses_textures = in_texture.wgpu_texture.is_some();
            // Kernel source assembly, only needed on a pipeline-cache miss.
            let build_kernel_source = || {
                let mut kernel = include_str!("wgpu_undistort.wgsl").to_string();
                //let mut kernel = std::fs::read_to_string("D:/programowanie/projekty/Rust/gyroflow/src/core/gpu/wgpu_undistort.wgsl").unwrap();

                let mut lens_model_functions = distortion_model.wgsl_functions().to_string();
                let default_digital_lens = "fn digital_undistort_point(uv: vec2<f32>) -> vec2<f32> { return uv; }
                                            fn digital_distort_point  (uv: vec2<f32>) -> vec2<f32> { return uv; }";
                lens_model_functions.push_str(
                    digital_lens
                        .as_ref()
                        .map(|x| x.wgsl_functions())
                        .unwrap_or(default_digital_lens),
                );
                kernel = kernel.replace("LENS_MODEL_FUNCTIONS;", &lens_model_functions);
                kernel = kernel.replace("BUFFER_SCALAR", if metal_u16_buffer_compute { "vec2<u32>" } else { wgpu_format.1 });
                kernel = kernel.replace("SCALAR", wgpu_format.1);
                if uses_textures {
                    while let Some(pos) = kernel.find("{buffer_input}") {
                        kernel.replace_range(pos..kernel.find("{/buffer_input}").unwrap() + 15, "");
                    }
                } else {
                    while let Some(pos) = kernel.find("{texture_input}") {
                        kernel.replace_range(pos..kernel.find("{/texture_input}").unwrap() + 16, "");
                    }
                }
                let (open, close) = if metal_u16_buffer_compute {
                    ("{scalar_buffer_pixels}", "{/scalar_buffer_pixels}")
                } else { ("{packed_buffer_pixels}", "{/packed_buffer_pixels}") };
                while let Some(start) = kernel.find(open) {
                    let end = kernel.find(close).unwrap() + close.len();
                    kernel.replace_range(start..end, "");
                }
                // log::info!("Using kernel: {kernel}");
                kernel
            };

            let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as i32;
            let padding = (align - output_stride % align) % align;
            let padded_out_stride = output_stride + padding;
            let staging_size = padded_out_stride * output_height;

            let staging_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                size: staging_buffer_size(
                    metal_u16_buffer_compute,
                    &buffers.output.data,
                    staging_size,
                ),
                usage: BufferUsages::MAP_READ | BufferUsages::COPY_DST,
                label: None,
                mapped_at_creation: false,
            });
            let buf_matrices = device.create_buffer(&wgpu::BufferDescriptor {
                size: params_size,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                label: None,
                mapped_at_creation: false,
            });
            let buf_params = device.create_buffer(&wgpu::BufferDescriptor {
                size: std::mem::size_of::<KernelParams>() as u64,
                usage: BufferUsages::UNIFORM | BufferUsages::COPY_DST,
                label: None,
                mapped_at_creation: false,
            });
            let buf_drawing = device.create_buffer(&wgpu::BufferDescriptor {
                size: drawing_len as u64,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                label: None,
                mapped_at_creation: false,
            });
            let buf_coeffs = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: bytemuck::cast_slice(&crate::stabilization::COEFFS),
                usage: wgpu::BufferUsages::STORAGE,
            });
            let buf_mesh_data = device.create_buffer(&wgpu::BufferDescriptor {
                size: (crate::gyro_source::splines::MAX_BUFFER_SIZE * std::mem::size_of::<f32>())
                    .max(4096) as _,
                usage: BufferUsages::STORAGE | BufferUsages::COPY_DST,
                label: None,
                mapped_at_creation: false,
            });

            // gpu-backend-reuse: shader compilation + pipeline creation are
            // size-independent (sizes flow in via uniforms and runtime-validated
            // bindings) — look up by variant key before compiling.
            let pipeline_key = PipelineKey {
                device_instance_id,
                device_key,
                lens_id: distortion_model.id().to_string(),
                digital_lens_id: digital_lens.as_ref().map(|x| x.id().to_string()).unwrap_or_default(),
                scalar: wgpu_format.1.to_string(),
                format: wgpu_format.0,
                uses_textures,
                interpolation: params.interpolation,
                pix_element_count: params.pix_element_count,
                bytes_per_pixel: params.bytes_per_pixel,
                flags: params.flags,
            };
            let init_t_compile = std::time::Instant::now();
            let cached_pipeline = if shared_init_enabled() { SHARED_PIPELINES.lock().get(&pipeline_key).cloned() } else { None };
            let pipeline_cached = cached_pipeline.is_some();
            let pipeline = if let Some(p) = cached_pipeline { p } else {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                source: wgpu::ShaderSource::Wgsl(Cow::Owned(build_kernel_source())),
                label: None,
            });
            let bind_group_layout = if uses_textures {
                let sample_type = match wgpu_format.1 {
                    "f32" => wgpu::TextureSampleType::Float { filterable: false },
                    "u32" => wgpu::TextureSampleType::Uint,
                    _ => {
                        log::error!("Unknown texture scalar: {:?}", wgpu_format);
                        wgpu::TextureSampleType::Float { filterable: false }
                    }
                };
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<
                                    KernelParams,
                                >(
                                )
                                    as _),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                // gpu-backend-reuse: size-dependent minimum would tie the
                                // pipeline to one buffer size — validate at bind time instead.
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(
                                    (crate::stabilization::COEFFS.len()
                                        * std::mem::size_of::<f32>())
                                        as _,
                                ),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 3,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(4096),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 4,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 5,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type,
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                    ],
                    label: None,
                })
            } else {
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(std::mem::size_of::<
                                    KernelParams,
                                >(
                                )
                                    as _),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                // gpu-backend-reuse: size-dependent minimum would tie the
                                // pipeline to one buffer size — validate at bind time instead.
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(
                                    (crate::stabilization::COEFFS.len()
                                        * std::mem::size_of::<f32>())
                                        as _,
                                ),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 3,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: wgpu::BufferSize::new(4096),
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 4,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 5,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 6,
                            visibility: wgpu::ShaderStages::COMPUTE,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: false },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                    label: None,
                })
            };

            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: 0,
            });

            let compilation_options = wgpu::PipelineCompilationOptions {
                constants: &[
                    ("100", params.interpolation as f64),
                    ("101", params.pix_element_count as f64),
                    ("102", params.bytes_per_pixel as f64),
                    ("103", params.flags as f64),
                ],
                ..Default::default()
            };

            let built = if uses_textures {
                PipelineType::Render(device.create_render_pipeline(
                    &wgpu::RenderPipelineDescriptor {
                        label: None,
                        layout: Some(&pipeline_layout),
                        vertex: wgpu::VertexState {
                            module: &shader,
                            entry_point: Some("undistort_vertex"),
                            buffers: &[],
                            compilation_options: compilation_options.clone(),
                        },
                        fragment: Some(wgpu::FragmentState {
                            module: &shader,
                            entry_point: Some("undistort_fragment"),
                            targets: &[Some(wgpu::ColorTargetState {
                                format: wgpu_format.0,
                                blend: None,
                                write_mask: wgpu::ColorWrites::default(),
                            })],
                            compilation_options,
                        }),
                        primitive: wgpu::PrimitiveState {
                            topology: wgpu::PrimitiveTopology::TriangleStrip,
                            ..wgpu::PrimitiveState::default()
                        },
                        multiview_mask: None,
                        depth_stencil: None,
                        multisample: wgpu::MultisampleState::default(),
                        cache: Default::default(),
                    },
                ))
            } else {
                PipelineType::Compute(device.create_compute_pipeline(
                    &wgpu::ComputePipelineDescriptor {
                        module: &shader,
                        entry_point: Some("undistort_compute"),
                        label: None,
                        layout: Some(&pipeline_layout),
                        compilation_options,
                        cache: Default::default(),
                    },
                ))
            };
            if shared_init_enabled() {
                let mut cache = SHARED_PIPELINES.lock();
                // Unbounded growth guard: variants are few in practice (lens model x
                // format x flags), a full clear on overflow is simpler than LRU.
                if cache.len() > 64 {
                    cache.clear();
                }
                cache.insert(pipeline_key, built.clone());
            }
            built
            };
            let compile_ms = if pipeline_cached { 0 } else { init_t_compile.elapsed().as_millis() as u64 };

            let bind_group = match &pipeline {
                PipelineType::None => None,
                PipelineType::Render(p) => {
                    Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: None,
                        layout: &p.get_bind_group_layout(0),
                        entries:
                            &[
                                wgpu::BindGroupEntry {
                                    binding: 0,
                                    resource: buf_params.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 1,
                                    resource: buf_matrices.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 2,
                                    resource: buf_coeffs.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 3,
                                    resource: buf_mesh_data.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 4,
                                    resource: buf_drawing.as_entire_binding(),
                                },
                                wgpu::BindGroupEntry {
                                    binding: 5,
                                    resource:
                                        wgpu::BindingResource::TextureView(
                                            &in_texture.wgpu_texture.as_ref().unwrap().create_view(
                                                &wgpu::TextureViewDescriptor::default(),
                                            ),
                                        ),
                                },
                            ],
                    }))
                }
                PipelineType::Compute(p) => Some(
                    device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: None,
                        layout: &p.get_bind_group_layout(0),
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: buf_params.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: buf_matrices.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: buf_coeffs.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 3,
                                resource: buf_mesh_data.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 4,
                                resource: buf_drawing.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 5,
                                resource: in_texture
                                    .wgpu_buffer
                                    .as_ref()
                                    .unwrap()
                                    .as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 6,
                                resource: out_texture
                                    .wgpu_buffer
                                    .as_ref()
                                    .unwrap()
                                    .as_entire_binding(),
                            },
                        ],
                    }),
                ),
            };

            let total_ms = init_t_alloc.elapsed().as_millis() as u64;
            let alloc_ms = total_ms.saturating_sub(compile_ms);
            log::info!(
                target: "gpu",
                "wgpu_init device_ms={device_ms} shared_device={device_shared} compile_ms={compile_ms} pipeline_cached={pipeline_cached} alloc_ms={alloc_ms}",
            );

            let timestamps = (device.features().contains(wgpu::Features::TIMESTAMP_QUERY)
                && matches!(buffers.output.data, BufferSource::Cpu { .. }))
                .then(|| PassTimestamps::new(&device));
            Ok(Self {
                device,
                queue,
                staging_buffer: Some(staging_buffer),
                timestamps,
                device_name: format!("{} ({:?})", adapter.get_info().name, adapter.get_info().backend),
                device_instance_id,
                out_texture,
                in_texture,
                buf_matrices: Some(buf_matrices),
                buf_coeffs: Some(buf_coeffs),
                buf_params: Some(buf_params),
                buf_drawing: Some(buf_drawing),
                buf_mesh_data: Some(buf_mesh_data),
                bind_group,
                pipeline,
                in_size,
                out_size,
                params_size,
                drawing_size: drawing_len as u64,
                pixel_format: wgpu_format.0,
                padded_out_stride: padded_out_stride as u32,
                metal_u16_buffer_compute,
            })
        } else {
            Err(WgpuError::NoAvailableAdapter)
        }
    }

    pub fn undistort_image(
        &self,
        buffers: &mut Buffers,
        itm: &crate::stabilization::FrameTransform,
        drawing_buffer: &[u8],
    ) -> bool {
        super::timing::record_device("wgpu", &self.device_name);
        let matrices = bytemuck::cast_slice(&itm.matrices);

        let in_size = (buffers.input.size.2 * buffers.input.size.1) as u64;
        let out_size = (buffers.output.size.2 * buffers.output.size.1) as u64;
        if self.in_size != in_size {
            log::error!("Buffer size mismatch! {} vs {}", self.in_size, in_size);
            return false;
        }
        if self.out_size != out_size {
            log::error!("Buffer size mismatch! {} vs {}", self.out_size, out_size);
            return false;
        }

        let direct_bind_group = if self.metal_u16_buffer_compute {
            if !metal_u16_buffers_eligible(buffers, &itm.kernel_params, self.pixel_format) { return false; }
            #[cfg(target_os = "macos")]
            {
                let (BufferSource::MetalBuffer { buffer: input, .. },
                     BufferSource::MetalBuffer { buffer: output, .. }, PipelineType::Compute(pipeline))
                    = (&buffers.input.data, &buffers.output.data, &self.pipeline) else { return false; };
                let input = super::wgpu_interop_metal::create_buffer_from_metal(&self.device, *input,
                    self.in_size, BufferUsages::STORAGE);
                let output = super::wgpu_interop_metal::create_buffer_from_metal(&self.device, *output,
                    self.out_size, BufferUsages::STORAGE);
                Some(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None, layout: &pipeline.get_bind_group_layout(0), entries: &[
                        wgpu::BindGroupEntry { binding: 0, resource: self.buf_params.as_ref().unwrap().as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 1, resource: self.buf_matrices.as_ref().unwrap().as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 2, resource: self.buf_coeffs.as_ref().unwrap().as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 3, resource: self.buf_mesh_data.as_ref().unwrap().as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 4, resource: self.buf_drawing.as_ref().unwrap().as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 5, resource: input.as_entire_binding() },
                        wgpu::BindGroupEntry { binding: 6, resource: output.as_entire_binding() },
                    ],
                }))
            }
            #[cfg(not(target_os = "macos"))]
            { return false; }
        } else { None };

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });

        let upload_timer = super::timing::StageTimer::new(super::timing::Stage::Upload);
        let _temp_texture = if self.metal_u16_buffer_compute {
            None
        } else {
            match handle_input_texture(
                &self.device,
                &buffers.input,
                &self.queue,
                &mut encoder,
                &self.in_texture,
                self.pixel_format,
                self.padded_out_stride,
            ) {
                Ok(tex) => tex,
                Err(err) => {
                    log::error!(target: "gpu", "wgpu handle_input_texture failed on {}: {err}", self.device_name);
                    return false;
                }
            }
        };
        drop(upload_timer);

        if self.params_size < matrices.len() as u64 {
            log::error!(
                "Buffer size mismatch! {} vs {}",
                self.params_size,
                matrices.len()
            );
            return false;
        }

        let upload_timer = super::timing::StageTimer::new(super::timing::Stage::Upload);
        self.queue
            .write_buffer(self.buf_matrices.as_ref().unwrap(), 0, matrices);
        self.queue.write_buffer(
            self.buf_params.as_ref().unwrap(),
            0,
            bytemuck::bytes_of(&itm.kernel_params),
        );
        if !drawing_buffer.is_empty() {
            if self.drawing_size < drawing_buffer.len() as u64 {
                log::error!(
                    "Buffer size mismatch! {} vs {}",
                    self.drawing_size,
                    drawing_buffer.len()
                );
                return false;
            }
            self.queue
                .write_buffer(self.buf_drawing.as_ref().unwrap(), 0, drawing_buffer);
        }
        if !itm.mesh_data.is_empty() {
            if self.buf_mesh_data.is_none()
                || (self.buf_mesh_data.as_ref().unwrap().size() as usize * 4) < itm.mesh_data.len()
            {
                log::error!(
                    "Buffer size mismatch buf_mesh_data! {} vs {}",
                    self.buf_mesh_data.as_ref().unwrap().size() * 4,
                    itm.mesh_data.len()
                );
                return false;
            }
            self.queue.write_buffer(
                self.buf_mesh_data.as_ref().unwrap(),
                0,
                bytemuck::cast_slice(&itm.mesh_data),
            );
        }

        drop(upload_timer);
        let timestamp_state = self.timestamps.as_ref().filter(|_| matches!(buffers.output.data, BufferSource::Cpu { .. }));
        let plane = (itm.kernel_params.plane_index as usize).min(3);
        let timestamps = timestamp_state.filter(|t| t.samples.should_sample(plane));
        match &self.pipeline {
            PipelineType::None => {}
            PipelineType::Compute(p) => {
                let mut cpass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                    label: None,
                    timestamp_writes: timestamps.map(|t| wgpu::ComputePassTimestampWrites {
                        query_set: &t.queries, beginning_of_pass_write_index: Some(0), end_of_pass_write_index: Some(1),
                    }),
                });
                cpass.set_pipeline(p);
                cpass.set_bind_group(0, direct_bind_group.as_ref().or(self.bind_group.as_ref()), &[]);
                cpass.dispatch_workgroups(
                    (buffers.output.size.0 as f32 / 8.0).ceil() as u32,
                    (buffers.output.size.1 as f32 / 8.0).ceil() as u32,
                    1,
                );
            }
            PipelineType::Render(p) => {
                let view = self
                    .out_texture
                    .wgpu_texture
                    .as_ref()
                    .unwrap()
                    .create_view(&wgpu::TextureViewDescriptor::default());
                let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    timestamp_writes: timestamps.map(|t| wgpu::RenderPassTimestampWrites {
                        query_set: &t.queries, beginning_of_pass_write_index: Some(0), end_of_pass_write_index: Some(1),
                    }),
                    occlusion_query_set: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    multiview_mask: None,
                    depth_stencil_attachment: None,
                });
                rpass.set_pipeline(p);
                rpass.set_bind_group(0, self.bind_group.as_ref(), &[]);
                rpass.draw(0..6, 0..1);
            }
        }

        let _temp_texture2 = if self.metal_u16_buffer_compute { None } else { handle_output_texture(
            &self.device,
            &buffers.output,
            &self.queue,
            &mut encoder,
            &self.out_texture,
            self.pixel_format,
            self.staging_buffer.as_ref().unwrap(),
            self.padded_out_stride,
        ) };

        if let Some(t) = timestamps {
            encoder.resolve_query_set(&t.queries, 0..2, &t.resolved, 0);
            encoder.copy_buffer_to_buffer(&t.resolved, 0, &t.mapped, 0, 16);
        }
        let wait_timer = super::timing::StageTimer::new(super::timing::Stage::Wait);
        let sub_index = self.queue.submit(Some(encoder.finish()));

        match &mut buffers.output.data {
            BufferSource::Cpu { buffer, .. } => {
                let staging_buffer = self.staging_buffer.as_ref().unwrap();
                let _staging_unmap = BufferUnmapGuard(staging_buffer);
                let buffer_slice = staging_buffer.slice(..);
                let (sender, receiver) = futures_intrusive::channel::shared::oneshot_channel();
                buffer_slice.map_async(wgpu::MapMode::Read, move |v| { let _ = sender.send(v); });

                // Map both results before the existing wait; timestamp collection never adds a wait.
                let timestamp_receiver = timestamps.map(|t| {
                    let unmap = BufferUnmapGuard(&t.mapped);
                    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                    t.mapped.slice(..).map_async(wgpu::MapMode::Read, move |result| { let _ = sender.send(result); });
                    (unmap, receiver)
                });

                if let Err(error) = self.device.poll(wgpu::PollType::Wait {
                    submission_index: None,
                    timeout: None,
                }) {
                    log::error!(target: "gpu", "wgpu readback wait failed: {error:?}");
                    return false;
                }

                let result = pollster::block_on(receiver.receive());
                drop(wait_timer);
                let mut sampled = false;
                if let (Some(t), Some((_unmap, receiver))) = (timestamps, timestamp_receiver) {
                    if matches!(receiver.try_recv(), Ok(Ok(()))) {
                        let data = t.mapped.slice(..).get_mapped_range();
                        let begin = u64::from_ne_bytes(data[0..8].try_into().unwrap());
                        let end = u64::from_ne_bytes(data[8..16].try_into().unwrap());
                        let us = (end.wrapping_sub(begin) as f64 * self.queue.get_timestamp_period() as f64 / 1000.0) as u64;
                        t.samples.record(plane, Some(us));
                        sampled = true;
                        drop(data);
                    } else {
                        t.samples.record(plane, None);
                    }
                }
                // Reuse this plane's last measured pass for unsampled frames, including the final partial interval.
                if let Some(us) = timestamp_state.and_then(|t| t.samples.estimate(plane)) {
                    super::timing::add(super::timing::GpuStageTimes {
                        gpu_pass_us: us, gpu_pass_available: true, gpu_pass_samples: sampled as u64,
                        gpu_pass_count: 1, ..Default::default()
                    });
                }
                if let Some(Ok(())) = result {
                    let _readback_timer = super::timing::StageTimer::new(super::timing::Stage::Readback);
                    let row_bytes = buffers.output.size.2;
                    let expected_out_bytes = buffers.output.size.1.saturating_mul(row_bytes);
                    let expected_staged_bytes = buffers
                        .output
                        .size
                        .1
                        .saturating_mul(self.padded_out_stride as usize);
                    let data = buffer_slice.get_mapped_range();
                    let staged = data.as_ref();
                    if (self.padded_out_stride as usize) < row_bytes
                        || buffer.len() < expected_out_bytes
                        || staged.len() < expected_staged_bytes
                    {
                        let staged_len = staged.len();
                        drop(data);
                        log::error!(
                            target: "gpu",
                            "wgpu readback buffer size mismatch: dst={} (expected >= {}), staged={} (expected >= {}), row_bytes={}, padded_stride={}",
                            buffer.len(),
                            expected_out_bytes,
                            staged_len,
                            expected_staged_bytes,
                            row_bytes,
                            self.padded_out_stride
                        );
                        return false;
                    }
                    if self.padded_out_stride == row_bytes as u32 {
                        // Fast path
                        buffer[..expected_out_bytes].copy_from_slice(&staged[..expected_out_bytes]);
                    } else {
                        // data.as_ref()
                        //     .chunks(self.padded_out_stride as usize)
                        //     .zip(output.chunks_mut(buffers.output_size.2))
                        //     .for_each(|(src, dest)| {
                        //         dest.copy_from_slice(&src[0..buffers.output_size.2]);
                        //     });
                        use rayon::iter::{IndexedParallelIterator, ParallelIterator};
                        use rayon::prelude::{ParallelSlice, ParallelSliceMut};
                        staged[..expected_staged_bytes]
                            .par_chunks(self.padded_out_stride as usize)
                            .zip(buffer[..expected_out_bytes].par_chunks_mut(row_bytes))
                            .for_each(|(src, dest)| {
                                dest.copy_from_slice(&src[0..row_bytes]);
                            });
                    }

                    // We have to make sure all mapped views are dropped before we unmap the buffer.
                    drop(data);
                } else {
                    // TODO change to Result
                    log::error!(target: "gpu", "failed to run compute on wgpu: readback mapping result={result:?}");
                    return false;
                }
            }
            _ => {
                if let Err(err) = handle_output_texture_post(
                    &self.device,
                    &buffers.output,
                    &self.out_texture,
                    self.pixel_format,
                    sub_index,
                ) {
                    log::error!(target: "gpu", "wgpu handle_output_texture_post failed on {}: {err}", self.device_name);
                    return false;
                }
            }
        }

        true
    }
}

pub fn is_buffer_supported(buffers: &Buffers) -> bool {
    match buffers.input.data {
        BufferSource::None => false,
        BufferSource::Cpu { .. } => true,
        BufferSource::OpenGL { .. } => false,
        #[cfg(target_os = "windows")]
        BufferSource::DirectX11 { .. } => true,
        #[cfg(feature = "use-opencl")]
        BufferSource::OpenCL { .. } => false,
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        BufferSource::Vulkan { .. } => true,
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        BufferSource::CUDABuffer { .. } => true,
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        BufferSource::Metal { .. } | BufferSource::MetalBuffer { .. } => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn metal_u16_buffer_requires_distinct_aligned_rgba16_on_one_queue() {
        use crate::gpu::BufferDescription;
        let descriptor = |pointer: usize, queue: usize, stride, copy| BufferDescription {
            size: (16, 16, stride), rect: None,
            data: BufferSource::MetalBuffer { buffer: pointer as _, command_queue: queue as _ },
            rotation: None, texture_copy: copy, post_affine: None, flip_h: false, flip_v: false,
        };
        let mut buffers = Buffers { input: descriptor(1, 3, 128, true), output: descriptor(2, 3, 128, true) };
        let mut params = KernelParams::default();
        params.bytes_per_pixel = 8; params.pix_element_count = 4;
        params.output_rect = [0, 0, 16, 16];
        let valid = |buffers: &Buffers, params: &KernelParams| metal_u16_buffers_eligible(buffers, params, wgpu::TextureFormat::Rgba16Uint);
        assert!(valid(&buffers, &params));
        buffers.output.rect = Some((1, 0, 15, 16)); assert!(!valid(&buffers, &params));
        buffers.output.rect = None;
        assert!(!metal_u16_buffers_eligible(&buffers, &params, wgpu::TextureFormat::Rgba16Float));
        params.bytes_per_pixel = 4; assert!(!valid(&buffers, &params)); params.bytes_per_pixel = 8;
        buffers.output = descriptor(1, 3, 128, true); assert!(!valid(&buffers, &params));
        buffers.output = descriptor(2, 4, 128, true); assert!(!valid(&buffers, &params));
        buffers.output = descriptor(2, 3, 130, true); assert!(!valid(&buffers, &params));
        buffers.output = descriptor(2, 3, 132, true); assert!(!valid(&buffers, &params));
        buffers.output = descriptor(2, 3, 120, true); assert!(!valid(&buffers, &params));
        buffers.output = descriptor(2, 3, 128, false); assert!(!valid(&buffers, &params));
        buffers.input = descriptor(0, 3, 128, true); assert!(!valid(&buffers, &params));
        buffers.input = descriptor(1, 0, 128, true); buffers.output = descriptor(2, 0, 128, true);
        assert!(!valid(&buffers, &params));
    }

    #[test]
    fn staging_buffer_is_minimal_for_non_cpu_outputs() {
        let mut cpu_bytes = vec![0u8; 64];
        let cpu_source = BufferSource::Cpu {
            buffer: &mut cpu_bytes,
        };
        assert_eq!(staging_buffer_size(false, &cpu_source, 4096), 4096);
        assert_eq!(staging_buffer_size(true, &cpu_source, 4096), 16);
        assert_eq!(staging_buffer_size(false, &BufferSource::None, 33_177_600), 16);
        #[cfg(target_os = "windows")]
        {
            let dx_source = BufferSource::DirectX11 {
                texture: std::ptr::null_mut(),
                device: std::ptr::null_mut(),
                device_context: std::ptr::null_mut(),
            };
            assert_eq!(staging_buffer_size(false, &dx_source, 33_177_600), 16);
        }
    }

    #[test]
    fn shared_device_init_is_thread_safe() {
        use crate::gpu::BufferDescription;
        use std::sync::{Arc, Barrier};

        const THREADS: usize = 4;
        let devices = WgpuWrapper::list_devices();
        if devices.is_empty() {
            return;
        }
        let barrier = Arc::new(Barrier::new(THREADS));
        let instance_ids: Vec<u64> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let barrier = Arc::clone(&barrier);
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    let _ = WgpuWrapper::list_devices();
                    let mut in_buf = vec![0u8; 32 * 32 * 4];
                    let mut out_buf = vec![0u8; 32 * 32 * 4];
                    let buffers = Buffers {
                        input: BufferDescription {
                            size: (32, 32, 128),
                            data: BufferSource::Cpu {
                                buffer: &mut in_buf,
                            },
                            ..Default::default()
                        },
                        output: BufferDescription {
                            size: (32, 32, 128),
                            data: BufferSource::Cpu {
                                buffer: &mut out_buf,
                            },
                            ..Default::default()
                        },
                    };
                    let params = KernelParams {
                        width: 32,
                        height: 32,
                        stride: 128,
                        output_width: 32,
                        output_height: 32,
                        output_stride: 128,
                        bytes_per_pixel: 4,
                        pix_element_count: 4,
                        interpolation: 2,
                        matrix_count: 1,
                        ..Default::default()
                    };
                    WgpuWrapper::new(
                        &params,
                        (wgpu::TextureFormat::Rgba8Unorm, "f32", true),
                        DistortionModel::default(),
                        None,
                        &buffers,
                        16,
                    )
                    .expect("concurrent WgpuWrapper::new should succeed")
                    .device_instance_id
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        assert!(
            instance_ids.windows(2).all(|w| w[0] == w[1]),
            "all threads should share one device instance id: {instance_ids:?}"
        );
    }

    #[test]
    fn metal_u16_buffer_compute_wgsl_is_well_formed() {
        for scalar in ["f32", "u32"] {
            validate_kernel_variant(DistortionModel::default(), scalar, false, false);
        }
        validate_kernel_variant(DistortionModel::default(), "u32", false, true);
    }

    #[test]
    fn post_affine_scale_wgsl_is_well_formed() {
        validate_lens_kernel(DistortionModel::default());
    }

    #[test]
    fn sony_spline_and_mesh_wgsl_is_well_formed() {
        validate_lens_kernel(DistortionModel::from_name("sony"));
    }

    #[test]
    fn generic_polynomial_wgsl_is_well_formed() {
        validate_lens_kernel(DistortionModel::from_name("generic_polynomial"));
    }

    fn validate_lens_kernel(model: DistortionModel) {
        validate_kernel_variant(model, "f32", true, false);
    }

    fn validate_kernel_variant(model: DistortionModel, scalar: &str, textures: bool, packed: bool) {
        let kernel = assemble_kernel_variant(model, scalar, textures, packed);
        let module = wgpu::naga::front::wgsl::parse_str(&kernel)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(&kernel)));
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .expect("assembled lens and post-affine WGSL must validate");
    }

    pub(super) fn assemble_kernel_variant(model: DistortionModel, scalar: &str, textures: bool, packed: bool) -> String {
        let mut kernel = include_str!("wgpu_undistort.wgsl").to_string();
        let mut lens_functions = model.wgsl_functions().to_string();
        lens_functions.push_str(
            "fn digital_undistort_point(uv: vec2<f32>) -> vec2<f32> { return uv; }\n\
             fn digital_distort_point(uv: vec2<f32>) -> vec2<f32> { return uv; }",
        );
        kernel = kernel.replace("LENS_MODEL_FUNCTIONS;", &lens_functions);
        kernel = kernel.replace("BUFFER_SCALAR", if packed { "vec2<u32>" } else { scalar });
        kernel = kernel.replace("SCALAR", scalar);
        let (open, close) = if textures { ("{buffer_input}", "{/buffer_input}") }
            else { ("{texture_input}", "{/texture_input}") };
        while let Some(start) = kernel.find(open) {
            let end = kernel.find(close).unwrap() + close.len();
            kernel.replace_range(start..end, "");
        }
        let (open, close) = if packed { ("{scalar_buffer_pixels}", "{/scalar_buffer_pixels}") }
            else { ("{packed_buffer_pixels}", "{/packed_buffer_pixels}") };
        while let Some(start) = kernel.find(open) {
            let end = kernel.find(close).unwrap() + close.len();
            kernel.replace_range(start..end, "");
        }

        kernel
    }
}

#[cfg(test)]
#[path = "wgpu_sampling_tests.rs"]
mod sampling_tests;
