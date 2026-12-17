use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::fmt::Formatter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ersatztv_channel::config::{ChannelConfig, NormalizationConfig, StreamMode};
use ersatztv_channel::dynamic;
use ersatztv_channel::error::{ChannelError, IoContext};
use ersatztv_core::{
    FFMPEG_PLAYLIST_FILE_NAME, PLAYLIST_FILE_NAME, READY_FILE_NAME, SEGMENT_FILE_TEMPLATE,
    SUBTITLE_PLAYLIST_FILE_NAME, empty_folder,
};
use ersatztv_playout::playout::{
    AudioHint, GraphicsLayer, GraphicsLayerKind, PeriodicClock, PlayoutItem, PlayoutItemSource,
    PlayoutItemTracks, ProbeHint, SubtitleHint, TrackSelection, VideoHint, WatermarkLocation,
    WatermarkTiming,
};
use ersatztv_playout::template::expand_template;
use ffpipeline::copy_decision::{CopyBlocker, CopyDecision};
use ffpipeline::error::FFPipelineError;
use ffpipeline::ffmpeg_info::FfmpegInfo;
use ffpipeline::frame_rate::FrameRate;
use ffpipeline::frame_size::FrameSize;
use ffpipeline::input::{
    FfmpegInputArgs, GraphicsInput, HttpInputOptions, HttpInputSource, InputSettings, InputSource,
    LavfiInputSource, LiveStreamInputOptions, LiveStreamInputSource, LiveStreamProtocol,
    LocalInputSource, ProbedInput,
};
use ffpipeline::keyframe_seek::{
    CopySeekRequest, InputStart, Keyframe, KeyframeLocator, plan_copy_seek,
};
use ffpipeline::output_settings::{
    AudioOutputSettings, AudioTranscodeSettings, CopyPolicy, OutputSettings, SubtitleMode,
    VideoOutputSettings, VideoTranscodeSettings,
};
use ffpipeline::pipeline::{Hz, Kbps, PtsOffset, SEGMENT_SECONDS};
use ffpipeline::probe::{
    CodecType, ProbeResult, ProbeResultAudioStream, ProbeResultColorParams, ProbeResultStream,
    ProbeResultVideoStream, Probeable,
};
use ffpipeline::still_image_cache::StillImageCache;
use ffpipeline::web_vtt::Cue;
use ffpipeline::{pipeline, probe};
use futures_util::future::try_join_all;
use time::OffsetDateTime;
use tokio::io::AsyncBufReadExt;
use tokio::sync::Mutex;
use tracing::Instrument;

use crate::dossier::DossierBuilder;
use crate::fallback::{FallbackReason, error_card_subtitle};
use crate::local_proxy::{LocalProxyServer, ScriptCommand};
use crate::playlist_manager::{
    PlaylistManager, PlaylistManagerOutputFiles, SHORTFALL_TOLERANCE, SubtitleSource,
};
use crate::playout_loader::PlayoutLoader;
use crate::pts_scanner::PtsScanner;

const STDERR_RING_LINES: usize = 2_000;
const STALL_THRESHOLD: Duration = Duration::from_secs(60);
const PLAYLIST_UPDATE_INTERVAL: Duration = Duration::from_secs(2);
const PLAYLIST_UPDATE_INTERVAL_STARTUP: Duration = Duration::from_millis(200);
const INPUT_START_CACHE_LIMIT: usize = 4_096;
const WORK_AHEAD_LIMIT: Duration = Duration::from_secs(SEGMENT_SECONDS as u64 * 11);

#[derive(Copy, Clone, Debug, PartialEq)]
enum ChannelSessionState {
    SeekAndWorkAhead,
    ZeroAndWorkAhead,
    SeekAndRealtime,
    ZeroAndRealtime,
}

impl std::fmt::Display for ChannelSessionState {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ChannelSessionState::SeekAndWorkAhead => write!(f, "SeekAndWorkAhead"),
            ChannelSessionState::ZeroAndWorkAhead => write!(f, "ZeroAndWorkAhead"),
            ChannelSessionState::SeekAndRealtime => write!(f, "SeekAndRealtime"),
            ChannelSessionState::ZeroAndRealtime => write!(f, "ZeroAndRealtime"),
        }
    }
}

struct TimingResult {
    in_point: Duration,
    out_point: Duration,
    finish: OffsetDateTime,
    is_complete: bool,
}

enum FfmpegExit {
    Exited(std::io::Result<std::process::ExitStatus>),
    IdleTimeout,
    Stalled,
}

/// The next chunk starts here. A new search from the schedule position could skip a GOP,
/// because the item was shifted back.
struct CopyResume {
    item_id: String,
    at: OffsetDateTime,
    keyframe: Keyframe,
}

#[derive(Default)]
struct FrameMetadataProbeState {
    unsupported: bool,
}

impl FrameMetadataProbeState {
    async fn fill_missing(
        &mut self,
        probe_deps: &probe::ProbeDeps<'_>,
        ffmpeg_info: &FfmpegInfo,
        video_source: &PlayoutItemSource,
        input_settings: &mut InputSettings,
        output_settings: &OutputSettings,
    ) {
        if self.unsupported || !supports_supplemental_frame_metadata_probe(video_source) {
            return;
        }

        let Some(stream_index) =
            probe::needs_frame_metadata_probe(ffmpeg_info, input_settings, output_settings)
        else {
            return;
        };

        let in_point = input_settings.video_input.in_point;
        match probe::probe_stream_frame_metadata(
            probe_deps,
            &input_settings.video_input.input_source,
            stream_index,
            in_point,
        )
        .await
        {
            probe::FrameMetadataProbeOutcome::Probed(meta) => {
                for stream in input_settings.video_input.probe_result.streams.iter_mut() {
                    if let ProbeResultStream::Video(video) = stream
                        && video.stream_index == stream_index
                    {
                        video.closed_captions = video.closed_captions.or(meta.closed_captions);
                        video.refs = video.refs.or(meta.refs);
                        break;
                    }
                }
            }
            probe::FrameMetadataProbeOutcome::Unsupported => {
                self.unsupported = true;
                log::warn!(
                    "ffprobe at {} does not support -analyze_frames; skipping supplemental \
                     frame-metadata probes for this session",
                    probe_deps.ffprobe_path.display()
                );
            }
            // Not cached, so one failure doesn't disable probing for later items;
            // a slow HTTP source can add up to 5 s per item start.
            probe::FrameMetadataProbeOutcome::Failed => {}
        }
    }
}

pub struct ChannelSession {
    channel_config: ChannelConfig,
    playout_loader: PlayoutLoader,
    pts_scanner: PtsScanner,
    playlist_manager: Arc<Mutex<PlaylistManager>>,
    local_proxy_server: LocalProxyServer,

    ffmpeg_path: PathBuf,
    ffprobe_path: PathBuf,
    ffmpeg_info: FfmpegInfo,
    hw_accel: Option<ffpipeline::hw_accel::HardwareAccel>,

    transcoded_until: OffsetDateTime,
    ready_file: PathBuf,

    output_file: String,
    output_segment_template: String,

    start_time_offset: time::Duration,
    state: ChannelSessionState,

    timeout_notify: Arc<tokio::sync::Notify>,

    cached_subtitles: Option<(String, Arc<Vec<Cue>>)>,
    // work-ahead runs one item as several chunks; warn once per item
    copy_warned_item_id: Option<String>,
    copy_resume: Option<CopyResume>,
    ended_item_id: Option<String>,
    input_starts: HashMap<(String, u32), Option<InputStart>>,
    dynamic_http_client: reqwest::Client,
    still_image_cache: StillImageCache,
    libplacebo_shader_cache: Option<PathBuf>,
    // after one failure, fallbacks use black so the fallback itself can't keep failing
    background_image_failed: bool,
    frame_metadata_probe: FrameMetadataProbeState,
}

impl ChannelSession {
    pub async fn new(channel_config: ChannelConfig) -> Result<ChannelSession, ChannelError> {
        let now = OffsetDateTime::now_local()?;

        let start_time_offset = if let Some(virtual_start) = channel_config.playout.virtual_start {
            virtual_start - now
        } else {
            time::Duration::ZERO
        };

        let output_folder = channel_config.expanded_output_folder().to_owned();
        let generated_output_file = output_folder
            .join(PLAYLIST_FILE_NAME)
            .into_os_string()
            .into_string()
            .map_err(|p| ChannelError::OutputPathNotUtf8 {
                file: PLAYLIST_FILE_NAME,
                path: p.to_string_lossy().into_owned(),
            })?;

        let generated_subtitle_output_file = output_folder
            .join(SUBTITLE_PLAYLIST_FILE_NAME)
            .into_os_string()
            .into_string()
            .map_err(|p| ChannelError::OutputPathNotUtf8 {
                file: SUBTITLE_PLAYLIST_FILE_NAME,
                path: p.to_string_lossy().into_owned(),
            })?;

        let ffmpeg_output_file = output_folder
            .join(FFMPEG_PLAYLIST_FILE_NAME)
            .into_os_string()
            .into_string()
            .map_err(|p| ChannelError::OutputPathNotUtf8 {
                file: FFMPEG_PLAYLIST_FILE_NAME,
                path: p.to_string_lossy().into_owned(),
            })?;

        let output_segment_template = output_folder
            .join(SEGMENT_FILE_TEMPLATE)
            .into_os_string()
            .into_string()
            .map_err(|p| ChannelError::OutputPathNotUtf8 {
                file: SEGMENT_FILE_TEMPLATE,
                path: p.to_string_lossy().into_owned(),
            })?;

        let ready_file = output_folder.join(READY_FILE_NAME);

        let playout_loader = PlayoutLoader::new(&channel_config);
        let playlist_manager = PlaylistManager::new(
            now,
            SEGMENT_SECONDS,
            output_folder.to_owned(),
            ready_file.to_owned(),
            PlaylistManagerOutputFiles {
                generated_playlist_file: generated_output_file,
                generated_subtitle_playlist_file: generated_subtitle_output_file,
                ffmpeg_playlist_file: ffmpeg_output_file.to_owned(),
            },
            &channel_config.session,
        );

        let playlist_manager = Arc::new(Mutex::new(playlist_manager));

        let default_ffprobe_path = Path::new("ffprobe").to_path_buf();
        let default_ffmpeg_path = Path::new("ffmpeg").to_path_buf();

        let ffprobe_path = channel_config
            .ffmpeg
            .ffprobe_path
            .clone()
            .unwrap_or(default_ffprobe_path);
        let ffmpeg_path = channel_config
            .ffmpeg
            .ffmpeg_path
            .clone()
            .unwrap_or(default_ffmpeg_path);

        let pts_scanner = PtsScanner::new(&channel_config, &ffprobe_path);

        let local_proxy_server = LocalProxyServer::start().await?;

        let dynamic_http_client = reqwest::Client::builder()
            .build()
            .map_err(|e| ChannelError::ChannelStartup(format!("http client: {e}")))?;

        let still_image_cache = StillImageCache::new(
            &channel_config.cache.folder(),
            channel_config.cache.max_unused(),
        );

        Ok(ChannelSession {
            still_image_cache,
            libplacebo_shader_cache: None,
            channel_config,
            playout_loader,
            pts_scanner,
            playlist_manager,
            local_proxy_server,
            ffmpeg_path: ffmpeg_path.to_owned(),
            ffprobe_path: ffprobe_path.to_owned(),
            ffmpeg_info: FfmpegInfo::default(),
            hw_accel: None,
            transcoded_until: now + start_time_offset,
            ready_file,
            output_file: ffmpeg_output_file,
            output_segment_template,
            start_time_offset,
            state: ChannelSessionState::SeekAndWorkAhead,
            timeout_notify: Arc::new(tokio::sync::Notify::new()),
            cached_subtitles: None,
            copy_warned_item_id: None,
            copy_resume: None,
            ended_item_id: None,
            input_starts: HashMap::new(),
            dynamic_http_client,
            background_image_failed: false,
            frame_metadata_probe: FrameMetadataProbeState::default(),
        })
    }

