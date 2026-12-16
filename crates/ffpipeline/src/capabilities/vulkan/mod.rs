use std::collections::HashMap;

use serde::Serialize;

use crate::pipeline::{PixelFormat, Sampling, VideoFormat};

/// `false` where the backend below is a stub.
pub const HAS_PROBE: bool = cfg!(all(
    any(target_os = "linux", target_os = "windows"),
    any(target_arch = "x86_64", target_arch = "aarch64")
));

#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) mod probe;

#[cfg(all(
    any(target_os = "linux", target_os = "windows"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub use probe::{best_device_luid, list_devices};

#[cfg(not(all(
    any(target_os = "linux", target_os = "windows"),
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub(crate) mod stub;

#[cfg(not(all(
    any(target_os = "linux", target_os = "windows"),
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub use stub::{best_device_luid, list_devices};

/// Same textual form `nvidia-smi -L` prints, so the two can be compared by eye
pub fn format_uuid(uuid: [u8; 16]) -> String {
    let hex: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// same forms as ffmpeg's `-init_hw_device vulkan:<device>`
#[derive(Debug, Clone, PartialEq)]
pub enum VulkanDevice {
    Index(u32),
    Name(String),
}

impl From<&str> for VulkanDevice {
    fn from(value: &str) -> Self {
        value.parse().map_or_else(
            |_| VulkanDevice::Name(value.to_owned()),
            VulkanDevice::Index,
        )
    }
}

#[derive(Debug, Clone)]
pub struct VulkanDeviceInfo {
    pub index: u32,
    pub name: String,
    pub device_type: &'static str,
    pub is_default: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct VulkanCapabilities {
    pub(crate) device_index: u32,
    pub(crate) supported_decoders: HashMap<VideoFormat, Vec<u8>>,
    pub(crate) supported_encoders: HashMap<VideoFormat, Vec<u8>>,
    pub(crate) can_import_drm_prime: bool,
    pub(crate) decode_dpb_coincide: bool,
}

impl VulkanCapabilities {
    pub fn can_decode(&self, format: &VideoFormat, pixel_format: &PixelFormat) -> bool {
        if pixel_format.sampling() != Sampling::Yuv420 {
            return false;
        }

        self.supported_decoders
            .get(format)
            .is_some_and(|bit_depths| bit_depths.contains(&pixel_format.bit_depth()))
    }

    pub fn can_encode(&self, format: &VideoFormat, bit_depth: u8) -> bool {
        self.supported_encoders
            .get(format)
            .is_some_and(|bit_depths| bit_depths.contains(&bit_depth))
    }

    pub fn can_import_drm_prime(&self) -> bool {
        self.can_import_drm_prime
    }

    pub fn decode_dpb_coincide(&self) -> bool {
        self.decode_dpb_coincide
    }

    pub fn device_index(&self) -> u32 {
        self.device_index
    }
}
