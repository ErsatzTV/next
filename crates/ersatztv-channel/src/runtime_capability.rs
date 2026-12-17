use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use ffpipeline::capabilities;
use ffpipeline::capabilities::vulkan::VulkanDevice;
use ffpipeline::ffmpeg_info::{AvailableHardware, FfmpegBehaviorProfile, FfmpegInfo};
use ffpipeline::hw_accel::{HardwareAccel as PipelineAccel, HwAccel};
use ffpipeline::pipeline::{EncodeFormat, PixelFormat};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{ChannelConfig, DEFAULT_VAAPI_DEVICE, HardwareAccel, VaapiDriver, VideoFormat};
use crate::error::ChannelError;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(30);

const DECODE_CODECS: [&str; 7] = ["av1", "h264", "hevc", "mpeg2video", "vc1", "vp8", "vp9"];
const DECODE_PIXEL_FORMATS: [&str; 9] = [
    "yuv420p",
    "yuv420p10le",
    "yuv420p12le",
    "yuv422p",
    "yuv422p10le",
    "yuv422p12le",
    "yuv444p",
    "yuv444p10le",
    "yuv444p12le",
];
const ENCODE_FORMATS: [VideoFormat; 3] = [
    VideoFormat::H264,
    VideoFormat::Hevc,
    VideoFormat::Mpeg2Video,
];
const ENCODE_BIT_DEPTHS: [u8; 2] = [8, 10];

/// What this machine and ffmpeg build can do with a channel config.
#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq)]
#[schemars(title = "RuntimeCapability")]
pub struct RuntimeCapability {
    /// The ffmpeg build the channel config selects.
    pub ffmpeg: FfmpegRuntime,
    /// Hardware capabilities probed per accel on this host, selected or not; FFmpeg
    /// compatibility restrictions are reported in `ffmpeg.limitations`. VAAPI appears once per
    /// render node and driver; the others once. `configured` marks the config's entry.
    pub accels: Vec<AccelRuntime>,
}

#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq)]
#[schemars(title = "FfmpegRuntime")]
pub struct FfmpegRuntime {
    /// Path from the channel config, or `ffmpeg` (found on `PATH`) when it sets none.
    pub path: String,
    /// Version from `ffmpeg -version`, e.g. `n9.1-etv.2`, or `null` when it couldn't be read.
    pub version: Option<String>,
    /// Compatibility profile based on this build's reported capabilities, independent of
    /// `recommended_version`.
    pub profile: FfmpegProfile,
    /// Recommended ErsatzTV-ffmpeg release tag for this Next build, e.g. `9.1-2`.
    pub recommended_version: String,
    /// Release page URL for `recommended_version`.
    pub recommended_url: String,
    /// Hardware accels the ffmpeg build lists (`ffmpeg -hwaccels`).
    pub hwaccels: Vec<String>,
    /// Sorted, unique limitation keys applied beyond `accels`. Empty when `profile` is `full`;
    /// consumers must tolerate unknown keys.
    pub limitations: Vec<String>,
}

/// Compatibility profile for the probed ffmpeg build.
#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[schemars(title = "FfmpegProfile")]
pub enum FfmpegProfile {
    Conservative,
    Partial,
    Full,
}