    pub async fn run(&mut self, troubleshoot: bool) -> Result<(), ChannelError> {
        self.prep_output_folder(troubleshoot).await?;

        ffpipeline::shader_cache::create_driver_cache_folders().await;
        let hw_accel = probe_hw_accel(&self.channel_config);

        self.libplacebo_shader_cache = ffpipeline::shader_cache::prepare_libplacebo(
            &self.channel_config.cache.folder(),
            self.channel_config.cache.max_unused(),
        )
        .await;

        let configured_accel = self
            .channel_config
            .normalization
            .video
            .accel
            .as_ref()
            .map(|a| a.known_accel());
        self.ffmpeg_info = FfmpegInfo::load(
            &self.ffmpeg_path,
            &self.channel_config.ffmpeg.disabled_filters,
            &self.channel_config.ffmpeg.preferred_filters,
            configured_accel.as_ref(),
        )
        .await?;

        if let Some(warning) = self.ffmpeg_info.conservative_warning() {
            log::warn!("{warning}");
        }

        log::debug!("ffmpeg info: {:?}", self.ffmpeg_info);

        self.hw_accel = hw_accel.await;

        let pm = self.playlist_manager.clone();
        let tn = self.timeout_notify.clone();

        tokio::spawn(
            async move {
                loop {
                    let mut playlist_manager = pm.lock().await;
                    let _ = playlist_manager.update().await;
                    // troubleshooting has no clients and ends on its own
                    if !troubleshoot && *playlist_manager.timeout() {
                        tn.notify_one();
                        break;
                    }
                    let interval = if *playlist_manager.is_ready() {
                        PLAYLIST_UPDATE_INTERVAL
                    } else {
                        PLAYLIST_UPDATE_INTERVAL_STARTUP
                    };
                    drop(playlist_manager);
                    tokio::time::sleep(interval).await;
                }
            }
            .in_current_span(),
        );

        // always work ahead initially
        let realtime = false;
        self.transcode(realtime, troubleshoot).await?;

        if troubleshoot {
            // a troubleshooting playout can have more than one item
            while self
                .playout_loader
                .has_remaining(&self.transcoded_until)
                .await?
            {
                let before = self.transcoded_until;
                self.transcode(realtime, troubleshoot).await?;
                if self.transcoded_until <= before {
                    break;
                }
            }

            self.playlist_manager.lock().await.finish().await?;

            log::debug!("troubleshooting complete; terminating.");
            return Ok(());
        }

        let pm = self.playlist_manager.clone();
        let tn = self.timeout_notify.clone();

        loop {
            if *pm.lock().await.timeout() {
                tn.notify_one();
                return Err(ChannelError::IdleTimeout(
                    self.channel_config.number().to_owned(),
                ));
            }

            let now = OffsetDateTime::now_local()? + self.start_time_offset;
            let transcoded_buffer =
                std::cmp::max(time::Duration::ZERO, self.transcoded_until - now);
            log::debug!(
                "transcoded buffer: {}m {}s",
                transcoded_buffer.whole_minutes(),
                transcoded_buffer.whole_seconds() % 60
            );
            if transcoded_buffer <= time::Duration::minutes(1) {
                // only use realtime when we're at least 30 seconds ahead
                let realtime = transcoded_buffer >= time::Duration::seconds(30);
                self.transcode(realtime, troubleshoot).await?;
            } else {
                let idle = tokio::select! {
                    () = tokio::time::sleep(Duration::from_secs(5)) => false,
                    () = tn.notified() => true,
                };
                if idle {
                    return Err(ChannelError::IdleTimeout(
                        self.channel_config.number().to_owned(),
                    ));
                }
            }
        }
    }

    async fn prep_output_folder(&self, troubleshoot: bool) -> Result<(), ChannelError> {
        let output_folder = self.channel_config.expanded_output_folder();

        if self.ready_file.exists() {
            tokio::fs::remove_file(&self.ready_file)
                .await
                .io_context("remove the stale ready file", &self.ready_file)?;
        }

        if output_folder.exists() {
            if !troubleshoot {
                empty_folder(output_folder)
                    .await
                    .io_context("empty the output folder", output_folder)?;
            }
        } else {
            tokio::fs::create_dir(output_folder)
                .await
                .io_context("create the output folder", output_folder)?;
        }

        Ok(())
    }

    async fn transcode(&mut self, realtime: bool, troubleshoot: bool) -> Result<(), ChannelError> {
        if !realtime {
            log::debug!("channel session will work ahead");

            let next_state = match self.state {
                ChannelSessionState::SeekAndRealtime => ChannelSessionState::SeekAndWorkAhead,
                ChannelSessionState::ZeroAndRealtime => ChannelSessionState::ZeroAndWorkAhead,
                _ => self.state,
            };

            if next_state != self.state {
                log::debug!(
                    "channel session is accelerating {} => {}",
                    self.state,
                    next_state
                );
                self.state = next_state;
            }
        } else {
            log::debug!("channel session will NOT work ahead");

            // throttle to realtime if needed
            let next_state = match self.state {
                ChannelSessionState::SeekAndWorkAhead => ChannelSessionState::SeekAndRealtime,
                ChannelSessionState::ZeroAndWorkAhead => ChannelSessionState::ZeroAndRealtime,
                _ => self.state,
            };

            if next_state != self.state {
                log::debug!(
                    "channel session is throttling {} => {}",
                    self.state,
                    next_state
                );
                self.state = next_state;
            }
        }

        log::debug!("channel session state: {}", self.state);

        // get last pts offset
        let mut pts_offset: Option<PtsOffset> = None;
        match self.pts_scanner.get_last_pts().await {
            Ok(scanned) => pts_offset = Some(scanned),
            Err(e) => log::debug!("{e}"),
        }

        let mut current_item_result = self
            .playout_loader
            .get_current_item(&self.transcoded_until)
            .await;

        // a fallback shorter than the retry budget drains the buffer
        let mut min_fallback = Duration::ZERO;
        if let Ok(
            item @ PlayoutItem {
                source:
                    Some(PlayoutItemSource::Dynamic {
                        retry_budget_ms, ..
                    }),
                ..
            },
        ) = current_item_result
        {
            min_fallback = Duration::from_millis(retry_budget_ms.unwrap_or_default());
            current_item_result = dynamic::resolve(
                &self.dynamic_http_client,
                self.channel_config.number(),
                &self.transcoded_until,
                &item,
            )
            .await;
        }

        let mut is_fallback = false;
        let current_item = match current_item_result {
            Ok(playout_item) if self.ended_item_id.as_ref() == Some(&playout_item.id) => {
                is_fallback = true;
                let reason = FallbackReason::source_ended(&playout_item, self.transcoded_until);
                self.fallback_playout_item(&reason, Duration::ZERO).await
            }
            Ok(playout_item) => {
                self.ended_item_id = None;
                playout_item
            }
            Err(err) => {
                let reason = FallbackReason::from_selection_error(err);
                if troubleshoot {
                    // a gap in a single-item troubleshooting playout is always a bug/error
                    self.write_fallback_dossier(&reason).await;
                    return Err(reason.into_error());
                }
                reason.log(&self.transcoded_until);
                is_fallback = true;
                self.fallback_playout_item(&reason, min_fallback).await
            }
        };

        let state = Self::reseek_mid_item(self.state, current_item.start, self.transcoded_until);
        if state != self.state {
            log::debug!(
                "item {} started at {}, before the schedule position; channel session state {} => {}",
                current_item.id,
                current_item.start,
                self.state,
                state
            );
            self.state = state;
        }

        let result = self
            .transcode_item(
                &current_item,
                realtime,
                troubleshoot,
                pts_offset,
                is_fallback,
            )
            .await;

        let (finish, is_complete) = match result {
            Ok(ok) => ok,
            Err(e @ ChannelError::IdleTimeout(_)) => return Err(e),
            Err(e @ ChannelError::Stalled(_)) => return Err(e),
            Err(e) if troubleshoot => {
                // FfmpegFailed already wrote one, with the report
                if !matches!(e, ChannelError::FfmpegFailed { .. }) {
                    self.write_error_dossier(&current_item, &e).await;
                }
                return Err(e);
            }
            Err(e) => {
                // an ended pass may still output a short tail
                if let ChannelError::SourceEnded { reached, .. } = &e {
                    self.transcoded_until = *reached;
                    self.ended_item_id = Some(current_item.id.clone());
                }
                let reason = FallbackReason::from_transcode_error(&current_item, e);
                reason.log(&self.transcoded_until);
                if is_fallback && let Some(image) = self.background_image() {
                    log::warn!("fallback background image {image} failed, using black instead");
                    self.background_image_failed = true;
                }
                let fallback_item = self.fallback_playout_item(&reason, Duration::ZERO).await;
                // the failed pass may have output segments
                let pts_offset = match self.pts_scanner.get_last_pts().await {
                    Ok(scanned) => Some(scanned),
                    Err(_) => pts_offset,
                };
                self.transcode_item(&fallback_item, realtime, troubleshoot, pts_offset, true)
                    .await?
            }
        };

        self.transcoded_until = finish;
        log::debug!("transcoded until: {}", self.transcoded_until);

        self.state = Self::next_state(self.state, is_complete);

        Ok(())
    }

