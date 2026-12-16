use std::collections::HashMap;

use crate::capabilities::vulkan::{VulkanCapabilities, VulkanDevice, VulkanDeviceInfo};
use crate::error::FFPipelineError;

pub fn best_device_luid(_vendor_id: u32) -> Result<Option<[u8; 8]>, FFPipelineError> {
    Ok(None)
}

pub fn list_devices() -> Result<Vec<VulkanDeviceInfo>, FFPipelineError> {
    Ok(Vec::new())
}

impl VulkanCapabilities {
    pub fn probe_device(
        _device: Option<&VulkanDevice>,
    ) -> Result<VulkanCapabilities, FFPipelineError> {
        Self::probe()
    }

    pub fn probe() -> Result<VulkanCapabilities, FFPipelineError> {
        Ok(VulkanCapabilities {
            device_index: 0,
            supported_decoders: HashMap::new(),
            supported_encoders: HashMap::new(),
            can_import_drm_prime: false,
            decode_dpb_coincide: false,
        })
    }

    pub fn probe_for_nvidia(
        _device_uuid: Option<[u8; 16]>,
    ) -> Result<VulkanCapabilities, FFPipelineError> {
        Self::probe()
    }

    pub fn probe_for_vaapi(
        _device: &str,
        _vaapi: &crate::capabilities::vaapi::VaapiCapabilities,
    ) -> Result<VulkanCapabilities, FFPipelineError> {
        Self::probe()
    }
}
