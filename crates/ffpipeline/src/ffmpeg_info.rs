use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::convert::Into;
use std::iter::Iterator;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use ersatztv_core::process;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumIter, IntoEnumIterator, IntoStaticStr};

use crate::error::FFPipelineError;

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

const FFMPEG_PIN_JSON: &str = include_str!("../../../.github/ffmpeg.json");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegPin {
    pub tag: String,
    pub repo: &'static str,
    pub url: String,
}

impl FfmpegPin {
    /// Must match `.github/scripts/ffmpeg-pin.sh`: `X.Y[.Z]-N` or `X.Y[.Z]-<sha8>-develop`.
    pub fn from_tag(tag: &str) -> Option<Self> {
        let is_series = |s: &str| {
            let mut parts = s.split('.');
            let count = parts.clone().count();
            (count == 2 || count == 3)
                && parts.all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        };

        if let Some(stem) = tag.strip_suffix("-develop") {
            let (series, sha8) = stem.split_once('-')?;
            if !is_series(series)
                || sha8.len() != 8
                || !sha8.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return None;
            }
            let repo = "ErsatzTV/ffmpeg-develop-builds";
            return Some(Self {
                tag: tag.to_string(),
                repo,
                url: format!("https://github.com/{repo}/releases/tag/{tag}"),
            });
        }

        let (series, rev) = tag.split_once('-')?;
        if !is_series(series) || rev.is_empty() || !rev.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let repo = "ErsatzTV/ErsatzTV-ffmpeg";
        Some(Self {
            tag: tag.to_string(),
            repo,
            url: format!("https://github.com/{repo}/releases/tag/{tag}"),
        })
    }
}

/// 9.1-2 shipped before `-etv_capabilities`.
const LEGACY_9_1_2_VERSION_TOKENS: &[&str] = &["n9.1-etv.2", "9.1-etv.2"];

const ETV_CAPABILITIES_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Deserialize)]
struct EtvCapabilitiesReport {
    schema_version: u32,
    capabilities: Vec<String>,
}

static FFMPEG_PIN: LazyLock<FfmpegPin> = LazyLock::new(|| {
    let json: serde_json::Value =
        serde_json::from_str(FFMPEG_PIN_JSON).expect("valid .github/ffmpeg.json");
    let tag = json["tag"].as_str().expect("tag in .github/ffmpeg.json");
    FfmpegPin::from_tag(tag).expect("recognized tag format in .github/ffmpeg.json")
});

static KNOWN_ACCELS: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| KnownHardwareAccel::iter().map(|x| x.into()).collect());

static KNOWN_DECODERS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    KnownDecoders::iter()
        .map(|x| x.into())
        .collect::<Vec<&str>>()
});

static KNOWN_ENCODERS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    KnownEncoder::iter()
        .map(|x| x.into())
        .collect::<Vec<&str>>()
});

static KNOWN_FILTERS: LazyLock<Vec<&'static str>> = LazyLock::new(|| {
    KnownVideoFilter::iter()
        .map(|x| x.into())
        .collect::<Vec<&str>>()
});

/// Filter presence alone cannot detect patched builds or renamed options.
static OPTION_PROBED_FILTERS: &[KnownVideoFilter] = &[
    KnownVideoFilter::LibPlacebo,
    KnownVideoFilter::OverlayCuda,
    KnownVideoFilter::ScaleVt,
    KnownVideoFilter::VppAmf,
    KnownVideoFilter::VppQsv,
];

fn option_probed_filters_for(accel: Option<&KnownHardwareAccel>) -> &'static [KnownVideoFilter] {
    match accel {
        Some(KnownHardwareAccel::Amf) => &[KnownVideoFilter::VppAmf],
        Some(KnownHardwareAccel::Cuda) => {
            &[KnownVideoFilter::LibPlacebo, KnownVideoFilter::OverlayCuda]
        }
        Some(KnownHardwareAccel::Qsv) => &[KnownVideoFilter::VppQsv],
        Some(KnownHardwareAccel::Vaapi) => &[KnownVideoFilter::LibPlacebo],
        Some(KnownHardwareAccel::VideoToolbox) => &[KnownVideoFilter::ScaleVt],
        Some(KnownHardwareAccel::Vulkan) => &[KnownVideoFilter::LibPlacebo],
        Some(KnownHardwareAccel::Rkmpp | KnownHardwareAccel::Opencl) | None => &[],
    }
}

#[derive(Display, EnumIter, IntoStaticStr, Debug, PartialEq)]
pub enum KnownHardwareAccel {
    #[strum(serialize = "amf")]
    Amf,
    #[strum(serialize = "cuda")]
    Cuda,
    #[strum(serialize = "qsv")]
    Qsv,
    #[strum(serialize = "rkmpp")]
    Rkmpp,
    #[strum(serialize = "vaapi")]
    Vaapi,
    #[strum(serialize = "videotoolbox")]
    VideoToolbox,
    #[strum(serialize = "vulkan")]
    Vulkan,
    #[strum(serialize = "opencl")]
    Opencl,
}

/// Convert a KnownHardwareAccel to a Cow-wrapped &'static str.
impl From<KnownHardwareAccel> for Cow<'static, str> {
    fn from(value: KnownHardwareAccel) -> Self {
        Cow::<'static, str>::from(<KnownHardwareAccel as Into<&'static str>>::into(value))
    }
}

#[derive(Display, EnumIter, IntoStaticStr, Debug, PartialEq)]
pub enum KnownVideoFilter {
    #[strum(serialize = "bwdif")]
    Bwdif,
    #[strum(serialize = "bwdif_cuda")]
    BwdifCuda,
    #[strum(serialize = "bwdif_vulkan")]
    BwdifVulkan,
    #[strum(serialize = "deinterlace_vaapi")]
    DeinterlaceVaapi,
    #[strum(serialize = "libplacebo")]
    LibPlacebo,
    #[strum(serialize = "overlay_amf")]
    OverlayAmf,
    #[strum(serialize = "overlay_cuda")]
    OverlayCuda,
    #[strum(serialize = "overlay_qsv")]
    OverlayQsv,
    #[strum(serialize = "overlay_vaapi")]
    OverlayVaapi,
    #[strum(serialize = "overlay_videotoolbox")]
    OverlayVideoToolbox,
    #[strum(serialize = "pad_amf")]
    PadAmf,
    #[strum(serialize = "pad_cuda")]
    PadCuda,
    #[strum(serialize = "pad_opencl")]
    PadOpencl,
    #[strum(serialize = "pad_vaapi")]
    PadVaapi,
    #[strum(serialize = "pad_videotoolbox")]
    PadVideoToolbox,
    #[strum(serialize = "scale_cuda")]
    ScaleCuda,
    #[strum(serialize = "scale_rkrga")]
    ScaleRkrga,
    #[strum(serialize = "scale_vaapi")]
    ScaleVaapi,
    #[strum(serialize = "scale_vt")]
    ScaleVt,
    #[strum(serialize = "scale_vulkan")]
    ScaleVulkan,
    #[strum(serialize = "subtitles")]
    Subtitles,
    #[strum(serialize = "tonemap")]
    Tonemap,
    #[strum(serialize = "tonemap_opencl")]
    TonemapOpencl,
    #[strum(serialize = "tonemap_vaapi")]
    TonemapVaapi,
    #[strum(serialize = "transpose_cuda")]
    TransposeCuda,
    #[strum(serialize = "transpose_vaapi")]
    TransposeVaapi,
    #[strum(serialize = "transpose_vt")]
    TransposeVt,
    #[strum(serialize = "vpp_amf")]
    VppAmf,
    #[strum(serialize = "vpp_qsv")]
    VppQsv,
    #[strum(serialize = "w3fdif")]
    W3fdif,
    #[strum(serialize = "yadif")]
    Yadif,
    #[strum(serialize = "yadif_cuda")]
    YadifCuda,
    #[strum(serialize = "yadif_videotoolbox")]
    YadifVideoToolbox,
    #[strum(serialize = "zscale")]
    Zscale,
}

