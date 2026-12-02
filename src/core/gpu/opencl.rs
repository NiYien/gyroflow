// SPDX-License-Identifier: GPL-3.0-or-later

#[cfg(test)]
mod sony_kernel_tests {
    use super::*;
    use crate::gpu::{BufferDescription, BufferSource};
    use crate::stabilization::KernelParamsFlags;

    #[test]
    #[ignore = "requires an OpenCL GPU"]
    fn sony_spline_and_mesh_compile_on_opencl() {
        let mut input = vec![0u8; 32 * 32 * 4];
        let mut output = input.clone();
        let buffers = Buffers {
            input: BufferDescription { size: (32, 32, 128), data: BufferSource::Cpu { buffer: &mut input }, ..Default::default() },
            output: BufferDescription { size: (32, 32, 128), data: BufferSource::Cpu { buffer: &mut output }, ..Default::default() },
        };
        let params = KernelParams {
            width: 32, height: 32, stride: 128,
            output_width: 32, output_height: 32, output_stride: 128,
            bytes_per_pixel: 4, pix_element_count: 4, interpolation: 2, matrix_count: 1,
            flags: (KernelParamsFlags::HAS_IBIS_DATA | KernelParamsFlags::HAS_MESH_DATA).bits(),
            ..Default::default()
        };
        let _kernel = OclWrapper::new(
            &params,
            ("uchar4", "convert_uchar4_sat", "float4", "convert_float4"),
            DistortionModel::from_name("sony"), None, &buffers, 16,
        ).expect("the Sony spline and mesh kernel must compile on the selected GPU");
    }

    #[test]
    #[ignore = "requires an OpenCL GPU"]
    fn generic_polynomial_and_mesh_compile_on_opencl() {
        let mut input = vec![0u8; 32 * 32 * 4];
        let mut output = input.clone();
        let buffers = Buffers {
            input: BufferDescription { size: (32, 32, 128), data: BufferSource::Cpu { buffer: &mut input }, ..Default::default() },
            output: BufferDescription { size: (32, 32, 128), data: BufferSource::Cpu { buffer: &mut output }, ..Default::default() },
        };
        let params = KernelParams {
            width: 32, height: 32, stride: 128,
            output_width: 32, output_height: 32, output_stride: 128,
            bytes_per_pixel: 4, pix_element_count: 4, interpolation: 2, matrix_count: 1,
            flags: (KernelParamsFlags::HAS_IBIS_DATA | KernelParamsFlags::HAS_MESH_DATA).bits(),
            ..Default::default()
        };
        let _kernel = OclWrapper::new(
            &params,
            ("uchar4", "convert_uchar4_sat", "float4", "convert_float4"),
            DistortionModel::from_name("generic_polynomial"), None, &buffers, 16,
        ).expect("the GenericPolynomial and mesh kernel must compile on the selected GPU");
    }
}
// Copyright © 2021-2022 Adrian <adrian.eddy at gmail>

#[cfg(test)]
#[path = "opencl_sampling_tests.rs"]
mod sampling_tests;

use super::*;
use crate::stabilization::KernelParams;
use crate::stabilization::distortion_models::DistortionModel;
use ocl::core::{GlTextureTarget, ImageDescriptor, MemObjectType};
use ocl::*;
use parking_lot::{Mutex, RwLock};
use std::collections::HashMap;
use std::ops::DerefMut;

pub struct OclWrapper {
    device_name: String,
    kernel: Kernel,
    src: Buffer<u8>,
    dst: Buffer<u8>,

    queue: Queue,

    image_src: Option<(ocl::Image<u8>, u64)>,
    image_dst: Option<(ocl::Image<u8>, u64)>,

    buf_params: Buffer<u8>,
    buf_drawing: Buffer<u8>,
    buf_mesh_data: Buffer<f32>,
    buf_matrices: Buffer<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SurfaceInteropKey {
    Cpu,
    OpenGL(usize),
    #[cfg(target_os = "windows")]
    DirectX11(usize),
}

impl SurfaceInteropKey {
    fn from_buffers(buffers: Option<&Buffers>) -> Self {
        match buffers.map(|b| &b.input.data) {
            Some(BufferSource::OpenGL { context, .. }) => Self::OpenGL(*context as usize),
            #[cfg(target_os = "windows")]
            Some(BufferSource::DirectX11 { device, .. }) => Self::DirectX11(*device as usize),
            _ => Self::Cpu,
        }
    }

    fn same_interop_kind(self, other: Self) -> bool {
        std::mem::discriminant(&self) == std::mem::discriminant(&other)
    }
}

struct ContextCache<T> {
    device_index: Option<usize>,
    contexts: HashMap<SurfaceInteropKey, T>,
}

impl<T> Default for ContextCache<T> {
    fn default() -> Self {
        Self {
            device_index: None,
            contexts: HashMap::new(),
        }
    }
}

impl<T> ContextCache<T> {
    fn has(&self, device_index: usize, surface_key: SurfaceInteropKey) -> bool {
        self.device_index == Some(device_index) && self.contexts.contains_key(&surface_key)
    }

    fn get(&self, surface_key: SurfaceInteropKey) -> Option<&T> {
        self.contexts.get(&surface_key)
    }

