use std::borrow::Cow;
use std::fmt::Formatter;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use enum_dispatch::enum_dispatch;
use ersatztv_core::process;
use serde::{Deserialize, Serialize};
use strum::EnumString;

use crate::ArgVec;
use crate::copy_decision::CopyDecision;
use crate::error::FFPipelineError;
use crate::ffmpeg_info::FfmpegInfo;
use crate::frame_rate::FrameRate;
use crate::frame_size::{is_unspecified_ratio, parse_aspect_ratio, storage_aspect_ratio};
use crate::hw_accel::{HardwareAccel, HwAccel};
use crate::input::LavfiInputSource;
use crate::input::LocalInputSource;
use crate::input::{FfmpegInputArgs, HttpInputSource, InputSettings};
use crate::input::{InputSource, LiveStreamInputSource};
use crate::output_settings::OutputSettings;
use crate::pipeline::{EncodeFormat, predict_copy_decisions, qsv_software_fallback_reason};

static PGS_CODECS: &[&str] = &["hdmv_pgs_subtitle", "pgssub", "pgs"];

static SUBTITLE_IMAGE_CODECS: &[&str] = &[
    "hdmv_pgs_subtitle",
    "dvd_subtitle",
    "dvdsub",
    "vobsub",
    "pgssub",
    "pgs",
];

static STILL_IMAGE_CODECS: &[&str] = &["png", "mjpeg", "bmp", "tiff"];

static DOLBY_VISION_SIDE_DATA: &str = "DOVI configuration record";
static HDR10_SIDE_DATA: &[&str] = &["Mastering display metadata", "Content light level metadata"];
static PQ_TRANSFER: &str = "smpte2084";

const FRAME_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Default)]
pub struct ProbeResultColorParams {
    pub color_range: Option<String>,
    pub color_space: Option<String>,
    pub color_transfer: Option<String>,
    pub color_primaries: Option<String>,
    pub has_hdr10_metadata: bool,
}

impl ProbeResultColorParams {
    pub fn is_hdr(&self) -> bool {
        self.color_transfer
            .as_ref()
            .is_some_and(|ct| ct == "arib-std-b67" || ct == PQ_TRANSFER)
    }

    pub fn is_pq(&self) -> bool {
        self.color_transfer.as_deref() == Some(PQ_TRANSFER)
    }
}

#[derive(Debug, Clone, EnumString, PartialEq, Serialize)]
#[strum(serialize_all = "lowercase")]
pub enum CodecType {
    Audio,
    Video,
    Subtitle,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResultVideoStream {
    pub stream_index: u32,
    pub codec: String,
    pub codec_type: CodecType,
    pub dv_profile: Option<u32>,
    pub profile: String,
    pub height: Option<u32>,
    pub width: Option<u32>,
    pub frame_rate: FrameRate,
    pub sample_aspect_ratio: Option<String>,
    pub display_aspect_ratio: Option<String>,
    pub pix_fmt: String,
    pub color_params: ProbeResultColorParams,
    pub field_order: Option<String>,
    pub rotation: Option<i32>,
    pub closed_captions: Option<bool>,
    pub refs: Option<u32>,
}

impl ProbeResultVideoStream {
    pub fn rotation_degrees(&self) -> i32 {
        self.rotation.unwrap_or(0)
    }

    pub fn is_quarter_turn(&self) -> bool {
        matches!(self.rotation_degrees(), 90 | 270)
    }

    pub fn is_interlaced(&self) -> bool {
        self.field_order
            .as_ref()
            .is_some_and(|fo| ["tt", "bb", "tb", "bt"].contains(&fo.as_str()))
    }

    pub fn is_anamorphic(&self) -> bool {
        let sample_aspect_ratio = self.sample_aspect_ratio.as_deref();

        // square pixels
        if sample_aspect_ratio.map(str::trim) == Some("1:1") {
            return false;
        }

        // any SAR we can read that isn't 1:1 is non-square/anamorphic
        if !is_unspecified_ratio(sample_aspect_ratio) {
            return true;
        }

        // no usable SAR, so DAR is the only clue left
        let display_aspect_ratio = self.display_aspect_ratio.as_deref();
        if is_unspecified_ratio(display_aspect_ratio) {
            return false;
        }

        // shouldn't ever happen; height and width should only be missing for subtitles
        let (Some(width), Some(height)) = (self.width, self.height) else {
            return false;
        };

        match (
            display_aspect_ratio.and_then(parse_aspect_ratio),
            storage_aspect_ratio(width, height),
        ) {
            // DAR that matches W:H is square pixels. compare numerically because ffmpeg reports a
            // reduced ratio (3:2, not 720:480) and media servers sometimes report a rounded decimal
            (Some(dar), Some(sar)) => (dar / sar - 1f64).abs() > 0.01f64,
            _ => false,
        }
    }

    pub fn is_subtitle_image(&self) -> bool {
        self.codec_type == CodecType::Subtitle
            && SUBTITLE_IMAGE_CODECS.contains(&self.codec.as_str())
    }

    pub fn is_pgs_subtitle(&self) -> bool {
        self.codec_type == CodecType::Subtitle && PGS_CODECS.contains(&self.codec.as_str())
    }

