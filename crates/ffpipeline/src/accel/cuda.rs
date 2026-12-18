use serde::Serialize;

use crate::ArgVec;
use crate::capabilities::nvidia::NvidiaCapabilities;
use crate::capabilities::vulkan::VulkanCapabilities;
use crate::error::FFPipelineError;
use crate::ffmpeg_info::{FfmpegInfo, KnownHardwareAccel, KnownVideoFilter};
use crate::filter_chain::PipelineFilter;
use crate::frame_size::FrameSize;
use crate::hw_accel::{HwAccel, HwDecoder};
use crate::output_settings::{BwdifCudaOptions, VideoFilterOptions, YadifCudaOptions};
use crate::overlay_filter::{FramePoint, OverlayFilter, OverlayKind, OverlayKindOp};
use crate::pipeline::{
    EncodeFormat, FrameState, FrameSurface, HdrFormat, PixelFormat, SurfaceSet, VideoFormat,
};
use crate::probe::ProbeResultVideoStream;
use crate::video_codec::VideoCodec;
use crate::video_filter::{
    DeinterlaceFilter, PadFilter, ScaleFilter, ToneMapFilter, TransposeDir, TransposeFilter,
    VideoFilter, VideoFilterOp,
};

#[derive(Debug, Clone, Serialize)]
pub struct Cuda {
    pub capabilities: NvidiaCapabilities,
    pub vulkan_capabilities: Option<VulkanCapabilities>,
}

impl Cuda {
    pub fn new(
        capabilities: NvidiaCapabilities,
        vulkan_capabilities: Option<VulkanCapabilities>,
    ) -> Cuda {
        Cuda {
            capabilities,
            vulkan_capabilities,
        }
    }

    /// Vulkan (HDR tone mapping) only needs the device UUID, so it runs alongside the
    /// slower CUDA probe.
    pub fn probe() -> Result<Cuda, FFPipelineError> {
        let vulkan = std::thread::spawn(NvidiaCapabilities::probe_vulkan);
        let capabilities = NvidiaCapabilities::probe();
        // join even if CUDA failed, so the thread never outlives this call
        let vulkan = vulkan.join().unwrap_or_else(|_| {
            Err(FFPipelineError::VulkanCapabilitiesError(
                "Vulkan probe panicked".into(),
            ))
        });

        let capabilities = capabilities?;
        log::debug!("detected NVIDIA capabilities: {capabilities:?}");
        let vulkan_capabilities = vulkan
            .inspect_err(|e| log::debug!("Vulkan unavailable for CUDA tonemapping: {e}"))
            .ok();

        Ok(Cuda::new(capabilities, vulkan_capabilities))
    }

    fn can_vulkan_decode(&self, video_stream: &ProbeResultVideoStream) -> bool {
        self.vulkan_capabilities.as_ref().is_some_and(|vk| {
            video_stream
                .codec
                .parse::<VideoFormat>()
                .is_ok_and(|f| vk.can_decode(&f, &PixelFormat::parse(&video_stream.pix_fmt)))
        })
    }
}

