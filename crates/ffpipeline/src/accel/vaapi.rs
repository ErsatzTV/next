use serde::Serialize;

use crate::ArgVec;
use crate::accel::LibplaceboPad;
use crate::accel::opencl::{PadOpencl, TonemapOpencl};
use crate::capabilities::opencl::OpenCLCapabilities;
use crate::capabilities::vaapi::{EncodeEntrypoint, RateControlMode, VaapiCapabilities};
use crate::capabilities::vulkan::VulkanCapabilities;
use crate::color::FrameColor;
use crate::ffmpeg_info::{FfmpegInfo, KnownHardwareAccel, KnownVideoFilter};
use crate::frame_size::FrameSize;
use crate::hw_accel::{HwAccel, HwDecoder};
use crate::output_settings::VideoFilterOptions;
use crate::overlay_filter::{FramePoint, OverlayFilter, OverlayKind, OverlayKindOp};
use crate::pipeline::{
    EncodeFormat, EnvironmentVariable, FrameState, FrameSurface, HdrFormat, HwPixelFormat,
    PixelFormat, SurfaceSet, VideoFormat,
};
use crate::probe::ProbeResultVideoStream;
use crate::video_codec::VideoCodec;
use crate::video_filter::{
    DeinterlaceFilter, HwMapFilter, PadFilter, ScaleFilter, ToneMapFilter, TransposeDir,
    TransposeFilter, VideoFilter, VideoFilterOp,
};

#[derive(Debug, Clone, PartialEq, strum::Display, Serialize)]
pub enum VaapiDriver {
    #[strum(serialize = "iHD")]
    Ihd,
    #[strum(serialize = "i965")]
    I965,
    #[strum(serialize = "radeonsi")]
    RadeonSI,
}

#[derive(Debug, Clone, Serialize)]
pub struct Vaapi {
    pub device: String,
    /// `None` leaves driver selection to libva.
    pub driver: Option<VaapiDriver>,
    pub capabilities: VaapiCapabilities,
    pub opencl_capabilities: OpenCLCapabilities,
    /// The Vulkan device ffmpeg derives from this VAAPI device
    pub vulkan_capabilities: Option<VulkanCapabilities>,
    pub prefer_low_power: bool,
}

impl Vaapi {
    fn encode_entrypoint(&self, format: &EncodeFormat, bit_depth: u8) -> Option<EncodeEntrypoint> {
        self.capabilities.encode_entrypoint_for(
            &VideoFormat::from(*format),
            bit_depth,
            self.prefer_low_power,
        )
    }

    // scale_vulkan writes only 8-bit YUV
    fn can_libplacebo_tonemap(
        &self,
        ffmpeg_info: &FfmpegInfo,
        output_format: &PixelFormat,
    ) -> bool {
        ffmpeg_info.capabilities().vaapi_libplacebo_tonemap_safe
            && self.output_format(output_format) == HwPixelFormat::Nv12
            && self
                .vulkan_capabilities
                .as_ref()
                .is_some_and(|vk| vk.can_import_drm_prime())
            && ffmpeg_info.has_hw_accel(&KnownHardwareAccel::Vulkan)
            && ffmpeg_info.libplacebo_imports_vulkan()
            && ffmpeg_info.has_video_filter(&KnownVideoFilter::ScaleVulkan)
    }
}

