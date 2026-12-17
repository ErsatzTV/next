// Vulkan Video specification: https://registry.khronos.org/vulkan/specs/latest/man/html/VK_KHR_video_queue.html
// Codec-specific extensions: VK_KHR_video_decode_h264, VK_KHR_video_decode_h265,
//   VK_KHR_video_decode_av1, VK_KHR_video_encode_h264, VK_KHR_video_encode_h265,
//   VK_KHR_video_encode_av1

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, c_void};
use std::ptr;

use libvulkan_sys::{
    STD_VIDEO_AV1_PROFILE_MAIN, STD_VIDEO_H264_PROFILE_IDC_HIGH,
    STD_VIDEO_H264_PROFILE_IDC_HIGH_10, STD_VIDEO_H265_PROFILE_IDC_MAIN,
    STD_VIDEO_H265_PROFILE_IDC_MAIN_10, VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
    VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME, VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME,
    VK_IMAGE_USAGE_SAMPLED_BIT, VK_IMAGE_USAGE_TRANSFER_SRC_BIT,
    VK_IMAGE_USAGE_VIDEO_DECODE_DPB_BIT_KHR, VK_IMAGE_USAGE_VIDEO_DECODE_DST_BIT_KHR,
    VK_IMAGE_USAGE_VIDEO_ENCODE_DPB_BIT_KHR, VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
    VK_KHR_VIDEO_DECODE_AV1_EXTENSION_NAME, VK_KHR_VIDEO_DECODE_H264_EXTENSION_NAME,
    VK_KHR_VIDEO_DECODE_H265_EXTENSION_NAME, VK_KHR_VIDEO_ENCODE_AV1_EXTENSION_NAME,
    VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME, VK_KHR_VIDEO_ENCODE_H265_EXTENSION_NAME,
    VK_PHYSICAL_DEVICE_TYPE_CPU, VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU,
    VK_STRUCTURE_TYPE_APPLICATION_INFO, VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
    VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT,
    VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES,
    VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
    VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_FORMAT_INFO_KHR,
    VK_STRUCTURE_TYPE_VIDEO_CAPABILITIES_KHR, VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_PROFILE_INFO_KHR,
    VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_PROFILE_INFO_KHR,
    VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_PROFILE_INFO_KHR,
    VK_STRUCTURE_TYPE_VIDEO_ENCODE_AV1_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_ENCODE_AV1_PROFILE_INFO_KHR,
    VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PROFILE_INFO_KHR,
    VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_CAPABILITIES_KHR,
    VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PROFILE_INFO_KHR, VK_STRUCTURE_TYPE_VIDEO_PROFILE_INFO_KHR,
    VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR, VK_SUCCESS,
    VK_VIDEO_CHROMA_SUBSAMPLING_420_BIT_KHR, VK_VIDEO_CODEC_OPERATION_DECODE_AV1_BIT_KHR,
    VK_VIDEO_CODEC_OPERATION_DECODE_H264_BIT_KHR, VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR,
    VK_VIDEO_CODEC_OPERATION_ENCODE_AV1_BIT_KHR, VK_VIDEO_CODEC_OPERATION_ENCODE_H264_BIT_KHR,
    VK_VIDEO_CODEC_OPERATION_ENCODE_H265_BIT_KHR, VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR,
    VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR,
    VK_VIDEO_DECODE_CAPABILITY_DPB_AND_OUTPUT_COINCIDE_BIT_KHR, VkApplicationInfo,
    VkExtensionProperties, VkInstanceCreateInfo, VkLib, VkPhysicalDevice,
    VkPhysicalDeviceDrmPropertiesEXT, VkPhysicalDeviceIDProperties, VkPhysicalDeviceProperties2,
    VkPhysicalDeviceVideoFormatInfoKHR, VkResult, VkVideoCapabilitiesKHR,
    VkVideoDecodeAV1ProfileInfoKHR, VkVideoDecodeH264ProfileInfoKHR,
    VkVideoDecodeH265ProfileInfoKHR, VkVideoEncodeAV1ProfileInfoKHR,
    VkVideoEncodeH264ProfileInfoKHR, VkVideoEncodeH265ProfileInfoKHR, VkVideoProfileInfoKHR,
    VkVideoProfileListInfoKHR, vk_make_api_version,
};

use crate::capabilities::vaapi::VaapiCapabilities;
use crate::capabilities::vulkan::{
    VulkanCapabilities, VulkanDevice, VulkanDeviceInfo, format_uuid,
};
use crate::error::FFPipelineError;
use crate::pipeline::VideoFormat;

type PfnGetVideoCapabilities = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const VkVideoProfileInfoKHR,
    *mut VkVideoCapabilitiesKHR,
) -> VkResult;

type PfnGetVideoFormatProperties = unsafe extern "C" fn(
    VkPhysicalDevice,
    *const VkPhysicalDeviceVideoFormatInfoKHR,
    *mut u32,
    *mut c_void,
) -> VkResult;

#[derive(Clone, Copy)]
struct VideoFns {
    capabilities: PfnGetVideoCapabilities,
    /// `None` skips the format check
    format_properties: Option<PfnGetVideoFormatProperties>,
}