impl HwAccel for Cuda {
    fn best_filter(
        &self,
        video_filter: &VideoFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        filter_options: &VideoFilterOptions,
    ) -> VideoFilter {
        match video_filter {
            VideoFilter::Scale(ScaleFilter { size, .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::ScaleCuda)
                    && !current_state.pixel_format.has_alpha() =>
            {
                ScaleCuda {
                    format: None,
                    size: *size,
                }
                .into()
            }
            VideoFilter::Pad(PadFilter { size, .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::PadCuda)
                    && pad_cuda_supports_pixel_format(
                        current_state.pixel_format,
                        ffmpeg_info.capabilities().cuda_pad_extended_formats,
                    ) =>
            {
                PadCuda { size: *size }.into()
            }
            VideoFilter::ToneMap(ToneMapFilter {
                output_format: format,
                ..
            }) if current_state.hdr_format != HdrFormat::None
                && current_state.surface == FrameSurface::Vulkan =>
            {
                LibplaceboCuda {
                    algorithm: filter_options.libplacebo.tonemapping.clone(),
                    shader_cache: filter_options.libplacebo.shader_cache_arg(ffmpeg_info),
                    format: match format {
                        PixelFormat::Yuv420p10le => PixelFormat::P010,
                        _ => PixelFormat::Nv12,
                    },
                    input_size: current_state.size,
                    size: None,
                }
                .into()
            }
            VideoFilter::Deinterlace(DeinterlaceFilter { .. }) => {
                let best_cuda_filter = ffmpeg_info
                    .find_best_fit(&[KnownVideoFilter::YadifCuda, KnownVideoFilter::BwdifCuda])
                    .and_then(|known_filter| {
                        CudaDeinterlaceFilter::load(known_filter, filter_options).ok()
                    });

                if let Some(best_cuda_filter) = best_cuda_filter {
                    return DeinterlaceCuda {
                        filter: best_cuda_filter,
                    }
                    .into();
                }

                video_filter.clone()
            }
            VideoFilter::Transpose(TransposeFilter { dir: Some(dir), .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::TransposeCuda) =>
            {
                TransposeCuda { dir: *dir }.into()
            }
            _ => video_filter.clone(),
        }
    }

    fn best_overlay(
        &self,
        overlay_filter: &OverlayFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        _filter_options: &VideoFilterOptions,
    ) -> OverlayFilter {
        match overlay_filter.kind {
            OverlayKind::Software(_)
                if ffmpeg_info.capabilities().hw_overlay_honors_visible_size
                    && ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayCuda) =>
            {
                let main_pixel_format = if ffmpeg_info.overlay_cuda_supports_nv12_and_p010() {
                    match current_state.pixel_format {
                        PixelFormat::Nv12 | PixelFormat::Yuv420p | PixelFormat::P010 => {
                            Some(current_state.pixel_format)
                        }
                        pf if pf.bit_depth() == 8 => Some(PixelFormat::Nv12),
                        pf if pf.bit_depth() == 10 => Some(PixelFormat::P010),
                        _ => None,
                    }
                } else if current_state.pixel_format.bit_depth() == 8 {
                    // upstream overlay_cuda only accepts yuva420p on a yuv420p main
                    Some(PixelFormat::Yuv420p)
                } else {
                    None
                };

                match main_pixel_format {
                    Some(main_pixel_format) => overlay_filter
                        .with_kind(OverlayKind::Cuda(CudaOverlay { main_pixel_format })),
                    None => overlay_filter.clone(),
                }
            }
            _ => overlay_filter.clone(),
        }
    }

    fn can_decode(&self, codec: &str, _profile: &str, pixel_format: &PixelFormat) -> bool {
        codec
            .parse::<VideoFormat>()
            .is_ok_and(|f| self.capabilities.can_decode(&f, pixel_format))
    }

    fn can_encode(&self, format: &EncodeFormat, bit_depth: u8) -> bool {
        self.capabilities
            .can_encode(&VideoFormat::from(*format), bit_depth)
    }

    fn codec_for_format(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        format: &EncodeFormat,
        _bit_depth: u8,
        _video_size: Option<FrameSize>,
        _video_stream: Option<&ProbeResultVideoStream>,
    ) -> Option<VideoCodec> {
        // nvenc's default delay (surfaces - 1, 15 with B-frames) pins that many upstream
        // frames in VRAM; below 2, Pascal 4K HEVC loses throughput
        match format {
            EncodeFormat::H264 => Some(VideoCodec {
                codec_name: "h264_nvenc",
                options: args!["-delay", "2"],
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::Cuda,
                also_accepts: &[PixelFormat::Yuv420p],
            }),
            EncodeFormat::Hevc => Some(VideoCodec {
                codec_name: "hevc_nvenc",
                options: args!["-delay", "2", "-tag:v", "hvc1"],
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::Cuda,
                also_accepts: &[PixelFormat::Yuv420p],
            }),
            EncodeFormat::Mpeg2Video => None,
        }
    }

    fn encoder_gop_options(&self, codec: &VideoCodec, gop_frames: u32, b_frames: bool) -> ArgVec {
        let format = match codec.codec_name {
            "h264_nvenc" => VideoFormat::H264,
            "hevc_nvenc" => VideoFormat::Hevc,
            _ => return Vec::new(),
        };

        let mut options = Vec::new();
        if format == VideoFormat::Hevc {
            let b_ref_mode = if b_frames && self.capabilities.b_frame_ref_mode(&format) {
                "1"
            } else {
                "0"
            };
            options.extend(args!["-b_ref_mode", b_ref_mode]);
        }

        // nvenc needs gop > bf + 1; the preset's bf is unknown but <= the device max
        if b_frames && gop_frames <= self.capabilities.max_b_frames(&format) + 1 {
            options.extend(args!["-bf", format!("{}", gop_frames.saturating_sub(2))]);
        }

        options
    }

    fn format_filter(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        pixel_format: &PixelFormat,
        _state: &FrameState,
    ) -> Option<VideoFilter> {
        Some(
            FormatCuda {
                format: *pixel_format,
            }
            .into(),
        )
    }

    // alpha uploads land as yuva420p, which scale_cuda rejects as input
    fn can_convert_pixel_format(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        from: &PixelFormat,
        _to: &PixelFormat,
    ) -> bool {
        !from.has_alpha()
    }

    fn init_hw_device(&self, surfaces: &SurfaceSet) -> ArgVec {
        if surfaces.contains(&FrameSurface::Vulkan) {
            args![
                "-init_hw_device",
                "cuda=nv",
                "-init_hw_device",
                "vulkan=vk@nv",
                "-filter_hw_device",
                "vk"
            ]
        } else {
            args!["-init_hw_device", "cuda"]
        }
    }

    fn known_accel(&self) -> Option<&KnownHardwareAccel> {
        Some(&KnownHardwareAccel::Cuda)
    }

    fn make_decoder(
        &self,
        ffmpeg_info: &FfmpegInfo,
        video_stream: &ProbeResultVideoStream,
    ) -> Option<HwDecoder> {
        if self.can_decode(
            &video_stream.codec,
            &video_stream.profile,
            &PixelFormat::parse(&video_stream.pix_fmt),
        ) {
            let is_vulkan_hdr = (video_stream.color_params.is_hdr()
                || video_stream.dv_profile == Some(5))
                && ffmpeg_info.has_hw_accel(&KnownHardwareAccel::Vulkan)
                && ffmpeg_info.libplacebo_imports_vulkan()
                && self.can_vulkan_decode(video_stream);

            let decoder = if is_vulkan_hdr {
                HwDecoder {
                    args: args![
                        "-hwaccel",
                        KnownHardwareAccel::Vulkan,
                        "-hwaccel_output_format",
                        KnownHardwareAccel::Vulkan,
                    ],
                    surface: FrameSurface::Vulkan,
                    // can't work around fallback to software decode with HDR
                    filters: Vec::new(),
                }
            } else {
                HwDecoder {
                    args: args![
                        "-hwaccel",
                        KnownHardwareAccel::Cuda,
                        "-hwaccel_output_format",
                        KnownHardwareAccel::Cuda,
                    ],
                    surface: FrameSurface::Cuda,
                    filters: vec![PipelineFilter::Video(HwUploadCudaWorkaround.into())],
                }
            };

            Some(decoder)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct ScaleCuda {
    pub(crate) format: Option<PixelFormat>,
    pub(crate) size: Option<FrameSize>,
}

impl VideoFilterOp for ScaleCuda {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Cuda;
            state.set_square_pixels();
        }

        if let Some(format) = &self.format {
            state.pixel_format = *format;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Cuda)
    }

    fn as_arg(&self) -> Option<String> {
        if let Some(size) = &self.size {
            let format = self
                .format
                .as_ref()
                .map_or(String::new(), |f| format!(":format={}", f.as_arg()));

            Some(format!(
                "scale_cuda={}:{}{},setsar=1",
                size.width, size.height, format
            ))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct PadCuda {
    pub(crate) size: Option<FrameSize>,
}

fn pad_cuda_supports_pixel_format(pixel_format: PixelFormat, extended: bool) -> bool {
    let stock_supported = matches!(
        pixel_format,
        PixelFormat::Yuv420p
            | PixelFormat::Yuv444p
            | PixelFormat::Yuva420p
            | PixelFormat::Yuva444p
            | PixelFormat::Nv12
    );
    stock_supported
        || (extended
            && matches!(
                pixel_format,
                PixelFormat::Yuv422p
                    | PixelFormat::Nv16
                    | PixelFormat::Yuv420p10le
                    | PixelFormat::Yuv422p10le
                    | PixelFormat::Yuv444p10le
                    | PixelFormat::Yuv444p16le
                    | PixelFormat::P010
                    | PixelFormat::P210
                    | PixelFormat::P016
                    | PixelFormat::P216
            ))
}

impl VideoFilterOp for PadCuda {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Cuda;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Cuda)
    }

    fn as_arg(&self) -> Option<String> {
        self.size.as_ref().map(|s| {
            format!(
                "pad_cuda={}:{}:-1:-1:color=black,setsar=1",
                s.width, s.height
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct FormatCuda {
    pub(crate) format: PixelFormat,
}

impl VideoFilterOp for FormatCuda {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.format;
        state.surface = FrameSurface::Cuda;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Cuda)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("scale_cuda=format={}", self.format.as_arg()))
    }
}

#[derive(Debug, Clone)]
pub struct HwUploadCudaWorkaround;

impl VideoFilterOp for HwUploadCudaWorkaround {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        // we always need to keep this filter
        Some(self.clone().into())
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.surface = FrameSurface::Cuda;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        // saying cuda because we don't want the pipeline to download before uploading
        Some(FrameSurface::Cuda)
    }

    fn as_arg(&self) -> Option<String> {
        Some(String::from("hwupload"))
    }
}

#[derive(Debug, Clone)]
pub struct LibplaceboCuda {
    /// algorithm to use for tonemapping
    pub(crate) algorithm: Option<String>,
    pub(crate) shader_cache: Option<String>,
    pub(crate) format: PixelFormat,
    /// frame size entering the filter, used to decide whether fusing a scale is worthwhile
    pub(crate) input_size: FrameSize,
    pub(crate) size: Option<FrameSize>,
}

impl VideoFilterOp for LibplaceboCuda {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.format;
        state.apply_tonemap();
        state.surface = FrameSurface::Cuda;

        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Cuda;
            state.set_square_pixels();
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vulkan)
    }

    fn as_arg(&self) -> Option<String> {
        let vulkan_format = match &self.format {
            PixelFormat::P010 => PixelFormat::P016,
            _ => PixelFormat::Nv12,
        };

        let cuda_format = match vulkan_format {
            PixelFormat::P016 => ",scale_cuda=format=p010",
            _ => "",
        };

        let (size, setsar) = match &self.size {
            Some(size) => (format!(":w={}:h={}", size.width, size.height), ",setsar=1"),
            None => (String::new(), ""),
        };

        Some(format!(
            "libplacebo=tonemapping={}:colorspace=bt709:color_primaries=bt709:color_trc=bt709:format={}{}{},hwupload=derive_device=cuda{}{}",
            self.algorithm.as_deref().unwrap_or("linear"),
            vulkan_format.as_arg(),
            size,
            self.shader_cache.as_deref().unwrap_or_default(),
            cuda_format,
            setsar
        ))
    }
}

#[derive(Debug, Clone)]
pub struct DeinterlaceCuda {
    pub(crate) filter: CudaDeinterlaceFilter,
}

#[derive(Debug, Clone)]
pub enum CudaDeinterlaceFilter {
    Bwdif(BwdifCudaOptions),
    Yadif(YadifCudaOptions),
}

impl CudaDeinterlaceFilter {
    fn load(
        known_filter: &KnownVideoFilter,
        filter_options: &VideoFilterOptions,
    ) -> Result<CudaDeinterlaceFilter, String> {
        match known_filter {
            KnownVideoFilter::BwdifCuda => Ok(CudaDeinterlaceFilter::Bwdif(
                filter_options.bwdif_cuda.clone(),
            )),
            KnownVideoFilter::YadifCuda => Ok(CudaDeinterlaceFilter::Yadif(
                filter_options.yadif_cuda.clone(),
            )),
            _ => Err(format!("Unknown cuda deinterlace filter: {}", known_filter)),
        }
    }
}

impl VideoFilterOp for DeinterlaceCuda {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.is_interlaced = false;
        state.surface = FrameSurface::Cuda;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Cuda)
    }

    fn as_arg(&self) -> Option<String> {
        match &self.filter {
            CudaDeinterlaceFilter::Bwdif(options) => {
                let mode = options.mode.as_deref().unwrap_or("0");
                Some(format!("bwdif_cuda={mode}"))
            }
            CudaDeinterlaceFilter::Yadif(options) => {
                let mode = options.mode.as_deref().unwrap_or("0");
                Some(format!("yadif_cuda={mode}"))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct CudaOverlay {
    pub(crate) main_pixel_format: PixelFormat,
}

impl OverlayKindOp for CudaOverlay {
    // overlay_cuda outputs the main input format
    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.main_pixel_format;
        state.surface = FrameSurface::Cuda;
    }

    fn main_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            pixel_format: self.main_pixel_format,
            surface: FrameSurface::Cuda,
            ..current_state.clone()
        }
    }

    fn secondary_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            pixel_format: PixelFormat::Yuva420p,
            surface: FrameSurface::Cuda,
            ..current_state.clone()
        }
    }

