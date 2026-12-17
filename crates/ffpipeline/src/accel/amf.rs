use serde::Serialize;

use crate::ArgVec;
use crate::capabilities::amf::AmfCapabilities;
use crate::color::FrameColor;
use crate::ffmpeg_info::{FfmpegInfo, KnownDecoders, KnownHardwareAccel, KnownVideoFilter};
use crate::filter_chain::PipelineFilter;
use crate::frame_size::FrameSize;
use crate::hw_accel::{HwAccel, HwDecoder};
use crate::output_settings::VideoFilterOptions;
use crate::overlay_filter::{FramePoint, OverlayFilter, OverlayKind, OverlayKindOp};
use crate::pipeline::{
    EncodeFormat, FrameState, FrameSurface, HdrFormat, HwPixelFormat, PixelFormat, SurfaceSet,
    VideoFormat,
};
use crate::probe::ProbeResultVideoStream;
use crate::video_codec::{MetadataBsf, VideoCodec};
use crate::video_filter::{
    HwDownloadFilter, PadFilter, ScaleFilter, ToneMapFilter, VideoFilter, VideoFilterOp,
};

const VPP_AMF_OUT_PRIMARIES_OPTION: &str = "out_primaries";

#[derive(Debug, Clone, Serialize)]
pub struct Amf {
    pub capabilities: AmfCapabilities,
}

/// `-hwaccel amf` makes ffmpeg use this decoder, so the build must include it.
/// If the decoder is missing, ffmpeg falls back to software decoding with no warning.
///
/// There is no vc1 decoder on purpose. The AMF runtime gives each output picture the
/// pts of its own packet, and VC-1 in MKV has decode-order timestamps, so output pts
/// swap in pairs and a cfr encode duplicates and drops frames.
///
/// MPEG-2 decodes in software on purpose. Polaris runtimes fail every `-copy_output`
/// surface for MPEG-2 (CreateTexture2D E_INVALIDARG) and then hang, and software decode
/// is at least as fast as the AMF MPEG-2 decoder.
fn amf_decoder(codec: &str) -> Option<&'static str> {
    match codec {
        "av1" => Some(KnownDecoders::Av1Amf.into()),
        "h264" => Some(KnownDecoders::H264Amf.into()),
        "hevc" => Some(KnownDecoders::HevcAmf.into()),
        "vp9" => Some(KnownDecoders::Vp9Amf.into()),
        _ => None,
    }
}

impl Amf {
    /// PQ sources bypass [`Amf::can_decode`]: the converter lists no P010 input, but
    /// runtimes that can tonemap accept decoder PQ surfaces.
    fn can_decode_for_tonemap(
        &self,
        video_stream: &ProbeResultVideoStream,
        pixel_format: &PixelFormat,
    ) -> bool {
        video_stream.color_params.is_pq()
            && self.capabilities.can_tonemap()
            && video_stream
                .codec
                .parse::<VideoFormat>()
                .is_ok_and(|f| self.capabilities.can_decode(&f, pixel_format))
    }
}

impl HwAccel for Amf {
    fn best_filter(
        &self,
        video_filter: &VideoFilter,
        ffmpeg_info: &FfmpegInfo,
        current_state: &FrameState,
        _filter_options: &VideoFilterOptions,
    ) -> VideoFilter {
        match video_filter {
            VideoFilter::Scale(ScaleFilter {
                size: Some(size), ..
            }) if ffmpeg_info.capabilities().amf_vpp_reliable
                && ffmpeg_info.has_video_filter(&KnownVideoFilter::VppAmf)
                && !current_state.pixel_format.has_alpha() =>
            {
                VppAmf::scale(*size).into()
            }
            VideoFilter::Pad(PadFilter { size, .. })
                if ffmpeg_info.capabilities().amf_vpp_reliable
                    && ffmpeg_info.has_video_filter(&KnownVideoFilter::PadAmf)
                    && !current_state.pixel_format.has_alpha()
                    && matches!(
                        current_state.pixel_format,
                        PixelFormat::Nv12 | PixelFormat::P010
                    ) =>
            {
                PadAmf { size: *size }.into()
            }
            // The converter reads the transfer characteristics the decoder stamped on the
            // surface, so only surfaces straight from the AMF decoder can be tone mapped.
            // P010 output skips the gamut mapping (washed out grey), so 10-bit SDR output
            // stays on the software tonemap.
            VideoFilter::ToneMap(ToneMapFilter {
                output_format: format,
                ..
            }) if ffmpeg_info.capabilities().amf_vpp_reliable
                && ffmpeg_info.has_video_filter(&KnownVideoFilter::VppAmf)
                && self.capabilities.can_tonemap()
                && current_state.surface == FrameSurface::Amf
                && matches!(current_state.hdr_format, HdrFormat::Hdr10 | HdrFormat::Pq)
                && self.output_format(format) == HwPixelFormat::Nv12 =>
            {
                VppAmf::tonemap(ffmpeg_info).into()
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
                if ffmpeg_info.capabilities().amf_vpp_reliable
                    && ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayAmf)
                    && self.capabilities.vpp_supports_format(&PixelFormat::Bgra)
                    && (current_state.pixel_format.bit_depth() == 8
                        || self.capabilities.vpp_supports_format(&PixelFormat::P010)
                        || (current_state.surface == FrameSurface::Amf
                            && current_state.pixel_format == PixelFormat::P010)) =>
            {
                let main_pixel_format = match current_state.pixel_format.bit_depth() {
                    10 => PixelFormat::P010,
                    _ => PixelFormat::Nv12,
                };
                overlay_filter.with_kind(OverlayKind::Amf(AmfOverlay { main_pixel_format }))
            }
            _ => overlay_filter.clone(),
        }
    }

    /// Decoded surfaces go through vpp_amf for scaling and format conversion, so only
    /// decode on the device when the converter can consume the decoded surface format.
    fn can_decode(&self, codec: &str, _profile: &str, pixel_format: &PixelFormat) -> bool {
        codec.parse::<VideoFormat>().is_ok_and(|f| {
            self.capabilities.can_decode(&f, pixel_format)
                && self.capabilities.vpp_accepts_input(pixel_format)
        })
    }