impl From<FfmpegBehaviorProfile> for FfmpegProfile {
    fn from(profile: FfmpegBehaviorProfile) -> Self {
        match profile {
            FfmpegBehaviorProfile::Conservative => Self::Conservative,
            FfmpegBehaviorProfile::Partial => Self::Partial,
            FfmpegBehaviorProfile::Full => Self::Full,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq)]
#[schemars(title = "AccelRuntime")]
pub struct AccelRuntime {
    /// The `normalization.video.accel` value.
    pub accel: String,
    /// Whether this is the accel, device and driver the channel config selects.
    pub configured: bool,
    /// Whether the channel can use this accel. `decode` and `encode` are empty unless it is
    /// `available`.
    pub status: AccelStatus,
    /// Why the accel (or its encoder) isn't available, or `null`.
    pub error: Option<String>,
    /// The device probed: the VAAPI render node, the AMF adapter (`<index>: <description>`, or
    /// the configured index when the probe failed), or the Vulkan device (`<index>: <name>`, or
    /// the configured value when the probe failed). `null` for other accels.
    pub device: Option<String>,
    /// The VAAPI driver probed, as a `normalization.video.vaapi_driver` value; `null` when libva
    /// selected it, and for other accels.
    pub driver: Option<String>,
    /// Source codecs the channel decodes in hardware. Each codec was checked with a typical profile
    /// for each pixel format; a stream's actual profile or interlacing can still make it decode in
    /// software. A codec or pixel format not listed decodes in software.
    pub decode: Vec<DecodeSupport>,
    /// `normalization.video.format` values the channel encodes in hardware, by
    /// `normalization.video.bit_depth`. Anything not listed encodes in software.
    pub encode: Vec<EncodeSupport>,
}

/// `available`: the channel uses this accel. `ffmpeg_missing`: the ffmpeg build lacks its hwaccel,
/// so the channel uses software. `probe_failed`: the device or driver couldn't be opened (see
/// `error`). `timeout`: the probe didn't finish. `skipped`: not probed, because an earlier probe of
/// the same accel didn't finish.
#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[schemars(title = "AccelStatus")]
pub enum AccelStatus {
    Available,
    FfmpegMissing,
    ProbeFailed,
    Timeout,
    Skipped,
}

#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq)]
#[schemars(title = "DecodeSupport")]
pub struct DecodeSupport {
    /// Codec name as ffprobe reports it (`codec_name`), e.g. `hevc`.
    pub format: String,
    /// Pixel formats as ffprobe reports them (`pix_fmt`), e.g. `yuv420p10le`.
    pub pixel_formats: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, JsonSchema, PartialEq)]
#[schemars(title = "EncodeSupport")]
pub struct EncodeSupport {
    /// A `normalization.video.format` value.
    pub format: String,
    /// `normalization.video.bit_depth` values.
    pub bit_depths: Vec<u8>,
}

/// What a probe config lacks falls back to this: defaults throughout, no accel selected. The
/// probe never reads the playout folder or audio settings, so a partial config is enough.
pub fn base_config() -> Value {
    serde_json::json!({
        "playout": { "folder": std::env::temp_dir() },
        "ffmpeg": {},
        "normalization": { "audio": {}, "video": {} },
    })
}

pub async fn probe(config: &ChannelConfig) -> Result<RuntimeCapability, ChannelError> {
    let ffmpeg_path = config
        .ffmpeg
        .ffmpeg_path
        .as_deref()
        .unwrap_or(Path::new("ffmpeg"));
    let ffmpeg_info = tokio::time::timeout(
        FFMPEG_TIMEOUT,
        FfmpegInfo::load(
            ffmpeg_path,
            &config.ffmpeg.disabled_filters,
            &config.ffmpeg.preferred_filters,
            None,
        ),
    )
    .await
    .map_err(|_| {
        ChannelError::DescribeProbe(format!("{} did not answer", ffmpeg_path.display()))
    })??;
    let hwaccels = ffmpeg_info.hw_accels();

    let mut available_hw = AvailableHardware::default();
    let accels = platform_accels()
        .into_iter()
        .flat_map(|accel| match accel {
            HardwareAccel::Vaapi => probe_vaapi(config, &hwaccels, &mut available_hw),
            HardwareAccel::Vulkan => probe_vulkan(config, &hwaccels, &mut available_hw),
            _ => vec![probe_accel(config, &accel, &hwaccels, &mut available_hw)],
        })
        .collect();

    let pin = FfmpegInfo::pinned();
    let limitations = ffmpeg_info.compatibility_limitations(&available_hw);

    Ok(RuntimeCapability {
        ffmpeg: FfmpegRuntime {
            path: ffmpeg_path.display().to_string(),
            version: ffmpeg_info.version().map(String::from),
            profile: ffmpeg_info.behavior_profile().into(),
            recommended_version: pin.tag.clone(),
            recommended_url: pin.url.clone(),
            hwaccels,
            limitations,
        },
        accels,
    })
}

