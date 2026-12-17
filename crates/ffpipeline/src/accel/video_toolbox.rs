use serde::Serialize;

use crate::ArgVec;
use crate::capabilities::videotoolbox::VideoToolboxCapabilities;
use crate::ffmpeg_info::{FfmpegInfo, KnownHardwareAccel, KnownVideoFilter};
use crate::frame_size::FrameSize;
use crate::hw_accel::{HwAccel, HwDecoder};
use crate::output_settings::VideoFilterOptions;
use crate::overlay_filter::{FramePoint, OverlayFilter, OverlayKind, OverlayKindOp};
use crate::pipeline::{
    EncodeFormat, FrameState, FrameSurface, PixelFormat, SurfaceSet, VideoFormat,
};
use crate::probe::ProbeResultVideoStream;
use crate::video_codec::{MetadataBsf, VideoCodec};
use crate::video_filter::{
    DeinterlaceFilter, PadFilter, ScaleFilter, TransposeDir, TransposeFilter, VideoFilter,
    VideoFilterOp,
};

#[derive(Debug, Clone, Serialize)]
pub struct VideoToolbox {
    pub capabilities: VideoToolboxCapabilities,
}

impl VideoToolbox {
    pub fn new(capabilities: VideoToolboxCapabilities) -> Self {
        Self { capabilities }
    }

    fn pad_supports_format(pixel_format: &PixelFormat) -> bool {
        matches!(
            pixel_format,
            PixelFormat::Nv12
                | PixelFormat::P010
                | PixelFormat::Yuv420p
                | PixelFormat::Nv16
                | PixelFormat::P210
                | PixelFormat::P410
        )
    }
}