const VIDEO_EXTENSIONS: &[&str] = &[
    VK_KHR_VIDEO_DECODE_H264_EXTENSION_NAME,
    VK_KHR_VIDEO_DECODE_H265_EXTENSION_NAME,
    VK_KHR_VIDEO_DECODE_AV1_EXTENSION_NAME,
    VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME,
    VK_KHR_VIDEO_ENCODE_H265_EXTENSION_NAME,
    VK_KHR_VIDEO_ENCODE_AV1_EXTENSION_NAME,
];

/// Needed by ffmpeg's `vulkan_map_from_drm`
const DRM_PRIME_IMPORT_EXTENSIONS: &[&str] = &[
    VK_EXT_IMAGE_DRM_FORMAT_MODIFIER_EXTENSION_NAME,
    VK_EXT_EXTERNAL_MEMORY_DMA_BUF_EXTENSION_NAME,
    VK_KHR_EXTERNAL_MEMORY_FD_EXTENSION_NAME,
];

const VENDOR_ID_AMD: u32 = 0x1002;

const BIT_DEPTHS: &[(u32, u8)] = &[
    (VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR, 8),
    (VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR, 10),
];

/// Opaque buffer large enough to hold any VkVideo*CapabilitiesKHR struct.
/// We only need sType and pNext to satisfy Vulkan valid usage; the driver
/// fills in the rest but we never read it.
#[repr(C, align(8))]
struct CapsBuf {
    s_type: u32,
    _pad: u32,
    p_next: *mut c_void,
    _data: [u8; 240],
}

struct DeviceIdentity {
    name: String,
    device_type: u32,
    vendor_id: u32,
    pci_device_id: u32,
    device_uuid: Option<[u8; 16]>,
    /// Only Windows drivers report a LUID
    device_luid: Option<[u8; 8]>,
    /// Empty without VK_EXT_physical_device_drm
    drm_nodes: Vec<(i64, i64)>,
}

impl CapsBuf {
    /// `flags` of a `VkVideoDecodeCapabilitiesKHR`, the first member after `sType` and `pNext`
    fn decode_flags(&self) -> u32 {
        u32::from_ne_bytes([self._data[0], self._data[1], self._data[2], self._data[3]])
    }

    fn new(s_type: u32) -> Self {
        Self {
            s_type,
            _pad: 0,
            p_next: ptr::null_mut(),
            _data: [0u8; 240],
        }
    }
}

#[derive(Clone, Copy)]
enum DeviceTarget<'a> {
    /// Highest scoring device; its index is meaningful as `vulkan:{index}`
    Best,
    Selected(&'a VulkanDevice),
    /// The device backing a CUDA device, which ffmpeg reaches via `vulkan=vk@nv`
    Nvidia([u8; 16]),
    /// Must be the device ffmpeg picks for `vulkan=vk@va`
    Vaapi(DrmNode, VaapiDerive),
}

#[derive(Clone, Copy)]
struct DrmNode {
    major: i64,
    minor: i64,
}

/// Inputs to ffmpeg's `vulkan_device_derive` for a VAAPI source
#[derive(Clone, Copy)]
struct VaapiDerive {
    pci_device_id: Option<u32>,
    is_amd: bool,
}

impl VulkanCapabilities {
    pub fn probe() -> Result<VulkanCapabilities, FFPipelineError> {
        probe_target(DeviceTarget::Best)
    }

    pub fn probe_device(
        device: Option<&VulkanDevice>,
    ) -> Result<VulkanCapabilities, FFPipelineError> {
        probe_target(device.map_or(DeviceTarget::Best, DeviceTarget::Selected))
    }

    /// Probe the Vulkan device that backs the CUDA device. `device_uuid` comes from
    /// `cuDeviceGetUuid`, the same call ffmpeg makes to derive `vulkan=vk@nv`, matched
    /// against the same `deviceUUID`. Without it ffmpeg cannot derive the device either,
    /// so there is nothing to report.
    pub fn probe_for_nvidia(
        device_uuid: Option<[u8; 16]>,
    ) -> Result<VulkanCapabilities, FFPipelineError> {
        let device_uuid = device_uuid.ok_or_else(|| {
            FFPipelineError::VulkanCapabilitiesError(
                "CUDA device uuid unavailable; ffmpeg cannot derive a Vulkan device from CUDA"
                    .into(),
            )
        })?;

        probe_target(DeviceTarget::Nvidia(device_uuid))
    }

    pub fn probe_for_vaapi(
        device: &str,
        vaapi: &VaapiCapabilities,
    ) -> Result<VulkanCapabilities, FFPipelineError> {
        let derive = VaapiDerive {
            pci_device_id: vaapi.pci_device_id(),
            is_amd: vaapi.vendor().contains("AMD"),
        };
        probe_target(DeviceTarget::Vaapi(drm_node(device)?, derive))
    }
}

#[cfg(target_os = "linux")]
fn drm_node(device: &str) -> Result<DrmNode, FFPipelineError> {
    use std::os::unix::fs::MetadataExt;

    let rdev = std::fs::metadata(device)
        .map_err(|e| {
            FFPipelineError::VulkanCapabilitiesError(format!("cannot stat {device}: {e}"))
        })?
        .rdev();
    // same as glibc major() and minor()
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);

    Ok(DrmNode {
        major: major as i64,
        minor: minor as i64,
    })
}