fn platform_accels() -> Vec<HardwareAccel> {
    let all = [
        HardwareAccel::Amf,
        HardwareAccel::Cuda,
        HardwareAccel::Qsv,
        HardwareAccel::Rkmpp,
        HardwareAccel::Vaapi,
        HardwareAccel::VideoToolbox,
        HardwareAccel::Vulkan,
    ];
    all.into_iter()
        .filter(|accel| match accel {
            HardwareAccel::Amf => capabilities::amf::HAS_PROBE,
            HardwareAccel::Cuda => capabilities::nvidia::HAS_PROBE,
            HardwareAccel::Qsv => capabilities::qsv::HAS_PROBE,
            HardwareAccel::Rkmpp => capabilities::rkmpp::HAS_PROBE,
            HardwareAccel::Vaapi => capabilities::vaapi::HAS_PROBE,
            HardwareAccel::VideoToolbox => capabilities::videotoolbox::HAS_PROBE,
            HardwareAccel::Vulkan => capabilities::vulkan::HAS_PROBE,
        })
        .collect()
}

/// A wrong node or driver is the usual VAAPI problem, so try every combination.
fn probe_vaapi(
    config: &ChannelConfig,
    hwaccels: &[String],
    available_hw: &mut AvailableHardware,
) -> Vec<AccelRuntime> {
    let video = &config.normalization.video;
    if !hwaccels.iter().any(|a| a == "vaapi") {
        return vec![probe_accel(
            config,
            &HardwareAccel::Vaapi,
            hwaccels,
            available_hw,
        )];
    }

    let configured_device = vaapi_device(config);
    let mut devices = render_nodes();
    if !devices.contains(&configured_device) {
        devices.push(configured_device.clone());
    }
    let drivers = [
        None,
        Some(VaapiDriver::Ihd),
        Some(VaapiDriver::I965),
        Some(VaapiDriver::RadeonSI),
    ];

    let mut entries = Vec::new();
    // libva reads the driver from a process-wide env var; a hung probe would race the next one
    let mut hung = false;
    for device in &devices {
        for driver in &drivers {
            let mut combo = config.clone();
            combo.normalization.video.vaapi_device = Some(device.clone());
            combo.normalization.video.vaapi_driver = driver.clone();
            let mut entry = if hung {
                AccelRuntime {
                    status: AccelStatus::Skipped,
                    error: Some(String::from("an earlier VAAPI probe did not finish")),
                    ..unprobed(&combo, &HardwareAccel::Vaapi)
                }
            } else {
                probe_accel(&combo, &HardwareAccel::Vaapi, hwaccels, available_hw)
            };
            entry.configured = video.accel == Some(HardwareAccel::Vaapi)
                && *device == configured_device
                && *driver == video.vaapi_driver;
            hung |= entry.status == AccelStatus::Timeout;
            entries.push(entry);
        }
    }
    entries
}

/// every device, to help pick `vulkan_device`
fn probe_vulkan(
    config: &ChannelConfig,
    hwaccels: &[String],
    available_hw: &mut AvailableHardware,
) -> Vec<AccelRuntime> {
    if !hwaccels.iter().any(|a| a == "vulkan") {
        return vec![probe_accel(
            config,
            &HardwareAccel::Vulkan,
            hwaccels,
            available_hw,
        )];
    }
    let devices = match bounded(PROBE_TIMEOUT, capabilities::vulkan::list_devices) {
        Some(Ok(devices)) => devices,
        Some(Err(_)) => {
            return vec![probe_accel(
                config,
                &HardwareAccel::Vulkan,
                hwaccels,
                available_hw,
            )];
        }
        None => {
            return vec![AccelRuntime {
                status: AccelStatus::Timeout,
                error: Some(format!(
                    "probe did not finish in {}s",
                    PROBE_TIMEOUT.as_secs()
                )),
                ..unprobed(config, &HardwareAccel::Vulkan)
            }];
        }
    };

    let video = &config.normalization.video;
    let configured_index = match video.vulkan_device.as_deref().map(VulkanDevice::from) {
        None => devices.iter().find(|d| d.is_default),
        Some(VulkanDevice::Index(index)) => devices.iter().find(|d| d.index == index),
        Some(VulkanDevice::Name(name)) => (!name.is_empty())
            .then(|| devices.iter().find(|d| d.name.contains(&name)))
            .flatten(),
    }
    .map(|d| d.index);

    // llvmpipe runs on the CPU
    let gpus: Vec<_> = devices.iter().filter(|d| d.device_type != "cpu").collect();
    if gpus.is_empty() && video.vulkan_device.is_none() {
        return vec![probe_accel(
            config,
            &HardwareAccel::Vulkan,
            hwaccels,
            available_hw,
        )];
    }

    let mut entries = Vec::new();
    let mut hung = false;
    let mut probe_or_skip = |cfg: &ChannelConfig| {
        let entry = if hung {
            AccelRuntime {
                status: AccelStatus::Skipped,
                error: Some(String::from("an earlier Vulkan probe did not finish")),
                ..unprobed(cfg, &HardwareAccel::Vulkan)
            }
        } else {
            probe_accel(cfg, &HardwareAccel::Vulkan, hwaccels, available_hw)
        };
        hung |= entry.status == AccelStatus::Timeout;
        entry
    };

    let mut probed_configured = false;
    for device in gpus {
        let mut combo = config.clone();
        combo.normalization.video.vulkan_device = Some(device.index.to_string());
        let mut entry = probe_or_skip(&combo);
        entry.device = Some(format!("{}: {}", device.index, device.name));
        let is_configured = configured_index == Some(device.index);
        probed_configured |= is_configured;
        entry.configured = video.accel == Some(HardwareAccel::Vulkan) && is_configured;
        entries.push(entry);
    }

    if video.vulkan_device.is_some() && !probed_configured {
        let mut entry = probe_or_skip(config);
        if let Some(device) = configured_index.and_then(|i| devices.iter().find(|d| d.index == i)) {
            entry.device = Some(format!("{}: {}", device.index, device.name));
        }
        entry.configured = video.accel == Some(HardwareAccel::Vulkan);
        entries.push(entry);
    }

    entries
}