#[derive(Display, EnumIter, IntoStaticStr, Debug, PartialEq)]
pub enum KnownDecoders {
    #[strum(serialize = "av1")]
    Av1,
    #[strum(serialize = "av1_amf")]
    Av1Amf,
    #[strum(serialize = "h264")]
    H264,
    #[strum(serialize = "h264_amf")]
    H264Amf,
    #[strum(serialize = "hevc")]
    Hevc,
    #[strum(serialize = "hevc_amf")]
    HevcAmf,
    #[strum(serialize = "libaom-av1")]
    LibaomAv1,
    #[strum(serialize = "libdav1d")]
    Libdav1d,
    #[strum(serialize = "mpeg2video")]
    Mpeg2Video,
    #[strum(serialize = "vc1")]
    Vc1,
    #[strum(serialize = "vp8")]
    Vp8,
    #[strum(serialize = "vp9")]
    Vp9,
    #[strum(serialize = "vp9_amf")]
    Vp9Amf,
}

#[derive(Display, EnumIter, IntoStaticStr, Debug, PartialEq)]
pub enum KnownEncoder {
    #[strum(serialize = "aac")]
    Aac,
    #[strum(serialize = "ac3")]
    Ac3,
    #[strum(serialize = "h264_amf")]
    H264Amf,
    #[strum(serialize = "h264_nvenc")]
    H264Nvenc,
    #[strum(serialize = "h264_qsv")]
    H264Qsv,
    #[strum(serialize = "h264_rkmpp")]
    H264Rkmpp,
    #[strum(serialize = "h264_vaapi")]
    H264Vaapi,
    #[strum(serialize = "h264_videotoolbox")]
    H264VideoToolbox,
    #[strum(serialize = "h264_vulkan")]
    H264Vulkan,
    #[strum(serialize = "hevc_amf")]
    HevcAmf,
    #[strum(serialize = "hevc_nvenc")]
    HevcNvenc,
    #[strum(serialize = "hevc_qsv")]
    HevcQsv,
    #[strum(serialize = "hevc_rkmpp")]
    HevcRkmpp,
    #[strum(serialize = "hevc_vaapi")]
    HevcVaapi,
    #[strum(serialize = "hevc_videotoolbox")]
    HevcVideoToolbox,
    #[strum(serialize = "hevc_vulkan")]
    HevcVulkan,
    #[strum(serialize = "libx264")]
    Libx264,
    #[strum(serialize = "libx265")]
    Libx265,
    #[strum(serialize = "mpeg2_qsv")]
    Mpeg2Qsv,
    #[strum(serialize = "mpeg2_vaapi")]
    Mpeg2Vaapi,
    #[strum(serialize = "mpeg2video")]
    Mpeg2Video,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FfmpegBehaviorProfile {
    #[default]
    Conservative,
    Partial,
    Full,
}

impl FfmpegBehaviorProfile {
    pub fn from_capabilities(capabilities: &FfmpegCapabilities) -> Self {
        if *capabilities == FfmpegCapabilities::all() {
            Self::Full
        } else if *capabilities == FfmpegCapabilities::conservative() {
            Self::Conservative
        } else {
            Self::Partial
        }
    }
}

/// Runtime capabilities that feature listings alone cannot prove.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FfmpegCapabilities {
    pub paced_input_handles_sparse_subtitles: bool,
    pub shortest_schedules_separate_inputs: bool,
    pub qsv_decode_reliable: bool,
    pub qsv_fixed_pool_d3d11_reliable: bool,
    pub vaapi_hevc_surface_alignment: bool,
    pub vaapi_libplacebo_tonemap_safe: bool,
    pub skipped_picture_captions_reliable: bool,
    pub videotoolbox_caption_sei_reliable: bool,
    pub videotoolbox_hw_decode_fallback_reliable: bool,
    pub amf_decode_reliable: bool,
    pub amf_vpp_reliable: bool,
    pub amf_hevc_metadata_reliable: bool,
    pub cuda_pad_extended_formats: bool,
    pub hw_overlay_honors_visible_size: bool,
    pub vulkan_temporal_filter_lock_safe: bool,
    pub scale_vulkan_honors_frame_size: bool,
    pub rkmpp_forced_idr_exact: bool,
    pub rkmpp_nv15_swscale_safe: bool,
    pub shortest_video_early_release: bool,
}

impl FfmpegCapabilities {
    pub const ALL_NAMES: &[&str] = &[
        "paced_input_handles_sparse_subtitles",
        "shortest_schedules_separate_inputs",
        "qsv_decode_reliable",
        "qsv_fixed_pool_d3d11_reliable",
        "vaapi_hevc_surface_alignment",
        "vaapi_libplacebo_tonemap_safe",
        "skipped_picture_captions_reliable",
        "videotoolbox_caption_sei_reliable",
        "videotoolbox_hw_decode_fallback_reliable",
        "amf_decode_reliable",
        "amf_vpp_reliable",
        "amf_hevc_metadata_reliable",
        "cuda_pad_extended_formats",
        "hw_overlay_honors_visible_size",
        "vulkan_temporal_filter_lock_safe",
        "scale_vulkan_honors_frame_size",
        "rkmpp_forced_idr_exact",
        "rkmpp_nv15_swscale_safe",
        "shortest_video_early_release",
    ];

    pub const fn conservative() -> Self {
        Self {
            paced_input_handles_sparse_subtitles: false,
            shortest_schedules_separate_inputs: false,
            qsv_decode_reliable: false,
            qsv_fixed_pool_d3d11_reliable: false,
            vaapi_hevc_surface_alignment: false,
            vaapi_libplacebo_tonemap_safe: false,
            skipped_picture_captions_reliable: false,
            videotoolbox_caption_sei_reliable: false,
            videotoolbox_hw_decode_fallback_reliable: false,
            amf_decode_reliable: false,
            amf_vpp_reliable: false,
            amf_hevc_metadata_reliable: false,
            cuda_pad_extended_formats: false,
            hw_overlay_honors_visible_size: false,
            vulkan_temporal_filter_lock_safe: false,
            scale_vulkan_honors_frame_size: false,
            rkmpp_forced_idr_exact: false,
            rkmpp_nv15_swscale_safe: false,
            shortest_video_early_release: false,
        }
    }

    pub const fn all() -> Self {
        Self {
            paced_input_handles_sparse_subtitles: true,
            shortest_schedules_separate_inputs: true,
            qsv_decode_reliable: true,
            qsv_fixed_pool_d3d11_reliable: true,
            vaapi_hevc_surface_alignment: true,
            vaapi_libplacebo_tonemap_safe: true,
            skipped_picture_captions_reliable: true,
            videotoolbox_caption_sei_reliable: true,
            videotoolbox_hw_decode_fallback_reliable: true,
            amf_decode_reliable: true,
            amf_vpp_reliable: true,
            amf_hevc_metadata_reliable: true,
            cuda_pad_extended_formats: true,
            hw_overlay_honors_visible_size: true,
            vulkan_temporal_filter_lock_safe: true,
            scale_vulkan_honors_frame_size: true,
            rkmpp_forced_idr_exact: true,
            rkmpp_nv15_swscale_safe: true,
            shortest_video_early_release: true,
        }
    }