impl HwAccel for Vaapi {
    fn best_filter(
        &self,
        video_filter: &VideoFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        filter_options: &VideoFilterOptions,
    ) -> VideoFilter {
        match video_filter {
            VideoFilter::Scale(ScaleFilter { size, .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::ScaleVaapi)
                    && !current_state.pixel_format.has_alpha()
                    && self
                        .capabilities
                        .vpp_supports_format(&current_state.pixel_format) =>
            {
                ScaleVaapi { size: *size }.into()
            }
            VideoFilter::Pad(PadFilter { size, .. }) => {
                let mut pad_options = vec![];
                if self.capabilities.can_pad() {
                    pad_options.push(KnownVideoFilter::PadVaapi);
                }
                if self.capabilities.can_map_to_opencl() && self.opencl_capabilities.can_pad() {
                    pad_options.push(KnownVideoFilter::PadOpencl);
                }
                if let Some(hw_filter) = ffmpeg_info.find_best_fit(pad_options.as_slice()) {
                    match hw_filter {
                        KnownVideoFilter::PadVaapi
                            if self
                                .capabilities
                                .vpp_supports_format(&current_state.pixel_format) =>
                        {
                            PadVaapi {
                                size: *size,
                                color: current_state.color,
                            }
                            .into()
                        }
                        KnownVideoFilter::PadOpencl => PadOpencl { size: *size }.into(),
                        _ => video_filter.clone(),
                    }
                } else {
                    video_filter.clone()
                }
            }

            VideoFilter::Deinterlace(DeinterlaceFilter {
                input_is_interlaced,
                ..
            }) if *input_is_interlaced
                && ffmpeg_info.has_video_filter(&KnownVideoFilter::DeinterlaceVaapi)
                && self
                    .capabilities
                    .vpp_supports_format(&current_state.pixel_format) =>
            {
                DeinterlaceVaapi {
                    mode: filter_options.deinterlace_vaapi.mode.clone(),
                }
                .into()
            }

            VideoFilter::ToneMap(ToneMapFilter {
                output_format: format,
                ..
            }) if self.can_libplacebo_tonemap(ffmpeg_info, format) => LibplaceboVaapi {
                algorithm: filter_options.libplacebo.tonemapping.clone(),
                shader_cache: filter_options.libplacebo.shader_cache_arg(ffmpeg_info),
                pad: None,
            }
            .into(),

            VideoFilter::ToneMap(ToneMapFilter {
                output_format: format,
                ..
            }) => {
                let tonemap_output_format = self.output_format(format);
                let can_vaapi_tonemap = match (&current_state.pixel_format, tonemap_output_format) {
                    (fmt @ &PixelFormat::P010, HwPixelFormat::P010) => {
                        self.capabilities.can_hdr_to_hdr_tonemap(fmt)
                    }
                    (fmt @ &PixelFormat::P010, HwPixelFormat::Nv12) => {
                        self.capabilities.can_hdr_to_sdr_tonemap(fmt)
                    }
                    _ => false,
                };

                let mut tonemap_options = vec![];

                // tonemap_vaapi fails without mastering display metadata, so PQ-only input
                // takes the software tonemap.
                if current_state.hdr_format == HdrFormat::Hdr10 {
                    tonemap_options.push(KnownVideoFilter::TonemapVaapi);
                }

                if self.capabilities.can_map_to_opencl() && self.opencl_capabilities.can_tonemap() {
                    // Prepend because OpenCL is preferred.
                    tonemap_options.insert(0, KnownVideoFilter::TonemapOpencl);
                }
                if let Some(hw_filter) = ffmpeg_info.find_best_fit(tonemap_options.as_slice()) {
                    match hw_filter {
                        KnownVideoFilter::TonemapOpencl => TonemapOpencl {
                            algorithm: filter_options.tonemap_opencl.tonemap.clone(),
                            output_format: self.output_format(format),
                        }
                        .into(),
                        KnownVideoFilter::TonemapVaapi if can_vaapi_tonemap => TonemapVaapi {
                            output_format: self.output_format(format),
                        }
                        .into(),
                        _ => video_filter.clone(),
                    }
                } else {
                    video_filter.clone()
                }
            }

            VideoFilter::Transpose(TransposeFilter { dir: Some(dir), .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::TransposeVaapi)
                    && self.capabilities.can_rotate(*dir) =>
            {
                TransposeVaapi { dir: *dir }.into()
            }

            _ => video_filter.clone(),
        }
    }

    fn best_overlay(
        &self,
        overlay_filter: &OverlayFilter,
        ffmpeg_info: &FfmpegInfo,
        _current_state: &FrameState,
        _filter_options: &VideoFilterOptions,
    ) -> OverlayFilter {
        match overlay_filter.kind {
            OverlayKind::Software(_)
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayVaapi)
                    && self.capabilities.can_overlay
                    && self.capabilities.vpp_supports_format(&PixelFormat::Bgra) =>
            {
                overlay_filter.with_kind(OverlayKind::Vaapi(VaapiOverlay))
            }
            _ => overlay_filter.clone(),
        }
    }

    fn can_decode(&self, codec: &str, profile: &str, pixel_format: &PixelFormat) -> bool {
        let result = self.capabilities.can_decode(codec, profile, pixel_format);

        if !result {
            log::debug!(
                "VAAPI does not support decoding {}/{}, will use software decoder",
                codec,
                profile
            );
        }

        result
    }

    fn can_encode(&self, format: &EncodeFormat, bit_depth: u8) -> bool {
        let result = self.encode_entrypoint(format, bit_depth).is_some();

        if !result {
            log::debug!(
                "VAAPI does not support encoding {}-bit {:?}, will use software encoder",
                bit_depth,
                format,
            );
        }

        result
    }

    fn codec_for_format(
        &self,
        ffmpeg_info: &FfmpegInfo,
        format: &EncodeFormat,
        bit_depth: u8,
        _video_size: Option<FrameSize>,
        video_stream: Option<&ProbeResultVideoStream>,
    ) -> Option<VideoCodec> {
        let entrypoint = self.encode_entrypoint(format, bit_depth);
        let mut options = Vec::new();
        if entrypoint.is_some_and(|e| e.low_power) {
            options.extend(args!["-low_power", "1"]);
        }
        let cqp = entrypoint.is_some_and(|e| e.rate_control == Some(RateControlMode::Cqp));
        if cqp {
            options.extend(args!["-rc_mode", "1"]);
        }

        match format {
            EncodeFormat::H264 => {
                if !ffmpeg_info.capabilities().skipped_picture_captions_reliable
                    && video_stream.is_some_and(|s| {
                        s.closed_captions == Some(true)
                            && matches!(s.codec.as_str(), "mpeg2video" | "hevc")
                    })
                {
                    log::debug!(
                        "falling back from h264_vaapi to software for captioned MPEG-2/HEVC input"
                    );
                    return None;
                }

                if self.capabilities.h264_needs_serial_encode() {
                    options.extend(args!["-async_depth", "1"]);
                }
                if let Some(qp) = self.capabilities.h264_min_qp().filter(|_| !cqp) {
                    options.extend(args!["-qmin", qp.to_string()]);
                }

                Some(VideoCodec {
                    codec_name: "h264_vaapi",
                    options,
                    preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                    preferred_pixel_format_10bit: Some(PixelFormat::P010),
                    preferred_surface: FrameSurface::Vaapi,
                    also_accepts: &[],
                })
            }
            EncodeFormat::Hevc => {
                if !ffmpeg_info.capabilities().vaapi_hevc_surface_alignment
                    && self.capabilities.is_mesa_radeonsi()
                {
                    log::debug!(
                        "falling back from hevc_vaapi to software on Mesa radeonsi without verified surface alignment"
                    );
                    return None;
                }

                if self.capabilities.hevc_a53cc_hangs() {
                    options.extend(args!["-sei", "-a53_cc"]);
                }

                Some(VideoCodec {
                    codec_name: "hevc_vaapi",
                    options,
                    preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                    preferred_pixel_format_10bit: Some(PixelFormat::P010),
                    preferred_surface: FrameSurface::Vaapi,
                    also_accepts: &[],
                })
            }
            EncodeFormat::Mpeg2Video => Some(VideoCodec {
                codec_name: "mpeg2_vaapi",
                options,
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: None,
                preferred_surface: FrameSurface::Vaapi,
                also_accepts: &[],
            }),
        }
    }

    fn envs(&self) -> Vec<EnvironmentVariable> {
        self.driver
            .iter()
            .map(|driver| EnvironmentVariable {
                key: String::from("LIBVA_DRIVER_NAME"),
                value: driver.to_string(),
            })
            .collect()
    }

    fn format_filter(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        pixel_format: &PixelFormat,
        _state: &FrameState,
    ) -> Option<VideoFilter> {
        Some(
            FormatVaapi {
                format: to_canonical(*pixel_format),
            }
            .into(),
        )
    }

    fn hw_map_filter(&self, from: &FrameSurface, to: &FrameSurface) -> Option<VideoFilter> {
        match (from, to) {
            (FrameSurface::Vaapi, FrameSurface::OpenCL) => Some(
                HwMapFilter {
                    from_surface: *from,
                    to_surface: *to,
                    reverse: false,
                }
                .into(),
            ),
            (FrameSurface::OpenCL, FrameSurface::Vaapi) => Some(
                HwMapFilter {
                    from_surface: *from,
                    to_surface: *to,
                    reverse: true,
                }
                .into(),
            ),
            _ => None,
        }
    }

    // reverse hwmap to VAAPI only works on frames mapped from VAAPI
    fn upload_surface(&self, target: &FrameSurface) -> FrameSurface {
        match target {
            FrameSurface::OpenCL => FrameSurface::Vaapi,
            other => *other,
        }
    }

    fn init_hw_device(&self, surfaces: &SurfaceSet) -> ArgVec {
        if surfaces.contains(&FrameSurface::Vulkan) {
            // Derive vk from va, so derive_device=vaapi reuses va. A second VADisplay breaks overlay_vaapi.
            // ffmpeg cannot derive drm from vaapi, so va comes from dr.
            args![
                "-init_hw_device",
                format!("drm=dr:{}", self.device),
                "-init_hw_device",
                "vaapi=va@dr",
                "-init_hw_device",
                "vulkan=vk@va",
                "-filter_hw_device",
                "vk"
            ]
        } else if surfaces.contains(&FrameSurface::OpenCL) {
            args![
                "-init_hw_device",
                format!("vaapi=va:{}", self.device.clone()),
                "-init_hw_device",
                "opencl=ocl@va",
                "-filter_hw_device",
                "va"
            ]
        } else {
            args!["-vaapi_device", self.device.clone()]
        }
    }

    fn known_accel(&self) -> Option<&KnownHardwareAccel> {
        Some(&KnownHardwareAccel::Vaapi)
    }

    fn make_decoder(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        video_stream: &ProbeResultVideoStream,
    ) -> Option<HwDecoder> {
        if self.can_decode(
            &video_stream.codec,
            &video_stream.profile,
            &PixelFormat::parse(&video_stream.pix_fmt),
        ) {
            Some(HwDecoder {
                args: args![
                    "-hwaccel",
                    KnownHardwareAccel::Vaapi,
                    "-hwaccel_output_format",
                    KnownHardwareAccel::Vaapi,
                ],
                surface: FrameSurface::Vaapi,
                filters: Vec::new(),
            })
        } else {
            None
        }
    }

    fn accepts_upload_format(&self, pixel_format: &PixelFormat) -> bool {
        // upload works even when vpp is unsupported for a format, so match
        // the canonical VA surface formats first.
        // it is safe to allow 10 bit here because encoder is already checked,
        // e.g. 10-bit software encoder will never try to upload
        matches!(pixel_format, PixelFormat::Nv12 | PixelFormat::P010)
            || self.capabilities.vpp_supports_format(pixel_format)
    }

    fn can_convert_pixel_format(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        _from: &PixelFormat,
        to: &PixelFormat,
    ) -> bool {
        self.capabilities.vpp_supports_format(to)
    }
}

#[derive(Debug, Clone)]
pub struct ScaleVaapi {
    pub(crate) size: Option<FrameSize>,
}

impl VideoFilterOp for ScaleVaapi {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Vaapi;
            state.set_square_pixels();
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vaapi)
    }

    fn as_arg(&self) -> Option<String> {
        self.size.map(|size| {
            format!(
                "scale_vaapi={}:{}:force_divisible_by=2,setsar=1",
                size.width, size.height
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct PadVaapi {
    pub(crate) size: Option<FrameSize>,
    pub(crate) color: FrameColor,
}

impl VideoFilterOp for PadVaapi {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Vaapi;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vaapi)
    }

    fn as_arg(&self) -> Option<String> {
        let size = self.size?;
        let pad = format!("pad_vaapi={}:{}:-1:-1:color=black", size.width, size.height);

        // iHD pads BT.2020 frames with zero YUV (green). Black is the same in all matrices.
        // The driver does not convert the picture when input and output tags are equal.
        if self.color.is_bt2020()
            && let Some(retagged) = self.color.as_bt709_around(&pad)
        {
            Some(retagged)
        } else {
            Some(pad)
        }
    }
}

#[derive(Debug, Clone)]
pub struct FormatVaapi {
    pub(crate) format: PixelFormat,
}

impl VideoFilterOp for FormatVaapi {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.format;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vaapi)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("scale_vaapi=format={}", self.format.as_arg()))
    }
}

