mod common;

use common::*;
use ffpipeline::accel::vulkan::Vulkan;
use ffpipeline::capabilities::vulkan::{VulkanCapabilities, VulkanDevice};
use ffpipeline::ffmpeg_info::KnownHardwareAccel;
use ffpipeline::hw_accel::HardwareAccel;

fn probe() -> Option<HardwareAccel> {
    let device = std::env::var("ETV_TEST_VULKAN_DEVICE")
        .ok()
        .filter(|d| !d.is_empty())
        .map(|d| VulkanDevice::from(d.as_str()));
    let capabilities = VulkanCapabilities::probe_device(device.as_ref()).ok()?;
    Some(HardwareAccel::Vulkan(Vulkan { capabilities }))
}

async fn accel() -> Option<HardwareAccel> {
    hardware_accel(KnownHardwareAccel::Vulkan, probe).await
}

shared_tests!(accel);