#[cfg(not(target_os = "linux"))]
fn drm_node(_device: &str) -> Result<DrmNode, FFPipelineError> {
    Err(FFPipelineError::VulkanCapabilitiesError(
        "DRM devices are only supported on Linux".into(),
    ))
}

/// Lets another API target the same GPU that [`VulkanCapabilities::probe`] would pick
/// among `vendor_id` devices. Only Windows drivers report a LUID.
pub fn best_device_luid(vendor_id: u32) -> Result<Option<[u8; 8]>, FFPipelineError> {
    let vk = load()?;
    unsafe {
        with_instance(&vk, |instance| {
            let (_, identities, extensions) = enumerate_devices(&vk, instance)?;
            let best = identities
                .iter()
                .zip(&extensions)
                .filter(|(identity, _)| identity.vendor_id == vendor_id)
                .max_by_key(|(identity, ext_names)| score(identity, ext_names));
            Ok(best.and_then(|(identity, _)| identity.device_luid))
        })
    }
}

pub fn list_devices() -> Result<Vec<VulkanDeviceInfo>, FFPipelineError> {
    let vk = load()?;
    unsafe {
        with_instance(&vk, |instance| {
            let (_, identities, extensions) = enumerate_devices(&vk, instance)?;
            let best = select_device(DeviceTarget::Best, &identities, &extensions).ok();
            Ok(identities
                .iter()
                .enumerate()
                .map(|(i, identity)| VulkanDeviceInfo {
                    index: i as u32,
                    name: identity.name.clone(),
                    device_type: device_type_name(identity.device_type),
                    is_default: best == Some(i),
                })
                .collect())
        })
    }
}

fn load() -> Result<VkLib, FFPipelineError> {
    VkLib::load().map_err(|e| {
        FFPipelineError::VulkanCapabilitiesError(format!("failed to load libvulkan: {e}"))
    })
}

fn probe_target(target: DeviceTarget) -> Result<VulkanCapabilities, FFPipelineError> {
    let vk = load()?;
    unsafe { with_instance(&vk, |instance| probe_with_instance(&vk, instance, target)) }
}

unsafe fn with_instance<T>(
    vk: &VkLib,
    f: impl FnOnce(libvulkan_sys::VkInstance) -> Result<T, FFPipelineError>,
) -> Result<T, FFPipelineError> {
    unsafe {
        let app_name = b"ersatztv\0";
        let app_info = VkApplicationInfo {
            s_type: VK_STRUCTURE_TYPE_APPLICATION_INFO,
            p_next: ptr::null(),
            p_application_name: app_name.as_ptr().cast(),
            application_version: 0,
            p_engine_name: ptr::null(),
            engine_version: 0,
            api_version: vk_make_api_version(0, 1, 3, 0),
        };

        let create_info = VkInstanceCreateInfo {
            s_type: VK_STRUCTURE_TYPE_INSTANCE_CREATE_INFO,
            p_next: ptr::null(),
            flags: 0,
            p_application_info: &app_info,
            enabled_layer_count: 0,
            pp_enabled_layer_names: ptr::null(),
            enabled_extension_count: 0,
            pp_enabled_extension_names: ptr::null(),
        };

        let mut instance = ptr::null_mut();
        let result = (vk.vkCreateInstance)(&create_info, ptr::null(), &mut instance);
        if result != VK_SUCCESS {
            return Err(FFPipelineError::VulkanCapabilitiesError(format!(
                "vkCreateInstance failed: {result}"
            )));
        }

        let result = f(instance);

        (vk.vkDestroyInstance)(instance, ptr::null());

        result
    }
}