    fn as_arg(&self, location: Option<FramePoint>) -> Option<String> {
        if let Some(location) = location {
            Some(format!("overlay_cuda=x={}:y={}", location.x, location.y))
        } else {
            Some(String::from("overlay_cuda=x=(W-w)/2:y=(H-h)/2"))
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransposeCuda {
    pub(crate) dir: TransposeDir,
}

impl VideoFilterOp for TransposeCuda {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.apply_rotation();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Cuda)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("transpose_cuda={}", self.dir as u32))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::capabilities::nvidia::EncoderCapability;

    fn cuda(max_b_frames: u32) -> Cuda {
        let encoder = EncoderCapability {
            bit_depths: vec![8],
            b_frame_ref_mode: true,
            max_b_frames,
        };
        Cuda::new(
            NvidiaCapabilities {
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::from([
                    (VideoFormat::H264, encoder.clone()),
                    (VideoFormat::Hevc, encoder),
                ]),
                device_uuid: None,
                encode_probe_error: None,
            },
            None,
        )
    }

    fn hdr_hevc_stream() -> ProbeResultVideoStream {
        ProbeResultVideoStream {
            stream_index: 0,
            codec: String::from("hevc"),
            codec_type: crate::probe::CodecType::Video,
            dv_profile: None,
            profile: String::from("Main 10"),
            height: Some(2160),
            width: Some(3840),
            frame_rate: Default::default(),
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            pix_fmt: String::from("yuv420p10le"),
            color_params: crate::probe::ProbeResultColorParams {
                color_transfer: Some(String::from("smpte2084")),
                ..Default::default()
            },
            field_order: None,
            rotation: None,
            closed_captions: None,
            refs: None,
        }
    }

    fn hdr_decode_surface(libplacebo_options: &[&str]) -> FrameSurface {
        let decoders = HashMap::from([(VideoFormat::Hevc, vec![8, 10])]);
        let cuda = Cuda::new(
            NvidiaCapabilities {
                supported_decoders: decoders.clone(),
                supported_encoders: HashMap::new(),
                device_uuid: None,
                encode_probe_error: None,
            },
            Some(VulkanCapabilities {
                device_index: 0,
                supported_decoders: decoders,
                supported_encoders: HashMap::new(),
                can_import_drm_prime: false,
                decode_dpb_coincide: false,
            }),
        );
        let libplacebo = KnownVideoFilter::LibPlacebo.to_string();
        let ffmpeg_info = FfmpegInfo {
            hwaccels: std::collections::HashSet::from([KnownHardwareAccel::Vulkan.to_string()]),
            video_filters: std::collections::HashSet::from([libplacebo.clone()]),
            video_filter_options: HashMap::from([(
                libplacebo,
                libplacebo_options.iter().map(|o| (*o).to_owned()).collect(),
            )]),
            ..Default::default()
        };
        cuda.make_decoder(&ffmpeg_info, &hdr_hevc_stream())
            .unwrap()
            .surface
    }

    #[test]
    fn hdr_decodes_with_vulkan_only_when_libplacebo_imports_it() {
        assert_eq!(hdr_decode_surface(&["shader_cache"]), FrameSurface::Vulkan);
        assert_eq!(hdr_decode_surface(&[]), FrameSurface::Cuda);
    }

    fn gop_options(cuda: &Cuda, format: EncodeFormat, gop: u32, b_frames: bool) -> Vec<String> {
        let codec = cuda
            .codec_for_format(&FfmpegInfo::default(), &format, 8, None, None)
            .unwrap();
        cuda.encoder_gop_options(&codec, gop, b_frames)
            .iter()
            .map(|a| a.to_string())
            .collect()
    }

    #[test]
    fn gop_too_short_for_max_b_frames_limits_b_frames() {
        let cuda = cuda(4);
        assert_eq!(
            gop_options(&cuda, EncodeFormat::H264, 2, true),
            ["-bf", "0"]
        );
        assert_eq!(
            gop_options(&cuda, EncodeFormat::Hevc, 4, true),
            ["-b_ref_mode", "1", "-bf", "2"]
        );
        assert_eq!(
            gop_options(&cuda, EncodeFormat::H264, 5, true),
            ["-bf", "3"]
        );
    }

    #[test]
    fn gop_with_room_for_max_b_frames_keeps_preset() {
        let cuda = cuda(4);
        assert!(gop_options(&cuda, EncodeFormat::H264, 6, true).is_empty());
        assert!(gop_options(&cuda, EncodeFormat::H264, 48, true).is_empty());
        assert_eq!(
            gop_options(&cuda, EncodeFormat::Hevc, 48, true),
            ["-b_ref_mode", "1"]
        );
    }

    #[test]
    fn b_frames_disabled_disables_b_ref_mode_and_skips_gop_clamp() {
        let cuda = cuda(4);
        assert!(gop_options(&cuda, EncodeFormat::H264, 2, false).is_empty());
        assert_eq!(
            gop_options(&cuda, EncodeFormat::Hevc, 2, false),
            ["-b_ref_mode", "0"]
        );
        assert_eq!(
            gop_options(&cuda, EncodeFormat::Hevc, 48, false),
            ["-b_ref_mode", "0"]
        );
    }

    fn overlay_ffmpeg_info(options: &[&str]) -> FfmpegInfo {
        let overlay = KnownVideoFilter::OverlayCuda.to_string();
        FfmpegInfo {
            capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
            video_filters: std::collections::HashSet::from([overlay.clone()]),
            video_filter_options: HashMap::from([(
                overlay,
                options.iter().map(|o| (*o).to_owned()).collect(),
            )]),
            ..Default::default()
        }
    }

    fn frame_state(surface: FrameSurface, pixel_format: PixelFormat) -> FrameState {
        FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface,
            pixel_format,
            color: Default::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    fn test_overlay() -> OverlayFilter {
        OverlayFilter {
            kind: crate::overlay_filter::SoftwareOverlay::default().into(),
            secondary: Vec::new(),
            secondary_initial_state: frame_state(FrameSurface::System, PixelFormat::Rgba),
            secondary_source: crate::overlay_filter::OverlaySource::Graphics(0),
            location: None,
        }
    }

    fn test_state(pixel_format: PixelFormat) -> FrameState {
        frame_state(FrameSurface::Cuda, pixel_format)
    }

    #[test]
    fn unpatched_overlay_cuda_forces_yuv420p_and_rejects_10bit() {
        let cuda = cuda(4);
        let info = overlay_ffmpeg_info(&[]);
        let opts = VideoFilterOptions::default();

        let nv12 = cuda.best_overlay(
            &test_overlay(),
            &info,
            &test_state(PixelFormat::Nv12),
            &opts,
        );
        assert!(matches!(
            nv12.kind,
            OverlayKind::Cuda(CudaOverlay {
                main_pixel_format: PixelFormat::Yuv420p
            })
        ));

        let p010 = cuda.best_overlay(
            &test_overlay(),
            &info,
            &test_state(PixelFormat::P010),
            &opts,
        );
        assert!(matches!(p010.kind, OverlayKind::Software(_)));
    }

    #[test]
    fn patched_overlay_cuda_keeps_nv12_and_p010() {
        let cuda = cuda(4);
        let info = overlay_ffmpeg_info(&["alpha_format"]);
        let opts = VideoFilterOptions::default();

        let nv12 = cuda.best_overlay(
            &test_overlay(),
            &info,
            &test_state(PixelFormat::Nv12),
            &opts,
        );
        assert!(matches!(
            nv12.kind,
            OverlayKind::Cuda(CudaOverlay {
                main_pixel_format: PixelFormat::Nv12
            })
        ));

        let p010 = cuda.best_overlay(
            &test_overlay(),
            &info,
            &test_state(PixelFormat::P010),
            &opts,
        );
        assert!(matches!(
            p010.kind,
            OverlayKind::Cuda(CudaOverlay {
                main_pixel_format: PixelFormat::P010
            })
        ));

        let yuv420p10 = cuda.best_overlay(
            &test_overlay(),
            &info,
            &test_state(PixelFormat::Yuv420p10le),
            &opts,
        );
        assert!(matches!(
            yuv420p10.kind,
            OverlayKind::Cuda(CudaOverlay {
                main_pixel_format: PixelFormat::P010
            })
        ));
    }

    #[test]
    fn pad_cuda_supports_8bit_and_10bit_formats() {
        let cuda = cuda(4);
        let info = FfmpegInfo {
            capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
            video_filters: std::collections::HashSet::from([KnownVideoFilter::PadCuda.to_string()]),
            ..Default::default()
        };
        let opts = VideoFilterOptions::default();
        let pad = VideoFilter::Pad(PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: crate::output_settings::ScalingMode::ScaleAndPad,
        });

        for pf in [
            PixelFormat::Nv12,
            PixelFormat::Yuv420p,
            PixelFormat::P010,
            PixelFormat::P016,
            PixelFormat::Yuv420p10le,
        ] {
            let result = cuda.best_filter(&pad, &info, &test_state(pf), &opts);
            assert!(
                matches!(result, VideoFilter::PadCuda(_)),
                "expected PadCuda for {pf:?}"
            );
        }

        for pf in [PixelFormat::Yuv420p12le, PixelFormat::Yuva420p10le] {
            let result = cuda.best_filter(&pad, &info, &test_state(pf), &opts);
            assert!(
                matches!(result, VideoFilter::Pad(_)),
                "expected software Pad fallback for {pf:?}"
            );
        }
    }

    #[test]
    fn conservative_pad_cuda_restricts_to_stock_formats() {
        let cuda = cuda(4);
        let conservative = FfmpegInfo {
            video_filters: std::collections::HashSet::from([KnownVideoFilter::PadCuda.to_string()]),
            ..Default::default()
        };
        let opts = VideoFilterOptions::default();
        let pad = VideoFilter::Pad(PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: crate::output_settings::ScalingMode::ScaleAndPad,
        });

        for pf in [
            PixelFormat::Yuv420p,
            PixelFormat::Yuv444p,
            PixelFormat::Yuva420p,
            PixelFormat::Yuva444p,
            PixelFormat::Nv12,
        ] {
            assert!(
                matches!(
                    cuda.best_filter(&pad, &conservative, &test_state(pf), &opts),
                    VideoFilter::PadCuda(_)
                ),
                "expected stock PadCuda for {pf:?}"
            );
        }

        for pf in [
            PixelFormat::Yuv422p,
            PixelFormat::Nv16,
            PixelFormat::P010,
            PixelFormat::Yuv420p10le,
            PixelFormat::Bgra,
        ] {
            assert!(
                matches!(
                    cuda.best_filter(&pad, &conservative, &test_state(pf), &opts),
                    VideoFilter::Pad(_)
                ),
                "expected software Pad fallback for {pf:?} on conservative build"
            );
        }
    }

    #[test]
    fn conservative_overlay_cuda_falls_back_to_software() {
        let cuda = cuda(4);
        let mut conservative = overlay_ffmpeg_info(&["alpha_format"]);
        conservative.capabilities = crate::ffmpeg_info::FfmpegCapabilities::conservative();
        let opts = VideoFilterOptions::default();

        for pf in [PixelFormat::Nv12, PixelFormat::Yuv420p, PixelFormat::P010] {
            let result = cuda.best_overlay(&test_overlay(), &conservative, &test_state(pf), &opts);
            assert!(
                matches!(result.kind, OverlayKind::Software(_)),
                "expected software overlay for {pf:?} without hw_overlay_honors_visible_size"
            );
        }
    }
}
