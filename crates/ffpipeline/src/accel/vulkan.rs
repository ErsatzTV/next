use serde::Serialize;

use crate::ArgVec;
use crate::accel::LibplaceboPad;
use crate::capabilities::vulkan::VulkanCapabilities;
use crate::color::FrameColor;
use crate::ffmpeg_info::{FfmpegInfo, KnownHardwareAccel, KnownVideoFilter};
use crate::frame_size::FrameSize;
use crate::hw_accel::{HwAccel, HwDecoder};
use crate::output_settings::{BwdifVulkanOptions, VideoFilterOptions};
use crate::overlay_filter::{FramePoint, OverlayFilter, OverlayKind, OverlayKindOp};
use crate::pipeline::{
    EncodeFormat, FrameState, FrameSurface, PixelFormat, SurfaceSet, VideoFormat,
};
use crate::probe::ProbeResultVideoStream;
use crate::video_codec::VideoCodec;
use crate::video_filter::{
    DeinterlaceFilter, PadFilter, ScaleFilter, ToneMapFilter, VideoFilter, VideoFilterOp,
};

#[derive(Debug, Clone, Serialize)]
pub struct Vulkan {
    pub capabilities: VulkanCapabilities,
}

impl HwAccel for Vulkan {
    fn best_filter(
        &self,
        video_filter: &VideoFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        filter_options: &VideoFilterOptions,
    ) -> VideoFilter {
        // keep overlay inputs in software; uploading for a single pass drops alpha
        if current_state.pixel_format.has_alpha() {
            return video_filter.clone();
        }

        let has_libplacebo = ffmpeg_info.libplacebo_imports_vulkan();
        match video_filter {
            VideoFilter::Scale(ScaleFilter { size, .. }) if has_libplacebo => LibplaceboVulkan {
                shader_cache: filter_options.libplacebo.shader_cache_arg(ffmpeg_info),
                size: *size,
                ..Default::default()
            }
            .into(),
            VideoFilter::Scale(ScaleFilter { size, .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::ScaleVulkan)
                    && current_state.pixel_format.bit_depth() == 8
                    && (ffmpeg_info.capabilities().scale_vulkan_honors_frame_size
                        || !current_state.decoder_frames) =>
            {
                ScaleVulkan { size: *size }.into()
            }
            VideoFilter::ToneMap(ToneMapFilter {
                output_format: format,
                ..
            }) if has_libplacebo => LibplaceboVulkan {
                tonemap: true,
                algorithm: filter_options.libplacebo.tonemapping.clone(),
                shader_cache: filter_options.libplacebo.shader_cache_arg(ffmpeg_info),
                format: Some(vulkan_format(format)),
                ..Default::default()
            }
            .into(),
            VideoFilter::Pad(PadFilter {
                size: Some(output), ..
            }) if has_libplacebo
                && output.width >= current_state.size.width
                && output.height >= current_state.size.height =>
            {
                LibplaceboVulkan {
                    shader_cache: filter_options.libplacebo.shader_cache_arg(ffmpeg_info),
                    pad: Some(LibplaceboPad {
                        input: current_state.size,
                        output: *output,
                    }),
                    ..Default::default()
                }
                .into()
            }
            VideoFilter::Deinterlace(DeinterlaceFilter { .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::BwdifVulkan)
                    && (ffmpeg_info.capabilities().vulkan_temporal_filter_lock_safe
                        || !self.capabilities.decode_dpb_coincide()
                        || !current_state.decoder_frames) =>
            {
                BwdifVulkan {
                    options: filter_options.bwdif_vulkan.clone(),
                }
                .into()
            }
            _ => video_filter.clone(),
        }
    }

    fn best_overlay(
        &self,
        overlay_filter: &OverlayFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        filter_options: &VideoFilterOptions,
    ) -> OverlayFilter {
        match overlay_filter.kind {
            // libplacebo resets SAR with several inputs, stretching anamorphic frames
            OverlayKind::Software(_)
                if ffmpeg_info.libplacebo_imports_vulkan()
                    && ffmpeg_info
                        .has_video_filter_option(&KnownVideoFilter::LibPlacebo, "timing")
                    && !current_state.is_anamorphic =>
            {
                overlay_filter.with_kind(
                    VulkanOverlay {
                        shader_cache: filter_options.libplacebo.shader_cache_arg(ffmpeg_info),
                        format: vulkan_format(&current_state.pixel_format),
                        color: current_state.color,
                    }
                    .into(),
                )
            }
            _ => overlay_filter.clone(),
        }
    }

    // scale_vulkan converts only from RGB
    fn can_convert_pixel_format(
        &self,
        ffmpeg_info: &FfmpegInfo,
        from: &PixelFormat,
        to: &PixelFormat,
    ) -> bool {
        ffmpeg_info.libplacebo_imports_vulkan() && !from.has_alpha() && !to.has_alpha()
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
        match format {
            EncodeFormat::H264 => Some(VideoCodec {
                codec_name: "h264_vulkan",
                options: Vec::new(),
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::Vulkan,
                also_accepts: &[],
            }),
            EncodeFormat::Hevc => Some(VideoCodec {
                codec_name: "hevc_vulkan",
                options: args!["-tag:v", "hvc1"],
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::Vulkan,
                also_accepts: &[],
            }),
            EncodeFormat::Mpeg2Video => None,
        }
    }

    fn format_filter(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        pixel_format: &PixelFormat,
        _state: &FrameState,
    ) -> Option<VideoFilter> {
        Some(
            LibplaceboVulkan {
                format: Some(vulkan_format(pixel_format)),
                ..Default::default()
            }
            .into(),
        )
    }

    fn init_hw_device(&self, _surfaces: &SurfaceSet) -> ArgVec {
        args![
            "-init_hw_device",
            format!("vulkan:{}", self.capabilities.device_index)
        ]
    }

    fn known_accel(&self) -> Option<&KnownHardwareAccel> {
        Some(&KnownHardwareAccel::Vulkan)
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
                args: args!["-hwaccel", "vulkan", "-hwaccel_output_format", "vulkan"],
                surface: FrameSurface::Vulkan,
                filters: Vec::new(),
            })
        } else {
            None
        }
    }
}

