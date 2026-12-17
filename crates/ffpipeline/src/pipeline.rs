use std::fmt::Formatter;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use strum::{Display, EnumString};

use crate::ArgVec;
use crate::audio_codec::AudioCodec;
use crate::audio_decoder::AudioDecoder;
use crate::audio_filter::AudioFilter;
use crate::color::FrameColor;
use crate::copy_decision::{
    CopyDecision, CopyDecisions, VideoCopyContext, audio_copy_decision, video_copy_decision,
};
use crate::error::FFPipelineError;
use crate::ffmpeg_info::{FfmpegInfo, KnownVideoFilter};
use crate::filter_chain::{EncoderTarget, FilterChain, PipelineFilter};
use crate::frame_rate::FrameRate;
use crate::frame_size::{FrameSize, parse_aspect_ratio};
use crate::global_option::{GlobalOption, LogLevel};
use crate::hw_accel::{HardwareAccel, HwAccel};
use crate::input::{
    CanvasLayout, FfmpegInputArgs, FfmpegInputRequestContext, GraphicsInput, GraphicsKind,
    InputSettings, InputSource, LocalInputSource, ProbedInput,
};
use crate::output_format::gop_frames;
use crate::output_option::OutputOption;
use crate::output_settings::{
    OutputSettings, ScalingMode, SubtitleMode, VideoFilterOptions, YadifOptions,
};
use crate::overlay_filter::{
    FramePoint, OverlayFilter, OverlayKind, OverlaySource, SoftwareOverlay,
};
use crate::probe::{CodecType, ProbeResultAudioStream, ProbeResultStream, ProbeResultVideoStream};
use crate::video_codec::{MetadataBsf, VideoCodec, VideoEncoder};
use crate::video_decoder::VideoDecoder;
use crate::video_filter::{
    ClipFilter, ColorChannelMixerFilter, CropFilter, DeinterlaceFilter, Dv5WorkaroundFilter,
    EnsureAlphaFilter, FadeFilter, FormatFilter, FpsFilter, LoopFilter, NormalizeChromaFilter,
    PadFilter, ScaleFilter, SetSarFilter, SoftwareDeinterlaceFilter, SoftwareDeinterlaceOptions,
    StillImageBoundaryFilter, SubtitleImageScaleFilter, SubtitlesFilter, ToneMapFilter,
    TransposeDir, TransposeFilter, VideoFilter, VideoFilterOp,
};

pub const KEYFRAME_INTERVAL_SECONDS: u32 = 2;
pub const SEGMENT_SECONDS: u32 = 4;

#[derive(Debug, Clone, Copy, Display, EnumString)]
#[strum(serialize_all = "lowercase")]
pub enum AudioFormat {
    Aac,
    Ac3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kbps(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hz(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, Serialize)]
#[strum(serialize_all = "lowercase")]
pub enum VideoFormat {
    Av1,
    H264,
    Hevc,
    Mpeg2Video,
    Vc1,
    Vp8,
    Vp9,
}

impl VideoFormat {
    /// other codecs carry interlaced content as progressive pictures
    pub fn has_interlaced_coding(&self) -> bool {
        matches!(
            self,
            VideoFormat::H264 | VideoFormat::Mpeg2Video | VideoFormat::Vc1
        )
    }
}

/// The formats next can encode. `VideoFormat` identifies a codec (decode, capability probes);
/// this is the subset a channel can target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, Serialize)]
#[strum(serialize_all = "lowercase")]
pub enum EncodeFormat {
    H264,
    Hevc,
    Mpeg2Video,
}

impl From<EncodeFormat> for VideoFormat {
    fn from(value: EncodeFormat) -> Self {
        match value {
            EncodeFormat::H264 => VideoFormat::H264,
            EncodeFormat::Hevc => VideoFormat::Hevc,
            EncodeFormat::Mpeg2Video => VideoFormat::Mpeg2Video,
        }
    }
}

#[derive(Debug, Copy, Clone, Default)]
pub struct PtsOffset {
    pub duration: Duration,
    pub audio_end: Option<Duration>,
}

impl PtsOffset {
    /// Never overlap previous audio (sample-continuous players drift); video skips ahead instead.
    pub fn start(&self, audio_lead: Duration) -> Duration {
        self.audio_end
            .map_or(self.duration, |end| self.duration.max(end + audio_lead))
    }
}

enum SubtitleBurn<'a> {
    Image {
        stream: &'a ProbeResultVideoStream,
        input: &'a ProbedInput,
        size: FrameSize,
    },
    Text {
        stream: &'a ProbeResultVideoStream,
        input: &'a ProbedInput,
    },
}

pub(crate) struct OutputContext {
    pub(crate) frame_rate: FrameRate,
    pub(crate) audio_codec: AudioCodec,
    pub(crate) audio_channels: Option<u32>,
    pub(crate) video_encoder: VideoEncoder,
    pub(crate) pts_offset: Option<PtsOffset>,
    pub(crate) encoder_target: EncoderTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::Display)]
pub enum FrameSurface {
    System,
    Amf,
    Cuda,
    Qsv,
    Rkmpp,
    Vaapi,
    VideoToolbox,
    Vulkan,
    OpenCL,
}

impl FrameSurface {
    pub(crate) fn device_name(&self) -> Option<&'static str> {
        match self {
            FrameSurface::Amf => Some("amf"),
            FrameSurface::Cuda => Some("cuda"),
            FrameSurface::OpenCL => Some("opencl"),
            FrameSurface::Qsv => Some("qsv"),
            FrameSurface::Rkmpp => Some("rkmpp"),
            FrameSurface::Vaapi => Some("vaapi"),
            FrameSurface::Vulkan => Some("vulkan"),
            FrameSurface::VideoToolbox => Some("videotoolbox"),
            FrameSurface::System => None,
        }
    }
}

pub type SurfaceSet = std::collections::HashSet<FrameSurface>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampling {
    Yuv420,
    Yuv422,
    Yuv444,
    Rgb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Bgra,
    Rgba,
    Yuv420p,
    Yuv420p10le,
    Yuv420p12le,
    Yuv420p16le,
    Yuv422p,
    Yuv422p10le,
    Yuv422p12le,
    Yuv422p16le,
    Yuv444p,
    Yuv444p10le,
    Yuv444p12le,
    Yuv444p16le,
    Yuva420p,
    Yuva420p10le,
    Yuva420p16le,
    Yuva422p,
    Yuva422p10le,
    Yuva422p12le,
    Yuva422p16le,
    Yuva444p,
    Yuva444p10le,
    Yuva444p12le,
    Yuva444p16le,
    Yuvj420p,
    Yuvj422p,
    Yuvj444p,
    Nv12,
    Nv15,
    Nv16,
    Nv20,
    P010,
    P012,
    P016,
    P210,
    P212,
    P216,
    P410,
    P412,
    P416,
    /// never a conversion target
    Unknown,
}

gen_subset!(HwPixelFormat, PixelFormat, Nv12, Nv15, P010);

impl PixelFormat {
    pub fn parse(pix_fmt: &str) -> PixelFormat {
        match pix_fmt.to_lowercase().as_str() {
            "bgra" => PixelFormat::Bgra,
            "rgba" => PixelFormat::Rgba,
            "yuv420p" => PixelFormat::Yuv420p,
            "yuv420p10le" => PixelFormat::Yuv420p10le,
            "yuv420p12le" => PixelFormat::Yuv420p12le,
            "yuv420p16le" => PixelFormat::Yuv420p16le,
            "yuv422p" => PixelFormat::Yuv422p,
            "yuv422p10le" => PixelFormat::Yuv422p10le,
            "yuv422p12le" => PixelFormat::Yuv422p12le,
            "yuv422p16le" => PixelFormat::Yuv422p16le,
            "yuv444p" => PixelFormat::Yuv444p,
            "yuv444p10le" => PixelFormat::Yuv444p10le,
            "yuv444p12le" => PixelFormat::Yuv444p12le,
            "yuv444p16le" => PixelFormat::Yuv444p16le,
            "yuva420p" => PixelFormat::Yuva420p,
            "yuva420p10le" => PixelFormat::Yuva420p10le,
            "yuva420p16le" => PixelFormat::Yuva420p16le,
            "yuva422p" => PixelFormat::Yuva422p,
            "yuva422p10le" => PixelFormat::Yuva422p10le,
            "yuva422p12le" => PixelFormat::Yuva422p12le,
            "yuva422p16le" => PixelFormat::Yuva422p16le,
            "yuva444p" => PixelFormat::Yuva444p,
            "yuva444p10le" => PixelFormat::Yuva444p10le,
            "yuva444p12le" => PixelFormat::Yuva444p12le,
            "yuva444p16le" => PixelFormat::Yuva444p16le,
            "yuvj420p" => PixelFormat::Yuvj420p,
            "yuvj422p" => PixelFormat::Yuvj422p,
            "yuvj444p" => PixelFormat::Yuvj444p,
            "nv12" => PixelFormat::Nv12,
            "nv15" => PixelFormat::Nv15, // only rockchip
            "nv16" => PixelFormat::Nv16,
            "nv20" => PixelFormat::Nv20, // only rockchip
            "p010" | "p010le" => PixelFormat::P010,
            "p012" | "p012le" => PixelFormat::P012,
            "p016" | "p016le" => PixelFormat::P016,
            "p210" | "p210le" => PixelFormat::P210,
            "p212" | "p212le" => PixelFormat::P212,
            "p216" | "p216le" => PixelFormat::P216,
            "p410" | "p410le" => PixelFormat::P410,
            "p412" | "p412le" => PixelFormat::P412,
            "p416" | "p416le" => PixelFormat::P416,
            _ => {
                log::debug!("unknown pixel format {}", pix_fmt);
                PixelFormat::Unknown
            }
        }
    }

    pub fn bit_depth(&self) -> u8 {
        match self {
            PixelFormat::Bgra
            | PixelFormat::Rgba
            | PixelFormat::Yuv420p
            | PixelFormat::Yuv422p
            | PixelFormat::Yuv444p
            | PixelFormat::Yuva420p
            | PixelFormat::Yuva422p
            | PixelFormat::Yuva444p
            | PixelFormat::Yuvj420p
            | PixelFormat::Yuvj422p
            | PixelFormat::Yuvj444p
            | PixelFormat::Nv12
            | PixelFormat::Nv16
            | PixelFormat::Unknown => 8,
            PixelFormat::Yuv420p10le
            | PixelFormat::Yuv422p10le
            | PixelFormat::Yuv444p10le
            | PixelFormat::Yuva420p10le
            | PixelFormat::Yuva422p10le
            | PixelFormat::Yuva444p10le
            | PixelFormat::P010
            | PixelFormat::P210
            | PixelFormat::P410
            | PixelFormat::Nv15
            | PixelFormat::Nv20 => 10,
            PixelFormat::Yuv420p12le
            | PixelFormat::Yuv422p12le
            | PixelFormat::Yuv444p12le
            | PixelFormat::Yuva422p12le
            | PixelFormat::Yuva444p12le
            | PixelFormat::P012
            | PixelFormat::P212
            | PixelFormat::P412 => 12,
            PixelFormat::Yuv420p16le
            | PixelFormat::Yuv422p16le
            | PixelFormat::Yuv444p16le
            | PixelFormat::Yuva420p16le
            | PixelFormat::Yuva422p16le
            | PixelFormat::Yuva444p16le
            | PixelFormat::P016
            | PixelFormat::P216
            | PixelFormat::P416 => 16,
        }
    }

    pub fn sampling(&self) -> Sampling {
        match self {
            PixelFormat::Bgra | PixelFormat::Rgba => Sampling::Rgb,
            PixelFormat::Yuv420p
            | PixelFormat::Yuv420p10le
            | PixelFormat::Yuv420p12le
            | PixelFormat::Yuv420p16le
            | PixelFormat::Yuva420p
            | PixelFormat::Yuva420p10le
            | PixelFormat::Yuva420p16le
            | PixelFormat::Yuvj420p
            | PixelFormat::Nv12
            | PixelFormat::Nv15
            | PixelFormat::P010
            | PixelFormat::P012
            | PixelFormat::P016
            | PixelFormat::Unknown => Sampling::Yuv420,
            PixelFormat::Yuv422p
            | PixelFormat::Yuv422p10le
            | PixelFormat::Yuv422p12le
            | PixelFormat::Yuv422p16le
            | PixelFormat::Yuva422p
            | PixelFormat::Yuva422p10le
            | PixelFormat::Yuva422p12le
            | PixelFormat::Yuva422p16le
            | PixelFormat::Yuvj422p
            | PixelFormat::Nv16
            | PixelFormat::Nv20
            | PixelFormat::P210
            | PixelFormat::P212
            | PixelFormat::P216 => Sampling::Yuv422,
            PixelFormat::Yuv444p
            | PixelFormat::Yuv444p10le
            | PixelFormat::Yuv444p12le
            | PixelFormat::Yuv444p16le
            | PixelFormat::Yuva444p
            | PixelFormat::Yuva444p10le
            | PixelFormat::Yuva444p12le
            | PixelFormat::Yuva444p16le
            | PixelFormat::Yuvj444p
            | PixelFormat::P410
            | PixelFormat::P412
            | PixelFormat::P416 => Sampling::Yuv444,
        }
    }

    pub(crate) fn planar(&self) -> PixelFormat {
        match self {
            PixelFormat::Nv12 => PixelFormat::Yuv420p,
            PixelFormat::Nv16 => PixelFormat::Yuv422p,
            PixelFormat::P010 => PixelFormat::Yuv420p10le,
            PixelFormat::P012 => PixelFormat::Yuv420p12le,
            PixelFormat::P016 => PixelFormat::Yuv420p16le,
            PixelFormat::P210 => PixelFormat::Yuv422p10le,
            PixelFormat::P212 => PixelFormat::Yuv422p12le,
            PixelFormat::P216 => PixelFormat::Yuv422p16le,
            PixelFormat::P410 => PixelFormat::Yuv444p10le,
            PixelFormat::P412 => PixelFormat::Yuv444p12le,
            PixelFormat::P416 => PixelFormat::Yuv444p16le,

            // rockchip; not tested
            PixelFormat::Nv15 => PixelFormat::Yuv420p10le,
            PixelFormat::Nv20 => PixelFormat::Yuv422p10le,

            PixelFormat::Bgra | PixelFormat::Rgba => PixelFormat::Unknown,

            PixelFormat::Yuv420p => PixelFormat::Yuv420p,
            PixelFormat::Yuv420p10le => PixelFormat::Yuv420p10le,
            PixelFormat::Yuv420p12le => PixelFormat::Yuv420p12le,
            PixelFormat::Yuv420p16le => PixelFormat::Yuv420p16le,
            PixelFormat::Yuv422p => PixelFormat::Yuv422p,
            PixelFormat::Yuv422p10le => PixelFormat::Yuv422p10le,
            PixelFormat::Yuv422p12le => PixelFormat::Yuv422p12le,
            PixelFormat::Yuv422p16le => PixelFormat::Yuv422p16le,
            PixelFormat::Yuv444p => PixelFormat::Yuv444p,
            PixelFormat::Yuv444p10le => PixelFormat::Yuv444p10le,
            PixelFormat::Yuv444p12le => PixelFormat::Yuv444p12le,
            PixelFormat::Yuv444p16le => PixelFormat::Yuv444p16le,
            PixelFormat::Yuva420p => PixelFormat::Yuva420p,
            PixelFormat::Yuva420p10le => PixelFormat::Yuva420p10le,
            PixelFormat::Yuva420p16le => PixelFormat::Yuva420p16le,
            PixelFormat::Yuva422p => PixelFormat::Yuva422p,
            PixelFormat::Yuva422p10le => PixelFormat::Yuva422p10le,
            PixelFormat::Yuva422p12le => PixelFormat::Yuva422p12le,
            PixelFormat::Yuva422p16le => PixelFormat::Yuva422p16le,
            PixelFormat::Yuva444p => PixelFormat::Yuva444p,
            PixelFormat::Yuva444p10le => PixelFormat::Yuva444p10le,
            PixelFormat::Yuva444p12le => PixelFormat::Yuva444p12le,
            PixelFormat::Yuva444p16le => PixelFormat::Yuva444p16le,
            PixelFormat::Yuvj420p => PixelFormat::Yuvj420p,
            PixelFormat::Yuvj422p => PixelFormat::Yuvj422p,
            PixelFormat::Yuvj444p => PixelFormat::Yuvj444p,

            PixelFormat::Unknown => PixelFormat::Unknown,
        }
    }

    pub(crate) fn has_alpha(&self) -> bool {
        matches!(
            self,
            PixelFormat::Bgra
                | PixelFormat::Rgba
                | PixelFormat::Yuva420p
                | PixelFormat::Yuva420p10le
                | PixelFormat::Yuva420p16le
                | PixelFormat::Yuva422p
                | PixelFormat::Yuva422p10le
                | PixelFormat::Yuva422p12le
                | PixelFormat::Yuva422p16le
                | PixelFormat::Yuva444p
                | PixelFormat::Yuva444p10le
                | PixelFormat::Yuva444p12le
                | PixelFormat::Yuva444p16le
        )
    }

    pub(crate) fn as_arg(&self) -> &str {
        match self {
            PixelFormat::Bgra => "bgra",
            PixelFormat::Rgba => "rgba",
            PixelFormat::Yuv420p => "yuv420p",
            PixelFormat::Yuv420p10le => "yuv420p10le",
            PixelFormat::Yuv420p12le => "yuv420p12le",
            PixelFormat::Yuv420p16le => "yuv420p16le",
            PixelFormat::Yuv422p => "yuv422p",
            PixelFormat::Yuv422p10le => "yuv422p10le",
            PixelFormat::Yuv422p12le => "yuv422p12le",
            PixelFormat::Yuv422p16le => "yuv422p16le",
            PixelFormat::Yuv444p => "yuv444p",
            PixelFormat::Yuv444p10le => "yuv444p10le",
            PixelFormat::Yuv444p12le => "yuv444p12le",
            PixelFormat::Yuv444p16le => "yuv444p16le",
            PixelFormat::Yuva420p => "yuva420p",
            PixelFormat::Yuva420p10le => "yuva420p10le",
            PixelFormat::Yuva420p16le => "yuva420p16le",
            PixelFormat::Yuva422p => "yuva422p",
            PixelFormat::Yuva422p10le => "yuva422p10le",
            PixelFormat::Yuva422p12le => "yuva422p12le",
            PixelFormat::Yuva422p16le => "yuva422p16le",
            PixelFormat::Yuva444p => "yuva444p",
            PixelFormat::Yuva444p10le => "yuva444p10le",
            PixelFormat::Yuva444p12le => "yuva444p12le",
            PixelFormat::Yuva444p16le => "yuva444p16le",
            PixelFormat::Yuvj420p => "yuvj420p",
            PixelFormat::Yuvj422p => "yuvj422p",
            PixelFormat::Yuvj444p => "yuvj444p",
            PixelFormat::Nv12 => "nv12",
            PixelFormat::Nv15 => "nv15",
            PixelFormat::Nv16 => "nv16",
            PixelFormat::Nv20 => "nv20",
            PixelFormat::P010 => "p010",
            PixelFormat::P012 => "p012",
            PixelFormat::P016 => "p016",
            PixelFormat::P210 => "p210",
            PixelFormat::P212 => "p212",
            PixelFormat::P216 => "p216",
            PixelFormat::P410 => "p410",
            PixelFormat::P412 => "p412",
            PixelFormat::P416 => "p416",
            PixelFormat::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HdrFormat {
    None,
    /// PQ without metadata
    Pq,
    /// PQ with metadata
    Hdr10,
    Hlg,
    Dv5,
}

#[derive(Clone, Debug, derive_more::Display)]
#[display(
    "FrameState(size={},is_anamorphic={},surface={})",
    size,
    is_anamorphic,
    surface
)]
pub struct FrameState {
    pub(crate) size: FrameSize,
    pub(crate) is_anamorphic: bool,
    pub(crate) is_interlaced: bool,
    pub(crate) sample_aspect_ratio: Option<String>,
    pub(crate) display_aspect_ratio: Option<String>,
    pub(crate) surface: FrameSurface,
    pub(crate) pixel_format: PixelFormat,
    pub(crate) color: FrameColor,
    pub(crate) hdr_format: HdrFormat,
    pub(crate) rotation: Option<i32>,
    pub(crate) decoder_frames: bool,
    /// a filter has tagged frames 1:1; until then they carry the container's SAR, which can
    /// disagree with `sample_aspect_ratio` when that came from a hint
    pub(crate) sar_written: bool,
}

impl FrameState {
    pub(crate) fn set_square_pixels(&mut self) {
        self.is_anamorphic = false;
        self.sample_aspect_ratio = Some(String::from("1:1"));
        self.display_aspect_ratio = None;
        self.sar_written = true;
    }

    pub(crate) fn apply_rotation(&mut self) {
        if let Some(dir) = self.rotation.and_then(TransposeDir::from_rotation)
            && dir.is_quarter_turn()
        {
            std::mem::swap(&mut self.size.width, &mut self.size.height);
            // rotation does not make pixels square. hints may omit SAR, so keep DAR.
            for ratio in [
                &mut self.sample_aspect_ratio,
                &mut self.display_aspect_ratio,
            ] {
                *ratio = ratio
                    .as_deref()
                    .and_then(parse_aspect_ratio)
                    .map(|value| (1.0 / value).to_string());
            }
        }

        self.rotation = None;
    }