    fn can_encode(&self, format: &EncodeFormat, bit_depth: u8) -> bool {
        self.capabilities
            .can_encode(&VideoFormat::from(*format), bit_depth)
    }

    fn codec_for_format(
        &self,
        _ffmpeg_info: &FfmpegInfo,
        format: &EncodeFormat,
        bit_depth: u8,
        _video_size: Option<FrameSize>,
        _video_stream: Option<&ProbeResultVideoStream>,
    ) -> Option<VideoCodec> {
        if !self.can_encode(format, bit_depth) {
            return None;
        }

        match format {
            EncodeFormat::H264 => Some(VideoCodec {
                codec_name: "h264_amf",
                options: args!["-forced_idr", "1"],
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::Amf,
                also_accepts: &[],
            }),
            EncodeFormat::Hevc => Some(VideoCodec {
                codec_name: "hevc_amf",
                options: args!["-tag:v", "hvc1"],
                preferred_pixel_format_8bit: Some(PixelFormat::Nv12),
                preferred_pixel_format_10bit: Some(PixelFormat::P010),
                preferred_surface: FrameSurface::Amf,
                also_accepts: &[],
            }),
            EncodeFormat::Mpeg2Video => None,
        }
    }

    // polaris (vce 3.4) ignores the output color properties, so set the tags after encode
    fn metadata_bsf(&self, codec: &VideoCodec) -> Option<MetadataBsf> {
        let filter = match codec.codec_name {
            "h264_amf" => "h264_metadata",
            "hevc_amf" => "hevc_metadata",
            _ => return None,
        };
        Some(MetadataBsf {
            filter,
            square_pixels: false,
            bt709: true,
        })
    }

    fn format_filter(
        &self,
        ffmpeg_info: &FfmpegInfo,
        pixel_format: &PixelFormat,
        state: &FrameState,
    ) -> Option<VideoFilter> {
        if !ffmpeg_info.capabilities().amf_vpp_reliable || pixel_format.has_alpha() {
            None
        } else {
            Some(VppAmf::format(*pixel_format, state, ffmpeg_info).into())
        }
    }

    /// ffmpeg's AMF context ignores its device string. The only way to pick an adapter
    /// is to derive AMF from a `d3d11va` device, which does take an adapter index.
    fn init_hw_device(&self, _surfaces: &SurfaceSet) -> ArgVec {
        match self.capabilities.adapter() {
            Some(adapter) => args![
                "-init_hw_device",
                format!("d3d11va=dx:{}", adapter.index),
                "-init_hw_device",
                "amf=hw@dx",
                "-filter_hw_device",
                "hw"
            ],
            None => args!["-init_hw_device", "amf=hw", "-filter_hw_device", "hw"],
        }
    }

    fn known_accel(&self) -> Option<&KnownHardwareAccel> {
        Some(&KnownHardwareAccel::Amf)
    }

    fn make_decoder(
        &self,
        ffmpeg_info: &FfmpegInfo,
        video_stream: &ProbeResultVideoStream,
    ) -> Option<HwDecoder> {
        if !ffmpeg_info.capabilities().amf_decode_reliable {
            log::debug!("falling back from AMF decode to software on conservative FFmpeg build");
            return None;
        }

        if !amf_decoder(&video_stream.codec).is_some_and(|d| ffmpeg_info.has_decoder(d)) {
            return None;
        }

        let pixel_format = PixelFormat::parse(&video_stream.pix_fmt);
        if !self.can_decode(&video_stream.codec, &video_stream.profile, &pixel_format)
            && !self.can_decode_for_tonemap(video_stream, &pixel_format)
        {
            return None;
        }

        // The AMF decoder stamps interlaced surfaces as field pairs, and the runtime then
        // switches h264_amf into interlaced scan mode, which stalls. Download interlaced
        // frames right after decode; the planner treats them as system frames from here.
        let (surface, filters) = if video_stream.is_interlaced() {
            (
                FrameSurface::System,
                vec![PipelineFilter::Video(VideoFilter::HwDownload(
                    HwDownloadFilter {
                        target_pixel_format: PixelFormat::Nv12,
                    },
                ))],
            )
        } else {
            (FrameSurface::Amf, Vec::new())
        };

        // Without copies, frames held downstream (e.g. by -shortest while loudnorm delays
        // audio ~3 s) keep the decoder's fixed surface pool (36, at most 100) and it stalls.
        Some(HwDecoder {
            args: args![
                "-hwaccel",
                KnownHardwareAccel::Amf,
                "-hwaccel_output_format",
                KnownHardwareAccel::Amf,
                "-copy_output",
                "1"
            ],
            surface,
            filters,
        })
    }

    /// Uploads feed vpp_amf, which can crash on formats the converter doesn't list
    fn accepts_upload_format(&self, pixel_format: &PixelFormat) -> bool {
        self.capabilities.vpp_supports_format(pixel_format)
    }

    /// Encoders take formats the converter doesn't list
    fn accepts_encoder_upload_format(&self, pixel_format: &PixelFormat) -> bool {
        self.capabilities.encoder_supports_format(pixel_format)
    }

    fn can_convert_pixel_format(
        &self,
        ffmpeg_info: &FfmpegInfo,
        from: &PixelFormat,
        to: &PixelFormat,
    ) -> bool {
        ffmpeg_info.capabilities().amf_vpp_reliable
            && self.capabilities.vpp_accepts_input(from)
            && !to.has_alpha()
            && self.capabilities.vpp_supports_format(to)
    }
}