    pub const fn etv_9_1_2() -> Self {
        Self {
            paced_input_handles_sparse_subtitles: true,
            shortest_schedules_separate_inputs: true,
            qsv_decode_reliable: true,
            qsv_fixed_pool_d3d11_reliable: true,
            vaapi_hevc_surface_alignment: true,
            vaapi_libplacebo_tonemap_safe: true,
            skipped_picture_captions_reliable: true,
            videotoolbox_caption_sei_reliable: true,
            videotoolbox_hw_decode_fallback_reliable: true,
            amf_decode_reliable: true,
            amf_vpp_reliable: true,
            amf_hevc_metadata_reliable: true,
            cuda_pad_extended_formats: true,
            hw_overlay_honors_visible_size: true,
            vulkan_temporal_filter_lock_safe: true,
            scale_vulkan_honors_frame_size: true,
            rkmpp_forced_idr_exact: true,
            rkmpp_nv15_swscale_safe: true,
            shortest_video_early_release: false,
        }
    }

    pub fn set_by_name(&mut self, name: &str) -> bool {
        match name {
            "paced_input_handles_sparse_subtitles" => {
                self.paced_input_handles_sparse_subtitles = true;
            }
            "shortest_schedules_separate_inputs" => {
                self.shortest_schedules_separate_inputs = true;
            }
            "qsv_decode_reliable" => self.qsv_decode_reliable = true,
            "qsv_fixed_pool_d3d11_reliable" => self.qsv_fixed_pool_d3d11_reliable = true,
            "vaapi_hevc_surface_alignment" => self.vaapi_hevc_surface_alignment = true,
            "vaapi_libplacebo_tonemap_safe" => self.vaapi_libplacebo_tonemap_safe = true,
            "skipped_picture_captions_reliable" => {
                self.skipped_picture_captions_reliable = true;
            }
            "videotoolbox_caption_sei_reliable" => {
                self.videotoolbox_caption_sei_reliable = true;
            }
            "videotoolbox_hw_decode_fallback_reliable" => {
                self.videotoolbox_hw_decode_fallback_reliable = true;
            }
            "amf_decode_reliable" => self.amf_decode_reliable = true,
            "amf_vpp_reliable" => self.amf_vpp_reliable = true,
            "amf_hevc_metadata_reliable" => self.amf_hevc_metadata_reliable = true,
            "cuda_pad_extended_formats" => self.cuda_pad_extended_formats = true,
            "hw_overlay_honors_visible_size" => self.hw_overlay_honors_visible_size = true,
            "vulkan_temporal_filter_lock_safe" => self.vulkan_temporal_filter_lock_safe = true,
            "scale_vulkan_honors_frame_size" => self.scale_vulkan_honors_frame_size = true,
            "rkmpp_forced_idr_exact" => self.rkmpp_forced_idr_exact = true,
            "rkmpp_nv15_swscale_safe" => self.rkmpp_nv15_swscale_safe = true,
            "shortest_video_early_release" => self.shortest_video_early_release = true,
            _ => return false,
        }
        true
    }

    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> (Self, Vec<&'a str>) {
        let mut caps = Self::conservative();
        let mut unknown = Vec::new();
        for name in names {
            if !caps.set_by_name(name) {
                unknown.push(name);
            }
        }
        (caps, unknown)
    }

    pub fn resolve(reported: Option<Self>, version: Option<&str>) -> Self {
        if let Some(caps) = reported {
            return caps;
        }
        if version.is_some_and(|v| LEGACY_9_1_2_VERSION_TOKENS.contains(&v)) {
            return Self::etv_9_1_2();
        }
        Self::conservative()
    }

    pub fn compatibility_limitations(&self, hw: &AvailableHardware) -> Vec<String> {
        let mut keys: Vec<&'static str> = Vec::new();

        if !self.paced_input_handles_sparse_subtitles {
            keys.push("bitmap_subtitles_reopen_input");
        }
        if hw.qsv {
            if !self.qsv_decode_reliable {
                keys.push("qsv_software_decode");
                if hw.qsv_mpeg2_decode {
                    keys.push("qsv_mpeg2_software_transcode");
                }
            }
            if hw.qsv_fixed_pool
                && ((cfg!(target_os = "windows") && !self.qsv_fixed_pool_d3d11_reliable)
                    || !self.shortest_schedules_separate_inputs
                    || !self.shortest_video_early_release)
            {
                keys.push("qsv_fixed_pool_software_transcode");
            }
            if !self.skipped_picture_captions_reliable {
                keys.push("qsv_captioned_h264_software_encode");
            }
        }
        if hw.vaapi {
            if !self.vaapi_libplacebo_tonemap_safe {
                keys.push("vaapi_libplacebo_tonemap_disabled");
            }
            if hw.vaapi_radeonsi && !self.vaapi_hevc_surface_alignment {
                keys.push("vaapi_radeonsi_software_hevc_encode");
            }
            if !self.skipped_picture_captions_reliable {
                keys.push("vaapi_captioned_h264_software_encode");
            }
        }
        if hw.cuda {
            if !self.hw_overlay_honors_visible_size {
                keys.push("cuda_software_overlay");
            }
            if !self.cuda_pad_extended_formats {
                keys.push("cuda_limited_pad_formats");
            }
        }
        if hw.amf {
            if !self.amf_decode_reliable {
                keys.push("amf_software_decode");
            }
            if !self.amf_vpp_reliable {
                keys.push("amf_software_processing");
            }
            if !self.amf_hevc_metadata_reliable {
                keys.push("amf_hevc_metadata_software_encode");
            }
        }
        if hw.videotoolbox {
            if !self.videotoolbox_caption_sei_reliable {
                keys.push("videotoolbox_captioned_software_encode");
            }
            if cfg!(target_arch = "x86_64") && !self.videotoolbox_hw_decode_fallback_reliable {
                keys.push("videotoolbox_x86_high_ref_h264_software_decode");
            }
        }
        if hw.vulkan {
            if hw.vulkan_coincide && !self.vulkan_temporal_filter_lock_safe {
                keys.push("vulkan_coincide_software_deinterlace");
            }
            if !self.scale_vulkan_honors_frame_size {
                keys.push("vulkan_scale_fallback_disabled");
            }
        }
        if hw.rkmpp {
            if !self.rkmpp_forced_idr_exact {
                keys.push("rkmpp_low_delay_forced_idr");
            }
            if !self.rkmpp_nv15_swscale_safe {
                keys.push("rkmpp_10bit_software_decode");
            }
        }

        keys.sort_unstable();
        keys.dedup();
        keys.into_iter().map(String::from).collect()
    }
}

/// Scopes `describe --probe` limitations to accels on the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AvailableHardware {
    pub amf: bool,
    pub cuda: bool,
    pub qsv: bool,
    pub qsv_fixed_pool: bool,
    pub qsv_mpeg2_decode: bool,
    pub rkmpp: bool,
    pub vaapi: bool,
    pub vaapi_radeonsi: bool,
    pub videotoolbox: bool,
    pub vulkan: bool,
    pub vulkan_coincide: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FfmpegInfo {
    pub(crate) version: Option<String>,
    pub(crate) behavior_profile: FfmpegBehaviorProfile,
    pub(crate) capabilities: FfmpegCapabilities,
    pub(crate) hwaccels: HashSet<String>,
    pub(crate) decoders: HashSet<String>,
    pub(crate) encoders: HashSet<String>,
    pub(crate) video_filters: HashSet<String>,
    pub(crate) preferred_filters: HashMap<String, usize>,
    pub(crate) video_filter_options: HashMap<String, HashSet<String>>,
}

impl FfmpegInfo {
    pub async fn load(
        path: &Path,
        disabled_filters: &[String],
        preferred_filters: &[String],
        accel: Option<&KnownHardwareAccel>,
    ) -> Result<FfmpegInfo, FFPipelineError> {
        Self::load_with_option_probes(
            path,
            disabled_filters,
            preferred_filters,
            option_probed_filters_for(accel),
        )
        .await
    }

    pub async fn load_all_filter_options(
        path: &Path,
        disabled_filters: &[String],
        preferred_filters: &[String],
    ) -> Result<FfmpegInfo, FFPipelineError> {
        Self::load_with_option_probes(
            path,
            disabled_filters,
            preferred_filters,
            OPTION_PROBED_FILTERS,
        )
        .await
    }

