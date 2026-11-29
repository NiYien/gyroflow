// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2022 Adrian <adrian.eddy at gmail>

use ash::vk::{self, ImageCreateInfo};
use wgpu::TextureFormat;
use wgpu::hal::api::Dx12;
use wgpu::hal::api::Vulkan;
use windows::Win32::Foundation::{
    CloseHandle, E_FAIL, GENERIC_ALL, HANDLE, WAIT_ABANDONED, WAIT_EVENT, WAIT_FAILED,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Graphics::{Direct3D11::*, Direct3D12, Dxgi::Common::*, Dxgi::*};
use windows::Win32::System::Threading::{CreateEventA, WaitForSingleObject};
use windows::core::Interface;

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    fn raw(&self) -> HANDLE {
        self.0
    }

    fn into_raw(mut self) -> HANDLE {
        let handle = self.0;
        self.0 = HANDLE::default();
        handle
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn interpret_wait_result(wait: WAIT_EVENT) -> windows::core::Result<()> {
    match wait {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(windows::core::Error::new(
            E_FAIL,
            "Timed out waiting for D3D11 fence completion",
        )),
        WAIT_ABANDONED => Err(windows::core::Error::new(
            E_FAIL,
            "D3D11 fence wait was abandoned",
        )),
        WAIT_FAILED => Err(windows::core::Error::from_thread()),
        other => Err(windows::core::Error::new(
            E_FAIL,
            format!("Unexpected WaitForSingleObject result: 0x{:08x}", other.0),
        )),
    }
}

pub(crate) fn d3d11_shared_texture_misc_flags(existing_flags: u32) -> u32 {
    // Request a plain NT shared handle without KeyedMutex so both Vulkan
    // (VK_EXTERNAL_MEMORY_HANDLE_TYPE_D3D11_TEXTURE_BIT without VK_KHR_win32_keyed_mutex)
    // and D3D12 (OpenSharedHandle) can import the resource cleanly.
    // Cross-API ordering is enforced explicitly by DirectX11Fence + wgpu device.poll(Wait).
    let stripped = existing_flags & !(D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32);
    stripped
        | (D3D11_RESOURCE_MISC_SHARED.0 as u32)
        | (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32)
}

pub(crate) fn vk_image_usage_for_d3d11(is_in: bool) -> vk::ImageUsageFlags {
    if is_in {
        vk::ImageUsageFlags::SAMPLED
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
    } else {
        vk::ImageUsageFlags::COLOR_ATTACHMENT
            | vk::ImageUsageFlags::TRANSFER_SRC
            | vk::ImageUsageFlags::TRANSFER_DST
    }
}

pub(crate) fn select_vulkan_memory_type_index(
    image_type_bits: u32,
    handle_type_bits: Option<u32>,
    memory_types: &[vk::MemoryType],
) -> Result<u32, String> {
    let eligible_bits = match handle_type_bits {
        Some(bits) => image_type_bits & bits,
        None => image_type_bits,
    };
    if eligible_bits == 0 {
        return Err(format!(
            "No compatible Vulkan memory type for imported D3D11 texture (image_bits=0x{image_type_bits:08x}, handle_bits={handle_type_bits:?})"
        ));
    }

    let count = memory_types.len().min(32);
    for (i, mem_type) in memory_types.iter().take(count).enumerate() {
        if (eligible_bits & (1u32 << i)) != 0
            && mem_type
                .property_flags
                .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
        {
            return Ok(i as u32);
        }
    }
    for i in 0..count {
        if (eligible_bits & (1u32 << i)) != 0 {
            return Ok(i as u32);
        }
    }

    Err(format!(
        "Compatible Vulkan memory type bit falls outside reported memory_types (eligible_bits=0x{eligible_bits:08x}, count={})",
        memory_types.len()
    ))
}

pub fn d3d11_context_mutex() -> &'static parking_lot::Mutex<()> {
    static LOCK: std::sync::OnceLock<parking_lot::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| parking_lot::Mutex::new(()))
}

struct D3D11ContextGuard {
    multithread: Option<ID3D11Multithread>,
    _lock: parking_lot::MutexGuard<'static, ()>,
}

impl D3D11ContextGuard {
    /// Serializes immediate-context calls within the plugin and enables D3D11's
    /// driver-level multithread critical section so concurrent host/ANGLE threads
    /// sharing the same `ID3D11DeviceContext` stay protected.
    fn enter(context: &ID3D11DeviceContext) -> Self {
        let lock = d3d11_context_mutex().lock();
        let multithread = context.cast::<ID3D11Multithread>().ok();
        if let Some(ref mt) = multithread {
            unsafe {
                if !mt.GetMultithreadProtected().as_bool() {
                    let _ = mt.SetMultithreadProtected(true);
                }
                mt.Enter();
            }
        }
        Self {
            multithread,
            _lock: lock,
        }
    }
}

impl Drop for D3D11ContextGuard {
    fn drop(&mut self) {
        if let Some(ref mt) = self.multithread {
            unsafe {
                mt.Leave();
            }
        }
    }
}

pub struct DirectX11Fence {
    fence: ID3D11Fence,
    event: HANDLE,
    fence_value: std::sync::atomic::AtomicU64,
    sync_lock: parking_lot::Mutex<()>,
}
unsafe impl Send for DirectX11Fence {}
impl DirectX11Fence {
    pub fn new(device: &ID3D11Device) -> windows::core::Result<Self> {
        unsafe {
            let device = device.cast::<ID3D11Device5>()?;
            let mut fence: Option<ID3D11Fence> = None;

            device.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence)?;
            let fence = fence.ok_or(windows::core::Error::new(E_FAIL, "Failed to create fence"))?;

            let event = CreateEventA(None, false, false, windows::core::PCSTR::null())?;
            if event.is_invalid() {
                return Err(windows::core::Error::from_thread());
            }

            Ok(Self {
                fence,
                event,
                fence_value: Default::default(),
                sync_lock: parking_lot::Mutex::new(()),
            })
        }
    }

    pub fn copy_and_synchronize(
        &self,
        context: &ID3D11DeviceContext,
        dst: &ID3D11Texture2D,
        src: &ID3D11Texture2D,
    ) -> windows::core::Result<()> {
        let _fence_guard = self.sync_lock.lock();
        let context4 = context.cast::<ID3D11DeviceContext4>()?;
        let v = self
            .fence_value
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        unsafe {
            {
                let _ctx_guard = D3D11ContextGuard::enter(context);
                context.CopyResource(dst, src);
                context4.Signal(&self.fence, v)?;
                context.Flush();
            }
            // Wait outside the D3D11 context critical section so blocked waits
            // never stall ANGLE or other D3D11 callers on the shared device.
            self.fence.SetEventOnCompletion(v, self.event)?;
            interpret_wait_result(WaitForSingleObject(self.event, 5000))
        }
    }

    pub fn synchronize(&self, context: &ID3D11DeviceContext) -> windows::core::Result<()> {
        let _fence_guard = self.sync_lock.lock();
        let context4 = context.cast::<ID3D11DeviceContext4>()?;
        let v = self
            .fence_value
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        unsafe {
            {
                let _ctx_guard = D3D11ContextGuard::enter(context);
                context4.Signal(&self.fence, v)?;
                context.Flush();
            }
            self.fence.SetEventOnCompletion(v, self.event)?;
            interpret_wait_result(WaitForSingleObject(self.event, 5000))
        }
    }
}
impl Drop for DirectX11Fence {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.event);
            }
        }
    }
}