fn render_nodes() -> Vec<PathBuf> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("renderD"))
        .map(|e| e.path())
        .collect();
    nodes.sort();
    nodes
}

fn vaapi_device(config: &ChannelConfig) -> PathBuf {
    config
        .normalization
        .video
        .vaapi_device
        .clone()
        .unwrap_or_else(|| PathBuf::from(DEFAULT_VAAPI_DEVICE))
}

fn unprobed(config: &ChannelConfig, accel: &HardwareAccel) -> AccelRuntime {
    let video = &config.normalization.video;
    AccelRuntime {
        accel: enum_name(accel),
        configured: video.accel.as_ref() == Some(accel),
        status: AccelStatus::Available,
        error: None,
        device: configured_device(config, accel),
        driver: match accel {
            HardwareAccel::Vaapi => video.vaapi_driver.as_ref().map(enum_name),
            _ => None,
        },
        decode: Vec::new(),
        encode: Vec::new(),
    }
}

fn probe_accel(
    config: &ChannelConfig,
    accel: &HardwareAccel,
    hwaccels: &[String],
    available_hw: &mut AvailableHardware,
) -> AccelRuntime {
    let name = enum_name(accel);
    let mut runtime = unprobed(config, accel);

    if !hwaccels.contains(&name) {
        runtime.status = AccelStatus::FfmpegMissing;
        runtime.error = Some(format!("ffmpeg has no `{name}` hwaccel"));
        return runtime;
    }

    let thread_config = config.clone();
    let thread_accel = accel.clone();
    let probed = bounded(PROBE_TIMEOUT, move || {
        thread_accel
            .try_to_pipeline(&thread_config)
            .map(|a| support(&a))
    });

    match probed {
        Some(Ok(support)) => {
            record_available_hardware(available_hw, accel, &support.traits);
            runtime.device = support.device.or(runtime.device);
            runtime.decode = support.decode;
            runtime.encode = support.encode;
            runtime.error = support.error;
        }
        Some(Err(e)) => {
            runtime.status = AccelStatus::ProbeFailed;
            runtime.error = Some(e);
        }
        None => {
            runtime.status = AccelStatus::Timeout;
            runtime.error = Some(format!(
                "probe did not finish in {}s",
                PROBE_TIMEOUT.as_secs()
            ));
        }
    }
    runtime
}

/// Known before probing, so a failed probe still names its device.
fn configured_device(config: &ChannelConfig, accel: &HardwareAccel) -> Option<String> {
    let video = &config.normalization.video;
    match accel {
        HardwareAccel::Vaapi => Some(vaapi_device(config).display().to_string()),
        HardwareAccel::Amf => video.amf_device.map(|index| index.to_string()),
        HardwareAccel::Vulkan => video.vulkan_device.clone(),
        _ => None,
    }
}