fn vulkan_format(format: &PixelFormat) -> PixelFormat {
    match format {
        PixelFormat::Yuv420p10le => PixelFormat::P010,
        PixelFormat::Yuv420p => PixelFormat::Nv12,
        other => *other,
    }
}

#[derive(Debug, Clone, Default)]
pub struct LibplaceboVulkan {
    pub(crate) tonemap: bool,
    pub(crate) algorithm: Option<String>,
    pub(crate) shader_cache: Option<String>,
    pub(crate) size: Option<FrameSize>,
    pub(crate) format: Option<PixelFormat>,
    pub(crate) pad: Option<LibplaceboPad>,
}

impl LibplaceboVulkan {
    /// one pass can tonemap only once, and can't resize after padding
    pub(crate) fn fuse(&self, next: &LibplaceboVulkan) -> Option<LibplaceboVulkan> {
        if self.tonemap && next.tonemap {
            return None;
        }
        if self.pad.is_some() && (next.size.is_some() || next.pad.is_some()) {
            return None;
        }
        let tonemap = if self.tonemap { self } else { next };
        Some(LibplaceboVulkan {
            tonemap: tonemap.tonemap,
            algorithm: tonemap.algorithm.clone(),
            shader_cache: self
                .shader_cache
                .clone()
                .or_else(|| next.shader_cache.clone()),
            size: next.size.or(self.size),
            format: next.format.or(self.format),
            pad: next.pad.or(self.pad),
        })
    }
}

impl VideoFilterOp for LibplaceboVulkan {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.surface = FrameSurface::Vulkan;

        if let Some(format) = self.format {
            state.pixel_format = format;
        }

        if self.tonemap {
            state.apply_tonemap();
        }

        if let Some(size) = &self.size {
            state.size = *size;
            state.set_square_pixels();
        }