    /// For tests without a real ffmpeg binary.
    pub fn software_defaults() -> Self {
        Self {
            decoders: [
                KnownDecoders::Av1,
                KnownDecoders::H264,
                KnownDecoders::Hevc,
                KnownDecoders::Libdav1d,
                KnownDecoders::Mpeg2Video,
                KnownDecoders::Vc1,
                KnownDecoders::Vp8,
                KnownDecoders::Vp9,
            ]
            .iter()
            .map(ToString::to_string)
            .collect(),
            encoders: [
                KnownEncoder::Aac,
                KnownEncoder::Ac3,
                KnownEncoder::Libx264,
                KnownEncoder::Libx265,
                KnownEncoder::Mpeg2Video,
            ]
            .iter()
            .map(ToString::to_string)
            .collect(),
            video_filters: [
                KnownVideoFilter::Bwdif,
                KnownVideoFilter::Subtitles,
                KnownVideoFilter::Tonemap,
                KnownVideoFilter::W3fdif,
                KnownVideoFilter::Yadif,
                KnownVideoFilter::Zscale,
            ]
            .iter()
            .map(ToString::to_string)
            .collect(),
            ..Default::default()
        }
    }

    async fn load_with_option_probes(
        path: &Path,
        disabled_filters: &[String],
        preferred_filters: &[String],
        option_probed_filters: &[KnownVideoFilter],
    ) -> Result<FfmpegInfo, FFPipelineError> {
        let (version, reported_capabilities, hwaccels, decoders, encoders, video_filters) = tokio::try_join!(
            Self::load_version(path),
            Self::load_etv_capabilities(path),
            Self::load_hw_accels(path),
            Self::load_decoders(path),
            Self::load_encoders(path),
            Self::load_video_filters(path, disabled_filters),
        )?;
        let capabilities = FfmpegCapabilities::resolve(reported_capabilities, version.as_deref());
        let behavior_profile = FfmpegBehaviorProfile::from_capabilities(&capabilities);

        // filter preferred by known video filters
        let mut preferred: HashMap<String, usize> = HashMap::new();
        for (idx, filter) in preferred_filters.iter().enumerate() {
            if video_filters.contains(filter) {
                preferred.insert(filter.clone(), idx);
            }
        }

        let mut video_filter_options: HashMap<String, HashSet<String>> = HashMap::new();
        for filter in option_probed_filters {
            let name = filter.to_string();
            if video_filters.contains(&name) {
                let options = Self::load_video_filter_options(path, &name).await?;
                video_filter_options.insert(name, options);
            }
        }

        Ok(FfmpegInfo {
            version,
            behavior_profile,
            capabilities,
            hwaccels,
            decoders,
            encoders,
            video_filters,
            preferred_filters: preferred,
            video_filter_options,
        })
    }

