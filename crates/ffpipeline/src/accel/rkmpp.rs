use serde::Serialize;

use crate::ArgVec;
use crate::capabilities::rkmpp::RkmppCapabilities;
use crate::ffmpeg_info::{FfmpegInfo, KnownHardwareAccel, KnownVideoFilter};
use crate::frame_size::FrameSize;
use crate::hw_accel::{HwAccel, HwDecoder};
use crate::output_settings::VideoFilterOptions;
use crate::pipeline::{
    EncodeFormat, FrameState, FrameSurface, HwPixelFormat, PixelFormat, SurfaceSet, VideoFormat,
};
use crate::probe::ProbeResultVideoStream;
use crate::video_codec::VideoCodec;
use crate::video_filter::{ScaleFilter, VideoFilter, VideoFilterOp};

#[derive(Debug, Clone, Serialize)]
pub struct Rkmpp {
    pub capabilities: RkmppCapabilities,
}

impl HwAccel for Rkmpp {
    fn best_filter(
        &self,
        video_filter: &VideoFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        _filter_options: &VideoFilterOptions,
    ) -> VideoFilter {
        match video_filter {
            VideoFilter::Scale(ScaleFilter { size, .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::ScaleRkrga)
                    && current_state.pixel_format.bit_depth() == 8 =>
            {
                ScaleRkrga { size: *size }.into()
            }
            _ => video_filter.clone(),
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
        ffmpeg_info: &FfmpegInfo,
        format: &EncodeFormat,
        bit_depth: u8,
        _video_size: Option<FrameSize>,
        _video_stream: Option<&ProbeResultVideoStream>,
    ) -> Option<VideoCodec> {
        // Without 0043, async MPP encoding misplaces forced keyframes; low_delay keeps them exact.
        let options = if ffmpeg_info.capabilities().rkmpp_forced_idr_exact {
            Vec::new()
        } else {
            args!["-flags", "low_delay"]
        };

        match (format, bit_depth) {
            (EncodeFormat::H264, 8) if self.can_encode(format, 8) => Some(VideoCodec {
                codec_name: "h264_rkmpp",
                options,
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: None,
                preferred_surface: FrameSurface::Rkmpp,
                also_accepts: &[],
            }),
            (EncodeFormat::Hevc, 8) if self.can_encode(format, 8) => Some(VideoCodec {
                codec_name: "hevc_rkmpp",
                options,
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: None,
                preferred_surface: FrameSurface::Rkmpp,
                also_accepts: &[],
            }),
            _ => None,
        }
    }

    fn format_filter(
        &self,
        ffmpeg_info: &FfmpegInfo,
        pixel_format: &PixelFormat,
        _state: &FrameState,
    ) -> Option<VideoFilter> {
        ffmpeg_info
            .has_video_filter(&KnownVideoFilter::ScaleRkrga)
            .then(|| {
                FormatRkrga {
                    format: *pixel_format,
                }
                .into()
            })
    }

    fn init_hw_device(&self, _surfaces: &SurfaceSet) -> ArgVec {
        args!["-init_hw_device", "rkmpp=hw", "-filter_hw_device", "hw",]
    }

    fn known_accel(&self) -> Option<&KnownHardwareAccel> {
        Some(&KnownHardwareAccel::Rkmpp)
    }

    fn make_decoder(
        &self,
        ffmpeg_info: &FfmpegInfo,
        video_stream: &ProbeResultVideoStream,
    ) -> Option<HwDecoder> {
        let pixel_format = PixelFormat::parse(&video_stream.pix_fmt);
        if !ffmpeg_info.capabilities().rkmpp_nv15_swscale_safe && pixel_format.bit_depth() == 10 {
            log::debug!(
                "falling back from 10-bit RKMPP decode to software on conservative FFmpeg build"
            );
            return None;
        }

        if self.can_decode(&video_stream.codec, &video_stream.profile, &pixel_format) {
            Some(HwDecoder {
                args: args!["-hwaccel", "rkmpp", "-hwaccel_output_format", "drm_prime",],
                surface: FrameSurface::Rkmpp,
                filters: Vec::new(),
            })
        } else {
            None
        }
    }

    fn output_format(&self, source_pixel_format: &PixelFormat) -> HwPixelFormat {
        match source_pixel_format.bit_depth() {
            10 => HwPixelFormat::Nv15,
            _ => HwPixelFormat::Nv12,
        }
    }

    fn accepts_upload_format(&self, pixel_format: &PixelFormat) -> bool {
        pixel_format.bit_depth() == 8
    }

    fn can_convert_pixel_format(
        &self,
        ffmpeg_info: &FfmpegInfo,
        _from: &PixelFormat,
        to: &PixelFormat,
    ) -> bool {
        ffmpeg_info.has_video_filter(&KnownVideoFilter::ScaleRkrga)
            && matches!(to, PixelFormat::Nv12 | PixelFormat::Nv15)
    }
}

#[derive(Debug, Clone)]
pub struct ScaleRkrga {
    pub(crate) size: Option<FrameSize>,
}

impl VideoFilterOp for ScaleRkrga {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Rkmpp;
            state.set_square_pixels();
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Rkmpp)
    }