unsafe fn get_device_identity(
    vk: &VkLib,
    device: VkPhysicalDevice,
    ext_names: &HashSet<String>,
) -> DeviceIdentity {
    unsafe {
        let has_drm = ext_names.contains(VK_EXT_PHYSICAL_DEVICE_DRM_EXTENSION_NAME);
        let mut drm_props: VkPhysicalDeviceDrmPropertiesEXT = std::mem::zeroed();
        drm_props.s_type = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRM_PROPERTIES_EXT;

        let mut id_props: VkPhysicalDeviceIDProperties = std::mem::zeroed();
        id_props.s_type = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_ID_PROPERTIES;
        if has_drm {
            id_props.p_next = &raw mut drm_props as *mut c_void;
        }

        let mut props2: VkPhysicalDeviceProperties2 = std::mem::zeroed();
        props2.s_type = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2;
        props2.p_next = &raw mut id_props as *mut c_void;

        (vk.vkGetPhysicalDeviceProperties2)(device, &mut props2);

        DeviceIdentity {
            name: CStr::from_ptr(props2.properties.device_name.as_ptr())
                .to_string_lossy()
                .into_owned(),
            device_type: props2.properties.device_type,
            vendor_id: props2.properties.vendor_id,
            device_uuid: (id_props.device_uuid != [0u8; 16]).then_some(id_props.device_uuid),
            pci_device_id: props2.properties.device_id,
            device_luid: (id_props.device_luid_valid != 0).then_some(id_props.device_luid),
            drm_nodes: [
                (drm_props.has_primary != 0)
                    .then_some((drm_props.primary_major, drm_props.primary_minor)),
                (drm_props.has_render != 0)
                    .then_some((drm_props.render_major, drm_props.render_minor)),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }
    }
}

fn score(identity: &DeviceIdentity, ext_names: &HashSet<String>) -> i32 {
    let mut score = VIDEO_EXTENSIONS
        .iter()
        .filter(|e| ext_names.contains(**e))
        .count() as i32;
    if identity.device_type == VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU {
        score += 100;
    }
    score
}

fn select_device(
    target: DeviceTarget,
    identities: &[DeviceIdentity],
    extensions: &[HashSet<String>],
) -> Result<usize, FFPipelineError> {
    match target {
        DeviceTarget::Best => {
            let mut best: Option<(usize, i32)> = None;

            for (i, (identity, ext_names)) in identities.iter().zip(extensions).enumerate() {
                // llvmpipe: Vulkan on the CPU is no accel
                if identity.device_type == VK_PHYSICAL_DEVICE_TYPE_CPU {
                    continue;
                }
                let score = score(identity, ext_names);
                if best.is_none_or(|(_, best_score)| score > best_score) {
                    best = Some((i, score));
                }
            }

            best.map(|(i, _)| i).ok_or_else(|| {
                FFPipelineError::VulkanCapabilitiesError("no Vulkan GPU found".into())
            })
        }
        DeviceTarget::Selected(VulkanDevice::Index(index)) => {
            let index = *index as usize;
            if index < identities.len() {
                Ok(index)
            } else {
                Err(FFPipelineError::VulkanCapabilitiesError(format!(
                    "no Vulkan device {index}; found {}",
                    identities.len()
                )))
            }
        }
        // same match as ffmpeg's find_device, so both pick the same device
        DeviceTarget::Selected(VulkanDevice::Name(name)) => {
            if name.is_empty() {
                return Err(FFPipelineError::VulkanCapabilitiesError(
                    "Vulkan device name cannot be empty".into(),
                ));
            }
            identities
                .iter()
                .position(|identity| identity.name.contains(name.as_str()))
                .ok_or_else(|| {
                    FFPipelineError::VulkanCapabilitiesError(format!(
                        "no Vulkan device name contains \"{name}\""
                    ))
                })
        }
        DeviceTarget::Nvidia(uuid) => identities
            .iter()
            .position(|identity| identity.device_uuid == Some(uuid))
            .ok_or_else(|| {
                FFPipelineError::VulkanCapabilitiesError(format!(
                    "no Vulkan device matches CUDA device {}",
                    format_uuid(uuid)
                ))
            }),
        DeviceTarget::Vaapi(node, derive) => {
            let matched = identities
                .iter()
                .position(|identity| identity.drm_nodes.contains(&(node.major, node.minor)))
                .ok_or_else(|| {
                    FFPipelineError::VulkanCapabilitiesError(format!(
                        "no Vulkan device matches DRM node {}:{}",
                        node.major, node.minor
                    ))
                })?;

            // ffmpeg ignores the DRM node here. It uses the PCI id, then the vendor string, then device 0.
            let ffmpeg_choice = match derive {
                VaapiDerive {
                    pci_device_id: Some(pci_device_id),
                    ..
                } => identities
                    .iter()
                    .position(|identity| identity.pci_device_id == pci_device_id),
                VaapiDerive { is_amd: true, .. } => identities
                    .iter()
                    .position(|identity| identity.vendor_id == VENDOR_ID_AMD),
                _ => Some(0),
            };
            if ffmpeg_choice != Some(matched) {
                return Err(FFPipelineError::VulkanCapabilitiesError(format!(
                    "ffmpeg would derive Vulkan device {:?} instead of {} for DRM node {}:{}",
                    ffmpeg_choice, matched, node.major, node.minor
                )));
            }

            Ok(matched)
        }
    }
}

fn device_type_name(device_type: u32) -> &'static str {
    match device_type {
        0 => "other",
        1 => "integrated",
        2 => "discrete",
        3 => "virtual",
        4 => "cpu",
        _ => "unknown",
    }
}

type EnumeratedDevices = (
    Vec<VkPhysicalDevice>,
    Vec<DeviceIdentity>,
    Vec<HashSet<String>>,
);

unsafe fn enumerate_devices(
    vk: &VkLib,
    instance: libvulkan_sys::VkInstance,
) -> Result<EnumeratedDevices, FFPipelineError> {
    unsafe {
        let mut device_count: u32 = 0;
        (vk.vkEnumeratePhysicalDevices)(instance, &mut device_count, ptr::null_mut());
        if device_count == 0 {
            return Err(FFPipelineError::VulkanCapabilitiesError(
                "no Vulkan physical devices found".into(),
            ));
        }

        let mut devices = vec![ptr::null_mut(); device_count as usize];
        (vk.vkEnumeratePhysicalDevices)(instance, &mut device_count, devices.as_mut_ptr());

        log::debug!("[vulkan] found {} physical device(s)", device_count);

        let mut identities = Vec::with_capacity(devices.len());
        let mut extensions = Vec::with_capacity(devices.len());

        for (i, &device) in devices.iter().enumerate() {
            let ext_names = enumerate_device_extensions(vk, device)?;
            let identity = get_device_identity(vk, device, &ext_names);
            let video_ext_count = VIDEO_EXTENSIONS
                .iter()
                .filter(|e| ext_names.contains(**e))
                .count();

            log::debug!(
                "[vulkan]   device {}: \"{}\" ({}), vendor 0x{:04x}, device 0x{:04x}, drm {:?}, uuid {}, {} video extension(s)",
                i,
                identity.name,
                device_type_name(identity.device_type),
                identity.vendor_id,
                identity.pci_device_id,
                identity.drm_nodes,
                identity.device_uuid.map_or("none".into(), format_uuid),
                video_ext_count,
            );

            for ext in VIDEO_EXTENSIONS {
                if ext_names.contains(*ext) {
                    log::debug!("[vulkan]     {}", ext);
                }
            }

            identities.push(identity);
            extensions.push(ext_names);
        }

        Ok((devices, identities, extensions))
    }
}