impl HwAccel for VideoToolbox {
    fn best_filter(
        &self,
        video_filter: &VideoFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        filter_options: &VideoFilterOptions,
    ) -> VideoFilter {
        match video_filter {
            VideoFilter::Scale(ScaleFilter { size, .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::ScaleVt)
                    && !current_state.pixel_format.has_alpha() =>
            {
                ScaleVt {
                    size: *size,
                    format: None,
                }
                .into()
            }

            VideoFilter::Pad(PadFilter { size, .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::PadVideoToolbox)
                    && !current_state.pixel_format.has_alpha()
                    && (current_state.surface != FrameSurface::VideoToolbox
                        || Self::pad_supports_format(&current_state.pixel_format)) =>
            {
                PadVideoToolbox { size: *size }.into()
            }

            VideoFilter::Deinterlace(DeinterlaceFilter {
                input_is_interlaced,
                ..
            }) if *input_is_interlaced
                && ffmpeg_info.has_video_filter(&KnownVideoFilter::YadifVideoToolbox) =>
            {
                YadifVideoToolbox {
                    mode: filter_options.yadif_videotoolbox.mode.clone(),
                }
                .into()
            }

            VideoFilter::Transpose(TransposeFilter { dir: Some(dir), .. })
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::TransposeVt) =>
            {
                TransposeVt { dir: *dir }.into()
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
                if ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayVideoToolbox) =>
            {
                let main_pixel_format = match current_state.pixel_format.bit_depth() {
                    10 => PixelFormat::P010,
                    _ => PixelFormat::Nv12,
                };
                overlay_filter.with_kind(OverlayKind::VideoToolbox(VideoToolboxOverlay {
                    main_pixel_format,
                }))
            }
            _ => overlay_filter.clone(),
        }
    }

    fn format_filter(
        &self,
        ffmpeg_info: &FfmpegInfo,
        pixel_format: &PixelFormat,
        _state: &FrameState,
    ) -> Option<VideoFilter> {
        if ffmpeg_info.scale_vt_supports_format()
            && matches!(pixel_format, PixelFormat::Nv12 | PixelFormat::P010)
        {
            Some(
                ScaleVt {
                    size: None,
                    format: Some(*pixel_format),
                }
                .into(),
            )
        } else {
            None
        }
    }

    fn accepts_upload_format(&self, pixel_format: &PixelFormat) -> bool {
        Self::pad_supports_format(pixel_format) || matches!(pixel_format, PixelFormat::Bgra)
    }

    fn can_convert_pixel_format(
        &self,
        ffmpeg_info: &FfmpegInfo,
        from: &PixelFormat,
        to: &PixelFormat,
    ) -> bool {
        if ffmpeg_info.scale_vt_supports_format() {
            !from.has_alpha() && matches!(to, PixelFormat::Nv12 | PixelFormat::P010)
        } else {
            // without patched scale_vt, the encoder handles 10->8 conversion
            to.bit_depth() == 8
        }
    }

    fn can_decode(&self, codec: &str, _profile: &str, pixel_format: &PixelFormat) -> bool {
        codec
            .parse::<VideoFormat>()
            .is_ok_and(|f| self.capabilities.can_decode(&f, pixel_format))
    }

    // apple silicon has no hardware decode for interlaced h264
    fn can_decode_stream(&self, video_stream: &ProbeResultVideoStream) -> bool {
        let Ok(format) = video_stream.codec.parse::<VideoFormat>() else {
            return false;
        };
        let pixel_format = PixelFormat::parse(&video_stream.pix_fmt);
        if video_stream.is_interlaced() && format.has_interlaced_coding() {
            self.capabilities
                .can_decode_interlaced(&format, &pixel_format)
        } else {
            self.capabilities.can_decode(&format, &pixel_format)
        }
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
        video_stream: Option<&ProbeResultVideoStream>,
    ) -> Option<VideoCodec> {
        if !ffmpeg_info.capabilities().videotoolbox_caption_sei_reliable
            && video_stream.is_some_and(|s| s.closed_captions == Some(true))
        {
            log::debug!(
                "falling back from VideoToolbox encode to software for stream with closed captions"
            );
            return None;
        }

        match format {
            EncodeFormat::H264 if self.can_encode(format, 8) => Some(VideoCodec {
                codec_name: "h264_videotoolbox",
                options: Vec::new(),
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::VideoToolbox,
                also_accepts: &[],
            }),
            EncodeFormat::Hevc if self.can_encode(format, 8) => Some(VideoCodec {
                codec_name: "hevc_videotoolbox",
                options: match bit_depth {
                    10 => args!["-profile:v", "main10"],
                    8 => args!["-profile:v", "main"],
                    _ => Vec::new(),
                },
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::VideoToolbox,
                also_accepts: &[],
            }),
            _ => None,
        }
    }

    // m1 mac mini was observed not to tag SAR with h264 encoder
    fn metadata_bsf(&self, codec: &VideoCodec) -> Option<MetadataBsf> {
        (codec.codec_name == "h264_videotoolbox").then_some(MetadataBsf {
            filter: "h264_metadata",
            square_pixels: true,
            bt709: false,
        })
    }

    // VT encoders tag full-range samples as limited (crushed blacks, clipped highlights)
    fn encoder_requires_limited_range(&self, codec: &VideoCodec) -> bool {
        codec.codec_name.ends_with("_videotoolbox")
    }

    fn init_hw_device(&self, _surfaces: &SurfaceSet) -> ArgVec {
        args!["-init_hw_device", "videotoolbox"]
    }

    fn known_accel(&self) -> Option<&KnownHardwareAccel> {
        Some(&KnownHardwareAccel::VideoToolbox)
    }

    fn make_decoder(
        &self,
        ffmpeg_info: &FfmpegInfo,
        video_stream: &ProbeResultVideoStream,
    ) -> Option<HwDecoder> {
        // Intel Mac VT H.264 decode rejects >= 11 refs without 0020's retry
        if cfg!(target_arch = "x86_64")
            && !ffmpeg_info
                .capabilities()
                .videotoolbox_hw_decode_fallback_reliable
            && video_stream.codec == "h264"
            && video_stream.refs.is_some_and(|r| r >= 11)
        {
            log::debug!(
                "falling back from VideoToolbox H.264 decode to software for high-ref stream (refs={:?})",
                video_stream.refs
            );
            return None;
        }

        if !self.can_decode_stream(video_stream) {
            return None;
        }

        // the encoder needs limited range, which only a software filter can convert to; HDR is
        // tonemapped to limited range anyway
        let is_hdr = video_stream.dv_profile == Some(5) || video_stream.color_params.is_hdr();
        if !is_hdr
            && video_stream
                .color_params
                .color_range
                .as_deref()
                .map(str::trim)
                == Some("pc")
        {
            log::debug!("falling back from VideoToolbox decode to software for full-range stream");
            return None;
        }

        Some(HwDecoder {
            args: args![
                "-hwaccel",
                "videotoolbox",
                "-hwaccel_output_format",
                "videotoolbox_vld",
            ],
            surface: FrameSurface::VideoToolbox,
            filters: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScaleVt {
    pub(crate) size: Option<FrameSize>,
    pub(crate) format: Option<PixelFormat>,
}

impl ScaleVt {
    pub(crate) fn fuse(&self, next: &ScaleVt) -> Option<ScaleVt> {
        if self.size.is_some() && next.size.is_some() {
            return None;
        }
        Some(ScaleVt {
            size: self.size.or(next.size),
            // later format conversion wins
            format: next.format.or(self.format),
        })
    }
}

impl VideoFilterOp for ScaleVt {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.surface = FrameSurface::VideoToolbox;

        if let Some(size) = &self.size {
            state.size = *size;
            state.set_square_pixels();
        }

        if let Some(format) = &self.format {
            state.pixel_format = *format;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::VideoToolbox)
    }

    fn as_arg(&self) -> Option<String> {
        let mut options = Vec::new();
        if let Some(size) = &self.size {
            options.push(format!("w={}:h={}", size.width, size.height));
        }
        if let Some(format) = &self.format {
            options.push(format!("format={}", format.as_arg()));
        }

        if options.is_empty() {
            None
        } else {
            let mut arg = format!("scale_vt={}", options.join(":"));
            if self.size.is_some() {
                arg.push_str(",setsar=1");
            }
            Some(arg)
        }
    }
}

#[derive(Debug, Clone)]
pub struct PadVideoToolbox {
    pub(crate) size: Option<FrameSize>,
}

impl VideoFilterOp for PadVideoToolbox {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::VideoToolbox;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::VideoToolbox)
    }

    fn as_arg(&self) -> Option<String> {
        self.size.as_ref().map(|s| {
            format!(
                "pad_videotoolbox={}:{}:-1:-1:color=black",
                s.width, s.height
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct YadifVideoToolbox {
    pub mode: Option<String>,
}

impl VideoFilterOp for YadifVideoToolbox {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.is_interlaced = false;
        state.surface = FrameSurface::VideoToolbox;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::VideoToolbox)
    }

    fn as_arg(&self) -> Option<String> {
        let mode = self.mode.as_deref().unwrap_or("0");
        Some(format!("yadif_videotoolbox=mode={mode}"))
    }
}

#[derive(Debug, Clone)]
pub struct TransposeVt {
    pub(crate) dir: TransposeDir,
}

impl VideoFilterOp for TransposeVt {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.apply_rotation();
        state.surface = FrameSurface::VideoToolbox;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::VideoToolbox)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("transpose_vt={}", self.dir as u32))
    }
}

#[derive(Debug, Clone)]
pub struct VideoToolboxOverlay {
    pub(crate) main_pixel_format: PixelFormat,
}

impl OverlayKindOp for VideoToolboxOverlay {
    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.main_pixel_format;
        state.surface = FrameSurface::VideoToolbox;
    }

    fn main_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            pixel_format: self.main_pixel_format,
            surface: FrameSurface::VideoToolbox,
            ..current_state.clone()
        }
    }

    fn secondary_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            pixel_format: PixelFormat::Bgra,
            surface: FrameSurface::VideoToolbox,
            ..current_state.clone()
        }
    }

    fn as_arg(&self, location: Option<FramePoint>) -> Option<String> {
        // overlay_videotoolbox takes integer x/y, not expressions; None is only used for
        // full-frame padded subtitles where (0, 0) is already centered
        let (x, y) = location.map_or((0, 0), |l| (l.x, l.y));
        Some(format!("overlay_videotoolbox=x={x}:y={y}"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::frame_rate::FrameRate;
    use crate::output_settings::{YadifOptions, YadifVideoToolboxOptions};
    use crate::probe::CodecType;
    use crate::video_filter::{SoftwareDeinterlaceFilter, SoftwareDeinterlaceOptions};

    fn video_toolbox() -> VideoToolbox {
        VideoToolbox::new(VideoToolboxCapabilities {
            supported_decoders: HashSet::from([(VideoFormat::H264, 8), (VideoFormat::Hevc, 8)]),
            supported_interlaced_decoders: HashSet::new(),
            supported_encoders: HashSet::new(),
        })
    }

    fn video_stream(codec: &str, field_order: &str) -> ProbeResultVideoStream {
        ProbeResultVideoStream {
            stream_index: 0,
            codec: String::from(codec),
            codec_type: CodecType::Video,
            dv_profile: None,
            profile: String::from("main"),
            height: Some(1080),
            width: Some(1920),
            frame_rate: FrameRate::parse("30000/1001"),
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            pix_fmt: String::from("yuv420p"),
            color_params: Default::default(),
            field_order: Some(String::from(field_order)),
            rotation: None,
            closed_captions: None,
            refs: None,
        }
    }

    #[test]
    fn interlaced_h264_requires_interlaced_decoder() {
        let vt = video_toolbox();
        assert!(vt.can_decode_stream(&video_stream("h264", "progressive")));
        assert!(!vt.can_decode_stream(&video_stream("h264", "tt")));
        assert!(
            vt.make_decoder(&FfmpegInfo::default(), &video_stream("h264", "tt"))
                .is_none()
        );
    }

    #[test]
    fn interlaced_flag_ignored_without_interlaced_coding() {
        // field order can come from the container; hevc fields decode as progressive pictures
        let vt = video_toolbox();
        assert!(vt.can_decode_stream(&video_stream("hevc", "tt")));
    }

    fn vt_ffmpeg_info(with_format_option: bool) -> FfmpegInfo {
        let name = KnownVideoFilter::ScaleVt.to_string();
        let mut video_filter_options = std::collections::HashMap::new();
        if with_format_option {
            video_filter_options.insert(name.clone(), HashSet::from([String::from("format")]));
        }
        FfmpegInfo {
            video_filters: HashSet::from([name]),
            video_filter_options,
            ..Default::default()
        }
    }

    fn vt_frame_state(pixel_format: PixelFormat) -> FrameState {
        FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::VideoToolbox,
            pixel_format,
            color: Default::default(),
            hdr_format: crate::pipeline::HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    #[test]
    fn format_conversion_uses_scale_vt_when_format_option_present() {
        let vt = video_toolbox();
        let unpatched = vt_ffmpeg_info(false);
        let patched = vt_ffmpeg_info(true);
        let state = vt_frame_state(PixelFormat::Nv12);

        assert!(!vt.can_convert_pixel_format(&unpatched, &PixelFormat::Nv12, &PixelFormat::P010));
        assert!(vt.can_convert_pixel_format(&unpatched, &PixelFormat::P010, &PixelFormat::Nv12));
        assert!(
            vt.format_filter(&unpatched, &PixelFormat::P010, &state)
                .is_none()
        );

        assert!(vt.can_convert_pixel_format(&patched, &PixelFormat::Nv12, &PixelFormat::P010));
        assert!(vt.can_convert_pixel_format(&patched, &PixelFormat::P010, &PixelFormat::Nv12));
        assert!(!vt.can_convert_pixel_format(&patched, &PixelFormat::Bgra, &PixelFormat::Nv12));
        assert!(!vt.can_convert_pixel_format(&patched, &PixelFormat::Nv12, &PixelFormat::Yuv420p));

        let filter = vt
            .format_filter(&patched, &PixelFormat::P010, &state)
            .unwrap();
        assert_eq!(filter.as_arg().as_deref(), Some("scale_vt=format=p010"));
    }

    #[test]
    fn scale_vt_fuses_size_and_format() {
        let scale = ScaleVt {
            size: Some(FrameSize {
                width: 1280,
                height: 720,
            }),
            format: None,
        };
        let format = ScaleVt {
            size: None,
            format: Some(PixelFormat::P010),
        };

        let fused = scale.fuse(&format).unwrap();
        assert_eq!(
            fused.as_arg().as_deref(),
            Some("scale_vt=w=1280:h=720:format=p010,setsar=1")
        );
        assert!(scale.fuse(&scale).is_none());
    }

    #[test]
    fn scale_and_format_fuse_in_filter_chain() {
        use crate::filter_chain::{EncoderTarget, FilterChain, PipelineFilter};
        use crate::hw_accel::HardwareAccel;
        use crate::output_settings::ScalingMode;

        let ffmpeg_info = vt_ffmpeg_info(true);
        let initial_state = vt_frame_state(PixelFormat::Nv12);
        let scale = ScaleFilter {
            size: Some(FrameSize {
                width: 1280,
                height: 720,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
            input_is_anamorphic: false,
            flags: None,
        };
        let mut chain = FilterChain::new(vec![PipelineFilter::Video(scale.into())]);
        chain.evaluate(&initial_state, &ffmpeg_info);
        chain.resolve(
            &ffmpeg_info,
            &Some(HardwareAccel::VideoToolbox(video_toolbox())),
            &VideoFilterOptions::default(),
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::VideoToolbox,
                pixel_format: Some(PixelFormat::P010),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.optimize();
        let args: Vec<String> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect();
        assert_eq!(args, vec!["scale_vt=w=1280:h=720:format=p010,setsar=1"]);
    }

    fn sw_deinterlace(input_is_interlaced: bool) -> VideoFilter {
        VideoFilter::Deinterlace(DeinterlaceFilter {
            filter: SoftwareDeinterlaceFilter::Yadif(YadifOptions::default()),
            options: SoftwareDeinterlaceOptions::default(),
            input_is_interlaced,
        })
    }

    fn yadif_vt_ffmpeg_info() -> FfmpegInfo {
        FfmpegInfo {
            video_filters: HashSet::from([KnownVideoFilter::YadifVideoToolbox.to_string()]),
            ..Default::default()
        }
    }

    #[test]
    fn deinterlace_uses_yadif_videotoolbox() {
        let vt = video_toolbox();
        let state = FrameState {
            is_interlaced: true,
            ..vt_frame_state(PixelFormat::Nv12)
        };

        let result = vt.best_filter(
            &sw_deinterlace(true),
            &yadif_vt_ffmpeg_info(),
            &state,
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::YadifVideoToolbox(_)),
            "expected YadifVideoToolbox, got {:?}",
            result.as_arg()
        );
        assert_eq!(
            result.as_arg().as_deref(),
            Some("yadif_videotoolbox=mode=0")
        );

        let filter_options = VideoFilterOptions {
            yadif_videotoolbox: YadifVideoToolboxOptions {
                mode: Some(String::from("send_field")),
            },
            ..Default::default()
        };
        let result = vt.best_filter(
            &sw_deinterlace(true),
            &yadif_vt_ffmpeg_info(),
            &state,
            &filter_options,
        );
        assert_eq!(
            result.as_arg().as_deref(),
            Some("yadif_videotoolbox=mode=send_field")
        );
    }

    #[test]
    fn deinterlace_stays_software_without_yadif_videotoolbox() {
        let vt = video_toolbox();
        let state = FrameState {
            is_interlaced: true,
            ..vt_frame_state(PixelFormat::Nv12)
        };

        let result = vt.best_filter(
            &sw_deinterlace(true),
            &FfmpegInfo::default(),
            &state,
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::Deinterlace(_)),
            "expected software deinterlace, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn deinterlace_stays_software_for_progressive_input() {
        let vt = video_toolbox();
        let result = vt.best_filter(
            &sw_deinterlace(false),
            &yadif_vt_ffmpeg_info(),
            &vt_frame_state(PixelFormat::Nv12),
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::Deinterlace(_)),
            "expected software deinterlace, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn yadif_videotoolbox_apply_to_clears_interlaced_on_vt_surface() {
        let mut state = FrameState {
            is_interlaced: true,
            surface: FrameSurface::System,
            ..vt_frame_state(PixelFormat::Yuv420p)
        };

        let filter = YadifVideoToolbox { mode: None };
        assert_eq!(filter.required_surface(), Some(FrameSurface::VideoToolbox));
        filter.apply_to(&mut state);

        assert!(!state.is_interlaced);
        assert_eq!(state.surface, FrameSurface::VideoToolbox);
        assert_eq!(state.pixel_format, PixelFormat::Yuv420p);
    }

    fn transpose_vt_ffmpeg_info() -> FfmpegInfo {
        FfmpegInfo {
            video_filters: HashSet::from([KnownVideoFilter::TransposeVt.to_string()]),
            ..Default::default()
        }
    }

    #[test]
    fn transpose_uses_transpose_vt() {
        let vt = video_toolbox();
        let state = vt_frame_state(PixelFormat::Nv12);

        for (dir, expected_arg) in [
            (TransposeDir::Clock, "transpose_vt=1"),
            (TransposeDir::CClock, "transpose_vt=2"),
            (TransposeDir::Reversal, "transpose_vt=4"),
        ] {
            let filter = TransposeFilter { dir: Some(dir) }.into();
            let result = vt.best_filter(
                &filter,
                &transpose_vt_ffmpeg_info(),
                &state,
                &VideoFilterOptions::default(),
            );
            assert!(
                matches!(result, VideoFilter::TransposeVt(_)),
                "expected TransposeVt for {dir:?}, got {:?}",
                result.as_arg()
            );
            assert_eq!(result.as_arg().as_deref(), Some(expected_arg));
        }
    }

    #[test]
    fn transpose_stays_software_without_transpose_vt() {
        let vt = video_toolbox();
        let state = vt_frame_state(PixelFormat::Nv12);
        let filter = TransposeFilter {
            dir: Some(TransposeDir::CClock),
        }
        .into();

        let result = vt.best_filter(
            &filter,
            &FfmpegInfo::default(),
            &state,
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::Transpose(_)),
            "expected software transpose, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn transpose_vt_apply_to_rotates_on_vt_surface() {
        let mut state = FrameState {
            rotation: Some(90),
            surface: FrameSurface::System,
            ..vt_frame_state(PixelFormat::Nv12)
        };

        let filter = TransposeVt {
            dir: TransposeDir::CClock,
        };
        assert_eq!(filter.required_surface(), Some(FrameSurface::VideoToolbox));
        filter.apply_to(&mut state);

        assert_eq!(state.rotation, None);
        assert_eq!(
            state.size,
            FrameSize {
                width: 1080,
                height: 1920,
            }
        );
        assert_eq!(state.surface, FrameSurface::VideoToolbox);
    }

    #[test]
    fn pad_uses_pad_videotoolbox_when_available() {
        use crate::output_settings::ScalingMode;

        let vt = video_toolbox();
        let with_pad = FfmpegInfo {
            video_filters: HashSet::from([KnownVideoFilter::PadVideoToolbox.to_string()]),
            ..Default::default()
        };
        let pad: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        for pf in [PixelFormat::Nv12, PixelFormat::P010, PixelFormat::Yuv420p] {
            let result = vt.best_filter(
                &pad,
                &with_pad,
                &vt_frame_state(pf),
                &VideoFilterOptions::default(),
            );
            assert!(
                matches!(result, VideoFilter::PadVideoToolbox(_)),
                "expected PadVideoToolbox for {pf:?}, got {result:?}"
            );
            assert_eq!(
                result.as_arg().as_deref(),
                Some("pad_videotoolbox=1920:1080:-1:-1:color=black")
            );
        }

        let alpha = vt.best_filter(
            &pad,
            &with_pad,
            &vt_frame_state(PixelFormat::Bgra),
            &VideoFilterOptions::default(),
        );
        assert!(matches!(alpha, VideoFilter::Pad(_)));

        let without_pad = vt.best_filter(
            &pad,
            &FfmpegInfo::default(),
            &vt_frame_state(PixelFormat::Nv12),
            &VideoFilterOptions::default(),
        );
        assert!(matches!(without_pad, VideoFilter::Pad(_)));
    }

    fn test_overlay(location: Option<FramePoint>) -> OverlayFilter {
        use crate::overlay_filter::{OverlaySource, SoftwareOverlay};

        OverlayFilter {
            kind: SoftwareOverlay::default().into(),
            secondary: Vec::new(),
            secondary_initial_state: FrameState {
                surface: FrameSurface::System,
                ..vt_frame_state(PixelFormat::Bgra)
            },
            secondary_source: OverlaySource::Graphics(0),
            location,
        }
    }

    #[test]
    fn overlay_uses_overlay_videotoolbox_when_available() {
        let vt = video_toolbox();
        let with_overlay = FfmpegInfo {
            video_filters: HashSet::from([KnownVideoFilter::OverlayVideoToolbox.to_string()]),
            ..Default::default()
        };
        let overlay = test_overlay(Some(FramePoint { x: 40, y: 20 }));

        for (in_pf, expected_pf) in [
            (PixelFormat::Nv12, PixelFormat::Nv12),
            (PixelFormat::Yuv420p, PixelFormat::Nv12),
            (PixelFormat::P010, PixelFormat::P010),
            (PixelFormat::Yuv420p10le, PixelFormat::P010),
        ] {
            let result = vt.best_overlay(
                &overlay,
                &with_overlay,
                &vt_frame_state(in_pf),
                &VideoFilterOptions::default(),
            );
            assert!(
                matches!(
                    result.kind,
                    OverlayKind::VideoToolbox(VideoToolboxOverlay { main_pixel_format })
                        if main_pixel_format == expected_pf
                ),
                "expected VideoToolboxOverlay({expected_pf:?}) for {in_pf:?}, got {:?}",
                result.kind
            );
            assert_eq!(
                result.kind.as_arg(result.location.clone()).as_deref(),
                Some("overlay_videotoolbox=x=40:y=20")
            );
            let sec = result.kind.secondary_input_state(&vt_frame_state(in_pf));
            assert_eq!(sec.surface, FrameSurface::VideoToolbox);
            assert_eq!(sec.pixel_format, PixelFormat::Bgra);
        }

        let centered = vt.best_overlay(
            &test_overlay(None),
            &with_overlay,
            &vt_frame_state(PixelFormat::Nv12),
            &VideoFilterOptions::default(),
        );
        assert_eq!(
            centered.kind.as_arg(centered.location.clone()).as_deref(),
            Some("overlay_videotoolbox=x=0:y=0")
        );

        let without_overlay = vt.best_overlay(
            &overlay,
            &FfmpegInfo::default(),
            &vt_frame_state(PixelFormat::Nv12),
            &VideoFilterOptions::default(),
        );
        assert!(matches!(without_overlay.kind, OverlayKind::Software(_)));
    }

    #[test]
    fn overlay_secondary_uploads_bgra_without_roundtrip() {
        use crate::filter_chain::{EncoderTarget, FilterChain, PipelineFilter};
        use crate::hw_accel::HardwareAccel;

        let ffmpeg_info = FfmpegInfo {
            video_filters: HashSet::from([KnownVideoFilter::OverlayVideoToolbox.to_string()]),
            ..Default::default()
        };
        let initial_state = vt_frame_state(PixelFormat::Nv12);
        let mut chain = FilterChain::new(vec![PipelineFilter::Overlay(test_overlay(Some(
            FramePoint { x: 10, y: 20 },
        )))]);
        chain.evaluate(&initial_state, &ffmpeg_info);
        chain.resolve(
            &ffmpeg_info,
            &Some(HardwareAccel::VideoToolbox(video_toolbox())),
            &VideoFilterOptions::default(),
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::VideoToolbox,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.optimize();

        let overlay = chain
            .filters
            .iter()
            .find_map(|f| match f {
                PipelineFilter::Overlay(o) => Some(o),
                _ => None,
            })
            .expect("expected resolved overlay");
        let sec_args: Vec<String> = overlay
            .secondary
            .iter()
            .filter_map(|f| f.as_arg())
            .collect();
        assert_eq!(sec_args, vec!["hwupload"]);
    }

    #[test]
    fn accepts_upload_format_matches_vt_filter_support() {
        let vt = video_toolbox();
        for pf in [
            PixelFormat::Nv12,
            PixelFormat::P010,
            PixelFormat::Yuv420p,
            PixelFormat::Nv16,
            PixelFormat::P210,
            PixelFormat::P410,
            PixelFormat::Bgra,
        ] {
            assert!(vt.accepts_upload_format(&pf), "expected upload for {pf:?}");
        }
        for pf in [
            PixelFormat::Unknown,
            PixelFormat::Yuv422p,
            PixelFormat::Yuv420p10le,
            PixelFormat::Yuv444p,
            PixelFormat::Rgba,
            PixelFormat::Yuva420p,
            PixelFormat::P216,
            PixelFormat::P416,
        ] {
            assert!(
                !vt.accepts_upload_format(&pf),
                "unexpected upload for {pf:?}"
            );
        }
    }

    #[test]
    fn pad_rejects_unsupported_formats_already_on_vt_surface() {
        use crate::output_settings::ScalingMode;

        let vt = video_toolbox();
        let with_pad = FfmpegInfo {
            video_filters: HashSet::from([KnownVideoFilter::PadVideoToolbox.to_string()]),
            ..Default::default()
        };
        let pad: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        for pf in [
            PixelFormat::P216,
            PixelFormat::P416,
            PixelFormat::Unknown,
            PixelFormat::Bgra,
        ] {
            let result = vt.best_filter(
                &pad,
                &with_pad,
                &vt_frame_state(pf),
                &VideoFilterOptions::default(),
            );
            assert!(
                matches!(result, VideoFilter::Pad(_)),
                "expected software pad for VT {pf:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn scale_and_pad_converts_unaccepted_system_formats_before_hwupload() {
        use crate::filter_chain::{EncoderTarget, FilterChain, PipelineFilter};
        use crate::hw_accel::HardwareAccel;
        use crate::output_settings::ScalingMode;

        let mut ffmpeg_info = vt_ffmpeg_info(true);
        ffmpeg_info
            .video_filters
            .insert(KnownVideoFilter::PadVideoToolbox.to_string());

        for pf in [PixelFormat::Unknown, PixelFormat::Yuv422p] {
            let initial_state = FrameState {
                size: FrameSize {
                    width: 640,
                    height: 480,
                },
                surface: FrameSurface::System,
                ..vt_frame_state(pf)
            };
            let scale = ScaleFilter {
                size: Some(FrameSize {
                    width: 1920,
                    height: 1080,
                }),
                scaling_mode: ScalingMode::ScaleAndPad,
                input_is_anamorphic: false,
                flags: None,
            };
            let pad = PadFilter {
                size: Some(FrameSize {
                    width: 1920,
                    height: 1080,
                }),
                scaling_mode: ScalingMode::ScaleAndPad,
            };
            let mut chain = FilterChain::new(vec![
                PipelineFilter::Video(scale.into()),
                PipelineFilter::Video(pad.into()),
            ]);
            chain.evaluate(&initial_state, &ffmpeg_info);
            chain.resolve(
                &ffmpeg_info,
                &Some(HardwareAccel::VideoToolbox(video_toolbox())),
                &VideoFilterOptions::default(),
                &initial_state,
                &EncoderTarget {
                    surface: FrameSurface::VideoToolbox,
                    pixel_format: Some(PixelFormat::Nv12),
                    also_accepts: Vec::new(),
                    limited_range: false,
                },
            );
            chain.optimize();
            let args: Vec<String> = chain
                .filters
                .iter()
                .filter_map(|f| match f {
                    PipelineFilter::Video(v) => v.as_arg(),
                    _ => None,
                })
                .collect();
            assert_eq!(
                args,
                vec![
                    "format=nv12",
                    "hwupload",
                    "scale_vt=w=1440:h=1080,setsar=1",
                    "pad_videotoolbox=1920:1080:-1:-1:color=black",
                ],
                "unexpected chain for {pf:?}"
            );
        }
    }

    fn vt_range_chain(full_range: bool, limited_range: bool, filters: bool) -> Vec<String> {
        use crate::filter_chain::{EncoderTarget, FilterChain, PipelineFilter};
        use crate::hw_accel::HardwareAccel;

        let ffmpeg_info = vt_ffmpeg_info(true);
        let mut initial_state = FrameState {
            surface: FrameSurface::System,
            ..vt_frame_state(PixelFormat::Yuv420p)
        };
        initial_state.color.set_full_range(full_range);
        let scale = ScaleFilter {
            size: Some(FrameSize {
                width: 1280,
                height: 720,
            }),
            scaling_mode: crate::output_settings::ScalingMode::Stretch,
            input_is_anamorphic: false,
            flags: None,
        };
        let mut chain = FilterChain::new(if filters {
            vec![PipelineFilter::Video(scale.into())]
        } else {
            Vec::new()
        });
        chain.evaluate(&initial_state, &ffmpeg_info);
        chain.resolve(
            &ffmpeg_info,
            &Some(HardwareAccel::VideoToolbox(video_toolbox())),
            &VideoFilterOptions::default(),
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::VideoToolbox,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range,
            },
        );
        chain.optimize();
        chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn vt_encoder_gets_limited_range_from_full_range_main() {
        for filters in [true, false] {
            let args = vt_range_chain(true, true, filters);
            let pin = args.iter().position(|a| a == "format=color_ranges=tv");
            let upload = args.iter().position(|a| a.ends_with("hwupload"));
            assert!(
                pin.is_some() && upload.is_some() && pin < upload,
                "filters={filters}: {args:?}"
            );
            assert_eq!(
                args.iter().filter(|a| a.contains("color_ranges")).count(),
                1
            );
        }
    }

    #[test]
    fn limited_range_main_or_other_encoder_is_not_pinned() {
        for (full_range, limited_range) in [(false, true), (true, false)] {
            let args = vt_range_chain(full_range, limited_range, true);
            assert!(
                !args.iter().any(|a| a.contains("color_ranges")),
                "full_range={full_range} limited_range={limited_range}: {args:?}"
            );
        }
    }

    #[test]
    fn full_range_stream_decodes_in_software() {
        let vt = video_toolbox();
        let mut stream = video_stream("h264", "progressive");
        stream.color_params.color_range = Some(String::from("pc"));
        assert!(vt.make_decoder(&FfmpegInfo::default(), &stream).is_none());
        stream.color_params.color_range = Some(String::from("tv"));
        assert!(vt.make_decoder(&FfmpegInfo::default(), &stream).is_some());
    }

    #[test]
    fn full_range_hdr_stream_keeps_hardware_decode() {
        let vt = video_toolbox();
        let mut dv5 = video_stream("h264", "progressive");
        dv5.color_params.color_range = Some(String::from("pc"));
        dv5.dv_profile = Some(5);
        assert!(vt.make_decoder(&FfmpegInfo::default(), &dv5).is_some());

        let mut pq = video_stream("h264", "progressive");
        pq.color_params.color_range = Some(String::from("pc"));
        pq.color_params.color_transfer = Some(String::from("smpte2084"));
        assert!(vt.make_decoder(&FfmpegInfo::default(), &pq).is_some());
    }

    #[test]
    fn only_vt_encoders_require_limited_range() {
        let vt = video_toolbox();
        let codec = |codec_name| VideoCodec {
            codec_name,
            options: Vec::new(),
            preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
            preferred_pixel_format_10bit: None,
            preferred_surface: FrameSurface::VideoToolbox,
            also_accepts: &[],
        };
        assert!(vt.encoder_requires_limited_range(&codec("h264_videotoolbox")));
        assert!(vt.encoder_requires_limited_range(&codec("hevc_videotoolbox")));
        assert!(!vt.encoder_requires_limited_range(&codec("libx264")));
    }

    #[test]
    fn conservative_build_avoids_vt_encode_for_captioned_streams() {
        let vt = VideoToolbox::new(VideoToolboxCapabilities {
            supported_decoders: HashSet::from([(VideoFormat::H264, 8)]),
            supported_interlaced_decoders: HashSet::new(),
            supported_encoders: HashSet::from([(VideoFormat::H264, 8), (VideoFormat::Hevc, 8)]),
        });
        let conservative = FfmpegInfo::default();
        let pinned = FfmpegInfo {
            capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
            ..Default::default()
        };

        let mut captioned = video_stream("h264", "progressive");
        captioned.closed_captions = Some(true);

        for format in [EncodeFormat::H264, EncodeFormat::Hevc] {
            assert!(
                vt.codec_for_format(&conservative, &format, 8, None, Some(&captioned))
                    .is_none()
            );
            assert!(
                vt.codec_for_format(&pinned, &format, 8, None, Some(&captioned))
                    .is_some()
            );
        }

        captioned.closed_captions = Some(false);
        assert!(
            vt.codec_for_format(
                &conservative,
                &EncodeFormat::H264,
                8,
                None,
                Some(&captioned)
            )
            .is_some()
        );
    }

    #[test]
    fn conservative_build_gates_high_ref_h264_decode_on_x86_64() {
        let vt = video_toolbox();
        let conservative = FfmpegInfo::default();
        let pinned = FfmpegInfo {
            capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
            ..Default::default()
        };

        let mut high_ref = video_stream("h264", "progressive");
        high_ref.refs = Some(16);
        assert_eq!(
            vt.make_decoder(&conservative, &high_ref).is_none(),
            cfg!(target_arch = "x86_64")
        );
        assert!(vt.make_decoder(&pinned, &high_ref).is_some());

        high_ref.refs = Some(4);
        assert!(vt.make_decoder(&conservative, &high_ref).is_some());
    }
}