    async fn transcode_item(
        &mut self,
        current_item: &PlayoutItem,
        realtime: bool,
        troubleshoot: bool,
        pts_offset: Option<PtsOffset>,
        is_fallback: bool,
    ) -> Result<(OffsetDateTime, bool), ChannelError> {
        let subtitle_mode = if is_fallback {
            // the fallback message is only useful on screen
            SubtitleMode::Burn
        } else {
            self.channel_config.normalization.subtitle.mode.into()
        };

        // prioritize source from audio tracks, then default source
        let audio_source = Self::resolve_source(current_item, |t| t.audio.as_ref())
            .ok_or(ChannelError::PlayoutJsonAudioSourceRequired)?;

        // prioritize source from video tracks, then default source
        let video_source = Self::resolve_source(current_item, |t| t.video.as_ref())
            .ok_or(ChannelError::PlayoutJsonVideoSourceRequired)?;

        // prioritize source from subtitle tracks, then default source
        let subtitle_source = Self::resolve_source(current_item, |t| t.subtitle.as_ref());

        let audio_source_is_video_source = audio_source == video_source;
        let subtitle_source_is_video_source =
            subtitle_source.as_ref().is_some_and(|s| s == &video_source);

        let audio_input_source = self.playout_source_to_input_source(audio_source.clone())?;
        let video_input_source = if audio_source_is_video_source {
            audio_input_source.clone()
        } else {
            self.playout_source_to_input_source(video_source.clone())?
        };
        let subtitle_input_source = if subtitle_source_is_video_source {
            Some(video_input_source.clone())
        } else {
            subtitle_source
                .clone()
                .and_then(|s| self.playout_source_to_input_source(s.clone()).ok())
        };

        let session: &ChannelSession = self;
        let audio_fut = session.resolve_probe(&audio_source, &audio_input_source);
        let video_fut = async {
            if audio_source_is_video_source {
                Ok::<_, ChannelError>(None)
            } else {
                session
                    .resolve_probe(&video_source, &video_input_source)
                    .await
                    .map(Some)
            }
        };
        let subtitle_fut = async {
            if subtitle_source_is_video_source {
                Ok::<_, ChannelError>(None)
            } else if let (Some(src), Some(s)) =
                (subtitle_source.as_ref(), subtitle_input_source.as_ref())
            {
                session.resolve_probe(src, s).await.map(Some)
            } else {
                Ok(None)
            }
        };

        let graphics_fut = try_join_all(current_item.effective_graphics().enumerate().map(
            |(layer_index, layer)| async move {
                let input_source = session.playout_source_to_input_source(layer.source.clone())?;
                let kind = playout_graphics_kind_to_pipeline(layer, layer_index);
                let probe_result = session.resolve_probe(&layer.source, &input_source).await?;

                let in_point = if let PlayoutItemSource::Local {
                    in_point_ms: Some(in_point_ms),
                    ..
                } = layer.source
                {
                    Duration::from_millis(in_point_ms)
                } else {
                    Duration::ZERO
                };

                Ok::<_, ChannelError>(GraphicsInput {
                    layer_index,
                    input_source,
                    probe_result,
                    stream_index: layer.stream_index,
                    kind,
                    in_point,
                })
            },
        ));

        let (audio_probe_result, video_probe_opt, subtitle_probe_opt, graphics_inputs) =
            tokio::try_join!(audio_fut, video_fut, subtitle_fut, graphics_fut)?;

        let video_probe_result = video_probe_opt.unwrap_or_else(|| audio_probe_result.clone());
        let subtitle_probe_result = if subtitle_source_is_video_source {
            Some(video_probe_result.clone())
        } else {
            subtitle_probe_opt
        };

        // consider an item to be live if any of its sources are live;
        // live sources can never seek or work ahead
        let is_live = source_is_live(&video_source) || source_is_live(&audio_source);

        let (audio, mut video) = stream_output_settings(&self.channel_config.normalization);
        video.transcode.filter_options.libplacebo.shader_cache =
            self.libplacebo_shader_cache.clone();
        let output_settings = OutputSettings {
            audio,
            video,
            accel: self.hw_accel.clone(),
            format: ffpipeline::output_format::OutputFormat::Hls {
                playlist: self.output_file.clone(),
                segment_template: self.output_segment_template.clone(),
                troubleshoot,
            },
            pts_offset,
            realtime,
            is_live,
            frame_rate: target_frame_rate(&self.channel_config.normalization)
                .or_else(|| video_probe_result.is_still_image().then(FrameRate::default)),
            subtitle_mode,
            fonts_folder: self
                .channel_config
                .normalization
                .subtitle
                .fonts_folder
                .clone(),
            subtitle_force_style: self
                .channel_config
                .normalization
                .subtitle
                .force_style
                .clone(),
            reports_folder: self.channel_config.ffmpeg.reports_folder.clone(),
            report_id: Some(self.channel_config.number().to_owned()),
        };

        let start_at_zero = matches!(
            self.state,
            ChannelSessionState::ZeroAndWorkAhead | ChannelSessionState::ZeroAndRealtime
        );

        let audio_timing = self.input_timing(
            current_item,
            &audio_source,
            start_at_zero,
            realtime,
            is_live,
        );
        let video_timing = self.input_timing(
            current_item,
            &video_source,
            start_at_zero,
            realtime,
            is_live,
        );
        let subtitle_timing = subtitle_source
            .as_ref()
            .map(|s| self.input_timing(current_item, s, start_at_zero, realtime, is_live));

        let video_index = current_item
            .tracks
            .as_ref()
            .and_then(|t| t.video.as_ref())
            .and_then(|v| v.stream_index);

        let audio_index = current_item
            .tracks
            .as_ref()
            .and_then(|t| t.audio.as_ref())
            .and_then(|a| a.stream_index);

        let subtitle_index = current_item
            .tracks
            .as_ref()
            .and_then(|t| t.subtitle.as_ref())
            .and_then(|s| s.stream_index);

        let subtitle_input = match (
            subtitle_probe_result.clone(),
            subtitle_input_source,
            subtitle_timing,
        ) {
            (Some(s_probe), Some(s_in), Some(s_time)) => Some(ProbedInput {
                input_source: s_in,
                in_point: s_time.in_point,
                out_point: s_time.out_point,
                probe_result: s_probe,
                stream_index: subtitle_index,
            }),
            _ => None,
        };

        let mut input_settings = InputSettings {
            start: current_item.start,
            playout_offset: if start_at_zero {
                Duration::ZERO
            } else {
                Duration::from_millis(
                    (self.transcoded_until - current_item.start)
                        .whole_milliseconds()
                        .max(0) as u64,
                )
            },
            audio_input: ProbedInput {
                input_source: audio_input_source,
                in_point: audio_timing.in_point,
                out_point: audio_timing.out_point,
                probe_result: audio_probe_result.clone(),
                stream_index: audio_index,
            },
            video_input: ProbedInput {
                input_source: video_input_source,
                in_point: if video_probe_result.is_still_image() {
                    Duration::ZERO
                } else {
                    video_timing.in_point
                },
                out_point: video_timing.out_point,
                probe_result: video_probe_result.clone(),
                stream_index: video_index,
            },
            subtitle_input,
            graphics_inputs,
            channel_number: Some(self.channel_config.number().to_owned()),
            video_copy_seek: None,
            video_copy_blockers: Vec::new(),
        };

        let window = input_settings.duration();
        let output_frame_rate = output_settings.frame_rate.clone().or_else(|| {
            input_settings
                .select_video_stream()
                .ok()
                .map(|v| v.frame_rate.clone())
        });
        if let Some(frame_rate) = output_frame_rate
            && is_sub_frame(window, &frame_rate)
        {
            // with -shortest, h264_vaapi segfaults when -t is under one frame
            log::debug!(
                "item {} has {}ms left, less than one frame at {}; skipping",
                current_item.id,
                window.as_millis(),
                frame_rate.r_frame_rate
            );
            // same outcome as a pass that produced nothing
            let finish = std::cmp::min(audio_timing.finish, video_timing.finish);
            if let Some(reached) =
                shortfall_end(self.transcoded_until, finish, time::Duration::ZERO)
            {
                return Err(ChannelError::SourceEnded {
                    item_id: current_item.id.clone(),
                    reached,
                });
            }
            return Ok((
                finish,
                is_live || (audio_timing.is_complete && video_timing.is_complete),
            ));
        }

        let copy_timing = if output_settings.video.copy.is_some()
            && !is_live
            && audio_source_is_video_source
            && pipeline::predict_copy_decisions(&input_settings, &output_settings)
                .is_ok_and(|d| d.video == Some(CopyDecision::Copy))
        {
            self.snap_copy_seek(
                current_item,
                &mut input_settings,
                start_at_zero,
                realtime,
                &video_source,
            )
            .await
        } else {
            None
        };

        let mut subtitle_source: Option<SubtitleSource> = None;
        if output_settings.subtitle_mode == SubtitleMode::Convert
            && let Some(subtitle_stream) = input_settings.select_subtitle_stream()
            && !subtitle_stream.is_subtitle_image()
            && let Some(input) = input_settings.subtitle_input.as_ref()
            && let Some(cues) = match &self.cached_subtitles {
                Some((id, c)) if id == &current_item.id => Some(Arc::clone(c)),
                _ => {
                    self.extract_and_convert_subs(input, subtitle_stream, current_item)
                        .await
                }
            }
        {
            subtitle_source = Some(SubtitleSource::new(cues, input.in_point, input.out_point));
        }

        let skip_embedded_text_subtitles = output_settings.subtitle_mode == SubtitleMode::Burn
            && input_settings
                .subtitle_input
                .as_ref()
                .is_some_and(|i| i.probe_result.streams.len() > 1)
            && input_settings
                .select_subtitle_stream()
                .is_some_and(|s| !s.is_subtitle_image());

        if skip_embedded_text_subtitles {
            log::warn!(
                "skipping embedded text subtitles for item {}; scheduler must extract to a sidecar file",
                current_item.id
            );
            input_settings.subtitle_input = None;
        }

        let probe_deps = probe::ProbeDeps {
            ffprobe_path: &self.ffprobe_path,
            ffmpeg_path: &self.ffmpeg_path,
        };
        self.frame_metadata_probe
            .fill_missing(
                &probe_deps,
                &self.ffmpeg_info,
                &video_source,
                &mut input_settings,
                &output_settings,
            )
            .await;

        let mut pipeline_result =
            pipeline::generate_pipeline(&self.ffmpeg_info, input_settings, output_settings)?;
        pipeline_result.optimize()?;
        crate::still_image::prescale_still_images(
            &mut pipeline_result,
            &self.still_image_cache,
            &self.ffmpeg_path,
            &self.dynamic_http_client,
        )
        .await;
        let args = pipeline_result.args();
        let envs = pipeline_result.envs();
        log::debug!("optimized pipeline: {}", args.join(" "));

        let copy_note = pipeline_result
            .copy_decisions()
            .transcode_summary()
            .map(|summary| {
                if is_fallback {
                    String::from("copy channel transcodes the fallback item")
                } else {
                    format!(
                        "copy channel transcodes item {}: {summary}",
                        current_item.id
                    )
                }
            });
        if let Some(note) = &copy_note {
            // the fallback reason is already logged
            if is_fallback {
                log::debug!("{note}");
            } else if self.copy_warned_item_id.as_ref() != Some(&current_item.id) {
                log::warn!("{note}");
                self.copy_warned_item_id = Some(current_item.id.clone());
            }
        }
        let outcome = |text: &str| match &copy_note {
            Some(note) => format!("{text}\n{note}"),
            None => text.to_owned(),
        };

        self.playlist_manager
            .lock()
            .await
            .before_new_pipeline(
                self.transcoded_until - self.start_time_offset,
                pipeline_result.stream_start(),
                subtitle_source,
            )
            .await?;

        // stream current item
        let mut ffmpeg_child = ersatztv_core::process::command(&self.ffmpeg_path)
            .args(args.iter().map(Cow::as_ref))
            .envs(
                envs.iter()
                    .map(|env| (env.key.as_str(), env.value.as_str())),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|_| ChannelError::StreamFailure(String::from("failed to spawn ffmpeg")))?;

        let stderr = ffmpeg_child
            .stderr
            .take()
            .ok_or(ChannelError::CaptureFFmpegStderrFailure)?;
        let ring = Arc::new(std::sync::Mutex::new(VecDeque::<String>::with_capacity(
            STDERR_RING_LINES,
        )));

        let reader_ring = Arc::clone(&ring);
        let reader_handle = tokio::spawn(
            async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "ffmpeg", "{line}");
                    if let Ok(mut buf) = reader_ring.lock() {
                        if buf.len() == STDERR_RING_LINES {
                            buf.pop_front();
                        }
                        buf.push_back(line);
                    }
                }
            }
            .in_current_span(),
        );

        log::debug!("waiting for ffmpeg to finish...");

        let exit = tokio::select! {
            status = ffmpeg_child.wait() => FfmpegExit::Exited(status),
            () = self.timeout_notify.notified() => FfmpegExit::IdleTimeout,
            () = wait_for_stall(&self.playlist_manager) => FfmpegExit::Stalled,
        };

        match exit {
            FfmpegExit::Exited(status) => {
                let status = status.map_err(|e| ChannelError::StreamFailure(e.to_string()))?;
                let _ = reader_handle.await;
                if !status.success() {
                    self.write_dossier(
                        current_item,
                        &video_probe_result,
                        &audio_probe_result,
                        subtitle_probe_result.as_ref(),
                        &ring,
                        outcome(&format!("ffmpeg exited with code {status}")),
                    )
                    .await;
                    return Err(ChannelError::FfmpegFailed {
                        status: status
                            .code()
                            .map_or_else(|| status.to_string(), |code| format!("code {code}")),
                        stderr_tail: Self::stderr_tail(&ring),
                    });
                } else if troubleshoot {
                    self.write_dossier(
                        current_item,
                        &video_probe_result,
                        &audio_probe_result,
                        subtitle_probe_result.as_ref(),
                        &ring,
                        outcome("ffmpeg exited successfully"),
                    )
                    .await;
                } else {
                    self.cleanup_old_report().await;
                }
            }
            FfmpegExit::IdleTimeout => {
                ffmpeg_child.kill().await.ok();
                let _ = reader_handle.await;
                self.cleanup_old_report().await;
                return Err(ChannelError::IdleTimeout(
                    self.channel_config.number().to_owned(),
                ));
            }
            FfmpegExit::Stalled => {
                ffmpeg_child.kill().await.ok();
                let _ = reader_handle.await;
                self.write_dossier(
                    current_item,
                    &video_probe_result,
                    &audio_probe_result,
                    subtitle_probe_result.as_ref(),
                    &ring,
                    outcome("ffmpeg stalled"),
                )
                .await;
                return Err(ChannelError::Stalled(
                    self.channel_config.number().to_owned(),
                ));
            }
        }

        let (finish, is_complete) = copy_timing.unwrap_or((
            std::cmp::min(audio_timing.finish, video_timing.finish),
            is_live || (audio_timing.is_complete && video_timing.is_complete),
        ));

        // ffmpeg exits 0 when a source ends early (short file, dropped live stream)
        let produced = self.playlist_manager.lock().await.pipeline_output().await?;
        if let Some(reached) = shortfall_end(self.transcoded_until, finish, produced) {
            return Err(ChannelError::SourceEnded {
                item_id: current_item.id.clone(),
                reached,
            });
        }

        Ok((finish, is_complete))
    }

    /// Keeps the HLS timeline on schedule for copied video. `None` keeps the scheduled timing.
    async fn snap_copy_seek(
        &mut self,
        current_item: &PlayoutItem,
        input_settings: &mut InputSettings,
        start_at_zero: bool,
        realtime: bool,
        video_source: &PlayoutItemSource,
    ) -> Option<(OffsetDateTime, bool)> {
        let resume = self.copy_resume.take().filter(|r| {
            !start_at_zero && r.item_id == current_item.id && r.at == self.transcoded_until
        });
        let effective_now = if start_at_zero {
            current_item.start
        } else {
            self.transcoded_until
        };
        let (in_point_ms, out_point_ms) = source_points_ms(current_item, video_source);
        let floor = Duration::from_millis(in_point_ms);
        let target = input_settings.video_input.in_point;
        // same as `input_timing`: a source shorter than its slot ends early
        let remaining = Duration::from_millis(
            (current_item.finish - effective_now)
                .whole_milliseconds()
                .max(0) as u64,
        )
        .min(Duration::from_millis(out_point_ms).saturating_sub(target));

        let video_index = input_settings.select_video_stream().ok()?.stream_index;
        let audio_index = input_settings
            .select_audio_stream()
            .ok()
            .map(|a| a.stream_index);
        let locator = KeyframeLocator::new(
            &self.ffmpeg_path,
            &input_settings.video_input,
            video_index,
            audio_index,
        );
        let key = (
            input_settings.video_input.probe_result.path.clone(),
            video_index,
        );
        if target.is_zero()
            && resume.is_none()
            && let Some(blocker) =
                input_start_blocker(&mut self.input_starts, &locator, key.clone(), current_item)
                    .await
        {
            input_settings.video_copy_blockers.push(blocker);
            return None;
        }

        let mut request = CopySeekRequest {
            target,
            floor,
            remaining,
            limit: (!realtime).then_some(WORK_AHEAD_LIMIT),
            resume: resume.as_ref().map(|r| r.keyframe),
        };
        let mut result = plan_copy_seek(&locator, request).await;
        // no keyframe before the target: the input starts between keyframes, or the target is
        // before the first keyframe (ts audio often starts first)
        if matches!(result, Err(FFPipelineError::NoKeyframe(_)))
            && resume.is_none()
            && !target.is_zero()
        {
            if let Some(blocker) =
                input_start_blocker(&mut self.input_starts, &locator, key, current_item).await
            {
                input_settings.video_copy_blockers.push(blocker);
                return None;
            }
            request.target = Duration::ZERO;
            result = plan_copy_seek(&locator, request).await;
        }
        let plan = match result {
            Ok(plan) => plan,
            Err(FFPipelineError::NoKeyframe(_)) => {
                input_settings
                    .video_copy_blockers
                    .push(CopyBlocker::NoKeyframes);
                return None;
            }
            Err(e) => {
                log::warn!(
                    "copy of item {} will seek without keyframe alignment: {e}",
                    current_item.id
                );
                return None;
            }
        };
        log::debug!(
            "copy seek for item {}: {request:?} => {plan:?}",
            current_item.id
        );
        if plan.seek.start.is_none() && plan.seek.end.is_none() {
            return None;
        }

        for input in [
            &mut input_settings.video_input,
            &mut input_settings.audio_input,
        ] {
            input.in_point = plan.in_point;
            input.out_point = plan.in_point + plan.duration;
        }
        // sidecar subtitles must follow the shifted video
        if let Some(subtitle_input) = input_settings.subtitle_input.as_mut() {
            let shift = |t: Duration| {
                if plan.in_point >= target {
                    t + (plan.in_point - target)
                } else {
                    t.saturating_sub(target - plan.in_point)
                }
            };
            subtitle_input.in_point = shift(subtitle_input.in_point);
            subtitle_input.out_point = shift(subtitle_input.out_point);
        }
        input_settings.video_copy_seek = Some(plan.seek);

        let finish = if plan.is_complete {
            current_item.finish
        } else {
            effective_now + plan.duration
        };
        self.copy_resume = plan.seek.end.map(|keyframe| CopyResume {
            item_id: current_item.id.clone(),
            at: finish,
            keyframe,
        });

        Some((finish, plan.is_complete))
    }

    fn next_state(state: ChannelSessionState, is_complete: bool) -> ChannelSessionState {
        let result = match state {
            // after seeking and NOT completing the item, seek again,
            // transcode will accelerate if needed
            ChannelSessionState::SeekAndWorkAhead if !is_complete => {
                ChannelSessionState::SeekAndRealtime
            }

            // after seeking and completing the item, start at zero
            ChannelSessionState::SeekAndWorkAhead => ChannelSessionState::ZeroAndWorkAhead,

            // after starting at zero and NOT completing the item, seek,
            // transcode will accelerate if needed
            ChannelSessionState::ZeroAndWorkAhead if !is_complete => {
                ChannelSessionState::SeekAndRealtime
            }

            // after starting at zero and completing the item, start at zero again,
            // transcode method will throttle if needed
            ChannelSessionState::ZeroAndWorkAhead => ChannelSessionState::ZeroAndWorkAhead,

            // realtime will always complete items, so start next at zero
            ChannelSessionState::SeekAndRealtime => ChannelSessionState::ZeroAndRealtime,

            // realtime will always complete items, so start next at zero
            ChannelSessionState::ZeroAndRealtime => ChannelSessionState::ZeroAndRealtime,
        };

        log::debug!("channel session state {} => {}", state, result);

        result
    }

    // the playout may have been updated, so check whether we need to seek back to the wall clock
    fn reseek_mid_item(
        state: ChannelSessionState,
        item_start: OffsetDateTime,
        transcoded_until: OffsetDateTime,
    ) -> ChannelSessionState {
        if item_start >= transcoded_until {
            return state;
        }

        match state {
            ChannelSessionState::ZeroAndWorkAhead => ChannelSessionState::SeekAndWorkAhead,
            ChannelSessionState::ZeroAndRealtime => ChannelSessionState::SeekAndRealtime,
            seek => seek,
        }
    }

    async fn resolve_probe(
        &self,
        src: &PlayoutItemSource,
        input: &InputSource,
    ) -> Result<ProbeResult, ChannelError> {
        match src.probe_hint() {
            Some(hint) => {
                let path = input.input_path().ok_or(ChannelError::ProbeHintFailure)?;
                let mut result = probe_hint_to_result(hint, path);
                self.fill_missing_rotation(&mut result, input).await;
                self.fill_missing_hdr10_metadata(&mut result, src, hint, input)
                    .await;
                Ok(result)
            }
            None => self.probe_source(input).await,
        }
    }

    /// Media servers rarely know a stream's display rotation, so hints often omit it; read it
    /// from the file header rather than treating the video as unrotated
    async fn fill_missing_rotation(&self, result: &mut ProbeResult, input: &InputSource) {
        let InputSource::Local(local) = input else {
            return;
        };

        let probe_deps = probe::ProbeDeps {
            ffprobe_path: &self.ffprobe_path,
            ffmpeg_path: &self.ffmpeg_path,
        };

        for stream in result.streams.iter_mut() {
            let ProbeResultStream::Video(video) = stream else {
                continue;
            };

            if video.codec_type != CodecType::Video || video.rotation.is_some() {
                continue;
            }

            video.rotation = probe::probe_rotation(&probe_deps, local, video.stream_index).await;
        }
    }

    /// Media servers don't report HDR10 static metadata, so hints often omit it; read the first
    /// frame rather than treating PQ video as metadata-free
    async fn fill_missing_hdr10_metadata(
        &self,
        result: &mut ProbeResult,
        source: &PlayoutItemSource,
        hint: &ProbeHint,
        input: &InputSource,
    ) {
        if !source_is_safe_to_reopen(source)
            || !matches!(input, InputSource::Local(_) | InputSource::Http(_))
        {
            return;
        }

        let probe_deps = probe::ProbeDeps {
            ffprobe_path: &self.ffprobe_path,
            ffmpeg_path: &self.ffmpeg_path,
        };

        for stream in result.streams.iter_mut() {
            let ProbeResultStream::Video(video) = stream else {
                continue;
            };

            let hinted = hint
                .video
                .iter()
                .find(|v| v.stream_index == video.stream_index)
                .is_some_and(|v| v.has_hdr10_metadata.is_some());

            if video.codec_type != CodecType::Video || !video.color_params.is_pq() || hinted {
                continue;
            }

            if let Some(has_hdr10_metadata) =
                probe::probe_stream_hdr10_metadata(&probe_deps, input, video.stream_index).await
            {
                video.color_params.has_hdr10_metadata = has_hdr10_metadata;
            }
        }
    }

    async fn probe_source(&self, source: &InputSource) -> Result<ProbeResult, ChannelError> {
        let probe_deps = probe::ProbeDeps {
            ffprobe_path: &self.ffprobe_path,
            ffmpeg_path: &self.ffmpeg_path,
        };

        Ok(source.probe(&probe_deps).await?)
    }

    fn playout_source_to_input_source(
        &self,
        source: PlayoutItemSource,
    ) -> Result<InputSource, ChannelError> {
        match source {
            PlayoutItemSource::Local { path, .. } => {
                Ok(InputSource::Local(LocalInputSource { path }))
            }
            PlayoutItemSource::Lavfi { params, .. } => {
                Ok(InputSource::Lavfi(LavfiInputSource { params }))
            }
            PlayoutItemSource::Http {
                uri,
                headers,
                user_agent,
                timeout_us,
                reconnect,
                reconnect_delay_max,
                keep_alive,
                ..
            } => {
                let expanded_uri = expand_template(&uri)?;
                let expanded_headers: Vec<String> = headers
                    .unwrap_or_default()
                    .iter()
                    .map(|h| expand_template(h))
                    .collect::<Result<Vec<_>, _>>()?;
                let expanded_ua = user_agent.as_deref().map(expand_template).transpose()?;

                Ok(InputSource::Http(HttpInputSource {
                    uri: expanded_uri,
                    options: HttpInputOptions {
                        headers: expanded_headers,
                        user_agent: expanded_ua,
                        timeout_us,
                        reconnect: reconnect.unwrap_or(true),
                        reconnect_delay_max,
                        keep_alive,
                    },
                }))
            }
            PlayoutItemSource::Rtsp {
                uri, timeout_us, ..
            } => Ok(InputSource::LiveStream(LiveStreamInputSource {
                uri: expand_template(&uri)?,
                protocol: LiveStreamProtocol::Rtsp,
                options: LiveStreamInputOptions { timeout_us },
            })),
            PlayoutItemSource::Rtmp {
                uri, timeout_us, ..
            } => Ok(InputSource::LiveStream(LiveStreamInputSource {
                uri: expand_template(&uri)?,
                protocol: LiveStreamProtocol::Rtmp,
                options: LiveStreamInputOptions { timeout_us },
            })),
            PlayoutItemSource::Script { command, args, .. } => {
                let url = self.local_proxy_server.register_script(ScriptCommand {
                    command: expand_template(&command)?,
                    args: args
                        .iter()
                        .map(|a| expand_template(a))
                        .collect::<Result<_, _>>()?,
                })?;
                Ok(InputSource::Http(HttpInputSource {
                    uri: url,
                    options: HttpInputOptions {
                        reconnect: false,
                        ..Default::default()
                    },
                }))
            }
            PlayoutItemSource::Dynamic { .. } => {
                Err(ChannelError::DynamicSourceCannotBePlayedDirectly)
            }
        }
    }

    fn input_timing(
        &self,
        current_item: &PlayoutItem,
        source: &PlayoutItemSource,
        start_at_zero: bool,
        realtime: bool,
        is_live: bool,
    ) -> TimingResult {
        let mut is_complete = true;

        let item_start = current_item.start;
        let item_finish = current_item.finish;
        let (item_in_point_base_ms, item_out_point_ms) = source_points_ms(current_item, source);

        let effective_now = if start_at_zero {
            item_start
        } else {
            self.transcoded_until
        };

        // live content never seeks. limit it to the remaining schedule interval
        // so pipeline duration and graphics timing end at the same point.
        if is_live {
            return TimingResult {
                in_point: Duration::ZERO,
                out_point: Duration::from_millis(
                    (item_finish - effective_now).whole_milliseconds().max(0) as u64,
                ),
                finish: item_finish,
                is_complete: true,
            };
        }

        let progress_ms = if start_at_zero {
            0
        } else {
            (effective_now - item_start).whole_milliseconds().max(0) as u64
        };
        let effective_in_point = Duration::from_millis(item_in_point_base_ms + progress_ms);

        let duration =
            Duration::from_millis((item_finish - effective_now).whole_milliseconds() as u64);

        let limit = if realtime {
            Duration::ZERO
        } else {
            WORK_AHEAD_LIMIT
        };

        let mut finish = item_finish;
        let mut out_point = Duration::from_millis(item_out_point_ms);

        if limit > Duration::ZERO && duration > limit {
            finish = effective_now + limit;
            out_point = effective_in_point + limit;
            is_complete = false;
        }

        TimingResult {
            in_point: effective_in_point,
            out_point,
            finish,
            is_complete,
        }
    }

    async fn fallback_playout_item(
        &self,
        reason: &FallbackReason,
        min_duration: Duration,
    ) -> PlayoutItem {
        let width = self
            .channel_config
            .normalization
            .video
            .width
            .unwrap_or(1920);

        let height = self
            .channel_config
            .normalization
            .video
            .height
            .unwrap_or(1080);

        let duration = fallback_duration(self.channel_config.fallback.duration(), min_duration);

        let subtitle = if self.channel_config.fallback.show_error {
            self.write_error_card(reason, width, height, duration).await
        } else {
            None
        };

        let finish = reason
            .fallback_until()
            .unwrap_or(self.transcoded_until + duration);
        fallback_item(
            self.transcoded_until,
            finish,
            FrameSize { width, height },
            target_frame_rate(&self.channel_config.normalization).unwrap_or_default(),
            duration,
            self.background_image(),
            subtitle,
        )
    }

    fn background_image(&self) -> Option<&str> {
        if self.background_image_failed {
            return None;
        }
        self.channel_config.fallback.background_image.as_deref()
    }

    async fn write_error_card(
        &self,
        reason: &FallbackReason,
        width: u32,
        height: u32,
        duration: Duration,
    ) -> Option<TrackSelection> {
        let path = self
            .channel_config
            .expanded_output_folder()
            .join("fallback.ass");
        let ass = error_card_subtitle(&reason.to_string(), width, height);

        if let Err(err) = tokio::fs::write(&path, ass).await {
            log::warn!("failed to write fallback error card, continuing without it: {err}");
            return None;
        }

        Some(error_card_track(
            path.to_string_lossy().into_owned(),
            duration,
        ))
    }

    fn resolve_source<F>(item: &PlayoutItem, pick: F) -> Option<PlayoutItemSource>
    where
        F: FnOnce(&PlayoutItemTracks) -> Option<&TrackSelection>,
    {
        item.tracks
            .as_ref()
            .and_then(pick)
            .and_then(|sel| sel.source.clone())
            .or_else(|| item.source.clone())
    }

    async fn extract_and_convert_subs(
        &mut self,
        input: &ProbedInput,
        subtitle_stream: &ProbeResultVideoStream,
        current_item: &PlayoutItem,
    ) -> Option<Arc<Vec<Cue>>> {
        {
            match ffpipeline::web_vtt::convert_to_vtt(&self.ffmpeg_path, input, subtitle_stream)
                .await
            {
                Ok(temp_file) => match ffpipeline::web_vtt::parse_file(temp_file.path()).await {
                    Ok(extracted_cues) => {
                        let arc = Arc::new(extracted_cues);
                        self.cached_subtitles = Some((current_item.id.clone(), Arc::clone(&arc)));
                        Some(arc)
                    }
                    Err(err) => {
                        log::warn!("error parsing converted vtt: {err}");
                        None
                    }
                },
                Err(err) => {
                    log::warn!("error converting subtitle to vtt: {err}");
                    None
                }
            }
        }
    }

    async fn cleanup_old_report(&self) {
        if let Some(reports_folder) = &self.channel_config.ffmpeg.reports_folder {
            let report_file = PathBuf::from(reports_folder)
                .join(format!(".in-flight-{}.log", self.channel_config.number()));
            if report_file.exists() {
                let _ = tokio::fs::remove_file(report_file).await;
            }
        }
    }

    // ffmpeg runs at -loglevel error, so the ring holds only error lines; the last few
    // are enough to identify the cause on the fallback card and in the process log
    fn stderr_tail(ring: &Arc<std::sync::Mutex<VecDeque<String>>>) -> Vec<String> {
        const TAIL_LINES: usize = 3;

        ring.lock()
            .map(|r| {
                r.iter()
                    .rev()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .take(TAIL_LINES)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn write_fallback_dossier(&self, reason: &FallbackReason) {
        let mut builder = DossierBuilder::new(&self.channel_config, &self.ffmpeg_info)
            .outcome(reason.to_string());

        if let Some(accel) = &self.hw_accel {
            builder = builder.accel(accel);
        }

        if let FallbackReason::InvalidItem {
            item_id, item_json, ..
        } = reason
        {
            builder = builder.invalid_item(item_id, item_json);
        }

        if let Err(err) = builder.build().write().await {
            log::error!("failed to save dossier: {err}");
        }
    }

    async fn write_error_dossier(&self, current_item: &PlayoutItem, error: &ChannelError) {
        let mut builder = DossierBuilder::new(&self.channel_config, &self.ffmpeg_info)
            .item(current_item)
            .outcome(error.to_string());

        if let Some(accel) = &self.hw_accel {
            builder = builder.accel(accel);
        }

        if let Err(err) = builder.build().write().await {
            log::error!("failed to save dossier: {err}");
        }
    }

    async fn write_dossier(
        &self,
        current_item: &PlayoutItem,
        video_probe_result: &ProbeResult,
        audio_probe_result: &ProbeResult,
        subtitle_probe_result: Option<&ProbeResult>,
        ring: &Arc<std::sync::Mutex<VecDeque<String>>>,
        outcome: String,
    ) {
        let stderr_tail: Vec<_> = ring
            .lock()
            .map(|r| r.iter().cloned().collect())
            .unwrap_or_default();

        let mut builder = DossierBuilder::new(&self.channel_config, &self.ffmpeg_info)
            .item(current_item)
            .stderr(stderr_tail)
            .video(video_probe_result)
            .audio(audio_probe_result)
            .outcome(outcome);

        if let Some(accel) = &self.hw_accel {
            builder = builder.accel(accel);
        }

        if let Some(subtitle_probe_result) = subtitle_probe_result {
            builder = builder.subtitle(subtitle_probe_result);
        }

        if let Some(report_source_file) =
            self.channel_config
                .ffmpeg
                .reports_folder
                .as_ref()
                .map(|folder| {
                    PathBuf::from(folder)
                        .join(format!(".in-flight-{}.log", self.channel_config.number()))
                })
        {
            builder = builder.report_source(report_source_file);
        }

        let dossier = builder.build();
        if let Err(err) = dossier.write().await {
            log::error!("failed to save dossier: {err}");
        }
    }
}

async fn wait_for_stall(playlist_manager: &Mutex<PlaylistManager>) {
    loop {
        let last_progress = *playlist_manager.lock().await.last_progress();
        if OffsetDateTime::now_utc() - last_progress > STALL_THRESHOLD {
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn playout_location_to_pipeline(value: &WatermarkLocation) -> ffpipeline::input::WatermarkLocation {
    match value {
        WatermarkLocation::TopLeft => ffpipeline::input::WatermarkLocation::TopLeft,
        WatermarkLocation::TopCenter => ffpipeline::input::WatermarkLocation::TopCenter,
        WatermarkLocation::TopRight => ffpipeline::input::WatermarkLocation::TopRight,
        WatermarkLocation::CenterLeft => ffpipeline::input::WatermarkLocation::CenterLeft,
        WatermarkLocation::Center => ffpipeline::input::WatermarkLocation::Center,
        WatermarkLocation::CenterRight => ffpipeline::input::WatermarkLocation::CenterRight,
        WatermarkLocation::BottomLeft => ffpipeline::input::WatermarkLocation::BottomLeft,
        WatermarkLocation::BottomCenter => ffpipeline::input::WatermarkLocation::BottomCenter,
        WatermarkLocation::BottomRight => ffpipeline::input::WatermarkLocation::BottomRight,
    }
}

fn playout_graphics_kind_to_pipeline(
    layer: &GraphicsLayer,
    layer_index: usize,
) -> ffpipeline::input::GraphicsKind {
    use ersatztv_playout::playout::CanvasLayout;
    use ffpipeline::input::{
        CanvasLayout as PipelineCanvasLayout, GraphicsKind, MediaGraphicsOptions,
    };

    if let Some(GraphicsLayerKind::Canvas) = layer.kind {
        // location is required, so only warn for a non-default value
        let ignored = [
            (
                !matches!(layer.location, WatermarkLocation::TopLeft),
                "location",
            ),
            (layer.width_percent.is_some(), "width_percent"),
            (
                layer.within_source_content.is_some(),
                "within_source_content",
            ),
            (
                layer.horizontal_margin_percent.is_some(),
                "horizontal_margin_percent",
            ),
            (
                layer.vertical_margin_percent.is_some(),
                "vertical_margin_percent",
            ),
            (layer.opacity_percent.is_some(), "opacity_percent"),
            (layer.timing.is_some(), "timing"),
        ]
        .into_iter()
        .filter_map(|(present, name)| present.then_some(name))
        .collect::<Vec<_>>();
        if !ignored.is_empty() {
            log::warn!(
                "ignoring {} on canvas graphics layer {layer_index}",
                ignored.join(", ")
            );
        }

        return GraphicsKind::Canvas(match &layer.layout {
            None | Some(CanvasLayout::FullFrame) => PipelineCanvasLayout::FullFrame,
            Some(CanvasLayout::Region { origin }) => PipelineCanvasLayout::Region {
                origin: ffpipeline::overlay_filter::FramePoint {
                    x: origin.x,
                    y: origin.y,
                },
            },
        });
    }

    if layer.layout.is_some() {
        log::warn!("ignoring layout on media graphics layer {layer_index}");
    }

    GraphicsKind::Media(MediaGraphicsOptions {
        location: playout_location_to_pipeline(&layer.location),
        width_percent: layer.width_percent,
        within_source_content: layer.within_source_content,
        horizontal_margin_percent: layer.horizontal_margin_percent,
        vertical_margin_percent: layer.vertical_margin_percent,
        opacity_percent: layer.opacity_percent,
        timing: playout_timing_to_pipeline(layer.timing.as_ref()),
    })
}

fn playout_timing_to_pipeline(
    value: Option<&WatermarkTiming>,
) -> Option<ffpipeline::input::WatermarkTiming> {
    value.map(|timing| {
        let WatermarkTiming::Periodic {
            clock,
            frequency_ms,
            phase_offset_ms,
            disable_after_ms,
            fade_ms,
            hold_ms,
        } = timing;

        let clock = match clock {
            PeriodicClock::Content => ffpipeline::input::PeriodicClock::Content,
            PeriodicClock::Wall => ffpipeline::input::PeriodicClock::Wall,
        };

        let periodic_timing = ffpipeline::input::PeriodicTiming {
            clock,
            frequency_ms: *frequency_ms,
            phase_offset_ms: *phase_offset_ms,
            disable_after_ms: *disable_after_ms,
            fade_ms: *fade_ms,
            hold_ms: *hold_ms,
        };

        ffpipeline::input::WatermarkTiming::Periodic(periodic_timing)
    })
}

fn fallback_duration(configured: Duration, min_duration: Duration) -> Duration {
    if configured >= min_duration {
        return configured;
    }
    log::warn!(
        "fallback duration {}s is shorter than the dynamic source retry budget; using {}s",
        configured.as_secs_f64(),
        min_duration.as_secs_f64()
    );
    min_duration
}

fn fallback_item(
    start: OffsetDateTime,
    finish: OffsetDateTime,
    size: FrameSize,
    frame_rate: FrameRate,
    duration: Duration,
    background_image: Option<&str>,
    subtitle: Option<TrackSelection>,
) -> PlayoutItem {
    // lavfi defaults to 25fps, but the gop comes from the hinted rate; they must agree
    // for keyframes (and segments) to land on the 2s/4s grid
    let frame_rate = frame_rate.r_frame_rate;
    PlayoutItem {
        id: uuid::Uuid::new_v4().to_string(),
        start,
        finish,
        source: None,
        tracks: Some(PlayoutItemTracks {
            audio: Some(TrackSelection {
                source: Some(PlayoutItemSource::Lavfi {
                    params: String::from("anullsrc=channel_layout=stereo:sample_rate=48000"),
                    probe_hint: Some(ProbeHint {
                        video: Vec::new(),
                        audio: vec![AudioHint {
                            stream_index: 0,
                            codec: String::from("pcm_s16le"),
                            channels: 2,
                        }],
                        subtitle: Vec::new(),
                        format_name: Some(String::from("mpegts")),
                        duration_ms: Some(duration.as_millis() as u64),
                    }),
                }),
                stream_index: None,
            }),
            video: Some(TrackSelection {
                source: Some(match background_image {
                    Some(path) => PlayoutItemSource::Local {
                        path: path.to_owned(),
                        in_point_ms: None,
                        out_point_ms: None,
                        probe_hint: None,
                    },
                    None => PlayoutItemSource::Lavfi {
                        params: format!(
                            "color=c=black:s={}x{}:r={frame_rate}",
                            size.width, size.height
                        ),
                        probe_hint: Some(ProbeHint {
                            video: vec![VideoHint {
                                frame_rate: Some(frame_rate),
                                ..VideoHint::new(
                                    String::from("rawvideo"),
                                    size.width,
                                    size.height,
                                    String::from("yuv420p"),
                                )
                            }],
                            audio: Vec::new(),
                            subtitle: Vec::new(),
                            format_name: Some(String::from("mpegts")),
                            duration_ms: Some(duration.as_millis() as u64),
                        }),
                    },
                }),
                stream_index: None,
            }),
            subtitle,
        }),
        watermark: None,
        graphics: Vec::new(),
    }
}

fn error_card_track(path: String, duration: Duration) -> TrackSelection {
    TrackSelection {
        source: Some(PlayoutItemSource::Local {
            path,
            in_point_ms: None,
            out_point_ms: None,
            probe_hint: Some(ProbeHint {
                video: Vec::new(),
                audio: Vec::new(),
                subtitle: vec![SubtitleHint {
                    codec: String::from("ass"),
                    stream_index: 0,
                }],
                format_name: Some(String::from("ass")),
                duration_ms: Some(duration.as_millis() as u64),
            }),
        }),
        stream_index: None,
    }
}

fn target_frame_rate(normalization: &NormalizationConfig) -> Option<FrameRate> {
    normalization
        .video
        .frame_rate
        .as_deref()
        .and_then(FrameRate::parse_target)
}

fn stream_output_settings(
    normalization: &NormalizationConfig,
) -> (AudioOutputSettings, VideoOutputSettings) {
    let audio_norm = &normalization.audio;
    let video_norm = &normalization.video;

    let video_size = match (video_norm.width, video_norm.height) {
        (Some(width), Some(height)) => Some(FrameSize { width, height }),
        _ => None,
    };

    let audio = AudioOutputSettings {
        copy: (audio_norm.mode == StreamMode::Copy).then(|| {
            audio_norm
                .copy_formats
                .as_ref()
                .map_or_else(CopyPolicy::default, |formats| CopyPolicy {
                    formats: formats
                        .iter()
                        .map(|f| String::from(f.codec_name()))
                        .collect(),
                })
        }),
        transcode: AudioTranscodeSettings {
            format: audio_norm.format.clone().into(),
            bitrate: audio_norm.bitrate_kbps.map(Kbps),
            buffer: audio_norm.buffer_kbps.map(Kbps),
            channels: audio_norm.channels,
            sample_rate: audio_norm.sample_rate_hz.map(Hz),
            loudness: if audio_norm.normalize_loudness {
                Some(
                    audio_norm
                        .loudness
                        .as_ref()
                        .map(|l| l.into())
                        .unwrap_or_default(),
                )
            } else {
                None
            },
        },
    };

    let video = VideoOutputSettings {
        copy: (video_norm.mode == StreamMode::Copy).then(|| {
            video_norm
                .copy_formats
                .as_ref()
                .map_or_else(CopyPolicy::default, |formats| CopyPolicy {
                    formats: formats.iter().map(|&f| f.into()).collect(),
                })
        }),
        transcode: VideoTranscodeSettings {
            format: video_norm.format.into(),
            bit_depth: video_norm.bit_depth,
            bitrate: video_norm.bitrate_kbps.map(Kbps),
            buffer: video_norm.buffer_kbps.map(Kbps),
            size: video_size,
            scaling_mode: video_norm.scaling_mode.into(),
            deinterlace: video_norm.deinterlace,
            b_frames: video_norm.b_frames,
            filter_options: video_norm.filters.clone().into(),
        },
    };

    (audio, video)
}

/// Cached because cut files (commercials) play many times. A failed check returns `None` and
/// keeps the copy.
async fn input_start_blocker(
    cache: &mut HashMap<(String, u32), Option<InputStart>>,
    locator: &KeyframeLocator<'_>,
    key: (String, u32),
    item: &PlayoutItem,
) -> Option<CopyBlocker> {
    let input_start = match cache.get(&key) {
        Some(cached) => *cached,
        None => match locator.input_start().await {
            Ok(input_start) => {
                if cache.len() >= INPUT_START_CACHE_LIMIT {
                    cache.clear();
                }
                cache.insert(key, input_start);
                input_start
            }
            Err(e) => {
                log::warn!("failed to check how item {} starts: {e}", item.id);
                return None;
            }
        },
    };
    input_start.map_or(Some(CopyBlocker::NoKeyframes), |s| s.copy_blocker())
}

fn is_sub_frame(window: Duration, frame_rate: &FrameRate) -> bool {
    frame_rate.parsed_frame_rate > 0.0 && window.as_secs_f64() * frame_rate.parsed_frame_rate < 1.0
}

fn shortfall_end(
    start: OffsetDateTime,
    finish: OffsetDateTime,
    produced: time::Duration,
) -> Option<OffsetDateTime> {
    let reached = start + produced;
    (finish - reached > SHORTFALL_TOLERANCE).then_some(reached)
}

/// Without an out point, the source runs for the scheduled duration.
fn source_points_ms(item: &PlayoutItem, source: &PlayoutItemSource) -> (u64, u64) {
    let item_duration_ms = (item.finish - item.start).whole_milliseconds() as u64;
    match source {
        PlayoutItemSource::Local {
            in_point_ms,
            out_point_ms,
            ..
        }
        | PlayoutItemSource::Http {
            in_point_ms,
            out_point_ms,
            ..
        } => {
            let in_point = in_point_ms.unwrap_or(0);
            (
                in_point,
                out_point_ms.unwrap_or(in_point + item_duration_ms),
            )
        }
        _ => (0, item_duration_ms),
    }
}

fn source_is_live(source: &PlayoutItemSource) -> bool {
    matches!(
        source,
        PlayoutItemSource::Http {
            is_live: Some(true),
            ..
        } | PlayoutItemSource::Script {
            is_live: Some(true),
            ..
        } | PlayoutItemSource::Rtsp { .. }
            | PlayoutItemSource::Rtmp { .. }
    )
}

fn source_is_safe_to_reopen(source: &PlayoutItemSource) -> bool {
    match source {
        PlayoutItemSource::Local { .. } => true,
        PlayoutItemSource::Http { is_live, .. } => *is_live != Some(true),
        _ => false,
    }
}

fn supports_supplemental_frame_metadata_probe(source: &PlayoutItemSource) -> bool {
    source.probe_hint().is_none() && source_is_safe_to_reopen(source)
}

fn probe_hint_to_result(hint: &ProbeHint, path: String) -> ProbeResult {
    let video = hint.video.iter().map(|v| {
        ProbeResultStream::Video(Box::new(ProbeResultVideoStream {
            stream_index: v.stream_index,
            codec: v.codec.to_lowercase(),
            codec_type: CodecType::Video,
            dv_profile: v.dv_profile,
            profile: v.profile.clone().unwrap_or_default().to_lowercase(),
            height: Some(v.height),
            width: Some(v.width),
            pix_fmt: v.pix_fmt.clone(),
            color_params: ProbeResultColorParams {
                color_range: v.color_range.clone(),
                color_space: v.color_space.clone(),
                color_transfer: v.color_transfer.clone(),
                color_primaries: v.color_primaries.clone(),
                has_hdr10_metadata: v.has_hdr10_metadata.unwrap_or(false),
            },
            field_order: v.field_order.clone(),
            rotation: v.rotation,
            closed_captions: None,
            refs: None,
            frame_rate: v
                .frame_rate
                .as_deref()
                .map(FrameRate::parse)
                .unwrap_or_default(),
            sample_aspect_ratio: v.sample_aspect_ratio.clone(),
            display_aspect_ratio: v.display_aspect_ratio.clone(),
        }))
    });

    let audio = hint.audio.iter().map(|a| {
        ProbeResultStream::Audio(ProbeResultAudioStream {
            stream_index: a.stream_index,
            codec: a.codec.to_lowercase(),
            channels: a.channels,
        })
    });

    let subtitle = hint.subtitle.iter().map(|s| {
        ProbeResultStream::Video(Box::new(ProbeResultVideoStream {
            stream_index: s.stream_index,
            codec: s.codec.to_lowercase(),
            codec_type: CodecType::Subtitle,
            dv_profile: None,
            profile: String::new(),
            height: None,
            width: None,
            pix_fmt: String::new(),
            color_params: ProbeResultColorParams::default(),
            field_order: None,
            rotation: None,
            closed_captions: None,
            refs: None,
            frame_rate: FrameRate::default(),
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
        }))
    });

    ProbeResult {
        path,
        streams: video.chain(audio).chain(subtitle).collect(),
        duration: hint.duration_ms.map(Duration::from_millis),
        format_name: hint.format_name.clone().or(Some(String::from("mpegts"))),
    }
}

/// Runs on a blocking thread to overlap the `ffmpeg` queries, which it doesn't need.
pub fn probe_hw_accel(
    channel_config: &ChannelConfig,
) -> impl Future<Output = Option<ffpipeline::hw_accel::HardwareAccel>> + use<> {
    let channel_config = channel_config.clone();
    let span = tracing::Span::current();
    let task = tokio::task::spawn_blocking(move || {
        let _span = span.enter();
        channel_config
            .normalization
            .video
            .accel
            .as_ref()
            .and_then(|a| a.to_pipeline(&channel_config))
    });
    async move {
        task.await
            .inspect_err(|e| log::error!("hardware accel probe failed: {e}"))
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use ffpipeline::copy_decision::{CopyBlocker, CopyDecision, CopyDecisions};
    use ffpipeline::output_format::OutputFormat;
    use serde_json::json;
    use time::macros::datetime;

    use super::*;

    #[test]
    fn zero_state_seeks_into_an_item_that_started_earlier() {
        let start = datetime!(2026-01-01 12:00 UTC);
        let until = start + time::Duration::minutes(5);

        assert_eq!(
            ChannelSession::reseek_mid_item(ChannelSessionState::ZeroAndRealtime, start, until),
            ChannelSessionState::SeekAndRealtime
        );
        assert_eq!(
            ChannelSession::reseek_mid_item(ChannelSessionState::ZeroAndWorkAhead, start, until),
            ChannelSessionState::SeekAndWorkAhead
        );
    }

    #[test]
    fn zero_state_starts_an_item_at_the_schedule_position_at_zero() {
        let start = datetime!(2026-01-01 12:00 UTC);

        for state in [
            ChannelSessionState::ZeroAndRealtime,
            ChannelSessionState::ZeroAndWorkAhead,
            ChannelSessionState::SeekAndRealtime,
            ChannelSessionState::SeekAndWorkAhead,
        ] {
            assert_eq!(ChannelSession::reseek_mid_item(state, start, start), state);
        }
    }

    #[test]
    fn graphics_kind_and_layout_map_to_pipeline() {
        use ffpipeline::input::{CanvasLayout, GraphicsKind};
        let layer = |extra: serde_json::Value| -> GraphicsLayer {
            let mut value = json!({
                "source": {"source_type": "local", "path": "graphics.nut"},
                "location": "top_left"
            });
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value(value).unwrap()
        };

        for extra in [
            json!({}),
            json!({"kind": "media", "layout": {"mode": "full_frame"}}),
        ] {
            assert!(matches!(
                playout_graphics_kind_to_pipeline(&layer(extra), 0),
                GraphicsKind::Media(_)
            ));
        }
        for extra in [
            json!({"kind": "canvas"}),
            json!({"kind": "canvas", "layout": {"mode": "full_frame"}}),
        ] {
            assert!(matches!(
                playout_graphics_kind_to_pipeline(&layer(extra), 0),
                GraphicsKind::Canvas(CanvasLayout::FullFrame)
            ));
        }
        let region = layer(json!({
            "kind": "canvas",
            "layout": {"mode": "region", "origin": {"x": 80, "y": 40}}
        }));
        let GraphicsKind::Canvas(CanvasLayout::Region { origin }) =
            playout_graphics_kind_to_pipeline(&region, 0)
        else {
            panic!("expected region canvas");
        };
        assert_eq!((origin.x, origin.y), (80, 40));
    }

    fn hinted_input(track: Option<&TrackSelection>, duration: Duration) -> ProbedInput {
        let source = track.and_then(|t| t.source.as_ref()).expect("no source");
        let input_source = match source {
            PlayoutItemSource::Local { path, .. } => {
                InputSource::Local(LocalInputSource { path: path.clone() })
            }
            PlayoutItemSource::Lavfi { params, .. } => InputSource::Lavfi(LavfiInputSource {
                params: params.clone(),
            }),
            other => panic!("unexpected fallback source {other:?}"),
        };
        let hint = source
            .probe_hint()
            .expect("fallback sources carry probe hints");
        ProbedInput {
            probe_result: probe_hint_to_result(hint, input_source.input_path().unwrap()),
            input_source,
            in_point: Duration::ZERO,
            out_point: duration,
            stream_index: None,
        }
    }

    #[test]
    fn fallback_duration_is_at_least_the_retry_budget() {
        let minute = Duration::from_mins(1);
        assert_eq!(fallback_duration(minute, Duration::ZERO), minute);
        assert_eq!(fallback_duration(minute, Duration::from_secs(25)), minute);
        assert_eq!(
            fallback_duration(Duration::from_secs(10), Duration::from_secs(25)),
            Duration::from_secs(25)
        );
    }

    /// Copied lavfi streams mux as `bin_data` and ffmpeg exits 0, so a copied fallback is a
    /// dead stream with no second fallback.
    #[test]
    fn fallback_card_transcodes_on_copy_channel() {
        let normalization: NormalizationConfig = serde_json::from_value(json!({
            "audio": { "mode": "copy" },
            "video": { "mode": "copy" }
        }))
        .unwrap();
        let (audio, video) = stream_output_settings(&normalization);
        assert!(audio.copy.is_some() && video.copy.is_some());

        let start = datetime!(2026-01-01 12:00 UTC);
        let duration = Duration::from_mins(1);
        let item = fallback_item(
            start,
            start + duration,
            FrameSize {
                width: 1920,
                height: 1080,
            },
            FrameRate::default(),
            duration,
            None,
            Some(error_card_track(String::from("fallback.ass"), duration)),
        );
        let tracks = item.tracks.as_ref().unwrap();
        let input = InputSettings {
            start,
            playout_offset: Duration::ZERO,
            audio_input: hinted_input(tracks.audio.as_ref(), duration),
            video_input: hinted_input(tracks.video.as_ref(), duration),
            subtitle_input: Some(hinted_input(tracks.subtitle.as_ref(), duration)),
            graphics_inputs: Vec::new(),
            channel_number: None,
            video_copy_seek: None,
            video_copy_blockers: Vec::new(),
        };
        let output = OutputSettings {
            audio,
            video,
            accel: None,
            format: OutputFormat::Hls {
                playlist: String::from("ffmpeg.m3u8"),
                segment_template: String::from("live%06d.ts"),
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

        let mut pipeline =
            pipeline::generate_pipeline(&FfmpegInfo::software_defaults(), input, output).unwrap();
        assert_eq!(
            pipeline.copy_decisions(),
            &CopyDecisions {
                video: Some(CopyDecision::Transcode(vec![
                    CopyBlocker::GeneratedSource,
                    CopyBlocker::CodecNotAllowed(String::from("rawvideo")),
                    CopyBlocker::BurnedSubtitle,
                ])),
                audio: Some(CopyDecision::Transcode(vec![
                    CopyBlocker::GeneratedSource,
                    CopyBlocker::CodecNotAllowed(String::from("pcm_s16le")),
                ])),
            }
        );

        pipeline.optimize().unwrap();
        let args = pipeline.args();
        for (option, value) in [("-vcodec", "libx264"), ("-acodec", "aac")] {
            let index = args.iter().rposition(|a| a == option).expect(option);
            assert_eq!(args[index + 1], value, "{args:?}");
        }
        assert!(
            args.iter().any(|a| a.contains("subtitles=")),
            "error card is not burned in: {args:?}"
        );
    }

    #[test]
    fn windows_under_one_frame_are_sub_frame() {
        let ntsc = FrameRate::parse("30000/1001");
        assert!(is_sub_frame(Duration::from_millis(33), &ntsc));
        assert!(!is_sub_frame(Duration::from_millis(34), &ntsc));

        let film = FrameRate::parse("24");
        assert!(is_sub_frame(Duration::from_millis(41), &film));
        assert!(!is_sub_frame(Duration::from_millis(42), &film));

        assert!(is_sub_frame(Duration::ZERO, &film));
        assert!(!is_sub_frame(Duration::ZERO, &FrameRate::parse("0")));
    }

    #[test]
    fn shortfall_within_tolerance_is_ignored() {
        let start = datetime!(2026-01-01 12:00 UTC);
        let finish = start + Duration::from_secs(44);

        assert_eq!(
            shortfall_end(start, finish, time::Duration::seconds_f64(43.9)),
            None
        );
        assert_eq!(
            shortfall_end(start, finish, time::Duration::seconds(20)),
            Some(start + time::Duration::seconds(20))
        );
    }

    #[test]
    fn stream_output_settings_maps_modes() {
        let transcode: NormalizationConfig = serde_json::from_value(json!({
            "audio": {},
            "video": {}
        }))
        .unwrap();
        let (audio, video) = stream_output_settings(&transcode);
        assert_eq!((audio.copy, video.copy), (None, None));

        let default_copy: NormalizationConfig = serde_json::from_value(json!({
            "audio": { "mode": "copy" },
            "video": { "mode": "copy" }
        }))
        .unwrap();
        let (audio, video) = stream_output_settings(&default_copy);
        assert_eq!(audio.copy, Some(CopyPolicy::default()));
        assert_eq!(video.copy, Some(CopyPolicy::default()));

        let listed_copy: NormalizationConfig = serde_json::from_value(json!({
            "audio": { "mode": "copy", "copy_formats": ["eac3", "mp2"] },
            "video": { "mode": "copy", "copy_formats": ["mpeg2video"], "format": "hevc" }
        }))
        .unwrap();
        let (audio, video) = stream_output_settings(&listed_copy);
        assert_eq!(
            audio.copy,
            Some(CopyPolicy {
                formats: vec![String::from("eac3"), String::from("mp2")]
            })
        );
        assert_eq!(
            video.copy,
            Some(CopyPolicy {
                formats: vec![ffpipeline::pipeline::VideoFormat::Mpeg2Video]
            })
        );
        assert_eq!(
            video.transcode.format,
            ffpipeline::pipeline::EncodeFormat::Hevc
        );
    }

    #[test]
    fn fallback_uses_background_image_as_video() {
        let start = datetime!(2026-01-01 12:00 UTC);
        let item = fallback_item(
            start,
            start + Duration::from_mins(1),
            FrameSize {
                width: 1920,
                height: 1080,
            },
            FrameRate::default(),
            Duration::from_mins(1),
            Some("/config/background.png"),
            None,
        );
        let tracks = item.tracks.unwrap();
        let Some(PlayoutItemSource::Local {
            path,
            probe_hint: None,
            ..
        }) = tracks.video.unwrap().source
        else {
            panic!("fallback video should be the unhinted local image")
        };
        assert_eq!(path, "/config/background.png");
        assert!(matches!(
            tracks.audio.unwrap().source,
            Some(PlayoutItemSource::Lavfi { .. })
        ));
    }

    #[test]
    fn fallback_video_rate_matches_hint() {
        let start = datetime!(2026-01-01 12:00 UTC);
        for (frame_rate, expected) in [
            (FrameRate::default(), "24"),
            (FrameRate::parse_target("30000/1001").unwrap(), "30000/1001"),
        ] {
            let item = fallback_item(
                start,
                start + Duration::from_mins(1),
                FrameSize {
                    width: 1920,
                    height: 1080,
                },
                frame_rate,
                Duration::from_mins(1),
                None,
                None,
            );
            let video = item.tracks.unwrap().video.unwrap().source.unwrap();
            let PlayoutItemSource::Lavfi {
                params,
                probe_hint: Some(hint),
            } = video
            else {
                panic!("fallback video should be hinted lavfi")
            };
            let rate = hint.video[0].frame_rate.clone().expect("hinted frame rate");
            assert_eq!(rate, expected);
            assert!(params.ends_with(&format!(":r={rate}")));
        }
    }

    #[test]
    fn source_safety_skips_hints_live_and_one_shot_sources() {
        let hint = ProbeHint {
            duration_ms: Some(60_000),
            format_name: Some(String::from("matroska")),
            video: vec![],
            audio: vec![],
            subtitle: vec![],
        };
        let local_unhinted = PlayoutItemSource::Local {
            path: String::from("/tmp/movie.mkv"),
            in_point_ms: None,
            out_point_ms: None,
            probe_hint: None,
        };
        let local_hinted = PlayoutItemSource::Local {
            path: String::from("/tmp/movie.mkv"),
            in_point_ms: None,
            out_point_ms: None,
            probe_hint: Some(hint.clone()),
        };
        let http_vod = PlayoutItemSource::Http {
            uri: String::from("http://example.com/movie.mkv"),
            is_live: Some(false),
            in_point_ms: None,
            out_point_ms: None,
            headers: None,
            user_agent: None,
            timeout_us: None,
            reconnect: None,
            reconnect_delay_max: None,
            keep_alive: None,
            probe_hint: None,
        };
        let http_live = PlayoutItemSource::Http {
            uri: String::from("http://example.com/live.ts"),
            is_live: Some(true),
            in_point_ms: None,
            out_point_ms: None,
            headers: None,
            user_agent: None,
            timeout_us: None,
            reconnect: None,
            reconnect_delay_max: None,
            keep_alive: None,
            probe_hint: None,
        };
        let http_hinted = PlayoutItemSource::Http {
            uri: String::from("http://example.com/movie.mkv"),
            is_live: Some(false),
            in_point_ms: None,
            out_point_ms: None,
            headers: None,
            user_agent: None,
            timeout_us: None,
            reconnect: None,
            reconnect_delay_max: None,
            keep_alive: None,
            probe_hint: Some(hint),
        };
        let script = PlayoutItemSource::Script {
            command: String::from("yt-dlp"),
            args: vec![],
            is_live: Some(false),
            probe_hint: None,
        };
        let rtsp = PlayoutItemSource::Rtsp {
            uri: String::from("rtsp://example.com/stream"),
            timeout_us: None,
            probe_hint: None,
        };
        let rtmp = PlayoutItemSource::Rtmp {
            uri: String::from("rtmp://example.com/live/stream"),
            timeout_us: None,
            probe_hint: None,
        };

        assert!(source_is_live(&rtsp));
        assert!(source_is_live(&rtmp));
        assert!(supports_supplemental_frame_metadata_probe(&local_unhinted));
        assert!(supports_supplemental_frame_metadata_probe(&http_vod));
        assert!(!supports_supplemental_frame_metadata_probe(&local_hinted));
        assert!(!supports_supplemental_frame_metadata_probe(&http_hinted));
        assert!(!supports_supplemental_frame_metadata_probe(&http_live));
        assert!(!supports_supplemental_frame_metadata_probe(&script));
        assert!(!supports_supplemental_frame_metadata_probe(&rtsp));

        assert!(source_is_safe_to_reopen(&local_hinted));
        assert!(source_is_safe_to_reopen(&http_hinted));
        assert!(!source_is_safe_to_reopen(&http_live));
        assert!(!source_is_safe_to_reopen(&script));
        assert!(!source_is_safe_to_reopen(&rtsp));
        assert!(!source_is_safe_to_reopen(&rtmp));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn frame_metadata_probe_state_respects_hints_selection_and_unsupported_sticky_skip() {
        use std::os::unix::fs::PermissionsExt;

        use ffpipeline::accel::qsv::Qsv;
        use ffpipeline::capabilities::qsv::QsvCapabilities;
        use ffpipeline::ffmpeg_info::FfmpegCapabilities;
        use ffpipeline::hw_accel::HardwareAccel;
        use ffpipeline::output_settings::CopyPolicy;
        use ffpipeline::pipeline::{EncodeFormat, VideoFormat};
        use ffpipeline::probe::{
            CodecType, ProbeResultAudioStream, ProbeResultColorParams, ProbeResultVideoStream,
        };

        let dir = tempfile::tempdir().unwrap();
        let write_stub = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        let conservative = FfmpegInfo::software_defaults().with_encoder("h264_qsv");
        let pinned = conservative
            .clone()
            .with_capabilities(FfmpegCapabilities::all());

        let mut qsv_encoders = HashMap::new();
        qsv_encoders.insert(VideoFormat::H264, vec![8]);
        let qsv = HardwareAccel::Qsv(Qsv {
            capabilities: QsvCapabilities::test_with_encoders(qsv_encoders, Some((2, 17))),
        });

        let make_video = |stream_index: u32, codec: &str| ProbeResultVideoStream {
            stream_index,
            codec: String::from(codec),
            codec_type: CodecType::Video,
            dv_profile: None,
            profile: String::from("main"),
            height: Some(1080),
            width: Some(1920),
            frame_rate: FrameRate::default(),
            sample_aspect_ratio: Some(String::from("1:1")),
            display_aspect_ratio: Some(String::from("16:9")),
            pix_fmt: String::from("yuv420p"),
            color_params: ProbeResultColorParams::default(),
            field_order: None,
            rotation: Some(0),
            closed_captions: None,
            refs: None,
        };

        let make_inputs = |videos: Vec<ProbeResultVideoStream>, selected: u32| {
            let mut streams: Vec<ProbeResultStream> = videos
                .into_iter()
                .map(|v| ProbeResultStream::Video(Box::new(v)))
                .collect();
            streams.push(ProbeResultStream::Audio(ProbeResultAudioStream {
                stream_index: 10,
                codec: String::from("aac"),
                channels: 2,
            }));
            let probe = ProbeResult {
                path: String::from("/tmp/movie.mkv"),
                format_name: Some(String::from("matroska")),
                duration: Some(Duration::from_secs(60)),
                streams,
            };
            let source = InputSource::Local(LocalInputSource {
                path: String::from("/tmp/movie.mkv"),
            });
            InputSettings {
                start: datetime!(2026-01-01 12:00 UTC),
                playout_offset: Duration::ZERO,
                audio_input: ProbedInput {
                    input_source: source.clone(),
                    in_point: Duration::ZERO,
                    out_point: Duration::from_secs(60),
                    probe_result: probe.clone(),
                    stream_index: Some(10),
                },
                video_input: ProbedInput {
                    input_source: source,
                    in_point: Duration::from_secs(5),
                    out_point: Duration::from_secs(60),
                    probe_result: probe,
                    stream_index: Some(selected),
                },
                subtitle_input: None,
                graphics_inputs: Vec::new(),
                channel_number: None,
                video_copy_seek: None,
                video_copy_blockers: Vec::new(),
            }
        };

        let make_output = |accel: Option<HardwareAccel>, copy: Option<CopyPolicy<VideoFormat>>| {
            let norm: NormalizationConfig =
                serde_json::from_value(json!({ "audio": {}, "video": {} })).unwrap();
            let (audio, mut video) = stream_output_settings(&norm);
            video.copy = copy;
            video.transcode.format = EncodeFormat::H264;
            OutputSettings {
                audio,
                video,
                accel,
                format: ffpipeline::output_format::OutputFormat::Hls {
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
            }
        };

        let local_unhinted = PlayoutItemSource::Local {
            path: String::from("/tmp/movie.mkv"),
            in_point_ms: None,
            out_point_ms: None,
            probe_hint: None,
        };
        let local_hinted = PlayoutItemSource::Local {
            path: String::from("/tmp/movie.mkv"),
            in_point_ms: None,
            out_point_ms: None,
            probe_hint: Some(ProbeHint {
                duration_ms: Some(60_000),
                format_name: Some(String::from("matroska")),
                video: vec![],
                audio: vec![],
                subtitle: vec![],
            }),
        };

        let call_log = dir.path().join("calls.log");
        let recording_stub = write_stub(
            "ffprobe-record",
            &format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\necho '{{\"streams\":[{{\"closed_captions\":1}}]}}'\n",
                call_log.display()
            ),
        );
        let deps = probe::ProbeDeps {
            ffprobe_path: &recording_stub,
            ffmpeg_path: &recording_stub,
        };
        let mut state = FrameMetadataProbeState::default();

        let mut hinted_in = make_inputs(vec![make_video(0, "hevc")], 0);
        state
            .fill_missing(
                &deps,
                &conservative,
                &local_hinted,
                &mut hinted_in,
                &make_output(Some(qsv.clone()), None),
            )
            .await;

        let mut copy_in = make_inputs(vec![make_video(0, "hevc")], 0);
        state
            .fill_missing(
                &deps,
                &conservative,
                &local_unhinted,
                &mut copy_in,
                &make_output(
                    Some(qsv.clone()),
                    Some(CopyPolicy {
                        formats: vec![VideoFormat::Hevc],
                    }),
                ),
            )
            .await;

        // conservative QSV MPEG-2 is full software
        let mut mpeg2_in = make_inputs(vec![make_video(0, "mpeg2video")], 0);
        state
            .fill_missing(
                &deps,
                &conservative,
                &local_unhinted,
                &mut mpeg2_in,
                &make_output(Some(qsv.clone()), None),
            )
            .await;

        let mut full_in = make_inputs(vec![make_video(0, "hevc")], 0);
        state
            .fill_missing(
                &deps,
                &pinned,
                &local_unhinted,
                &mut full_in,
                &make_output(Some(qsv.clone()), None),
            )
            .await;

        assert!(!call_log.exists(), "skipped paths must not invoke ffprobe");

        let mut multi_in = make_inputs(vec![make_video(0, "hevc"), make_video(2, "hevc")], 2);
        state
            .fill_missing(
                &deps,
                &conservative,
                &local_unhinted,
                &mut multi_in,
                &make_output(Some(qsv.clone()), None),
            )
            .await;
        let lines: Vec<String> = std::fs::read_to_string(&call_log)
            .unwrap()
            .lines()
            .map(String::from)
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("-select_streams 2"), "{lines:?}");
        assert!(
            lines[0].contains("-read_intervals %+#60,5.000%+#60"),
            "{lines:?}"
        );
        let unselected = match &multi_in.video_input.probe_result.streams[0] {
            ProbeResultStream::Video(v) => v,
            _ => unreachable!(),
        };
        let selected = match &multi_in.video_input.probe_result.streams[1] {
            ProbeResultStream::Video(v) => v,
            _ => unreachable!(),
        };
        assert_eq!(unselected.closed_captions, None);
        assert_eq!(selected.closed_captions, Some(true));

        let unsup_log = dir.path().join("unsup.log");
        let unsup_stub = write_stub(
            "ffprobe-unsup",
            &format!(
                "#!/bin/sh\necho call >> '{}'\necho \"Unrecognized option 'analyze_frames'.\" >&2\nexit 1\n",
                unsup_log.display()
            ),
        );
        let unsup_deps = probe::ProbeDeps {
            ffprobe_path: &unsup_stub,
            ffmpeg_path: &unsup_stub,
        };
        let mut unsup_state = FrameMetadataProbeState::default();
        for _ in 0..2 {
            let mut input = make_inputs(vec![make_video(0, "hevc")], 0);
            unsup_state
                .fill_missing(
                    &unsup_deps,
                    &conservative,
                    &local_unhinted,
                    &mut input,
                    &make_output(Some(qsv.clone()), None),
                )
                .await;
        }
        assert!(unsup_state.unsupported);
        assert_eq!(
            std::fs::read_to_string(&unsup_log).unwrap().lines().count(),
            1
        );

        let flaky_log = dir.path().join("flaky.log");
        let flaky_stub = write_stub(
            "ffprobe-flaky",
            &format!(
                "#!/bin/sh\necho call >> '{0}'\nif [ \"$(wc -l < '{0}')\" -eq 1 ]; then\n  echo 'Invalid data' >&2\n  exit 1\nfi\necho '{{\"streams\":[{{\"closed_captions\":0}}]}}'\n",
                flaky_log.display()
            ),
        );
        let flaky_deps = probe::ProbeDeps {
            ffprobe_path: &flaky_stub,
            ffmpeg_path: &flaky_stub,
        };
        let mut flaky_state = FrameMetadataProbeState::default();
        let mut first = make_inputs(vec![make_video(0, "hevc")], 0);
        flaky_state
            .fill_missing(
                &flaky_deps,
                &conservative,
                &local_unhinted,
                &mut first,
                &make_output(Some(qsv.clone()), None),
            )
            .await;
        assert!(!flaky_state.unsupported);

        let mut second = make_inputs(vec![make_video(0, "hevc")], 0);
        flaky_state
            .fill_missing(
                &flaky_deps,
                &conservative,
                &local_unhinted,
                &mut second,
                &make_output(Some(qsv), None),
            )
            .await;
        assert_eq!(
            std::fs::read_to_string(&flaky_log).unwrap().lines().count(),
            2
        );
        let second_video = match &second.video_input.probe_result.streams[0] {
            ProbeResultStream::Video(v) => v,
            _ => unreachable!(),
        };
        assert_eq!(second_video.closed_captions, Some(false));
    }
}