    /// All tonemap filters output SDR BT.709.
    pub(crate) fn apply_tonemap(&mut self) {
        self.hdr_format = HdrFormat::None;
        self.color = FrameColor::bt709();
    }
}

pub enum PipelineInput {
    Audio {
        input_source: InputSource,
        index: u32,
        path: String,
        seek: Duration,
        channels: u32,
        decoder: AudioDecoder,
        /// Open the file again for audio, even when it is also the video input.
        own_input: bool,
        /// A second demuxer of this file keeps the video's start time.
        own_input_keeps_sync: bool,
    },
    Video {
        input_source: InputSource,
        index: u32,
        path: String,
        seek: Duration,
        realtime: bool,
        decoder: VideoDecoder,
    },
    Subtitle {
        input_source: InputSource,
        index: u32,
        path: String,
        seek: Duration,
        canvas_size: Option<FrameSize>,
        own_input: bool,
        /// A second demuxer of this file can be reopened safely and keeps the video's start time.
        own_input_keeps_sync: bool,
    },
    Graphics {
        input: GraphicsInput,
        layer_index: usize,
        index: u32,
        path: String,
        extra_input_args: ArgVec,
    },
}

impl PipelineInput {
    fn sort_order(&self) -> usize {
        match self {
            PipelineInput::Video { .. } => 0,
            PipelineInput::Audio { .. } => 1,
            PipelineInput::Subtitle { .. } => 2,
            PipelineInput::Graphics { layer_index, .. } => 3 + *layer_index,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StillImageBake {
    pub layer_index: usize,
    pub input_source: InputSource,
    pub stream_index: u32,
    pub filter: String,
    pub pixel_format: PixelFormat,
    pub size: FrameSize,
    pub full_range: bool,
}

#[derive(Debug, Clone)]
pub struct EnvironmentVariable {
    pub key: String,
    pub value: String,
}

pub struct Pipeline {
    ffmpeg_info: FfmpegInfo,
    copy_decisions: CopyDecisions,
    accel: Option<HardwareAccel>,
    filter_options: VideoFilterOptions,
    initial_state: FrameState,

    global_options: Vec<GlobalOption>,
    inputs: Vec<PipelineInput>,
    filter_chain: FilterChain,
    output_options: Vec<OutputOption>,
    env_vars: Vec<EnvironmentVariable>,

    input_request_context: FfmpegInputRequestContext,
    output_context: OutputContext,
    stream_start: Option<Duration>,
    software_fallback_inputs: Option<Box<(InputSettings, OutputSettings)>>,
}

impl Pipeline {
    fn full(
        ffmpeg_info: &FfmpegInfo,
        mut input_settings: InputSettings,
        output_settings: OutputSettings,
    ) -> Result<Pipeline, FFPipelineError> {
        let mut final_output_settings = output_settings;

        if let Some(silence) = input_settings.audio_input.silence_if_missing() {
            log::info!(
                "source {} has no audio stream; using silence",
                input_settings.audio_input.probe_result.path
            );
            input_settings.audio_input = silence;
        }

        if let Some(accel) = &final_output_settings.accel
            && accel
                .known_accel()
                .map(|a| !ffmpeg_info.has_hw_accel(a))
                .unwrap_or(false)
        {
            log::warn!("ffmpeg does not support requested accel {:?}", accel);
            final_output_settings.accel = None;
        }

        let video_transcode = &mut final_output_settings.video.transcode;
        if video_transcode.format == EncodeFormat::Mpeg2Video && video_transcode.bit_depth == 10 {
            log::debug!("mpeg2video does not support 10-bit output, using 8-bit");
            video_transcode.bit_depth = 8;
        }

        let mut duration = input_settings.duration();

        let video_stream = input_settings.select_video_stream()?;
        let audio_stream = input_settings.select_audio_stream()?;
        let graphics_streams: Vec<_> = input_settings
            .graphics_inputs
            .iter()
            .map(|input| input_settings.select_graphics_stream(input))
            .collect();

        let is_still_image = input_settings.video_input.probe_result.is_still_image();

        let subtitle_burn = subtitle_burn(&input_settings, &final_output_settings, video_stream);
        let copy_decisions = copy_decisions(
            &input_settings,
            &final_output_settings,
            video_stream,
            &input_settings.audio_input,
            audio_stream,
            subtitle_burn.as_ref(),
        );

        let audio_codec = match (
            &copy_decisions.audio,
            final_output_settings.audio.transcode.format,
        ) {
            (Some(CopyDecision::Copy), _) => AudioCodec::Copy,
            (_, AudioFormat::Aac) => AudioCodec::Aac,
            (_, AudioFormat::Ac3) => AudioCodec::Ac3,
        };

        match audio_codec {
            AudioCodec::Copy => {}
            AudioCodec::Aac if !ffmpeg_info.has_encoder("aac") => {
                return Err(FFPipelineError::MissingFfmpegDependency(String::from(
                    "audio encoder 'aac'",
                )));
            }
            AudioCodec::Ac3 if !ffmpeg_info.has_encoder("ac3") => {
                return Err(FFPipelineError::MissingFfmpegDependency(String::from(
                    "audio encoder 'ac3'",
                )));
            }
            _ => {}
        }

        if copy_decisions.video != Some(CopyDecision::Copy)
            && let Some(HardwareAccel::Qsv(qsv)) = &final_output_settings.accel
        {
            let has_loudnorm = final_output_settings.audio.transcode.loudness.is_some();
            // includes lavfi silence: any separate audio input hits 0031's
            // 301-frame sync-queue pile-up
            let distinct_audio_input = input_settings.audio_input.probe_result.path
                != input_settings.video_input.probe_result.path;
            if let Some(reason) = qsv_software_fallback_reason(
                ffmpeg_info,
                qsv,
                video_stream,
                audio_codec == AudioCodec::Copy,
                has_loudnorm,
                distinct_audio_input,
            ) {
                log::debug!("falling back to software pipeline for {reason}");
                final_output_settings.accel = None;
            }
        }

        let software_fallback_inputs = if copy_decisions.video != Some(CopyDecision::Copy)
            && audio_codec != AudioCodec::Copy
            && !ffmpeg_info.capabilities().shortest_video_early_release
            && final_output_settings.audio.transcode.loudness.is_some()
            && input_settings.audio_input.probe_result.path
                == input_settings.video_input.probe_result.path
            && matches!(
                &final_output_settings.accel,
                Some(HardwareAccel::Qsv(qsv)) if qsv.capabilities.requires_fixed_pool()
            ) {
            Some(Box::new((
                input_settings.clone(),
                final_output_settings.clone(),
            )))
        } else {
            None
        };

        let hdr = match (
            video_stream.dv_profile,
            video_stream.color_params.color_transfer.as_deref(),
        ) {
            (Some(5), _) => HdrFormat::Dv5,
            (_, Some("smpte2084")) if video_stream.color_params.has_hdr10_metadata => {
                HdrFormat::Hdr10
            }
            (_, Some("smpte2084")) => HdrFormat::Pq,
            (_, Some("arib-std-b67")) => HdrFormat::Hlg,
            _ => HdrFormat::None,
        };

        let video_transcode = &final_output_settings.video.transcode;
        let will_tonemap = hdr != HdrFormat::None;

        // TODO: add target profile to config
        let mut video_encoder = match &copy_decisions.video {
            Some(CopyDecision::Copy) => VideoEncoder::Copy,
            _ => {
                let format = video_transcode.format;
                let bit_depth = video_transcode.bit_depth;
                let hw_codec = final_output_settings
                    .accel
                    .as_ref()
                    .filter(|a| a.can_encode(&format, bit_depth))
                    .and_then(|a| {
                        let codec = a.codec_for_format(
                            ffmpeg_info,
                            &format,
                            bit_depth,
                            video_transcode.size,
                            Some(video_stream),
                        )?;

                        // Without 0027, hevc_amf can emit VPS after SPS/PPS,
                        // breaking hevc_metadata.
                        // will_tonemap must match the HDR->SDR check in optimize().
                        if matches!(a, HardwareAccel::Amf(_))
                            && codec.codec_name == "hevc_amf"
                            && !ffmpeg_info.capabilities().amf_hevc_metadata_reliable
                            && a.metadata_bsf(&codec)
                                .is_some_and(|bsf| bsf.is_active(will_tonemap))
                        {
                            log::debug!(
                                "falling back from hevc_amf to software because HEVC metadata rewriting is required"
                            );
                            return None;
                        }

                        Some(codec)
                    })
                    .filter(|codec| {
                        let available = ffmpeg_info.has_encoder(codec.codec_name);
                        if !available {
                            log::debug!(
                                "ffmpeg lacks hardware encoder '{}'; falling back to software",
                                codec.codec_name
                            );
                        }
                        available
                    });

                let codec = hw_codec.unwrap_or_else(|| match format {
                    EncodeFormat::H264 => VideoCodec::libx264(),
                    EncodeFormat::Hevc => VideoCodec::libx265(),
                    EncodeFormat::Mpeg2Video => VideoCodec::mpeg2video(),
                });

                if !ffmpeg_info.has_encoder(codec.codec_name) {
                    return Err(FFPipelineError::MissingFfmpegDependency(format!(
                        "video encoder '{}'",
                        codec.codec_name
                    )));
                }

                VideoEncoder::Encode(codec)
            }
        };

        // source rate is not probed; 48 kHz matches loudnorm
        let sample_rate = final_output_settings
            .audio
            .transcode
            .sample_rate
            .map_or(48_000, |hz| u64::from(hz.0));
        let audio_lead = Duration::from_nanos(
            (audio_codec.priming_samples() * 1_000_000_000).div_ceil(sample_rate),
        );
        let stream_start = final_output_settings
            .pts_offset
            .map(|offset| offset.start(audio_lead));
        let mut pts_offset = stream_start.map(|duration| PtsOffset {
            duration,
            audio_end: None,
        });
        let mut video_seek = input_settings.video_input.in_point;
        let mut copy_output_options = Vec::new();
        if video_encoder == VideoEncoder::Copy {
            if let Some(copy_seek) = &input_settings.video_copy_seek {
                let frame_duration =
                    Duration::from_secs_f64(1.0 / video_stream.frame_rate.parsed_frame_rate);
                let args = copy_seek.args(duration, frame_duration);
                video_seek = args.input_seek;
                duration = args.duration;
                if let Some(output_seek) = args.output_seek {
                    copy_output_options.push(OutputOption::Seek(output_seek));
                }
                if let Some(offset) = pts_offset.as_mut()
                    && offset.duration > args.ts_offset_correction
                {
                    offset.duration -= args.ts_offset_correction;
                }
            }

            // ffmpeg adds SPS/PPS only before IDR slices, so an open-GOP seek or segment that
            // starts on another I-frame can't decode. HEVC adds them on every IRAP.
            if video_stream.codec == "h264" {
                copy_output_options.push(OutputOption::H264CopyParameterSets);
            }
        }

        let video_decoder = VideoDecoder::new(
            ffmpeg_info,
            video_stream,
            is_still_image,
            &video_encoder,
            final_output_settings.accel.as_ref(),
        );

        if matches!(video_decoder, VideoDecoder::Software)
            && let Some(missing) = ffmpeg_info.missing_software_video_decoder(&video_stream.codec)
        {
            return Err(FFPipelineError::MissingFfmpegDependency(missing));
        }

        let initial_state = FrameState {
            size: FrameSize {
                width: video_stream
                    .width
                    .ok_or(FFPipelineError::VideoInputIsRequired)?,
                height: video_stream
                    .height
                    .ok_or(FFPipelineError::VideoInputIsRequired)?,
            },
            is_anamorphic: video_stream.is_anamorphic(),
            // if user does not want to deinterlace, pretend content is not interlaced
            is_interlaced: video_transcode.deinterlace && video_stream.is_interlaced(),
            sample_aspect_ratio: video_stream.sample_aspect_ratio.to_owned(),
            display_aspect_ratio: video_stream.display_aspect_ratio.to_owned(),
            surface: video_decoder.output_surface(),
            pixel_format: video_decoder
                .output_format(&PixelFormat::parse(video_stream.pix_fmt.as_str())),
            color: FrameColor::from(&video_stream.color_params),
            hdr_format: hdr,
            rotation: video_stream.rotation,
            decoder_frames: video_decoder.output_surface() != FrameSurface::System,
            sar_written: false,
        };

        // copy can't change the rate; only items already at the target are copied
        let output_frame_rate = final_output_settings
            .frame_rate
            .clone()
            .filter(|_| video_encoder != VideoEncoder::Copy);
        let frame_rate = output_frame_rate
            .clone()
            .unwrap_or_else(|| video_stream.frame_rate.to_owned());

        if let VideoEncoder::Encode(codec) = &mut video_encoder {
            if !video_transcode.b_frames {
                codec.options.extend(args!["-bf", "0"]);
            }
            if let Some(accel) = &final_output_settings.accel {
                let gop_options = accel.encoder_gop_options(
                    codec,
                    gop_frames(&frame_rate),
                    video_transcode.b_frames,
                );
                codec.options.extend(gop_options);
            }
        }

        let output_context = OutputContext {
            audio_codec,
            audio_channels: final_output_settings.audio.transcode.channels,
            video_encoder: video_encoder.clone(),
            pts_offset,
            frame_rate,
            encoder_target: EncoderTarget {
                surface: video_encoder.preferred_surface(),
                pixel_format: video_encoder.preferred_pixel_format(video_transcode.bit_depth),
                also_accepts: video_encoder.also_accepts(video_transcode.bit_depth),
                limited_range: match (&video_encoder, &final_output_settings.accel) {
                    (VideoEncoder::Encode(codec), Some(accel)) => {
                        accel.encoder_requires_limited_range(codec)
                    }
                    _ => false,
                },
            },
        };

        let mut filters = vec![
            PipelineFilter::Audio(AudioFilter::LoudNorm {
                settings: final_output_settings.audio.transcode.loudness.clone(),
                sample_rate: final_output_settings.audio.transcode.sample_rate,
            }),
            PipelineFilter::Audio(AudioFilter::Resample),
            PipelineFilter::Audio(AudioFilter::Pad),
        ];

        filters.extend([
            PipelineFilter::Video(
                LoopFilter {
                    is_still_image,
                    loops: None,
                }
                .into(),
            ),
            PipelineFilter::Video(Dv5WorkaroundFilter.into()),
        ]);

        // tonemap first when decoded with vulkan (for libplacebo), or when not downscaling
        let source = initial_state.size;
        let tonemap_first = video_decoder.output_surface() == FrameSurface::Vulkan
            || video_transcode
                .size
                .is_none_or(|target| target.pixel_count() >= source.pixel_count());

        let tonemap = PipelineFilter::Video(
            ToneMapFilter {
                algorithm: video_transcode.filter_options.tonemap.tonemap.clone(),
                output_format: match video_transcode.bit_depth {
                    10 => PixelFormat::Yuv420p10le,
                    _ => PixelFormat::Yuv420p,
                },
            }
            .into(),
        );

        let geometry_filters = [
            PipelineFilter::Video(
                DeinterlaceFilter {
                    filter: SoftwareDeinterlaceFilter::Yadif(YadifOptions::default()),
                    options: SoftwareDeinterlaceOptions {
                        bwdif: video_transcode.filter_options.bwdif.clone(),
                        w3fdif: video_transcode.filter_options.w3fdif.clone(),
                        yadif: video_transcode.filter_options.yadif.clone(),
                    },
                    input_is_interlaced: initial_state.is_interlaced,
                }
                .into(),
            ),
            // after deinterlace, which can double the rate; before the rest, so it runs at the
            // target rate
            PipelineFilter::Video(
                FpsFilter {
                    frame_rate: output_frame_rate.clone(),
                }
                .into(),
            ),
            PipelineFilter::Video(TransposeFilter::default().into()),
            PipelineFilter::Video(
                ScaleFilter {
                    size: video_transcode.size,
                    scaling_mode: video_transcode.scaling_mode,
                    input_is_anamorphic: initial_state.is_anamorphic,
                    flags: video_transcode.filter_options.scale.flags.clone(),
                }
                .into(),
            ),
            PipelineFilter::Video(NormalizeChromaFilter.into()),
            PipelineFilter::Video(
                CropFilter {
                    size: video_transcode.size,
                    scaling_mode: video_transcode.scaling_mode,
                }
                .into(),
            ),
        ];

        // always pad after tonemap; qsv on windows ignores pad color with some hdr content
        let pad = PipelineFilter::Video(
            PadFilter {
                size: video_transcode.size,
                scaling_mode: video_transcode.scaling_mode,
            }
            .into(),
        );

        if tonemap_first {
            filters.push(tonemap);
            filters.extend(geometry_filters);
        } else {
            filters.extend(geometry_filters);
            filters.push(tonemap);
        }
        filters.push(pad);
        filters.push(PipelineFilter::Video(SetSarFilter.into()));

        let mut inputs = vec![
            PipelineInput::Audio {
                input_source: input_settings.audio_input.input_source.to_owned(),
                index: audio_stream.stream_index,
                path: input_settings.audio_input.probe_result.path.to_owned(),
                seek: input_settings.audio_input.in_point,
                channels: audio_stream.channels,
                decoder: AudioDecoder::new(audio_stream, &final_output_settings),
                // decided in optimize, once overlay surfaces are resolved
                own_input: false,
                own_input_keeps_sync: own_input_keeps_sync(
                    input_settings
                        .audio_input
                        .probe_result
                        .format_name
                        .as_deref(),
                ),
            },
            PipelineInput::Video {
                input_source: input_settings.video_input.input_source.to_owned(),
                index: video_stream.stream_index,
                path: input_settings.video_input.probe_result.path.to_owned(),
                seek: if is_still_image {
                    Duration::ZERO
                } else {
                    video_seek
                },
                realtime: final_output_settings.realtime && !final_output_settings.is_live,
                decoder: video_decoder,
            },
        ];

        match subtitle_burn {
            Some(SubtitleBurn::Image {
                stream: subtitle_stream,
                input: subtitle_input,
                size,
            }) => {
                let subtitle_seek = if subtitle_input.probe_result.path
                    == input_settings.video_input.probe_result.path
                {
                    video_seek
                } else {
                    subtitle_input.in_point
                };
                inputs.push(PipelineInput::Subtitle {
                    input_source: subtitle_input.input_source.to_owned(),
                    index: subtitle_stream.stream_index,
                    path: subtitle_input.probe_result.path.to_owned(),
                    seek: subtitle_seek,
                    canvas_size: unknown_pgs_canvas_size(subtitle_stream),
                    own_input: false,
                    own_input_keeps_sync: can_reopen_input(
                        &subtitle_input.input_source,
                        subtitle_input.probe_result.format_name.as_deref(),
                    ),
                });

                let secondary_initial_state = FrameState {
                    size,
                    is_anamorphic: subtitle_stream.is_anamorphic(),
                    is_interlaced: false,
                    sample_aspect_ratio: subtitle_stream.sample_aspect_ratio.to_owned(),
                    display_aspect_ratio: subtitle_stream.display_aspect_ratio.to_owned(),
                    surface: FrameSurface::System,
                    pixel_format: if subtitle_stream.pix_fmt.is_empty() {
                        PixelFormat::Bgra
                    } else {
                        PixelFormat::parse(&subtitle_stream.pix_fmt)
                    },
                    color: FrameColor::from(&subtitle_stream.color_params),
                    hdr_format: HdrFormat::None,
                    rotation: None,
                    decoder_frames: false,
                    sar_written: false,
                };

                filters.push(PipelineFilter::Overlay(OverlayFilter {
                    kind: SoftwareOverlay::default().into(),
                    secondary: vec![
                        SubtitleImageScaleFilter {
                            size,
                            flags: video_transcode.filter_options.scale.flags.clone(),
                        }
                        .into(),
                    ],
                    secondary_initial_state,
                    secondary_source: OverlaySource::Subtitle,
                    location: None,
                }));
            }
            Some(SubtitleBurn::Text {
                stream: subtitle_stream,
                input: subtitle_input,
            }) => {
                // only use force_style with SRT, which doesn't have any styling of its own
                let mut final_force_style = None;
                if subtitle_stream.codec == "srt" || subtitle_stream.codec == "subrip" {
                    final_force_style = final_output_settings.subtitle_force_style;
                }

                let subtitle_index = subtitle_input
                    .probe_result
                    .streams
                    .iter()
                    .filter_map(|s| match s {
                        ProbeResultStream::Video(v) if v.codec_type == CodecType::Subtitle => {
                            Some(v.stream_index)
                        }
                        _ => None,
                    })
                    .position(|index| index == subtitle_stream.stream_index)
                    .unwrap_or(0);

                filters.push(PipelineFilter::Video(
                    SubtitlesFilter {
                        path: subtitle_input.probe_result.path.to_owned(),
                        subtitle_index,
                        seek: subtitle_input.in_point,
                        fonts_folder: final_output_settings.fonts_folder.to_owned(),
                        force_style: final_force_style,
                    }
                    .into(),
                ))
            }
            None => {}
        }

        for (graphics_input, graphics_stream) in
            input_settings.graphics_inputs.iter().zip(graphics_streams)
        {
            let Some(graphics_stream) = graphics_stream else {
                return Err(FFPipelineError::GraphicsStreamNotFound(
                    graphics_input.layer_index,
                ));
            };
            let (Some(height), Some(width)) = (graphics_stream.height, graphics_stream.width)
            else {
                return Err(FFPipelineError::GraphicsStreamNotFound(
                    graphics_input.layer_index,
                ));
            };
            let video_size = video_transcode.size.as_ref().unwrap_or(&initial_state.size);

            // hw overlays don't clip reliably (vaapi rects are int16), so crop to the visible part
            let mut canvas_clip = None;
            if let GraphicsKind::Canvas(CanvasLayout::Region { origin }) = &graphics_input.kind {
                let visible = FrameSize {
                    width: video_size.width.saturating_sub(origin.x).min(width),
                    height: video_size.height.saturating_sub(origin.y).min(height),
                };
                if visible.width == 0 || visible.height == 0 {
                    log::warn!(
                        "canvas graphics layer {} ({}x{} at {},{}) is outside the {}x{} output; skipping it",
                        graphics_input.layer_index,
                        width,
                        height,
                        origin.x,
                        origin.y,
                        video_size.width,
                        video_size.height
                    );
                    continue;
                }
                if visible != (FrameSize { width, height }) {
                    log::warn!(
                        "canvas graphics layer {} ({}x{} at {},{}) extends past the {}x{} output; clipping it to {}x{}",
                        graphics_input.layer_index,
                        width,
                        height,
                        origin.x,
                        origin.y,
                        video_size.width,
                        video_size.height,
                        visible.width,
                        visible.height
                    );
                    canvas_clip = Some(ClipFilter { size: visible });
                }
            }

            let extra_input_args = if graphics_input.kind.is_canvas() {
                let mut canvas_args =
                    if graphics_input.probe_result.format_name.as_deref() == Some("image2pipe") {
                        let mut pipe_args = args![
                            "-f",
                            "image2pipe",
                            "-framerate",
                            output_context.frame_rate.r_frame_rate.clone()
                        ];
                        if !graphics_stream.codec.is_empty() {
                            pipe_args.extend(args!["-vcodec", graphics_stream.codec.clone()]);
                        }
                        pipe_args
                    } else {
                        ArgVec::new()
                    };

                // local canvas shouldn't restart from beginning after bursting
                let seek = input_settings.playout_offset + graphics_input.in_point;
                if seek > Duration::ZERO
                    && matches!(graphics_input.input_source, InputSource::Local(_))
                {
                    canvas_args.extend(args![
                        "-ss",
                        format!("{}ms", seek.as_millis()),
                        "-t",
                        format!("{}ms", duration.as_millis())
                    ]);
                } else {
                    canvas_args.extend(args!["-t", format!("{}ms", duration.as_millis())]);
                }
                canvas_args
            } else if graphics_stream.is_still_image() {
                // loop the input, not in the graph: ffmpeg rebuilds the filtergraph when the main
                // input's frames change mid-stream, and a rebuilt graph only gets new frames
                args![
                    "-loop",
                    "1",
                    "-framerate",
                    output_context.frame_rate.r_frame_rate.clone(),
                    "-t",
                    format!("{}ms", duration.as_millis())
                ]
            } else if graphics_stream.codec == "gif" || graphics_stream.codec == "apng" {
                args![
                    "-ignore_loop",
                    "0",
                    "-t",
                    format!("{}ms", duration.as_millis())
                ]
            } else {
                args![
                    "-stream_loop",
                    "-1",
                    "-t",
                    format!("{}ms", duration.as_millis())
                ]
            };

            inputs.push(PipelineInput::Graphics {
                input: graphics_input.clone(),
                layer_index: graphics_input.layer_index,
                index: graphics_stream.stream_index,
                path: graphics_input.probe_result.path.to_owned(),
                extra_input_args,
            });

            let secondary_initial_state = FrameState {
                size: FrameSize { width, height },
                is_anamorphic: false,
                is_interlaced: false,
                sample_aspect_ratio: Some(String::from("1:1")),
                display_aspect_ratio: None,
                surface: FrameSurface::System,
                pixel_format: if graphics_stream.pix_fmt.is_empty() {
                    PixelFormat::Bgra
                } else {
                    PixelFormat::parse(&graphics_stream.pix_fmt)
                },
                color: FrameColor::from(&graphics_stream.color_params),
                hdr_format: HdrFormat::None,
                rotation: None,
                decoder_frames: false,
                sar_written: false,
            };

            // a full-frame canvas size mismatch means stale playout metadata, so scale instead of
            // failing the item. a region canvas is never scaled
            let canvas_needs_scale = matches!(
                graphics_input.kind,
                GraphicsKind::Canvas(CanvasLayout::FullFrame)
            ) && video_size != &secondary_initial_state.size;
            if canvas_needs_scale {
                log::warn!(
                    "canvas graphics layer {} is {}x{} but output is {}x{}; scaling in software",
                    graphics_input.layer_index,
                    secondary_initial_state.size.width,
                    secondary_initial_state.size.height,
                    video_size.width,
                    video_size.height
                );
            }

            let source_content_size = match video_transcode.scaling_mode {
                ScalingMode::ScaleAndPad => {
                    let mut rotated_state = initial_state.clone();
                    rotated_state.apply_rotation();
                    video_size.square_pixel_size_contain(&rotated_state)
                }
                ScalingMode::Crop | ScalingMode::Stretch => *video_size,
            };

            let (scaled_size, location, fade_filters, opacity) = match &graphics_input.kind {
                GraphicsKind::Canvas(layout) => {
                    let origin = match layout {
                        CanvasLayout::FullFrame => FramePoint { x: 0, y: 0 },
                        CanvasLayout::Region { origin } => origin.clone(),
                    };
                    (FrameSize { width, height }, Some(origin), vec![], 1.0)
                }
                GraphicsKind::Media(options) => {
                    let size =
                        options.scaled_size(FrameSize { width, height }, video_transcode.size);
                    (
                        size,
                        Some(options.frame_location(&source_content_size, &size, video_size)),
                        FadeFilter::for_graphics(
                            options.timing.as_ref(),
                            input_settings.start,
                            input_settings.playout_offset,
                            duration,
                        ),
                        options.opacity_percent.unwrap_or(100.0) / 100.0,
                    )
                }
            };

            let ensure_alpha_filter: VideoFilter = EnsureAlphaFilter {
                format: match secondary_initial_state.pixel_format.bit_depth() {
                    10.. => PixelFormat::Yuva420p10le,
                    _ => PixelFormat::Bgra,
                },
            }
            .into();

            let mut secondary_filters: Vec<VideoFilter> = if graphics_input.kind.is_canvas() {
                // convert to bgra, not yuva420p: most hw overlays upload bgra, and yuva420p
                // removes chroma detail. evaluate removes this filter for a bgra canvas. the
                // filter also keeps alpha for formats that `PixelFormat::parse` does not know
                let mut filters: Vec<VideoFilter> = vec![
                    FormatFilter {
                        format: PixelFormat::Bgra,
                    }
                    .into(),
                ];
                if let Some(clip) = canvas_clip {
                    filters.push(clip.into());
                }
                if canvas_needs_scale {
                    // stretch, not contain: the canvas has to stay exactly the output size or
                    // the (0,0) overlay would pin a smaller canvas to the top left corner
                    filters.push(
                        ScaleFilter {
                            size: Some(*video_size),
                            scaling_mode: ScalingMode::Stretch,
                            input_is_anamorphic: false,
                            flags: video_transcode.filter_options.scale.flags.clone(),
                        }
                        .into(),
                    );
                }
                filters
            } else {
                let mut filters = vec![
                    ensure_alpha_filter,
                    ColorChannelMixerFilter { alpha: opacity }.into(),
                    ScaleFilter {
                        size: Some(scaled_size),
                        scaling_mode: ScalingMode::ScaleAndPad,
                        input_is_anamorphic: false,
                        flags: video_transcode.filter_options.scale.flags.clone(),
                    }
                    .into(),
                ];
                if graphics_stream.is_still_image() {
                    filters.push(StillImageBoundaryFilter.into());
                }
                filters
            };

            secondary_filters.extend(fade_filters.iter().map(|f| f.clone().into()));

            filters.push(PipelineFilter::Overlay(OverlayFilter {
                kind: SoftwareOverlay::default().into(),
                secondary: secondary_filters,
                secondary_initial_state,
                secondary_source: OverlaySource::Graphics(graphics_input.layer_index),
                location,
            }));
        }

        let mut env_vars = Vec::new();

        if let Some(reports_folder) = final_output_settings
            .reports_folder
            .as_deref()
            .filter(|s| !s.is_empty())
            && let Some(report_id) = final_output_settings
                .report_id
                .as_deref()
                .filter(|s| !s.is_empty())
        {
            let folder = PathBuf::from(reports_folder);
            if let Err(err) = std::fs::create_dir_all(&folder) {
                log::warn!("failed to create ffmpeg reports folder: {err}; will not save report");
            } else {
                let file = folder
                    .join(format!(".in-flight-{}.log", report_id))
                    .to_string_lossy()
                    .to_string()
                    .replace(r"%", r"%%");

                #[cfg(target_os = "windows")]
                let mut file = file;

                #[cfg(target_os = "windows")]
                {
                    file = file.replace(r"\", r"/").replace(r":/", r"\:/");
                }

                env_vars = vec![EnvironmentVariable {
                    key: String::from("FFREPORT"),
                    value: format!("file={file}:level=32"),
                }]
            }
        }

        if let VideoEncoder::Encode(codec) = &video_encoder
            && let Some(accel) = &final_output_settings.accel
        {
            filters.extend(
                accel
                    .encoder_filters(codec)
                    .into_iter()
                    .map(PipelineFilter::Video),
            );
        }

        let input_request_context = FfmpegInputRequestContext {
            channel_number: input_settings.channel_number.clone(),
            playout_offset: input_settings.playout_offset,
            duration,
            frame_rate: output_context.frame_rate.r_frame_rate.clone(),
        };

        Ok(Pipeline {
            ffmpeg_info: ffmpeg_info.clone(),
            copy_decisions,
            accel: final_output_settings.accel.clone(),
            filter_options: final_output_settings.video.transcode.filter_options,
            initial_state: initial_state.clone(),
            global_options: vec![
                // hardware accel should use a single thread
                GlobalOption::Threads(match &final_output_settings.accel {
                    Some(_) => 1,
                    _ => 0,
                }),
                GlobalOption::NoStdIn,
                GlobalOption::HideBanner,
                GlobalOption::LogLevel(LogLevel::Error),
                GlobalOption::StandardFormatFlags,
            ],
            inputs,
            filter_chain: FilterChain::new(filters),
            output_options: [
                OutputOption::NoDemuxDecodeDelay,
                OutputOption::MovFlagsFastStart,
                OutputOption::CudaNoAutoScale,
                OutputOption::AudioCodec(audio_codec),
                OutputOption::AudioBitrate(final_output_settings.audio.transcode.bitrate),
                OutputOption::AudioBuffer(final_output_settings.audio.transcode.buffer),
                OutputOption::AudioChannels(final_output_settings.audio.transcode.channels),
                OutputOption::AudioSampleRate(final_output_settings.audio.transcode.sample_rate),
                OutputOption::VideoCodec(video_encoder),
            ]
            .into_iter()
            .chain(copy_output_options)
            .chain([
                OutputOption::VideoBitrate(final_output_settings.video.transcode.bitrate),
                OutputOption::VideoBuffer(final_output_settings.video.transcode.buffer),
                OutputOption::DoNotMapMetadata,
                OutputOption::Duration(duration),
                // apad does not end; stop at the end of video
                OutputOption::Shortest(None),
                OutputOption::TsOffset(pts_offset),
                OutputOption::VideoTrackTimeScale(90_000),
                OutputOption::FrameRate(output_frame_rate),
                OutputOption::Format(final_output_settings.format),
            ])
            .collect(),
            input_request_context,
            output_context,
            env_vars,
            stream_start,
            software_fallback_inputs,
        })
    }

    pub fn copy_decisions(&self) -> &CopyDecisions {
        &self.copy_decisions
    }

    pub fn stream_start(&self) -> Option<Duration> {
        self.stream_start
    }

    pub fn optimize(&mut self) -> Result<(), FFPipelineError> {
        // audio copy shouldn't have bitrate etc
        if self.output_context.audio_codec == AudioCodec::Copy {
            self.output_options.retain(|o| {
                !matches!(
                    o,
                    OutputOption::AudioBitrate(_)
                        | OutputOption::AudioBuffer(_)
                        | OutputOption::AudioChannels(_)
                        | OutputOption::AudioSampleRate(_)
                        | OutputOption::Shortest(_)
                )
            });

            self.filter_chain.disable_audio();
        };

        // remove audio channels output option if input channel count matches;
        // aac with more than 2 channels still needs it to normalize layout
        let aac_surround = self.output_context.audio_codec == AudioCodec::Aac
            && self.output_context.audio_channels.is_some_and(|c| c > 2);
        if let Some(audio_channels) = self.inputs.iter().find_map(|s| match s {
            PipelineInput::Audio { channels, .. } => Some(channels),
            _ => None,
        }) && Some(audio_channels) == self.output_context.audio_channels.as_ref()
            && !aac_surround
        {
            self.output_options
                .retain(|o| !matches!(o, OutputOption::AudioChannels(_)));
        }

        // video copy shouldn't have bitrate, etc
        if self.output_context.video_encoder == VideoEncoder::Copy {
            self.output_options.retain(|o| {
                !matches!(
                    o,
                    OutputOption::VideoBitrate(_) | OutputOption::VideoBuffer(_)
                )
            });

            self.filter_chain.disable_video();
        }

        let final_state = self
            .filter_chain
            .evaluate(&self.initial_state, &self.ffmpeg_info);

        // ffmpeg keeps only the last -bsf:v, so all header fixups share one filter
        let tonemapped = self.initial_state.hdr_format != HdrFormat::None
            && final_state.hdr_format == HdrFormat::None;
        if let VideoEncoder::Encode(codec) = &self.output_context.video_encoder
            && let Some(bsf) = self
                .accel
                .as_ref()
                .and_then(|a| a.metadata_bsf(codec))
                .filter(|bsf| bsf.is_active(tonemapped))
                .map(|bsf| MetadataBsf {
                    bt709: bsf.bt709 && tonemapped,
                    ..bsf
                })
            && let Some(index) = self
                .output_options
                .iter()
                .position(|o| matches!(o, OutputOption::VideoCodec(_)))
        {
            self.output_options
                .insert(index + 1, OutputOption::VideoMetadata(bsf));
        }
        self.filter_chain.resolve(
            &self.ffmpeg_info,
            &self.accel,
            &self.filter_options,
            &self.initial_state,
            &self.output_context.encoder_target,
        );

        // prepend decoder filters;
        // this is a special case that's only really needed for CUDA's hwupload workaround
        if let Some(video_decoder) = self.inputs.iter().find_map(|s| match s {
            PipelineInput::Video { decoder, .. } => Some(decoder),
            _ => None,
        }) {
            self.filter_chain.prepend(video_decoder.filters());
        }

        self.filter_chain.optimize();

        if self.audio_needs_own_input() {
            for input in &mut self.inputs {
                if let PipelineInput::Audio { own_input, .. } = input {
                    *own_input = true;
                }
            }
        }

        if self.qsv_fixed_pool_needs_software_fallback()
            && let Some(fallback_inputs) = self.software_fallback_inputs.take()
        {
            let (input_settings, mut output_settings) = *fallback_inputs;
            log::debug!(
                "falling back to software pipeline for fixed-pool QSV loudnorm with shared demuxer without shortest_video_early_release"
            );
            output_settings.accel = None;
            *self = Pipeline::full(&self.ffmpeg_info, input_settings, output_settings)?;
            return self.optimize();
        }

        if self.subtitle_needs_own_input() {
            for input in &mut self.inputs {
                if let PipelineInput::Subtitle { own_input, .. } = input {
                    *own_input = true;
                }
            }
        }

        if self.shortest_needs_small_buffer() {
            for option in &mut self.output_options {
                if let OutputOption::Shortest(buffer) = option {
                    *buffer = Some(Duration::from_millis(100));
                }
            }
        }

        if let Some(accel) = &self.accel {
            let mut surfaces = self.filter_chain.surfaces().clone();
            surfaces.insert(self.initial_state.surface);
            surfaces.insert(self.output_context.encoder_target.surface);
            if surfaces.iter().any(|s| *s != FrameSurface::System) {
                let args = accel.init_hw_device(&surfaces);
                self.global_options.push(GlobalOption::InitHwDevice(args));
            }
        }

        self.validate()
    }

    fn validate(&self) -> Result<(), FFPipelineError> {
        if self.output_context.video_encoder == VideoEncoder::Copy {
            return Ok(());
        }

        for filter in &self.filter_chain.filters {
            match filter {
                PipelineFilter::Video(VideoFilter::ToneMap(_)) => {
                    for required in [KnownVideoFilter::Zscale, KnownVideoFilter::Tonemap] {
                        if !self.ffmpeg_info.has_video_filter(&required) {
                            return Err(FFPipelineError::MissingFfmpegDependency(format!(
                                "video filter '{required}' for software HDR tonemapping"
                            )));
                        }
                    }
                }
                PipelineFilter::Video(VideoFilter::Subtitles(_))
                    if !self
                        .ffmpeg_info
                        .has_video_filter(&KnownVideoFilter::Subtitles) =>
                {
                    return Err(FFPipelineError::MissingFfmpegDependency(String::from(
                        "video filter 'subtitles' (libass) for text subtitle burn-in",
                    )));
                }
                _ => {}
            }
        }

        Ok(())
    }

    /// With a shared demuxer, video read ahead of late audio waits in overlay_qsv or -shortest
    /// and uses up a fixed qsv pool (runtime < 2.9). Audio is late when loudnorm holds back ~3 s
    /// behind a slow canvas, or when the file stores it seconds after the video (some ASF).
    fn audio_needs_own_input(&self) -> bool {
        if !self
            .ffmpeg_info
            .capabilities()
            .shortest_schedules_separate_inputs
        {
            return false;
        }

        // rkmpp tests time out with loudnorm
        if let Some(HardwareAccel::Rkmpp(_)) = &self.accel
            && self.has_loudnorm()
        {
            return true;
        }

        let Some(HardwareAccel::Qsv(qsv)) = &self.accel else {
            return false;
        };

        let canvas_layers: Vec<usize> = self
            .inputs
            .iter()
            .filter_map(|i| match i {
                PipelineInput::Graphics {
                    input, layer_index, ..
                } if input.kind.is_canvas() => Some(*layer_index),
                _ => None,
            })
            .collect();

        let qsv_overlays_canvas = self.filter_chain.filters.iter().any(|f| {
            matches!(
                f,
                PipelineFilter::Overlay(OverlayFilter {
                    kind: OverlayKind::Qsv(_),
                    secondary_source: OverlaySource::Graphics(layer),
                    ..
                }) if canvas_layers.contains(layer)
            )
        });

        let loudnorm_with_canvas = self.has_loudnorm() && qsv_overlays_canvas;

        let keeps_sync = self.inputs.iter().any(|i| {
            matches!(
                i,
                PipelineInput::Audio {
                    own_input_keeps_sync: true,
                    ..
                }
            )
        });

        qsv.capabilities.requires_fixed_pool() && (loudnorm_with_canvas || keeps_sync)
    }

    fn audio_shares_video_demuxer(&self) -> bool {
        let Some(video_path) = self.inputs.iter().find_map(|i| match i {
            PipelineInput::Video { path, .. } => Some(path.as_str()),
            _ => None,
        }) else {
            return false;
        };

        self.inputs.iter().any(|i| {
            matches!(
                i,
                PipelineInput::Audio {
                    path,
                    own_input: false,
                    ..
                } if path == video_path
            )
        })
    }

    fn qsv_fixed_pool_needs_software_fallback(&self) -> bool {
        let Some(HardwareAccel::Qsv(qsv)) = &self.accel else {
            return false;
        };

        !self.ffmpeg_info.capabilities().shortest_video_early_release
            && self.output_context.video_encoder != VideoEncoder::Copy
            && self.output_context.audio_codec != AudioCodec::Copy
            && qsv.capabilities.requires_fixed_pool()
            && self.has_loudnorm()
            && self.audio_shares_video_demuxer()
    }

    /// loudnorm delays audio by ~3 s, so -shortest queues uncompressed video frames in `sq_enc`
    /// until audio arrives. With `0054`, early release drains video frames once their FIFO span
    /// reaches 0.1 s without touching audio timestamps.
    fn shortest_needs_small_buffer(&self) -> bool {
        self.ffmpeg_info.capabilities().shortest_video_early_release
            && self.output_context.video_encoder != VideoEncoder::Copy
            && self.output_context.audio_codec != AudioCodec::Copy
            && self
                .output_options
                .iter()
                .any(|o| matches!(o, OutputOption::Shortest(_)))
            && self.has_loudnorm()
            && self.audio_shares_video_demuxer()
    }

    /// Without 0007/0017, sparse bitmap subtitles stall `-readrate` and cause `sub2video` heartbeat
    /// bursts. A second, unpaced input of a local, continuous file avoids both.
    fn subtitle_needs_own_input(&self) -> bool {
        if self
            .ffmpeg_info
            .capabilities()
            .paced_input_handles_sparse_subtitles
        {
            return false;
        }

        let Some(video_path) = self.inputs.iter().find_map(|i| match i {
            PipelineInput::Video { path, .. } => Some(path.as_str()),
            _ => None,
        }) else {
            return false;
        };

        let Some((sub_path, keeps_sync)) = self.inputs.iter().find_map(|i| match i {
            PipelineInput::Subtitle {
                path,
                own_input_keeps_sync,
                ..
            } => Some((path.as_str(), *own_input_keeps_sync)),
            _ => None,
        }) else {
            return false;
        };

        if sub_path != video_path {
            return false;
        }

        if !keeps_sync {
            log::debug!(
                "keeping embedded bitmap subtitle on shared input for non-local or discontinuous source '{sub_path}'"
            );
            return false;
        }

        true
    }

    fn has_loudnorm(&self) -> bool {
        self.filter_chain.filters.iter().any(|f| {
            matches!(
                f,
                PipelineFilter::Audio(AudioFilter::LoudNorm {
                    settings: Some(_),
                    ..
                })
            )
        })
    }

    /// Call after [`Pipeline::optimize`]: bakes are read from the resolved overlay chain.
    pub fn still_image_bakes(&self) -> Vec<StillImageBake> {
        self.filter_chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Overlay(overlay) => self.still_image_bake(overlay),
                _ => None,
            })
            .collect()
    }

    fn still_image_bake(&self, overlay: &OverlayFilter) -> Option<StillImageBake> {
        let OverlaySource::Graphics(layer_index) = overlay.secondary_source else {
            return None;
        };
        let boundary = overlay
            .secondary
            .iter()
            .position(|f| matches!(f, VideoFilter::StillImageBoundary(_)))?;
        let PipelineInput::Graphics { input, index, .. } = self.inputs.iter().find(
            |i| matches!(i, PipelineInput::Graphics { layer_index: l, .. } if *l == layer_index),
        )?
        else {
            return None;
        };

        let mut state = overlay.secondary_initial_state.clone();
        let mut filters = Vec::new();
        for filter in &overlay.secondary[..boundary] {
            filter.apply_to(&mut state);
            filters.extend(filter.as_arg());
        }
        if state.surface != FrameSurface::System || state.pixel_format == PixelFormat::Unknown {
            return None;
        }

        Some(StillImageBake {
            layer_index,
            input_source: input.input_source.clone(),
            stream_index: *index,
            filter: if filters.is_empty() {
                String::from("null")
            } else {
                filters.join(",")
            },
            pixel_format: state.pixel_format,
            size: state.size,
            full_range: state.color.is_full_range(),
        })
    }

    pub fn use_baked_still_image(&mut self, bake: &StillImageBake, path: &str) {
        for filter in &mut self.filter_chain.filters {
            if let PipelineFilter::Overlay(overlay) = filter
                && overlay.secondary_source == OverlaySource::Graphics(bake.layer_index)
                && let Some(boundary) = overlay
                    .secondary
                    .iter()
                    .position(|f| matches!(f, VideoFilter::StillImageBoundary(_)))
            {
                overlay.secondary.drain(..=boundary);
                overlay.secondary_initial_state.size = bake.size;
                overlay.secondary_initial_state.pixel_format = bake.pixel_format;
            }
        }

        for input in &mut self.inputs {
            if let PipelineInput::Graphics {
                input,
                layer_index,
                index,
                path: input_path,
                extra_input_args,
            } = input
                && *layer_index == bake.layer_index
            {
                input.input_source = InputSource::Local(LocalInputSource {
                    path: path.to_owned(),
                });
                *index = 0;
                *input_path = path.to_owned();
                if bake.pixel_format.sampling() != Sampling::Rgb {
                    let range = if bake.full_range { "pc" } else { "tv" };
                    extra_input_args.extend(args!["-color_range", range]);
                }
                extra_input_args.extend(args![
                    "-f",
                    "image2",
                    "-pixel_format",
                    bake.pixel_format.as_arg().to_owned(),
                    "-video_size",
                    format!("{}x{}", bake.size.width, bake.size.height)
                ]);
            }
        }
    }

    pub fn args(&self) -> ArgVec {
        let mut result: ArgVec = Vec::new();

        let mut audio_label = String::from("0:a");
        let mut video_label = String::from("0:v");
        let mut subtitle_label = None;
        let mut graphics_labels = vec![
            None;
            self.inputs
                .iter()
                .filter_map(|i| match i {
                    PipelineInput::Graphics { layer_index, .. } => Some(*layer_index),
                    _ => None,
                })
                .max()
                .map_or(0, |i| i + 1)
        ];

        let mut input_paths: Vec<&str> = Vec::new();

        // audio decoder options must come before their input's `-i`.
        // the video input writes that `-i` when both share a demuxer.
        let audio_decoder_args: Option<(&str, ArgVec)> = self.inputs.iter().find_map(|i| match i {
            PipelineInput::Audio {
                path,
                decoder,
                own_input: false,
                ..
            } => Some((path.as_str(), decoder.as_arg())),
            _ => None,
        });

        let mut shared_subtitle_canvas_args: Option<(&str, ArgVec)> =
            self.inputs.iter().find_map(|i| match i {
                PipelineInput::Subtitle {
                    index,
                    path,
                    canvas_size: Some(size),
                    own_input: false,
                    ..
                } => Some((
                    path.as_str(),
                    args![
                        format!("-canvas_size:{index}"),
                        format!("{}x{}", size.width, size.height)
                    ],
                )),
                _ => None,
            });

        let mut sorted_inputs: Vec<&PipelineInput> = self.inputs.iter().collect();
        sorted_inputs.sort_by_key(|i| i.sort_order());

        result.extend(self.global_options.iter().flat_map(|o| o.as_arg()));

        for input in sorted_inputs.iter() {
            match input {
                PipelineInput::Video {
                    input_source,
                    index,
                    path,
                    seek,
                    realtime,
                    decoder,
                    ..
                } => {
                    input_paths.push(path.as_str());

                    result.extend(decoder.as_arg());

                    if let Some((audio_path, audio_args)) = &audio_decoder_args
                        && *audio_path == path.as_str()
                    {
                        result.extend(audio_args.to_owned());
                    }

                    let video_input_index = input_paths.iter().position(|p| p == path).unwrap_or(0);
                    video_label = format!("{}:{}", video_input_index, index);

                    if !seek.is_zero() {
                        result.extend(args!["-ss", format!("{}ms", seek.as_millis())]);
                    }

                    if *realtime {
                        result.extend(args!["-readrate", "1.0"]);
                    }

                    // ffmpeg's autorotate only applies to system-memory frames and would run
                    // ahead of deinterlacing, so TransposeFilter rotates explicitly instead
                    result.extend(args!["-noautorotate"]);

                    result.extend(input_source.args_for_input());

                    if let Some((_, canvas_args)) =
                        shared_subtitle_canvas_args.take_if(|(p, _)| *p == path.as_str())
                    {
                        result.extend(canvas_args);
                    }

                    result.extend(args!["-i", path.to_owned()]);
                }
                PipelineInput::Audio {
                    input_source,
                    index,
                    path,
                    seek,
                    decoder,
                    own_input,
                    ..
                } => {
                    let shared_index = input_paths
                        .iter()
                        .position(|p| p == path)
                        .filter(|_| !own_input);

                    let audio_input_index = match shared_index {
                        Some(shared_index) => shared_index,
                        None => {
                            input_paths.push(path.as_str());

                            result.extend(decoder.as_arg());

                            // lavfi can't seek
                            if !seek.is_zero() && !matches!(input_source, InputSource::Lavfi(_)) {
                                result.extend(args!["-ss", format!("{}ms", seek.as_millis())]);
                            }

                            result.extend(input_source.args_for_input());

                            if let Some((_, canvas_args)) =
                                shared_subtitle_canvas_args.take_if(|(p, _)| *p == path.as_str())
                            {
                                result.extend(canvas_args);
                            }

                            result.extend(args!["-i", path.to_owned()]);

                            input_paths.len() - 1
                        }
                    };
                    audio_label = format!("{}:{}", audio_input_index, index);
                }
                PipelineInput::Subtitle {
                    input_source,
                    index,
                    path,
                    seek,
                    canvas_size,
                    own_input,
                    ..
                } => {
                    let shared_index = input_paths
                        .iter()
                        .position(|p| p == path)
                        .filter(|_| !own_input);

                    let subtitle_input_index = match shared_index {
                        Some(shared_index) => shared_index,
                        None => {
                            input_paths.push(path.as_str());

                            if !seek.is_zero() {
                                // no video heartbeats here, so accurate seek's trim drops cues
                                // that began before -ss
                                result.extend(args![
                                    "-noaccurate_seek",
                                    "-ss",
                                    format!("{}ms", seek.as_millis())
                                ]);
                            }

                            result.extend(input_source.args_for_input());

                            if let Some(size) = canvas_size {
                                result.extend(args![
                                    format!("-canvas_size:{index}"),
                                    format!("{}x{}", size.width, size.height)
                                ]);
                            }

                            result.extend(args!["-i", path.to_owned()]);

                            input_paths.len() - 1
                        }
                    };
                    subtitle_label = Some(format!("{}:{}", subtitle_input_index, index));
                }
                PipelineInput::Graphics {
                    input,
                    layer_index,
                    index,
                    path,
                    extra_input_args,
                } => {
                    input_paths.push(path.as_str());

                    if input.kind.is_canvas() {
                        result.extend(
                            input
                                .input_source
                                .args_for_input_with_context(&self.input_request_context),
                        );
                    } else {
                        result.extend(input.input_source.args_for_input());
                    }
                    result.extend(extra_input_args.clone());
                    result.extend(args!["-i", path.to_owned()]);
                    let graphics_input_index = input_paths.len() - 1;
                    graphics_labels[*layer_index] =
                        Some(format!("{}:{}", graphics_input_index, index));
                }
            }
        }

        let mut filter_chain = self.filter_chain.to_owned();
        filter_chain.build(
            &audio_label,
            &video_label,
            subtitle_label.as_ref(),
            &graphics_labels,
        );

        result.extend(filter_chain.as_arg());

        result.extend(args!["-map", filter_chain.video_label().to_owned()]);
        result.extend(args!["-map", filter_chain.audio_label().to_owned()]);

        result.extend(
            self.output_options
                .iter()
                .flat_map(|o| o.as_arg(&self.output_context)),
        );

        result
    }

    pub fn envs(&self) -> Vec<EnvironmentVariable> {
        let mut result = self.env_vars.clone();

        if let Some(a) = &self.accel {
            result.extend(a.envs())
        }

        result
    }
}

impl std::fmt::Display for Pipeline {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "args: {}", self.args().join(" "))
    }
}

// PGS is 1080p. With no size, ffmpeg uses the video size (e.g. 4K) and scales that canvas on
// every frame until the first subtitle.
fn unknown_pgs_canvas_size(stream: &ProbeResultVideoStream) -> Option<FrameSize> {
    (stream.is_pgs_subtitle() && (stream.width.is_none() || stream.height.is_none())).then_some(
        FrameSize {
            width: 1920,
            height: 1080,
        },
    )
}

fn subtitle_burn<'a>(
    input_settings: &'a InputSettings,
    output_settings: &OutputSettings,
    video_stream: &ProbeResultVideoStream,
) -> Option<SubtitleBurn<'a>> {
    match (
        input_settings.select_subtitle_stream(),
        input_settings.subtitle_input.as_ref(),
    ) {
        (Some(stream), Some(input)) if stream.is_subtitle_image() => output_settings
            .video
            .transcode
            .size
            .or_else(|| {
                // with no target size, only transpose changes the frame size
                let (width, height) = (video_stream.width?, video_stream.height?);
                Some(if video_stream.is_quarter_turn() {
                    FrameSize {
                        width: height,
                        height: width,
                    }
                } else {
                    FrameSize { width, height }
                })
            })
            .map(|size| SubtitleBurn::Image {
                stream,
                input,
                size,
            }),
        (Some(stream), Some(input)) if output_settings.subtitle_mode == SubtitleMode::Burn => {
            Some(SubtitleBurn::Text { stream, input })
        }
        _ => None,
    }
}