#[derive(Debug, Clone)]
pub struct TonemapVaapi {
    pub(crate) output_format: HwPixelFormat,
}

impl VideoFilterOp for TonemapVaapi {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.output_format.into();
        state.surface = FrameSurface::Vaapi;
        state.apply_tonemap();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vaapi)
    }

    fn as_arg(&self) -> Option<String> {
        format!(
            "tonemap_vaapi=format={}:t=bt709:m=bt709:p=bt709",
            self.output_format.as_arg()
        )
        .into()
    }
}

/// libplacebo cannot render to the mapped nv12 surface, so it writes rgba for scale_vulkan.
/// Vulkan cannot import a frame mapped directly from VAAPI, so the input goes through DRM_PRIME.
#[derive(Debug, Clone)]
pub struct LibplaceboVaapi {
    pub(crate) algorithm: Option<String>,
    pub(crate) shader_cache: Option<String>,
    pub(crate) pad: Option<LibplaceboPad>,
}

impl VideoFilterOp for LibplaceboVaapi {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = PixelFormat::Nv12;
        state.apply_tonemap();
        state.surface = FrameSurface::Vaapi;
        if let Some(pad) = &self.pad {
            state.size = pad.output;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vaapi)
    }

    fn internal_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vulkan)
    }

    fn as_arg(&self) -> Option<String> {
        let (pad, setsar) = match &self.pad {
            // libplacebo sets SAR as if it stretched to w:h
            Some(pad) => (format!("{}:", pad.as_options()), ",setsar=1"),
            None => (String::new(), ""),
        };
        Some(format!(
            "hwmap=derive_device=drm,format=drm_prime,libplacebo={pad}tonemapping={}:colorspace=bt709:color_primaries=bt709:color_trc=bt709:format=rgba{},scale_vulkan=format=nv12:out_range=limited,hwmap=derive_device=vaapi:reverse=1,format=vaapi{setsar}",
            self.algorithm.as_deref().unwrap_or("linear"),
            self.shader_cache.as_deref().unwrap_or_default(),
        ))
    }
}

