use std::time::Duration;

use enum_dispatch::enum_dispatch;
use simple_expand_tilde::expand_tilde;
use time::OffsetDateTime;

use crate::ArgVec;
use crate::copy_decision::CopyBlocker;
use crate::error::FFPipelineError;
use crate::frame_size::FrameSize;
use crate::keyframe_seek::CopySeek;
use crate::overlay_filter::FramePoint;
use crate::probe::{
    CodecType, ProbeResult, ProbeResultAudioStream, ProbeResultStream, ProbeResultVideoStream,
};

#[derive(Clone)]
pub struct InputSettings {
    pub start: OffsetDateTime,
    /// Elapsed schedule time from the playout item's start to this pipeline.
    /// This intentionally excludes any media source in-point.
    pub playout_offset: Duration,
    pub audio_input: ProbedInput,
    pub video_input: ProbedInput,
    pub subtitle_input: Option<ProbedInput>,
    pub graphics_inputs: Vec<GraphicsInput>,
    pub channel_number: Option<String>,
    /// Only for copied video. The audio must be in the same input, because the seek moves both.
    pub video_copy_seek: Option<CopySeek>,
    /// Blockers that need a dry run, so only the caller can find them
    pub video_copy_blockers: Vec<CopyBlocker>,
}

impl InputSettings {
    /// The pipeline's output duration (`-t`)
    pub fn duration(&self) -> Duration {
        std::cmp::min(
            self.audio_input.out_point - self.audio_input.in_point,
            self.video_input.out_point - self.video_input.in_point,
        )
    }

    pub fn select_video_stream(&self) -> Result<&ProbeResultVideoStream, FFPipelineError> {
        let mut all_video_streams: Vec<&Box<ProbeResultVideoStream>> = self
            .video_input
            .probe_result
            .streams
            .iter()
            .filter_map(|s| match s {
                ProbeResultStream::Video(video_stream)
                    if video_stream.codec_type == CodecType::Video =>
                {
                    Some(video_stream)
                }
                _ => None,
            })
            .collect();

        if let Some(video_index) = self.video_input.stream_index {
            let matched_stream = all_video_streams
                .iter()
                .find(|v| v.stream_index == video_index);

            match matched_stream {
                Some(video_stream) => {
                    return Ok(video_stream);
                }
                None => {
                    log::warn!(
                        "unable to locate requested video stream with index {}",
                        video_index
                    );
                }
            }
        }

        match all_video_streams.len() {
            0 => Err(FFPipelineError::VideoInputIsRequired),
            1 => Ok(all_video_streams[0]),
            _ => {
                log::warn!(
                    "content contains more than one video stream; selecting stream with lowest index"
                );
                all_video_streams.sort_by_key(|v| v.stream_index);
                Ok(all_video_streams[0])
            }
        }
    }

    pub fn select_audio_stream(&self) -> Result<&ProbeResultAudioStream, FFPipelineError> {
        self.audio_input.select_audio_stream()
    }

    pub fn select_subtitle_stream(&self) -> Option<&ProbeResultVideoStream> {
        let all_subtitle_streams: Vec<&Box<ProbeResultVideoStream>> =
            match self.subtitle_input.as_ref() {
                Some(input) => input
                    .probe_result
                    .streams
                    .iter()
                    .filter_map(|s| match s {
                        ProbeResultStream::Video(video_stream)
                            if video_stream.codec_type == CodecType::Subtitle =>
                        {
                            Some(video_stream)
                        }
                        _ => None,
                    })
                    .collect(),
                None => Vec::new(),
            };

        if let Some(subtitle_index) = self.subtitle_input.as_ref().and_then(|i| i.stream_index) {
            let matched_stream = all_subtitle_streams
                .iter()
                .find(|a| a.stream_index == subtitle_index);

            match matched_stream {
                Some(subtitle_stream) => return Some(subtitle_stream),
                None => {
                    log::warn!(
                        "unable to locate requested subtitle stream with index {}",
                        subtitle_index
                    );
                }
            }
        }

        // at this point, select a subtitle if the input is *only* a subtitle
        if all_subtitle_streams.len() == 1
            && self
                .subtitle_input
                .as_ref()
                .map(|i| i.probe_result.streams.len() == 1)
                .unwrap_or(false)
        {
            Some(all_subtitle_streams[0])
        } else {
            None
        }
    }