unsafe fn probe_with_instance(
    vk: &VkLib,
    instance: libvulkan_sys::VkInstance,
    target: DeviceTarget,
) -> Result<VulkanCapabilities, FFPipelineError> {
    unsafe {
        let (devices, identities, extensions) = enumerate_devices(vk, instance)?;
        let selected = select_device(target, &identities, &extensions)?;
        let device_index = selected as u32;
        let physical_device = devices[selected];
        let ext_names = &extensions[selected];

        log::debug!(
            "[vulkan] selected device {}: \"{}\"",
            device_index,
            identities[selected].name
        );

        let get_video_caps = (vk.vkGetInstanceProcAddr)(
            instance,
            c"vkGetPhysicalDeviceVideoCapabilitiesKHR".as_ptr(),
        );

        let mut supported_decoders = HashMap::new();
        let mut supported_encoders = HashMap::new();
        let mut decode_dpb_coincide = false;

        if let Some(fn_ptr) = get_video_caps {
            let capabilities: PfnGetVideoCapabilities = std::mem::transmute(fn_ptr);
            let format_properties = (vk.vkGetInstanceProcAddr)(
                instance,
                c"vkGetPhysicalDeviceVideoFormatPropertiesKHR".as_ptr(),
            )
            .map(|f| {
                let f: PfnGetVideoFormatProperties = std::mem::transmute(f);
                f
            });
            let fns = VideoFns {
                capabilities,
                format_properties,
            };

            probe_decoders(
                physical_device,
                ext_names,
                fns,
                &mut supported_decoders,
                &mut decode_dpb_coincide,
            );
            probe_encoders(physical_device, ext_names, fns, &mut supported_encoders);
        } else {
            decode_dpb_coincide = true;
            log::warn!(
                "[vulkan] vkGetPhysicalDeviceVideoCapabilitiesKHR not available; \
                 falling back to extension-presence detection"
            );
            for &(format, ext_name) in &[
                (VideoFormat::H264, VK_KHR_VIDEO_DECODE_H264_EXTENSION_NAME),
                (VideoFormat::Hevc, VK_KHR_VIDEO_DECODE_H265_EXTENSION_NAME),
                (VideoFormat::Av1, VK_KHR_VIDEO_DECODE_AV1_EXTENSION_NAME),
            ] {
                if ext_names.contains(ext_name) {
                    supported_decoders.insert(format, vec![8]);
                }
            }
            for &(format, ext_name) in &[
                (VideoFormat::H264, VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME),
                (VideoFormat::Hevc, VK_KHR_VIDEO_ENCODE_H265_EXTENSION_NAME),
                (VideoFormat::Av1, VK_KHR_VIDEO_ENCODE_AV1_EXTENSION_NAME),
            ] {
                if ext_names.contains(ext_name) {
                    supported_encoders.insert(format, vec![8]);
                }
            }
        }

        let can_import_drm_prime = DRM_PRIME_IMPORT_EXTENSIONS
            .iter()
            .all(|e| ext_names.contains(*e));

        Ok(VulkanCapabilities {
            device_index,
            supported_decoders,
            supported_encoders,
            can_import_drm_prime,
            decode_dpb_coincide,
        })
    }
}