        if let Some(pad) = &self.pad {
            state.size = pad.output;
            state.set_square_pixels();
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vulkan)
    }

    fn as_arg(&self) -> Option<String> {
        let mut options = Vec::new();

        match (&self.pad, &self.size) {
            (Some(pad), _) => options.push(pad.as_options()),
            (None, Some(size)) => options.push(format!("w={}:h={}", size.width, size.height)),
            (None, None) => {}
        }

        if self.tonemap {
            options.push(format!(
                "tonemapping={}:colorspace=bt709:color_primaries=bt709:color_trc=bt709",
                self.algorithm.as_deref().unwrap_or("linear")
            ));
        }

        if let Some(format) = &self.format {
            options.push(format!("format={}", format.as_arg()));
        }

        if options.is_empty() {
            return None;
        }

        Some(format!(
            "libplacebo={}{}{}",
            options.join(":"),
            self.shader_cache.as_deref().unwrap_or_default(),
            // libplacebo sets SAR as if it stretched to w:h
            if self.size.is_some() || self.pad.is_some() {
                ",setsar=1"
            } else {
                ""
            },
        ))
    }
}

#[derive(Debug, Clone)]
pub struct VulkanOverlay {
    pub(crate) shader_cache: Option<String>,
    pub(crate) format: PixelFormat,
    pub(crate) color: FrameColor,
}

impl OverlayKindOp for VulkanOverlay {
    fn apply_to(&self, state: &mut FrameState) {
        state.surface = FrameSurface::Vulkan;
        state.pixel_format = self.format;
        state.color.set_full_range(false);
        state.set_square_pixels();
    }

    fn main_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            surface: FrameSurface::Vulkan,
            pixel_format: vulkan_format(&current_state.pixel_format),
            ..current_state.clone()
        }
    }

    fn secondary_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            surface: FrameSurface::Vulkan,
            pixel_format: PixelFormat::Rgba,
            ..current_state.clone()
        }
    }

    fn as_arg(&self, location: Option<FramePoint>) -> Option<String> {
        // like overlay: timing=first (ETV ffmpeg) keeps main's timestamps and end,
        // disable_linear blends in gamma. format: output otherwise follows the overlay input
        let mut options = vec![
            String::from("inputs=2:timing=first"),
            format!("format={}", self.format.as_arg()),
            self.color.to_libplacebo(),
            String::from("range=tv:disable_linear=1"),
            String::from("pos_w='if(idx,iw,ow)':pos_h='if(idx,ih,oh)'"),
        ];
        if let Some(location) = location {
            options.push(format!(
                "pos_x='if(idx,{},0)':pos_y='if(idx,{},0)'",
                location.x, location.y
            ));
        }

        // 8.1.2 libplacebo output has no SAR
        Some(format!(
            "libplacebo={}{},setsar=1",
            options.join(":"),
            self.shader_cache.as_deref().unwrap_or_default()
        ))
    }

    fn configure(&mut self, main: &FrameState) {
        self.format = vulkan_format(&main.pixel_format);
        self.color = main.color;
    }
}

#[derive(Debug, Clone)]
pub struct ScaleVulkan {
    pub(crate) size: Option<FrameSize>,
}

impl VideoFilterOp for ScaleVulkan {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Vulkan;
            state.set_square_pixels();
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vulkan)
    }

    fn as_arg(&self) -> Option<String> {
        self.size
            .as_ref()
            .map(|size| format!("scale_vulkan={}:{},setsar=1", size.width, size.height))
    }
}

#[derive(Debug, Clone)]
pub struct BwdifVulkan {
    pub(crate) options: BwdifVulkanOptions,
}