    pub fn select_graphics_stream<'a>(
        &self,
        input: &'a GraphicsInput,
    ) -> Option<&'a ProbeResultVideoStream> {
        let mut all_graphics_streams: Vec<&Box<ProbeResultVideoStream>> = input
            .probe_result
            .streams
            .iter()
            .filter_map(|s| match s {
                ProbeResultStream::Video(video_stream)
                    if video_stream.codec_type == CodecType::Video =>
                {
                    Some(video_stream)
                }
                _ => None,
            })
            .collect();

        if let Some(graphics_index) = input.stream_index {
            let matched_stream = all_graphics_streams
                .iter()
                .find(|a| a.stream_index == graphics_index);

            match matched_stream {
                Some(graphics_stream) => return Some(graphics_stream),
                None => {
                    log::warn!(
                        "unable to locate requested graphics layer {} stream with index {}",
                        input.layer_index,
                        graphics_index
                    );
                }
            }
        }

        match all_graphics_streams.len() {
            0 => None,
            1 => Some(all_graphics_streams[0]),
            _ => {
                log::warn!(
                    "graphics layer {} contains more than one video stream; selecting stream with lowest index",
                    input.layer_index
                );
                all_graphics_streams.sort_by_key(|v| v.stream_index);
                Some(all_graphics_streams[0])
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct HttpInputOptions {
    pub headers: Vec<String>,
    pub user_agent: Option<String>,
    pub timeout_us: Option<u64>,
    pub reconnect: bool,
    pub reconnect_delay_max: Option<u32>,
    pub keep_alive: Option<bool>,
}

#[derive(Clone, Debug, Default)]
pub struct LiveStreamInputOptions {
    pub timeout_us: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveStreamProtocol {
    Rtsp,
    Rtmp,
}

#[derive(Debug, Clone)]
pub struct LocalInputSource {
    pub path: String,
}

impl LocalInputSource {
    pub fn expand_path(&self) -> Option<String> {
        let expanded_path_buf = expand_tilde(self.path.as_str()); //.ok_or(ChannelError::PlayoutJsonInvalidLocalSource)?;
        expanded_path_buf
            .map(|p| p.into_os_string())
            .and_then(|p| p.into_string().ok())
    }
}

#[derive(Debug, Clone)]
pub struct LavfiInputSource {
    pub params: String,
}

#[derive(Debug, Clone)]
pub struct HttpInputSource {
    pub uri: String,
    pub options: HttpInputOptions,
}

impl HttpInputSource {
    fn base_args(&self) -> ArgVec {
        let mut args: ArgVec = Vec::new();

        if self.options.reconnect {
            args.extend(args![
                "-reconnect",
                "1",
                "-reconnect_on_network_error",
                "1",
                "-reconnect_streamed",
                "1",
            ]);
            if let Some(max_delay) = self.options.reconnect_delay_max {
                args.extend(args!["-reconnect_delay_max", max_delay.to_string()]);
            }
        }

        if self.options.keep_alive.is_some_and(|ka| ka) {
            args.extend(args!["-multiple_requests", "1"])
        }

        if let Some(timeout) = self.options.timeout_us {
            args.extend(args!["-timeout", timeout.to_string()]);
        }

        if let Some(ua) = &self.options.user_agent {
            args.extend(args!["-user_agent", ua.clone()]);
        }

        args.extend(args![
            "-protocol_whitelist",
            "file,http,https,tcp,tls,crypto",
        ]);

        args
    }
}

#[derive(Debug, Clone)]
pub struct LiveStreamInputSource {
    pub uri: String,
    pub protocol: LiveStreamProtocol,
    pub options: LiveStreamInputOptions,
}

#[derive(Debug, Clone)]
#[enum_dispatch(Probeable)]
#[enum_dispatch(FfmpegInputArgs)]
pub enum InputSource {
    Local(LocalInputSource),
    Lavfi(LavfiInputSource),
    Http(HttpInputSource),
    LiveStream(LiveStreamInputSource),
}

pub struct FfmpegInputRequestContext {
    pub channel_number: Option<String>,
    pub playout_offset: Duration,
    pub duration: Duration,
    pub frame_rate: String,
}

#[enum_dispatch]
pub trait FfmpegInputArgs {
    fn args_for_input(&self) -> ArgVec;
    fn args_for_input_with_context(&self, context: &FfmpegInputRequestContext) -> ArgVec;
    fn input_path(&self) -> Option<String>;
}

impl FfmpegInputArgs for LocalInputSource {
    fn args_for_input(&self) -> ArgVec {
        vec![]
    }
    fn args_for_input_with_context(&self, _context: &FfmpegInputRequestContext) -> ArgVec {
        self.args_for_input()
    }
    fn input_path(&self) -> Option<String> {
        self.expand_path()
    }
}

impl FfmpegInputArgs for LavfiInputSource {
    fn args_for_input(&self) -> ArgVec {
        args!["-f", "lavfi"]
    }
    fn args_for_input_with_context(&self, _context: &FfmpegInputRequestContext) -> ArgVec {
        self.args_for_input()
    }
    fn input_path(&self) -> Option<String> {
        Some(self.params.clone())
    }
}
impl FfmpegInputArgs for HttpInputSource {
    fn args_for_input(&self) -> ArgVec {
        let mut args: ArgVec = self.base_args();

        if !self.options.headers.is_empty() {
            // FFmpeg expects headers separated by \r\n, with trailing \r\n
            let combined: String = self
                .options
                .headers
                .iter()
                .map(|h| format!("{}\r\n", h))
                .collect();
            args.extend(args!["-headers", combined]);
        }

        args
    }

    fn args_for_input_with_context(&self, context: &FfmpegInputRequestContext) -> ArgVec {
        let mut args: ArgVec = self.base_args();

        let mut merged_headers: Vec<String> = self.options.headers.clone();

        if let Some(channel_number) = context.channel_number.as_deref() {
            merged_headers.push(format!("x-etv-channel:{}", channel_number))
        }

        merged_headers.push(format!(
            "x-etv-offset-ms:{}",
            context.playout_offset.as_millis()
        ));

        merged_headers.push(format!(
            "x-etv-duration-ms:{}",
            context.duration.as_millis()
        ));

        merged_headers.push(format!("x-etv-frame-rate:{}", context.frame_rate));

        if !merged_headers.is_empty() {
            // FFmpeg expects headers separated by \r\n, with trailing \r\n
            let combined: String = merged_headers
                .iter()
                .map(|h| format!("{}\r\n", h))
                .collect();
            args.extend(args!["-headers", combined]);
        }

        args
    }

    fn input_path(&self) -> Option<String> {
        Some(self.uri.clone())
    }
}

impl FfmpegInputArgs for LiveStreamInputSource {
    fn args_for_input(&self) -> ArgVec {
        let mut args: ArgVec = Vec::new();

        // rtmp's -timeout is a listen timeout in seconds that implies -rtmp_listen 1
        let (timeout_option, whitelist) = match self.protocol {
            LiveStreamProtocol::Rtsp => ("-timeout", "file,rtp,rtsp,udp,tcp,tls,crypto"),
            LiveStreamProtocol::Rtmp => ("-rw_timeout", "file,rtmp,rtmps,tcp,tls,crypto"),
        };

        if let Some(timeout) = self.options.timeout_us {
            args.extend(args![timeout_option, timeout.to_string()]);
        }

        args.extend(args!["-protocol_whitelist", whitelist]);

        args
    }

    fn args_for_input_with_context(&self, _context: &FfmpegInputRequestContext) -> ArgVec {
        self.args_for_input()
    }

    fn input_path(&self) -> Option<String> {
        Some(self.uri.clone())
    }
}

#[derive(Clone)]
pub struct ProbedInput {
    pub input_source: InputSource,
    pub probe_result: ProbeResult,
    pub in_point: Duration,
    pub out_point: Duration,
    pub stream_index: Option<u32>,
}

impl ProbedInput {
    pub fn select_audio_stream(&self) -> Result<&ProbeResultAudioStream, FFPipelineError> {
        let mut all_audio_streams: Vec<&ProbeResultAudioStream> = self
            .probe_result
            .streams
            .iter()
            .filter_map(|s| match s {
                ProbeResultStream::Audio(audio_stream) => Some(audio_stream),
                _ => None,
            })
            .collect();

        if let Some(audio_index) = self.stream_index {
            let matched_stream = all_audio_streams
                .iter()
                .find(|a| a.stream_index == audio_index);

            match matched_stream {
                Some(audio_stream) => {
                    return Ok(audio_stream);
                }
                None => {
                    log::warn!(
                        "unable to locate requested audio stream with index {}",
                        audio_index
                    );
                }
            }
        }

        match all_audio_streams.len() {
            0 => Err(FFPipelineError::AudioInputIsRequired),
            1 => Ok(all_audio_streams[0]),
            _ => {
                log::warn!(
                    "content contains more than one audio stream; selecting stream with greatest number of channels"
                );
                all_audio_streams.sort_by_key(|a| std::cmp::Reverse(a.channels));
                Ok(all_audio_streams[0])
            }
        }
    }

    /// lavfi can't seek, so the in and out points only set the duration.
    pub fn silence_if_missing(&self) -> Option<ProbedInput> {
        if self
            .probe_result
            .streams
            .iter()
            .any(|s| matches!(s, ProbeResultStream::Audio(_)))
        {
            return None;
        }

        let params = String::from("anullsrc=channel_layout=stereo:sample_rate=48000");
        Some(ProbedInput {
            input_source: InputSource::Lavfi(LavfiInputSource {
                params: params.clone(),
            }),
            probe_result: ProbeResult {
                path: params,
                streams: vec![ProbeResultStream::Audio(ProbeResultAudioStream {
                    stream_index: 0,
                    codec: String::from("pcm_s16le"),
                    channels: 2,
                })],
                duration: None,
                format_name: Some(String::from("lavfi")),
            },
            in_point: self.in_point,
            out_point: self.out_point,
            stream_index: None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct GraphicsInput {
    pub layer_index: usize,
    pub input_source: InputSource,
    pub probe_result: ProbeResult,
    pub stream_index: Option<u32>,
    pub kind: GraphicsKind,
    pub in_point: Duration,
}

#[derive(Debug, Clone)]
pub enum GraphicsKind {
    Media(MediaGraphicsOptions),
    Canvas(CanvasLayout),
}

impl GraphicsKind {
    pub fn is_canvas(&self) -> bool {
        matches!(self, Self::Canvas(_))
    }
}

#[derive(Debug, Clone)]
pub enum CanvasLayout {
    FullFrame,
    Region { origin: FramePoint },
}

#[derive(Debug, Clone)]
pub struct MediaGraphicsOptions {
    pub location: GraphicsLocation,
    pub width_percent: Option<f32>,
    pub within_source_content: Option<bool>,
    pub horizontal_margin_percent: Option<f32>,
    pub vertical_margin_percent: Option<f32>,
    pub opacity_percent: Option<f32>,
    pub timing: Option<GraphicsTiming>,
}

#[derive(Debug, Clone)]
pub enum GraphicsTiming {
    Periodic(PeriodicTiming),
}

#[derive(Debug, Clone)]
pub struct PeriodicTiming {
    pub clock: PeriodicClock,
    pub frequency_ms: u64,
    pub phase_offset_ms: Option<u64>,
    pub disable_after_ms: Option<u64>,
    pub fade_ms: Option<u64>,
    pub hold_ms: u64,
}

#[derive(Debug, Clone)]
pub enum PeriodicClock {
    Wall,
    Content,
}

pub type WatermarkInput = GraphicsInput;
pub type WatermarkTiming = GraphicsTiming;

impl MediaGraphicsOptions {
    pub(crate) fn scaled_size(
        &self,
        graphics_size: FrameSize,
        video_size: Option<FrameSize>,
    ) -> FrameSize {
        if let Some(output_size) = video_size
            && let Some(width_percent) = self.width_percent
        {
            let mut scaled_width =
                f32::round((width_percent / 100f32) * output_size.width as f32) as u32;
            let aspect_ratio = graphics_size.height as f32 / graphics_size.width as f32;
            let mut scaled_height = f32::round(scaled_width as f32 * aspect_ratio) as u32;
            if scaled_width % 2 == 1 {
                scaled_width += 1;
            }
            if scaled_height % 2 == 1 {
                scaled_height += 1;
            }
            FrameSize {
                width: scaled_width,
                height: scaled_height,
            }
        } else {
            graphics_size
        }
    }

    pub(crate) fn frame_location(
        &self,
        source_content_size: &FrameSize,
        scaled_size: &FrameSize,
        video_size: &FrameSize,
    ) -> FramePoint {
        let (h_ref, v_ref, h_pad_offset, v_pad_offset) =
            if self.within_source_content.unwrap_or(false) {
                let h_pad = video_size.width.saturating_sub(source_content_size.width);
                let v_pad = video_size.height.saturating_sub(source_content_size.height);
                (
                    source_content_size.width,
                    source_content_size.height,
                    h_pad / 2,
                    v_pad / 2,
                )
            } else {
                (video_size.width, video_size.height, 0, 0)
            };

        let h_pct_margin =
            f32::round(self.horizontal_margin_percent.unwrap_or(0f32) / 100f32 * h_ref as f32)
                as u32;
        let v_pct_margin =
            f32::round(self.vertical_margin_percent.unwrap_or(0f32) / 100f32 * v_ref as f32) as u32;

        let center_x = video_size.width.saturating_sub(scaled_size.width) / 2;
        let center_y = video_size.height.saturating_sub(scaled_size.height) / 2;
        let right_anchor = video_size.width.saturating_sub(scaled_size.width);
        let bottom_anchor = video_size.height.saturating_sub(scaled_size.height);

        match self.location {
            GraphicsLocation::TopLeft => FramePoint {
                x: h_pct_margin + h_pad_offset,
                y: v_pct_margin + v_pad_offset,
            },
            GraphicsLocation::TopCenter => FramePoint {
                x: center_x + h_pct_margin,
                y: v_pct_margin + v_pad_offset,
            },
            GraphicsLocation::TopRight => FramePoint {
                x: right_anchor.saturating_sub(h_pct_margin + h_pad_offset),
                y: v_pct_margin + v_pad_offset,
            },
            GraphicsLocation::CenterLeft => FramePoint {
                x: h_pct_margin + h_pad_offset,
                y: center_y + v_pct_margin,
            },
            GraphicsLocation::Center => FramePoint {
                x: center_x + h_pct_margin,
                y: center_y + v_pct_margin,
            },
            GraphicsLocation::CenterRight => FramePoint {
                x: right_anchor.saturating_sub(h_pct_margin + h_pad_offset),
                y: center_y + v_pct_margin,
            },
            GraphicsLocation::BottomLeft => FramePoint {
                x: h_pct_margin + h_pad_offset,
                y: bottom_anchor.saturating_sub(v_pct_margin + v_pad_offset),
            },
            GraphicsLocation::BottomCenter => FramePoint {
                x: center_x + h_pct_margin,
                y: bottom_anchor.saturating_sub(v_pct_margin + v_pad_offset),
            },
            GraphicsLocation::BottomRight => FramePoint {
                x: right_anchor.saturating_sub(h_pct_margin + h_pad_offset),
                y: bottom_anchor.saturating_sub(v_pct_margin + v_pad_offset),
            },
        }
    }
}

#[derive(Debug, Clone)]
pub enum GraphicsLocation {
    TopLeft,
    TopCenter,
    TopRight,
    CenterLeft,
    Center,
    CenterRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

pub type WatermarkLocation = GraphicsLocation;