    fn insert(&mut self, device_index: usize, surface_key: SurfaceInteropKey, value: T) {
        if self.device_index != Some(device_index) {
            self.contexts.clear();
            self.device_index = Some(device_index);
        } else {
            // Keep sibling surface kinds (e.g. Cpu export vs DirectX11/OpenGL preview) while
            // replacing any stale handle of the same interop kind.
            self.contexts.retain(|k, _| !k.same_interop_kind(surface_key));
        }
        self.contexts.insert(surface_key, value);
    }
}

pub struct CtxWrapper {
    pub device: Device,
    pub context: Context,
    pub platform: Platform,
}

lazy_static::lazy_static! {
    static ref CONTEXT: RwLock<ContextCache<CtxWrapper>> = RwLock::new(ContextCache::default());
    // Lock order: always acquire CONTEXT_INIT_LOCK before CONTEXT.write(); never lock CONTEXT_INIT_LOCK while holding CONTEXT.
    static ref CONTEXT_INIT_LOCK: Mutex<()> = Mutex::new(());
}

const EXCLUSIONS: &[&'static str] = &["Microsoft Basic Render Driver"];

impl OclWrapper {
    fn get_properties(buffers: Option<&Buffers>) -> ocl::builders::ContextProperties {
        let mut props = ocl::builders::ContextProperties::new();
        if let Some(buffers) = buffers {
            match &buffers.input.data {
                BufferSource::OpenGL {
                    context: _context, ..
                } => {
                    props = ocl_interop::get_properties_list();
                }
                #[cfg(target_os = "windows")]
                BufferSource::DirectX11 { device, .. } => {
                    props.set_property_value(ocl::enums::ContextPropertyValue::D3d11DeviceKhr(
                        *device,
                    ));
                }
                _ => {}
            }
        }
        props
    }

    fn enumerate_devices() -> Vec<(Platform, Device)> {
        let mut devices = Vec::new();
        for p in Platform::list() {
            let Ok(platform_name) = p.name() else {
                continue;
            };
            if let Ok(devs) =
                Device::list(p, Some(ocl::flags::DeviceType::new().gpu().accelerator()))
            {
                for d in devs {
                    let Ok(display_name) = d.name() else {
                        continue;
                    };
                    if d.version().is_err() {
                        continue;
                    }
                    if EXCLUSIONS
                        .iter()
                        .any(|x| display_name.contains(x) || platform_name.contains(x))
                    {
                        continue;
                    }
                    devices.push((p, d));
                }
            }
        }
        devices
    }

    pub fn list_devices() -> Vec<ProcessingDeviceInfo> {
        let devices = std::panic::catch_unwind(|| -> Vec<ProcessingDeviceInfo> {
            Self::enumerate_devices()
                .into_iter()
                .filter_map(|(p, x)| {
                    let platform_name = p.name().ok()?;
                    let display_name = x.name().ok()?;
                    let vendor = x.vendor().unwrap_or_default();
                    let version = x.version().ok()?;
                    let device_type = match x.info(ocl::core::DeviceInfo::HostUnifiedMemory) {
                        Ok(ocl::core::DeviceInfoResult::HostUnifiedMemory(true)) => {
                            ProcessingDeviceType::Integrated
                        }
                        Ok(ocl::core::DeviceInfoResult::HostUnifiedMemory(false)) => {
                            ProcessingDeviceType::Discrete
                        }
                        _ => ProcessingDeviceType::Unknown,
                    };
                    Some(ProcessingDeviceInfo::new(
                        format!("[OpenCL] {platform_name} {display_name}: {version}"),
                        display_name,
                        vendor,
                        device_type,
                        "opencl",
                    ))
                })
                .collect()
        });
        match devices {
            Ok(devices) => {
                return devices;
            }
            Err(e) => {
                if let Some(s) = e.downcast_ref::<&str>() {
                    log::error!("Failed to initialize OpenCL {}", s);
                } else if let Some(s) = e.downcast_ref::<String>() {
                    log::error!("Failed to initialize OpenCL {}", s);
                } else {
                    log::error!("Failed to initialize OpenCL {:?}", e);
                }
            }
        }
        Vec::new()
    }
    pub fn get_info() -> Option<String> {
        let lock = CONTEXT.read();
        lock.contexts
            .get(&SurfaceInteropKey::Cpu)
            .or_else(|| lock.contexts.values().next())
            .and_then(|ctx| ctx.device.name().ok())
    }

    pub fn current_device_index() -> Option<usize> {
        CONTEXT.read().device_index
    }

    pub fn has_active_context(index: usize, buffers: &Buffers) -> bool {
        let surface_key = SurfaceInteropKey::from_buffers(Some(buffers));
        CONTEXT.read().has(index, surface_key)
    }

    fn create_and_store_context_locked(
        index: usize,
        buffers: Option<&Buffers>,
        surface_key: SurfaceInteropKey,
    ) -> ocl::Result<(Device, Context)> {
        let devices = Self::enumerate_devices();
        let Some((p, d)) = devices.get(index).copied() else {
            return Err(ocl::BufferCmdError::MapUnavailable.into());
        };

        ::log::debug!(
            "OpenCL Platform: {}, Device: {} {} (index={}, surface={:?})",
            p.name()?,
            d.vendor()?,
            d.name()?,
            index,
            surface_key
        );

        let context = Context::builder()
            .properties(Self::get_properties(buffers))
            .platform(p)
            .devices(d)
            .build()?;

        let ret_context = context.clone();
        CONTEXT.write().insert(
            index,
            surface_key,
            CtxWrapper {
                device: d,
                context,
                platform: p,
            },
        );
        Ok((d, ret_context))
    }

    pub fn set_device(index: usize, buffers: &Buffers) -> ocl::Result<()> {
        let surface_key = SurfaceInteropKey::from_buffers(Some(buffers));
        if CONTEXT.read().has(index, surface_key) {
            ::log::debug!(
                target: "gpu",
                "Reusing OpenCL context: index={}, surface={:?}",
                index,
                surface_key
            );
            return Ok(());
        }

        let _init_guard = CONTEXT_INIT_LOCK.lock();
        if CONTEXT.read().has(index, surface_key) {
            ::log::debug!(
                target: "gpu",
                "Reusing OpenCL context: index={}, surface={:?}",
                index,
                surface_key
            );
            return Ok(());
        }

        Self::create_and_store_context_locked(index, Some(buffers), surface_key)?;
        Ok(())
    }

    fn initialize_context_locked(buffers: Option<&Buffers>) -> ocl::Result<(String, String)> {
        // List all devices
        Platform::list().iter().for_each(|p| {
            if let Ok(devs) =
                Device::list(p, Some(ocl::flags::DeviceType::new().gpu().accelerator()))
            {
                ::log::debug!(
                    "OpenCL devices: {:?} {:?} {:?}",
                    p.name(),
                    p.version(),
                    devs.iter()
                        .filter_map(|x| x.name().ok())
                        .collect::<Vec<String>>()
                );
            }
        });

        let devices = Self::enumerate_devices();
        let preference = [
            "nvidia",
            "quadro",
            "radeon",
            "geforce",
            "firepro",
            "accelerated parallel processing",
            "graphics",
        ];
        let mut selected = preference.iter().find_map(|pref| {
            devices.iter().enumerate().find_map(|(idx, (p, d))| {
                let name = format!(
                    "{} {}",
                    p.name().unwrap_or_default(),
                    d.name().unwrap_or_default()
                );
                name.to_ascii_lowercase().contains(pref).then_some((idx, *p, *d))
            })
        });
        if selected.is_none() {
            // Try first GPU
            selected = devices.iter().enumerate().find_map(|(idx, (p, d))| {
                if let Ok(ocl::core::DeviceInfoResult::Type(typ)) =
                    d.info(ocl::core::DeviceInfo::Type)
                {
                    if typ == ocl::DeviceType::GPU {
                        return Some((idx, *p, *d));
                    }
                }
                None
            });
        }
        let Some((index, platform, device)) = selected else {
            return Err(ocl::BufferCmdError::MapUnavailable.into());
        };

        let name = format!("{} {}", device.vendor()?, device.name()?);
        let list_name = format!(
            "[OpenCL] {} {}: {}",
            platform.name()?,
            device.name()?,
            device.version()?
        );

        let surface_key = SurfaceInteropKey::from_buffers(buffers);
        if CONTEXT.read().has(index, surface_key) {
            ::log::debug!(
                target: "gpu",
                "Reusing OpenCL context: index={}, surface={:?}",
                index,
                surface_key
            );
            return Ok((name, list_name));
        }

        ::log::debug!(
            "OpenCL Platform: {}, ext: {:?} Device: {} {}",
            platform.name()?,
            platform.extensions()?,
            device.vendor()?,
            device.name()?
        );

        let context = Context::builder()
            .properties(Self::get_properties(buffers))
            .platform(platform)
            .devices(device)
            .build()?;

        CONTEXT.write().insert(
            index,
            surface_key,
            CtxWrapper {
                device,
                context,
                platform,
            },
        );

        Ok((name, list_name))
    }

    pub fn initialize_context(buffers: Option<&Buffers>) -> ocl::Result<(String, String)> {
        let _init_guard = CONTEXT_INIT_LOCK.lock();
        Self::initialize_context_locked(buffers)
    }

    fn ensure_context_for_buffers(buffers: &Buffers) -> ocl::Result<(Device, Context)> {
        let surface_key = SurfaceInteropKey::from_buffers(Some(buffers));
        if let Some(entry) = CONTEXT.read().get(surface_key) {
            return Ok((entry.device, entry.context.clone()));
        }

        let _init_guard = CONTEXT_INIT_LOCK.lock();
        let selected_index = {
            let cache = CONTEXT.read();
            if let Some(entry) = cache.get(surface_key) {
                return Ok((entry.device, entry.context.clone()));
            }
            cache.device_index
        };

        if let Some(index) = selected_index {
            Self::create_and_store_context_locked(index, Some(buffers), surface_key)
        } else {
            Self::initialize_context_locked(Some(buffers))?;
            let cache = CONTEXT.read();
            let entry = cache
                .get(surface_key)
                .ok_or_else(|| ocl::Error::from(ocl::BufferCmdError::MapUnavailable))?;
            Ok((entry.device, entry.context.clone()))
        }
    }

    pub fn new(
        params: &KernelParams,
        ocl_names: (&str, &str, &str, &str),
        distortion_model: DistortionModel,
        digital_lens: Option<DistortionModel>,
        buffers: &Buffers,
        drawing_len: usize,
    ) -> ocl::Result<Self> {
        if params.height < 4 || params.output_height < 4 || params.stride < 1 {
            return Err(ocl::BufferCmdError::AlreadyMapped.into());
        }

        let mut kernel = include_str!("opencl_undistort.cl").to_string();
        // let mut kernel = std::fs::read_to_string("D:/programowanie/projekty/Rust/gyroflow/src/core/gpu/opencl_undistort.cl").unwrap();

        let mut lens_model_functions = distortion_model.opencl_functions().to_string();
        let default_digital_lens = "float2 digital_undistort_point(float2 uv, __global KernelParams *p) { return uv; }
                                        float2 digital_distort_point(float2 uv, __global KernelParams *p) { return uv; }";
        lens_model_functions.push_str(
            digital_lens
                .as_ref()
                .map(|x| x.opencl_functions())
                .unwrap_or(default_digital_lens),
        );

        let mut extensions = String::new();
        if ocl_names.1 == "convert_half4" {
            extensions.push_str(r#"
                #pragma OPENCL EXTENSION cl_khr_fp16 : enable
                half4 convert_half4(float4 v) { half4 out = 0.0; vstore_half4_rte(v, 0, (half *)&out); return out; }
                float4 convert_half4_to_float4(half4 v) { return vload_half4(0, (half*)&v); }
            "#);
        }

        kernel = kernel
            .replace("LENS_MODEL_FUNCTIONS;", &lens_model_functions)
            .replace("EXTENSIONS;", &extensions)
            .replace("DATA_CONVERTF", ocl_names.3)
            .replace("DATA_TYPEF", ocl_names.2)
            .replace("DATA_CONVERT", ocl_names.1)
            .replace("DATA_TYPE", ocl_names.0)
            .replace("PIXEL_BYTES", &format!("{}", params.bytes_per_pixel))
            .replace("INTERPOLATION", &format!("{}", params.interpolation));

        for i in 0..31 {
            let v = 1 << i;
            if v == 4 {
                continue;
            } // Fill with background can be different per frame
            kernel = kernel.replace(
                &format!("(params->flags & {v})"),
                if (params.flags & v) == v {
                    "true"
                } else {
                    "false"
                },
            );
        }

        let (mut device, mut context) = Self::ensure_context_for_buffers(buffers)?;
        let mut ocl_queue = Queue::new(&context, device, None)?;

        let in_desc = ImageDescriptor::new(
            MemObjectType::Image2d,
            buffers.input.size.0,
            buffers.input.size.1,
            1,
            1,
            buffers.input.size.2,
            0,
            None,
        );
        let out_desc = ImageDescriptor::new(
            MemObjectType::Image2d,
            buffers.output.size.0,
            buffers.output.size.1,
            1,
            1,
            buffers.output.size.2,
            0,
            None,
        );

        let resolve_texture =
            |buf: &BufferDescription,
             is_in: bool,
             device: &mut Device,
             context: &mut Context,
             ocl_queue: &mut Queue,
             desc: ImageDescriptor,
             _other_img: Option<&(ocl::Image<u8>, u64)>|
             -> ocl::Result<(Buffer<u8>, Option<(ocl::Image<u8>, u64)>)> {
                match &buf.data {
                    BufferSource::Cpu { buffer } => {
                        let flags = if is_in {
                            MemFlags::new().read_only().host_write_only()
                        } else {
                            MemFlags::new()
                                .write_only()
                                .host_read_only()
                                .alloc_host_ptr()
                        };
                        Ok((
                            Buffer::builder()
                                .queue(ocl_queue.clone())
                                .len(buffer.len())
                                .flags(flags)
                                .build()?,
                            None,
                        ))
                    }
                    BufferSource::OpenCL { queue, .. } => {
                        if !queue.is_null() {
                            let queue_core =
                                unsafe { core::CommandQueue::from_raw_copied_ptr(*queue) };
                            let device_core = queue_core.device()?;
                            let context_core = queue_core.context()?;
                            *device.deref_mut() = device_core;
                            *context.deref_mut() = context_core;

                            *ocl_queue = Queue::new(context, *device, None)?;
                            *ocl_queue.deref_mut() = queue_core;
                        }
                        let flags = if is_in {
                            MemFlags::new().read_only().host_no_access()
                        } else {
                            MemFlags::new().read_write().host_no_access()
                        };
                        Ok((
                            Buffer::builder()
                                .queue(ocl_queue.clone())
                                .len(buf.size.1 * buf.size.2)
                                .flags(flags)
                                .build()?,
                            None,
                        ))
                    }
                    BufferSource::OpenGL { texture, .. } => {
                        let flags = if is_in {
                            MemFlags::new().read_only()
                        } else {
                            MemFlags::new().write_only()
                        };

                        let img = Image::from_gl_texture(
                            ocl_queue.clone(),
                            flags,
                            desc,
                            GlTextureTarget::GlTexture2d,
                            0,
                            *texture,
                        )?;

                        let flags = if is_in {
                            MemFlags::new().read_only().host_no_access()
                        } else {
                            MemFlags::new().read_write().host_no_access()
                        };

                        Ok((
                            Buffer::builder()
                                .queue(ocl_queue.clone())
                                .len(buf.size.1 * buf.size.2)
                                .flags(flags)
                                .build()?,
                            Some((img, *texture as u64)),
                        ))
                    }
                    #[cfg(target_os = "windows")]
                    BufferSource::DirectX11 { texture, .. } => {
                        if is_in {
                            let img = Image::from_d3d11_texture2d(
                                ocl_queue.clone(),
                                MemFlags::new().read_only(),
                                desc,
                                *texture,
                                0,
                            )?;
                            Ok((
                                Buffer::builder()
                                    .queue(ocl_queue.clone())
                                    .len(img.pixel_count() * params.bytes_per_pixel as usize)
                                    .flags(MemFlags::new().read_only().host_no_access())
                                    .build()?,
                                Some((img, *texture as u64)),
                            ))
                        } else {
                            let img = match &buffers.input.data {
                                BufferSource::DirectX11 {
                                    texture: in_texture,
                                    ..
                                } if *texture == *in_texture => {
                                    Some((_other_img.unwrap().0.clone(), *texture as u64))
                                }
                                _ => Some((
                                    Image::from_d3d11_texture2d(
                                        ocl_queue.clone(),
                                        MemFlags::new().write_only(),
                                        desc,
                                        *texture,
                                        0,
                                    )?,
                                    *texture as u64,
                                )),
                            };
                            Ok((
                                Buffer::builder()
                                    .queue(ocl_queue.clone())
                                    .len(
                                        img.as_ref().unwrap().0.pixel_count()
                                            * params.bytes_per_pixel as usize,
                                    )
                                    .flags(MemFlags::new().read_write().host_no_access())
                                    .build()?,
                                img,
                            ))
                        }
                    }
                    _ => panic!("Unsupported buffer {:?}", buf.data),
                }
            };
        let (source_buffer, image_src) = resolve_texture(
            &buffers.input,
            true,
            &mut device,
            &mut context,
            &mut ocl_queue,
            in_desc,
            None,
        )?;
        let (dest_buffer, image_dst) = resolve_texture(
            &buffers.output,
            false,
            &mut device,
            &mut context,
            &mut ocl_queue,
            out_desc,
            image_src.as_ref(),
        )?;

        let program = Program::builder()
            .src(&kernel)
            .devices(device)
            .build(&context)?;

        let max_matrix_count = 14
            * if (params.flags & 16) == 16 {
                params.width
            } else {
                params.height
            };
        let flags = MemFlags::new().read_only().host_write_only();

        let buf_params = Buffer::builder()
            .queue(ocl_queue.clone())
            .flags(flags)
            .len(std::mem::size_of::<KernelParams>())
            .build()?;
        let buf_drawing = Buffer::builder()
            .queue(ocl_queue.clone())
            .flags(flags)
            .len(drawing_len.max(4))
            .build()?;
        let buf_matrices = Buffer::builder()
            .queue(ocl_queue.clone())
            .flags(flags)
            .len(max_matrix_count)
            .build()?;
        let buf_mesh_data = Buffer::builder()
            .queue(ocl_queue.clone())
            .flags(flags)
            .len(crate::gyro_source::splines::MAX_BUFFER_SIZE)
            .build()?;

        let mut builder = Kernel::builder();
        unsafe {
            builder
                .program(&program)
                .name("undistort_image")
                .queue(ocl_queue.clone())
                .global_work_size((buffers.output.size.0, buffers.output.size.1))
                .disable_arg_type_check()
                .arg(&source_buffer)
                .arg(&dest_buffer)
                .arg(&buf_params)
                .arg(&buf_matrices)
                .arg(&buf_drawing)
                .arg(&buf_mesh_data);
        }

        let kernel = builder.build()?;

        // Clear the drawing buffer
        buf_drawing.write(&vec![0u8; buf_drawing.len()]).enq()?;

        Ok(Self {
            device_name: device.name().unwrap_or_default(),
            kernel,
            queue: ocl_queue,
            src: source_buffer,
            dst: dest_buffer,
            image_src,
            image_dst,
            buf_params,
            buf_drawing,
            buf_matrices,
            buf_mesh_data,
        })
    }

    pub fn undistort_image(
        &self,
        buffers: &mut Buffers,
        itm: &crate::stabilization::FrameTransform,
        drawing_buffer: &[u8],
    ) -> ocl::Result<()> {
        super::timing::record_device("opencl", &self.device_name);
        let matrices = unsafe {
            std::slice::from_raw_parts(itm.matrices.as_ptr() as *const f32, itm.matrices.len() * 14)
        };

        let mut _temp1 = None;
        let mut _temp2 = None;

        if self.buf_matrices.len() < matrices.len() {
            log::error!(
                "Buffer size mismatch matrices! {} vs {}",
                self.buf_matrices.len(),
                matrices.len()
            );
            return Ok(());
        }

        if let Some(ref tex) = self.image_src {
            let len = tex.0.pixel_count() * itm.kernel_params.bytes_per_pixel as usize;
            if len != self.src.len() {
                log::error!(
                    "Buffer size mismatch image_src! {} vs {}",
                    self.src.len(),
                    len
                );
                return Ok(());
            }
        }
        if let Some(ref tex) = self.image_dst {
            let len = tex.0.pixel_count() * itm.kernel_params.bytes_per_pixel as usize;
            if len != self.dst.len() {
                log::error!(
                    "Buffer size mismatch image_dst! {} vs {}",
                    self.dst.len(),
                    len
                );
                return Ok(());
            }
        }

        let upload_timer = super::timing::StageTimer::new(super::timing::Stage::Upload);
        if !drawing_buffer.is_empty() {
            if self.buf_drawing.len() != drawing_buffer.len() {
                log::error!(
                    "Buffer size mismatch drawing_buffer! {} vs {}",
                    self.buf_drawing.len(),
                    drawing_buffer.len()
                );
                return Ok(());
            }
            self.buf_drawing.write(drawing_buffer).enq()?;
        }
        if !itm.mesh_data.is_empty() {
            if self.buf_mesh_data.len() < itm.mesh_data.len() {
                log::error!(
                    "Buffer size mismatch buf_mesh_data! {} vs {}",
                    self.buf_mesh_data.len(),
                    itm.mesh_data.len()
                );
                return Ok(());
            }
            self.buf_mesh_data.write(&itm.mesh_data).enq()?;
        }
        match buffers.input.data {
            BufferSource::None => {}
            BufferSource::Cpu { ref buffer } => {
                if self.src.len() != buffer.len() {
                    log::error!(
                        "Buffer size mismatch input! {} vs {}",
                        self.src.len(),
                        buffer.len()
                    );
                    return Ok(());
                }
                self.src.write(buffer as &[u8]).enq()?;
            }
            BufferSource::OpenCL { texture, .. } => unsafe {
                if buffers.input.texture_copy {
                    let len = self.src.len();

                    use ocl::core::AsMem;
                    ocl::ffi::clEnqueueCopyBuffer(
                        self.queue.as_ptr(),
                        texture,
                        self.src.as_mem().as_ptr(),
                        0,
                        0,
                        len,
                        0,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                    );
                } else {
                    let siz = std::mem::size_of::<ocl::ffi::cl_mem>() as usize;
                    self.kernel.set_arg_unchecked(
                        0,
                        core::ArgVal::from_raw(
                            siz,
                            &texture as *const _ as *const std::ffi::c_void,
                            true,
                        ),
                    )?;
                }
            },
            BufferSource::OpenGL { texture, .. } => {
                if let Some(ref tex) = self.image_src {
                    let mut img = &tex.0;
                    if tex.1 != texture as u64 {
                        let desc = ImageDescriptor::new(
                            MemObjectType::Image2d,
                            buffers.input.size.0,
                            buffers.input.size.1,
                            1,
                            1,
                            buffers.input.size.2,
                            0,
                            None,
                        );
                        _temp1 = Some(Image::<u8>::from_gl_texture(
                            self.queue.clone(),
                            MemFlags::new().read_only(),
                            desc,
                            GlTextureTarget::GlTexture2d,
                            0,
                            texture,
                        )?);
                        img = _temp1.as_ref().unwrap();
                    }
                    img.cmd().gl_acquire().enq()?;
                    let _ = img.cmd().copy_to_buffer(&self.src, 0).enq();
                    img.cmd().gl_release().enq()?;
                }
            }
            #[cfg(target_os = "windows")]
            BufferSource::DirectX11 { .. } => {
                if let Some(ref tex) = self.image_src {
                    tex.0.cmd().d3d11_acquire().enq()?;
                    let _ = tex.0.cmd().copy_to_buffer(&self.src, 0).enq();
                    tex.0.cmd().d3d11_release().enq()?;
                }
            }
            _ => panic!("Unsupported input buffer {:?}", buffers.input.data),
        }
        drop(upload_timer);
        match buffers.output.data {
            BufferSource::OpenCL { texture, .. } => unsafe {
                let siz = std::mem::size_of::<ocl::ffi::cl_mem>() as usize;
                self.kernel.set_arg_unchecked(
                    1,
                    core::ArgVal::from_raw(
                        siz,
                        &texture as *const _ as *const std::ffi::c_void,
                        true,
                    ),
                )?;
            },
            _ => {}
        }

        let upload_timer = super::timing::StageTimer::new(super::timing::Stage::Upload);
        self.buf_params
            .write(bytemuck::bytes_of(&itm.kernel_params))
            .enq()?;
        self.buf_matrices.write(matrices).enq()?;
        drop(upload_timer);

        let wait_timer = super::timing::StageTimer::new(super::timing::Stage::Wait);
        unsafe {
            self.kernel.enq()?;
        }

        match &mut buffers.output.data {
            BufferSource::None => {}
            BufferSource::Cpu { buffer, .. } => {
                self.dst.read(&mut **buffer).enq()?;
                drop(wait_timer);
            }
            BufferSource::OpenGL { texture, .. } => {
                if let Some(ref tex) = self.image_dst {
                    let mut img = &tex.0;
                    if tex.1 != *texture as u64 {
                        let desc = ImageDescriptor::new(
                            MemObjectType::Image2d,
                            buffers.output.size.0,
                            buffers.output.size.1,
                            1,
                            1,
                            buffers.output.size.2,
                            0,
                            None,
                        );
                        _temp2 = Some(Image::<u8>::from_gl_texture(
                            self.queue.clone(),
                            MemFlags::new().write_only(),
                            desc,
                            GlTextureTarget::GlTexture2d,
                            0,
                            *texture,
                        )?);
                        img = _temp2.as_ref().unwrap();
                    }

                    img.cmd().gl_acquire().enq()?;
                    if let SpatialDims::Three(w, h, d) = img.dims() {
                        let _ = self
                            .dst
                            .cmd()
                            .copy_to_image(&img, [0, 0, 0], [*w, *h, *d])
                            .enq();
                    }
                    img.cmd().gl_release().enq()?;
                }
            }
            #[cfg(target_os = "windows")]
            BufferSource::DirectX11 { .. } => {
                if let Some(ref tex) = self.image_dst {
                    tex.0.cmd().d3d11_acquire().enq()?;
                    if let SpatialDims::Three(w, h, d) = tex.0.dims() {
                        let _ = self
                            .dst
                            .cmd()
                            .copy_to_image(&tex.0, [0, 0, 0], [*w, *h, *d])
                            .enq();
                    }
                    tex.0.cmd().d3d11_release().enq()?;
                }
            }
            _ => {}
        }

        // self.queue.finish();

        Ok(())
    }
}

pub fn is_buffer_supported(buffers: &Buffers) -> bool {
    match buffers.input.data {
        BufferSource::None => false,
        BufferSource::Cpu { .. } => true,
        BufferSource::OpenGL { .. } => true,
        BufferSource::OpenCL { .. } => true,
        #[cfg(target_os = "windows")]
        BufferSource::DirectX11 { .. } => true,
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        BufferSource::Vulkan { .. } => false,
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        BufferSource::CUDABuffer { .. } => false,
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        BufferSource::Metal { .. } | BufferSource::MetalBuffer { .. } => false,
    }
}

#[cfg(test)]
mod context_cache_tests {
    use super::*;
    use crate::gpu::{BufferDescription, BufferSource, PostAffine};

    #[test]
    fn surface_interop_key_ignores_cpu_dimensions_and_tracks_interop_handles() {
        assert_eq!(SurfaceInteropKey::from_buffers(None), SurfaceInteropKey::Cpu);

        let mut y_in = [0u8; 8];
        let mut y_out = [0u8; 8];
        let y_cpu = Buffers {
            input: BufferDescription {
                size: (6240, 4160, 12480),
                rect: Some((0, 0, 6240, 4160)),
                rotation: Some(0.0),
                data: BufferSource::Cpu { buffer: &mut y_in },
                flip_h: false,
                flip_v: false,
                ..Default::default()
            },
            output: BufferDescription {
                size: (3840, 2160, 7680),
                data: BufferSource::Cpu { buffer: &mut y_out },
                ..Default::default()
            },
        };

        let mut uv_in = [0u8; 16];
        let mut uv_out = [0u8; 16];
        let uv_cpu = Buffers {
            input: BufferDescription {
                size: (3120, 2080, 12480),
                rect: Some((10, 20, 3100, 2040)),
                rotation: Some(15.0),
                data: BufferSource::Cpu { buffer: &mut uv_in },
                post_affine: Some(PostAffine {
                    rotation_deg: 90.0,
                    zoom: 1.5,
                    scale_xy: [1.1, 0.9],
                    offset_norm: [0.05, -0.05],
                }),
                flip_h: true,
                flip_v: true,
                ..Default::default()
            },
            output: BufferDescription {
                size: (1920, 1080, 7680),
                data: BufferSource::Cpu { buffer: &mut uv_out },
                ..Default::default()
            },
        };

        assert_eq!(
            SurfaceInteropKey::from_buffers(Some(&y_cpu)),
            SurfaceInteropKey::from_buffers(Some(&uv_cpu))
        );
        assert_eq!(SurfaceInteropKey::from_buffers(Some(&y_cpu)), SurfaceInteropKey::Cpu);

        let gl_ctx_a = 0x1000usize as *mut std::ffi::c_void;
        let gl_ctx_b = 0x2000usize as *mut std::ffi::c_void;
        let gl_a1 = Buffers {
            input: BufferDescription {
                size: (1920, 1080, 7680),
                data: BufferSource::OpenGL {
                    texture: 11,
                    context: gl_ctx_a,
                },
                ..Default::default()
            },
            output: Default::default(),
        };
        let gl_a2 = Buffers {
            input: BufferDescription {
                size: (3840, 2160, 15360),
                data: BufferSource::OpenGL {
                    texture: 22,
                    context: gl_ctx_a,
                },
                ..Default::default()
            },
            output: Default::default(),
        };
        let gl_b = Buffers {
            input: BufferDescription {
                size: (1920, 1080, 7680),
                data: BufferSource::OpenGL {
                    texture: 11,
                    context: gl_ctx_b,
                },
                ..Default::default()
            },
            output: Default::default(),
        };
        assert_eq!(
            SurfaceInteropKey::from_buffers(Some(&gl_a1)),
            SurfaceInteropKey::from_buffers(Some(&gl_a2))
        );
        assert_ne!(
            SurfaceInteropKey::from_buffers(Some(&gl_a1)),
            SurfaceInteropKey::from_buffers(Some(&gl_b))
        );
        assert_ne!(
            SurfaceInteropKey::from_buffers(Some(&gl_a1)),
            SurfaceInteropKey::Cpu
        );

        #[cfg(target_os = "windows")]
        {
            let dx_dev_a = 0x3000usize as *mut std::ffi::c_void;
            let dx_dev_b = 0x4000usize as *mut std::ffi::c_void;
            let dx_a1 = Buffers {
                input: BufferDescription {
                    size: (1920, 1080, 7680),
                    data: BufferSource::DirectX11 {
                        texture: 0x01usize as *mut std::ffi::c_void,
                        device: dx_dev_a,
                        device_context: 0x10usize as *mut std::ffi::c_void,
                    },
                    ..Default::default()
                },
                output: Default::default(),
            };
            let dx_a2 = Buffers {
                input: BufferDescription {
                    size: (3840, 2160, 15360),
                    data: BufferSource::DirectX11 {
                        texture: 0x02usize as *mut std::ffi::c_void,
                        device: dx_dev_a,
                        device_context: 0x20usize as *mut std::ffi::c_void,
                    },
                    ..Default::default()
                },
                output: Default::default(),
            };
            let dx_b = Buffers {
                input: BufferDescription {
                    size: (1920, 1080, 7680),
                    data: BufferSource::DirectX11 {
                        texture: 0x01usize as *mut std::ffi::c_void,
                        device: dx_dev_b,
                        device_context: 0x10usize as *mut std::ffi::c_void,
                    },
                    ..Default::default()
                },
                output: Default::default(),
            };
            assert_eq!(
                SurfaceInteropKey::from_buffers(Some(&dx_a1)),
                SurfaceInteropKey::from_buffers(Some(&dx_a2))
            );
            assert_ne!(
                SurfaceInteropKey::from_buffers(Some(&dx_a1)),
                SurfaceInteropKey::from_buffers(Some(&dx_b))
            );
            assert_ne!(
                SurfaceInteropKey::from_buffers(Some(&dx_a1)),
                SurfaceInteropKey::from_buffers(Some(&gl_a1))
            );
        }
    }

    #[test]
    fn context_cache_reuses_same_device_coexists_across_surfaces_and_clears_on_device_switch() {
        let mut cache = ContextCache::<&'static str>::default();
        assert!(!cache.has(0, SurfaceInteropKey::Cpu));

        cache.insert(0, SurfaceInteropKey::Cpu, "dev0-cpu");
        assert!(cache.has(0, SurfaceInteropKey::Cpu));
        assert!(!cache.has(1, SurfaceInteropKey::Cpu));
        assert_eq!(cache.get(SurfaceInteropKey::Cpu), Some(&"dev0-cpu"));

        cache.insert(0, SurfaceInteropKey::OpenGL(0x100), "dev0-gl-old");
        assert!(cache.has(0, SurfaceInteropKey::Cpu));
        assert!(cache.has(0, SurfaceInteropKey::OpenGL(0x100)));

        // Replacing the OpenGL interop handle evicts only the old OpenGL entry and preserves Cpu.
        cache.insert(0, SurfaceInteropKey::OpenGL(0x200), "dev0-gl-new");
        assert_eq!(cache.get(SurfaceInteropKey::Cpu), Some(&"dev0-cpu"));
        assert!(!cache.has(0, SurfaceInteropKey::OpenGL(0x100)));
        assert_eq!(
            cache.get(SurfaceInteropKey::OpenGL(0x200)),
            Some(&"dev0-gl-new")
        );

        #[cfg(target_os = "windows")]
        {
            cache.insert(0, SurfaceInteropKey::DirectX11(0x300), "dev0-dx-old");
            cache.insert(0, SurfaceInteropKey::DirectX11(0x400), "dev0-dx-new");
            assert_eq!(cache.get(SurfaceInteropKey::Cpu), Some(&"dev0-cpu"));
            assert!(!cache.has(0, SurfaceInteropKey::DirectX11(0x300)));
            assert_eq!(
                cache.get(SurfaceInteropKey::DirectX11(0x400)),
                Some(&"dev0-dx-new")
            );
        }

        // Switching the active device index clears all entries from the prior device.
        cache.insert(1, SurfaceInteropKey::Cpu, "dev1-cpu");
        assert!(!cache.has(0, SurfaceInteropKey::Cpu));
        assert!(!cache.has(1, SurfaceInteropKey::OpenGL(0x200)));
        assert_eq!(cache.get(SurfaceInteropKey::OpenGL(0x200)), None);
        assert_eq!(cache.get(SurfaceInteropKey::Cpu), Some(&"dev1-cpu"));
    }

    #[test]
    #[ignore = "requires an OpenCL GPU"]
    #[serial_test::serial]
    fn opencl_set_device_reuses_context_across_plane_sizes_and_threads() {
        let mut y_in = vec![0u8; 64];
        let mut y_out = vec![0u8; 64];
        let y_buffers = Buffers {
            input: BufferDescription {
                size: (6240, 4160, 6240 * 2),
                data: BufferSource::Cpu { buffer: &mut y_in },
                ..Default::default()
            },
            output: BufferDescription {
                size: (3840, 2160, 3840 * 2),
                data: BufferSource::Cpu { buffer: &mut y_out },
                ..Default::default()
            },
        };
        OclWrapper::set_device(0, &y_buffers).expect("set_device must succeed on OpenCL GPU");
        let first_ptr = CONTEXT
            .read()
            .get(SurfaceInteropKey::Cpu)
            .expect("Cpu OpenCL context must exist")
            .context
            .as_ptr() as usize;

        let mut uv_in = vec![0u8; 64];
        let mut uv_out = vec![0u8; 64];
        let uv_buffers = Buffers {
            input: BufferDescription {
                size: (3120, 2080, 3120 * 4),
                data: BufferSource::Cpu { buffer: &mut uv_in },
                ..Default::default()
            },
            output: BufferDescription {
                size: (1920, 1080, 1920 * 4),
                data: BufferSource::Cpu { buffer: &mut uv_out },
                ..Default::default()
            },
        };
        assert!(OclWrapper::has_active_context(0, &uv_buffers));
        OclWrapper::set_device(0, &uv_buffers).unwrap();
        let uv_ptr = CONTEXT
            .read()
            .get(SurfaceInteropKey::Cpu)
            .unwrap()
            .context
            .as_ptr() as usize;
        assert_eq!(first_ptr, uv_ptr);

        let handles: Vec<_> = (0..3)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut in_buf = vec![0u8; 64];
                    let mut out_buf = vec![0u8; 64];
                    let buffers = Buffers {
                        input: BufferDescription {
                            size: (6240, 4160, 6240 * 2),
                            data: BufferSource::Cpu {
                                buffer: &mut in_buf,
                            },
                            ..Default::default()
                        },
                        output: BufferDescription {
                            size: (3840, 2160, 3840 * 2),
                            data: BufferSource::Cpu {
                                buffer: &mut out_buf,
                            },
                            ..Default::default()
                        },
                    };
                    OclWrapper::set_device(0, &buffers).unwrap();
                    CONTEXT
                        .read()
                        .get(SurfaceInteropKey::Cpu)
                        .unwrap()
                        .context
                        .as_ptr() as usize
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().unwrap(), first_ptr);
        }
    }
}