fn out_color_options(ffmpeg_info: &FfmpegInfo) -> bool {
    ffmpeg_info.has_video_filter_option(&KnownVideoFilter::VppAmf, VPP_AMF_OUT_PRIMARIES_OPTION)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VppAmf {
    pub(crate) tonemap: bool,
    pub(crate) size: Option<FrameSize>,
    pub(crate) format: Option<PixelFormat>,
    pub(crate) color: Option<String>,
}

impl VppAmf {
    pub(crate) fn scale(size: FrameSize) -> VppAmf {
        VppAmf {
            size: Some(size),
            ..VppAmf::default()
        }
    }

    /// Runtime 1.5.3 washes out 10-bit output with no output color. FFmpeg 9 passes the frame
    /// color to the converter, and then 8-bit output is too bright as well.
    pub(crate) fn format(
        format: PixelFormat,
        state: &FrameState,
        ffmpeg_info: &FfmpegInfo,
    ) -> VppAmf {
        let out_options = out_color_options(ffmpeg_info);
        let color = if format.bit_depth() > 8 {
            let fallback = match state.hdr_format {
                HdrFormat::None => FrameColor::bt709(),
                HdrFormat::Hlg => FrameColor::hlg(),
                HdrFormat::Pq | HdrFormat::Hdr10 | HdrFormat::Dv5 => FrameColor::hdr10(),
            };
            Some(state.color.to_vpp_amf(fallback, out_options))
        } else if out_options {
            state.color.to_vpp_amf_out_tags()
        } else {
            None
        };
        VppAmf {
            format: Some(format),
            color,
            ..VppAmf::default()
        }
    }

    /// PQ to bt709 conversion. Only nv12 output maps the gamut correctly.
    pub(crate) fn tonemap(ffmpeg_info: &FfmpegInfo) -> VppAmf {
        VppAmf {
            tonemap: true,
            format: Some(PixelFormat::Nv12),
            color: Some(
                FrameColor::bt709().to_vpp_amf(FrameColor::bt709(), out_color_options(ffmpeg_info)),
            ),
            ..VppAmf::default()
        }
    }

    pub(crate) fn fuse(&self, next: &VppAmf) -> Option<VppAmf> {
        if self.size.is_some() && next.size.is_some() {
            return None;
        }

        let fused = VppAmf {
            tonemap: self.tonemap || next.tonemap,
            size: self.size.or(next.size),
            // later format conversion wins
            format: next.format.or(self.format),
            color: if next.tonemap {
                next.color.clone()
            } else if self.tonemap {
                self.color.clone()
            } else {
                next.color.clone().or(self.color.clone())
            },
        };

        // the converter only tone maps correctly to nv12
        if fused.tonemap && fused.format != Some(PixelFormat::Nv12) {
            return None;
        }

        Some(fused)
    }
}

impl VideoFilterOp for VppAmf {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.surface = FrameSurface::Amf;

        if self.tonemap {
            state.apply_tonemap();
        }

        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Amf;
            state.set_square_pixels();
        }

        if let Some(format) = &self.format {
            state.pixel_format = *format;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Amf)
    }

    fn as_arg(&self) -> Option<String> {
        let mut options: Vec<String> = Vec::new();

        if let Some(size) = &self.size {
            options.push(format!("w={}:h={}", size.width, size.height));
        }

        if let Some(format) = &self.format {
            options.push(format!("format={}", format.as_arg()));
        }

        if let Some(color) = &self.color {
            options.push(color.clone());
        }

        if options.is_empty() {
            None
        } else {
            let mut arg = format!("vpp_amf={}", options.join(":"));
            if self.size.is_some() {
                arg.push_str(",setsar=1");
            }

            Some(arg)
        }
    }
}

#[derive(Debug, Clone)]
pub struct PadAmf {
    pub(crate) size: Option<FrameSize>,
}

impl VideoFilterOp for PadAmf {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::Amf;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::Amf)
    }

    fn as_arg(&self) -> Option<String> {
        self.size
            .as_ref()
            .map(|s| format!("pad_amf={}:{}:-1:-1:color=black", s.width, s.height))
    }
}

#[derive(Debug, Clone)]
pub struct AmfOverlay {
    pub(crate) main_pixel_format: PixelFormat,
}