unsafe fn probe_decoders(
    device: VkPhysicalDevice,
    ext_names: &HashSet<String>,
    fns: VideoFns,
    out: &mut HashMap<VideoFormat, Vec<u8>>,
    decode_dpb_coincide: &mut bool,
) {
    unsafe {
        // H.264: High for 8-bit, High 10 for 10-bit, as ffmpeg asks for a stream's own profile
        if ext_names.contains(VK_KHR_VIDEO_DECODE_H264_EXTENSION_NAME) {
            let mut depths = Vec::new();
            for (flag, depth, profile_idc) in [
                (
                    VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR,
                    8,
                    STD_VIDEO_H264_PROFILE_IDC_HIGH,
                ),
                (
                    VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR,
                    10,
                    STD_VIDEO_H264_PROFILE_IDC_HIGH_10,
                ),
            ] {
                let profile_info = VkVideoDecodeH264ProfileInfoKHR {
                    s_type: VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_PROFILE_INFO_KHR,
                    p_next: ptr::null(),
                    std_profile_idc: profile_idc,
                    picture_layout: 0,
                };
                if try_profile(
                    device,
                    VK_VIDEO_CODEC_OPERATION_DECODE_H264_BIT_KHR,
                    flag,
                    &profile_info as *const _ as *const c_void,
                    VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR,
                    VK_STRUCTURE_TYPE_VIDEO_DECODE_H264_CAPABILITIES_KHR,
                    fns,
                    Some(decode_dpb_coincide),
                ) {
                    depths.push(depth);
                }
            }
            if !depths.is_empty() {
                out.insert(VideoFormat::H264, depths);
            }
        }

        // H.265: different profile per bit depth (Main vs Main 10)
        if ext_names.contains(VK_KHR_VIDEO_DECODE_H265_EXTENSION_NAME) {
            let mut depths = Vec::new();

            let profile_8 = VkVideoDecodeH265ProfileInfoKHR {
                s_type: VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_PROFILE_INFO_KHR,
                p_next: ptr::null(),
                std_profile_idc: STD_VIDEO_H265_PROFILE_IDC_MAIN,
            };
            if try_profile(
                device,
                VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR,
                VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR,
                &profile_8 as *const _ as *const c_void,
                VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR,
                VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_CAPABILITIES_KHR,
                fns,
                Some(decode_dpb_coincide),
            ) {
                depths.push(8);
            }

            let profile_10 = VkVideoDecodeH265ProfileInfoKHR {
                s_type: VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_PROFILE_INFO_KHR,
                p_next: ptr::null(),
                std_profile_idc: STD_VIDEO_H265_PROFILE_IDC_MAIN_10,
            };
            if try_profile(
                device,
                VK_VIDEO_CODEC_OPERATION_DECODE_H265_BIT_KHR,
                VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR,
                &profile_10 as *const _ as *const c_void,
                VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR,
                VK_STRUCTURE_TYPE_VIDEO_DECODE_H265_CAPABILITIES_KHR,
                fns,
                Some(decode_dpb_coincide),
            ) {
                depths.push(10);
            }

            if !depths.is_empty() {
                out.insert(VideoFormat::Hevc, depths);
            }
        }

        // AV1: Main profile supports both 8 and 10 bit
        if ext_names.contains(VK_KHR_VIDEO_DECODE_AV1_EXTENSION_NAME) {
            let profile_info = VkVideoDecodeAV1ProfileInfoKHR {
                s_type: VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_PROFILE_INFO_KHR,
                p_next: ptr::null(),
                std_profile: STD_VIDEO_AV1_PROFILE_MAIN,
                film_grain_support: 0,
            };
            let depths = probe_bit_depths(
                device,
                VK_VIDEO_CODEC_OPERATION_DECODE_AV1_BIT_KHR,
                fns,
                &profile_info as *const _ as *const c_void,
                VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR,
                VK_STRUCTURE_TYPE_VIDEO_DECODE_AV1_CAPABILITIES_KHR,
                Some(decode_dpb_coincide),
            );
            if !depths.is_empty() {
                out.insert(VideoFormat::Av1, depths);
            }
        }
    }
}

unsafe fn probe_encoders(
    device: VkPhysicalDevice,
    ext_names: &HashSet<String>,
    fns: VideoFns,
    out: &mut HashMap<VideoFormat, Vec<u8>>,
) {
    unsafe {
        // H.264 encode: High / High 10
        if ext_names.contains(VK_KHR_VIDEO_ENCODE_H264_EXTENSION_NAME) {
            let mut depths = Vec::new();
            for (flag, depth, profile_idc) in [
                (
                    VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR,
                    8,
                    STD_VIDEO_H264_PROFILE_IDC_HIGH,
                ),
                (
                    VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR,
                    10,
                    STD_VIDEO_H264_PROFILE_IDC_HIGH_10,
                ),
            ] {
                let profile_info = VkVideoEncodeH264ProfileInfoKHR {
                    s_type: VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_PROFILE_INFO_KHR,
                    p_next: ptr::null(),
                    std_profile_idc: profile_idc,
                };
                if try_profile(
                    device,
                    VK_VIDEO_CODEC_OPERATION_ENCODE_H264_BIT_KHR,
                    flag,
                    &profile_info as *const _ as *const c_void,
                    VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR,
                    VK_STRUCTURE_TYPE_VIDEO_ENCODE_H264_CAPABILITIES_KHR,
                    fns,
                    None,
                ) {
                    depths.push(depth);
                }
            }
            if !depths.is_empty() {
                out.insert(VideoFormat::H264, depths);
            }
        }

        // H.265 encode: Main / Main 10
        if ext_names.contains(VK_KHR_VIDEO_ENCODE_H265_EXTENSION_NAME) {
            let mut depths = Vec::new();

            let profile_8 = VkVideoEncodeH265ProfileInfoKHR {
                s_type: VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PROFILE_INFO_KHR,
                p_next: ptr::null(),
                std_profile_idc: STD_VIDEO_H265_PROFILE_IDC_MAIN,
            };
            if try_profile(
                device,
                VK_VIDEO_CODEC_OPERATION_ENCODE_H265_BIT_KHR,
                VK_VIDEO_COMPONENT_BIT_DEPTH_8_BIT_KHR,
                &profile_8 as *const _ as *const c_void,
                VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR,
                VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_CAPABILITIES_KHR,
                fns,
                None,
            ) {
                depths.push(8);
            }

            let profile_10 = VkVideoEncodeH265ProfileInfoKHR {
                s_type: VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_PROFILE_INFO_KHR,
                p_next: ptr::null(),
                std_profile_idc: STD_VIDEO_H265_PROFILE_IDC_MAIN_10,
            };
            if try_profile(
                device,
                VK_VIDEO_CODEC_OPERATION_ENCODE_H265_BIT_KHR,
                VK_VIDEO_COMPONENT_BIT_DEPTH_10_BIT_KHR,
                &profile_10 as *const _ as *const c_void,
                VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR,
                VK_STRUCTURE_TYPE_VIDEO_ENCODE_H265_CAPABILITIES_KHR,
                fns,
                None,
            ) {
                depths.push(10);
            }

            if !depths.is_empty() {
                out.insert(VideoFormat::Hevc, depths);
            }
        }

        // AV1 encode: Main profile
        if ext_names.contains(VK_KHR_VIDEO_ENCODE_AV1_EXTENSION_NAME) {
            let profile_info = VkVideoEncodeAV1ProfileInfoKHR {
                s_type: VK_STRUCTURE_TYPE_VIDEO_ENCODE_AV1_PROFILE_INFO_KHR,
                p_next: ptr::null(),
                std_profile: STD_VIDEO_AV1_PROFILE_MAIN,
            };
            let depths = probe_bit_depths(
                device,
                VK_VIDEO_CODEC_OPERATION_ENCODE_AV1_BIT_KHR,
                fns,
                &profile_info as *const _ as *const c_void,
                VK_STRUCTURE_TYPE_VIDEO_ENCODE_CAPABILITIES_KHR,
                VK_STRUCTURE_TYPE_VIDEO_ENCODE_AV1_CAPABILITIES_KHR,
                None,
            );
            if !depths.is_empty() {
                out.insert(VideoFormat::Av1, depths);
            }
        }
    }
}