    pub fn is_still_image(&self) -> bool {
        self.codec_type == CodecType::Video && STILL_IMAGE_CODECS.contains(&self.codec.as_str())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResultAudioStream {
    pub stream_index: u32,
    pub codec: String,
    pub channels: u32,
}

#[derive(Debug, Clone, Serialize)]
pub enum ProbeResultStream {
    Video(Box<ProbeResultVideoStream>),
    Audio(ProbeResultAudioStream),
}

impl std::fmt::Display for ProbeResultStream {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ProbeResultStream::Audio(a) => {
                write!(
                    f,
                    "{}: audio ({} - {} channels)",
                    a.stream_index, a.codec, a.channels
                )
            }
            ProbeResultStream::Video(v) if let Some(dv_profile) = v.dv_profile => {
                write!(
                    f,
                    "{}: video ({} dv profile {} - {}x{} - {:?})",
                    v.stream_index,
                    v.codec,
                    dv_profile,
                    v.width.unwrap_or(0),
                    v.height.unwrap_or(0),
                    v.frame_rate
                )
            }
            ProbeResultStream::Video(v) => {
                write!(
                    f,
                    "{}: video ({} - {}x{} - {:?})",
                    v.stream_index,
                    v.codec,
                    v.width.unwrap_or(0),
                    v.height.unwrap_or(0),
                    v.frame_rate
                )
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeResult {
    pub path: String,
    pub streams: Vec<ProbeResultStream>,
    pub duration: Option<Duration>,
    pub format_name: Option<String>,
}

impl std::fmt::Display for ProbeResult {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if let Some(duration) = self.duration {
            writeln!(f, "duration: {}s", duration.as_secs_f64())?;
        }

        write!(
            f,
            "{}",
            self.streams
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<String>>()
                .join("\n")
        )
    }
}

impl ProbeResult {
    pub fn is_still_image(&self) -> bool {
        let is_image_container = self
            .format_name
            .as_deref()
            .is_some_and(|f| f == "image2" || f.ends_with("_pipe"));

        self.streams.len() == 1
            && matches!(self.streams.first(), Some(ProbeResultStream::Video(v)) if v.is_still_image())
            && is_image_container
    }
}

#[derive(Deserialize)]
struct ProbeOutputStream {
    index: u32,
    codec_type: String,
    codec_name: Option<String>,
    profile: Option<String>,
    height: Option<u32>,
    width: Option<u32>,
    channels: Option<u32>,
    r_frame_rate: Option<String>,
    sample_aspect_ratio: Option<String>,
    display_aspect_ratio: Option<String>,
    pix_fmt: Option<String>,
    color_range: Option<String>,
    color_space: Option<String>,
    color_transfer: Option<String>,
    color_primaries: Option<String>,
    field_order: Option<String>,
    closed_captions: Option<u8>,
    refs: Option<u32>,
    #[serde(default)]
    side_data_list: Vec<StreamSideData>,
}

#[derive(Deserialize)]
struct StreamSideData {
    side_data_type: String,
    dv_profile: Option<u32>,
    rotation: Option<f64>,
}

/// ffprobe reports the display matrix as a signed angle (e.g. -90); normalize to 0..360
fn normalize_rotation(degrees: f64) -> i32 {
    ((degrees.round() as i32 % 360) + 360) % 360
}

fn rotation_from_side_data(side_data_list: &[StreamSideData]) -> i32 {
    side_data_list
        .iter()
        .find_map(|sd| sd.rotation)
        .map_or(0, normalize_rotation)
}

#[derive(Deserialize)]
struct RotationSideData {
    rotation: Option<f64>,
}

#[derive(Deserialize)]
struct RotationProbeStream {
    #[serde(default)]
    side_data_list: Vec<RotationSideData>,
}

#[derive(Deserialize)]
struct RotationProbeOutput {
    #[serde(default)]
    streams: Vec<RotationProbeStream>,
}

#[derive(Deserialize)]
struct FrameMetadataProbeStream {
    closed_captions: Option<u8>,
    refs: Option<u32>,
}

#[derive(Deserialize)]
struct FrameMetadataProbeOutput {
    #[serde(default)]
    streams: Vec<FrameMetadataProbeStream>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamFrameMetadata {
    pub closed_captions: Option<bool>,
    pub refs: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMetadataProbeOutcome {
    Probed(StreamFrameMetadata),
    /// `-analyze_frames` is unknown (FFmpeg < 8.0).
    Unsupported,
    Failed,
}

fn has_hdr10_side_data(side_data_list: &[StreamSideData]) -> bool {
    side_data_list
        .iter()
        .any(|sd| HDR10_SIDE_DATA.contains(&sd.side_data_type.as_str()))
}

#[derive(Deserialize)]
struct ProbeOutputFrame {
    #[serde(default)]
    side_data_list: Vec<StreamSideData>,
}

#[derive(Deserialize)]
struct FrameProbeOutput {
    #[serde(default)]
    frames: Vec<ProbeOutputFrame>,
}

#[derive(Deserialize)]
struct ProbeOutputFormat {
    duration: Option<String>,
    format_name: Option<String>,
}

#[derive(Deserialize)]
struct ProbeOutput {
    streams: Vec<ProbeOutputStream>,
    format: ProbeOutputFormat,
}

pub struct ProbeDeps<'a> {
    pub ffmpeg_path: &'a Path,
    pub ffprobe_path: &'a Path,
}

#[enum_dispatch]
pub trait Probeable {
    // Temporarily allow this - expanding out to the impl Future syntax
    // seems to break enum_dispatch.
    #[allow(async_fn_in_trait)]
    async fn probe(&self, probe_deps: &ProbeDeps<'_>) -> Result<ProbeResult, FFPipelineError>;
}

impl Probeable for LocalInputSource {
    async fn probe(&self, probe_deps: &ProbeDeps<'_>) -> Result<ProbeResult, FFPipelineError> {
        let expanded_path = self.input_path().ok_or(FFPipelineError::ProbeFailed)?;
        probe_with_args(
            probe_deps.ffprobe_path,
            &expanded_path,
            &self.args_for_input(),
        )
        .await
    }
}

impl Probeable for LavfiInputSource {
    async fn probe(&self, probe_deps: &ProbeDeps<'_>) -> Result<ProbeResult, FFPipelineError> {
        let mut ffmpeg = process::command(probe_deps.ffmpeg_path)
            .args([
                "-f",
                "lavfi",
                "-i",
                self.params.as_str(),
                "-t",
                "1",
                "-f",
                "nut",
                "pipe:1",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|_| FFPipelineError::ProbeFailed)?;

        let ffmpeg_stdout: std::process::Stdio = ffmpeg
            .stdout
            .take()
            .ok_or(FFPipelineError::ProbeFailed)?
            .try_into()
            .map_err(|_| FFPipelineError::ProbeFailed)?;

        let output = process::command(probe_deps.ffprobe_path)
            .args([
                "-hide_banner",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
                "-show_chapters",
                "-i",
                "pipe:0",
            ])
            .stdin(ffmpeg_stdout)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
            .await
            .map_err(|_| FFPipelineError::ProbeFailed)?;

        let _ = ffmpeg.wait().await;

        if !output.status.success() {
            return Err(FFPipelineError::ProbeFailed);
        }

        parse_ffprobe_stdout(
            self.input_path().ok_or(FFPipelineError::ProbeFailed)?,
            output.stdout,
        )
    }
}

impl Probeable for HttpInputSource {
    async fn probe(&self, probe_deps: &ProbeDeps<'_>) -> Result<ProbeResult, FFPipelineError> {
        let path = self.input_path().ok_or(FFPipelineError::ProbeFailed)?;
        probe_with_args(probe_deps.ffprobe_path, &path, &self.args_for_input()).await
    }
}

impl Probeable for LiveStreamInputSource {
    async fn probe(&self, probe_deps: &ProbeDeps<'_>) -> Result<ProbeResult, FFPipelineError> {
        let path = self.input_path().ok_or(FFPipelineError::ProbeFailed)?;
        probe_with_args(probe_deps.ffprobe_path, &path, &self.args_for_input()).await
    }
}

async fn probe_with_args(
    ffprobe_path: &Path,
    path: &str,
    input_args: &ArgVec,
) -> Result<ProbeResult, FFPipelineError> {
    let mut args: ArgVec = args![
        "-hide_banner",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        "-show_chapters",
    ];
    args.extend(input_args.iter().cloned());
    args.extend(args!["-i", path.to_owned()]);

    let output = process::command(ffprobe_path)
        .args(args.iter().map(Cow::as_ref))
        .output()
        .await
        .map_err(|_| FFPipelineError::ProbeFailed)?;

    if !output.status.success() {
        log::warn!(
            "error executing ffprobe: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return Err(FFPipelineError::ProbeFailed);
    }

    let mut result = parse_ffprobe_stdout(path.to_owned(), output.stdout)?;
    probe_hdr10_metadata(ffprobe_path, path, input_args, &mut result).await;
    Ok(result)
}

fn parse_ffprobe_stdout(path: String, stdout: Vec<u8>) -> Result<ProbeResult, FFPipelineError> {
    let raw_output = String::from_utf8(stdout).map_err(|_| FFPipelineError::ProbeFailedToParse)?;

    //println!("{raw_output}");

    let deserialized = serde_json::from_str::<ProbeOutput>(&raw_output);

    match deserialized {
        Err(err) => {
            log::error!("{err}");
            Err(FFPipelineError::ProbeFailedToParse)
        }
        Ok(output) => {
            let streams: Vec<ProbeResultStream> =
                output.streams.iter().flat_map(output_to_result).collect();

            let duration = output
                .format
                .duration
                .and_then(|s| s.parse::<f64>().ok())
                .map(Duration::from_secs_f64);

            Ok(ProbeResult {
                path: path.to_owned(),
                streams,
                duration,
                format_name: output.format.format_name,
            })
        }
    }
}

fn output_to_result(output_stream: &ProbeOutputStream) -> Option<ProbeResultStream> {
    match output_stream.codec_type.to_lowercase().as_str() {
        "audio" => Some(ProbeResultStream::Audio(ProbeResultAudioStream {
            stream_index: output_stream.index,
            codec: output_stream
                .codec_name
                .clone()
                .unwrap_or(String::from("unknown")),
            channels: output_stream.channels?,
        })),
        "video" | "subtitle" => Some(ProbeResultStream::Video(Box::new(ProbeResultVideoStream {
            stream_index: output_stream.index,
            codec: output_stream
                .codec_name
                .clone()
                .map_or(String::from("unknown"), |c| c.to_lowercase()),
            codec_type: CodecType::from_str(output_stream.codec_type.to_lowercase().as_str())
                .unwrap_or(CodecType::Video),
            dv_profile: output_stream
                .side_data_list
                .iter()
                .find(|sd| sd.side_data_type == DOLBY_VISION_SIDE_DATA)
                .and_then(|sd| sd.dv_profile),
            profile: output_stream
                .profile
                .clone()
                .map_or(String::new(), |p| p.to_lowercase()),
            height: output_stream.height,
            width: output_stream.width,
            pix_fmt: output_stream.pix_fmt.clone().unwrap_or_default(),
            color_params: ProbeResultColorParams {
                color_range: output_stream.color_range.clone(),
                color_space: output_stream.color_space.clone(),
                color_transfer: output_stream.color_transfer.clone(),
                color_primaries: output_stream.color_primaries.clone(),
                has_hdr10_metadata: has_hdr10_side_data(&output_stream.side_data_list),
            },
            field_order: output_stream.field_order.clone(),
            rotation: Some(rotation_from_side_data(&output_stream.side_data_list)),
            closed_captions: output_stream.closed_captions.map(|cc| cc != 0),
            refs: output_stream.refs,
            frame_rate: FrameRate::parse(&output_stream.r_frame_rate.clone()?),
            sample_aspect_ratio: output_stream.sample_aspect_ratio.to_owned(),
            display_aspect_ratio: output_stream.display_aspect_ratio.to_owned(),
        }))),
        _ => None,
    }
}

pub async fn probe_rotation(
    probe_deps: &ProbeDeps<'_>,
    source: &LocalInputSource,
    stream_index: u32,
) -> Option<i32> {
    let path = source.input_path()?;
    let mut args: ArgVec = args![
        "-hide_banner",
        "-print_format",
        "json",
        "-select_streams",
        stream_index.to_string(),
        "-show_entries",
        "stream_side_data=rotation",
    ];
    args.extend(source.args_for_input().iter().cloned());
    args.extend(args!["-i", path]);

    let output = tokio::time::timeout(
        FRAME_PROBE_TIMEOUT,
        process::command(probe_deps.ffprobe_path)
            .args(args.iter().map(Cow::as_ref))
            .output(),
    )
    .await;

    let Ok(Ok(output)) = output else {
        log::warn!("ffprobe rotation probe timed out or failed on stream {stream_index}");
        return None;
    };

    if !output.status.success() {
        log::warn!(
            "error executing ffprobe rotation probe: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }

    match serde_json::from_slice::<RotationProbeOutput>(&output.stdout) {
        Ok(probe) => Some(
            probe
                .streams
                .iter()
                .flat_map(|s| s.side_data_list.iter())
                .find_map(|sd| sd.rotation)
                .map_or(0, normalize_rotation),
        ),
        Err(err) => {
            log::warn!("failed to parse ffprobe rotation probe: {err}");
            None
        }
    }
}

async fn probe_hdr10_metadata(
    ffprobe_path: &Path,
    path: &str,
    input_args: &ArgVec,
    result: &mut ProbeResult,
) {
    for stream in result.streams.iter_mut() {
        let ProbeResultStream::Video(video) = stream else {
            continue;
        };

        if video.codec_type != CodecType::Video
            || !video.color_params.is_pq()
            || video.color_params.has_hdr10_metadata
        {
            continue;
        }

        if let Some(has_hdr10_metadata) =
            probe_frame_hdr10_metadata(ffprobe_path, path, input_args, video.stream_index).await
        {
            video.color_params.has_hdr10_metadata = has_hdr10_metadata;
        }
    }
}

pub async fn probe_stream_hdr10_metadata(
    probe_deps: &ProbeDeps<'_>,
    source: &InputSource,
    stream_index: u32,
) -> Option<bool> {
    let path = source.input_path()?;
    probe_frame_hdr10_metadata(
        probe_deps.ffprobe_path,
        &path,
        &source.args_for_input(),
        stream_index,
    )
    .await
}

async fn probe_frame_hdr10_metadata(
    ffprobe_path: &Path,
    path: &str,
    input_args: &ArgVec,
    stream_index: u32,
) -> Option<bool> {
    let mut args: ArgVec = args![
        "-hide_banner",
        "-print_format",
        "json",
        "-select_streams",
        stream_index.to_string(),
        "-read_intervals",
        "%+#1",
        "-show_frames",
        "-show_entries",
        "frame=side_data_list",
    ];
    args.extend(input_args.iter().cloned());
    args.extend(args!["-i", path.to_owned()]);

    let output = tokio::time::timeout(
        FRAME_PROBE_TIMEOUT,
        process::command(ffprobe_path)
            .args(args.iter().map(Cow::as_ref))
            .output(),
    )
    .await;

    let Ok(Ok(output)) = output else {
        log::warn!(
            "ffprobe frame probe for HDR10 metadata timed out or failed on stream {stream_index}"
        );
        return None;
    };

    if !output.status.success() {
        log::warn!(
            "error executing ffprobe frame probe: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        return None;
    }

    match serde_json::from_slice::<FrameProbeOutput>(&output.stdout) {
        Ok(frames) => Some(
            frames
                .frames
                .iter()
                .any(|f| has_hdr10_side_data(&f.side_data_list)),
        ),
        Err(err) => {
            log::warn!("failed to parse ffprobe frame probe: {err}");
            None
        }
    }
}

pub fn needs_frame_metadata_probe(
    ffmpeg_info: &FfmpegInfo,
    input: &InputSettings,
    output: &OutputSettings,
) -> Option<u32> {
    if input.video_input.probe_result.is_still_image() {
        return None;
    }

    let video_stream = input.select_video_stream().ok()?;
    if video_stream.codec_type != CodecType::Video {
        return None;
    }

    let copy = predict_copy_decisions(input, output).ok();
    if copy
        .as_ref()
        .is_some_and(|d| d.video == Some(CopyDecision::Copy))
    {
        return None;
    }

    let accel = output.accel.as_ref()?;
    let target_format = output.video.transcode.format;
    let bit_depth = output.video.transcode.bit_depth;
    let caps = ffmpeg_info.capabilities();

    // must match `Pipeline::full` hardware encoder selection (without frame-metadata fallback)
    let will_hw_encode = accel.can_encode(&target_format, bit_depth)
        && accel
            .codec_for_format(
                ffmpeg_info,
                &target_format,
                bit_depth,
                output.video.transcode.size,
                None,
            )
            .is_some_and(|codec| ffmpeg_info.has_encoder(codec.codec_name));

    let needed = match accel {
        HardwareAccel::VideoToolbox(vt) => {
            let needs_cc = !caps.videotoolbox_caption_sei_reliable
                && will_hw_encode
                && video_stream.closed_captions.is_none();
            let needs_refs = cfg!(target_arch = "x86_64")
                && !caps.videotoolbox_hw_decode_fallback_reliable
                && video_stream.codec == "h264"
                && vt.can_decode_stream(video_stream)
                && video_stream.refs.is_none();
            needs_cc || needs_refs
        }
        HardwareAccel::Vaapi(_) => {
            !caps.skipped_picture_captions_reliable
                && target_format == EncodeFormat::H264
                && will_hw_encode
                && matches!(video_stream.codec.as_str(), "mpeg2video" | "hevc")
                && video_stream.closed_captions.is_none()
        }
        HardwareAccel::Qsv(qsv) => {
            let audio_copy = copy
                .as_ref()
                .is_some_and(|d| d.audio == Some(CopyDecision::Copy));
            let has_loudnorm = output.audio.transcode.loudness.is_some();
            // must match `Pipeline::full` (missing audio becomes lavfi silence, a distinct input)
            let silence = input.audio_input.silence_if_missing();
            let audio_input = silence.as_ref().unwrap_or(&input.audio_input);
            let distinct_audio_input =
                audio_input.probe_result.path != input.video_input.probe_result.path;
            if qsv_software_fallback_reason(
                ffmpeg_info,
                qsv,
                video_stream,
                audio_copy,
                has_loudnorm,
                distinct_audio_input,
            )
            .is_some()
            {
                return None;
            }
            !caps.skipped_picture_captions_reliable
                && target_format == EncodeFormat::H264
                && will_hw_encode
                && matches!(video_stream.codec.as_str(), "mpeg2video" | "hevc")
                && video_stream.closed_captions.is_none()
        }
        _ => false,
    };

    needed.then_some(video_stream.stream_index)
}

fn frame_metadata_read_intervals(in_point: Duration) -> String {
    if in_point.is_zero() {
        String::from("%+#60")
    } else {
        format!("%+#60,{:.3}%+#60", in_point.as_secs_f64())
    }
}

fn is_analyze_frames_unsupported(stderr: &str) -> bool {
    stderr.contains("Unrecognized option 'analyze_frames'")
        || stderr.contains("Option analyze_frames not found")
}

/// Stock ffprobe n9.1 fills `closed_captions` and `refs` only with `-analyze_frames`, so sample
/// a bounded prefix (plus `in_point` when nonzero).
pub async fn probe_stream_frame_metadata(
    probe_deps: &ProbeDeps<'_>,
    source: &InputSource,
    stream_index: u32,
    in_point: Duration,
) -> FrameMetadataProbeOutcome {
    probe_stream_frame_metadata_with_timeout(
        probe_deps,
        source,
        stream_index,
        in_point,
        FRAME_PROBE_TIMEOUT,
    )
    .await
}

async fn probe_stream_frame_metadata_with_timeout(
    probe_deps: &ProbeDeps<'_>,
    source: &InputSource,
    stream_index: u32,
    in_point: Duration,
    timeout: Duration,
) -> FrameMetadataProbeOutcome {
    let Some(path) = source.input_path() else {
        return FrameMetadataProbeOutcome::Failed;
    };
    let mut args: ArgVec = args![
        "-hide_banner",
        "-print_format",
        "json",
        "-select_streams",
        stream_index.to_string(),
        "-analyze_frames",
        "-read_intervals",
        frame_metadata_read_intervals(in_point),
        "-show_entries",
        "stream=closed_captions,refs",
    ];
    args.extend(source.args_for_input().iter().cloned());
    args.extend(args!["-i", path]);

    let output = tokio::time::timeout(
        timeout,
        process::command(probe_deps.ffprobe_path)
            .args(args.iter().map(Cow::as_ref))
            .output(),
    )
    .await;

    let Ok(Ok(output)) = output else {
        log::warn!("ffprobe frame-metadata probe timed out or failed on stream {stream_index}");
        return FrameMetadataProbeOutcome::Failed;
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if is_analyze_frames_unsupported(&stderr) {
            return FrameMetadataProbeOutcome::Unsupported;
        }
        log::warn!(
            "error executing ffprobe frame-metadata probe: {}\n{stderr}",
            output.status,
        );
        return FrameMetadataProbeOutcome::Failed;
    }

    match serde_json::from_slice::<FrameMetadataProbeOutput>(&output.stdout) {
        Ok(probe) => match probe.streams.first() {
            Some(s) => FrameMetadataProbeOutcome::Probed(StreamFrameMetadata {
                closed_captions: s.closed_captions.map(|cc| cc != 0),
                refs: s.refs,
            }),
            None => FrameMetadataProbeOutcome::Probed(StreamFrameMetadata::default()),
        },
        Err(err) => {
            log::warn!("failed to parse ffprobe frame-metadata probe: {err}");
            FrameMetadataProbeOutcome::Failed
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn video_stream(
        width: Option<u32>,
        height: Option<u32>,
        sample_aspect_ratio: Option<&str>,
        display_aspect_ratio: Option<&str>,
    ) -> ProbeResultVideoStream {
        ProbeResultVideoStream {
            stream_index: 0,
            codec: String::from("h264"),
            codec_type: CodecType::Video,
            dv_profile: None,
            profile: String::from("high"),
            height,
            width,
            frame_rate: FrameRate::default(),
            sample_aspect_ratio: sample_aspect_ratio.map(String::from),
            display_aspect_ratio: display_aspect_ratio.map(String::from),
            pix_fmt: String::from("yuv420p"),
            color_params: ProbeResultColorParams::default(),
            field_order: None,
            rotation: Some(0),
            closed_captions: None,
            refs: None,
        }
    }

    #[rstest]
    // a usable SAR always decides on its own
    #[case(720, 480, Some("32:27"), Some("16:9"), true)]
    #[case(720, 480, Some("1:1"), Some("3:2"), false)]
    #[case(1920, 1080, Some("1:1"), Some("16:9"), false)]
    // no usable SAR: fall back to DAR vs the storage aspect ratio
    #[case(720, 480, None, Some("16:9"), true)]
    #[case(720, 480, Some(""), Some("16:9"), true)]
    #[case(720, 480, Some("0:0"), Some("16:9"), true)]
    #[case(720, 480, Some("0:1"), Some("16:9"), true)]
    #[case(720, 480, Some("0:0"), Some("1.777778"), true)]
    // DAR matching the storage aspect ratio means square pixels, reduced or decimal
    #[case(720, 480, Some("0:0"), Some("3:2"), false)]
    #[case(720, 480, Some("0:0"), Some("1.5"), false)]
    #[case(720, 480, Some("0:0"), Some("720:480"), false)]
    #[case(1920, 1080, None, Some("16:9"), false)]
    // nothing usable at all
    #[case(720, 480, None, None, false)]
    #[case(720, 480, Some("0:1"), Some("0:1"), false)]
    #[case(720, 480, Some("0:0"), Some("junk"), false)]
    fn is_anamorphic_cases(
        #[case] width: u32,
        #[case] height: u32,
        #[case] sample_aspect_ratio: Option<&str>,
        #[case] display_aspect_ratio: Option<&str>,
        #[case] expected: bool,
    ) {
        let stream = video_stream(
            Some(width),
            Some(height),
            sample_aspect_ratio,
            display_aspect_ratio,
        );
        assert_eq!(stream.is_anamorphic(), expected);
    }

    #[test]
    fn is_anamorphic_without_size() {
        let stream = video_stream(None, None, Some("0:0"), Some("16:9"));
        assert!(!stream.is_anamorphic());
    }

    #[rstest]
    #[case(0.0, 0)]
    #[case(90.0, 90)]
    #[case(-90.0, 270)]
    #[case(180.0, 180)]
    #[case(-180.0, 180)]
    #[case(270.0, 270)]
    #[case(-270.0, 90)]
    #[case(450.0, 90)]
    #[case(89.9, 90)]
    fn rotation_is_normalized(#[case] degrees: f64, #[case] expected: i32) {
        assert_eq!(normalize_rotation(degrees), expected);
    }

    fn probed_video(stdout: &str) -> ProbeResultVideoStream {
        let result = parse_ffprobe_stdout(String::from("test.mp4"), stdout.as_bytes().to_vec())
            .expect("probe output should parse");
        match result.streams.first() {
            Some(ProbeResultStream::Video(v)) => *v.clone(),
            _ => panic!("no video stream"),
        }
    }

    #[test]
    fn rotation_comes_from_display_matrix_side_data() {
        let stream = probed_video(
            r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,
            "height":1080,"r_frame_rate":"30/1","side_data_list":[{"side_data_type":"Display Matrix",
            "displaymatrix":"","rotation":-90}]}],"format":{}}"#,
        );
        assert_eq!(stream.rotation, Some(270));
        assert!(stream.is_quarter_turn());
    }

    #[test]
    fn rotation_is_zero_without_display_matrix() {
        let stream = probed_video(
            r#"{"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,
            "height":1080,"r_frame_rate":"30/1"}],"format":{}}"#,
        );
        assert_eq!(stream.rotation, Some(0));
        assert!(!stream.is_quarter_turn());
    }

    #[test]
    fn rotation_unknown_when_hint_omits_it() {
        let mut stream = video_stream(Some(1920), Some(1080), Some("1:1"), Some("16:9"));
        stream.rotation = None;
        assert_eq!(stream.rotation_degrees(), 0);
        assert!(!stream.is_quarter_turn());
    }

    #[test]
    fn needs_frame_metadata_probe_only_on_conservative_affected_paths() {
        use crate::accel::qsv::Qsv;
        use crate::accel::video_toolbox::VideoToolbox;
        use crate::capabilities::qsv::QsvCapabilities;
        use crate::capabilities::videotoolbox::VideoToolboxCapabilities;
        use crate::ffmpeg_info::FfmpegCapabilities;
        use crate::frame_size::FrameSize;
        use crate::input::ProbedInput;
        use crate::output_format::OutputFormat;
        use crate::output_settings::{
            AudioOutputSettings, AudioTranscodeSettings, CopyPolicy, ScalingMode, SubtitleMode,
            VideoFilterOptions, VideoOutputSettings, VideoTranscodeSettings,
        };
        use crate::pipeline::{AudioFormat, Hz, Kbps, VideoFormat};

        let mut conservative = FfmpegInfo::software_defaults();
        conservative
            .encoders
            .insert(String::from("h264_videotoolbox"));
        conservative
            .encoders
            .insert(String::from("hevc_videotoolbox"));
        conservative.encoders.insert(String::from("h264_qsv"));
        let pinned = conservative
            .clone()
            .with_capabilities(FfmpegCapabilities::all());

        let vt = HardwareAccel::VideoToolbox(VideoToolbox::new(VideoToolboxCapabilities {
            supported_decoders: std::collections::HashSet::from([(VideoFormat::H264, 8)]),
            supported_interlaced_decoders: Default::default(),
            supported_encoders: std::collections::HashSet::from([(VideoFormat::H264, 8)]),
        }));

        let mut qsv_decoders = std::collections::HashMap::new();
        qsv_decoders.insert(VideoFormat::Mpeg2Video, vec![8]);
        let mut qsv_encoders = std::collections::HashMap::new();
        qsv_encoders.insert(VideoFormat::H264, vec![8]);
        let qsv = HardwareAccel::Qsv(Qsv {
            capabilities: QsvCapabilities {
                supported_decoders: qsv_decoders,
                supported_encoders: qsv_encoders,
                upload_formats: Default::default(),
                convert_pairs: Default::default(),
                vpp_filters: Default::default(),
                rotation_formats: Default::default(),
                composite_pairs: Default::default(),
                runtime_api: Some((2, 17)),
            },
        });

        let make_input = |streams: Vec<ProbeResultVideoStream>, selected: Option<u32>| {
            let mut all_streams: Vec<ProbeResultStream> = streams
                .into_iter()
                .map(|v| ProbeResultStream::Video(Box::new(v)))
                .collect();
            all_streams.push(ProbeResultStream::Audio(ProbeResultAudioStream {
                stream_index: 99,
                codec: String::from("aac"),
                channels: 2,
            }));
            let probe_result = ProbeResult {
                path: String::from("test.mkv"),
                format_name: Some(String::from("matroska")),
                duration: Some(Duration::from_secs(60)),
                streams: all_streams,
            };
            let source = InputSource::Local(LocalInputSource {
                path: String::from("test.mkv"),
            });
            InputSettings {
                start: time::OffsetDateTime::UNIX_EPOCH,
                playout_offset: Duration::ZERO,
                audio_input: ProbedInput {
                    input_source: source.clone(),
                    in_point: Duration::ZERO,
                    out_point: Duration::from_secs(60),
                    probe_result: probe_result.clone(),
                    stream_index: Some(99),
                },
                video_input: ProbedInput {
                    input_source: source,
                    in_point: Duration::ZERO,
                    out_point: Duration::from_secs(60),
                    probe_result,
                    stream_index: selected,
                },
                subtitle_input: None,
                graphics_inputs: Vec::new(),
                channel_number: None,
                video_copy_seek: None,
                video_copy_blockers: Vec::new(),
            }
        };

        let make_output = |accel: Option<HardwareAccel>, format: EncodeFormat| OutputSettings {
            audio: AudioOutputSettings {
                copy: None,
                transcode: AudioTranscodeSettings {
                    format: AudioFormat::Aac,
                    bitrate: Some(Kbps(192)),
                    buffer: Some(Kbps(384)),
                    channels: Some(2),
                    sample_rate: Some(Hz(48_000)),
                    loudness: None,
                },
            },
            video: VideoOutputSettings {
                copy: None,
                transcode: VideoTranscodeSettings {
                    format,
                    size: Some(FrameSize {
                        width: 1920,
                        height: 1080,
                    }),
                    scaling_mode: ScalingMode::ScaleAndPad,
                    bit_depth: 8,
                    bitrate: Some(Kbps(4_000)),
                    buffer: Some(Kbps(8_000)),
                    deinterlace: true,
                    b_frames: false,
                    filter_options: VideoFilterOptions::default(),
                },
            },
            accel,
            format: OutputFormat::Hls {
                playlist: String::from("out.m3u8"),
                segment_template: String::from("seg_%06d.ts"),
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
        };

        let mut h264 = video_stream(Some(1920), Some(1080), Some("1:1"), Some("16:9"));
        let mut mpeg2 = h264.clone();
        mpeg2.codec = String::from("mpeg2video");
        let mut hevc = h264.clone();
        hevc.codec = String::from("hevc");

        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![h264.clone()], Some(0)),
                &make_output(Some(vt.clone()), EncodeFormat::H264)
            ),
            Some(0)
        );
        assert_eq!(
            needs_frame_metadata_probe(
                &pinned,
                &make_input(vec![h264.clone()], Some(0)),
                &make_output(Some(vt.clone()), EncodeFormat::H264)
            ),
            None
        );

        // conservative QSV MPEG-2 is full software
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![mpeg2.clone()], Some(0)),
                &make_output(Some(qsv.clone()), EncodeFormat::H264)
            ),
            None
        );

        let (partial_caps, _) = FfmpegCapabilities::from_names(["qsv_decode_reliable"]);
        let partial_qsv = conservative.clone().with_capabilities(partial_caps);
        assert_eq!(
            needs_frame_metadata_probe(
                &partial_qsv,
                &make_input(vec![mpeg2.clone()], Some(0)),
                &make_output(Some(qsv.clone()), EncodeFormat::H264)
            ),
            Some(0)
        );

        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![hevc.clone()], Some(0)),
                &make_output(Some(qsv.clone()), EncodeFormat::H264)
            ),
            Some(0)
        );
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![hevc.clone()], Some(0)),
                &make_output(Some(qsv.clone()), EncodeFormat::Hevc)
            ),
            None
        );
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![h264.clone()], Some(0)),
                &make_output(Some(qsv.clone()), EncodeFormat::H264)
            ),
            None
        );
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![hevc.clone()], Some(0)),
                &make_output(None, EncodeFormat::H264)
            ),
            None
        );

        let mut copy_out = make_output(Some(qsv.clone()), EncodeFormat::H264);
        copy_out.video.copy = Some(CopyPolicy {
            formats: vec![VideoFormat::Hevc],
        });
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![hevc.clone()], Some(0)),
                &copy_out
            ),
            None
        );

        let mut second_hevc = hevc.clone();
        second_hevc.stream_index = 2;
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![h264.clone(), second_hevc], Some(2)),
                &make_output(Some(qsv), EncodeFormat::H264)
            ),
            Some(2)
        );

        h264.closed_captions = Some(false);
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![h264.clone()], Some(0)),
                &make_output(Some(vt.clone()), EncodeFormat::H264)
            ),
            cfg!(target_arch = "x86_64").then_some(0)
        );

        h264.refs = Some(4);
        assert_eq!(
            needs_frame_metadata_probe(
                &conservative,
                &make_input(vec![h264], Some(0)),
                &make_output(Some(vt), EncodeFormat::H264)
            ),
            None
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_stream_frame_metadata_distinguishes_outcomes_and_handles_in_point() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let write_stub = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        let source = InputSource::Local(LocalInputSource {
            path: String::from("/tmp/video.mkv"),
        });

        let args_log = dir.path().join("args.log");
        let positive = write_stub(
            "ffprobe-pos",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho '{{\"streams\":[{{\"closed_captions\":1,\"refs\":16}}]}}'\n",
                args_log.display()
            ),
        );
        let deps = ProbeDeps {
            ffprobe_path: &positive,
            ffmpeg_path: &positive,
        };
        assert_eq!(
            probe_stream_frame_metadata(&deps, &source, 2, Duration::from_millis(12_500)).await,
            FrameMetadataProbeOutcome::Probed(StreamFrameMetadata {
                closed_captions: Some(true),
                refs: Some(16),
            })
        );
        let logged = std::fs::read_to_string(&args_log).unwrap();
        assert!(logged.contains("%+#60,12.500%+#60"), "{logged}");
        assert!(logged.contains("-select_streams\n2\n"), "{logged}");

        let negative = write_stub(
            "ffprobe-neg",
            "#!/bin/sh\necho '{\"streams\":[{\"closed_captions\":0,\"refs\":4}]}'\n",
        );
        let deps = ProbeDeps {
            ffprobe_path: &negative,
            ffmpeg_path: &negative,
        };
        assert_eq!(
            probe_stream_frame_metadata(&deps, &source, 0, Duration::ZERO).await,
            FrameMetadataProbeOutcome::Probed(StreamFrameMetadata {
                closed_captions: Some(false),
                refs: Some(4),
            })
        );

        let absent = write_stub("ffprobe-absent", "#!/bin/sh\necho '{\"streams\":[{}]}'\n");
        let deps = ProbeDeps {
            ffprobe_path: &absent,
            ffmpeg_path: &absent,
        };
        assert_eq!(
            probe_stream_frame_metadata(&deps, &source, 0, Duration::ZERO).await,
            FrameMetadataProbeOutcome::Probed(StreamFrameMetadata {
                closed_captions: None,
                refs: None,
            })
        );

        let unsupported = write_stub(
            "ffprobe-old",
            "#!/bin/sh\necho \"Unrecognized option 'analyze_frames'.\" >&2\nexit 1\n",
        );
        let deps = ProbeDeps {
            ffprobe_path: &unsupported,
            ffmpeg_path: &unsupported,
        };
        assert_eq!(
            probe_stream_frame_metadata(&deps, &source, 0, Duration::ZERO).await,
            FrameMetadataProbeOutcome::Unsupported
        );

        let media_err = write_stub(
            "ffprobe-err",
            "#!/bin/sh\necho 'Invalid data found when processing input' >&2\nexit 1\n",
        );
        let deps = ProbeDeps {
            ffprobe_path: &media_err,
            ffmpeg_path: &media_err,
        };
        assert_eq!(
            probe_stream_frame_metadata(&deps, &source, 0, Duration::ZERO).await,
            FrameMetadataProbeOutcome::Failed
        );

        let slow = write_stub("ffprobe-slow", "#!/bin/sh\nsleep 2\n");
        let deps = ProbeDeps {
            ffprobe_path: &slow,
            ffmpeg_path: &slow,
        };
        assert_eq!(
            probe_stream_frame_metadata_with_timeout(
                &deps,
                &source,
                0,
                Duration::ZERO,
                Duration::from_millis(50),
            )
            .await,
            FrameMetadataProbeOutcome::Failed
        );
    }
}