    // upscales on the default RGA3 cores come out shifted about 2 px right and down;
    // core=rga2_core0 doesn't shift, but RGA2 is what the patch avoids (dma32 and algorithm quirks)
    fn as_arg(&self) -> Option<String> {
        self.size.as_ref().map(|size| {
            format!(
                "scale_rkrga=w={}:h={}:force_original_aspect_ratio=0,setsar=1",
                size.width, size.height
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct FormatRkrga {
    pub(crate) format: PixelFormat,
}

impl VideoFilterOp for FormatRkrga {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.format;
        state.surface = FrameSurface::Rkmpp;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Rkmpp)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("scale_rkrga=format={}", self.format.as_arg()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::ffmpeg_info::FfmpegCapabilities;
    use crate::probe::{CodecType, ProbeResultColorParams};

    fn make_rkmpp() -> Rkmpp {
        Rkmpp {
            capabilities: RkmppCapabilities {
                supported_decoders: HashSet::from([
                    (VideoFormat::Hevc, 8),
                    (VideoFormat::Hevc, 10),
                ]),
                supported_encoders: HashSet::from([(VideoFormat::H264, 8), (VideoFormat::Hevc, 8)]),
            },
        }
    }

    #[test]
    fn conservative_build_sets_low_delay_and_skips_10bit_decode() {
        let rkmpp = make_rkmpp();
        let conservative = FfmpegInfo::default();
        let pinned = FfmpegInfo {
            capabilities: FfmpegCapabilities::all(),
            ..Default::default()
        };

        let h264_cons = rkmpp
            .codec_for_format(&conservative, &EncodeFormat::H264, 8, None, None)
            .unwrap();
        assert_eq!(h264_cons.options, args!["-flags", "low_delay"]);

        let h264_pinned = rkmpp
            .codec_for_format(&pinned, &EncodeFormat::H264, 8, None, None)
            .unwrap();
        assert!(h264_pinned.options.is_empty());

        let mut stream = ProbeResultVideoStream {
            stream_index: 0,
            codec: String::from("hevc"),
            codec_type: CodecType::Video,
            dv_profile: None,
            profile: String::from("main 10"),
            height: Some(1080),
            width: Some(1920),
            frame_rate: Default::default(),
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            pix_fmt: String::from("yuv420p10le"),
            color_params: ProbeResultColorParams::default(),
            field_order: None,
            rotation: None,
            closed_captions: None,
            refs: None,
        };
        assert!(rkmpp.make_decoder(&conservative, &stream).is_none());
        assert!(rkmpp.make_decoder(&pinned, &stream).is_some());

        stream.pix_fmt = String::from("yuv420p");
        assert!(rkmpp.make_decoder(&conservative, &stream).is_some());
    }
}