fn copy_decisions(
    input_settings: &InputSettings,
    output_settings: &OutputSettings,
    video_stream: &ProbeResultVideoStream,
    audio_input: &ProbedInput,
    audio_stream: &ProbeResultAudioStream,
    subtitle_burn: Option<&SubtitleBurn>,
) -> CopyDecisions {
    CopyDecisions {
        video: output_settings.video.copy.as_ref().map(|policy| {
            video_copy_decision(
                policy,
                &input_settings.video_input,
                video_stream,
                &VideoCopyContext {
                    caller_blockers: &input_settings.video_copy_blockers,
                    is_still_image: input_settings.video_input.probe_result.is_still_image(),
                    has_graphics: !input_settings.graphics_inputs.is_empty(),
                    image_subtitle: matches!(subtitle_burn, Some(SubtitleBurn::Image { .. })),
                    burned_subtitle: matches!(subtitle_burn, Some(SubtitleBurn::Text { .. })),
                    target_frame_rate: output_settings.frame_rate.as_ref(),
                },
            )
        }),
        audio: output_settings
            .audio
            .copy
            .as_ref()
            .map(|policy| audio_copy_decision(policy, audio_input, audio_stream)),
    }
}

pub(crate) fn qsv_software_fallback_reason(
    ffmpeg_info: &FfmpegInfo,
    qsv: &crate::accel::qsv::Qsv,
    video_stream: &ProbeResultVideoStream,
    audio_copy: bool,
    has_loudnorm: bool,
    distinct_audio_input: bool,
) -> Option<&'static str> {
    // Windows fixed-pool QSV (< 2.9) without 0003/0014/0015: D3D11 VPP/overlay allocation fails
    // and hwupload/hwdownload fail intermittently.
    if cfg!(target_os = "windows")
        && !ffmpeg_info.capabilities().qsv_fixed_pool_d3d11_reliable
        && qsv.capabilities.requires_fixed_pool()
    {
        return Some("Windows fixed-pool QSV");
    }

    // Without 0031, -shortest queues ~94 frames (loudnorm) or ~301 (separate inputs), exhausting
    // a fixed QSV pool (< 2.9).
    if !ffmpeg_info
        .capabilities()
        .shortest_schedules_separate_inputs
        && !audio_copy
        && qsv.capabilities.requires_fixed_pool()
        && (has_loudnorm || distinct_audio_input)
    {
        return Some("fixed-pool QSV without sync-queue head scheduling");
    }

    // Software-decoded MPEG-2 can carry repeat_pict=1 (soft telecine); qsvvpp maps it to
    // MFX_PICSTRUCT_FIELD_REPEATED and qsvenc emits non-monotonic DTS, on stock and pinned builds.
    if video_stream.codec == "mpeg2video" && qsv.make_decoder(ffmpeg_info, video_stream).is_none() {
        return Some("software-decoded MPEG-2 on QSV");
    }

    None
}

