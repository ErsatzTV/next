mod common;

use common::*;
use ffpipeline::accel::vulkan::Vulkan;
use ffpipeline::capabilities::vulkan::VulkanCapabilities;
use ffpipeline::ffmpeg_info::KnownHardwareAccel;
use ffpipeline::hw_accel::HardwareAccel;

fn probe() -> Option<HardwareAccel> {
    let capabilities = VulkanCapabilities::probe().ok()?;
    Some(HardwareAccel::Vulkan(Vulkan { capabilities }))
}

async fn accel() -> Option<HardwareAccel> {
    hardware_accel(KnownHardwareAccel::Vulkan, probe).await
}

shared_tests!(accel);