impl VideoFilterOp for BwdifVulkan {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.is_interlaced = false;
        state.surface = FrameSurface::Vulkan;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Vulkan)
    }

    fn as_arg(&self) -> Option<String> {
        let mode = self.options.mode.as_deref().unwrap_or("0");
        Some(format!("bwdif_vulkan={mode}"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;

    fn ffmpeg_info(libplacebo_options: &[&str]) -> FfmpegInfo {
        let name = KnownVideoFilter::LibPlacebo.to_string();
        FfmpegInfo {
            video_filters: HashSet::from([name.clone()]),
            video_filter_options: HashMap::from([(
                name,
                libplacebo_options.iter().map(|o| (*o).to_owned()).collect(),
            )]),
            ..Default::default()
        }
    }

    fn vulkan() -> Vulkan {
        Vulkan {
            capabilities: VulkanCapabilities {
                device_index: 0,
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                can_import_drm_prime: false,
                decode_dpb_coincide: false,
            },
        }
    }

    #[test]
    fn converts_only_when_libplacebo_imports_vulkan() {
        let convert = |info: &FfmpegInfo| {
            vulkan().can_convert_pixel_format(info, &PixelFormat::P010, &PixelFormat::Nv12)
        };
        assert!(convert(&ffmpeg_info(&["format", "shader_cache"])));
        assert!(!convert(&ffmpeg_info(&["format"])));
    }

    #[test]
    fn format_only_converts_without_scaling() {
        let filter = LibplaceboVulkan {
            format: Some(PixelFormat::P010),
            ..Default::default()
        };
        assert_eq!(filter.as_arg().as_deref(), Some("libplacebo=format=p010"));
    }

    #[test]
    fn tonemap_fuses_with_scale_and_format() {
        let tonemap = LibplaceboVulkan {
            tonemap: true,
            algorithm: Some(String::from("hable")),
            shader_cache: Some(String::from(":shader_cache=/tmp/lp/")),
            format: Some(PixelFormat::Nv12),
            ..Default::default()
        };
        let scale = LibplaceboVulkan {
            size: Some(FrameSize {
                width: 1280,
                height: 720,
            }),
            ..Default::default()
        };
        let fused = tonemap.fuse(&scale).unwrap();
        assert_eq!(
            fused.as_arg().as_deref(),
            Some(
                "libplacebo=w=1280:h=720:tonemapping=hable:colorspace=bt709:color_primaries=bt709:color_trc=bt709:format=nv12:shader_cache=/tmp/lp/,setsar=1"
            )
        );
    }

    fn size(width: u32, height: u32) -> FrameSize {
        FrameSize { width, height }
    }

    #[test]
    fn scale_and_pad_render_in_one_pass() {
        let filter = LibplaceboVulkan {
            size: Some(size(1440, 1080)),
            pad: Some(LibplaceboPad {
                input: size(1440, 1080),
                output: size(1920, 1080),
            }),
            format: Some(PixelFormat::Nv12),
            ..Default::default()
        };
        assert_eq!(
            filter.as_arg().as_deref(),
            Some(
                "libplacebo=w=1920:h=1080:pos_x=240:pos_y=0:pos_w=1440:pos_h=1080:fillcolor=black:format=nv12,setsar=1"
            )
        );
    }

    #[test]
    fn padded_pass_fuses_format_but_not_resize() {
        let padded = LibplaceboVulkan {
            pad: Some(LibplaceboPad {
                input: size(1440, 1080),
                output: size(1920, 1080),
            }),
            ..Default::default()
        };
        let format = LibplaceboVulkan {
            format: Some(PixelFormat::P010),
            ..Default::default()
        };
        let scale = LibplaceboVulkan {
            size: Some(size(1280, 720)),
            ..Default::default()
        };
        assert!(padded.fuse(&format).is_some_and(|f| f.pad.is_some()));
        assert!(padded.fuse(&scale).is_none());
    }

    fn deinterlace_on(info: &FfmpegInfo, options: &VideoFilterOptions) -> VideoFilter {
        use crate::color::FrameColor;
        use crate::pipeline::HdrFormat;
        use crate::video_filter::{SoftwareDeinterlaceFilter, SoftwareDeinterlaceOptions};

        let state = FrameState {
            size: size(720, 480),
            is_anamorphic: false,
            is_interlaced: true,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::Vulkan,
            pixel_format: PixelFormat::Nv12,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        };
        let sw_deinterlace = VideoFilter::Deinterlace(DeinterlaceFilter {
            filter: SoftwareDeinterlaceFilter::Bwdif(Default::default()),
            options: SoftwareDeinterlaceOptions::default(),
            input_is_interlaced: true,
        });
        vulkan().best_filter(&sw_deinterlace, info, &state, options)
    }

    #[test]
    fn deinterlaces_with_bwdif_vulkan() {
        let info = FfmpegInfo {
            video_filters: HashSet::from([KnownVideoFilter::BwdifVulkan.to_string()]),
            ..Default::default()
        };
        let filter = deinterlace_on(&info, &VideoFilterOptions::default());
        assert!(matches!(filter, VideoFilter::BwdifVulkan(_)));
        assert_eq!(filter.as_arg().as_deref(), Some("bwdif_vulkan=0"));

        let options = VideoFilterOptions {
            bwdif_vulkan: BwdifVulkanOptions {
                mode: Some(String::from("send_field")),
            },
            ..Default::default()
        };
        let filter = deinterlace_on(&info, &options);
        assert_eq!(filter.as_arg().as_deref(), Some("bwdif_vulkan=send_field"));
    }

    #[test]
    fn deinterlaces_in_software_without_bwdif_vulkan() {
        let filter = deinterlace_on(&FfmpegInfo::default(), &VideoFilterOptions::default());
        assert!(matches!(filter, VideoFilter::Deinterlace(_)));
    }

    #[test]
    fn overlay_places_only_the_secondary_input() {
        let overlay = VulkanOverlay {
            shader_cache: Some(String::from(":shader_cache=/tmp/lp/")),
            format: PixelFormat::Nv12,
            color: FrameColor::bt709(),
        };
        assert_eq!(
            overlay.as_arg(Some(FramePoint { x: 40, y: 20 })).as_deref(),
            Some(
                "libplacebo=inputs=2:timing=first:format=nv12:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:disable_linear=1:pos_w='if(idx,iw,ow)':pos_h='if(idx,ih,oh)':pos_x='if(idx,40,0)':pos_y='if(idx,20,0)':shader_cache=/tmp/lp/,setsar=1"
            )
        );
    }

    #[test]
    fn two_tonemaps_do_not_fuse() {
        let tonemap = LibplaceboVulkan {
            tonemap: true,
            ..Default::default()
        };
        assert!(tonemap.fuse(&tonemap).is_none());
    }

    #[test]
    fn conservative_build_gates_bwdif_vulkan_on_coincide_decoder_frames_and_scale_vulkan() {
        let mut coincide_vk = vulkan();
        coincide_vk.capabilities.decode_dpb_coincide = true;
        let dedicated_vk = vulkan();

        let conservative = FfmpegInfo {
            video_filters: HashSet::from([
                KnownVideoFilter::BwdifVulkan.to_string(),
                KnownVideoFilter::ScaleVulkan.to_string(),
            ]),
            ..Default::default()
        };
        let pinned = FfmpegInfo {
            capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
            ..conservative.clone()
        };

        let mut decoder_state = FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: true,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::Vulkan,
            pixel_format: PixelFormat::Nv12,
            color: FrameColor::default(),
            hdr_format: crate::pipeline::HdrFormat::None,
            rotation: None,
            decoder_frames: true,
            sar_written: false,
        };
        let deint = VideoFilter::Deinterlace(DeinterlaceFilter {
            input_is_interlaced: true,
            filter: crate::video_filter::SoftwareDeinterlaceFilter::Yadif(Default::default()),
            options: crate::video_filter::SoftwareDeinterlaceOptions::default(),
        });
        let scale = VideoFilter::Scale(ScaleFilter {
            size: Some(FrameSize {
                width: 1280,
                height: 720,
            }),
            scaling_mode: crate::output_settings::ScalingMode::ScaleAndPad,
            flags: None,
            input_is_anamorphic: false,
        });
        let opts = VideoFilterOptions::default();

        assert!(matches!(
            coincide_vk.best_filter(&deint, &conservative, &decoder_state, &opts),
            VideoFilter::Deinterlace(_)
        ));
        assert!(matches!(
            coincide_vk.best_filter(&deint, &pinned, &decoder_state, &opts),
            VideoFilter::BwdifVulkan(_)
        ));
        assert!(matches!(
            dedicated_vk.best_filter(&deint, &conservative, &decoder_state, &opts),
            VideoFilter::BwdifVulkan(_)
        ));
        assert!(matches!(
            dedicated_vk.best_filter(&scale, &conservative, &decoder_state, &opts),
            VideoFilter::Scale(_)
        ));
        assert!(matches!(
            dedicated_vk.best_filter(&scale, &pinned, &decoder_state, &opts),
            VideoFilter::ScaleVulkan(_)
        ));

        decoder_state.decoder_frames = false;
        assert!(matches!(
            coincide_vk.best_filter(&deint, &conservative, &decoder_state, &opts),
            VideoFilter::BwdifVulkan(_)
        ));
        assert!(matches!(
            dedicated_vk.best_filter(&scale, &conservative, &decoder_state, &opts),
            VideoFilter::ScaleVulkan(_)
        ));
    }
}