pub struct DirectX11SharedTexture {
    intermediate_texture: ID3D11Texture2D,
    fence: DirectX11Fence,
}
impl DirectX11SharedTexture {
    pub fn synchronized_copy_from(
        &self,
        context: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
    ) -> windows::core::Result<()> {
        self.synchronized_copy(context, tex, true)
    }
    pub fn synchronized_copy_to(
        &self,
        context: &ID3D11DeviceContext,
        tex: &ID3D11Texture2D,
    ) -> windows::core::Result<()> {
        self.synchronized_copy(context, tex, false)
    }

    fn synchronized_copy(
        &self,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        from: bool,
    ) -> windows::core::Result<()> {
        if from {
            self.fence
                .copy_and_synchronize(context, &self.intermediate_texture, texture)
        } else {
            self.fence
                .copy_and_synchronize(context, texture, &self.intermediate_texture)
        }
    }
}

pub fn get_shared_texture_d3d11(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
) -> Result<(HANDLE, Option<DirectX11SharedTexture>), Box<dyn std::error::Error>> {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);

        // Reuse the caller's texture directly only when it already exposes a non-keyed-mutex
        // NT shared handle; otherwise create an intermediate shared texture and copy through it.
        let direct_nt_handle_ok = (desc.MiscFlags & (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32))
            != 0
            && (desc.MiscFlags & (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32)) == 0;
        if direct_nt_handle_ok {
            if let Ok(dxgi_resource) = texture.cast::<IDXGIResource1>() {
                if let Ok(handle) = dxgi_resource.CreateSharedHandle(
                    None,
                    DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                    None,
                ) {
                    if !handle.is_invalid() {
                        return Ok((handle, None));
                    }
                }
            }
        }

        // No compatible NT shared handle on the source texture.
        // Create an intermediate NT-shared texture and copy between them with a D3D11 fence.
        desc.MiscFlags = d3d11_shared_texture_misc_flags(desc.MiscFlags);

        let mut new_texture = None;
        device.CreateTexture2D(&desc, None, Some(&mut new_texture))?;
        if let Some(new_texture) = new_texture {
            let dxgi_resource: IDXGIResource1 = new_texture.cast::<IDXGIResource1>()?;
            let handle = OwnedHandle::new(dxgi_resource.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                None,
            )?);
            if handle.raw().is_invalid() {
                return Err("IDXGIResource1::CreateSharedHandle returned an invalid handle".into());
            }

            let fence = DirectX11Fence::new(device)?;
            Ok((
                handle.into_raw(),
                Some(DirectX11SharedTexture {
                    intermediate_texture: new_texture,
                    fence,
                }),
            ))
        } else {
            Err("Call to CreateTexture2D failed".into())
        }
    }
}

pub fn create_vk_image_from_d3d11_texture(
    device: &wgpu::Device,
    d3d11_device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    is_in: bool,
) -> Result<(vk::Image, vk::DeviceMemory, Option<DirectX11SharedTexture>), Box<dyn std::error::Error>>
{
    unsafe {
        let (raw_handle, shared_texture) = get_shared_texture_d3d11(d3d11_device, texture)?;
        let handle = OwnedHandle::new(raw_handle);

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        texture.GetDesc(&mut desc);
        if desc.Width == 0 || desc.Height == 0 {
            return Err(format!(
                "Invalid D3D11 texture dimensions: {}x{}",
                desc.Width, desc.Height
            )
            .into());
        }
        let wgpu_format = try_format_dxgi_to_wgpu(desc.Format)
            .ok_or_else(|| format!("Unsupported DXGI texture format: {:?}", desc.Format))?;

        let hdevice = device
            .as_hal::<Vulkan>()
            .ok_or("WGPU device is not using Vulkan backend")?;
        if !hdevice
            .enabled_device_extensions()
            .contains(&ash::khr::external_memory_win32::NAME)
        {
            return Err("Vulkan device does not enable VK_KHR_external_memory_win32".into());
        }

        let raw_device = hdevice.raw_device();
        let raw_instance = hdevice.shared_instance().raw_instance();
        let handle_type = vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE;

        let mut ext_create_info =
            vk::ExternalMemoryImageCreateInfo::default().handle_types(handle_type);

        let image_create_info = ImageCreateInfo::default()
            .push_next(&mut ext_create_info)
            .image_type(vk::ImageType::TYPE_2D)
            .format(super::wgpu_interop_vulkan::format_wgpu_to_vulkan(
                wgpu_format,
            ))
            .extent(vk::Extent3D {
                width: desc.Width,
                height: desc.Height,
                depth: 1,
            })
            .mip_levels(desc.MipLevels.max(1))
            .array_layers(desc.ArraySize.max(1))
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk_image_usage_for_d3d11(is_in))
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let raw_image = raw_device
            .create_image(&image_create_info, None)
            .map_err(|e| format!("vkCreateImage for D3D11 interop failed: {e:?}"))?;

        let mem_requirements = raw_device.get_image_memory_requirements(raw_image);

        let ext_win32 = ash::khr::external_memory_win32::Device::new(raw_instance, raw_device);
        let mut handle_props = vk::MemoryWin32HandlePropertiesKHR::default();
        let handle_type_bits = match ext_win32.get_memory_win32_handle_properties(
            handle_type,
            handle.raw().0 as vk::HANDLE,
            &mut handle_props,
        ) {
            Ok(()) => Some(handle_props.memory_type_bits),
            Err(vk::Result::ERROR_INVALID_EXTERNAL_HANDLE) => {
                raw_device.destroy_image(raw_image, None);
                return Err(
                    "vkGetMemoryWin32HandlePropertiesKHR returned ERROR_INVALID_EXTERNAL_HANDLE"
                        .into(),
                );
            }
            Err(err) => {
                log::warn!(
                    target: "gpu",
                    "vkGetMemoryWin32HandlePropertiesKHR failed ({err:?}); falling back to image memoryTypeBits"
                );
                None
            }
        };

        let memory_properties =
            raw_instance.get_physical_device_memory_properties(hdevice.raw_physical_device());
        let memory_type_count =
            (memory_properties.memory_type_count as usize).min(memory_properties.memory_types.len());
        let memory_type_index = match select_vulkan_memory_type_index(
            mem_requirements.memory_type_bits,
            handle_type_bits,
            &memory_properties.memory_types[..memory_type_count],
        ) {
            Ok(idx) => idx,
            Err(err) => {
                raw_device.destroy_image(raw_image, None);
                return Err(err.into());
            }
        };

        let mut dedicated_info = vk::MemoryDedicatedAllocateInfo::default().image(raw_image);
        let mut import_memory_info = vk::ImportMemoryWin32HandleInfoKHR::default()
            .handle_type(handle_type)
            .handle(handle.raw().0 as isize);

        let allocate_info = vk::MemoryAllocateInfo::default()
            .allocation_size(mem_requirements.size)
            .memory_type_index(memory_type_index)
            .push_next(&mut dedicated_info)
            .push_next(&mut import_memory_info);

        let allocated_memory = match raw_device.allocate_memory(&allocate_info, None) {
            Ok(mem) => mem,
            Err(e) => {
                raw_device.destroy_image(raw_image, None);
                return Err(format!(
                    "vkAllocateMemory for D3D11 interop failed (size={}, memory_type_index={memory_type_index}): {e:?}",
                    mem_requirements.size
                )
                .into());
            }
        };

        if let Err(e) = raw_device.bind_image_memory(raw_image, allocated_memory, 0) {
            raw_device.free_memory(allocated_memory, None);
            raw_device.destroy_image(raw_image, None);
            return Err(format!("vkBindImageMemory for D3D11 interop failed: {e:?}").into());
        }

        // OwnedHandle closes the NT handle on drop; Vulkan holds its own reference after import.
        Ok((raw_image, allocated_memory, shared_texture))
    }
}

