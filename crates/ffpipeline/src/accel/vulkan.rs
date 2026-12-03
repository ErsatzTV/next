use serde::Serialize;

use crate::ArgVec;
use crate::accel::LibplaceboPad;
use crate::capabilities::vulkan::VulkanCapabilities;
use crate::ffmpeg_info::{FfmpegInfo, KnownHardwareAccel, KnownVideoFilter};
use crate::frame_size::FrameSize;
use crate::hw_accel::{HwAccel, HwDecoder};
use crate::output_settings::VideoFilterOptions;
use crate::pipeline::{
    EncodeFormat, FrameState, FrameSurface, PixelFormat, SurfaceSet, VideoFormat,
};
use crate::probe::ProbeResultVideoStream;
use crate::video_codec::VideoCodec;
use crate::video_filter::{PadFilter, ScaleFilter, ToneMapFilter, VideoFilter, VideoFilterOp};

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
                    && current_state.pixel_format.bit_depth() == 8 =>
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
            _ => video_filter.clone(),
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
        format: &EncodeFormat,
        _bit_depth: u8,
        _video_size: Option<FrameSize>,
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

    #[test]
    fn two_tonemaps_do_not_fuse() {
        let tonemap = LibplaceboVulkan {
            tonemap: true,
            ..Default::default()
        };
        assert!(tonemap.fuse(&tonemap).is_none());
    }
}