#[derive(Debug, Clone)]
pub struct VaapiOverlay;

impl OverlayKindOp for VaapiOverlay {
    fn apply_to(&self, state: &mut FrameState) {
        state.surface = FrameSurface::Vaapi;
    }

    fn main_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            surface: FrameSurface::Vaapi,
            pixel_format: to_canonical(current_state.pixel_format),
            ..current_state.clone()
        }
    }

    fn secondary_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            pixel_format: PixelFormat::Bgra,
            surface: FrameSurface::Vaapi,
            ..current_state.clone()
        }
    }

    fn as_arg(&self, location: Option<FramePoint>) -> Option<String> {
        if let Some(location) = location {
            Some(format!("overlay_vaapi=x={}:y={}", location.x, location.y))
        } else {
            Some(String::from("overlay_vaapi=x=(W-w)/2:y=(H-h)/2"))
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeinterlaceVaapi {
    pub mode: Option<String>,
}

impl VideoFilterOp for DeinterlaceVaapi {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.is_interlaced = false;
        state.surface = FrameSurface::Vaapi;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vaapi)
    }

    fn as_arg(&self) -> Option<String> {
        let mode = self.mode.as_deref().unwrap_or("0");
        Some(format!("deinterlace_vaapi=mode={mode}"))
    }
}