    pub fn pinned() -> &'static FfmpegPin {
        &FFMPEG_PIN
    }

    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn behavior_profile(&self) -> FfmpegBehaviorProfile {
        self.behavior_profile
    }

    pub fn capabilities(&self) -> &FfmpegCapabilities {
        &self.capabilities
    }

    pub fn compatibility_limitations(&self, hw: &AvailableHardware) -> Vec<String> {
        self.capabilities.compatibility_limitations(hw)
    }

    pub fn conservative_warning(&self) -> Option<String> {
        let pin = Self::pinned();
        let detected = self.version.as_deref().unwrap_or("(unknown version)");
        match self.behavior_profile {
            FfmpegBehaviorProfile::Full => None,
            FfmpegBehaviorProfile::Partial => Some(format!(
                "FFmpeg {detected} does not report all behavior capabilities expected by this Next \
                 release (recommended: ErsatzTV-ffmpeg {}), so some compatibility fallbacks are \
                 active. {}",
                pin.tag, pin.url
            )),
            FfmpegBehaviorProfile::Conservative => Some(format!(
                "FFmpeg {detected} does not report ErsatzTV behavior capabilities (recommended: \
                 ErsatzTV-ffmpeg {}), so conservative compatibility settings are active and some \
                 hardware acceleration paths may be unavailable. {}",
                pin.tag, pin.url
            )),
        }
    }

    pub fn with_capabilities(mut self, capabilities: FfmpegCapabilities) -> Self {
        self.behavior_profile = FfmpegBehaviorProfile::from_capabilities(&capabilities);
        self.capabilities = capabilities;
        self
    }

    pub fn with_encoder(mut self, encoder: impl Into<String>) -> Self {
        self.encoders.insert(encoder.into());
        self
    }

    pub fn hw_accels(&self) -> Vec<String> {
        let mut hwaccels: Vec<String> = self.hwaccels.iter().cloned().collect();
        hwaccels.sort();
        hwaccels
    }

    pub fn has_hw_accel(&self, hw_accel: &KnownHardwareAccel) -> bool {
        let accel_string = hw_accel.to_string();
        self.hwaccels.iter().any(|f| f == &accel_string)
    }

    pub fn has_decoder(&self, decoder: &str) -> bool {
        self.decoders.contains(decoder)
    }

    pub fn has_encoder(&self, encoder: &str) -> bool {
        self.encoders.contains(encoder)
    }

    pub(crate) fn missing_software_video_decoder(&self, codec: &str) -> Option<String> {
        match codec {
            // native `av1` decodes only via hwaccel (av1dec.c returns ENOSYS in software)
            "av1" if !(self.has_decoder("libdav1d") || self.has_decoder("libaom-av1")) => Some(
                String::from("software AV1 video decoder ('libdav1d' or 'libaom-av1')"),
            ),
            "h264" | "hevc" | "mpeg2video" | "vc1" | "vp8" | "vp9" if !self.has_decoder(codec) => {
                Some(format!("video decoder '{codec}'"))
            }
            _ => None,
        }
    }

    pub fn has_video_filter(&self, filter: &KnownVideoFilter) -> bool {
        self.video_filters.contains(&filter.to_string())
    }

    /// always false for filters not in [`OPTION_PROBED_FILTERS`]
    pub fn has_video_filter_option(&self, filter: &KnownVideoFilter, option: &str) -> bool {
        self.video_filter_options
            .get(&filter.to_string())
            .is_some_and(|options| options.contains(option))
    }

    /// libplacebo < 5.278 can't import ffmpeg's Vulkan device; shader_cache needs 6.351+
    pub fn libplacebo_imports_vulkan(&self) -> bool {
        self.has_video_filter_option(&KnownVideoFilter::LibPlacebo, "shader_cache")
    }

    /// Patched overlay_cuda (jf 0031) accepts yuva420p on nv12/p010 mains and exposes alpha_format.
    pub fn overlay_cuda_supports_nv12_and_p010(&self) -> bool {
        self.has_video_filter_option(&KnownVideoFilter::OverlayCuda, "alpha_format")
    }

    /// Patched scale_vt (jf 0043) exposes a format option supporting nv12 and p010.
    pub fn scale_vt_supports_format(&self) -> bool {
        self.has_video_filter_option(&KnownVideoFilter::ScaleVt, "format")
    }

    /// Returns the "best" known filter from the inputted set. "Best" in this case is defined
    /// as 1. is a filter that the queried ffmpeg contains and 2. has the lowest preference index
    /// (i.e. index-0 in the preference list has higher priority than index-1)
    /// NOTE: If NONE of the inputted filters exist in the preference list, the _first_ entry
    /// in the inputted list will be returned.
    pub fn find_best_fit<'a>(
        &self,
        filter_options: &'a [KnownVideoFilter],
    ) -> Option<&'a KnownVideoFilter> {
        filter_options
            .iter()
            .filter(|f| self.has_video_filter(f))
            .min_by_key(|f| self.preference_position(f))
    }

    pub fn escape_filter_value(value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 8);
        for ch in value.chars() {
            match ch {
                // filtergraph delimeters get one backslash
                '[' | ']' | ',' | ';' => {
                    out.push('\\');
                    out.push(ch);
                }
                // colon only needs two backslashes
                ':' => {
                    out.push_str("\\\\");
                    out.push(ch);
                }
                // apostrophe needs three backslashes
                '\'' => {
                    out.push_str("\\\\\\");
                    out.push(ch);
                }
                // literal backslash needs to be four
                '\\' => out.push_str("\\\\\\\\"),
                _ => out.push(ch),
            }
        }

        out
    }

    pub fn escape_path(path: &str) -> String {
        #[cfg(target_os = "windows")]
        let path = &path.replace('\\', "/");

        Self::escape_filter_value(path)
    }

    /// Returns the preference index for the video filter. If the filter is not known, or does not
    /// exist in the preference list, returns `usize::MAX`.
    fn preference_position(&self, filter: &KnownVideoFilter) -> usize {
        let filter_string = filter.to_string();
        self.preferred_filters
            .get(&filter_string)
            .copied()
            .unwrap_or(usize::MAX)
    }

    async fn run_probe(path: &Path, args: &[&str], label: &str) -> Result<String, FFPipelineError> {
        let output =
            tokio::time::timeout(PROBE_TIMEOUT, process::command(path).args(args).output())
                .await
                .map_err(|_| {
                    FFPipelineError::FfmpegCapabilitiesError(format!("{label}: timed out"))
                })?
                .map_err(|err| {
                    FFPipelineError::FfmpegCapabilitiesError(format!("{label}: {err}"))
                })?;

        if !output.status.success() {
            return Err(FFPipelineError::FfmpegCapabilitiesError(format!(
                "{label}: exited with {}",
                output.status
            )));
        }

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn load_version(path: &Path) -> Result<Option<String>, FFPipelineError> {
        let stdout = Self::run_probe(path, &["-version"], "version").await?;
        Ok(Self::parse_version(&stdout))
    }

    /// Non-zero exit means the flag is unsupported (stock, 9.1-2), not a load failure.
    async fn load_etv_capabilities(
        path: &Path,
    ) -> Result<Option<FfmpegCapabilities>, FFPipelineError> {
        let output = tokio::time::timeout(
            PROBE_TIMEOUT,
            process::command(path)
                .args(["-hide_banner", "-etv_capabilities"])
                .output(),
        )
        .await
        .map_err(|_| {
            FFPipelineError::FfmpegCapabilitiesError(String::from("etv_capabilities: timed out"))
        })?
        .map_err(|err| {
            FFPipelineError::FfmpegCapabilitiesError(format!("etv_capabilities: {err}"))
        })?;

        if !output.status.success() {
            return Ok(None);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(Self::parse_etv_capabilities(&stdout))
    }

    fn parse_etv_capabilities(stdout: &str) -> Option<FfmpegCapabilities> {
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return None;
        }
        let report: EtvCapabilitiesReport = match serde_json::from_str(trimmed) {
            Ok(report) => report,
            Err(err) => {
                log::warn!("ignoring malformed -etv_capabilities output: {err}");
                return None;
            }
        };
        if report.schema_version != ETV_CAPABILITIES_SCHEMA_VERSION {
            log::warn!(
                "ignoring unsupported -etv_capabilities schema_version {}",
                report.schema_version
            );
            return None;
        }
        let (caps, _unknown) =
            FfmpegCapabilities::from_names(report.capabilities.iter().map(String::as_str));
        Some(caps)
    }

    fn parse_version(banner: &str) -> Option<String> {
        banner
            .lines()
            .next()?
            .strip_prefix("ffmpeg version ")?
            .split_whitespace()
            .next()
            .filter(|token| !token.is_empty())
            .map(String::from)
    }

    async fn load_hw_accels(path: &Path) -> Result<HashSet<String>, FFPipelineError> {
        let stdout = Self::run_probe(path, &["-hide_banner", "-hwaccels"], "hwaccels").await?;

        let mut accels: HashSet<String> = HashSet::new();

        for line in stdout.lines() {
            let trimmed = line.trim();

            if trimmed.contains(":") || trimmed.is_empty() {
                continue;
            }

            if KNOWN_ACCELS.contains(&trimmed) {
                accels.insert(trimmed.to_owned());
            }
        }

        Ok(accels)
    }

    async fn load_decoders(path: &Path) -> Result<HashSet<String>, FFPipelineError> {
        let stdout = Self::run_probe(path, &["-hide_banner", "-decoders"], "decoders").await?;
        Ok(Self::parse_decoders(&stdout))
    }

    /// Entries look like ` V....D h264_amf   H264 AMD AMF video decoder`. The legend
    /// above the `------` line has the same shape (` V..... = Video`), so it is skipped.
    fn parse_decoders(listing: &str) -> HashSet<String> {
        listing
            .lines()
            .skip_while(|line| !line.trim_start().starts_with("------"))
            .skip(1)
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let flags = parts.next()?;
                let name = parts.next()?;
                (flags.starts_with('V') && KNOWN_DECODERS.contains(&name)).then(|| name.to_owned())
            })
            .collect()
    }

    async fn load_encoders(path: &Path) -> Result<HashSet<String>, FFPipelineError> {
        let stdout = Self::run_probe(path, &["-hide_banner", "-encoders"], "encoders").await?;
        Ok(Self::parse_encoders(&stdout))
    }

    /// Entries look like ` V....D libx264 ...` or ` A....D aac ...`.
    fn parse_encoders(listing: &str) -> HashSet<String> {
        listing
            .lines()
            .skip_while(|line| !line.trim_start().starts_with("------"))
            .skip(1)
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let flags = parts.next()?;
                let name = parts.next()?;
                ((flags.starts_with('V') || flags.starts_with('A'))
                    && KNOWN_ENCODERS.contains(&name))
                .then(|| name.to_owned())
            })
            .collect()
    }

    async fn load_video_filter_options(
        path: &Path,
        filter: &str,
    ) -> Result<HashSet<String>, FFPipelineError> {
        let filter_arg = format!("filter={filter}");
        let label = format!("filter options: {filter}");
        let stdout = Self::run_probe(path, &["-hide_banner", "-h", &filter_arg], &label).await?;
        Ok(Self::parse_filter_options(&stdout))
    }

    /// only option lines have a `<type>` in the second column; header lines and
    /// enum constant lines (`bob  1  ..FV`) do not
    fn parse_filter_options(help_text: &str) -> HashSet<String> {
        let mut options = HashSet::new();

        for line in help_text.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(name), Some(kind)) = (parts.next(), parts.next())
                && kind.starts_with('<')
            {
                options.insert(name.to_owned());
            }
        }

        options
    }

    async fn load_video_filters(
        path: &Path,
        disabled_filters: &[String],
    ) -> Result<HashSet<String>, FFPipelineError> {
        let stdout = Self::run_probe(path, &["-hide_banner", "-filters"], "filters").await?;

        let mut filters: HashSet<String> = HashSet::new();

        for line in stdout.lines() {
            //  .. scale_cuda        V->V       GPU accelerated video resizer
            if let Some(filter) = line.split_whitespace().nth(1)
                && KNOWN_FILTERS.contains(&filter)
                && !disabled_filters.iter().any(|f| f == filter)
            {
                filters.insert(filter.to_owned());
            }
        }

        Ok(filters)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_best_fit_no_preference_select_first() {
        let mut video_filters = HashSet::new();
        video_filters.extend(
            [
                KnownVideoFilter::TonemapOpencl,
                KnownVideoFilter::TonemapVaapi,
            ]
            .iter()
            .map(ToString::to_string),
        );

        let info: FfmpegInfo = FfmpegInfo {
            video_filters,
            ..Default::default()
        };

        let best_fit = info.find_best_fit(
            [
                KnownVideoFilter::TonemapOpencl,
                KnownVideoFilter::TonemapVaapi,
            ]
            .as_ref(),
        );

        assert!(info.has_video_filter(&KnownVideoFilter::TonemapOpencl));
        assert_eq!(best_fit, Some(&KnownVideoFilter::TonemapOpencl));
    }

    #[test]
    fn test_best_fit_preference_select_by_preference() {
        let mut video_filters = HashSet::new();
        video_filters.extend(
            [
                KnownVideoFilter::TonemapOpencl,
                KnownVideoFilter::TonemapVaapi,
            ]
            .iter()
            .map(ToString::to_string),
        );

        let mut preferred_filters = HashMap::new();
        preferred_filters.insert(KnownVideoFilter::TonemapOpencl.to_string(), 1);
        preferred_filters.insert(KnownVideoFilter::TonemapVaapi.to_string(), 0);

        let info = FfmpegInfo {
            video_filters,
            preferred_filters,
            ..Default::default()
        };

        let best_fit = info.find_best_fit(
            [
                KnownVideoFilter::TonemapOpencl,
                KnownVideoFilter::TonemapVaapi,
            ]
            .as_ref(),
        );

        assert_eq!(best_fit, Some(&KnownVideoFilter::TonemapVaapi));
    }

    #[test]
    fn test_parse_filter_options() {
        let help_text = r"Filter vpp_qsv
  Description: Quick Sync Video VPP.
  Inputs:
       #0: default (video)
  Outputs:
       #0: default (video)
vpp_qsv AVOptions:
   deinterlace       <int>        ..FV....... deinterlace mode: 0=off, 1=bob, 2=advanced (from 0 to 2) (default 0)
   denoise           <int>        ..FV....... denoise level [0, 100] (from 0 to 100) (default 0)
   pad_w             <int>        ..FV....... set the padded output width (0 = no padding) (from 0 to 32767) (default 0)
   pad_h             <int>        ..FV....... set the padded output height (0 = no padding) (from 0 to 32767) (default 0)
   pad_color         <color>      ..FV....... set the colour of the padded area (default 'black')
";
        let options = FfmpegInfo::parse_filter_options(help_text);

        assert!(options.contains("deinterlace"));
        assert!(options.contains("pad_w"));
        assert!(options.contains("pad_color"));
        assert!(!options.contains("#0:"));
        assert!(!options.contains("Description:"));
    }

    #[test]
    fn test_has_video_filter_option() {
        let mut video_filters = HashSet::new();
        video_filters.insert(KnownVideoFilter::VppQsv.to_string());

        let mut video_filter_options = HashMap::new();
        video_filter_options.insert(
            KnownVideoFilter::VppQsv.to_string(),
            HashSet::from([String::from("pad_w"), String::from("pad_h")]),
        );

        let info = FfmpegInfo {
            video_filters,
            video_filter_options,
            ..Default::default()
        };

        assert!(info.has_video_filter_option(&KnownVideoFilter::VppQsv, "pad_w"));
        assert!(!info.has_video_filter_option(&KnownVideoFilter::VppQsv, "does_not_exist"));
        assert!(!info.has_video_filter_option(&KnownVideoFilter::PadVaapi, "pad_w"));
    }

    #[test]
    fn parse_decoders_skips_legend_and_non_video_entries() {
        let listing = "Decoders:\n V..... = Video\n A..... = Audio\n ------\n \
                       V....D h264                 H.264\n \
                       V..... h264_amf             H264 AMD AMF video decoder (codec h264)\n \
                       V....D av1                  Alliance for Open Media AV1\n \
                       V..... libdav1d             dav1d AV1 decoder by VideoLAN (codec av1)\n \
                       V....D libaom-av1           libaom AV1 (codec av1)\n \
                       V..... mpeg2_amf            MPEG2VIDEO AMD AMF video decoder (codec mpeg2video)\n \
                       A....D aac                  AAC (Advanced Audio Coding)\n \
                       S..... dvdsub               DVD subtitles\n";
        let decoders = FfmpegInfo::parse_decoders(listing);
        assert!(decoders.contains("h264_amf"));
        assert!(decoders.contains("av1"));
        assert!(decoders.contains("libdav1d"));
        assert!(decoders.contains("libaom-av1"));
        assert!(!decoders.contains("mpeg2_amf"));
        assert!(!decoders.contains("aac"));
        assert!(!decoders.contains("dvdsub"));
        assert!(!decoders.contains("Video"));

        let info = FfmpegInfo {
            decoders,
            ..Default::default()
        };
        assert!(info.has_decoder("h264_amf"));
        assert!(info.has_decoder("av1"));
        assert!(info.has_decoder("libdav1d"));
        assert!(info.has_decoder("libaom-av1"));
        assert!(!info.has_decoder("mpeg2_amf"));
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn test_windows_escape_path() {
        let input = r"C:\Movies\foo[1].srt";
        let result = FfmpegInfo::escape_path(input);
        assert_eq!(result, r"C\\:/Movies/foo\[1\].srt");
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn test_linux_escape_path() {
        let input = r"/movies/Big Buck Bunny [2008]/Big Buck Bunny [2008].en.srt";
        let result = FfmpegInfo::escape_path(input);
        assert_eq!(
            result,
            r"/movies/Big Buck Bunny \[2008\]/Big Buck Bunny \[2008\].en.srt"
        );
    }

    #[test]
    fn option_probed_filters_are_scoped_to_accel() {
        assert!(option_probed_filters_for(None).is_empty());
        assert_eq!(
            option_probed_filters_for(Some(&KnownHardwareAccel::Cuda)),
            &[KnownVideoFilter::LibPlacebo, KnownVideoFilter::OverlayCuda]
        );
        assert_eq!(
            option_probed_filters_for(Some(&KnownHardwareAccel::VideoToolbox)),
            &[KnownVideoFilter::ScaleVt]
        );
        assert_eq!(
            option_probed_filters_for(Some(&KnownHardwareAccel::Qsv)),
            &[KnownVideoFilter::VppQsv]
        );
        assert_eq!(
            option_probed_filters_for(Some(&KnownHardwareAccel::Amf)),
            &[KnownVideoFilter::VppAmf]
        );
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn test_linux_escape_path_apostrophe() {
        let input = r"/media/World's [2019]/ep's.mkv";
        let result = FfmpegInfo::escape_path(input);
        assert_eq!(result, r"/media/World\\\'s \[2019\]/ep\\\'s.mkv");
    }

    #[test]
    fn parse_version_handles_pinned_stock_and_malformed_banners() {
        assert_eq!(
            FfmpegInfo::parse_version(
                "ffmpeg version n9.1-etv.2 Copyright (c) 2000-2026 the FFmpeg developers\n"
            )
            .as_deref(),
            Some("n9.1-etv.2")
        );
        assert_eq!(
            FfmpegInfo::parse_version("ffmpeg version 9.1-etv.2 Copyright (c) 2000-2026\n")
                .as_deref(),
            Some("9.1-etv.2")
        );
        assert_eq!(
            FfmpegInfo::parse_version("ffmpeg version n9.1 Copyright (c) 2000-2026\n").as_deref(),
            Some("n9.1")
        );
        assert_eq!(FfmpegInfo::parse_version(""), None);
        assert_eq!(FfmpegInfo::parse_version("not ffmpeg output\n"), None);
        assert_eq!(FfmpegInfo::parse_version("ffmpeg version \n"), None);
    }

    #[test]
    fn capability_resolution_uses_report_then_9_1_2_bridge_then_conservative() {
        let (from_all_names, unknown) =
            FfmpegCapabilities::from_names(FfmpegCapabilities::ALL_NAMES.iter().copied());
        assert_eq!(from_all_names, FfmpegCapabilities::all());
        assert!(unknown.is_empty());

        for bridge in ["n9.1-etv.2", "9.1-etv.2"] {
            let caps = FfmpegCapabilities::resolve(None, Some(bridge));
            assert_eq!(caps, FfmpegCapabilities::etv_9_1_2(), "{bridge}");
            assert_eq!(
                FfmpegBehaviorProfile::from_capabilities(&caps),
                FfmpegBehaviorProfile::Partial,
                "{bridge}"
            );
        }

        let caps_0053_names: Vec<&str> = FfmpegCapabilities::ALL_NAMES
            .iter()
            .copied()
            .filter(|name| *name != "shortest_video_early_release")
            .collect();
        assert_eq!(caps_0053_names.len(), 18);
        let (caps_0053, unknown_0053) = FfmpegCapabilities::from_names(caps_0053_names);
        assert!(unknown_0053.is_empty());
        assert_eq!(caps_0053, FfmpegCapabilities::etv_9_1_2());
        assert_eq!(
            FfmpegBehaviorProfile::from_capabilities(&caps_0053),
            FfmpegBehaviorProfile::Partial
        );

        for conservative in [
            None,
            Some(""),
            Some("n9.1"),
            Some("9.1"),
            Some("n9.1-etv.1"),
            Some("n9.1-etv.3"),
            Some("n9.2-etv.1"),
            Some("n9.1-etv.dev.1dee3b3b"),
            Some("N-123456-gabcdef0"),
            Some("7.1.1-Jellyfin"),
        ] {
            let caps = FfmpegCapabilities::resolve(None, conservative);
            assert_eq!(caps, FfmpegCapabilities::conservative(), "{conservative:?}");
            assert_eq!(
                FfmpegBehaviorProfile::from_capabilities(&caps),
                FfmpegBehaviorProfile::Conservative,
                "{conservative:?}"
            );
        }

        let (partial, _) = FfmpegCapabilities::from_names(["qsv_decode_reliable"]);
        let resolved_partial = FfmpegCapabilities::resolve(Some(partial), Some("n9.1-etv.2"));
        assert_eq!(resolved_partial, partial);
        assert_eq!(
            FfmpegBehaviorProfile::from_capabilities(&resolved_partial),
            FfmpegBehaviorProfile::Partial
        );

        let resolved_empty = FfmpegCapabilities::resolve(
            Some(FfmpegCapabilities::conservative()),
            Some("n9.1-etv.2"),
        );
        assert_eq!(resolved_empty, FfmpegCapabilities::conservative());
    }

    #[test]
    fn parse_etv_capabilities_handles_full_partial_unknown_and_invalid_reports() {
        let full_json = serde_json::json!({
            "schema_version": 1,
            "capabilities": FfmpegCapabilities::ALL_NAMES,
        })
        .to_string();
        let full = FfmpegInfo::parse_etv_capabilities(&full_json).expect("valid full report");
        assert_eq!(full, FfmpegCapabilities::all());
        assert_eq!(
            FfmpegBehaviorProfile::from_capabilities(&full),
            FfmpegBehaviorProfile::Full
        );

        let partial_with_future = r#"{
            "schema_version": 1,
            "capabilities": ["qsv_decode_reliable", "future_capability_from_newer_ffmpeg"]
        }"#;
        let partial =
            FfmpegInfo::parse_etv_capabilities(partial_with_future).expect("valid partial report");
        assert!(partial.qsv_decode_reliable);
        assert!(!partial.amf_decode_reliable);
        assert_eq!(
            FfmpegBehaviorProfile::from_capabilities(&partial),
            FfmpegBehaviorProfile::Partial
        );

        let empty = FfmpegInfo::parse_etv_capabilities(r#"{"schema_version":1,"capabilities":[]}"#)
            .expect("valid empty report");
        assert_eq!(empty, FfmpegCapabilities::conservative());
        assert_eq!(
            FfmpegBehaviorProfile::from_capabilities(&empty),
            FfmpegBehaviorProfile::Conservative
        );

        assert_eq!(FfmpegInfo::parse_etv_capabilities(""), None);
        assert_eq!(FfmpegInfo::parse_etv_capabilities("not json"), None);
        assert_eq!(
            FfmpegInfo::parse_etv_capabilities(r#"{"schema_version":2,"capabilities":[]}"#),
            None
        );
    }

    #[test]
    fn parse_encoders_skips_legend_and_collects_known_video_and_audio() {
        let listing = "Encoders:\n V..... = Video\n A..... = Audio\n ------\n \
                       V....D libx264              libx264 H.264 / AVC\n \
                       V....D hevc_nvenc           NVIDIA NVENC hevc encoder\n \
                       V....D unknown_enc          Unknown\n \
                       A....D aac                  AAC (Advanced Audio Coding)\n \
                       A....D ac3                  ATSC A/52A (AC-3)\n \
                       S..... ass                  ASS subtitle\n";
        let encoders = FfmpegInfo::parse_encoders(listing);
        assert!(encoders.contains("libx264"));
        assert!(encoders.contains("hevc_nvenc"));
        assert!(encoders.contains("aac"));
        assert!(encoders.contains("ac3"));
        assert!(!encoders.contains("unknown_enc"));
        assert!(!encoders.contains("ass"));
        assert!(!encoders.contains("Video"));
    }

    #[cfg(unix)]
    fn stub_ffmpeg(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/stubs")
            .join(name)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_fails_when_inventory_probe_exits_nonzero() {
        let ffmpeg = stub_ffmpeg("ffmpeg-encoders-fail.sh");

        let err = FfmpegInfo::load(&ffmpeg, &[], &[], None)
            .await
            .expect_err("nonzero probe exit must fail");
        assert!(
            matches!(err, FFPipelineError::FfmpegCapabilitiesError(ref msg) if msg.contains("encoders")),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_uses_conservative_profile_when_version_banner_is_malformed() {
        let ffmpeg = stub_ffmpeg("ffmpeg-malformed-version.sh");

        let info = FfmpegInfo::load(&ffmpeg, &[], &[], None)
            .await
            .expect("working binary with malformed version should still load");
        assert_eq!(info.version(), None);
        assert_eq!(info.behavior_profile(), FfmpegBehaviorProfile::Conservative);
        assert_eq!(info.capabilities(), &FfmpegCapabilities::conservative());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_uses_etv_capabilities_report_for_unpinned_release_and_dev_builds() {
        let ffmpeg = stub_ffmpeg("ffmpeg-dev-capabilities.sh");

        let info = FfmpegInfo::load(&ffmpeg, &[], &[], None)
            .await
            .expect("dev build with -etv_capabilities should load");
        assert_eq!(info.version(), Some("n9.1-etv.dev.deadbeef"));
        assert_eq!(info.behavior_profile(), FfmpegBehaviorProfile::Full);
        assert_eq!(info.capabilities(), &FfmpegCapabilities::all());
        assert_eq!(info.conservative_warning(), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn load_falls_back_to_9_1_2_bridge_when_etv_capabilities_flag_is_unsupported() {
        let ffmpeg = stub_ffmpeg("ffmpeg-9-1-2-bridge.sh");

        let info = FfmpegInfo::load(&ffmpeg, &[], &[], None)
            .await
            .expect("9.1-2 bridge should load");
        assert_eq!(info.version(), Some("n9.1-etv.2"));
        assert_eq!(info.behavior_profile(), FfmpegBehaviorProfile::Partial);
        assert_eq!(info.capabilities(), &FfmpegCapabilities::etv_9_1_2());
        assert!(info.conservative_warning().is_some());
    }

    #[test]
    fn pinned_metadata_matches_ffmpeg_json_and_develop_format() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.github/ffmpeg.json");
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let tag = json["tag"].as_str().expect("tag in .github/ffmpeg.json");
        let expected = FfmpegPin::from_tag(tag).expect("recognized tag in .github/ffmpeg.json");

        let pin = FfmpegInfo::pinned();
        assert_eq!(pin, &expected);

        let release = FfmpegPin::from_tag("9.1-2").expect("release tag");
        assert_eq!(release.repo, "ErsatzTV/ErsatzTV-ffmpeg");
        assert_eq!(
            release.url,
            "https://github.com/ErsatzTV/ErsatzTV-ffmpeg/releases/tag/9.1-2"
        );

        let dev = FfmpegPin::from_tag("9.1-43afced5-develop").expect("develop tag");
        assert_eq!(dev.repo, "ErsatzTV/ffmpeg-develop-builds");
        assert_eq!(
            dev.url,
            "https://github.com/ErsatzTV/ffmpeg-develop-builds/releases/tag/9.1-43afced5-develop"
        );

        assert!(FfmpegPin::from_tag("8.1.2-1dee3b3b-develop").is_some());
        assert_eq!(FfmpegPin::from_tag("latest"), None);
        assert_eq!(FfmpegPin::from_tag("9.1"), None);
        assert_eq!(FfmpegPin::from_tag("9.1-ZZZZZZZZ-develop"), None);
    }

    #[test]
    fn compatibility_limitations_are_empty_for_pinned_and_scoped_for_conservative() {
        let all_hw = AvailableHardware {
            amf: true,
            cuda: true,
            qsv: true,
            qsv_fixed_pool: true,
            qsv_mpeg2_decode: true,
            rkmpp: true,
            vaapi: true,
            vaapi_radeonsi: true,
            videotoolbox: true,
            vulkan: true,
            vulkan_coincide: true,
        };
        assert!(
            FfmpegCapabilities::all()
                .compatibility_limitations(&all_hw)
                .is_empty()
        );

        let none = FfmpegCapabilities::conservative()
            .compatibility_limitations(&AvailableHardware::default());
        assert_eq!(none, vec!["bitmap_subtitles_reopen_input"]);

        let modern_intel =
            FfmpegCapabilities::conservative().compatibility_limitations(&AvailableHardware {
                qsv: true,
                qsv_fixed_pool: false,
                qsv_mpeg2_decode: true,
                vaapi: true,
                vaapi_radeonsi: false,
                ..AvailableHardware::default()
            });
        assert!(modern_intel.contains(&String::from("qsv_software_decode")));
        assert!(modern_intel.contains(&String::from("qsv_mpeg2_software_transcode")));
        assert!(modern_intel.contains(&String::from("vaapi_libplacebo_tonemap_disabled")));
        assert!(!modern_intel.contains(&String::from("qsv_fixed_pool_software_transcode")));
        assert!(!modern_intel.contains(&String::from("vaapi_radeonsi_software_hevc_encode")));
        assert!(!modern_intel.contains(&String::from("cuda_software_overlay")));
        assert!(!modern_intel.contains(&String::from("amf_software_decode")));
        assert!(!modern_intel.contains(&String::from("amf_software_processing")));

        let mut sorted = modern_intel.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(modern_intel, sorted);

        let fixed_qsv_hw = AvailableHardware {
            qsv: true,
            qsv_fixed_pool: true,
            ..AvailableHardware::default()
        };
        let dynamic_qsv_hw = AvailableHardware {
            qsv: true,
            qsv_fixed_pool: false,
            ..AvailableHardware::default()
        };
        assert_eq!(
            FfmpegCapabilities::etv_9_1_2().compatibility_limitations(&fixed_qsv_hw),
            vec!["qsv_fixed_pool_software_transcode"]
        );
        assert!(
            FfmpegCapabilities::etv_9_1_2()
                .compatibility_limitations(&dynamic_qsv_hw)
                .is_empty()
        );
        assert!(
            FfmpegCapabilities::all()
                .compatibility_limitations(&fixed_qsv_hw)
                .is_empty()
        );
    }

    #[test]
    fn compatibility_limitations_distinguish_amf_decode_vpp_and_hevc_metadata() {
        let amf_hw = AvailableHardware {
            amf: true,
            ..AvailableHardware::default()
        };

        for decode in [false, true] {
            for vpp in [false, true] {
                for hevc_metadata in [false, true] {
                    let caps = FfmpegCapabilities {
                        amf_decode_reliable: decode,
                        amf_vpp_reliable: vpp,
                        amf_hevc_metadata_reliable: hevc_metadata,
                        ..FfmpegCapabilities::all()
                    };
                    let mut expected = Vec::new();
                    if !hevc_metadata {
                        expected.push("amf_hevc_metadata_software_encode");
                    }
                    if !decode {
                        expected.push("amf_software_decode");
                    }
                    if !vpp {
                        expected.push("amf_software_processing");
                    }
                    expected.sort_unstable();

                    assert_eq!(
                        caps.compatibility_limitations(&amf_hw),
                        expected,
                        "decode={decode}, vpp={vpp}, hevc_metadata={hevc_metadata}"
                    );
                    assert!(
                        caps.compatibility_limitations(&AvailableHardware::default())
                            .is_empty(),
                        "AMF keys must not be emitted when AMF hardware is unavailable"
                    );
                }
            }
        }
    }

    #[test]
    fn compatibility_limitations_scope_qsv_mpeg2_to_profile_and_device_decode() {
        let with_mpeg2 = AvailableHardware {
            qsv: true,
            qsv_mpeg2_decode: true,
            ..AvailableHardware::default()
        };
        let without_mpeg2 = AvailableHardware {
            qsv: true,
            qsv_mpeg2_decode: false,
            ..AvailableHardware::default()
        };

        let no_qsv_decode = FfmpegCapabilities {
            qsv_decode_reliable: false,
            ..FfmpegCapabilities::all()
        };
        assert_eq!(
            no_qsv_decode.compatibility_limitations(&with_mpeg2),
            vec!["qsv_mpeg2_software_transcode", "qsv_software_decode"]
        );
        assert_eq!(
            no_qsv_decode.compatibility_limitations(&without_mpeg2),
            vec!["qsv_software_decode"]
        );

        assert!(
            FfmpegCapabilities::all()
                .compatibility_limitations(&with_mpeg2)
                .is_empty()
        );
        assert!(
            FfmpegCapabilities::all()
                .compatibility_limitations(&without_mpeg2)
                .is_empty()
        );
    }

    #[test]
    fn conservative_warning_includes_detected_version_and_exact_pin_url() {
        let mut full = FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::all());
        full.version = Some(String::from("n9.1-etv.3"));
        assert_eq!(full.conservative_warning(), None);

        let (partial_caps, _) = FfmpegCapabilities::from_names(["qsv_decode_reliable"]);
        let mut partial = FfmpegInfo::software_defaults().with_capabilities(partial_caps);
        partial.version = Some(String::from("n9.1-custom"));
        let pin = FfmpegInfo::pinned();
        let partial_msg = partial
            .conservative_warning()
            .expect("warning on partial capabilities");
        assert!(partial_msg.contains("FFmpeg n9.1-custom"), "{partial_msg}");
        assert!(partial_msg.contains(&pin.tag), "{partial_msg}");
        assert!(partial_msg.contains(&pin.url), "{partial_msg}");

        let mut stock =
            FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::conservative());
        stock.version = Some(String::from("n9.1"));
        let msg = stock.conservative_warning().expect("warning on stock");
        assert!(msg.contains("FFmpeg n9.1"), "{msg}");
        assert!(msg.contains(&pin.tag), "{msg}");
        assert!(msg.contains(&pin.url), "{msg}");

        let unknown =
            FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::conservative());
        let msg = unknown
            .conservative_warning()
            .expect("warning on unknown version");
        assert!(msg.contains("(unknown version)"), "{msg}");
    }
}