pub fn create_dx12_resource_from_d3d11_texture(
    device: &wgpu::Device,
    d3d11_device: &ID3D11Device,
    texture: &ID3D11Texture2D,
) -> Result<(Direct3D12::ID3D12Resource, Option<DirectX11SharedTexture>), Box<dyn std::error::Error>>
{
    unsafe {
        let (raw_handle, shared_texture) = get_shared_texture_d3d11(d3d11_device, texture)?;
        let handle = OwnedHandle::new(raw_handle);

        let hdevice = device
            .as_hal::<Dx12>()
            .ok_or("WGPU device is not using DX12 backend")?;
        let raw_device = hdevice.raw_device();

        let mut resource = None::<Direct3D12::ID3D12Resource>;
        raw_device.OpenSharedHandle(handle.raw(), &mut resource)?;
        let raw_image = resource.ok_or("ID3D12Device::OpenSharedHandle returned null resource")?;

        Ok((raw_image, shared_texture))
    }
}

pub fn create_texture_from_dx12_resource(
    device: &wgpu::Device,
    resource: Direct3D12::ID3D12Resource,
    desc: &wgpu::TextureDescriptor,
) -> wgpu::Texture {
    unsafe {
        let texture = <Dx12 as wgpu::hal::Api>::Device::texture_from_raw(
            resource,
            desc.format,
            desc.dimension,
            desc.size,
            1,
            1,
        );

        device.create_texture_from_hal::<Dx12>(texture, &desc)
    }
}

pub fn create_dx12_resource_from_vk_image(
    device: &wgpu::Device,
    vk_image: vk::Image,
    vk_device: vk::Device,
    vk_instance: vk::Instance,
) -> Result<Direct3D12::ID3D12Resource, Box<dyn std::error::Error>> {
    unsafe {
        let hdevice = device.as_hal::<Dx12>();
        let raw_image = {
            hdevice.map(|hdevice| {
                let entry = ash::Entry::load().unwrap();
                dbg!("entry");
                let ash_instance = ash::Instance::load(entry.static_fn(), vk_instance);
                dbg!(&ash_instance.handle());

                let ash_device = ash::Device::load(ash_instance.fp_v1_0(), vk_device);
                let handle_type = vk::ExternalMemoryHandleTypeFlags::D3D12_RESOURCE;
                dbg!(&ash_device.handle());

                let mut export_memory_info = vk::ExportMemoryWin32HandleInfoKHR::default()
                    .dw_access(DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0);

                let allocate_info = vk::MemoryAllocateInfo::default()
                    .push_next(&mut export_memory_info)
                    .memory_type_index(0);

                let allocated_memory = ash_device
                    .allocate_memory(&allocate_info, None)
                    .map_err(|e| format!("{e:?}"))?;

                let ext = ash::khr::external_memory_win32::Device::new(&ash_instance, &ash_device);
                let handle = ext
                    .get_memory_win32_handle(
                        &vk::MemoryGetWin32HandleInfoKHR::default()
                            .memory(allocated_memory)
                            .handle_type(handle_type),
                    )
                    .unwrap();

                dbg!(handle);
                //CloseHandle(handle); TODO

                ash_device
                    .bind_image_memory(vk_image, allocated_memory, 0)
                    .map_err(|e| format!("{e:?}"))?;

                let raw_device = hdevice.raw_device();

                let mut resource = None::<Direct3D12::ID3D12Resource>;
                match raw_device.OpenSharedHandle(HANDLE(handle as _), &mut resource) {
                    Ok(_) => Ok(resource.unwrap()),
                    Err(e) => Err(e.to_string()),
                }
            })
        }
        .unwrap()?; // TODO: unwrap

        Ok(raw_image)
    }
}

/*pub fn create_native_shared_texture_dx12(device: &wgpu::Device, desc: &wgpu::TextureDescriptor) -> Result<(Direct3D12::ID3D12Resource, HANDLE, usize), String> {
    unsafe {
        if let Some(hdevice) = device.as_hal::<Dx12>() {
            let raw_device = hdevice.raw_device();

            let mut resource = None::<Direct3D12::ID3D12Resource>;

            { // Texture
                let raw_desc = Direct3D12::D3D12_RESOURCE_DESC {
                    Dimension: Direct3D12::D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Alignment: 0,
                    Width: desc.size.width as u64,
                    Height: desc.size.height,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: format_wgpu_to_dxgi(desc.format).0,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: desc.sample_count,
                        Quality: 0,
                    },
                    Layout: Direct3D12::D3D12_TEXTURE_LAYOUT_UNKNOWN,
                    Flags: Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                };
                let heap_properties = Direct3D12::D3D12_HEAP_PROPERTIES {
                    Type: Direct3D12::D3D12_HEAP_TYPE_CUSTOM,
                    CPUPageProperty: Direct3D12::D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
                    MemoryPoolPreference: Direct3D12::D3D12_MEMORY_POOL_L0,
                    CreationNodeMask: 0,
                    VisibleNodeMask: 0,
                };

                raw_device.CreateCommittedResource(
                    &heap_properties,
                    Direct3D12::D3D12_HEAP_FLAG_SHARED,
                    &raw_desc,
                    Direct3D12::D3D12_RESOURCE_STATE_COMMON,
                    None, // clear value
                    &mut resource,
                ).map_err(|e| format!("{e:?}"))?;
            }

            let resource = resource.unwrap();

            let actual_desc = resource.GetDesc();
            let ai = raw_device.GetResourceAllocationInfo(0, &[actual_desc]);
            let actual_size = ai.SizeInBytes as usize;

            match raw_device.CreateSharedHandle(&resource, None, GENERIC_ALL.0, windows::core::PCWSTR::null()) {
                Ok(handle) => Ok::<(Direct3D12::ID3D12Resource, HANDLE, usize), String>((resource, handle, actual_size)),
                Err(e) => Err(e.to_string())
            }
        }
    }
}*/