/// `None` on timeout; the thread keeps running.
// not spawn_blocking: runtime shutdown waits for blocking tasks, so a hung driver would hang describe
fn bounded<T: Send + 'static>(
    timeout: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).ok()
}

#[derive(Default)]
struct AccelTraits {
    qsv_fixed_pool: bool,
    qsv_mpeg2_decode: bool,
    vaapi_radeonsi: bool,
    vulkan_coincide: bool,
}

fn record_available_hardware(
    available_hw: &mut AvailableHardware,
    accel: &HardwareAccel,
    traits: &AccelTraits,
) {
    match accel {
        HardwareAccel::Amf => available_hw.amf = true,
        HardwareAccel::Cuda => available_hw.cuda = true,
        HardwareAccel::Qsv => {
            available_hw.qsv = true;
            available_hw.qsv_fixed_pool |= traits.qsv_fixed_pool;
            available_hw.qsv_mpeg2_decode |= traits.qsv_mpeg2_decode;
        }
        HardwareAccel::Rkmpp => available_hw.rkmpp = true,
        HardwareAccel::Vaapi => {
            available_hw.vaapi = true;
            available_hw.vaapi_radeonsi |= traits.vaapi_radeonsi;
        }
        HardwareAccel::VideoToolbox => available_hw.videotoolbox = true,
        HardwareAccel::Vulkan => {
            available_hw.vulkan = true;
            available_hw.vulkan_coincide |= traits.vulkan_coincide;
        }
    }
}

struct AccelSupport {
    device: Option<String>,
    decode: Vec<DecodeSupport>,
    encode: Vec<EncodeSupport>,
    error: Option<String>,
    traits: AccelTraits,
}

fn support(accel: &PipelineAccel) -> AccelSupport {
    let traits = match accel {
        PipelineAccel::Qsv(qsv) => AccelTraits {
            qsv_fixed_pool: qsv.capabilities.requires_fixed_pool(),
            qsv_mpeg2_decode: qsv.can_decode("mpeg2video", "main", &PixelFormat::Yuv420p),
            ..AccelTraits::default()
        },
        PipelineAccel::Vaapi(vaapi) => AccelTraits {
            vaapi_radeonsi: vaapi.capabilities.is_mesa_radeonsi(),
            ..AccelTraits::default()
        },
        PipelineAccel::Vulkan(vulkan) => AccelTraits {
            vulkan_coincide: vulkan.capabilities.decode_dpb_coincide(),
            ..AccelTraits::default()
        },
        _ => AccelTraits::default(),
    };

    let device = match accel {
        PipelineAccel::Vaapi(vaapi) => Some(vaapi.device.clone()),
        PipelineAccel::Amf(amf) => amf
            .capabilities
            .adapter()
            .map(|a| format!("{}: {}", a.index, a.description)),
        _ => None,
    };

    let error = match accel {
        PipelineAccel::Cuda(cuda) => cuda.capabilities.encode_probe_error().map(str::to_string),
        _ => None,
    };

    let decode = DECODE_CODECS
        .iter()
        .filter_map(|codec| {
            let pixel_formats: Vec<String> = DECODE_PIXEL_FORMATS
                .iter()
                .filter(|pix_fmt| {
                    let pixel_format = PixelFormat::parse(pix_fmt);
                    accel.can_decode(codec, typical_profile(codec, &pixel_format), &pixel_format)
                })
                .map(|pix_fmt| pix_fmt.to_string())
                .collect();
            (!pixel_formats.is_empty()).then(|| DecodeSupport {
                format: codec.to_string(),
                pixel_formats,
            })
        })
        .collect();

    let encode = ENCODE_FORMATS
        .iter()
        .filter_map(|format| {
            let bit_depths: Vec<u8> = ENCODE_BIT_DEPTHS
                .into_iter()
                .filter(|bit_depth| accel.can_encode(&EncodeFormat::from(*format), *bit_depth))
                .collect();
            (!bit_depths.is_empty()).then(|| EncodeSupport {
                format: enum_name(format),
                bit_depths,
            })
        })
        .collect();

    AccelSupport {
        device,
        decode,
        encode,
        error,
        traits,
    }
}