unsafe fn enumerate_device_extensions(
    vk: &VkLib,
    physical_device: VkPhysicalDevice,
) -> Result<HashSet<String>, FFPipelineError> {
    unsafe {
        let mut ext_count: u32 = 0;
        let result = (vk.vkEnumerateDeviceExtensionProperties)(
            physical_device,
            ptr::null(),
            &mut ext_count,
            ptr::null_mut(),
        );
        if result != VK_SUCCESS {
            return Err(FFPipelineError::VulkanCapabilitiesError(format!(
                "vkEnumerateDeviceExtensionProperties failed: {result}"
            )));
        }

        let mut extensions: Vec<VkExtensionProperties> =
            vec![std::mem::zeroed(); ext_count as usize];
        let result = (vk.vkEnumerateDeviceExtensionProperties)(
            physical_device,
            ptr::null(),
            &mut ext_count,
            extensions.as_mut_ptr(),
        );
        if result != VK_SUCCESS {
            return Err(FFPipelineError::VulkanCapabilitiesError(format!(
                "vkEnumerateDeviceExtensionProperties failed: {result}"
            )));
        }

        let names = extensions
            .iter()
            .map(|e| {
                CStr::from_ptr(e.extension_name.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();

        Ok(names)
    }
}

/// Build the required pNext chain for VkVideoCapabilitiesKHR and probe
/// a single codec_op + bit_depth combination.
///
/// The Vulkan spec requires:
///   VkVideoCapabilitiesKHR.pNext → decode/encode caps → codec-specific caps
#[allow(clippy::too_many_arguments)]
unsafe fn try_profile(
    physical_device: VkPhysicalDevice,
    codec_op: u32,
    bit_depth_flag: u32,
    profile_p_next: *const c_void,
    decode_or_encode_caps_stype: u32,
    codec_caps_stype: u32,
    fns: VideoFns,
    decode_dpb_coincide: Option<&mut bool>,
) -> bool {
    unsafe {
        let profile = VkVideoProfileInfoKHR {
            s_type: VK_STRUCTURE_TYPE_VIDEO_PROFILE_INFO_KHR,
            p_next: profile_p_next,
            video_codec_operation: codec_op,
            chroma_subsampling: VK_VIDEO_CHROMA_SUBSAMPLING_420_BIT_KHR,
            luma_bit_depth: bit_depth_flag,
            chroma_bit_depth: bit_depth_flag,
        };

        let mut codec_caps = CapsBuf::new(codec_caps_stype);
        let mut dec_enc_caps = CapsBuf::new(decode_or_encode_caps_stype);
        dec_enc_caps.p_next = &mut codec_caps as *mut _ as *mut c_void;

        let mut caps: VkVideoCapabilitiesKHR = std::mem::zeroed();
        caps.s_type = VK_STRUCTURE_TYPE_VIDEO_CAPABILITIES_KHR;
        caps.p_next = &mut dec_enc_caps as *mut _ as *mut c_void;

        let result = (fns.capabilities)(physical_device, &profile, &mut caps);
        if result != VK_SUCCESS {
            log::debug!(
                "[vulkan]   codec_op=0x{:08x} bit_depth_flag=0x{:02x}: returned {}",
                codec_op,
                bit_depth_flag,
                result,
            );
            return false;
        }

        let is_coincide = decode_or_encode_caps_stype
            == VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR
            && dec_enc_caps.decode_flags()
                & VK_VIDEO_DECODE_CAPABILITY_DPB_AND_OUTPUT_COINCIDE_BIT_KHR
                != 0;
        if is_coincide && let Some(flag) = decode_dpb_coincide {
            *flag = true;
        }

        let Some(format_properties) = fns.format_properties else {
            return true;
        };

        // the image usage ffmpeg asks for (vulkan_decode.c, vulkan_encode.c); some drivers accept
        // the profile but have no image format for it
        let image_usage =
            if decode_or_encode_caps_stype == VK_STRUCTURE_TYPE_VIDEO_DECODE_CAPABILITIES_KHR {
                if is_coincide {
                    VK_IMAGE_USAGE_VIDEO_DECODE_DPB_BIT_KHR
                        | VK_IMAGE_USAGE_VIDEO_DECODE_DST_BIT_KHR
                        | VK_IMAGE_USAGE_TRANSFER_SRC_BIT
                        | VK_IMAGE_USAGE_SAMPLED_BIT
                } else {
                    VK_IMAGE_USAGE_VIDEO_DECODE_DPB_BIT_KHR
                }
            } else {
                VK_IMAGE_USAGE_VIDEO_ENCODE_DPB_BIT_KHR
            };

        let profile_list = VkVideoProfileListInfoKHR {
            s_type: VK_STRUCTURE_TYPE_VIDEO_PROFILE_LIST_INFO_KHR,
            p_next: ptr::null(),
            profile_count: 1,
            p_profiles: &profile,
        };
        let format_info = VkPhysicalDeviceVideoFormatInfoKHR {
            s_type: VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VIDEO_FORMAT_INFO_KHR,
            p_next: &profile_list as *const _ as *const c_void,
            image_usage,
        };
        let mut format_count = 0u32;
        let result = format_properties(
            physical_device,
            &format_info,
            &mut format_count,
            ptr::null_mut(),
        );
        if result != VK_SUCCESS || format_count == 0 {
            log::debug!(
                "[vulkan]   codec_op=0x{:08x} bit_depth_flag=0x{:02x}: no video format (returned {}, {} formats)",
                codec_op,
                bit_depth_flag,
                result,
                format_count,
            );
            return false;
        }
        true
    }
}

unsafe fn probe_bit_depths(
    physical_device: VkPhysicalDevice,
    codec_op: u32,
    fns: VideoFns,
    profile_p_next: *const c_void,
    decode_or_encode_caps_stype: u32,
    codec_caps_stype: u32,
    mut decode_dpb_coincide: Option<&mut bool>,
) -> Vec<u8> {
    let mut bit_depths = Vec::new();
    for &(flag, value) in BIT_DEPTHS {
        if unsafe {
            try_profile(
                physical_device,
                codec_op,
                flag,
                profile_p_next,
                decode_or_encode_caps_stype,
                codec_caps_stype,
                fns,
                decode_dpb_coincide.as_deref_mut(),
            )
        } {
            bit_depths.push(value);
        }
    }
    bit_depths
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTEGRATED: u32 = 1;

    fn identity(name: &str, device_type: u32) -> DeviceIdentity {
        DeviceIdentity {
            name: name.into(),
            device_type,
            vendor_id: 0,
            pci_device_id: 0,
            device_uuid: None,
            device_luid: None,
            drm_nodes: Vec::new(),
        }
    }

    fn video_extensions() -> HashSet<String> {
        [VK_KHR_VIDEO_DECODE_H264_EXTENSION_NAME.to_string()].into()
    }

    #[test]
    fn best_skips_cpu_devices() {
        let identities = [
            identity("llvmpipe", VK_PHYSICAL_DEVICE_TYPE_CPU),
            identity("igpu", INTEGRATED),
        ];
        let extensions = [HashSet::new(), HashSet::new()];
        assert_eq!(
            select_device(DeviceTarget::Best, &identities, &extensions).unwrap(),
            1
        );
    }

    #[test]
    fn best_prefers_video_extensions() {
        let identities = [identity("a", INTEGRATED), identity("b", INTEGRATED)];
        let extensions = [HashSet::new(), video_extensions()];
        assert_eq!(
            select_device(DeviceTarget::Best, &identities, &extensions).unwrap(),
            1
        );
    }

    #[test]
    fn best_fails_with_only_cpu_devices() {
        let identities = [identity("llvmpipe", VK_PHYSICAL_DEVICE_TYPE_CPU)];
        let extensions = [video_extensions()];
        assert!(select_device(DeviceTarget::Best, &identities, &extensions).is_err());
    }

    #[test]
    fn selected_device_overrides_best() {
        let identities = [
            identity("Quadro P620", VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU),
            identity(
                "AMD Radeon Pro WX 3200 Series (RADV POLARIS12)",
                VK_PHYSICAL_DEVICE_TYPE_DISCRETE_GPU,
            ),
        ];
        let extensions = [video_extensions(), HashSet::new()];
        let select = |device: VulkanDevice| {
            select_device(DeviceTarget::Selected(&device), &identities, &extensions)
        };
        assert_eq!(select(VulkanDevice::Index(1)).unwrap(), 1);
        assert_eq!(select(VulkanDevice::from("WX 3200")).unwrap(), 1);
        assert_eq!(select(VulkanDevice::from("P620")).unwrap(), 0);
        assert!(select(VulkanDevice::Index(2)).is_err());
        assert!(select(VulkanDevice::from("wx 3200")).is_err());
        assert!(select(VulkanDevice::from("")).is_err());
    }
}