#[derive(Debug, Clone)]
pub struct TransposeVaapi {
    pub(crate) dir: TransposeDir,
}

impl VideoFilterOp for TransposeVaapi {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.apply_rotation();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vaapi)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("transpose_vaapi={}", self.dir as u32))
    }
}

fn to_canonical(format: PixelFormat) -> PixelFormat {
    match format {
        PixelFormat::Yuv420p10le => PixelFormat::P010,
        PixelFormat::Yuv420p => PixelFormat::Nv12,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;
    use crate::ffmpeg_info::FfmpegInfo;
    use crate::frame_size::FrameSize;
    use crate::output_settings::YadifOptions;
    use crate::pipeline::{FrameState, FrameSurface, PixelFormat};
    use crate::video_filter::{
        DeinterlaceFilter, SoftwareDeinterlaceFilter, SoftwareDeinterlaceOptions,
    };

    fn make_ffmpeg_info(filters: &[KnownVideoFilter]) -> FfmpegInfo {
        let mut video_filters = HashSet::new();
        for f in filters {
            video_filters.insert(f.to_string());
        }
        FfmpegInfo {
            video_filters,
            ..Default::default()
        }
    }

    fn make_vaapi() -> Vaapi {
        Vaapi {
            device: String::from("/dev/dri/renderD128"),
            driver: Some(VaapiDriver::Ihd),
            capabilities: VaapiCapabilities {
                vendor: String::from("test"),
                supported: HashSet::new(),
                vpp_pixel_formats: HashSet::from([libva_sys::VA_FOURCC_NV12]),
                can_hdr_to_sdr_tonemap: HashSet::new(),
                can_hdr_to_hdr_tonemap: HashSet::new(),
                can_overlay: false,
                rotation_flags: 0,
                rate_control: HashMap::new(),
                amd_encode_engine: None,
                pci_device_id: None,
            },
            opencl_capabilities: OpenCLCapabilities {
                va_api_sharing_device_count: 0,
            },
            vulkan_capabilities: None,
            prefer_low_power: true,
        }
    }

    fn make_frame_state() -> FrameState {
        FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::Vaapi,
            pixel_format: PixelFormat::Nv12,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    #[test]
    fn envs_sets_driver_name_only_when_driver_is_set() {
        let mut vaapi = make_vaapi();
        let envs = vaapi.envs();
        assert_eq!(envs.len(), 1);
        assert_eq!(envs[0].key, "LIBVA_DRIVER_NAME");
        assert_eq!(envs[0].value, "iHD");

        vaapi.driver = None;
        assert!(vaapi.envs().is_empty());
    }

    #[test]
    fn transpose_requires_the_requested_driver_rotation_and_filter() {
        for (dir, flag) in [
            (TransposeDir::Clock, libva_sys::VA_ROTATION_90),
            (TransposeDir::CClock, libva_sys::VA_ROTATION_270),
            (TransposeDir::Reversal, libva_sys::VA_ROTATION_180),
        ] {
            for flags in [
                0,
                1 << libva_sys::VA_ROTATION_90,
                1 << libva_sys::VA_ROTATION_180,
                1 << libva_sys::VA_ROTATION_270,
            ] {
                for available in [false, true] {
                    let mut vaapi = make_vaapi();
                    vaapi.capabilities.rotation_flags = flags;
                    let info = make_ffmpeg_info(if available {
                        &[KnownVideoFilter::TransposeVaapi]
                    } else {
                        &[]
                    });
                    let filter = TransposeFilter { dir: Some(dir) }.into();
                    let result = vaapi.best_filter(
                        &filter,
                        &info,
                        &make_frame_state(),
                        &VideoFilterOptions::default(),
                    );
                    assert_eq!(
                        matches!(result, VideoFilter::TransposeVaapi(_)),
                        available && flags & (1 << flag) != 0
                    );
                }
            }
        }
    }

    #[test]
    fn tonemap_vaapi_requires_mastering_display_metadata() {
        let mut vaapi = make_vaapi();
        vaapi
            .capabilities
            .can_hdr_to_sdr_tonemap
            .insert(libva_sys::VA_FOURCC_P010);
        let info = make_ffmpeg_info(&[KnownVideoFilter::TonemapVaapi]);
        let filter = VideoFilter::ToneMap(ToneMapFilter {
            algorithm: None,
            output_format: PixelFormat::Nv12,
        });

        for (hdr_format, expect_vaapi) in [(HdrFormat::Hdr10, true), (HdrFormat::Pq, false)] {
            let state = FrameState {
                pixel_format: PixelFormat::P010,
                hdr_format,
                ..make_frame_state()
            };
            let result = vaapi.best_filter(&filter, &info, &state, &VideoFilterOptions::default());
            assert_eq!(
                matches!(result, VideoFilter::TonemapVaapi(_)),
                expect_vaapi,
                "{hdr_format:?}"
            );
            if !expect_vaapi {
                assert!(matches!(result, VideoFilter::ToneMap(_)), "{hdr_format:?}");
            }
        }
    }

    #[test]
    fn best_filter_deinterlace_vaapi_for_interlaced_anamorphic_content() {
        let vaapi = make_vaapi();
        let ffmpeg_info = make_ffmpeg_info(&[KnownVideoFilter::DeinterlaceVaapi]);
        let state = FrameState {
            is_anamorphic: true,
            is_interlaced: true,
            sample_aspect_ratio: Some(String::from("32:27")),
            display_aspect_ratio: Some(String::from("16:9")),
            size: FrameSize {
                width: 1440,
                height: 1080,
            },
            ..make_frame_state()
        };
        let filter_options = VideoFilterOptions::default();

        let sw_deinterlace = VideoFilter::Deinterlace(DeinterlaceFilter {
            filter: SoftwareDeinterlaceFilter::Yadif(YadifOptions::default()),
            options: SoftwareDeinterlaceOptions::default(),
            input_is_interlaced: true,
        });

        let result = vaapi.best_filter(&sw_deinterlace, &ffmpeg_info, &state, &filter_options);

        assert!(
            matches!(
                &result,
                VideoFilter::DeinterlaceVaapi(DeinterlaceVaapi { mode: None })
            ),
            "expected DeinterlaceVaapi with Default mode, got {:?}",
            result.as_arg()
        );
        assert_eq!(
            result.as_arg(),
            Some(String::from("deinterlace_vaapi=mode=0"))
        );
    }

    #[test]
    fn deinterlace_vaapi_apply_to_clears_interlaced_keeps_anamorphic() {
        let mut state = FrameState {
            is_anamorphic: true,
            is_interlaced: true,
            sample_aspect_ratio: Some(String::from("32:27")),
            display_aspect_ratio: Some(String::from("16:9")),
            size: FrameSize {
                width: 1440,
                height: 1080,
            },
            ..make_frame_state()
        };

        let filter = DeinterlaceVaapi { mode: None };
        filter.apply_to(&mut state);

        assert!(!state.is_interlaced);
        assert!(state.is_anamorphic);
        assert_eq!(state.surface, FrameSurface::Vaapi);
        assert_eq!(state.sample_aspect_ratio, Some(String::from("32:27")));
    }

    #[test]
    fn best_filter_falls_back_when_deinterlace_vaapi_unavailable() {
        let vaapi = make_vaapi();
        let ffmpeg_info = make_ffmpeg_info(&[]);
        let state = FrameState {
            is_anamorphic: true,
            is_interlaced: true,
            ..make_frame_state()
        };
        let filter_options = VideoFilterOptions::default();

        let sw_deinterlace = VideoFilter::Deinterlace(DeinterlaceFilter {
            filter: SoftwareDeinterlaceFilter::Yadif(YadifOptions::default()),
            options: SoftwareDeinterlaceOptions::default(),
            input_is_interlaced: true,
        });

        let result = vaapi.best_filter(&sw_deinterlace, &ffmpeg_info, &state, &filter_options);

        assert!(
            matches!(&result, VideoFilter::Deinterlace(_)),
            "expected software Deinterlace fallback, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_skips_deinterlace_vaapi_when_not_interlaced() {
        let vaapi = make_vaapi();
        let ffmpeg_info = make_ffmpeg_info(&[KnownVideoFilter::DeinterlaceVaapi]);
        let state = make_frame_state();
        let filter_options = VideoFilterOptions::default();

        let sw_deinterlace = VideoFilter::Deinterlace(DeinterlaceFilter {
            filter: SoftwareDeinterlaceFilter::Yadif(YadifOptions::default()),
            options: SoftwareDeinterlaceOptions::default(),
            input_is_interlaced: false,
        });

        let result = vaapi.best_filter(&sw_deinterlace, &ffmpeg_info, &state, &filter_options);

        assert!(
            matches!(&result, VideoFilter::Deinterlace(_)),
            "expected software Deinterlace (not promoted), got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn hevc_drops_a53cc_sei_only_on_mesa_before_26_2_3() {
        for (vendor, drops) in [
            (
                "Mesa Gallium driver 26.0.8-1ubuntu0.3 for AMD Radeon Vega Mobile Gfx (radeonsi, raven, ACO, DRM 3.64, 7.0.0-38-generic)",
                true,
            ),
            (
                "Mesa Gallium driver 26.2.2 for AMD Radeon RX 550 / 550 Series (radeonsi, polaris12, ACO)",
                true,
            ),
            (
                "Mesa Gallium driver 26.2.3 for AMD Radeon RX 550 / 550 Series (radeonsi, polaris12, ACO)",
                false,
            ),
            (
                "Mesa Gallium driver 26.2.4-arch1.1 for AMD Radeon RX 550 / 550 Series (radeonsi, polaris12, ACO, DRM 3.64, 7.2.8-arch1-2)",
                false,
            ),
            (
                "Mesa Gallium driver 26.3.0-devel for AMD Radeon RX 550 / 550 Series (radeonsi, polaris12, ACO)",
                false,
            ),
            (
                "Intel iHD driver for Intel(R) Gen Graphics - 25.3.0 ()",
                false,
            ),
        ] {
            let mut vaapi = make_vaapi();
            vaapi.capabilities.vendor = vendor.to_string();
            let pinned = FfmpegInfo {
                capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
                ..Default::default()
            };
            let options = |format| {
                vaapi
                    .codec_for_format(&pinned, &format, 8, None, None)
                    .unwrap()
                    .options
                    .join(" ")
            };
            assert_eq!(
                options(EncodeFormat::Hevc).contains("-sei -a53_cc"),
                drops,
                "{vendor}"
            );
            assert!(!options(EncodeFormat::H264).contains("-sei"), "{vendor}");
        }
    }

    #[test]
    fn async_depth_1_only_for_vce_h264() {
        use crate::capabilities::vaapi::AmdEncodeEngine;

        for (engine, expected) in [
            (Some(AmdEncodeEngine::Vce), true),
            (Some(AmdEncodeEngine::Vcn), false),
            (None, false),
        ] {
            let mut vaapi = make_vaapi();
            vaapi.capabilities.amd_encode_engine = engine;
            let pinned = FfmpegInfo {
                capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
                ..Default::default()
            };
            let options = |format| {
                vaapi
                    .codec_for_format(&pinned, &format, 8, None, None)
                    .unwrap()
                    .options
                    .join(" ")
            };
            assert_eq!(
                options(EncodeFormat::H264).contains("-async_depth 1"),
                expected,
                "{engine:?}"
            );
            assert!(
                !options(EncodeFormat::Hevc).contains("-async_depth"),
                "{engine:?}"
            );
        }
    }

    #[test]
    fn qmin_only_for_i965_h264_with_bitrate_control() {
        use libva_sys::*;

        for (vendor, rc, expected) in [
            (
                "Intel i965 driver for Intel(R) Haswell Desktop - 2.4.1",
                VA_RC_CBR,
                true,
            ),
            (
                "Intel i965 driver for Intel(R) Haswell Desktop - 2.4.1",
                VA_RC_CQP,
                false,
            ),
            (
                "Intel iHD driver for Intel(R) Gen Graphics - 25.3.4",
                VA_RC_CBR,
                false,
            ),
        ] {
            let mut vaapi = make_vaapi();
            vaapi.capabilities.vendor = vendor.to_string();
            for profile in [VA_PROFILE_H264_MAIN, VA_PROFILE_HEVC_MAIN] {
                let key = (profile, VA_ENTRYPOINT_ENC_SLICE);
                vaapi.capabilities.supported.insert(key);
                vaapi.capabilities.rate_control.insert(key, rc);
            }
            let pinned = FfmpegInfo {
                capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
                ..Default::default()
            };
            let options = |format| {
                vaapi
                    .codec_for_format(&pinned, &format, 8, None, None)
                    .unwrap()
                    .options
                    .join(" ")
            };
            assert_eq!(
                options(EncodeFormat::H264).contains("-qmin 24"),
                expected,
                "{vendor} {rc}"
            );
            assert!(!options(EncodeFormat::Hevc).contains("-qmin"), "{vendor}");
        }
    }

    #[test]
    fn low_power_and_cqp_args_follow_selected_entrypoint() {
        use libva_sys::*;

        let mut vaapi = make_vaapi();
        for (profile, entrypoint, rc) in [
            (VA_PROFILE_H264_MAIN, VA_ENTRYPOINT_ENC_SLICE, VA_RC_VBR),
            (VA_PROFILE_H264_MAIN, VA_ENTRYPOINT_ENC_SLICE_LP, VA_RC_VBR),
            (VA_PROFILE_HEVC_MAIN, VA_ENTRYPOINT_ENC_SLICE, VA_RC_VBR),
            (VA_PROFILE_HEVC_MAIN, VA_ENTRYPOINT_ENC_SLICE_LP, VA_RC_VBR),
            (VA_PROFILE_MPEG2_MAIN, VA_ENTRYPOINT_ENC_SLICE, VA_RC_CQP),
        ] {
            vaapi.capabilities.supported.insert((profile, entrypoint));
            vaapi
                .capabilities
                .rate_control
                .insert((profile, entrypoint), rc);
        }

        for (prefer_low_power, format, expected) in [
            (true, EncodeFormat::Hevc, "-low_power 1"),
            (false, EncodeFormat::Hevc, ""),
            (true, EncodeFormat::H264, ""),
            (true, EncodeFormat::Mpeg2Video, "-rc_mode 1"),
        ] {
            vaapi.prefer_low_power = prefer_low_power;
            let pinned = FfmpegInfo {
                capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
                ..Default::default()
            };
            let options = vaapi
                .codec_for_format(&pinned, &format, 8, None, None)
                .unwrap()
                .options
                .join(" ");
            assert_eq!(
                options, expected,
                "{format} prefer_low_power={prefer_low_power}"
            );
        }
    }

    #[test]
    fn conservative_build_gates_radeonsi_hevc_and_captioned_h264() {
        use crate::ffmpeg_info::FfmpegCapabilities;
        use crate::probe::{CodecType, ProbeResultColorParams};

        let conservative = FfmpegInfo::default();
        let pinned = FfmpegInfo {
            capabilities: FfmpegCapabilities::all(),
            ..Default::default()
        };

        let mut amd = make_vaapi();
        amd.capabilities.vendor = String::from(
            "Mesa Gallium driver 26.2.7 for AMD Radeon RX 9060 XT (radeonsi, gfx1200, ACO)",
        );
        assert!(
            amd.codec_for_format(&conservative, &EncodeFormat::Hevc, 8, None, None)
                .is_none()
        );
        assert!(
            amd.codec_for_format(&pinned, &EncodeFormat::Hevc, 8, None, None)
                .is_some()
        );
        assert!(
            amd.codec_for_format(&conservative, &EncodeFormat::H264, 8, None, None)
                .is_some()
        );

        let mut intel = make_vaapi();
        intel.capabilities.vendor =
            String::from("Intel iHD driver for Intel(R) Gen Graphics - 25.3.0 ()");
        assert!(
            intel
                .codec_for_format(&conservative, &EncodeFormat::Hevc, 8, None, None)
                .is_some()
        );

        let captioned_mpeg2 = ProbeResultVideoStream {
            stream_index: 0,
            codec: String::from("mpeg2video"),
            codec_type: CodecType::Video,
            dv_profile: None,
            profile: String::from("main"),
            height: Some(480),
            width: Some(720),
            frame_rate: Default::default(),
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            pix_fmt: String::from("yuv420p"),
            color_params: ProbeResultColorParams::default(),
            field_order: None,
            rotation: None,
            closed_captions: Some(true),
            refs: None,
        };
        assert!(
            intel
                .codec_for_format(
                    &conservative,
                    &EncodeFormat::H264,
                    8,
                    None,
                    Some(&captioned_mpeg2)
                )
                .is_none()
        );
        assert!(
            intel
                .codec_for_format(
                    &pinned,
                    &EncodeFormat::H264,
                    8,
                    None,
                    Some(&captioned_mpeg2)
                )
                .is_some()
        );
    }
}