pub fn create_native_shared_buffer_dx12(
    device: &wgpu::Device,
    size: usize,
) -> Result<(Direct3D12::ID3D12Resource, HANDLE, usize), String> {
    unsafe {
        let hdevice = device.as_hal::<Dx12>();
        {
            hdevice.map(|hdevice| {
                let raw_device = hdevice.raw_device();

                let mut resource = None::<Direct3D12::ID3D12Resource>;

                {
                    let raw_desc = Direct3D12::D3D12_RESOURCE_DESC {
                        Dimension: Direct3D12::D3D12_RESOURCE_DIMENSION_BUFFER,
                        Alignment: 0,
                        Width: size as u64,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_UNKNOWN,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Layout: Direct3D12::D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        Flags: Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                    };
                    let heap_properties = Direct3D12::D3D12_HEAP_PROPERTIES {
                        Type: Direct3D12::D3D12_HEAP_TYPE_CUSTOM,
                        CPUPageProperty: Direct3D12::D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
                        MemoryPoolPreference: Direct3D12::D3D12_MEMORY_POOL_L0,
                        CreationNodeMask: 0,
                        VisibleNodeMask: 0,
                    };

                    raw_device
                        .CreateCommittedResource(
                            &heap_properties,
                            Direct3D12::D3D12_HEAP_FLAG_SHARED,
                            &raw_desc,
                            Direct3D12::D3D12_RESOURCE_STATE_COMMON,
                            None, // clear value
                            &mut resource,
                        )
                        .map_err(|e| format!("{e:?}"))?;
                }

                let resource = resource.unwrap();

                let actual_desc = resource.GetDesc();
                let ai = raw_device.GetResourceAllocationInfo(0, &[actual_desc]);
                let actual_size = ai.SizeInBytes as usize;

                match raw_device.CreateSharedHandle(
                    &resource,
                    None,
                    GENERIC_ALL.0,
                    windows::core::PCWSTR::null(),
                ) {
                    Ok(handle) => Ok::<(Direct3D12::ID3D12Resource, HANDLE, usize), String>((
                        resource,
                        handle,
                        actual_size,
                    )),
                    Err(e) => Err(e.to_string()),
                }
            })
        }
        .unwrap() // TODO: unwrap
    }
}

pub fn try_format_dxgi_to_wgpu(format: DXGI_FORMAT) -> Option<TextureFormat> {
    Some(match format {
        DXGI_FORMAT_R8_UNORM => TextureFormat::R8Unorm,
        DXGI_FORMAT_R8_SNORM => TextureFormat::R8Snorm,
        DXGI_FORMAT_R8_UINT => TextureFormat::R8Uint,
        DXGI_FORMAT_R8_SINT => TextureFormat::R8Sint,
        DXGI_FORMAT_R16_UINT => TextureFormat::R16Uint,
        DXGI_FORMAT_R16_SINT => TextureFormat::R16Sint,
        DXGI_FORMAT_R16_UNORM => TextureFormat::R16Unorm,
        DXGI_FORMAT_R16_SNORM => TextureFormat::R16Snorm,
        DXGI_FORMAT_R16_FLOAT => TextureFormat::R16Float,
        DXGI_FORMAT_R8G8_UNORM => TextureFormat::Rg8Unorm,
        DXGI_FORMAT_R8G8_SNORM => TextureFormat::Rg8Snorm,
        DXGI_FORMAT_R8G8_UINT => TextureFormat::Rg8Uint,
        DXGI_FORMAT_R8G8_SINT => TextureFormat::Rg8Sint,
        DXGI_FORMAT_R16G16_UNORM => TextureFormat::Rg16Unorm,
        DXGI_FORMAT_R16G16_SNORM => TextureFormat::Rg16Snorm,
        DXGI_FORMAT_R32_UINT => TextureFormat::R32Uint,
        DXGI_FORMAT_R32_SINT => TextureFormat::R32Sint,
        DXGI_FORMAT_R32_FLOAT => TextureFormat::R32Float,
        DXGI_FORMAT_R16G16_UINT => TextureFormat::Rg16Uint,
        DXGI_FORMAT_R16G16_SINT => TextureFormat::Rg16Sint,
        DXGI_FORMAT_R16G16_FLOAT => TextureFormat::Rg16Float,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => TextureFormat::Rgba8Unorm,
        DXGI_FORMAT_R8G8B8A8_UNORM => TextureFormat::Rgba8Unorm,
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => TextureFormat::Rgba8UnormSrgb,
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => TextureFormat::Bgra8UnormSrgb,
        DXGI_FORMAT_R8G8B8A8_SNORM => TextureFormat::Rgba8Snorm,
        DXGI_FORMAT_B8G8R8A8_UNORM => TextureFormat::Bgra8Unorm,
        DXGI_FORMAT_R8G8B8A8_UINT => TextureFormat::Rgba8Uint,
        DXGI_FORMAT_R8G8B8A8_SINT => TextureFormat::Rgba8Sint,
        DXGI_FORMAT_R10G10B10A2_UNORM => TextureFormat::Rgb10a2Unorm,
        DXGI_FORMAT_R10G10B10A2_UINT => TextureFormat::Rgb10a2Uint,
        DXGI_FORMAT_R11G11B10_FLOAT => TextureFormat::Rg11b10Ufloat,
        DXGI_FORMAT_R32G32_UINT => TextureFormat::Rg32Uint,
        DXGI_FORMAT_R32G32_SINT => TextureFormat::Rg32Sint,
        DXGI_FORMAT_R32G32_FLOAT => TextureFormat::Rg32Float,
        DXGI_FORMAT_R16G16B16A16_UINT => TextureFormat::Rgba16Uint,
        DXGI_FORMAT_R16G16B16A16_SINT => TextureFormat::Rgba16Sint,
        DXGI_FORMAT_R16G16B16A16_UNORM => TextureFormat::Rgba16Unorm,
        DXGI_FORMAT_R16G16B16A16_SNORM => TextureFormat::Rgba16Snorm,
        DXGI_FORMAT_R16G16B16A16_FLOAT => TextureFormat::Rgba16Float,
        DXGI_FORMAT_R32G32B32A32_UINT => TextureFormat::Rgba32Uint,
        DXGI_FORMAT_R32G32B32A32_SINT => TextureFormat::Rgba32Sint,
        DXGI_FORMAT_R32G32B32A32_FLOAT => TextureFormat::Rgba32Float,
        DXGI_FORMAT_D32_FLOAT => TextureFormat::Depth32Float,
        DXGI_FORMAT_D32_FLOAT_S8X24_UINT => TextureFormat::Depth32FloatStencil8,
        DXGI_FORMAT_R9G9B9E5_SHAREDEXP => TextureFormat::Rgb9e5Ufloat,
        DXGI_FORMAT_BC1_UNORM => TextureFormat::Bc1RgbaUnorm,
        DXGI_FORMAT_BC1_UNORM_SRGB => TextureFormat::Bc1RgbaUnormSrgb,
        DXGI_FORMAT_BC2_UNORM => TextureFormat::Bc2RgbaUnorm,
        DXGI_FORMAT_BC2_UNORM_SRGB => TextureFormat::Bc2RgbaUnormSrgb,
        DXGI_FORMAT_BC3_UNORM => TextureFormat::Bc3RgbaUnorm,
        DXGI_FORMAT_BC3_UNORM_SRGB => TextureFormat::Bc3RgbaUnormSrgb,
        DXGI_FORMAT_BC4_UNORM => TextureFormat::Bc4RUnorm,
        DXGI_FORMAT_BC4_SNORM => TextureFormat::Bc4RSnorm,
        DXGI_FORMAT_BC5_UNORM => TextureFormat::Bc5RgUnorm,
        DXGI_FORMAT_BC5_SNORM => TextureFormat::Bc5RgSnorm,
        DXGI_FORMAT_BC6H_UF16 => TextureFormat::Bc6hRgbUfloat,
        DXGI_FORMAT_BC6H_SF16 => TextureFormat::Bc6hRgbFloat,
        DXGI_FORMAT_BC7_UNORM => TextureFormat::Bc7RgbaUnorm,
        DXGI_FORMAT_BC7_UNORM_SRGB => TextureFormat::Bc7RgbaUnormSrgb,
        _ => return None,
    })
}