/// Lets the caller prepare a copy (keyframe seek) before building the pipeline.
pub fn predict_copy_decisions(
    input_settings: &InputSettings,
    output_settings: &OutputSettings,
) -> Result<CopyDecisions, FFPipelineError> {
    let video_stream = input_settings.select_video_stream()?;
    // must match `Pipeline::full`
    let silence = input_settings.audio_input.silence_if_missing();
    let audio_input = silence.as_ref().unwrap_or(&input_settings.audio_input);
    let audio_stream = audio_input.select_audio_stream()?;
    let subtitle_burn = subtitle_burn(input_settings, output_settings, video_stream);
    Ok(copy_decisions(
        input_settings,
        output_settings,
        video_stream,
        audio_input,
        audio_stream,
        subtitle_burn.as_ref(),
    ))
}

pub fn generate_pipeline(
    ffmpeg_info: &FfmpegInfo,
    input_settings: InputSettings,
    output_settings: OutputSettings,
) -> Result<Pipeline, FFPipelineError> {
    Pipeline::full(ffmpeg_info, input_settings, output_settings)
}

fn can_reopen_input(source: &InputSource, format_name: Option<&str>) -> bool {
    matches!(source, InputSource::Local(_)) && own_input_keeps_sync(format_name)
}

/// For AVFMT_TS_DISCONT formats, ffmpeg starts the input at its earliest used stream, so an
/// audio-only second input would shift audio against video. Unknown formats count as discontinuous.
fn own_input_keeps_sync(format_name: Option<&str>) -> bool {
    const TS_DISCONT: [&str; 11] = [
        "dhav",
        "dvdvideo",
        "flv",
        "hls",
        "live_flv",
        "mpeg",
        "mpegts",
        "mpegtsraw",
        "ogg",
        "rcwt",
        "ty",
    ];
    format_name.is_some_and(|name| !name.split(',').any(|n| TS_DISCONT.contains(&n)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_format_parses_ffmpeg_codec_names() {
        for (codec, format) in [
            ("av1", VideoFormat::Av1),
            ("h264", VideoFormat::H264),
            ("hevc", VideoFormat::Hevc),
            ("mpeg2video", VideoFormat::Mpeg2Video),
            ("vc1", VideoFormat::Vc1),
            ("vp8", VideoFormat::Vp8),
            ("vp9", VideoFormat::Vp9),
        ] {
            assert_eq!(codec.parse::<VideoFormat>().ok(), Some(format));
        }
        assert!("prores".parse::<VideoFormat>().is_err());
    }

    #[test]
    fn device_name_returns_correct_ffmpeg_device_strings() {
        assert_eq!(FrameSurface::Cuda.device_name(), Some("cuda"));
        assert_eq!(FrameSurface::OpenCL.device_name(), Some("opencl"));
        assert_eq!(FrameSurface::Qsv.device_name(), Some("qsv"));
        assert_eq!(FrameSurface::Vaapi.device_name(), Some("vaapi"));
        assert_eq!(FrameSurface::Vulkan.device_name(), Some("vulkan"));
        assert_eq!(
            FrameSurface::VideoToolbox.device_name(),
            Some("videotoolbox")
        );
        assert_eq!(FrameSurface::System.device_name(), None);
    }

    fn multichannel_ac3_input(path: &str) -> InputSettings {
        let probe_result = crate::probe::ProbeResult {
            path: path.to_owned(),
            streams: vec![
                crate::probe::ProbeResultStream::Video(Box::new(
                    crate::probe::ProbeResultVideoStream {
                        stream_index: 0,
                        codec: "h264".to_owned(),
                        codec_type: crate::probe::CodecType::Video,
                        dv_profile: None,
                        profile: "main".to_owned(),
                        height: Some(480),
                        width: Some(720),
                        frame_rate: FrameRate::parse("30000/1001"),
                        sample_aspect_ratio: None,
                        display_aspect_ratio: None,
                        pix_fmt: "yuv420p".to_owned(),
                        color_params: Default::default(),
                        field_order: None,
                        rotation: None,
                        closed_captions: None,
                        refs: None,
                    },
                )),
                crate::probe::ProbeResultStream::Audio(crate::probe::ProbeResultAudioStream {
                    stream_index: 1,
                    codec: "ac3".to_owned(),
                    channels: 6,
                }),
            ],
            duration: Some(Duration::from_secs(60)),
            format_name: Some("matroska".to_owned()),
        };

        let probed_input = |probe_result: crate::probe::ProbeResult| crate::input::ProbedInput {
            input_source: InputSource::Local(crate::input::LocalInputSource {
                path: path.to_owned(),
            }),
            probe_result,
            in_point: Duration::ZERO,
            out_point: Duration::from_secs(30),
            stream_index: None,
        };

        InputSettings {
            start: time::OffsetDateTime::now_utc(),
            playout_offset: Duration::ZERO,
            audio_input: probed_input(probe_result.clone()),
            video_input: probed_input(probe_result),
            subtitle_input: None,
            graphics_inputs: Vec::new(),
            channel_number: None,
            video_copy_seek: None,
            video_copy_blockers: Vec::new(),
        }
    }

    fn stereo_output() -> OutputSettings {
        OutputSettings {
            audio: crate::output_settings::AudioOutputSettings {
                copy: None,
                transcode: crate::output_settings::AudioTranscodeSettings {
                    format: AudioFormat::Aac,
                    bitrate: Some(Kbps(320)),
                    buffer: Some(Kbps(640)),
                    channels: Some(2),
                    sample_rate: Some(Hz(48000)),
                    loudness: None,
                },
            },
            video: crate::output_settings::VideoOutputSettings {
                copy: None,
                transcode: crate::output_settings::VideoTranscodeSettings {
                    format: EncodeFormat::H264,
                    bit_depth: 8,
                    bitrate: Some(Kbps(2000)),
                    buffer: Some(Kbps(4000)),
                    size: Some(FrameSize {
                        width: 1280,
                        height: 720,
                    }),
                    scaling_mode: ScalingMode::ScaleAndPad,
                    deinterlace: true,
                    b_frames: true,
                    filter_options: VideoFilterOptions::default(),
                },
            },
            accel: None,
            format: crate::output_format::OutputFormat::Hls {
                playlist: "out.m3u8".to_owned(),
                segment_template: "live%06d.ts".to_owned(),
                troubleshoot: false,
            },
            pts_offset: None,
            realtime: false,
            is_live: false,
            frame_rate: None,
            subtitle_mode: SubtitleMode::Burn,
            fonts_folder: None,
            subtitle_force_style: None,
            reports_folder: None,
            report_id: None,
        }
    }

    fn continued_output(format: AudioFormat, video_end_ms: u64, audio_end_ms: u64) -> Pipeline {
        let mut output = stereo_output();
        output.audio.transcode.format = format;
        output.pts_offset = Some(PtsOffset {
            duration: Duration::from_millis(video_end_ms),
            audio_end: Some(Duration::from_millis(audio_end_ms)),
        });
        Pipeline::full(
            &FfmpegInfo::software_defaults(),
            multichannel_ac3_input("main.mkv"),
            output,
        )
        .unwrap()
    }

    fn ts_offset_arg(pipeline: &Pipeline) -> String {
        let args = pipeline.args();
        let i = args
            .iter()
            .position(|a| a == "-output_ts_offset")
            .expect("no -output_ts_offset");
        args[i + 1].to_string()
    }

    #[test]
    fn aac_starts_after_previous_audio_plus_priming() {
        let pipeline = continued_output(AudioFormat::Aac, 10_000, 10_027);

        assert_eq!(ts_offset_arg(&pipeline), "10048334us");
        assert_eq!(
            pipeline.stream_start(),
            Some(Duration::from_nanos(10_048_333_334))
        );
    }

    #[test]
    fn ac3_starts_after_previous_audio_plus_priming() {
        let pipeline = continued_output(AudioFormat::Ac3, 10_000, 10_027);

        assert_eq!(ts_offset_arg(&pipeline), "10032334us");
    }

    #[test]
    fn video_end_wins_when_audio_ends_well_before_it() {
        let pipeline = continued_output(AudioFormat::Aac, 10_000, 9_950);

        assert_eq!(ts_offset_arg(&pipeline), "10000000us");
        assert_eq!(pipeline.stream_start(), Some(Duration::from_secs(10)));
    }

    #[test]
    fn pts_offset_without_audio_starts_at_video_end() {
        let offset = PtsOffset {
            duration: Duration::from_secs(10),
            audio_end: None,
        };

        assert_eq!(
            offset.start(Duration::from_millis(21)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn copy_omits_encoder_options() {
        let mut output = stereo_output();
        output.video.copy = Some(crate::output_settings::CopyPolicy::default());
        output.audio.copy = Some(crate::output_settings::CopyPolicy::default());
        let mut pipeline = Pipeline::full(
            &FfmpegInfo::software_defaults(),
            multichannel_ac3_input("main.mkv"),
            output,
        )
        .unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();

        for (option, value) in [("-vcodec", "copy"), ("-acodec", "copy")] {
            let index = args.iter().rposition(|a| a == option).expect(option);
            assert_eq!(args[index + 1], value, "{args:?}");
        }
        for option in [
            "-g",
            "-force_key_frames",
            "-b:v",
            "-maxrate:v",
            "-b:a",
            "-ac",
            "-ar",
        ] {
            assert!(!args.iter().any(|a| a == option), "{option}: {args:?}");
        }
    }

    #[test]
    fn copy_transcodes_blocked_stream_only() {
        let mut input = multichannel_ac3_input("main.mkv");
        if let crate::probe::ProbeResultStream::Video(video) =
            &mut input.video_input.probe_result.streams[0]
        {
            video.codec = "vc1".to_owned();
        }
        let mut output = stereo_output();
        output.video.copy = Some(crate::output_settings::CopyPolicy::default());
        output.audio.copy = Some(crate::output_settings::CopyPolicy::default());
        let mut pipeline = Pipeline::full(&FfmpegInfo::software_defaults(), input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();

        for (option, value) in [("-vcodec", "libx264"), ("-acodec", "copy")] {
            let index = args.iter().rposition(|a| a == option).expect(option);
            assert_eq!(args[index + 1], value, "{args:?}");
        }
        assert_eq!(
            pipeline.copy_decisions().transcode_summary().as_deref(),
            Some("video (vc1 is not in copy_formats)")
        );
    }

    #[test]
    fn image_subtitle_burns_at_rotated_source_size_without_target_size() {
        let mut input = multichannel_ac3_input("main.mkv");
        if let crate::probe::ProbeResultStream::Video(video) =
            &mut input.video_input.probe_result.streams[0]
        {
            video.rotation = Some(90);
        }
        let mut subtitle = multichannel_ac3_input("main.sup").video_input;
        subtitle.probe_result.streams.truncate(1);
        if let crate::probe::ProbeResultStream::Video(video) = &mut subtitle.probe_result.streams[0]
        {
            video.codec_type = crate::probe::CodecType::Subtitle;
            video.codec = "hdmv_pgs_subtitle".to_owned();
        }
        input.subtitle_input = Some(subtitle);
        let mut output = stereo_output();
        output.video.transcode.size = None;
        output.video.transcode.filter_options.scale.flags = Some("lanczos".to_owned());
        output.video.copy = Some(crate::output_settings::CopyPolicy::default());
        let mut pipeline = Pipeline::full(&FfmpegInfo::software_defaults(), input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();

        let filter = args
            .windows(2)
            .filter(|a| a[0] == "-filter_complex")
            .map(|a| a[1].as_ref())
            .collect::<Vec<_>>()
            .join(";");
        assert!(
            filter.contains("scale=480:720:flags=lanczos:force_original_aspect_ratio"),
            "{filter}"
        );
        assert_eq!(
            pipeline.copy_decisions().transcode_summary().as_deref(),
            Some("video (image subtitles)")
        );
    }

    fn image_subtitle_input(path: &str, codec: &str, size: Option<(u32, u32)>) -> ProbedInput {
        let mut subtitle = multichannel_ac3_input(path).video_input;
        subtitle.probe_result.streams.truncate(1);
        if let crate::probe::ProbeResultStream::Video(video) = &mut subtitle.probe_result.streams[0]
        {
            video.codec_type = crate::probe::CodecType::Subtitle;
            video.codec = codec.to_owned();
            video.stream_index = 7;
            video.width = size.map(|(w, _)| w);
            video.height = size.map(|(_, h)| h);
        }
        subtitle
    }

    fn args_by_input(args: &ArgVec) -> Vec<(String, Vec<String>)> {
        let mut start = 0;
        let mut result = Vec::new();
        for (i, arg) in args.iter().enumerate() {
            if arg == "-i" {
                result.push((
                    args[i + 1].to_string(),
                    args[start..i].iter().map(|a| a.to_string()).collect(),
                ));
                start = i + 2;
            }
        }
        result
    }

    fn canvas_size_args(input: InputSettings) -> Vec<(String, Vec<String>)> {
        let info = FfmpegInfo::software_defaults()
            .with_capabilities(crate::ffmpeg_info::FfmpegCapabilities::all());
        let mut pipeline = Pipeline::full(&info, input, stereo_output()).unwrap();
        pipeline.optimize().unwrap();
        args_by_input(&pipeline.args())
            .into_iter()
            .map(|(path, args)| {
                let canvas = args
                    .windows(2)
                    .filter(|a| a[0].starts_with("-canvas_size"))
                    .flat_map(|a| a.to_vec())
                    .collect();
                (path, canvas)
            })
            .collect()
    }

    #[test]
    fn embedded_pgs_without_size_sets_canvas_on_shared_input() {
        let mut input = multichannel_ac3_input("main.mkv");
        input.subtitle_input = Some(image_subtitle_input("main.mkv", "hdmv_pgs_subtitle", None));
        assert_eq!(
            canvas_size_args(input),
            [(
                "main.mkv".to_owned(),
                vec!["-canvas_size:7".to_owned(), "1920x1080".to_owned()]
            )]
        );
    }

    #[test]
    fn external_pgs_without_size_sets_canvas_on_its_own_input() {
        let mut input = multichannel_ac3_input("main.mkv");
        input.subtitle_input = Some(image_subtitle_input("main.sup", "pgssub", None));
        assert_eq!(
            canvas_size_args(input),
            [
                ("main.mkv".to_owned(), vec![]),
                (
                    "main.sup".to_owned(),
                    vec!["-canvas_size:7".to_owned(), "1920x1080".to_owned()]
                ),
            ]
        );
    }

    #[test]
    fn image_subtitle_canvas_is_left_to_ffmpeg_when_size_known_or_not_pgs() {
        for subtitle in [
            image_subtitle_input("main.mkv", "hdmv_pgs_subtitle", Some((1920, 1080))),
            image_subtitle_input("main.mkv", "dvd_subtitle", None),
        ] {
            let mut input = multichannel_ac3_input("main.mkv");
            input.subtitle_input = Some(subtitle);
            assert_eq!(canvas_size_args(input), [("main.mkv".to_owned(), vec![])]);
        }
    }

    fn separate_audio_input(input_source: InputSource, seek: Duration) -> InputSettings {
        let mut input = multichannel_ac3_input("main.mkv");
        input.video_input.in_point = seek;
        input.audio_input = multichannel_ac3_input("song.flac").audio_input;
        input.audio_input.input_source = input_source;
        input.audio_input.in_point = seek;
        input
    }

    fn input_seeks(args: &ArgVec) -> Vec<(String, Option<String>)> {
        args.iter()
            .enumerate()
            .filter(|(_, a)| *a == "-i")
            .map(|(i, _)| {
                let input_args = &args[..i];
                let start = input_args
                    .iter()
                    .rposition(|a| a == "-i")
                    .map_or(0, |p| p + 2);
                let seek = input_args[start..]
                    .windows(2)
                    .find(|w| w[0] == "-ss")
                    .map(|w| w[1].to_string());
                (args[i + 1].to_string(), seek)
            })
            .collect()
    }

    #[test]
    fn separate_audio_input_seeks_with_video() {
        let input = separate_audio_input(
            InputSource::Local(crate::input::LocalInputSource {
                path: "song.flac".to_owned(),
            }),
            Duration::from_millis(12_345),
        );
        let pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();

        assert_eq!(
            input_seeks(&pipeline.args()),
            vec![
                ("main.mkv".to_owned(), Some("12345ms".to_owned())),
                ("song.flac".to_owned(), Some("12345ms".to_owned())),
            ]
        );
    }

    #[test]
    fn separate_lavfi_audio_input_never_seeks() {
        let input = separate_audio_input(
            InputSource::Lavfi(crate::input::LavfiInputSource {
                params: "anullsrc".to_owned(),
            }),
            Duration::from_millis(12_345),
        );
        let pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();

        assert_eq!(
            input_seeks(&pipeline.args()),
            vec![
                ("main.mkv".to_owned(), Some("12345ms".to_owned())),
                ("song.flac".to_owned(), None),
            ]
        );
    }

    fn video_only_input(seek: Duration) -> InputSettings {
        let mut input = multichannel_ac3_input("video_only.mkv");
        for probed in [&mut input.audio_input, &mut input.video_input] {
            probed
                .probe_result
                .streams
                .retain(|s| !matches!(s, crate::probe::ProbeResultStream::Audio(_)));
            probed.in_point = seek;
        }
        input
    }

    #[test]
    fn video_only_source_uses_silence() {
        let pipeline = Pipeline::full(
            &FfmpegInfo::software_defaults(),
            video_only_input(Duration::from_millis(12_345)),
            stereo_output(),
        )
        .unwrap();

        assert_eq!(
            input_seeks(&pipeline.args()),
            vec![
                ("video_only.mkv".to_owned(), Some("12345ms".to_owned())),
                (
                    "anullsrc=channel_layout=stereo:sample_rate=48000".to_owned(),
                    None
                ),
            ]
        );
    }

    #[test]
    fn video_only_source_ignores_missing_audio_stream_index() {
        let mut input = video_only_input(Duration::ZERO);
        input.audio_input.stream_index = Some(1);

        assert!(Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).is_ok());
    }

    #[test]
    fn video_only_source_predicts_audio_transcode() {
        let mut output = stereo_output();
        output.audio.copy = Some(crate::output_settings::CopyPolicy::default());

        let decisions = predict_copy_decisions(&video_only_input(Duration::ZERO), &output).unwrap();

        assert!(
            matches!(
                &decisions.audio,
                Some(CopyDecision::Transcode(blockers))
                    if blockers.contains(&crate::copy_decision::CopyBlocker::GeneratedSource)
            ),
            "{:?}",
            decisions.audio
        );
    }

    #[test]
    fn ac3_downmix_is_emitted_when_audio_shares_the_video_input() {
        let path = "/tmp/shared.mkv";
        let pipeline = Pipeline::full(
            &FfmpegInfo::software_defaults(),
            multichannel_ac3_input(path),
            stereo_output(),
        )
        .unwrap();

        let args = pipeline.args();
        let downmix = args.iter().position(|a| a == "-downmix").expect("-downmix");
        let input = args.iter().position(|a| a == "-i").expect("-i");

        assert_eq!(args[downmix + 1], "stereo");
        assert!(downmix < input, "-downmix must precede -i: {args:?}");
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 1);
    }

    fn amf_encoder_only() -> HardwareAccel {
        use crate::capabilities::amf::{AmfCapabilities, AmfEncoderCapability};

        let encoder = AmfEncoderCapability {
            bit_depths: vec![8],
            b_frames: false,
            max_profile: None,
            max_level: None,
        };
        HardwareAccel::Amf(crate::accel::amf::Amf {
            capabilities: AmfCapabilities {
                supported_decoders: Default::default(),
                supported_encoders: [
                    (VideoFormat::H264, encoder.clone()),
                    (VideoFormat::Hevc, encoder),
                ]
                .into(),
                vpp_input_formats: Default::default(),
                vpp_output_formats: Default::default(),
                runtime_version: None,
                device: None,
                adapter: None,
            },
        })
    }

    fn amf_args(hdr: bool, format: EncodeFormat) -> ArgVec {
        let mut input = multichannel_ac3_input("main.mkv");
        if hdr {
            for probe in [
                &mut input.video_input.probe_result,
                &mut input.audio_input.probe_result,
            ] {
                if let crate::probe::ProbeResultStream::Video(video) = &mut probe.streams[0] {
                    video.codec = "hevc".to_owned();
                    video.pix_fmt = "yuv420p10le".to_owned();
                    video.color_params = crate::probe::ProbeResultColorParams {
                        color_range: Some("tv".to_owned()),
                        color_space: Some("bt2020nc".to_owned()),
                        color_transfer: Some("smpte2084".to_owned()),
                        color_primaries: Some("bt2020".to_owned()),
                        has_hdr10_metadata: false,
                    };
                }
            }
        }
        let mut output = OutputSettings {
            accel: Some(amf_encoder_only()),
            ..stereo_output()
        };
        output.video.transcode.format = format;
        let ffmpeg_info = FfmpegInfo {
            hwaccels: [crate::ffmpeg_info::KnownHardwareAccel::Amf.to_string()].into(),
            ..FfmpegInfo::software_defaults()
        }
        .with_encoder("h264_amf")
        .with_encoder("hevc_amf")
        .with_capabilities(crate::ffmpeg_info::FfmpegCapabilities::all());
        let mut pipeline = Pipeline::full(&ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert!(
            args.iter().any(|a| a.ends_with("_amf")),
            "amf encoder not used: {args:?}"
        );
        args
    }

    #[test]
    fn amf_tonemap_writes_bt709_tags_with_bsf() {
        for (format, bsf) in [
            (EncodeFormat::H264, "h264_metadata"),
            (EncodeFormat::Hevc, "hevc_metadata"),
        ] {
            let args = amf_args(true, format);
            let index = args
                .iter()
                .position(|a| a == "-bsf:v")
                .unwrap_or_else(|| panic!("-bsf:v missing: {args:?}"));
            assert_eq!(
                args[index + 1],
                format!(
                    "{bsf}=colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1"
                )
            );
            // ffmpeg ignores options after the output path
            let output = args.iter().position(|a| a == "-f").expect("-f");
            assert!(index < output, "-bsf:v must precede output: {args:?}");
        }
    }

    #[test]
    fn amf_without_tonemap_has_no_bsf() {
        let args = amf_args(false, EncodeFormat::Hevc);
        assert!(!args.iter().any(|a| a == "-bsf:v"), "{args:?}");
    }

    fn video_toolbox_args(format: EncodeFormat) -> ArgVec {
        use crate::capabilities::videotoolbox::VideoToolboxCapabilities;

        let accel = HardwareAccel::VideoToolbox(crate::accel::video_toolbox::VideoToolbox {
            capabilities: VideoToolboxCapabilities {
                supported_decoders: Default::default(),
                supported_interlaced_decoders: Default::default(),
                supported_encoders: [(VideoFormat::H264, 8), (VideoFormat::Hevc, 8)].into(),
            },
        });
        let mut output = OutputSettings {
            accel: Some(accel),
            ..stereo_output()
        };
        output.video.transcode.format = format;
        let ffmpeg_info = FfmpegInfo {
            hwaccels: [crate::ffmpeg_info::KnownHardwareAccel::VideoToolbox.to_string()].into(),
            ..FfmpegInfo::software_defaults()
        }
        .with_encoder("h264_videotoolbox")
        .with_encoder("hevc_videotoolbox");
        let mut pipeline =
            Pipeline::full(&ffmpeg_info, multichannel_ac3_input("main.mkv"), output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert!(
            args.iter().any(|a| a.ends_with("_videotoolbox")),
            "videotoolbox encoder not used: {args:?}"
        );
        args
    }

    #[test]
    fn video_toolbox_h264_writes_sar_with_bsf() {
        let args = video_toolbox_args(EncodeFormat::H264);
        let bsfs: Vec<_> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| *a == "-bsf:v")
            .map(|(i, _)| &args[i + 1])
            .collect();
        assert_eq!(bsfs, ["h264_metadata=sample_aspect_ratio=1/1"], "{args:?}");
    }

    #[test]
    fn video_toolbox_hevc_has_no_bsf() {
        let args = video_toolbox_args(EncodeFormat::Hevc);
        assert!(!args.iter().any(|a| a == "-bsf:v"), "{args:?}");
    }

    #[test]
    fn metadata_bsf_combines_fixups_into_one_filter() {
        let bsf = MetadataBsf {
            filter: "h264_metadata",
            square_pixels: true,
            bt709: true,
        };
        assert_eq!(
            bsf.as_arg(),
            [
                "-bsf:v",
                "h264_metadata=sample_aspect_ratio=1/1:colour_primaries=1:transfer_characteristics=1:matrix_coefficients=1",
            ]
        );
    }

    fn canvas_input(source: InputSource) -> GraphicsInput {
        let mut probe = multichannel_ac3_input("canvas.nut")
            .video_input
            .probe_result;
        probe.path = source.input_path().unwrap();
        probe.format_name = Some("nut".to_owned());
        probe
            .streams
            .retain(|s| matches!(s, crate::probe::ProbeResultStream::Video(_)));
        if let crate::probe::ProbeResultStream::Video(video) = &mut probe.streams[0] {
            video.codec = "ffv1".to_owned();
            video.pix_fmt = "bgra".to_owned();
            video.width = Some(1280);
            video.height = Some(720);
        }
        GraphicsInput {
            layer_index: 0,
            input_source: source,
            probe_result: probe,
            stream_index: None,
            kind: GraphicsKind::Canvas(CanvasLayout::FullFrame),
            in_point: Duration::from_secs(3),
        }
    }

    #[rstest::rstest]
    #[case(940, 540, Some(None))]
    #[case(0, 0, Some(None))]
    #[case(1100, 600, Some(Some("crop=180:120:0:0")))]
    #[case(1280, 0, None)]
    #[case(u32::MAX, u32::MAX, None)]
    fn region_canvas_overlays_at_origin_clipped_to_output(
        #[case] x: u32,
        #[case] y: u32,
        #[case] expected: Option<Option<&str>>,
    ) {
        let mut input = multichannel_ac3_input("main.mkv");
        let mut graphics = canvas_input(InputSource::Local(crate::input::LocalInputSource {
            path: "canvas.nut".to_owned(),
        }));
        if let crate::probe::ProbeResultStream::Video(video) = &mut graphics.probe_result.streams[0]
        {
            video.width = Some(300);
            video.height = Some(150);
        }
        graphics.kind = GraphicsKind::Canvas(CanvasLayout::Region {
            origin: FramePoint { x, y },
        });
        input.graphics_inputs.push(graphics);
        let mut pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        let filter = args
            .windows(2)
            .filter(|a| a[0] == "-filter_complex")
            .map(|a| a[1].as_ref())
            .collect::<Vec<_>>()
            .join(";");

        let Some(crop) = expected else {
            assert!(!args.iter().any(|a| a == "canvas.nut"), "{args:?}");
            assert!(!filter.contains("overlay"), "{filter}");
            return;
        };
        let canvas_chain = filter.split(';').find(|c| c.starts_with("[1:0]")).unwrap();
        assert!(!canvas_chain.contains("scale="), "{filter}");
        match crop {
            Some(crop) => assert!(canvas_chain.contains(crop), "{filter}"),
            None => assert!(!canvas_chain.contains("crop="), "{filter}"),
        }
        assert!(filter.contains(&format!("overlay=x={x}:y={y}")), "{filter}");
    }

    #[test]
    fn canvas_sized_for_another_resolution_is_scaled_instead_of_failing() {
        let mut input = multichannel_ac3_input("main.mkv");
        let mut graphics = canvas_input(InputSource::Local(crate::input::LocalInputSource {
            path: "canvas.nut".to_owned(),
        }));
        if let crate::probe::ProbeResultStream::Video(video) = &mut graphics.probe_result.streams[0]
        {
            video.width = Some(1920);
            video.height = Some(1080);
        }
        input.graphics_inputs.push(graphics);
        let mut pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();
        pipeline.optimize().unwrap();
        let filter = pipeline
            .args()
            .windows(2)
            .filter(|a| a[0] == "-filter_complex")
            .map(|a| a[1].as_ref())
            .collect::<Vec<_>>()
            .join(";");
        assert!(filter.contains("scale=1280:720"), "{filter}");
        assert!(filter.contains("overlay=x=0:y=0"), "{filter}");
    }

    #[test]
    fn canvas_local_seeks_to_schedule_offset_plus_source_in_point() {
        for offset in [0, 44, 88] {
            let mut input = multichannel_ac3_input("main.mkv");
            input.playout_offset = Duration::from_secs(offset);
            input.graphics_inputs.push(canvas_input(InputSource::Local(
                crate::input::LocalInputSource {
                    path: "canvas.nut".to_owned(),
                },
            )));
            let mut pipeline =
                Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();
            pipeline.optimize().unwrap();
            let args = pipeline.args();
            let canvas = args.iter().position(|a| a == "canvas.nut").unwrap();
            assert_eq!(
                args[canvas - 5..canvas]
                    .iter()
                    .map(|a| a.as_ref())
                    .collect::<Vec<_>>(),
                [
                    "-ss",
                    &format!("{}ms", (offset + 3) * 1000),
                    "-t",
                    "30000ms",
                    "-i"
                ]
            );
            assert!(
                !args
                    .iter()
                    .any(|a| matches!(a.as_ref(), "-stream_loop" | "-ignore_loop" | "-framerate"))
            );
            let filter = args
                .windows(2)
                .filter(|a| a[0] == "-filter_complex")
                .map(|a| a[1].as_ref())
                .collect::<Vec<_>>()
                .join(";");
            assert!(filter.contains("overlay=x=0:y=0"), "{filter}");
            assert!(
                !filter.contains("fade=")
                    && !filter.contains("colorchannelmixer")
                    && !filter.contains("loop="),
                "{filter}"
            );
        }
    }

    fn qsv_with_runtime(runtime_api: (u16, u16)) -> HardwareAccel {
        HardwareAccel::Qsv(crate::accel::qsv::Qsv {
            capabilities: crate::capabilities::qsv::QsvCapabilities {
                supported_decoders: Default::default(),
                supported_encoders: Default::default(),
                upload_formats: Default::default(),
                convert_pairs: Default::default(),
                vpp_filters: Default::default(),
                rotation_formats: Default::default(),
                composite_pairs: Default::default(),
                runtime_api: Some(runtime_api),
            },
        })
    }

    fn loudnorm_args(seek: Duration, canvas: bool, loudness: bool) -> ArgVec {
        loudnorm_args_with(seek, canvas, loudness, (1, 35), true)
    }

    fn loudnorm_args_with(
        seek: Duration,
        canvas: bool,
        loudness: bool,
        runtime_api: (u16, u16),
        overlay_qsv: bool,
    ) -> ArgVec {
        loudnorm_args_in(
            Some("matroska,webm"),
            seek,
            canvas,
            loudness,
            runtime_api,
            overlay_qsv,
        )
    }

    fn loudnorm_args_in(
        format_name: Option<&str>,
        seek: Duration,
        canvas: bool,
        loudness: bool,
        runtime_api: (u16, u16),
        overlay_qsv: bool,
    ) -> ArgVec {
        let mut input = multichannel_ac3_input("main.mkv");
        input.audio_input.probe_result.format_name = format_name.map(str::to_owned);
        input.video_input.in_point = seek;
        input.audio_input.in_point = seek;
        if canvas {
            input.graphics_inputs.push(canvas_input(InputSource::Local(
                crate::input::LocalInputSource {
                    path: "canvas.nut".to_owned(),
                },
            )));
        }
        let mut output = stereo_output();
        if loudness {
            output.audio.transcode.loudness =
                Some(crate::output_settings::AudioLoudnessSettings::default());
        }
        output.accel = Some(qsv_with_runtime(runtime_api));
        let ffmpeg_info = FfmpegInfo {
            hwaccels: [crate::ffmpeg_info::KnownHardwareAccel::Qsv.to_string()].into(),
            video_filters: overlay_qsv
                .then(|| crate::ffmpeg_info::KnownVideoFilter::OverlayQsv.to_string())
                .into_iter()
                .collect(),
            ..FfmpegInfo::software_defaults()
                .with_capabilities(crate::ffmpeg_info::FfmpegCapabilities::all())
        };
        let mut pipeline = Pipeline::full(&ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        pipeline.args()
    }

    #[test]
    fn own_input_keeps_sync_for_containers_without_timestamp_discontinuities() {
        assert!(super::own_input_keeps_sync(Some("matroska,webm")));
        assert!(super::own_input_keeps_sync(Some("avi")));
        assert!(!super::own_input_keeps_sync(Some("mpegts")));
        assert!(!super::own_input_keeps_sync(Some("hls,applehttp")));
        assert!(!super::own_input_keeps_sync(None));
    }

    #[test]
    fn loudnorm_with_canvas_reads_audio_through_its_own_input() {
        let args = loudnorm_args(Duration::from_millis(12_345), true, true);

        assert_eq!(
            input_seeks(&args),
            vec![
                ("main.mkv".to_owned(), Some("12345ms".to_owned())),
                ("main.mkv".to_owned(), Some("12345ms".to_owned())),
                ("canvas.nut".to_owned(), Some("3000ms".to_owned())),
            ]
        );

        let filter = args
            .windows(2)
            .filter(|a| a[0] == "-filter_complex")
            .map(|a| a[1].as_ref())
            .collect::<Vec<_>>()
            .join(";");
        assert!(filter.contains("[1:1]loudnorm="), "{filter}");
        assert!(filter.contains("[0:0]"), "{filter}");
        assert!(filter.contains("overlay_qsv"), "{filter}");

        // the downmix belongs to the audio input, not the video input that shares its file
        let inputs: Vec<usize> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| *a == "-i")
            .map(|(i, _)| i)
            .collect();
        let downmix = args.iter().position(|a| a == "-downmix").expect("-downmix");
        assert!(inputs[0] < downmix && downmix < inputs[1], "{args:?}");

        assert_eq!(shortest_video_buf_duration(&args), None, "{args:?}");
    }

    fn shortest_video_buf_duration(args: &ArgVec) -> Option<&str> {
        assert!(
            !args.iter().any(|a| a == "-shortest_buf_duration"),
            "legacy global -shortest_buf_duration must not be emitted: {args:?}"
        );
        assert!(args.iter().any(|a| a == "-shortest"), "{args:?}");
        args.windows(2)
            .find(|a| a[0] == "-shortest_video_buf_duration")
            .map(|a| a[1].as_ref())
    }

    #[test]
    fn audio_shares_the_video_input_with_dynamic_qsv_pools() {
        for runtime_api in [(2, 9), (2, 10), (2, 15)] {
            let args = loudnorm_args_with(Duration::ZERO, true, true, runtime_api, true);
            assert_eq!(
                args.iter().filter(|a| *a == "main.mkv").count(),
                1,
                "runtime {runtime_api:?}: {args:?}"
            );
            assert_eq!(
                shortest_video_buf_duration(&args),
                Some("0.100"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn audio_shares_the_video_input_with_a_software_canvas_overlay() {
        let args = loudnorm_args_in(Some("mpegts"), Duration::ZERO, true, true, (1, 35), false);
        assert_eq!(
            args.iter().filter(|a| *a == "main.mkv").count(),
            1,
            "{args:?}"
        );
        assert_eq!(
            shortest_video_buf_duration(&args),
            Some("0.100"),
            "{args:?}"
        );
    }

    #[test]
    fn audio_shares_the_video_input_without_loudnorm_or_canvas() {
        for (canvas, loudness, buffer) in [
            (false, true, Some("0.100")),
            (true, false, None),
            (false, false, None),
        ] {
            let args = loudnorm_args_in(
                Some("mpegts"),
                Duration::ZERO,
                canvas,
                loudness,
                (1, 35),
                true,
            );
            assert_eq!(
                args.iter().filter(|a| *a == "main.mkv").count(),
                1,
                "canvas={canvas} loudness={loudness}: {args:?}"
            );
            assert_eq!(shortest_video_buf_duration(&args), buffer, "{args:?}");
        }
    }

    #[test]
    fn fixed_qsv_pool_reads_audio_through_its_own_input_when_sync_allows() {
        for (format_name, own) in [
            (Some("matroska,webm"), true),
            (Some("asf"), true),
            (Some("mov,mp4,m4a,3gp,3g2,mj2"), true),
            (Some("mpegts"), false),
            (Some("mpeg"), false),
            (None, false),
        ] {
            let args = loudnorm_args_in(format_name, Duration::ZERO, false, false, (1, 35), true);
            let inputs = args.iter().filter(|a| *a == "main.mkv").count();
            assert_eq!(inputs, if own { 2 } else { 1 }, "{format_name:?}: {args:?}");
        }

        let args = loudnorm_args_in(Some("asf"), Duration::ZERO, false, false, (2, 9), true);
        assert_eq!(
            args.iter().filter(|a| *a == "main.mkv").count(),
            1,
            "{args:?}"
        );
    }

    #[test]
    fn loudnorm_caps_shortest_buffer_only_when_audio_shares_the_demuxer() {
        for (format_name, buffer) in [
            (Some("matroska,webm"), None),
            (Some("mov,mp4,m4a,3gp,3g2,mj2"), None),
            (Some("mpegts"), Some("0.100")),
            (None, Some("0.100")),
        ] {
            let args = loudnorm_args_in(format_name, Duration::ZERO, false, true, (1, 35), true);
            assert_eq!(
                shortest_video_buf_duration(&args),
                buffer,
                "{format_name:?}: {args:?}"
            );
        }
    }

    #[test]
    fn loudnorm_shortest_video_early_release_covers_capabilities_accels_inputs_and_copy() {
        use crate::capabilities::rkmpp::RkmppCapabilities;
        use crate::ffmpeg_info::{FfmpegCapabilities, KnownEncoder, KnownHardwareAccel};
        use crate::output_settings::CopyPolicy;

        let all_caps = FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::all());
        let caps_9_1_2 =
            FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::etv_9_1_2());
        let conservative =
            FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::conservative());

        let loudnorm_output = || {
            let mut output = stereo_output();
            output.audio.transcode.loudness =
                Some(crate::output_settings::AudioLoudnessSettings::default());
            output
        };

        // Software transcode: gated strictly on shortest_video_early_release.
        for (info, expected) in [
            (&all_caps, Some("0.100")),
            (&caps_9_1_2, None),
            (&conservative, None),
        ] {
            let mut pipeline =
                Pipeline::full(info, multichannel_ac3_input("main.mkv"), loudnorm_output())
                    .unwrap();
            pipeline.optimize().unwrap();
            assert_eq!(
                shortest_video_buf_duration(&pipeline.args()),
                expected,
                "caps={:?}",
                info.capabilities().shortest_video_early_release
            );
        }

        // Loudnorm off: never emitted even when capable.
        let mut no_loudnorm = Pipeline::full(
            &all_caps,
            multichannel_ac3_input("main.mkv"),
            stereo_output(),
        )
        .unwrap();
        no_loudnorm.optimize().unwrap();
        assert_eq!(shortest_video_buf_duration(&no_loudnorm.args()), None);

        // Distinct audio file: never emitted (no shared demuxer).
        let distinct = separate_audio_input(
            InputSource::Local(crate::input::LocalInputSource {
                path: String::from("song.flac"),
            }),
            Duration::ZERO,
        );
        let mut distinct_pipeline = Pipeline::full(&all_caps, distinct, loudnorm_output()).unwrap();
        distinct_pipeline.optimize().unwrap();
        assert_eq!(shortest_video_buf_duration(&distinct_pipeline.args()), None);

        // Generated silence (missing audio stream): never emitted (no shared demuxer).
        let mut silent = multichannel_ac3_input("silent.mkv");
        silent
            .audio_input
            .probe_result
            .streams
            .retain(|s| !matches!(s, ProbeResultStream::Audio(_)));
        let mut silent_pipeline = Pipeline::full(&all_caps, silent, loudnorm_output()).unwrap();
        silent_pipeline.optimize().unwrap();
        assert_eq!(shortest_video_buf_duration(&silent_pipeline.args()), None);

        // Video copy: -shortest retained, no early-release buffer (D2).
        let mut video_copy_out = loudnorm_output();
        video_copy_out.video.copy = Some(CopyPolicy::default());
        video_copy_out.video.transcode.size = None;
        let mut video_copy = Pipeline::full(
            &all_caps,
            multichannel_ac3_input("main.mkv"),
            video_copy_out,
        )
        .unwrap();
        video_copy.optimize().unwrap();
        let vc_args = video_copy.args();
        assert_eq!(arg_value(&vc_args, "-vcodec"), Some("copy"));
        assert_eq!(shortest_video_buf_duration(&vc_args), None);

        // Audio copy: -shortest and both buffer options absent (D2).
        let mut audio_copy_out = loudnorm_output();
        audio_copy_out.audio.copy = Some(CopyPolicy::default());
        let mut audio_copy = Pipeline::full(
            &all_caps,
            multichannel_ac3_input("main.mkv"),
            audio_copy_out,
        )
        .unwrap();
        audio_copy.optimize().unwrap();
        let ac_args = audio_copy.args();
        assert_eq!(arg_value(&ac_args, "-acodec"), Some("copy"));
        assert!(!ac_args.iter().any(|a| a == "-shortest"), "{ac_args:?}");
        assert!(
            !ac_args.iter().any(|a| a == "-shortest_video_buf_duration"),
            "{ac_args:?}"
        );
        assert!(
            !ac_args.iter().any(|a| a == "-shortest_buf_duration"),
            "{ac_args:?}"
        );

        // RKMPP with 0031 reopens audio for loudnorm: no early-release buffer.
        let mut rkmpp_info = all_caps.clone();
        rkmpp_info
            .hwaccels
            .insert(KnownHardwareAccel::Rkmpp.to_string());
        rkmpp_info
            .encoders
            .insert(KnownEncoder::H264Rkmpp.to_string());
        let mut rkmpp_out = loudnorm_output();
        rkmpp_out.accel = Some(HardwareAccel::Rkmpp(crate::accel::rkmpp::Rkmpp {
            capabilities: RkmppCapabilities {
                supported_decoders: Default::default(),
                supported_encoders: [(VideoFormat::H264, 8)].into(),
            },
        }));
        let mut rkmpp =
            Pipeline::full(&rkmpp_info, multichannel_ac3_input("main.ts"), rkmpp_out).unwrap();
        rkmpp.optimize().unwrap();
        let rkmpp_args = rkmpp.args();
        assert_eq!(
            rkmpp_args.iter().filter(|a| *a == "main.ts").count(),
            2,
            "{rkmpp_args:?}"
        );
        assert_eq!(shortest_video_buf_duration(&rkmpp_args), None);

        // D4: fixed-pool QSV without shortest_video_early_release (9.1-2) falls back to software
        // only when audio actually shares the demuxer (TS without QSV canvas, or TS with software
        // canvas), and stays on QSV when audio is reopened (MP4 or TS with QSV canvas).
        let make_qsv_info = |caps: FfmpegCapabilities, overlay_qsv: bool| {
            let mut info = FfmpegInfo::software_defaults().with_capabilities(caps);
            info.hwaccels.insert(KnownHardwareAccel::Qsv.to_string());
            info.encoders.insert(KnownEncoder::H264Qsv.to_string());
            if overlay_qsv {
                info.video_filters
                    .insert(KnownVideoFilter::OverlayQsv.to_string());
            }
            info
        };
        let make_qsv = |runtime: (u16, u16)| {
            let mut qsv = qsv_with_runtime(runtime);
            if let HardwareAccel::Qsv(ref mut q) = qsv {
                q.capabilities
                    .supported_encoders
                    .insert(VideoFormat::H264, vec![8]);
            }
            qsv
        };

        for (format_name, canvas, overlay_qsv, runtime, caps, expected_codec, expected_buf) in [
            // Dynamic QSV without 0054: stays QSV, no buffer cap.
            (
                Some("mpegts"),
                false,
                true,
                (2, 9),
                FfmpegCapabilities::etv_9_1_2(),
                "h264_qsv",
                None,
            ),
            // Fixed QSV + TS + no canvas without 0054: D4 software fallback, no buffer cap.
            (
                Some("mpegts"),
                false,
                true,
                (1, 35),
                FfmpegCapabilities::etv_9_1_2(),
                "libx264",
                None,
            ),
            // Fixed QSV + TS + software canvas (no overlay_qsv) without 0054: D4 software fallback.
            (
                Some("mpegts"),
                true,
                false,
                (1, 35),
                FfmpegCapabilities::etv_9_1_2(),
                "libx264",
                None,
            ),
            // Fixed QSV + TS + QSV canvas without 0054: audio reopened via 0031 -> stays QSV.
            (
                Some("mpegts"),
                true,
                true,
                (1, 35),
                FfmpegCapabilities::etv_9_1_2(),
                "h264_qsv",
                None,
            ),
            // Fixed QSV + MP4 without 0054: audio reopened via 0031 -> stays QSV.
            (
                Some("mov,mp4,m4a,3gp,3g2,mj2"),
                false,
                true,
                (1, 35),
                FfmpegCapabilities::etv_9_1_2(),
                "h264_qsv",
                None,
            ),
            // Fixed QSV + TS + no canvas WITH 0054: stays QSV with 0.100 s early release.
            (
                Some("mpegts"),
                false,
                true,
                (1, 35),
                FfmpegCapabilities::all(),
                "h264_qsv",
                Some("0.100"),
            ),
        ] {
            let mut input = multichannel_ac3_input("main.mkv");
            input.audio_input.probe_result.format_name = format_name.map(str::to_owned);
            if canvas {
                input.graphics_inputs.push(canvas_input(InputSource::Local(
                    crate::input::LocalInputSource {
                        path: "canvas.nut".to_owned(),
                    },
                )));
            }
            let mut output = loudnorm_output();
            output.accel = Some(make_qsv(runtime));
            let info = make_qsv_info(caps, overlay_qsv);
            let mut pipeline = Pipeline::full(&info, input, output).unwrap();
            pipeline.optimize().unwrap();
            let args = pipeline.args();
            assert_eq!(
                arg_value(&args, "-vcodec"),
                Some(expected_codec),
                "format={format_name:?} canvas={canvas} overlay_qsv={overlay_qsv} runtime={runtime:?}: {args:?}"
            );
            assert_eq!(
                shortest_video_buf_duration(&args),
                expected_buf,
                "format={format_name:?} canvas={canvas} overlay_qsv={overlay_qsv} runtime={runtime:?}: {args:?}"
            );
        }
    }

    #[test]
    fn canvas_http_headers_use_process_context_without_seeking() {
        use crate::input::{HttpInputOptions, HttpInputSource};
        let source = InputSource::Http(HttpInputSource {
            uri: "http://localhost/canvas".to_owned(),
            options: HttpInputOptions {
                headers: vec!["Authorization: Bearer test".to_owned()],
                ..Default::default()
            },
        });
        // Probing/extraction retain only configured headers.
        let probe_args = source.args_for_input().join(" ");
        assert!(probe_args.contains("Authorization: Bearer test"));
        assert!(!probe_args.contains("x-etv-"));
        for offset in [0, 44, 88] {
            for override_rate in [None, Some(FrameRate::parse("25/1"))] {
                let mut input = multichannel_ac3_input("main.mkv");
                input.channel_number = Some("12.1".to_owned());
                input.playout_offset = Duration::from_secs(offset);
                input.graphics_inputs.push(canvas_input(source.clone()));
                let mut output = stereo_output();
                output.frame_rate = override_rate.clone();
                let pipeline =
                    Pipeline::full(&FfmpegInfo::software_defaults(), input, output).unwrap();
                let args = pipeline.args();
                let headers = args.windows(2).find(|a| a[0] == "-headers").unwrap()[1].as_ref();
                let expected_rate = override_rate
                    .as_ref()
                    .map_or("30000/1001", |r| r.r_frame_rate.as_str());
                assert_eq!(
                    headers,
                    format!(
                        "Authorization: Bearer test\r\nx-etv-channel:12.1\r\nx-etv-offset-ms:{}\r\nx-etv-duration-ms:30000\r\nx-etv-frame-rate:{expected_rate}\r\n",
                        offset * 1000
                    )
                );
                assert_eq!(args.iter().filter(|a| *a == "-headers").count(), 1);
                assert!(!args.iter().any(|a| matches!(
                    a.as_ref(),
                    "-ss" | "-stream_loop" | "-framerate" | "-ignore_loop"
                )));
                let canvas = args
                    .iter()
                    .position(|a| a == "http://localhost/canvas")
                    .unwrap();
                assert_eq!(
                    args[canvas - 3..canvas]
                        .iter()
                        .map(|a| a.as_ref())
                        .collect::<Vec<_>>(),
                    ["-t", "30000ms", "-i"]
                );
            }
        }
    }

    #[test]
    fn image2pipe_qoi_canvas_sets_format_framerate_and_codec() {
        use crate::input::{HttpInputOptions, HttpInputSource};

        let mut input = multichannel_ac3_input("main.mkv");
        let mut graphics = canvas_input(InputSource::Http(HttpInputSource {
            uri: "http://localhost/canvas".to_owned(),
            options: HttpInputOptions::default(),
        }));
        graphics.probe_result.format_name = Some("image2pipe".to_owned());
        if let crate::probe::ProbeResultStream::Video(video) = &mut graphics.probe_result.streams[0]
        {
            video.codec = "qoi".to_owned();
            video.pix_fmt = "rgba".to_owned();
        }
        input.graphics_inputs.push(graphics);

        let pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();
        let args = pipeline.args();
        let canvas = args
            .iter()
            .position(|a| a == "http://localhost/canvas")
            .unwrap();
        assert_eq!(
            args[canvas - 9..canvas]
                .iter()
                .map(|a| a.as_ref())
                .collect::<Vec<_>>(),
            [
                "-f",
                "image2pipe",
                "-framerate",
                "30000/1001",
                "-vcodec",
                "qoi",
                "-t",
                "30000ms",
                "-i"
            ]
        );
    }

    #[test]
    fn contextual_headers_reach_only_canvas_http_inputs() {
        use crate::input::{HttpInputOptions, HttpInputSource};
        let http = |uri: &str| {
            InputSource::Http(HttpInputSource {
                uri: uri.to_owned(),
                options: HttpInputOptions::default(),
            })
        };
        let mut input = multichannel_ac3_input("http://localhost/video");
        input.video_input.input_source = http("http://localhost/video");
        input.audio_input.input_source = http("http://localhost/audio");
        input.audio_input.probe_result.path = "http://localhost/audio".to_owned();
        // Media seeks include a source in-point; headers must report schedule time only.
        input.video_input.in_point = Duration::from_secs(54);
        input.video_input.out_point = Duration::from_secs(98);
        input.audio_input.in_point = Duration::from_secs(54);
        input.audio_input.out_point = Duration::from_secs(98);
        input.playout_offset = Duration::from_secs(44);
        input.channel_number = Some("7".to_owned());
        let mut subtitle = multichannel_ac3_input("http://localhost/subtitle").video_input;
        subtitle.input_source = http("http://localhost/subtitle");
        subtitle.probe_result.streams.truncate(1);
        if let crate::probe::ProbeResultStream::Video(video) = &mut subtitle.probe_result.streams[0]
        {
            video.codec_type = crate::probe::CodecType::Subtitle;
            video.codec = "hdmv_pgs_subtitle".to_owned();
        }
        input.subtitle_input = Some(subtitle);
        input
            .graphics_inputs
            .push(canvas_input(http("http://localhost/canvas")));
        let pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();
        let args = pipeline.args();
        let mut inputs = 0;
        for group in args.split_inclusive(|a| a.starts_with("http://localhost/")) {
            if !group
                .last()
                .is_some_and(|a| a.starts_with("http://localhost/"))
            {
                continue;
            }
            inputs += 1;
            let headers: Vec<_> = group.windows(2).filter(|a| a[0] == "-headers").collect();
            if group.last().is_some_and(|a| a.ends_with("/canvas")) {
                assert_eq!(headers.len(), 1, "{group:?}");
                assert_eq!(
                    headers[0][1],
                    "x-etv-channel:7\r\nx-etv-offset-ms:44000\r\nx-etv-duration-ms:44000\r\nx-etv-frame-rate:30000/1001\r\n"
                );
            } else {
                assert!(headers.is_empty(), "{group:?}");
            }
        }
        assert_eq!(inputs, 4);
    }

    fn filter_complex(args: &ArgVec) -> String {
        args.windows(2)
            .filter(|a| a[0] == "-filter_complex")
            .map(|a| a[1].as_ref())
            .collect::<Vec<_>>()
            .join(";")
    }

    fn arg_value<'a>(args: &'a ArgVec, option: &str) -> Option<&'a str> {
        args.iter()
            .rposition(|a| a == option)
            .map(|i| args[i + 1].as_ref())
    }

    #[test]
    fn target_frame_rate_converts_after_deinterlace_and_before_scale() {
        let mut input = multichannel_ac3_input("main.mkv");
        if let crate::probe::ProbeResultStream::Video(video) =
            &mut input.video_input.probe_result.streams[0]
        {
            video.field_order = Some("tt".to_owned());
        }
        let mut output = stereo_output();
        output.frame_rate = FrameRate::parse_target("25");
        let ffmpeg_info = FfmpegInfo {
            video_filters: [crate::ffmpeg_info::KnownVideoFilter::Yadif.to_string()].into(),
            ..FfmpegInfo::software_defaults()
        };
        let mut pipeline = Pipeline::full(&ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();

        let filter = filter_complex(&args);
        let position = |needle: &str| filter.find(needle).expect(&filter);
        assert!(
            position("yadif") < position("fps=25") && position("fps=25") < position("scale="),
            "{filter}"
        );
        assert_eq!(arg_value(&args, "-g"), Some("50"), "{args:?}");
        assert_eq!(arg_value(&args, "-r"), Some("25"), "{args:?}");
        assert_eq!(arg_value(&args, "-fps_mode"), Some("cfr"), "{args:?}");
    }

    #[test]
    fn no_target_frame_rate_keeps_source_rate() {
        let mut pipeline = Pipeline::full(
            &FfmpegInfo::software_defaults(),
            multichannel_ac3_input("main.mkv"),
            stereo_output(),
        )
        .unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();

        assert!(!filter_complex(&args).contains("fps="), "{args:?}");
        assert_eq!(arg_value(&args, "-g"), Some("60"), "{args:?}");
        assert!(!args.iter().any(|a| a == "-r"), "{args:?}");
    }

    #[test]
    fn copy_with_target_frame_rate_copies_only_matching_rates() {
        for (target, copies) in [("30000/1001", true), ("25", false)] {
            let mut output = stereo_output();
            output.video.copy = Some(crate::output_settings::CopyPolicy::default());
            output.frame_rate = FrameRate::parse_target(target);
            let mut pipeline = Pipeline::full(
                &FfmpegInfo::software_defaults(),
                multichannel_ac3_input("main.mkv"),
                output,
            )
            .unwrap();
            pipeline.optimize().unwrap();
            let args = pipeline.args();

            if copies {
                assert_eq!(arg_value(&args, "-vcodec"), Some("copy"), "{args:?}");
                assert!(!args.iter().any(|a| a == "-r"), "{args:?}");
            } else {
                assert_eq!(arg_value(&args, "-vcodec"), Some("libx264"), "{args:?}");
                assert_eq!(arg_value(&args, "-r"), Some(target), "{args:?}");
                assert!(filter_complex(&args).contains("fps=25"), "{args:?}");
                assert_eq!(
                    pipeline.copy_decisions().transcode_summary().as_deref(),
                    Some("video (frame rate 30000/1001 is not 25)")
                );
            }
        }
    }

    #[test]
    fn still_image_graphics_decode_at_target_frame_rate() {
        for (target, expected) in [(None, "30000/1001"), (Some("25"), "25")] {
            let mut input = multichannel_ac3_input("main.mkv");
            let mut watermark = canvas_input(InputSource::Local(crate::input::LocalInputSource {
                path: "watermark.png".to_owned(),
            }));
            watermark.kind = GraphicsKind::Media(crate::input::MediaGraphicsOptions {
                location: crate::input::GraphicsLocation::BottomRight,
                width_percent: Some(10.0),
                within_source_content: Some(true),
                horizontal_margin_percent: Some(5.0),
                vertical_margin_percent: Some(5.0),
                opacity_percent: Some(100.0),
                timing: None,
            });
            watermark.probe_result.format_name = Some("image2".to_owned());
            if let crate::probe::ProbeResultStream::Video(video) =
                &mut watermark.probe_result.streams[0]
            {
                video.codec = "png".to_owned();
                video.pix_fmt = "rgba".to_owned();
            }
            input.graphics_inputs.push(watermark);
            let mut output = stereo_output();
            output.frame_rate = target.and_then(FrameRate::parse_target);
            let mut pipeline =
                Pipeline::full(&FfmpegInfo::software_defaults(), input, output).unwrap();
            pipeline.optimize().unwrap();
            let args = pipeline.args();

            assert_eq!(arg_value(&args, "-framerate"), Some(expected), "{args:?}");
        }
    }

    #[test]
    fn still_image_graphics_loop_ends_with_item() {
        let mut input = multichannel_ac3_input("main.mkv");
        let mut watermark = canvas_input(InputSource::Local(crate::input::LocalInputSource {
            path: "watermark.png".to_owned(),
        }));
        watermark.kind = GraphicsKind::Media(crate::input::MediaGraphicsOptions {
            location: crate::input::GraphicsLocation::BottomRight,
            width_percent: Some(10.0),
            within_source_content: Some(true),
            horizontal_margin_percent: Some(5.0),
            vertical_margin_percent: Some(5.0),
            opacity_percent: Some(100.0),
            timing: Some(crate::input::GraphicsTiming::Periodic(
                crate::input::PeriodicTiming {
                    clock: crate::input::PeriodicClock::Content,
                    frequency_ms: 10000,
                    phase_offset_ms: None,
                    disable_after_ms: None,
                    fade_ms: Some(1000),
                    hold_ms: 2000,
                },
            )),
        });
        watermark.probe_result.format_name = Some("image2".to_owned());
        if let crate::probe::ProbeResultStream::Video(video) =
            &mut watermark.probe_result.streams[0]
        {
            video.codec = "png".to_owned();
            video.pix_fmt = "rgba".to_owned();
        }
        input.graphics_inputs.push(watermark);
        let mut pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();

        let image = args.iter().position(|a| a == "watermark.png").unwrap();
        assert_eq!(
            args[image - 7..image]
                .iter()
                .map(|a| a.as_ref())
                .collect::<Vec<_>>(),
            [
                "-loop",
                "1",
                "-framerate",
                "30000/1001",
                "-t",
                "30000ms",
                "-i"
            ]
        );
        assert!(!filter_complex(&args).contains("loop="), "{args:?}");
    }

    fn still_watermark_pipeline(
        opacity_percent: f32,
        fade_ms: Option<u64>,
        accel: Option<HardwareAccel>,
        ffmpeg_info: &FfmpegInfo,
    ) -> Pipeline {
        let mut input = multichannel_ac3_input("main.mkv");
        let mut watermark = canvas_input(InputSource::Http(crate::input::HttpInputSource {
            uri: "http://localhost/watermark.png".to_owned(),
            options: Default::default(),
        }));
        watermark.kind = GraphicsKind::Media(crate::input::MediaGraphicsOptions {
            location: crate::input::GraphicsLocation::BottomRight,
            width_percent: Some(10.0),
            within_source_content: Some(true),
            horizontal_margin_percent: Some(5.0),
            vertical_margin_percent: Some(5.0),
            opacity_percent: Some(opacity_percent),
            timing: fade_ms.map(|fade_ms| {
                crate::input::GraphicsTiming::Periodic(crate::input::PeriodicTiming {
                    clock: crate::input::PeriodicClock::Content,
                    frequency_ms: 10000,
                    phase_offset_ms: None,
                    disable_after_ms: None,
                    fade_ms: Some(fade_ms),
                    hold_ms: 2000,
                })
            }),
        });
        watermark.probe_result.format_name = Some("image2".to_owned());
        watermark.probe_result.path = "http://localhost/watermark.png".to_owned();
        if let crate::probe::ProbeResultStream::Video(video) =
            &mut watermark.probe_result.streams[0]
        {
            video.codec = "png".to_owned();
            video.pix_fmt = "rgba".to_owned();
            video.stream_index = 1;
        }
        input.graphics_inputs.push(watermark);
        let mut output = stereo_output();
        output.accel = accel;
        let mut pipeline = Pipeline::full(ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        pipeline
    }

    fn watermark_secondary(args: &ArgVec) -> String {
        let filter = filter_complex(args);
        filter
            .split(';')
            .find(|chain| chain.ends_with("[v_s0]"))
            .expect(&filter)
            .to_owned()
    }

    #[test]
    fn still_image_bake_renders_static_filters_once() {
        let mut pipeline =
            still_watermark_pipeline(50.0, None, None, &FfmpegInfo::software_defaults());
        let bakes = pipeline.still_image_bakes();
        assert_eq!(bakes.len(), 1, "{bakes:?}");
        let bake = &bakes[0];
        assert_eq!(bake.stream_index, 1);
        assert!(matches!(bake.input_source, InputSource::Http(_)));
        assert!(
            bake.filter.contains("colorchannelmixer=aa=0.5"),
            "{}",
            bake.filter
        );
        assert!(bake.filter.contains("scale="), "{}", bake.filter);

        let before = watermark_secondary(&pipeline.args());
        assert!(before.contains("colorchannelmixer"), "{before}");

        pipeline.use_baked_still_image(bake, "cache/baked.raw");
        let args = pipeline.args();
        let image = args.iter().position(|a| a == "cache/baked.raw").unwrap();
        assert_eq!(
            args[image - 15..image]
                .iter()
                .map(|a| a.as_ref())
                .collect::<Vec<_>>(),
            [
                "-loop",
                "1",
                "-framerate",
                "30000/1001",
                "-t",
                "30000ms",
                "-color_range",
                "tv",
                "-f",
                "image2",
                "-pixel_format",
                bake.pixel_format.as_arg(),
                "-video_size",
                &format!("{}x{}", bake.size.width, bake.size.height),
                "-i"
            ]
        );
        assert!(
            !args
                .iter()
                .any(|a| a.contains("http://localhost/watermark.png")),
            "{args:?}"
        );
        let filter = filter_complex(&args);
        assert!(filter.contains("[v_m0][1:0]overlay="), "{filter}");
        assert!(!filter.contains("colorchannelmixer"), "{filter}");
        assert!(pipeline.still_image_bakes().is_empty());
    }

    #[test]
    fn still_image_bake_keeps_fades_in_the_graph() {
        let mut pipeline =
            still_watermark_pipeline(100.0, Some(1000), None, &FfmpegInfo::software_defaults());
        let bake = pipeline.still_image_bakes().remove(0);
        assert!(!bake.filter.contains("fade="), "{}", bake.filter);
        assert!(bake.pixel_format.has_alpha(), "{bake:?}");

        pipeline.use_baked_still_image(&bake, "baked.raw");
        let after = watermark_secondary(&pipeline.args());
        assert!(after.contains("fade="), "{after}");
        assert!(!after.contains("scale="), "{after}");
    }

    #[test]
    fn still_image_bake_renders_qsv_upload_format() {
        let mut accel = qsv_with_runtime((2, 9));
        if let HardwareAccel::Qsv(qsv) = &mut accel {
            qsv.capabilities.upload_formats = [crate::capabilities::qsv::QsvFourCC(
                libvpl_sys::MFX_FOURCC_RGB4,
            )]
            .into();
        }
        let ffmpeg_info = FfmpegInfo {
            hwaccels: [crate::ffmpeg_info::KnownHardwareAccel::Qsv.to_string()].into(),
            video_filters: [crate::ffmpeg_info::KnownVideoFilter::OverlayQsv.to_string()].into(),
            ..FfmpegInfo::software_defaults()
        };
        for fade_ms in [None, Some(1000)] {
            let mut pipeline =
                still_watermark_pipeline(50.0, fade_ms, Some(accel.clone()), &ffmpeg_info);
            let bake = pipeline.still_image_bakes().remove(0);
            assert_eq!(bake.pixel_format, PixelFormat::Bgra, "{bake:?}");

            pipeline.use_baked_still_image(&bake, "baked.raw");
            let after = watermark_secondary(&pipeline.args());
            assert!(!after.contains("format="), "{after}");
            assert!(after.contains("hwupload"), "{after}");
        }
    }

    #[test]
    fn animated_graphics_are_not_baked() {
        let mut input = multichannel_ac3_input("main.mkv");
        let mut watermark = canvas_input(InputSource::Local(crate::input::LocalInputSource {
            path: "watermark.gif".to_owned(),
        }));
        watermark.kind = GraphicsKind::Media(crate::input::MediaGraphicsOptions {
            location: crate::input::GraphicsLocation::BottomRight,
            width_percent: Some(10.0),
            within_source_content: Some(true),
            horizontal_margin_percent: None,
            vertical_margin_percent: None,
            opacity_percent: Some(50.0),
            timing: None,
        });
        if let crate::probe::ProbeResultStream::Video(video) =
            &mut watermark.probe_result.streams[0]
        {
            video.codec = "gif".to_owned();
        }
        input.graphics_inputs.push(watermark);
        let mut pipeline =
            Pipeline::full(&FfmpegInfo::software_defaults(), input, stereo_output()).unwrap();
        pipeline.optimize().unwrap();
        assert!(pipeline.still_image_bakes().is_empty());
    }

    fn qsv_h264_args(runtime_api: (u16, u16), size: FrameSize) -> ArgVec {
        qsv_h264_args_with_geometry(runtime_api, size, ScalingMode::ScaleAndPad, None)
    }

    fn qsv_h264_args_with_geometry(
        runtime_api: (u16, u16),
        size: FrameSize,
        scaling_mode: ScalingMode,
        sample_aspect_ratio: Option<&str>,
    ) -> ArgVec {
        let mut accel = qsv_with_runtime(runtime_api);
        if let HardwareAccel::Qsv(qsv) = &mut accel {
            qsv.capabilities.supported_decoders = [(VideoFormat::H264, vec![8])].into();
            qsv.capabilities.supported_encoders = [(VideoFormat::H264, vec![8])].into();
        }
        let mut output = stereo_output();
        output.video.transcode.size = Some(size);
        output.video.transcode.scaling_mode = scaling_mode;
        output.accel = Some(accel);
        let ffmpeg_info = FfmpegInfo {
            hwaccels: [crate::ffmpeg_info::KnownHardwareAccel::Qsv.to_string()].into(),
            video_filters: [crate::ffmpeg_info::KnownVideoFilter::VppQsv.to_string()].into(),
            ..FfmpegInfo::software_defaults()
        }
        .with_encoder("h264_qsv")
        .with_capabilities(crate::ffmpeg_info::FfmpegCapabilities::all());
        let mut input = multichannel_ac3_input("main.mkv");
        if let crate::probe::ProbeResultStream::Video(video) =
            &mut input.video_input.probe_result.streams[0]
        {
            video.sample_aspect_ratio = sample_aspect_ratio.map(str::to_owned);
        }
        let mut pipeline = Pipeline::full(&ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        pipeline.args()
    }

    #[test]
    fn legacy_qsv_copies_decoder_surfaces_before_encode() {
        let source_size = FrameSize {
            width: 720,
            height: 480,
        };

        let filter = filter_complex(&qsv_h264_args((1, 20), source_size));
        assert!(filter.contains("scale_qsv"), "{filter}");

        let filter = filter_complex(&qsv_h264_args((2, 9), source_size));
        assert!(!filter.contains("scale_qsv"), "{filter}");
    }

    #[test]
    fn legacy_qsv_copies_decoder_surfaces_after_anamorphic_stretch_without_resize() {
        let filter = filter_complex(&qsv_h264_args_with_geometry(
            (1, 20),
            FrameSize {
                width: 720,
                height: 480,
            },
            ScalingMode::Stretch,
            Some("32:27"),
        ));
        // A same-size vpp_qsv plus setsar only changes metadata, not the surfaces.
        assert!(filter.contains("scale_qsv"), "{filter}");
    }

    #[test]
    fn legacy_qsv_skips_copy_after_vpp() {
        let filter = filter_complex(&qsv_h264_args(
            (1, 20),
            FrameSize {
                width: 1280,
                height: 720,
            },
        ));
        assert!(filter.contains("vpp_qsv="), "{filter}");
        assert!(!filter.contains("scale_qsv"), "{filter}");
    }

    #[test]
    fn b_frames_disabled_emits_bf_zero() {
        let default_args = Pipeline::full(
            &FfmpegInfo::software_defaults(),
            multichannel_ac3_input("main.mkv"),
            stereo_output(),
        )
        .unwrap()
        .args();
        assert!(!default_args.iter().any(|a| a == "-bf"), "{default_args:?}");

        let mut no_bf = stereo_output();
        no_bf.video.transcode.b_frames = false;
        let args = Pipeline::full(
            &FfmpegInfo::software_defaults(),
            multichannel_ac3_input("main.mkv"),
            no_bf,
        )
        .unwrap()
        .args();
        assert_eq!(arg_value(&args, "-bf"), Some("0"), "{args:?}");

        let mut copy = stereo_output();
        copy.video.copy = Some(crate::output_settings::CopyPolicy::default());
        copy.video.transcode.b_frames = false;
        let copy_args = Pipeline::full(
            &FfmpegInfo::software_defaults(),
            multichannel_ac3_input("main.mkv"),
            copy,
        )
        .unwrap()
        .args();
        assert!(!copy_args.iter().any(|a| a == "-bf"), "{copy_args:?}");
    }

    fn ffmpeg_info_with(encoders: &[&str], filters: &[KnownVideoFilter]) -> FfmpegInfo {
        FfmpegInfo {
            decoders: ["h264", "hevc", "mpeg2video", "vc1", "vp8", "vp9", "av1"]
                .into_iter()
                .map(String::from)
                .collect(),
            encoders: encoders.iter().map(|s| (*s).to_owned()).collect(),
            video_filters: filters.iter().map(ToString::to_string).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn missing_video_encoder_errors_on_transcode_but_preserves_copy() {
        let info = ffmpeg_info_with(&["aac"], &[]);

        let err = Pipeline::full(&info, multichannel_ac3_input("main.mkv"), stereo_output())
            .err()
            .expect("missing libx264 must fail transcode");
        assert!(
            matches!(err, FFPipelineError::MissingFfmpegDependency(ref msg) if msg.contains("libx264")),
            "{err:?}"
        );

        let mut copy = stereo_output();
        copy.video.copy = Some(crate::output_settings::CopyPolicy::default());
        let mut pipeline = Pipeline::full(&info, multichannel_ac3_input("main.mkv"), copy).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(arg_value(&pipeline.args(), "-vcodec"), Some("copy"));
    }

    #[test]
    fn missing_audio_encoder_errors_on_transcode_but_preserves_copy() {
        let info = ffmpeg_info_with(&["libx264"], &[]);

        let err = Pipeline::full(&info, multichannel_ac3_input("main.mkv"), stereo_output())
            .err()
            .expect("missing aac must fail audio transcode");
        assert!(
            matches!(err, FFPipelineError::MissingFfmpegDependency(ref msg) if msg.contains("aac")),
            "{err:?}"
        );

        let mut copy = stereo_output();
        copy.audio.copy = Some(crate::output_settings::CopyPolicy::default());
        let mut pipeline = Pipeline::full(&info, multichannel_ac3_input("main.mkv"), copy).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(arg_value(&pipeline.args(), "-acodec"), Some("copy"));
    }

    #[test]
    fn software_hdr_tonemap_requires_zscale_and_tonemap() {
        let make_hdr_input = || {
            let mut hdr_input = multichannel_ac3_input("hdr.mkv");
            if let ProbeResultStream::Video(v) = &mut hdr_input.video_input.probe_result.streams[0]
            {
                v.pix_fmt = String::from("yuv420p10le");
                v.color_params.color_transfer = Some(String::from("smpte2084"));
                v.color_params.color_primaries = Some(String::from("bt2020"));
                v.color_params.color_space = Some(String::from("bt2020nc"));
            }
            hdr_input
        };

        let no_tonemap = ffmpeg_info_with(&["libx264", "aac"], &[]);
        let mut sdr = Pipeline::full(
            &no_tonemap,
            multichannel_ac3_input("sdr.mkv"),
            stereo_output(),
        )
        .unwrap();
        sdr.optimize().unwrap();

        let only_tonemap = ffmpeg_info_with(&["libx264", "aac"], &[KnownVideoFilter::Tonemap]);
        let mut hdr = Pipeline::full(&only_tonemap, make_hdr_input(), stereo_output()).unwrap();
        let err = hdr
            .optimize()
            .expect_err("HDR tonemap without zscale must fail");
        assert!(
            matches!(err, FFPipelineError::MissingFfmpegDependency(ref msg) if msg.contains("zscale")),
            "{err:?}"
        );

        let only_zscale = ffmpeg_info_with(&["libx264", "aac"], &[KnownVideoFilter::Zscale]);
        let mut hdr = Pipeline::full(&only_zscale, make_hdr_input(), stereo_output()).unwrap();
        let err = hdr
            .optimize()
            .expect_err("HDR tonemap without tonemap must fail");
        assert!(
            matches!(err, FFPipelineError::MissingFfmpegDependency(ref msg) if msg.contains("tonemap")),
            "{err:?}"
        );

        let both = ffmpeg_info_with(
            &["libx264", "aac"],
            &[KnownVideoFilter::Zscale, KnownVideoFilter::Tonemap],
        );
        let mut hdr = Pipeline::full(&both, make_hdr_input(), stereo_output()).unwrap();
        hdr.optimize().unwrap();
    }

    #[test]
    fn text_subtitle_burn_in_requires_subtitles_filter() {
        let make_input = || {
            let mut input = multichannel_ac3_input("main.mkv");
            input.subtitle_input = Some(ProbedInput {
                input_source: InputSource::Local(LocalInputSource {
                    path: String::from("subs.ass"),
                }),
                probe_result: crate::probe::ProbeResult {
                    path: String::from("subs.ass"),
                    format_name: Some(String::from("ass")),
                    duration: Some(Duration::from_secs(60)),
                    streams: vec![ProbeResultStream::Video(Box::new(ProbeResultVideoStream {
                        stream_index: 0,
                        codec: String::from("ass"),
                        codec_type: CodecType::Subtitle,
                        dv_profile: None,
                        profile: String::new(),
                        height: None,
                        width: None,
                        frame_rate: FrameRate::parse("0/0"),
                        sample_aspect_ratio: None,
                        display_aspect_ratio: None,
                        pix_fmt: String::new(),
                        color_params: Default::default(),
                        field_order: None,
                        rotation: None,
                        closed_captions: None,
                        refs: None,
                    }))],
                },
                in_point: Duration::ZERO,
                out_point: Duration::from_secs(60),
                stream_index: Some(0),
            });
            input
        };
        let make_output = || {
            let mut output = stereo_output();
            output.subtitle_mode = SubtitleMode::Burn;
            output
        };

        let without_subtitles = ffmpeg_info_with(&["libx264", "aac"], &[]);
        let mut pipeline = Pipeline::full(&without_subtitles, make_input(), make_output()).unwrap();
        let err = pipeline
            .optimize()
            .expect_err("text subtitle burn-in without subtitles filter must fail");
        assert!(
            matches!(err, FFPipelineError::MissingFfmpegDependency(ref msg) if msg.contains("subtitles")),
            "{err:?}"
        );

        let with_subtitles = ffmpeg_info_with(&["libx264", "aac"], &[KnownVideoFilter::Subtitles]);
        let mut pipeline = Pipeline::full(&with_subtitles, make_input(), make_output()).unwrap();
        pipeline.optimize().unwrap();
    }

    #[test]
    fn missing_software_decoder_errors_on_transcode_but_preserves_copy() {
        let mut info = ffmpeg_info_with(&["libx264", "aac"], &[]);
        info.decoders.remove("h264");

        let err = Pipeline::full(&info, multichannel_ac3_input("main.mkv"), stereo_output())
            .err()
            .expect("missing h264 decoder must fail transcode");
        assert!(
            matches!(err, FFPipelineError::MissingFfmpegDependency(ref msg) if msg.contains("h264")),
            "{err:?}"
        );

        let mut copy = stereo_output();
        copy.video.copy = Some(crate::output_settings::CopyPolicy::default());
        let mut pipeline = Pipeline::full(&info, multichannel_ac3_input("main.mkv"), copy).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(arg_value(&pipeline.args(), "-vcodec"), Some("copy"));
    }

    #[test]
    fn av1_software_decoder_requires_libdav1d_or_libaom() {
        let av1_input = || {
            let mut input = multichannel_ac3_input("av1.mkv");
            if let ProbeResultStream::Video(v) = &mut input.video_input.probe_result.streams[0] {
                v.codec = String::from("av1");
            }
            input
        };

        let native_only = ffmpeg_info_with(&["libx264", "aac"], &[]);
        assert!(native_only.has_decoder("av1"));
        assert!(!native_only.has_decoder("libdav1d"));
        assert!(!native_only.has_decoder("libaom-av1"));
        let err = Pipeline::full(&native_only, av1_input(), stereo_output())
            .err()
            .expect("native av1 alone must fail software transcode");
        assert!(
            matches!(
                err,
                FFPipelineError::MissingFfmpegDependency(ref msg)
                    if msg.contains("libdav1d") && msg.contains("libaom-av1")
            ),
            "{err:?}"
        );

        let mut copy = stereo_output();
        copy.video.copy = Some(crate::output_settings::CopyPolicy {
            formats: vec![VideoFormat::Av1],
        });
        let mut pipeline = Pipeline::full(&native_only, av1_input(), copy).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(arg_value(&pipeline.args(), "-vcodec"), Some("copy"));

        for sw_decoder in ["libdav1d", "libaom-av1"] {
            let mut info = ffmpeg_info_with(&["libx264", "aac"], &[]);
            info.decoders.remove("av1");
            info.decoders.insert(String::from(sw_decoder));
            let mut pipeline = Pipeline::full(&info, av1_input(), stereo_output()).unwrap();
            pipeline.optimize().unwrap();
            assert_eq!(arg_value(&pipeline.args(), "-vcodec"), Some("libx264"));
        }

        let mut hw_info = native_only;
        hw_info.hwaccels.insert(String::from("qsv"));
        hw_info.capabilities = crate::ffmpeg_info::FfmpegCapabilities::all();
        let mut accel = qsv_with_runtime((2, 17));
        if let HardwareAccel::Qsv(qsv) = &mut accel {
            qsv.capabilities
                .supported_decoders
                .insert(VideoFormat::Av1, vec![8]);
        }
        let mut hw_output = stereo_output();
        hw_output.accel = Some(accel);
        let mut pipeline = Pipeline::full(&hw_info, av1_input(), hw_output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-hwaccel"), Some("qsv"));
        assert_eq!(arg_value(&args, "-vcodec"), Some("libx264"));
    }

    #[test]
    fn missing_hardware_encoder_falls_back_to_software() {
        let mut info = ffmpeg_info_with(&["libx264", "aac"], &[]);
        info.hwaccels.insert(String::from("qsv"));

        let mut output = stereo_output();
        let mut qsv_caps = crate::capabilities::qsv::QsvCapabilities {
            supported_decoders: Default::default(),
            supported_encoders: Default::default(),
            upload_formats: Default::default(),
            convert_pairs: Default::default(),
            vpp_filters: Default::default(),
            rotation_formats: Default::default(),
            composite_pairs: Default::default(),
            runtime_api: Some((2, 17)),
        };
        qsv_caps
            .supported_encoders
            .insert(VideoFormat::H264, vec![8]);
        output.accel = Some(HardwareAccel::Qsv(crate::accel::qsv::Qsv {
            capabilities: qsv_caps.clone(),
        }));

        let mut pipeline =
            Pipeline::full(&info, multichannel_ac3_input("main.mkv"), output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-vcodec"), Some("libx264"));
        assert!(!args.iter().any(|a| a == "-hwaccel"), "{args:?}");
        assert!(!args.iter().any(|a| a == "-init_hw_device"), "{args:?}");
        assert!(!filter_complex(&args).contains("hwdownload"), "{args:?}");

        info.capabilities = crate::ffmpeg_info::FfmpegCapabilities::all();
        qsv_caps
            .supported_decoders
            .insert(VideoFormat::H264, vec![8]);
        let mut hw_decode_output = stereo_output();
        hw_decode_output.accel = Some(HardwareAccel::Qsv(crate::accel::qsv::Qsv {
            capabilities: qsv_caps,
        }));
        let mut pipeline =
            Pipeline::full(&info, multichannel_ac3_input("main.mkv"), hw_decode_output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-vcodec"), Some("libx264"));
        assert_eq!(arg_value(&args, "-hwaccel"), Some("qsv"));
        assert!(filter_complex(&args).contains("hwdownload"), "{args:?}");
    }

    #[test]
    fn pinned_profile_does_not_supply_missing_features() {
        use crate::ffmpeg_info::FfmpegCapabilities;

        let mut pinned_missing_hw_enc =
            FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::all());
        pinned_missing_hw_enc
            .hwaccels
            .insert(crate::ffmpeg_info::KnownHardwareAccel::Amf.to_string());

        let mut pipeline = Pipeline::full(
            &pinned_missing_hw_enc,
            multichannel_ac3_input("main.mkv"),
            OutputSettings {
                accel: Some(amf_encoder_only()),
                ..stereo_output()
            },
        )
        .unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(arg_value(&pipeline.args(), "-vcodec"), Some("libx264"));

        let mut pinned_missing_all_h264 = pinned_missing_hw_enc;
        pinned_missing_all_h264.encoders.remove("libx264");
        let err = match Pipeline::full(
            &pinned_missing_all_h264,
            multichannel_ac3_input("main.mkv"),
            OutputSettings {
                accel: Some(amf_encoder_only()),
                ..stereo_output()
            },
        ) {
            Ok(_) => panic!("missing both h264_amf and libx264 must fail"),
            Err(err) => err,
        };
        assert!(
            matches!(err, FFPipelineError::MissingFfmpegDependency(ref m) if m.contains("libx264")),
            "{err:?}"
        );
    }

    #[test]
    fn embedded_bitmap_subtitle_isolates_on_conservative_build_for_paced_and_unpaced() {
        use crate::ffmpeg_info::FfmpegCapabilities;

        for realtime in [true, false] {
            let mut input = multichannel_ac3_input("main.mkv");
            input.video_input.in_point = Duration::from_millis(5_000);
            input.audio_input.in_point = Duration::from_millis(5_000);
            let mut sub = image_subtitle_input("main.mkv", "hdmv_pgs_subtitle", None);
            sub.probe_result.format_name = Some(String::from("matroska,webm"));
            sub.in_point = Duration::from_millis(5_000);
            input.subtitle_input = Some(sub);

            let mut output = stereo_output();
            output.realtime = realtime;

            let conservative = FfmpegInfo::software_defaults()
                .with_capabilities(FfmpegCapabilities::conservative());
            let mut pipeline = Pipeline::full(&conservative, input, output).unwrap();
            pipeline.optimize().unwrap();
            let args = pipeline.args();
            let by_input = args_by_input(&args);
            assert_eq!(by_input.len(), 2, "realtime={realtime}: {args:?}");
            assert_eq!(by_input[0].0, "main.mkv");
            assert_eq!(by_input[1].0, "main.mkv");
            assert_eq!(
                by_input[0].1.iter().any(|a| a == "-readrate"),
                realtime,
                "realtime={realtime}: {by_input:?}"
            );
            assert!(
                !by_input[1].1.iter().any(|a| a == "-readrate"),
                "subtitle input must not be throttled: {by_input:?}"
            );
            assert!(
                !by_input[0].1.iter().any(|a| a == "-canvas_size:7"),
                "canvas_size must bind to subtitle input: {by_input:?}"
            );
            assert!(
                by_input[1]
                    .1
                    .windows(2)
                    .any(|w| w == ["-canvas_size:7", "1920x1080"]),
                "canvas_size missing on subtitle input: {by_input:?}"
            );
            assert!(
                by_input[1].1.iter().any(|a| a == "-noaccurate_seek"),
                "standalone subtitle seek needs -noaccurate_seek: {by_input:?}"
            );
            assert_eq!(
                input_seeks(&args),
                vec![
                    ("main.mkv".to_owned(), Some("5000ms".to_owned())),
                    ("main.mkv".to_owned(), Some("5000ms".to_owned())),
                ]
            );
            let fc = filter_complex(&args);
            assert!(fc.contains("[1:7]"), "expected [1:7] in {fc}");
        }

        let mut input = multichannel_ac3_input("main.mkv");
        let mut sub = image_subtitle_input("main.mkv", "hdmv_pgs_subtitle", None);
        sub.probe_result.format_name = Some(String::from("matroska,webm"));
        input.subtitle_input = Some(sub);
        let mut output = stereo_output();
        output.realtime = true;

        let pinned = FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::all());
        let mut pipeline = Pipeline::full(&pinned, input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        let by_input = args_by_input(&args);
        assert_eq!(by_input.len(), 1, "{args:?}");
        assert!(
            by_input[0]
                .1
                .windows(2)
                .any(|w| w == ["-canvas_size:7", "1920x1080"]),
            "{by_input:?}"
        );
        assert!(filter_complex(&args).contains("[0:7]"), "{args:?}");
    }

    #[test]
    fn embedded_bitmap_subtitle_stays_shared_for_remote_or_discontinuous_sources() {
        use crate::ffmpeg_info::FfmpegCapabilities;
        use crate::input::{HttpInputOptions, HttpInputSource};

        let conservative =
            FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities::conservative());

        let mut ts_input = multichannel_ac3_input("main.ts");
        let mut ts_sub = image_subtitle_input("main.ts", "hdmv_pgs_subtitle", None);
        ts_sub.probe_result.format_name = Some(String::from("mpegts"));
        ts_input.subtitle_input = Some(ts_sub);
        let mut output = stereo_output();
        output.realtime = true;
        let mut pipeline = Pipeline::full(&conservative, ts_input, output).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(args_by_input(&pipeline.args()).len(), 1);
        assert!(filter_complex(&pipeline.args()).contains("[0:7]"));

        let http_source = InputSource::Http(HttpInputSource {
            uri: String::from("http://example.invalid/main.mkv"),
            options: HttpInputOptions::default(),
        });
        let mut http_input = multichannel_ac3_input("http://example.invalid/main.mkv");
        http_input.video_input.input_source = http_source.clone();
        http_input.audio_input.input_source = http_source.clone();
        let mut http_sub =
            image_subtitle_input("http://example.invalid/main.mkv", "hdmv_pgs_subtitle", None);
        http_sub.input_source = http_source;
        http_sub.probe_result.format_name = Some(String::from("matroska,webm"));
        http_input.subtitle_input = Some(http_sub);
        let mut output = stereo_output();
        output.realtime = true;
        let mut pipeline = Pipeline::full(&conservative, http_input, output).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(args_by_input(&pipeline.args()).len(), 1);
        assert!(filter_complex(&pipeline.args()).contains("[0:7]"));
    }

    #[test]
    fn conservative_fixed_qsv_falls_back_to_software_for_loudnorm_and_distinct_audio() {
        use crate::ffmpeg_info::{
            FfmpegCapabilities, KnownEncoder, KnownHardwareAccel, KnownVideoFilter,
        };

        // isolate the -shortest gate from the Windows D3D11 fixed-pool fallback
        let mut qsv_conservative =
            FfmpegInfo::software_defaults().with_capabilities(FfmpegCapabilities {
                qsv_fixed_pool_d3d11_reliable: true,
                ..FfmpegCapabilities::conservative()
            });
        qsv_conservative
            .hwaccels
            .insert(KnownHardwareAccel::Qsv.to_string());
        qsv_conservative
            .encoders
            .insert(KnownEncoder::H264Qsv.to_string());
        qsv_conservative
            .video_filters
            .insert(KnownVideoFilter::OverlayQsv.to_string());

        let fixed_qsv = || {
            let mut qsv = qsv_with_runtime((1, 35));
            if let HardwareAccel::Qsv(ref mut q) = qsv {
                q.capabilities
                    .supported_encoders
                    .insert(VideoFormat::H264, vec![8]);
            }
            qsv
        };

        let mut input = multichannel_ac3_input("main.mkv");
        input.audio_input.probe_result.format_name = Some(String::from("matroska,webm"));
        let mut output = stereo_output();
        output.audio.transcode.loudness =
            Some(crate::output_settings::AudioLoudnessSettings::default());
        output.accel = Some(fixed_qsv());
        let mut pipeline = Pipeline::full(&qsv_conservative, input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-vcodec"), Some("libx264"));
        assert_eq!(args_by_input(&args).len(), 1, "{args:?}");
        assert_eq!(shortest_video_buf_duration(&args), None, "{args:?}");

        let input = separate_audio_input(
            InputSource::Local(crate::input::LocalInputSource {
                path: String::from("song.flac"),
            }),
            Duration::ZERO,
        );
        let mut output = stereo_output();
        output.accel = Some(fixed_qsv());
        let mut pipeline = Pipeline::full(&qsv_conservative, input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-vcodec"), Some("libx264"));
        assert_eq!(args_by_input(&args).len(), 2, "{args:?}");
        assert_eq!(shortest_video_buf_duration(&args), None, "{args:?}");

        let mut silent_input = multichannel_ac3_input("silent.mkv");
        silent_input
            .audio_input
            .probe_result
            .streams
            .retain(|s| !matches!(s, ProbeResultStream::Audio(_)));
        let mut output = stereo_output();
        output.accel = Some(fixed_qsv());
        let mut pipeline = Pipeline::full(&qsv_conservative, silent_input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-vcodec"), Some("libx264"));
        assert_eq!(args_by_input(&args).len(), 2, "{args:?}");
        assert_eq!(shortest_video_buf_duration(&args), None, "{args:?}");

        let mut input = multichannel_ac3_input("main.mkv");
        input.audio_input.probe_result.format_name = Some(String::from("matroska,webm"));
        let mut output = stereo_output();
        output.accel = Some(fixed_qsv());
        let mut pipeline = Pipeline::full(&qsv_conservative, input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-vcodec"), Some("h264_qsv"));
        assert_eq!(args_by_input(&args).len(), 1, "{args:?}");
        assert_eq!(shortest_video_buf_duration(&args), None, "{args:?}");

        let fully_conservative = qsv_conservative
            .clone()
            .with_capabilities(FfmpegCapabilities::conservative());
        let mut input = multichannel_ac3_input("main.mkv");
        input.audio_input.probe_result.format_name = Some(String::from("matroska,webm"));
        let mut output = stereo_output();
        output.accel = Some(fixed_qsv());
        let mut pipeline = Pipeline::full(&fully_conservative, input, output).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(
            arg_value(&pipeline.args(), "-vcodec"),
            Some(if cfg!(target_os = "windows") {
                "libx264"
            } else {
                "h264_qsv"
            })
        );

        let mut dyn_qsv = qsv_with_runtime((2, 9));
        if let HardwareAccel::Qsv(ref mut q) = dyn_qsv {
            q.capabilities
                .supported_encoders
                .insert(VideoFormat::H264, vec![8]);
        }
        let mut input = multichannel_ac3_input("main.mkv");
        input.audio_input.probe_result.format_name = Some(String::from("matroska,webm"));
        let mut output = stereo_output();
        output.audio.transcode.loudness =
            Some(crate::output_settings::AudioLoudnessSettings::default());
        output.accel = Some(dyn_qsv);
        let mut pipeline = Pipeline::full(&qsv_conservative, input, output).unwrap();
        pipeline.optimize().unwrap();
        let args = pipeline.args();
        assert_eq!(arg_value(&args, "-vcodec"), Some("h264_qsv"));
        assert_eq!(args_by_input(&args).len(), 1, "{args:?}");
        assert_eq!(shortest_video_buf_duration(&args), None, "{args:?}");
    }

    #[test]
    fn conservative_amf_hevc_falls_back_to_libx265_only_when_metadata_bsf_active() {
        let mut conservative = FfmpegInfo::software_defaults();
        conservative
            .hwaccels
            .insert(crate::ffmpeg_info::KnownHardwareAccel::Amf.to_string());
        conservative.encoders.insert(String::from("h264_amf"));
        conservative.encoders.insert(String::from("hevc_amf"));

        let run = |hdr: bool, format: EncodeFormat, bit_depth: u8| {
            let mut input = multichannel_ac3_input("main.mkv");
            if hdr {
                for probe in [
                    &mut input.video_input.probe_result,
                    &mut input.audio_input.probe_result,
                ] {
                    if let crate::probe::ProbeResultStream::Video(video) = &mut probe.streams[0] {
                        video.codec = "hevc".to_owned();
                        video.pix_fmt = "yuv420p10le".to_owned();
                        video.color_params = crate::probe::ProbeResultColorParams {
                            color_range: Some("tv".to_owned()),
                            color_space: Some("bt2020nc".to_owned()),
                            color_transfer: Some("smpte2084".to_owned()),
                            color_primaries: Some("bt2020".to_owned()),
                            has_hdr10_metadata: false,
                        };
                    }
                }
            }
            let mut output = OutputSettings {
                accel: Some(amf_encoder_only()),
                ..stereo_output()
            };
            output.video.transcode.format = format;
            output.video.transcode.bit_depth = bit_depth;
            let mut pipeline = Pipeline::full(&conservative, input, output).unwrap();
            pipeline.optimize().unwrap();
            pipeline.args()
        };

        let sdr_hevc = run(false, EncodeFormat::Hevc, 8);
        assert_eq!(arg_value(&sdr_hevc, "-vcodec"), Some("hevc_amf"));

        let hdr_hevc = run(true, EncodeFormat::Hevc, 8);
        assert_eq!(arg_value(&hdr_hevc, "-vcodec"), Some("libx265"));

        let hdr_hevc_10 = run(true, EncodeFormat::Hevc, 10);
        assert_eq!(arg_value(&hdr_hevc_10, "-vcodec"), Some("libx265"));

        // h264_metadata is unaffected by 0027
        let hdr_h264 = run(true, EncodeFormat::H264, 8);
        assert_eq!(arg_value(&hdr_h264, "-vcodec"), Some("h264_amf"));
    }

    #[test]
    fn conservative_qsv_mpeg2_falls_back_to_software_while_pinned_keeps_qsv() {
        use crate::ffmpeg_info::FfmpegCapabilities;

        let mut qsv_info = FfmpegInfo::software_defaults();
        qsv_info
            .hwaccels
            .insert(crate::ffmpeg_info::KnownHardwareAccel::Qsv.to_string());
        qsv_info.encoders.insert(String::from("h264_qsv"));
        qsv_info.encoders.insert(String::from("hevc_qsv"));
        qsv_info.encoders.insert(String::from("mpeg2_qsv"));
        qsv_info.video_filters.insert(String::from("vpp_qsv"));

        let make_mpeg2_input = || {
            let mut input = multichannel_ac3_input("dvd.mkv");
            for probe in [
                &mut input.video_input.probe_result,
                &mut input.audio_input.probe_result,
            ] {
                if let crate::probe::ProbeResultStream::Video(video) = &mut probe.streams[0] {
                    video.codec = "mpeg2video".to_owned();
                    video.pix_fmt = "yuv420p".to_owned();
                }
            }
            input
        };

        let make_qsv = |mpeg2_decode: bool| {
            let mut capabilities = crate::capabilities::qsv::QsvCapabilities {
                supported_decoders: Default::default(),
                supported_encoders: Default::default(),
                upload_formats: Default::default(),
                convert_pairs: Default::default(),
                vpp_filters: Default::default(),
                rotation_formats: Default::default(),
                composite_pairs: Default::default(),
                runtime_api: Some((2, 17)),
            };
            if mpeg2_decode {
                capabilities
                    .supported_decoders
                    .insert(VideoFormat::Mpeg2Video, vec![8]);
            }
            capabilities
                .supported_encoders
                .insert(VideoFormat::H264, vec![8]);
            capabilities
                .supported_encoders
                .insert(VideoFormat::Hevc, vec![8]);
            capabilities
                .supported_encoders
                .insert(VideoFormat::Mpeg2Video, vec![8]);
            HardwareAccel::Qsv(crate::accel::qsv::Qsv { capabilities })
        };

        let run_case = |info: &FfmpegInfo, mpeg2_decode: bool, format: EncodeFormat, copy: bool| {
            let mut output = stereo_output();
            output.accel = Some(make_qsv(mpeg2_decode));
            output.video.transcode.format = format;
            if copy {
                output.video.copy = Some(crate::output_settings::CopyPolicy {
                    formats: vec![VideoFormat::Mpeg2Video],
                });
            }
            let mut pipeline = Pipeline::full(info, make_mpeg2_input(), output).unwrap();
            pipeline.optimize().unwrap();
            pipeline.args()
        };

        let conservative = qsv_info
            .clone()
            .with_capabilities(FfmpegCapabilities::conservative());
        let pinned = qsv_info.with_capabilities(FfmpegCapabilities::all());

        for (format, expected) in [
            (EncodeFormat::H264, "libx264"),
            (EncodeFormat::Hevc, "libx265"),
            (EncodeFormat::Mpeg2Video, "mpeg2video"),
        ] {
            let args = run_case(&conservative, true, format, false);
            assert_eq!(arg_value(&args, "-vcodec"), Some(expected), "{args:?}");
            assert_eq!(arg_value(&args, "-hwaccel"), None, "{args:?}");
            assert!(
                !args
                    .iter()
                    .any(|a| a.contains("vpp_qsv") || a.contains("hwupload")),
                "{args:?}"
            );
        }

        for (format, expected) in [
            (EncodeFormat::H264, "h264_qsv"),
            (EncodeFormat::Hevc, "hevc_qsv"),
        ] {
            let args = run_case(&pinned, true, format, false);
            assert_eq!(arg_value(&args, "-vcodec"), Some(expected), "{args:?}");
            assert_eq!(arg_value(&args, "-hwaccel"), Some("qsv"), "{args:?}");
        }

        for (format, expected) in [
            (EncodeFormat::H264, "libx264"),
            (EncodeFormat::Hevc, "libx265"),
            (EncodeFormat::Mpeg2Video, "mpeg2video"),
        ] {
            let args = run_case(&pinned, false, format, false);
            assert_eq!(arg_value(&args, "-vcodec"), Some(expected), "{args:?}");
            assert_eq!(arg_value(&args, "-hwaccel"), None, "{args:?}");
            assert!(
                !args
                    .iter()
                    .any(|a| a.contains("vpp_qsv") || a.contains("hwupload")),
                "{args:?}"
            );
        }

        for (info, mpeg2_decode) in [(&pinned, false), (&conservative, true)] {
            let args = run_case(info, mpeg2_decode, EncodeFormat::H264, true);
            assert_eq!(arg_value(&args, "-vcodec"), Some("copy"), "{args:?}");
            assert_eq!(arg_value(&args, "-hwaccel"), None, "{args:?}");
            assert!(
                !args
                    .iter()
                    .any(|a| a.contains("vpp_qsv") || a.contains("hwupload")),
                "{args:?}"
            );
        }
    }

    struct PipelineExpectation {
        hwaccel: Option<&'static str>,
        encoder: &'static str,
        required_filters: &'static [&'static str],
        forbidden_filters: &'static [&'static str],
    }

    fn assert_pipeline_expectation(label: &str, args: &ArgVec, expected: &PipelineExpectation) {
        assert_eq!(
            arg_value(args, "-hwaccel"),
            expected.hwaccel,
            "{label}: unexpected -hwaccel in {args:?}"
        );
        assert_eq!(
            arg_value(args, "-vcodec"),
            Some(expected.encoder),
            "{label}: unexpected -vcodec in {args:?}"
        );
        let filter_graph = args
            .windows(2)
            .filter(|w| w[0] == "-filter_complex" || w[0] == "-vf")
            .map(|w| w[1].as_ref())
            .collect::<Vec<_>>()
            .join(";");
        for required in expected.required_filters {
            assert!(
                filter_graph.contains(required),
                "{label}: expected filter `{required}` in `{filter_graph}` (args={args:?})"
            );
        }
        for forbidden in expected.forbidden_filters {
            assert!(
                !filter_graph.contains(forbidden),
                "{label}: unexpected filter `{forbidden}` in `{filter_graph}` (args={args:?})"
            );
        }
    }

    fn run_optimized(
        ffmpeg_info: &FfmpegInfo,
        input: InputSettings,
        output: OutputSettings,
    ) -> ArgVec {
        let mut pipeline = Pipeline::full(ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        pipeline.args()
    }

    #[test]
    fn explicit_acceleration_expectations_are_independent_of_selection() {
        use std::collections::{HashMap, HashSet};

        use crate::accel::amf::Amf;
        use crate::accel::vaapi::Vaapi;
        use crate::capabilities::amf::{
            AmfCapabilities, AmfDevice, AmfEncoderCapability, AmfSurfaceFormat,
        };
        use crate::capabilities::opencl::OpenCLCapabilities;
        use crate::capabilities::vaapi::{AmdEncodeEngine, VaapiCapabilities};
        use crate::ffmpeg_info::{FfmpegCapabilities, KnownVideoFilter};
        use crate::output_settings::{AudioLoudnessSettings, CopyPolicy};
        use crate::probe::ProbeResultColorParams;
        use libva_sys::{
            VA_ENTRYPOINT_ENC_SLICE, VA_ENTRYPOINT_VLD, VA_FOURCC_NV12, VA_PROFILE_H264_HIGH,
            VA_PROFILE_H264_MAIN, VA_PROFILE_HEVC_MAIN,
        };

        let resize_output = |accel: HardwareAccel, format: EncodeFormat| {
            let mut output = stereo_output();
            output.accel = Some(accel);
            output.video.transcode.format = format;
            output.video.transcode.size = Some(FrameSize {
                width: 1280,
                height: 720,
            });
            output
        };

        let stream_with = |codec: &str, pix_fmt: &str, hdr: bool| {
            let mut input = multichannel_ac3_input("source.mkv");
            for probe in [
                &mut input.video_input.probe_result,
                &mut input.audio_input.probe_result,
            ] {
                if let ProbeResultStream::Video(v) = &mut probe.streams[0] {
                    v.codec = String::from(codec);
                    v.pix_fmt = String::from(pix_fmt);
                    v.width = Some(1920);
                    v.height = Some(1080);
                    if hdr {
                        v.color_params = ProbeResultColorParams {
                            color_range: Some(String::from("tv")),
                            color_space: Some(String::from("bt2020nc")),
                            color_transfer: Some(String::from("smpte2084")),
                            color_primaries: Some(String::from("bt2020")),
                            has_hdr10_metadata: true,
                        };
                    }
                }
            }
            input
        };

        let mut qsv_info = ffmpeg_info_with(
            &["libx264", "libx265", "h264_qsv", "hevc_qsv", "aac"],
            &[KnownVideoFilter::VppQsv, KnownVideoFilter::OverlayQsv],
        );
        qsv_info.hwaccels.insert(String::from("qsv"));

        let modern_qsv = || {
            let mut qsv = qsv_with_runtime((2, 13));
            if let HardwareAccel::Qsv(q) = &mut qsv {
                q.capabilities
                    .supported_decoders
                    .insert(VideoFormat::H264, vec![8]);
                q.capabilities
                    .supported_decoders
                    .insert(VideoFormat::Mpeg2Video, vec![8]);
                q.capabilities
                    .supported_encoders
                    .insert(VideoFormat::H264, vec![8]);
                q.capabilities
                    .upload_formats
                    .insert(crate::capabilities::qsv::QsvFourCC(
                        libvpl_sys::MFX_FOURCC_NV12,
                    ));
            }
            qsv
        };

        let qsv_full = qsv_info
            .clone()
            .with_capabilities(FfmpegCapabilities::all());
        let qsv_conservative = qsv_info
            .clone()
            .with_capabilities(FfmpegCapabilities::conservative());
        let (qsv_decode_only_caps, _) = FfmpegCapabilities::from_names(["qsv_decode_reliable"]);
        let qsv_decode_only = qsv_info.clone().with_capabilities(qsv_decode_only_caps);

        assert_pipeline_expectation(
            "modern QSV H.264 full",
            &run_optimized(
                &qsv_full,
                stream_with("h264", "yuv420p", false),
                resize_output(modern_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: Some("qsv"),
                encoder: "h264_qsv",
                required_filters: &["vpp_qsv="],
                forbidden_filters: &["hwupload"],
            },
        );
        assert_pipeline_expectation(
            "modern QSV H.264 conservative",
            &run_optimized(
                &qsv_conservative,
                stream_with("h264", "yuv420p", false),
                resize_output(modern_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "h264_qsv",
                required_filters: &["hwupload", "vpp_qsv="],
                forbidden_filters: &[],
            },
        );
        assert_pipeline_expectation(
            "modern QSV H.264 partial (qsv_decode_reliable)",
            &run_optimized(
                &qsv_decode_only,
                stream_with("h264", "yuv420p", false),
                resize_output(modern_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: Some("qsv"),
                encoder: "h264_qsv",
                required_filters: &["vpp_qsv="],
                forbidden_filters: &["hwupload"],
            },
        );

        let mut qsv_missing_enc = qsv_full.clone();
        qsv_missing_enc.encoders.remove("h264_qsv");
        assert_pipeline_expectation(
            "modern QSV H.264 missing h264_qsv encoder",
            &run_optimized(
                &qsv_missing_enc,
                stream_with("h264", "yuv420p", false),
                resize_output(modern_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: Some("qsv"),
                encoder: "libx264",
                required_filters: &["hwdownload"],
                forbidden_filters: &[],
            },
        );

        let mut qsv_missing_vpp = qsv_conservative.clone();
        qsv_missing_vpp.video_filters.remove("vpp_qsv");
        assert_pipeline_expectation(
            "modern QSV H.264 missing vpp_qsv",
            &run_optimized(
                &qsv_missing_vpp,
                stream_with("h264", "yuv420p", false),
                resize_output(modern_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "h264_qsv",
                required_filters: &["scale=", "hwupload"],
                forbidden_filters: &["vpp_qsv"],
            },
        );

        assert_pipeline_expectation(
            "conservative QSV MPEG-2 transcode",
            &run_optimized(
                &qsv_conservative,
                stream_with("mpeg2video", "yuv420p", false),
                resize_output(modern_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "libx264",
                required_filters: &["scale="],
                forbidden_filters: &["vpp_qsv", "overlay_qsv", "hwupload"],
            },
        );
        assert_pipeline_expectation(
            "partial QSV MPEG-2 (qsv_decode_reliable)",
            &run_optimized(
                &qsv_decode_only,
                stream_with("mpeg2video", "yuv420p", false),
                resize_output(modern_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: Some("qsv"),
                encoder: "h264_qsv",
                required_filters: &["vpp_qsv="],
                forbidden_filters: &[],
            },
        );
        let mut mpeg2_copy_output = stereo_output();
        mpeg2_copy_output.accel = Some(modern_qsv());
        mpeg2_copy_output.video.copy = Some(CopyPolicy {
            formats: vec![VideoFormat::Mpeg2Video],
        });
        assert_pipeline_expectation(
            "conservative QSV MPEG-2 stream copy",
            &run_optimized(
                &qsv_conservative,
                stream_with("mpeg2video", "yuv420p", false),
                mpeg2_copy_output,
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "copy",
                required_filters: &[],
                forbidden_filters: &["vpp_qsv", "hwupload"],
            },
        );

        let fixed_qsv = || {
            let mut qsv = qsv_with_runtime((1, 35));
            if let HardwareAccel::Qsv(q) = &mut qsv {
                q.capabilities
                    .supported_decoders
                    .insert(VideoFormat::H264, vec![8]);
                q.capabilities
                    .supported_encoders
                    .insert(VideoFormat::H264, vec![8]);
            }
            qsv
        };
        let (fixed_pool_ok_caps, _) = FfmpegCapabilities::from_names([
            "shortest_schedules_separate_inputs",
            "qsv_fixed_pool_d3d11_reliable",
            "qsv_decode_reliable",
        ]);
        let qsv_fixed_ok = qsv_info.clone().with_capabilities(fixed_pool_ok_caps);

        let silent_input = || {
            let mut input = stream_with("h264", "yuv420p", false);
            input
                .audio_input
                .probe_result
                .streams
                .retain(|s| !matches!(s, ProbeResultStream::Audio(_)));
            input
        };
        assert_pipeline_expectation(
            "fixed-pool QSV silence conservative",
            &run_optimized(
                &qsv_conservative,
                silent_input(),
                resize_output(fixed_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "libx264",
                required_filters: &["scale="],
                forbidden_filters: &["vpp_qsv", "hwupload"],
            },
        );
        assert_pipeline_expectation(
            "fixed-pool QSV silence partial (shortest_schedules_separate_inputs)",
            &run_optimized(
                &qsv_fixed_ok,
                silent_input(),
                resize_output(fixed_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: Some("qsv"),
                encoder: "h264_qsv",
                required_filters: &["vpp_qsv="],
                forbidden_filters: &[],
            },
        );

        let sep_audio = || {
            separate_audio_input(
                InputSource::Local(crate::input::LocalInputSource {
                    path: String::from("track.flac"),
                }),
                Duration::ZERO,
            )
        };
        assert_pipeline_expectation(
            "fixed-pool QSV separate audio conservative",
            &run_optimized(
                &qsv_conservative,
                sep_audio(),
                resize_output(fixed_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "libx264",
                required_filters: &["scale="],
                forbidden_filters: &["vpp_qsv", "hwupload"],
            },
        );
        assert_pipeline_expectation(
            "fixed-pool QSV separate audio partial",
            &run_optimized(
                &qsv_fixed_ok,
                sep_audio(),
                resize_output(fixed_qsv(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: Some("qsv"),
                encoder: "h264_qsv",
                required_filters: &["vpp_qsv="],
                forbidden_filters: &[],
            },
        );

        let loudnorm_output = || {
            let mut output = resize_output(fixed_qsv(), EncodeFormat::H264);
            output.audio.transcode.loudness = Some(AudioLoudnessSettings::default());
            output
        };
        assert_pipeline_expectation(
            "fixed-pool QSV loudnorm conservative",
            &run_optimized(
                &qsv_conservative,
                stream_with("h264", "yuv420p", false),
                loudnorm_output(),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "libx264",
                required_filters: &["scale="],
                forbidden_filters: &["vpp_qsv", "hwupload"],
            },
        );
        assert_pipeline_expectation(
            "fixed-pool QSV loudnorm partial",
            &run_optimized(
                &qsv_fixed_ok,
                stream_with("h264", "yuv420p", false),
                loudnorm_output(),
            ),
            &PipelineExpectation {
                hwaccel: Some("qsv"),
                encoder: "h264_qsv",
                required_filters: &["vpp_qsv="],
                forbidden_filters: &[],
            },
        );

        let amf_device = || {
            let vpp: HashSet<AmfSurfaceFormat> = [
                AmfSurfaceFormat(libamf_sys::AMF_SURFACE_NV12),
                AmfSurfaceFormat(libamf_sys::AMF_SURFACE_BGRA),
            ]
            .into();
            HardwareAccel::Amf(Amf {
                capabilities: AmfCapabilities {
                    supported_decoders: HashMap::from([
                        (VideoFormat::H264, vec![8]),
                        (VideoFormat::Hevc, vec![8, 10]),
                    ]),
                    supported_encoders: HashMap::from([
                        (
                            VideoFormat::H264,
                            AmfEncoderCapability {
                                bit_depths: vec![8],
                                b_frames: false,
                                max_profile: Some(100),
                                max_level: Some(52),
                            },
                        ),
                        (
                            VideoFormat::Hevc,
                            AmfEncoderCapability {
                                bit_depths: vec![8, 10],
                                b_frames: false,
                                max_profile: Some(2),
                                max_level: Some(186),
                            },
                        ),
                    ]),
                    vpp_input_formats: vpp.clone(),
                    vpp_output_formats: vpp,
                    runtime_version: Some((1, 4, 37, 0)),
                    device: Some(AmfDevice::Dx11),
                    adapter: None,
                },
            })
        };
        let mut amf_info = ffmpeg_info_with(
            &["libx264", "libx265", "h264_amf", "hevc_amf", "aac"],
            &[
                KnownVideoFilter::VppAmf,
                KnownVideoFilter::OverlayAmf,
                KnownVideoFilter::Zscale,
                KnownVideoFilter::Tonemap,
            ],
        );
        amf_info.hwaccels.insert(String::from("amf"));
        amf_info.decoders.insert(String::from("h264_amf"));
        amf_info.decoders.insert(String::from("hevc_amf"));

        let amf_conservative = amf_info
            .clone()
            .with_capabilities(FfmpegCapabilities::conservative());
        let (amf_decode_only_caps, _) = FfmpegCapabilities::from_names(["amf_decode_reliable"]);
        let amf_decode_only = amf_info.clone().with_capabilities(amf_decode_only_caps);
        let (amf_vpp_only_caps, _) = FfmpegCapabilities::from_names(["amf_vpp_reliable"]);
        let amf_vpp_only = amf_info.clone().with_capabilities(amf_vpp_only_caps);
        let (amf_hevc_meta_caps, _) =
            FfmpegCapabilities::from_names(["amf_hevc_metadata_reliable"]);
        let amf_hevc_meta = amf_info.clone().with_capabilities(amf_hevc_meta_caps);

        assert_pipeline_expectation(
            "conservative AMF H.264",
            &run_optimized(
                &amf_conservative,
                stream_with("h264", "yuv420p", false),
                resize_output(amf_device(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "h264_amf",
                required_filters: &["scale=", "hwupload"],
                forbidden_filters: &["vpp_amf", "pad_amf", "overlay_amf"],
            },
        );
        assert_pipeline_expectation(
            "conservative AMF SDR HEVC (no metadata BSF)",
            &run_optimized(
                &amf_conservative,
                stream_with("hevc", "yuv420p", false),
                resize_output(amf_device(), EncodeFormat::Hevc),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "hevc_amf",
                required_filters: &["scale=", "hwupload"],
                forbidden_filters: &["vpp_amf"],
            },
        );
        assert_pipeline_expectation(
            "conservative AMF HDR HEVC (metadata BSF active -> libx265)",
            &run_optimized(
                &amf_conservative,
                stream_with("hevc", "yuv420p10le", true),
                resize_output(amf_device(), EncodeFormat::Hevc),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "libx265",
                required_filters: &["tonemap="],
                forbidden_filters: &["vpp_amf", "hwupload"],
            },
        );
        assert_pipeline_expectation(
            "partial AMF (amf_decode_reliable only)",
            &run_optimized(
                &amf_decode_only,
                stream_with("h264", "yuv420p", false),
                resize_output(amf_device(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: Some("amf"),
                encoder: "h264_amf",
                required_filters: &["hwdownload", "scale=", "hwupload"],
                forbidden_filters: &["vpp_amf"],
            },
        );
        assert_pipeline_expectation(
            "partial AMF (amf_vpp_reliable only)",
            &run_optimized(
                &amf_vpp_only,
                stream_with("h264", "yuv420p", false),
                resize_output(amf_device(), EncodeFormat::H264),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "h264_amf",
                required_filters: &["hwupload", "vpp_amf="],
                forbidden_filters: &[],
            },
        );
        assert_pipeline_expectation(
            "partial AMF (amf_hevc_metadata_reliable only) HDR HEVC",
            &run_optimized(
                &amf_hevc_meta,
                stream_with("hevc", "yuv420p10le", true),
                resize_output(amf_device(), EncodeFormat::Hevc),
            ),
            &PipelineExpectation {
                hwaccel: None,
                encoder: "hevc_amf",
                required_filters: &["tonemap=", "hwupload"],
                forbidden_filters: &["vpp_amf"],
            },
        );

        let mesa_vaapi = || {
            HardwareAccel::Vaapi(Vaapi {
                device: String::from("/dev/dri/renderD128"),
                driver: None,
                capabilities: VaapiCapabilities {
                    vendor: String::from("Mesa Gallium driver 24.2.0 for AMD Radeon (radeonsi)"),
                    supported: HashSet::from([
                        (VA_PROFILE_H264_HIGH, VA_ENTRYPOINT_VLD),
                        (VA_PROFILE_H264_MAIN, VA_ENTRYPOINT_VLD),
                        (VA_PROFILE_H264_MAIN, VA_ENTRYPOINT_ENC_SLICE),
                        (VA_PROFILE_HEVC_MAIN, VA_ENTRYPOINT_ENC_SLICE),
                    ]),
                    vpp_pixel_formats: HashSet::from([VA_FOURCC_NV12]),
                    can_hdr_to_sdr_tonemap: Default::default(),
                    can_hdr_to_hdr_tonemap: Default::default(),
                    can_overlay: false,
                    rotation_flags: 0,
                    rate_control: Default::default(),
                    amd_encode_engine: Some(AmdEncodeEngine::Vcn),
                    pci_device_id: None,
                },
                opencl_capabilities: OpenCLCapabilities {
                    va_api_sharing_device_count: 0,
                },
                vulkan_capabilities: None,
                prefer_low_power: false,
            })
        };
        let mut vaapi_info = ffmpeg_info_with(
            &["libx264", "libx265", "h264_vaapi", "hevc_vaapi", "aac"],
            &[KnownVideoFilter::ScaleVaapi],
        );
        vaapi_info.hwaccels.insert(String::from("vaapi"));
        let vaapi_conservative = vaapi_info
            .clone()
            .with_capabilities(FfmpegCapabilities::conservative());
        let (vaapi_hevc_caps, _) = FfmpegCapabilities::from_names(["vaapi_hevc_surface_alignment"]);
        let vaapi_hevc_partial = vaapi_info.clone().with_capabilities(vaapi_hevc_caps);

        assert_pipeline_expectation(
            "Mesa radeonsi VAAPI HEVC conservative",
            &run_optimized(
                &vaapi_conservative,
                stream_with("h264", "yuv420p", false),
                resize_output(mesa_vaapi(), EncodeFormat::Hevc),
            ),
            &PipelineExpectation {
                hwaccel: Some("vaapi"),
                encoder: "libx265",
                required_filters: &["scale_vaapi=", "hwdownload"],
                forbidden_filters: &[],
            },
        );
        assert_pipeline_expectation(
            "Mesa radeonsi VAAPI HEVC partial (vaapi_hevc_surface_alignment)",
            &run_optimized(
                &vaapi_hevc_partial,
                stream_with("h264", "yuv420p", false),
                resize_output(mesa_vaapi(), EncodeFormat::Hevc),
            ),
            &PipelineExpectation {
                hwaccel: Some("vaapi"),
                encoder: "hevc_vaapi",
                required_filters: &["scale_vaapi="],
                forbidden_filters: &["hwdownload"],
            },
        );
    }

    #[test]
    fn conservative_frame_metadata_keeps_hw_when_unknown_and_falls_back_on_positive() {
        use crate::accel::vaapi::Vaapi;
        use crate::accel::video_toolbox::VideoToolbox;
        use crate::capabilities::opencl::OpenCLCapabilities;
        use crate::capabilities::vaapi::VaapiCapabilities;
        use crate::capabilities::videotoolbox::VideoToolboxCapabilities;
        use crate::ffmpeg_info::FfmpegCapabilities;
        use libva_sys::{VA_ENTRYPOINT_ENC_SLICE, VA_PROFILE_H264_MAIN};

        let mut vt_info = ffmpeg_info_with(&["libx264", "h264_videotoolbox", "aac"], &[]);
        vt_info.hwaccels.insert(String::from("videotoolbox"));
        let vt = HardwareAccel::VideoToolbox(VideoToolbox::new(VideoToolboxCapabilities {
            supported_decoders: std::collections::HashSet::from([(VideoFormat::H264, 8)]),
            supported_interlaced_decoders: Default::default(),
            supported_encoders: std::collections::HashSet::from([(VideoFormat::H264, 8)]),
        }));

        for (closed_captions, expected_vcodec) in [
            (Some(true), "libx264"),
            (Some(false), "h264_videotoolbox"),
            (None, "h264_videotoolbox"),
        ] {
            let mut input = multichannel_ac3_input("vt.mkv");
            if let ProbeResultStream::Video(v) = &mut input.video_input.probe_result.streams[0] {
                v.closed_captions = closed_captions;
                v.refs = Some(4);
            }
            let mut output = stereo_output();
            output.accel = Some(vt.clone());
            let mut pipeline = Pipeline::full(&vt_info, input, output).unwrap();
            pipeline.optimize().unwrap();
            assert_eq!(
                arg_value(&pipeline.args(), "-vcodec"),
                Some(expected_vcodec),
                "VT closed_captions={closed_captions:?}"
            );
        }

        for (refs, expect_hwaccel) in [
            (Some(16), !cfg!(target_arch = "x86_64")),
            (Some(4), true),
            (None, true),
        ] {
            let mut input = multichannel_ac3_input("vt_refs.mkv");
            if let ProbeResultStream::Video(v) = &mut input.video_input.probe_result.streams[0] {
                v.closed_captions = Some(false);
                v.refs = refs;
            }
            let mut output = stereo_output();
            output.accel = Some(vt.clone());
            let mut pipeline = Pipeline::full(&vt_info, input, output).unwrap();
            pipeline.optimize().unwrap();
            assert_eq!(
                arg_value(&pipeline.args(), "-hwaccel") == Some("videotoolbox"),
                expect_hwaccel,
                "VT refs={refs:?}"
            );
        }

        let mut vaapi_info = ffmpeg_info_with(&["libx264", "h264_vaapi", "aac"], &[]);
        vaapi_info.hwaccels.insert(String::from("vaapi"));
        let vaapi = HardwareAccel::Vaapi(Vaapi {
            device: String::from("/dev/dri/renderD128"),
            driver: None,
            capabilities: VaapiCapabilities {
                vendor: String::from("Intel iHD"),
                supported: std::collections::HashSet::from([(
                    VA_PROFILE_H264_MAIN,
                    VA_ENTRYPOINT_ENC_SLICE,
                )]),
                vpp_pixel_formats: std::collections::HashSet::from([libva_sys::VA_FOURCC_NV12]),
                can_hdr_to_sdr_tonemap: Default::default(),
                can_hdr_to_hdr_tonemap: Default::default(),
                can_overlay: false,
                rotation_flags: 0,
                rate_control: Default::default(),
                amd_encode_engine: None,
                pci_device_id: None,
            },
            opencl_capabilities: OpenCLCapabilities {
                va_api_sharing_device_count: 0,
            },
            vulkan_capabilities: None,
            prefer_low_power: false,
        });
        for codec in ["mpeg2video", "hevc"] {
            for (closed_captions, expected_vcodec) in [
                (Some(true), "libx264"),
                (Some(false), "h264_vaapi"),
                (None, "h264_vaapi"),
            ] {
                let mut input = multichannel_ac3_input("vaapi.mkv");
                if let ProbeResultStream::Video(v) = &mut input.video_input.probe_result.streams[0]
                {
                    v.codec = String::from(codec);
                    v.closed_captions = closed_captions;
                }
                let mut output = stereo_output();
                output.accel = Some(vaapi.clone());
                let mut pipeline = Pipeline::full(&vaapi_info, input, output).unwrap();
                pipeline.optimize().unwrap();
                assert_eq!(
                    arg_value(&pipeline.args(), "-vcodec"),
                    Some(expected_vcodec),
                    "VAAPI codec={codec} closed_captions={closed_captions:?}"
                );
            }
        }

        let mut qsv_info = ffmpeg_info_with(&["libx264", "h264_qsv", "aac"], &[]);
        qsv_info.hwaccels.insert(String::from("qsv"));
        let (partial_caps, _) = FfmpegCapabilities::from_names(["qsv_decode_reliable"]);
        let qsv_partial = qsv_info.clone().with_capabilities(partial_caps);
        let mut qsv = qsv_with_runtime((2, 17));
        if let HardwareAccel::Qsv(q) = &mut qsv {
            q.capabilities
                .supported_decoders
                .insert(VideoFormat::Mpeg2Video, vec![8]);
            q.capabilities
                .supported_encoders
                .insert(VideoFormat::H264, vec![8]);
        }
        for (codec, info) in [("hevc", &qsv_info), ("mpeg2video", &qsv_partial)] {
            for (closed_captions, expected_vcodec) in [
                (Some(true), "libx264"),
                (Some(false), "h264_qsv"),
                (None, "h264_qsv"),
            ] {
                let mut input = multichannel_ac3_input("qsv.mkv");
                if let ProbeResultStream::Video(v) = &mut input.video_input.probe_result.streams[0]
                {
                    v.codec = String::from(codec);
                    v.closed_captions = closed_captions;
                }
                let mut output = stereo_output();
                output.accel = Some(qsv.clone());
                let mut pipeline = Pipeline::full(info, input, output).unwrap();
                pipeline.optimize().unwrap();
                assert_eq!(
                    arg_value(&pipeline.args(), "-vcodec"),
                    Some(expected_vcodec),
                    "QSV codec={codec} closed_captions={closed_captions:?}"
                );
            }
        }
    }
}