/// ffprobe profile names. Only VAAPI's decode check uses the profile.
fn typical_profile(codec: &str, pixel_format: &PixelFormat) -> &'static str {
    use ffpipeline::pipeline::Sampling;

    let bit_depth = pixel_format.bit_depth();
    match (codec, pixel_format.sampling(), bit_depth) {
        ("h264", Sampling::Yuv420, 8) => "high",
        ("h264", Sampling::Yuv420, _) => "high 10",
        ("h264", Sampling::Yuv422, _) => "high 4:2:2",
        ("h264", _, _) => "high 4:4:4 predictive",
        ("hevc", Sampling::Yuv420, 8) => "main",
        ("hevc", Sampling::Yuv420, 10) => "main 10",
        ("hevc", _, _) => "rext",
        ("mpeg2video", Sampling::Yuv420, _) => "main",
        ("mpeg2video", _, _) => "4:2:2",
        ("vc1", _, _) => "advanced",
        ("vp8", _, _) => "0",
        ("vp9", Sampling::Yuv420, 8) => "profile 0",
        ("vp9", Sampling::Yuv420, _) => "profile 2",
        ("vp9", _, 8) => "profile 1",
        ("vp9", _, _) => "profile 3",
        ("av1", Sampling::Yuv420, 8 | 10) => "main",
        ("av1", Sampling::Yuv444, 8 | 10) => "high",
        (_, _, _) => "professional",
    }
}

fn enum_name<T: Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn bounded_returns_in_time() {
        assert_eq!(bounded(Duration::from_secs(5), || 7), Some(7));
    }

    #[test]
    fn bounded_gives_up_on_a_hung_call() {
        let started = Instant::now();
        let result = bounded(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_secs(60));
        });
        assert_eq!(result, None);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn qsv_support_preserves_raw_decode_and_records_mpeg2_trait() {
        use std::collections::HashMap;

        use ffpipeline::accel::qsv::Qsv;
        use ffpipeline::capabilities::qsv::QsvCapabilities;
        use ffpipeline::ffmpeg_info::FfmpegCapabilities;
        use ffpipeline::pipeline::VideoFormat as PipelineVideoFormat;

        let encoders = HashMap::from([(PipelineVideoFormat::H264, vec![8])]);
        let with_mpeg2 = PipelineAccel::Qsv(Qsv {
            capabilities: QsvCapabilities::test_with_encoders(encoders.clone(), Some((2, 13)))
                .with_test_decoders(HashMap::from([
                    (PipelineVideoFormat::H264, vec![8]),
                    (PipelineVideoFormat::Mpeg2Video, vec![8]),
                ])),
        });
        let without_mpeg2 = PipelineAccel::Qsv(Qsv {
            capabilities: QsvCapabilities::test_with_encoders(encoders, Some((2, 13)))
                .with_test_decoders(HashMap::from([(PipelineVideoFormat::H264, vec![8])])),
        });

        let with_support = support(&with_mpeg2);
        assert!(
            with_support
                .decode
                .iter()
                .any(|d| d.format == "mpeg2video" && d.pixel_formats == vec!["yuv420p"])
        );
        assert!(with_support.traits.qsv_mpeg2_decode);

        let mut hw_with = AvailableHardware::default();
        record_available_hardware(&mut hw_with, &HardwareAccel::Qsv, &with_support.traits);
        let conservative_with =
            FfmpegCapabilities::conservative().compatibility_limitations(&hw_with);
        assert!(conservative_with.contains(&String::from("qsv_software_decode")));
        assert!(conservative_with.contains(&String::from("qsv_mpeg2_software_transcode")));
        assert!(
            FfmpegCapabilities::all()
                .compatibility_limitations(&hw_with)
                .is_empty()
        );

        let without_support = support(&without_mpeg2);
        assert!(
            !without_support
                .decode
                .iter()
                .any(|d| d.format == "mpeg2video")
        );
        assert!(!without_support.traits.qsv_mpeg2_decode);

        let mut hw_without = AvailableHardware::default();
        record_available_hardware(
            &mut hw_without,
            &HardwareAccel::Qsv,
            &without_support.traits,
        );
        let conservative_without =
            FfmpegCapabilities::conservative().compatibility_limitations(&hw_without);
        assert!(conservative_without.contains(&String::from("qsv_software_decode")));
        assert!(!conservative_without.contains(&String::from("qsv_mpeg2_software_transcode")));
        assert!(
            FfmpegCapabilities::all()
                .compatibility_limitations(&hw_without)
                .is_empty()
        );
    }
}