pub fn format_dxgi_to_wgpu(format: DXGI_FORMAT) -> TextureFormat {
    try_format_dxgi_to_wgpu(format).unwrap_or_else(|| panic!("Unsupported texture format: {:?}", format))
}

pub fn format_wgpu_to_dxgi(format: TextureFormat) -> DXGI_FORMAT {
    match format {
        TextureFormat::R8Unorm => DXGI_FORMAT_R8_UNORM,
        TextureFormat::R8Snorm => DXGI_FORMAT_R8_SNORM,
        TextureFormat::R8Uint => DXGI_FORMAT_R8_UINT,
        TextureFormat::R8Sint => DXGI_FORMAT_R8_SINT,
        TextureFormat::R16Uint => DXGI_FORMAT_R16_UINT,
        TextureFormat::R16Sint => DXGI_FORMAT_R16_SINT,
        TextureFormat::R16Unorm => DXGI_FORMAT_R16_UNORM,
        TextureFormat::R16Snorm => DXGI_FORMAT_R16_SNORM,
        TextureFormat::R16Float => DXGI_FORMAT_R16_FLOAT,
        TextureFormat::Rg8Unorm => DXGI_FORMAT_R8G8_UNORM,
        TextureFormat::Rg8Snorm => DXGI_FORMAT_R8G8_SNORM,
        TextureFormat::Rg8Uint => DXGI_FORMAT_R8G8_UINT,
        TextureFormat::Rg8Sint => DXGI_FORMAT_R8G8_SINT,
        TextureFormat::Rg16Unorm => DXGI_FORMAT_R16G16_UNORM,
        TextureFormat::Rg16Snorm => DXGI_FORMAT_R16G16_SNORM,
        TextureFormat::R32Uint => DXGI_FORMAT_R32_UINT,
        TextureFormat::R32Sint => DXGI_FORMAT_R32_SINT,
        TextureFormat::R32Float => DXGI_FORMAT_R32_FLOAT,
        TextureFormat::Rg16Uint => DXGI_FORMAT_R16G16_UINT,
        TextureFormat::Rg16Sint => DXGI_FORMAT_R16G16_SINT,
        TextureFormat::Rg16Float => DXGI_FORMAT_R16G16_FLOAT,
        TextureFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
        TextureFormat::Rgba8UnormSrgb => DXGI_FORMAT_R8G8B8A8_UNORM_SRGB,
        TextureFormat::Bgra8UnormSrgb => DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
        TextureFormat::Rgba8Snorm => DXGI_FORMAT_R8G8B8A8_SNORM,
        TextureFormat::Bgra8Unorm => DXGI_FORMAT_B8G8R8A8_UNORM,
        TextureFormat::Rgba8Uint => DXGI_FORMAT_R8G8B8A8_UINT,
        TextureFormat::Rgba8Sint => DXGI_FORMAT_R8G8B8A8_SINT,
        TextureFormat::Rgb10a2Unorm => DXGI_FORMAT_R10G10B10A2_UNORM,
        TextureFormat::Rg11b10Ufloat => DXGI_FORMAT_R11G11B10_FLOAT,
        TextureFormat::Rg32Uint => DXGI_FORMAT_R32G32_UINT,
        TextureFormat::Rg32Sint => DXGI_FORMAT_R32G32_SINT,
        TextureFormat::Rg32Float => DXGI_FORMAT_R32G32_FLOAT,
        TextureFormat::Rgba16Uint => DXGI_FORMAT_R16G16B16A16_UINT,
        TextureFormat::Rgba16Sint => DXGI_FORMAT_R16G16B16A16_SINT,
        TextureFormat::Rgba16Unorm => DXGI_FORMAT_R16G16B16A16_UNORM,
        TextureFormat::Rgba16Snorm => DXGI_FORMAT_R16G16B16A16_SNORM,
        TextureFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
        TextureFormat::Rgba32Uint => DXGI_FORMAT_R32G32B32A32_UINT,
        TextureFormat::Rgba32Sint => DXGI_FORMAT_R32G32B32A32_SINT,
        TextureFormat::Rgba32Float => DXGI_FORMAT_R32G32B32A32_FLOAT,
        TextureFormat::Depth32Float => DXGI_FORMAT_D32_FLOAT,
        TextureFormat::Depth32FloatStencil8 => DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
        TextureFormat::Rgb9e5Ufloat => DXGI_FORMAT_R9G9B9E5_SHAREDEXP,
        TextureFormat::Bc1RgbaUnorm => DXGI_FORMAT_BC1_UNORM,
        TextureFormat::Bc1RgbaUnormSrgb => DXGI_FORMAT_BC1_UNORM_SRGB,
        TextureFormat::Bc2RgbaUnorm => DXGI_FORMAT_BC2_UNORM,
        TextureFormat::Bc2RgbaUnormSrgb => DXGI_FORMAT_BC2_UNORM_SRGB,
        TextureFormat::Bc3RgbaUnorm => DXGI_FORMAT_BC3_UNORM,
        TextureFormat::Bc3RgbaUnormSrgb => DXGI_FORMAT_BC3_UNORM_SRGB,
        TextureFormat::Bc4RUnorm => DXGI_FORMAT_BC4_UNORM,
        TextureFormat::Bc4RSnorm => DXGI_FORMAT_BC4_SNORM,
        TextureFormat::Bc5RgUnorm => DXGI_FORMAT_BC5_UNORM,
        TextureFormat::Bc5RgSnorm => DXGI_FORMAT_BC5_SNORM,
        TextureFormat::Bc6hRgbUfloat => DXGI_FORMAT_BC6H_UF16,
        TextureFormat::Bc6hRgbFloat => DXGI_FORMAT_BC6H_SF16,
        TextureFormat::Bc7RgbaUnorm => DXGI_FORMAT_BC7_UNORM,
        TextureFormat::Bc7RgbaUnormSrgb => DXGI_FORMAT_BC7_UNORM_SRGB,
        _ => panic!("Unsupported texture format: {:?}", format),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_type(flags: vk::MemoryPropertyFlags) -> vk::MemoryType {
        vk::MemoryType {
            property_flags: flags,
            heap_index: 0,
        }
    }

    #[test]
    fn vulkan_memory_type_selection_intersects_handle_and_image_bits() {
        // Simulate an AMD-style heap layout where type 0 is not valid for the imported handle
        // and type 2 is DEVICE_LOCAL in the intersection.
        let types = [
            mem_type(vk::MemoryPropertyFlags::DEVICE_LOCAL),
            mem_type(vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT),
            mem_type(vk::MemoryPropertyFlags::DEVICE_LOCAL | vk::MemoryPropertyFlags::HOST_VISIBLE),
        ];
        let idx = select_vulkan_memory_type_index(0b111, Some(0b110), &types).unwrap();
        assert_eq!(idx, 2);
    }

    #[test]
    fn vulkan_memory_type_selection_falls_back_when_no_device_local_in_intersection() {
        let types = [
            mem_type(vk::MemoryPropertyFlags::DEVICE_LOCAL),
            mem_type(vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT),
        ];
        let idx = select_vulkan_memory_type_index(0b11, Some(0b10), &types).unwrap();
        assert_eq!(idx, 1);
    }

    #[test]
    fn vulkan_memory_type_selection_rejects_empty_intersection() {
        let types = [
            mem_type(vk::MemoryPropertyFlags::DEVICE_LOCAL),
            mem_type(vk::MemoryPropertyFlags::HOST_VISIBLE),
        ];
        let err = select_vulkan_memory_type_index(0b01, Some(0b10), &types).unwrap_err();
        assert!(err.contains("No compatible Vulkan memory type"));
    }

    #[test]
    fn d3d11_shared_flags_strip_keyed_mutex_and_enable_nt_handle() {
        let flags = d3d11_shared_texture_misc_flags(D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32);
        assert_eq!(flags & (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32), 0);
        assert_ne!(flags & (D3D11_RESOURCE_MISC_SHARED.0 as u32), 0);
        assert_ne!(flags & (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32), 0);
    }

    #[test]
    fn vk_image_usage_includes_sampled_for_input_and_color_attachment_for_output() {
        let in_usage = vk_image_usage_for_d3d11(true);
        assert!(in_usage.contains(vk::ImageUsageFlags::SAMPLED));
        assert!(in_usage.contains(vk::ImageUsageFlags::TRANSFER_SRC));
        assert!(in_usage.contains(vk::ImageUsageFlags::TRANSFER_DST));

        let out_usage = vk_image_usage_for_d3d11(false);
        assert!(out_usage.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT));
        assert!(out_usage.contains(vk::ImageUsageFlags::TRANSFER_SRC));
        assert!(out_usage.contains(vk::ImageUsageFlags::TRANSFER_DST));
    }

    #[test]
    fn wait_result_interpreter_rejects_timeout_and_abandoned() {
        assert!(interpret_wait_result(WAIT_OBJECT_0).is_ok());
        assert!(interpret_wait_result(WAIT_TIMEOUT).is_err());
        assert!(interpret_wait_result(WAIT_ABANDONED).is_err());
    }

    #[test]
    fn d3d11_wgpu_interop_roundtrip_on_available_backends() {
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;

        let mut d3d11_device: Option<ID3D11Device> = None;
        let mut d3d11_context: Option<ID3D11DeviceContext> = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d11_device),
                None,
                Some(&mut d3d11_context),
            )
        };
        if hr.is_err() {
            // Headless environment without hardware D3D11 adapter.
            return;
        }
        let d3d11_device = d3d11_device.unwrap();
        let d3d11_context = d3d11_context.unwrap();

        let width = 64u32;
        let height = 32u32;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_tex: Option<ID3D11Texture2D> = None;
        let mut dst_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11_device
                .CreateTexture2D(&desc, None, Some(&mut src_tex))
                .expect("CreateTexture2D src");
            d3d11_device
                .CreateTexture2D(&desc, None, Some(&mut dst_tex))
                .expect("CreateTexture2D dst");
        }
        let src_tex = src_tex.unwrap();
        let dst_tex = dst_tex.unwrap();

        let mut staging_desc = desc;
        staging_desc.Usage = D3D11_USAGE_STAGING;
        staging_desc.BindFlags = 0;
        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11_device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                .expect("CreateTexture2D staging");
        }
        let staging_tex = staging_tex.unwrap();

        let mut expected = vec![0u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let off = ((y * width + x) * 4) as usize;
                expected[off] = (x * 3) as u8;
                expected[off + 1] = (y * 7) as u8;
                expected[off + 2] = ((x + y) * 5) as u8;
                expected[off + 3] = 255;
            }
        }
        unsafe {
            d3d11_context.UpdateSubresource(
                &src_tex,
                0,
                None,
                expected.as_ptr() as *const _,
                width * 4,
                0,
            );
            d3d11_context.Flush();
        }

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        for backend_flag in [wgpu::Backends::VULKAN, wgpu::Backends::DX12] {
            let adapters = pollster::block_on(instance.enumerate_adapters(backend_flag));
            let Some(adapter) = adapters
                .into_iter()
                .find(|a| a.get_info().device_type != wgpu::DeviceType::Cpu)
            else {
                continue;
            };
            let backend = adapter.get_info().backend;
            let Ok((device, queue)) =
                pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            else {
                continue;
            };

            let src_desc = crate::gpu::BufferDescription {
                size: (width as usize, height as usize, (width * 4) as usize),
                data: crate::gpu::BufferSource::DirectX11 {
                    texture: src_tex.as_raw(),
                    device: d3d11_device.as_raw(),
                    device_context: d3d11_context.as_raw(),
                },
                ..Default::default()
            };
            let dst_desc = crate::gpu::BufferDescription {
                size: (width as usize, height as usize, (width * 4) as usize),
                data: crate::gpu::BufferSource::DirectX11 {
                    texture: dst_tex.as_raw(),
                    device: d3d11_device.as_raw(),
                    device_context: d3d11_context.as_raw(),
                },
                ..Default::default()
            };

            let in_holder = crate::gpu::wgpu_interop::init_texture(
                &device,
                backend,
                &src_desc,
                wgpu::TextureFormat::Rgba8Unorm,
                true,
            )
            .expect("init_texture input should succeed");
            let out_holder = crate::gpu::wgpu_interop::init_texture(
                &device,
                backend,
                &dst_desc,
                wgpu::TextureFormat::Rgba8Unorm,
                false,
            )
            .expect("init_texture output should succeed");

            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("d3d11_interop_test_blit"),
                source: wgpu::ShaderSource::Wgsl(
                    r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    return vec4<f32>(pos[idx], 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(src_tex, vec2<i32>(i32(pos.x), i32(pos.y)), 0);
}
"#
                    .into(),
                ),
            });
            let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("d3d11_interop_test_pipeline"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });
            let in_view = in_holder
                .wgpu_texture
                .as_ref()
                .unwrap()
                .create_view(&wgpu::TextureViewDescriptor::default());
            let out_view = out_holder
                .wgpu_texture
                .as_ref()
                .unwrap()
                .create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&in_view),
                }],
            });

            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
            crate::gpu::wgpu_interop::handle_input_texture(
                &device,
                &src_desc,
                &queue,
                &mut encoder,
                &in_holder,
                wgpu::TextureFormat::Rgba8Unorm,
                width * 4,
            )
            .expect("handle_input_texture should succeed");

            {
                let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &out_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                rpass.set_pipeline(&pipeline);
                rpass.set_bind_group(0, &bind_group, &[]);
                rpass.draw(0..3, 0..1);
            }
            let sub = queue.submit(Some(encoder.finish()));
            crate::gpu::wgpu_interop::handle_output_texture_post(
                &device,
                &dst_desc,
                &out_holder,
                wgpu::TextureFormat::Rgba8Unorm,
                sub,
            )
            .expect("handle_output_texture_post should succeed");

            let mut actual = vec![0u8; expected.len()];
            unsafe {
                d3d11_context.CopyResource(&staging_tex, &dst_tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                d3d11_context
                    .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .expect("Map staging");
                for y in 0..height as usize {
                    let src_row = std::slice::from_raw_parts(
                        (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                        (width * 4) as usize,
                    );
                    actual[y * (width * 4) as usize..(y + 1) * (width * 4) as usize]
                        .copy_from_slice(src_row);
                }
                d3d11_context.Unmap(&staging_tex, 0);
            }
            assert_eq!(actual, expected, "D3D11<->{backend:?} roundtrip pixel mismatch");

            drop(in_holder);
            drop(out_holder);
            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
        }
    }

    #[test]
    fn d3d11_context_guard_enables_multithread_protection() {
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;

        let mut d3d11_device: Option<ID3D11Device> = None;
        let mut d3d11_context: Option<ID3D11DeviceContext> = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d11_device),
                None,
                Some(&mut d3d11_context),
            )
        };
        if hr.is_err() {
            return;
        }
        let _d3d11_device = d3d11_device.unwrap();
        let d3d11_context = d3d11_context.unwrap();
        let mt = d3d11_context
            .cast::<ID3D11Multithread>()
            .expect("D3D11 immediate context must expose ID3D11Multithread");

        {
            let _guard = D3D11ContextGuard::enter(&d3d11_context);
            assert!(unsafe { mt.GetMultithreadProtected().as_bool() });
        }
        assert!(unsafe { mt.GetMultithreadProtected().as_bool() });
    }

    #[test]
    fn d3d11_wgpu_interop_parallel_threads_on_shared_context() {
        use std::sync::{Arc, Barrier};
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;

        struct SharedD3D11(ID3D11Device, ID3D11DeviceContext);
        unsafe impl Send for SharedD3D11 {}
        unsafe impl Sync for SharedD3D11 {}

        let mut d3d11_device: Option<ID3D11Device> = None;
        let mut d3d11_context: Option<ID3D11DeviceContext> = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d11_device),
                None,
                Some(&mut d3d11_context),
            )
        };
        if hr.is_err() {
            return;
        }
        let shared_d3d11 = Arc::new(SharedD3D11(
            d3d11_device.unwrap(),
            d3d11_context.unwrap(),
        ));

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        for backend_flag in [wgpu::Backends::VULKAN, wgpu::Backends::DX12] {
            let adapters = pollster::block_on(instance.enumerate_adapters(backend_flag));
            let Some(adapter) = adapters
                .into_iter()
                .find(|a| a.get_info().device_type != wgpu::DeviceType::Cpu)
            else {
                continue;
            };
            let backend = adapter.get_info().backend;
            let Ok((device, queue)) =
                pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
            else {
                continue;
            };

            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("d3d11_parallel_test_blit"),
                source: wgpu::ShaderSource::Wgsl(
                    r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    return vec4<f32>(pos[idx], 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    return textureLoad(src_tex, vec2<i32>(i32(pos.x), i32(pos.y)), 0);
}
"#
                    .into(),
                ),
            });
            let pipeline = Arc::new(device.create_render_pipeline(
                &wgpu::RenderPipelineDescriptor {
                    label: Some("d3d11_parallel_test_pipeline"),
                    layout: None,
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_main"),
                        buffers: &[],
                        compilation_options: Default::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some("fs_main"),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: Default::default(),
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview_mask: None,
                    cache: None,
                },
            ));

            const THREADS: usize = 4;
            const ITERATIONS: usize = 15;
            let barrier = Arc::new(Barrier::new(THREADS));
            let device = Arc::new(device);
            let queue = Arc::new(queue);

            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(THREADS);
                for tid in 0..THREADS {
                    let shared_d3d11 = Arc::clone(&shared_d3d11);
                    let barrier = Arc::clone(&barrier);
                    let device = Arc::clone(&device);
                    let queue = Arc::clone(&queue);
                    let pipeline = Arc::clone(&pipeline);
                    handles.push(scope.spawn(move || {
                        let d3d11_device = &shared_d3d11.0;
                        let d3d11_context = &shared_d3d11.1;
                        let width = 64u32;
                        let height = 32u32;
                        let desc = D3D11_TEXTURE2D_DESC {
                            Width: width,
                            Height: height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0
                                | D3D11_BIND_RENDER_TARGET.0)
                                as u32,
                            CPUAccessFlags: 0,
                            MiscFlags: 0,
                        };
                        let mut src_tex: Option<ID3D11Texture2D> = None;
                        let mut dst_tex: Option<ID3D11Texture2D> = None;
                        let mut staging_desc = desc;
                        staging_desc.Usage = D3D11_USAGE_STAGING;
                        staging_desc.BindFlags = 0;
                        staging_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                        let mut staging_tex: Option<ID3D11Texture2D> = None;
                        unsafe {
                            d3d11_device
                                .CreateTexture2D(&desc, None, Some(&mut src_tex))
                                .expect("CreateTexture2D src");
                            d3d11_device
                                .CreateTexture2D(&desc, None, Some(&mut dst_tex))
                                .expect("CreateTexture2D dst");
                            d3d11_device
                                .CreateTexture2D(&staging_desc, None, Some(&mut staging_tex))
                                .expect("CreateTexture2D staging");
                        }
                        let src_tex = src_tex.unwrap();
                        let dst_tex = dst_tex.unwrap();
                        let staging_tex = staging_tex.unwrap();

                        let src_desc = crate::gpu::BufferDescription {
                            size: (width as usize, height as usize, (width * 4) as usize),
                            data: crate::gpu::BufferSource::DirectX11 {
                                texture: src_tex.as_raw(),
                                device: d3d11_device.as_raw(),
                                device_context: d3d11_context.as_raw(),
                            },
                            ..Default::default()
                        };
                        let dst_desc = crate::gpu::BufferDescription {
                            size: (width as usize, height as usize, (width * 4) as usize),
                            data: crate::gpu::BufferSource::DirectX11 {
                                texture: dst_tex.as_raw(),
                                device: d3d11_device.as_raw(),
                                device_context: d3d11_context.as_raw(),
                            },
                            ..Default::default()
                        };

                        let in_holder = crate::gpu::wgpu_interop::init_texture(
                            &device,
                            backend,
                            &src_desc,
                            wgpu::TextureFormat::Rgba8Unorm,
                            true,
                        )
                        .expect("init_texture input should succeed");
                        let out_holder = crate::gpu::wgpu_interop::init_texture(
                            &device,
                            backend,
                            &dst_desc,
                            wgpu::TextureFormat::Rgba8Unorm,
                            false,
                        )
                        .expect("init_texture output should succeed");
                        let in_view = in_holder
                            .wgpu_texture
                            .as_ref()
                            .unwrap()
                            .create_view(&wgpu::TextureViewDescriptor::default());
                        let out_view = out_holder
                            .wgpu_texture
                            .as_ref()
                            .unwrap()
                            .create_view(&wgpu::TextureViewDescriptor::default());
                        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: None,
                            layout: &pipeline.get_bind_group_layout(0),
                            entries: &[wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&in_view),
                            }],
                        });

                        barrier.wait();

                        for iter in 0..ITERATIONS {
                            let mut expected = vec![0u8; (width * height * 4) as usize];
                            for y in 0..height {
                                for x in 0..width {
                                    let off = ((y * width + x) * 4) as usize;
                                    expected[off] = (x * 3 + tid as u32 * 19 + iter as u32) as u8;
                                    expected[off + 1] = (y * 7 + iter as u32 * 11) as u8;
                                    expected[off + 2] = ((x + y) * 5 + tid as u32 * 13) as u8;
                                    expected[off + 3] = 255;
                                }
                            }
                            {
                                let _ctx_guard = D3D11ContextGuard::enter(d3d11_context);
                                unsafe {
                                    d3d11_context.UpdateSubresource(
                                        &src_tex,
                                        0,
                                        None,
                                        expected.as_ptr() as *const _,
                                        width * 4,
                                        0,
                                    );
                                    d3d11_context.Flush();
                                }
                            }

                            let mut encoder = device.create_command_encoder(
                                &wgpu::CommandEncoderDescriptor::default(),
                            );
                            crate::gpu::wgpu_interop::handle_input_texture(
                                &device,
                                &src_desc,
                                &queue,
                                &mut encoder,
                                &in_holder,
                                wgpu::TextureFormat::Rgba8Unorm,
                                width * 4,
                            )
                            .expect("handle_input_texture should succeed");

                            {
                                let mut rpass =
                                    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                                        label: None,
                                        color_attachments: &[Some(
                                            wgpu::RenderPassColorAttachment {
                                                view: &out_view,
                                                resolve_target: None,
                                                ops: wgpu::Operations {
                                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                                    store: wgpu::StoreOp::Store,
                                                },
                                                depth_slice: None,
                                            },
                                        )],
                                        depth_stencil_attachment: None,
                                        timestamp_writes: None,
                                        occlusion_query_set: None,
                                        multiview_mask: None,
                                    });
                                rpass.set_pipeline(&pipeline);
                                rpass.set_bind_group(0, &bind_group, &[]);
                                rpass.draw(0..3, 0..1);
                            }
                            let sub = queue.submit(Some(encoder.finish()));
                            crate::gpu::wgpu_interop::handle_output_texture_post(
                                &device,
                                &dst_desc,
                                &out_holder,
                                wgpu::TextureFormat::Rgba8Unorm,
                                sub,
                            )
                            .expect("handle_output_texture_post should succeed");

                            let mut actual = vec![0u8; expected.len()];
                            {
                                let _ctx_guard = D3D11ContextGuard::enter(d3d11_context);
                                unsafe {
                                    d3d11_context.CopyResource(&staging_tex, &dst_tex);
                                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                    d3d11_context
                                        .Map(&staging_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                                        .expect("Map staging");
                                    for y in 0..height as usize {
                                        let src_row = std::slice::from_raw_parts(
                                            (mapped.pData as *const u8)
                                                .add(y * mapped.RowPitch as usize),
                                            (width * 4) as usize,
                                        );
                                        actual[y * (width * 4) as usize
                                            ..(y + 1) * (width * 4) as usize]
                                            .copy_from_slice(src_row);
                                    }
                                    d3d11_context.Unmap(&staging_tex, 0);
                                }
                            }
                            assert_eq!(
                                actual, expected,
                                "parallel D3D11<->{backend:?} mismatch on thread {tid} iter {iter}"
                            );
                        }

                        drop(in_holder);
                        drop(out_holder);
                    }));
                }
                for handle in handles {
                    handle.join().unwrap();
                }
            });

            let _ = device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            });
        }
    }
}