impl OverlayKindOp for AmfOverlay {
    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.main_pixel_format;
        state.surface = FrameSurface::Amf;
    }

    fn main_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            pixel_format: self.main_pixel_format,
            surface: FrameSurface::Amf,
            ..current_state.clone()
        }
    }

    fn secondary_input_state(&self, current_state: &FrameState) -> FrameState {
        FrameState {
            pixel_format: PixelFormat::Bgra,
            surface: FrameSurface::Amf,
            ..current_state.clone()
        }
    }

    fn as_arg(&self, location: Option<FramePoint>) -> Option<String> {
        if let Some(location) = location {
            Some(format!("overlay_amf=x={}:y={}", location.x, location.y))
        } else {
            Some(String::from("overlay_amf=x=(W-w)/2:y=(H-h)/2"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use libamf_sys::{AMF_SURFACE_BGRA, AMF_SURFACE_NV12, AMF_SURFACE_P010};

    use super::*;
    use crate::capabilities::amf::{AmfAdapter, AmfDevice, AmfEncoderCapability, AmfSurfaceFormat};
    use crate::color::FrameColor;
    use crate::filter_chain::{EncoderTarget, FilterChain};
    use crate::frame_rate::FrameRate;
    use crate::hw_accel::HardwareAccel;
    use crate::output_settings::ScalingMode;
    use crate::probe::{CodecType, ProbeResultColorParams, ProbeResultVideoStream};

    fn make_ffmpeg_info() -> FfmpegInfo {
        FfmpegInfo {
            capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
            decoders: ["h264_amf", "hevc_amf", "vp9_amf", "av1_amf"]
                .map(String::from)
                .into(),
            video_filters: HashSet::from([KnownVideoFilter::VppAmf.to_string()]),
            ..Default::default()
        }
    }

    fn make_ffmpeg_9_info() -> FfmpegInfo {
        let options = [
            "color_profile",
            "out_primaries",
            "out_trc",
            "in_primaries",
            "in_trc",
        ];
        FfmpegInfo {
            video_filter_options: HashMap::from([(
                KnownVideoFilter::VppAmf.to_string(),
                options.map(String::from).into(),
            )]),
            ..make_ffmpeg_info()
        }
    }

    fn hdr_amf_state() -> FrameState {
        FrameState {
            size: FrameSize {
                width: 3840,
                height: 2160,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::Amf,
            pixel_format: PixelFormat::P010,
            color: FrameColor::default(),
            hdr_format: HdrFormat::Hdr10,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    fn tonemap_filter(output_format: PixelFormat) -> VideoFilter {
        ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format,
        }
        .into()
    }

    fn make_amf() -> Amf {
        make_amf_with_vpp(&[AMF_SURFACE_NV12, AMF_SURFACE_BGRA])
    }

    fn make_amf_with_vpp(vpp_formats: &[i32]) -> Amf {
        make_amf_with_runtime(Some((1, 4, 37, 0)), vpp_formats)
    }

    fn make_amf_with_runtime(
        runtime_version: Option<(u16, u16, u16, u16)>,
        vpp_formats: &[i32],
    ) -> Amf {
        let mut supported_decoders = HashMap::new();
        supported_decoders.insert(VideoFormat::H264, vec![8]);
        supported_decoders.insert(VideoFormat::Hevc, vec![8, 10]);

        let mut supported_encoders = HashMap::new();
        supported_encoders.insert(
            VideoFormat::H264,
            AmfEncoderCapability {
                bit_depths: vec![8],
                b_frames: false,
                max_profile: Some(100),
                max_level: Some(52),
            },
        );
        supported_encoders.insert(
            VideoFormat::Hevc,
            AmfEncoderCapability {
                bit_depths: vec![8],
                b_frames: false,
                max_profile: Some(2),
                max_level: Some(186),
            },
        );

        let vpp: HashSet<AmfSurfaceFormat> =
            vpp_formats.iter().copied().map(AmfSurfaceFormat).collect();

        Amf {
            capabilities: AmfCapabilities {
                supported_decoders,
                supported_encoders,
                vpp_input_formats: vpp.clone(),
                vpp_output_formats: vpp,
                runtime_version,
                device: Some(AmfDevice::Dx11),
                adapter: None,
            },
        }
    }

    #[test]
    fn init_hw_device_derives_from_d3d11va_on_chosen_adapter() {
        let surfaces = SurfaceSet::default();
        assert_eq!(
            make_amf().init_hw_device(&surfaces),
            vec!["-init_hw_device", "amf=hw", "-filter_hw_device", "hw"]
        );

        let mut amf = make_amf();
        amf.capabilities.adapter = Some(AmfAdapter {
            index: 1,
            description: String::from("AMD Radeon RX 6600M"),
            vendor_id: 0x1002,
            device_id: 0x73ff,
        });
        assert_eq!(
            amf.init_hw_device(&surfaces),
            vec![
                "-init_hw_device",
                "d3d11va=dx:1",
                "-init_hw_device",
                "amf=hw@dx",
                "-filter_hw_device",
                "hw"
            ]
        );
    }

    fn video_stream(codec: &str, pix_fmt: &str) -> ProbeResultVideoStream {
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
            pix_fmt: String::from(pix_fmt),
            color_params: Default::default(),
            field_order: None,
            rotation: None,
            closed_captions: None,
            refs: None,
        }
    }

    fn pq_video_stream() -> ProbeResultVideoStream {
        ProbeResultVideoStream {
            profile: String::from("main 10"),
            color_params: ProbeResultColorParams {
                color_range: Some(String::from("tv")),
                color_space: Some(String::from("bt2020nc")),
                color_transfer: Some(String::from("smpte2084")),
                color_primaries: Some(String::from("bt2020")),
                has_hdr10_metadata: true,
            },
            ..video_stream("hevc", "yuv420p10le")
        }
    }

    #[test]
    fn decode_follows_capabilities() {
        let amf = make_amf_with_vpp(&[AMF_SURFACE_NV12, AMF_SURFACE_P010, AMF_SURFACE_BGRA]);
        assert!(amf.can_decode("h264", "high", &PixelFormat::Yuv420p));
        assert!(!amf.can_decode("h264", "high 10", &PixelFormat::Yuv420p10le));
        assert!(amf.can_decode("hevc", "main 10", &PixelFormat::Yuv420p10le));
        assert!(!amf.can_decode("vp9", "profile 0", &PixelFormat::Yuv420p));
        assert!(!amf.can_decode("mpeg2video", "main", &PixelFormat::Yuv420p));
        assert!(!amf.can_decode("mpeg4", "simple", &PixelFormat::Yuv420p));
    }

    #[test]
    fn decoder_requires_the_amf_decoder_in_ffmpeg() {
        let amf = make_amf_with_vpp(&[AMF_SURFACE_NV12, AMF_SURFACE_P010, AMF_SURFACE_BGRA]);
        let decoder = amf
            .make_decoder(&make_ffmpeg_info(), &video_stream("h264", "yuv420p"))
            .unwrap();
        assert!(
            decoder
                .args
                .windows(2)
                .any(|a| a[0] == "-copy_output" && a[1] == "1")
        );

        assert!(
            amf.make_decoder(&make_ffmpeg_info(), &video_stream("mpeg2video", "yuv420p"))
                .is_none()
        );

        assert!(
            amf.make_decoder(&FfmpegInfo::default(), &video_stream("h264", "yuv420p"))
                .is_none()
        );
    }

    #[test]
    fn decode_requires_converter_input_support() {
        // runtime 1.4.31 decodes hevc 10-bit to P010 but its converter has no P010 input
        let amf = make_amf_with_runtime(Some((1, 4, 31, 0)), &[AMF_SURFACE_NV12, AMF_SURFACE_BGRA]);
        assert!(amf.can_decode("hevc", "main", &PixelFormat::Yuv420p));
        assert!(!amf.can_decode("hevc", "main 10", &PixelFormat::Yuv420p10le));
        assert!(
            amf.make_decoder(&make_ffmpeg_info(), &video_stream("hevc", "yuv420p10le"))
                .is_none()
        );
        assert!(
            amf.make_decoder(&make_ffmpeg_info(), &pq_video_stream())
                .is_none()
        );
    }

    #[test]
    fn pq_sources_decode_on_device_when_converter_can_tonemap() {
        // caps still list no P010 input; only the runtime version unlocks pq decode
        let amf = make_amf();
        assert!(!amf.can_decode("hevc", "main 10", &PixelFormat::Yuv420p10le));
        assert!(
            amf.make_decoder(&make_ffmpeg_info(), &video_stream("hevc", "yuv420p10le"))
                .is_none(),
            "sdr 10-bit must stay in software: the converter mangles P010 to NV12"
        );

        let decoder = amf
            .make_decoder(&make_ffmpeg_info(), &pq_video_stream())
            .expect("pq source should decode on the device");
        assert_eq!(decoder.surface, FrameSurface::Amf);

        let hlg = ProbeResultVideoStream {
            color_params: ProbeResultColorParams {
                color_transfer: Some(String::from("arib-std-b67")),
                ..pq_video_stream().color_params
            },
            ..pq_video_stream()
        };
        assert!(amf.make_decoder(&make_ffmpeg_info(), &hlg).is_none());
    }

    #[test]
    fn encoder_is_gated_by_capabilities() {
        let amf = make_amf();
        assert!(amf.can_encode(&EncodeFormat::Hevc, 8));
        assert!(!amf.can_encode(&EncodeFormat::Hevc, 10));
        let info = make_ffmpeg_info();
        assert_eq!(
            amf.codec_for_format(&info, &EncodeFormat::Hevc, 8, None, None)
                .map(|c| c.codec_name),
            Some("hevc_amf")
        );
        assert!(
            amf.codec_for_format(&info, &EncodeFormat::Hevc, 10, None, None)
                .is_none()
        );
        assert!(
            amf.codec_for_format(&info, &EncodeFormat::Mpeg2Video, 8, None, None)
                .is_none()
        );
    }

    #[test]
    fn conservative_build_disables_amf_decode_and_vpp_but_keeps_encode() {
        let amf = make_amf_with_vpp(&[AMF_SURFACE_NV12, AMF_SURFACE_P010, AMF_SURFACE_BGRA]);
        let mut conservative = make_ffmpeg_info();
        conservative.capabilities = crate::ffmpeg_info::FfmpegCapabilities::conservative();
        conservative
            .video_filters
            .insert(KnownVideoFilter::PadAmf.to_string());
        conservative
            .video_filters
            .insert(KnownVideoFilter::OverlayAmf.to_string());

        assert!(
            amf.make_decoder(&conservative, &video_stream("h264", "yuv420p"))
                .is_none()
        );
        assert!(
            amf.format_filter(&conservative, &PixelFormat::Nv12, &hdr_amf_state())
                .is_none()
        );
        assert!(!amf.can_convert_pixel_format(
            &conservative,
            &PixelFormat::Nv12,
            &PixelFormat::Nv12
        ));

        let scale = VideoFilter::Scale(ScaleFilter {
            size: Some(FrameSize {
                width: 1280,
                height: 720,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
            flags: None,
            input_is_anamorphic: false,
        });
        assert!(matches!(
            amf.best_filter(
                &scale,
                &conservative,
                &hdr_amf_state(),
                &VideoFilterOptions::default()
            ),
            VideoFilter::Scale(_)
        ));
        assert!(matches!(
            amf.best_filter(
                &tonemap_filter(PixelFormat::Nv12),
                &conservative,
                &hdr_amf_state(),
                &VideoFilterOptions::default()
            ),
            VideoFilter::ToneMap(_)
        ));
        assert_eq!(
            amf.codec_for_format(&conservative, &EncodeFormat::H264, 8, None, None)
                .map(|c| c.codec_name),
            Some("h264_amf")
        );
    }

    #[test]
    fn upload_follows_converter_formats() {
        let amf = make_amf();
        assert!(amf.accepts_upload_format(&PixelFormat::Nv12));
        assert!(amf.accepts_upload_format(&PixelFormat::Yuv420p));
        assert!(amf.accepts_upload_format(&PixelFormat::Bgra));
        assert!(!amf.accepts_upload_format(&PixelFormat::P010));
    }

    fn make_amf_with_10bit_encode() -> Amf {
        let mut amf = make_amf();
        amf.capabilities
            .supported_encoders
            .get_mut(&VideoFormat::Hevc)
            .unwrap()
            .bit_depths
            .push(10);
        amf
    }

    #[test]
    fn encoder_upload_follows_encoder_capabilities() {
        let eight_bit_only = make_amf();
        assert!(eight_bit_only.accepts_encoder_upload_format(&PixelFormat::Nv12));
        assert!(!eight_bit_only.accepts_encoder_upload_format(&PixelFormat::P010));
        assert!(!eight_bit_only.accepts_encoder_upload_format(&PixelFormat::Yuv420p));
        assert!(!eight_bit_only.accepts_encoder_upload_format(&PixelFormat::Bgra));

        let ten_bit = make_amf_with_10bit_encode();
        assert!(ten_bit.accepts_encoder_upload_format(&PixelFormat::Nv12));
        assert!(ten_bit.accepts_encoder_upload_format(&PixelFormat::P010));
        assert!(!ten_bit.accepts_encoder_upload_format(&PixelFormat::Yuv420p10le));
    }

    fn resolve_amf_chain(
        amf: Amf,
        initial_state: FrameState,
        encoder_pixel_format: PixelFormat,
        filters: Vec<VideoFilter>,
    ) -> Vec<String> {
        let ffmpeg_info = make_ffmpeg_info();
        let mut chain = FilterChain::new(filters.into_iter().map(PipelineFilter::Video).collect());
        chain.evaluate(&initial_state, &ffmpeg_info);
        chain.resolve(
            &ffmpeg_info,
            &Some(HardwareAccel::Amf(amf)),
            &VideoFilterOptions::default(),
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Amf,
                pixel_format: Some(encoder_pixel_format),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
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
    fn ten_bit_software_frames_upload_as_p010_for_encoder() {
        let initial_state = FrameState {
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p10le,
            hdr_format: HdrFormat::None,
            ..hdr_amf_state()
        };
        assert_eq!(
            resolve_amf_chain(
                make_amf_with_10bit_encode(),
                initial_state,
                PixelFormat::P010,
                Vec::new(),
            ),
            vec!["format=p010", "hwupload"]
        );
    }

    #[test]
    fn ten_bit_scale_stays_in_software_when_converter_lacks_p010() {
        let initial_state = FrameState {
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p10le,
            hdr_format: HdrFormat::None,
            ..hdr_amf_state()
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
        let args = resolve_amf_chain(
            make_amf_with_10bit_encode(),
            initial_state,
            PixelFormat::P010,
            vec![scale.into()],
        );
        assert!(args.iter().all(|a| !a.contains("vpp_amf")), "{args:?}");
        assert!(args.iter().any(|a| a.starts_with("scale=")), "{args:?}");
        assert_eq!(
            args.last_chunk::<2>(),
            Some(&[String::from("format=p010"), String::from("hwupload")]),
            "{args:?}"
        );
    }

    #[test]
    fn eight_bit_amf_frames_convert_to_p010_in_software_and_reupload_for_encoder() {
        let initial_state = FrameState {
            surface: FrameSurface::Amf,
            pixel_format: PixelFormat::Nv12,
            hdr_format: HdrFormat::None,
            ..hdr_amf_state()
        };
        assert_eq!(
            resolve_amf_chain(
                make_amf_with_10bit_encode(),
                initial_state,
                PixelFormat::P010,
                Vec::new(),
            ),
            vec!["hwdownload,format=nv12", "format=p010", "hwupload"]
        );
    }

    #[test]
    fn ten_bit_p010_system_frames_convert_to_nv12_in_software_for_8bit_encoder() {
        let initial_state = FrameState {
            surface: FrameSurface::System,
            pixel_format: PixelFormat::P010,
            hdr_format: HdrFormat::None,
            ..hdr_amf_state()
        };
        assert_eq!(
            resolve_amf_chain(
                make_amf_with_10bit_encode(),
                initial_state,
                PixelFormat::Nv12,
                Vec::new(),
            ),
            vec!["format=nv12", "hwupload"]
        );
    }

    #[test]
    fn format_conversion_follows_converter_formats() {
        let amf = make_amf();
        let ffmpeg_info = make_ffmpeg_info();
        assert!(amf.can_convert_pixel_format(&ffmpeg_info, &PixelFormat::Nv12, &PixelFormat::Nv12));
        assert!(amf.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::Nv12,
            &PixelFormat::Yuv420p
        ));
        // the converter lists BGRA, but vpp_amf format= cannot emit alpha formats
        assert!(!amf.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::Nv12,
            &PixelFormat::Bgra
        ));
        assert!(!amf.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::Nv12,
            &PixelFormat::P010
        ));
        assert!(!amf.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::Nv12,
            &PixelFormat::Yuv420p10le
        ));
        assert!(!amf.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::P010,
            &PixelFormat::Nv12
        ));

        let with_p010 = make_amf_with_vpp(&[AMF_SURFACE_NV12, AMF_SURFACE_P010]);
        assert!(with_p010.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::Nv12,
            &PixelFormat::P010
        ));
        assert!(with_p010.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::P010,
            &PixelFormat::Nv12
        ));
        assert!(!with_p010.can_convert_pixel_format(
            &ffmpeg_info,
            &PixelFormat::Nv12,
            &PixelFormat::Bgra
        ));
    }

    #[test]
    fn best_filter_selects_vpp_amf_tonemap_for_hdr_to_8bit_sdr() {
        let amf = make_amf();
        let ffmpeg_info = make_ffmpeg_info();
        let filter_options = VideoFilterOptions::default();

        for hdr_format in [HdrFormat::Hdr10, HdrFormat::Pq] {
            let state = FrameState {
                hdr_format,
                ..hdr_amf_state()
            };
            let result = amf.best_filter(
                &tonemap_filter(PixelFormat::Yuv420p),
                &ffmpeg_info,
                &state,
                &filter_options,
            );
            assert!(
                matches!(
                    result,
                    VideoFilter::VppAmf(VppAmf {
                        tonemap: true,
                        format: Some(PixelFormat::Nv12),
                        ..
                    })
                ),
                "expected vpp_amf tonemap for {hdr_format:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn best_filter_keeps_software_tonemap_when_vpp_amf_cannot_be_used() {
        let amf = make_amf();
        let ffmpeg_info = make_ffmpeg_info();
        let filter_options = VideoFilterOptions::default();

        // 10-bit sdr output: the converter's p010 output skips the gamut mapping
        let result = amf.best_filter(
            &tonemap_filter(PixelFormat::Yuv420p10le),
            &ffmpeg_info,
            &hdr_amf_state(),
            &filter_options,
        );
        assert!(matches!(result, VideoFilter::ToneMap(_)), "got {result:?}");

        // system frames carry no amf surface metadata for the converter to read
        let state = FrameState {
            surface: FrameSurface::System,
            ..hdr_amf_state()
        };
        let result = amf.best_filter(
            &tonemap_filter(PixelFormat::Yuv420p),
            &ffmpeg_info,
            &state,
            &filter_options,
        );
        assert!(matches!(result, VideoFilter::ToneMap(_)), "got {result:?}");

        // only pq input has been verified
        for hdr_format in [HdrFormat::Hlg, HdrFormat::Dv5, HdrFormat::None] {
            let state = FrameState {
                hdr_format,
                ..hdr_amf_state()
            };
            let result = amf.best_filter(
                &tonemap_filter(PixelFormat::Yuv420p),
                &ffmpeg_info,
                &state,
                &filter_options,
            );
            assert!(
                matches!(result, VideoFilter::ToneMap(_)),
                "expected software tonemap for {hdr_format:?}, got {result:?}"
            );
        }

        // no vpp_amf filter in ffmpeg
        let result = amf.best_filter(
            &tonemap_filter(PixelFormat::Yuv420p),
            &FfmpegInfo::default(),
            &hdr_amf_state(),
            &filter_options,
        );
        assert!(matches!(result, VideoFilter::ToneMap(_)), "got {result:?}");

        // runtime too old for the converter's color management
        let old_runtime =
            make_amf_with_runtime(Some((1, 4, 31, 0)), &[AMF_SURFACE_NV12, AMF_SURFACE_BGRA]);
        let result = old_runtime.best_filter(
            &tonemap_filter(PixelFormat::Yuv420p),
            &ffmpeg_info,
            &hdr_amf_state(),
            &filter_options,
        );
        assert!(matches!(result, VideoFilter::ToneMap(_)), "got {result:?}");
    }

    #[test]
    fn tonemap_fuses_with_scale_and_clears_hdr() {
        let scale = VppAmf::scale(FrameSize {
            width: 1920,
            height: 1080,
        });
        let fused = scale.fuse(&VppAmf::tonemap(&make_ffmpeg_info())).unwrap();
        assert_eq!(
            fused.as_arg().as_deref(),
            Some(
                "vpp_amf=w=1920:h=1080:format=nv12:color_profile=bt709:primaries=bt709:trc=bt709,setsar=1"
            )
        );

        let fused = VppAmf::tonemap(&make_ffmpeg_info()).fuse(&scale).unwrap();
        assert_eq!(fused.size, scale.size);
        assert!(fused.tonemap);

        let mut state = hdr_amf_state();
        fused.apply_to(&mut state);
        assert_eq!(state.hdr_format, HdrFormat::None);
        assert_eq!(state.pixel_format, PixelFormat::Nv12);
        assert_eq!(state.surface, FrameSurface::Amf);
        assert_eq!(state.size.width, 1920);
    }

    #[test]
    fn tonemap_does_not_fuse_with_non_nv12_format() {
        let tonemap = VppAmf::tonemap(&make_ffmpeg_info());
        let p010 = VppAmf::format(PixelFormat::P010, &hdr_amf_state(), &make_ffmpeg_info());
        assert!(tonemap.fuse(&p010).is_none());
        assert!(
            p010.fuse(&tonemap)
                .is_some_and(|f| f.format == Some(PixelFormat::Nv12) && f.color == tonemap.color)
        );
    }

    fn sdr_amf_state() -> FrameState {
        FrameState {
            pixel_format: PixelFormat::Nv12,
            hdr_format: HdrFormat::None,
            ..hdr_amf_state()
        }
    }

    #[test]
    fn ten_bit_format_sets_output_color() {
        assert_eq!(
            VppAmf::format(PixelFormat::P010, &sdr_amf_state(), &make_ffmpeg_info())
                .as_arg()
                .as_deref(),
            Some("vpp_amf=format=p010:color_profile=bt709:primaries=bt709:trc=bt709")
        );
        assert_eq!(
            VppAmf::format(PixelFormat::P010, &hdr_amf_state(), &make_ffmpeg_info())
                .as_arg()
                .as_deref(),
            Some("vpp_amf=format=p010:color_profile=bt2020:primaries=bt2020:trc=smpte2084")
        );
        assert_eq!(
            VppAmf::format(PixelFormat::Nv12, &sdr_amf_state(), &make_ffmpeg_info())
                .as_arg()
                .as_deref(),
            Some("vpp_amf=format=nv12")
        );
    }

    #[test]
    fn scale_keeps_output_color_of_fused_format() {
        let scale = VppAmf::scale(FrameSize {
            width: 1920,
            height: 1080,
        });
        let p010 = VppAmf::format(PixelFormat::P010, &sdr_amf_state(), &make_ffmpeg_info());
        let expected = Some(
            "vpp_amf=w=1920:h=1080:format=p010:color_profile=bt709:primaries=bt709:trc=bt709,setsar=1",
        );
        assert_eq!(scale.fuse(&p010).unwrap().as_arg().as_deref(), expected);
        assert_eq!(p010.fuse(&scale).unwrap().as_arg().as_deref(), expected);
    }

    #[test]
    fn ffmpeg_9_uses_renamed_output_color_options() {
        let ffmpeg_info = make_ffmpeg_9_info();
        assert_eq!(
            VppAmf::format(PixelFormat::P010, &hdr_amf_state(), &ffmpeg_info)
                .as_arg()
                .as_deref(),
            Some("vpp_amf=format=p010:color_profile=bt2020:out_primaries=bt2020:out_trc=smpte2084")
        );

        let scale = VppAmf::scale(FrameSize {
            width: 1920,
            height: 1080,
        });
        let p010 = VppAmf::format(PixelFormat::P010, &hdr_amf_state(), &ffmpeg_info);
        let fused = p010.fuse(&VppAmf::tonemap(&ffmpeg_info)).unwrap();
        assert_eq!(
            scale.fuse(&fused).unwrap().as_arg().as_deref(),
            Some(
                "vpp_amf=w=1920:h=1080:format=nv12:color_profile=bt709:out_primaries=bt709:out_trc=bt709,setsar=1"
            )
        );
    }

    #[test]
    fn ffmpeg_9_keeps_source_tags_on_8bit_output() {
        let bt2020_sdr = FrameState {
            color: FrameColor::from(&ProbeResultColorParams {
                color_primaries: Some("bt2020".into()),
                color_transfer: Some("bt2020-10".into()),
                color_space: Some("bt2020nc".into()),
                ..Default::default()
            }),
            hdr_format: HdrFormat::None,
            ..hdr_amf_state()
        };
        assert_eq!(
            VppAmf::format(PixelFormat::Nv12, &bt2020_sdr, &make_ffmpeg_9_info())
                .as_arg()
                .as_deref(),
            Some("vpp_amf=format=nv12:out_primaries=bt2020:out_trc=bt2020-10")
        );
        assert_eq!(
            VppAmf::format(PixelFormat::Nv12, &sdr_amf_state(), &make_ffmpeg_9_info())
                .as_arg()
                .as_deref(),
            Some("vpp_amf=format=nv12")
        );
        // FFmpeg 8 does not pass the frame color to the converter
        assert_eq!(
            VppAmf::format(PixelFormat::Nv12, &bt2020_sdr, &make_ffmpeg_info())
                .as_arg()
                .as_deref(),
            Some("vpp_amf=format=nv12")
        );
    }

    #[test]
    fn best_filter_uses_pad_amf_for_nv12_and_p010() {
        let amf = make_amf();
        let mut info = make_ffmpeg_info();
        info.video_filters
            .insert(KnownVideoFilter::PadAmf.to_string());
        let pad = VideoFilter::Pad(PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        });

        for pf in [PixelFormat::Nv12, PixelFormat::P010] {
            let state = FrameState {
                surface: FrameSurface::Amf,
                pixel_format: pf,
                ..sdr_amf_state()
            };
            let result = amf.best_filter(&pad, &info, &state, &VideoFilterOptions::default());
            assert!(
                matches!(result, VideoFilter::PadAmf(_)),
                "expected PadAmf for {pf:?}, got {result:?}"
            );
            assert_eq!(
                result.as_arg().as_deref(),
                Some("pad_amf=1920:1080:-1:-1:color=black")
            );
        }

        for pf in [
            PixelFormat::Yuv420p,
            PixelFormat::Yuv420p10le,
            PixelFormat::Yuva420p,
            PixelFormat::Bgra,
        ] {
            let state = FrameState {
                surface: FrameSurface::Amf,
                pixel_format: pf,
                ..sdr_amf_state()
            };
            let result = amf.best_filter(&pad, &info, &state, &VideoFilterOptions::default());
            assert!(
                matches!(result, VideoFilter::Pad(_)),
                "expected software Pad for {pf:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn best_overlay_uses_overlay_amf_when_available() {
        use crate::overlay_filter::{OverlaySource, SoftwareOverlay};

        let amf = make_amf();
        let amf_p010 = make_amf_with_vpp(&[AMF_SURFACE_NV12, AMF_SURFACE_P010, AMF_SURFACE_BGRA]);
        let mut info = make_ffmpeg_info();
        info.video_filters
            .insert(KnownVideoFilter::OverlayAmf.to_string());

        let sw_overlay = OverlayFilter {
            kind: OverlayKind::Software(SoftwareOverlay::default()),
            secondary: Vec::new(),
            secondary_initial_state: sdr_amf_state(),
            secondary_source: OverlaySource::Subtitle,
            location: Some(FramePoint { x: 40, y: 20 }),
        };

        // 8-bit AMF -> AmfOverlay(Nv12)
        let res = amf.best_overlay(
            &sw_overlay,
            &info,
            &sdr_amf_state(),
            &VideoFilterOptions::default(),
        );
        assert!(matches!(
            res.kind,
            OverlayKind::Amf(AmfOverlay {
                main_pixel_format: PixelFormat::Nv12
            })
        ));
        assert_eq!(
            res.kind.as_arg(res.location.clone()).as_deref(),
            Some("overlay_amf=x=40:y=20")
        );
        assert_eq!(
            res.kind.as_arg(None).as_deref(),
            Some("overlay_amf=x=(W-w)/2:y=(H-h)/2")
        );

        // 10-bit System without converter P010 stays software
        let sw_10 = FrameState {
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p10le,
            ..sdr_amf_state()
        };
        let res = amf.best_overlay(&sw_overlay, &info, &sw_10, &VideoFilterOptions::default());
        assert!(matches!(res.kind, OverlayKind::Software(_)));

        // 10-bit System with converter P010 uses AmfOverlay(P010)
        let res = amf_p010.best_overlay(&sw_overlay, &info, &sw_10, &VideoFilterOptions::default());
        assert!(matches!(
            res.kind,
            OverlayKind::Amf(AmfOverlay {
                main_pixel_format: PixelFormat::P010
            })
        ));

        // 10-bit already on AMF surface uses AmfOverlay(P010)
        let res = amf.best_overlay(
            &sw_overlay,
            &info,
            &hdr_amf_state(),
            &VideoFilterOptions::default(),
        );
        assert!(matches!(
            res.kind,
            OverlayKind::Amf(AmfOverlay {
                main_pixel_format: PixelFormat::P010
            })
        ));
    }

    #[test]
    fn best_filter_keeps_alpha_scale_in_software() {
        let amf = make_amf();
        let info = make_ffmpeg_info();
        let scale = VideoFilter::Scale(ScaleFilter {
            size: Some(FrameSize {
                width: 192,
                height: 192,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
            input_is_anamorphic: false,
            flags: None,
        });

        for pf in [PixelFormat::Bgra, PixelFormat::Rgba, PixelFormat::Yuva420p] {
            let state = FrameState {
                surface: FrameSurface::System,
                pixel_format: pf,
                ..sdr_amf_state()
            };
            let result = amf.best_filter(&scale, &info, &state, &VideoFilterOptions::default());
            assert!(
                matches!(result, VideoFilter::Scale(_)),
                "expected software Scale for {pf:?}, got {result:?}"
            );
        }
    }

    #[test]
    fn decode_and_vpp_capabilities_gate_stages_independently() {
        use crate::ffmpeg_info::FfmpegCapabilities;
        use crate::overlay_filter::{OverlaySource, SoftwareOverlay};

        let amf = make_amf_with_vpp(&[AMF_SURFACE_NV12, AMF_SURFACE_BGRA]);
        let mut base_info = make_ffmpeg_info();
        base_info
            .video_filters
            .insert(KnownVideoFilter::OverlayAmf.to_string());
        let stream = video_stream("h264", "yuv420p");
        let scale = VideoFilter::Scale(ScaleFilter {
            size: Some(FrameSize {
                width: 1280,
                height: 720,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
            input_is_anamorphic: false,
            flags: None,
        });
        let sw_overlay = OverlayFilter {
            kind: OverlayKind::Software(SoftwareOverlay::default()),
            secondary: Vec::new(),
            secondary_initial_state: sdr_amf_state(),
            secondary_source: OverlaySource::Subtitle,
            location: None,
        };

        for decode in [false, true] {
            for vpp in [false, true] {
                let info = base_info.clone().with_capabilities(FfmpegCapabilities {
                    amf_decode_reliable: decode,
                    amf_vpp_reliable: vpp,
                    ..FfmpegCapabilities::all()
                });
                assert_eq!(amf.make_decoder(&info, &stream).is_some(), decode);
                assert_eq!(
                    matches!(
                        amf.best_filter(
                            &scale,
                            &info,
                            &sdr_amf_state(),
                            &VideoFilterOptions::default(),
                        ),
                        VideoFilter::VppAmf(_)
                    ),
                    vpp
                );
                assert_eq!(
                    matches!(
                        amf.best_overlay(
                            &sw_overlay,
                            &info,
                            &sdr_amf_state(),
                            &VideoFilterOptions::default(),
                        )
                        .kind,
                        OverlayKind::Amf(_)
                    ),
                    vpp
                );
                assert_eq!(
                    amf.format_filter(&info, &PixelFormat::Nv12, &sdr_amf_state())
                        .is_some(),
                    vpp
                );
                assert_eq!(
                    amf.can_convert_pixel_format(&info, &PixelFormat::Nv12, &PixelFormat::Nv12),
                    vpp
                );
            }
        }
    }
}
