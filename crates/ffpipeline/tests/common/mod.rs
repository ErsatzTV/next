use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ffpipeline::copy_decision::{CopyDecision, CopyDecisions};
use ffpipeline::ffmpeg_info::{FfmpegInfo, KnownHardwareAccel};
use ffpipeline::frame_rate::FrameRate;
use ffpipeline::frame_size::FrameSize;
use ffpipeline::hw_accel::{HardwareAccel, HwAccel};
use ffpipeline::input::{
    CanvasLayout, GraphicsKind, InputSettings, InputSource, LavfiInputSource, LocalInputSource,
    MediaGraphicsOptions, ProbedInput, WatermarkInput, WatermarkLocation, WatermarkTiming,
};
use ffpipeline::output_format::OutputFormat;
use ffpipeline::output_settings::{
    AudioLoudnessSettings, AudioOutputSettings, AudioTranscodeSettings, CopyPolicy, OutputSettings,
    ScalingMode, SubtitleMode, VideoFilterOptions, VideoOutputSettings, VideoTranscodeSettings,
};
use ffpipeline::overlay_filter::FramePoint;
use ffpipeline::pipeline::{
    AudioFormat, EncodeFormat, Hz, Kbps, Pipeline, PixelFormat, SEGMENT_SECONDS, VideoFormat,
    generate_pipeline,
};
use ffpipeline::probe::{
    FrameMetadataProbeOutcome, ProbeDeps, ProbeResult, ProbeResultAudioStream, ProbeResultStream,
    ProbeResultVideoStream, Probeable, needs_frame_metadata_probe, probe_stream_frame_metadata,
};
use time::OffsetDateTime;
use tokio::sync::OnceCell;

pub mod copy_seek;
pub mod fixtures;
pub mod media;
pub mod shared;

static TEST_ENV: OnceCell<Option<TestEnv>> = OnceCell::const_new();
static HARDWARE_ACCEL: OnceCell<Option<HardwareAccel>> = OnceCell::const_new();

pub struct TestEnv {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub ffmpeg_info: FfmpegInfo,
    pub disabled_filters: Vec<String>,
}

#[allow(dead_code)]
pub struct TestCase {
    pub fixture_name: &'static str,
    /// `None`: audio comes from `fixture_name`
    pub audio_source: Option<TestAudioSource>,
    pub subtitle_fixture: Option<&'static str>,
    /// Embedded subtitle stream index; `None` picks the first image subtitle
    pub subtitle_stream: Option<u32>,
    pub params: TestOutputParams,
    pub expected_video_codec: String,
    pub expected_video_size: FrameSize,
    pub expected_audio_codec: String,
    pub expected_copy: CopyDecisions,
    /// Output pixel that a burned-in subtitle must make white
    pub burned_point: Option<(u32, u32)>,
    /// Color that burned-in text must show in the bottom quarter of the frame
    pub text_color: Option<[u8; 3]>,
    pub check_av_alignment: bool,
    /// Checks start/end A/V alignment and expected video duration across all segments
    pub check_av_end_alignment: Option<Duration>,
    /// Checks every HLS segment, not just the first, for keyframe-aligned cuts
    pub check_segments: bool,
    /// The output must cover the whole duration with the default watermark on every frame
    pub check_watermark_persists: bool,
    /// Tones (Hz) each output channel must carry, in channel order. The other listed
    /// tones must be absent.
    pub channel_tones: Option<&'static [&'static [u32]]>,
}

#[allow(dead_code)]
pub enum TestAudioSource {
    Fixture(&'static str),
    Lavfi(&'static str),
}

#[allow(dead_code)]
#[derive(Clone)]
pub struct TestWatermark {
    pub fixture_name: &'static str,
    pub location: WatermarkLocation,
    pub width_percent: Option<f32>,
    pub opacity_percent: Option<f32>,
    pub timing: Option<WatermarkTiming>,
}

impl Default for TestWatermark {
    fn default() -> Self {
        Self {
            fixture_name: "watermark.png",
            location: WatermarkLocation::TopLeft,
            width_percent: Some(10.0),
            opacity_percent: Some(90.0),
            timing: None,
        }
    }
}

/// During a media check, records go to `media::capture` so only failing checks show them.
struct CaptureLogger(env_logger::Logger);

impl log::Log for CaptureLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        // ffpipeline logs some planning failures and carries on, and the output can still pass
        // every check, so fail the test here instead
        if record.level() == log::Level::Error && record.target().starts_with("ffpipeline") {
            panic!("[{}] {}", record.target(), record.args());
        }
        if !self.0.matches(record) {
            return;
        }
        let line = format!("[{} {}] {}", record.level(), record.target(), record.args());
        if !media::capture(line) {
            self.0.log(record);
        }
    }

    fn flush(&self) {
        self.0.flush();
    }
}

pub async fn test_env() -> Option<&'static TestEnv> {
    TEST_ENV
        .get_or_init(|| async {
            let logger =
                env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
                    .is_test(true)
                    .build();
            let max_level = logger.filter().max(log::LevelFilter::Error);
            if log::set_boxed_logger(Box::new(CaptureLogger(logger))).is_ok() {
                log::set_max_level(max_level);
            }

            let disabled_filters: Vec<String> = std::env::var("ETV_TEST_DISABLED_FILTERS")
                .ok()
                .map(|v| {
                    v.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();

            let (ffmpeg, ffprobe) = find_binaries().expect("ffmpeg/ffprobe not found");
            let mut ffmpeg_info =
                FfmpegInfo::load_all_filter_options(&ffmpeg, &disabled_filters, &[])
                    .await
                    .expect("failed to load ffmpeg info");
            if let Ok(raw) = std::env::var("ETV_TEST_FFMPEG_CAPABILITIES") {
                let override_caps = parse_test_capabilities_override(&raw);
                log::info!("ETV_TEST_FFMPEG_CAPABILITIES={raw:?} active");
                ffmpeg_info = ffmpeg_info.with_capabilities(override_caps);
            }
            Some(TestEnv {
                ffmpeg,
                ffprobe,
                ffmpeg_info,
                disabled_filters,
            })
        })
        .await
        .as_ref()
}

fn parse_test_capabilities_override(raw: &str) -> ffpipeline::ffmpeg_info::FfmpegCapabilities {
    use ffpipeline::ffmpeg_info::FfmpegCapabilities;

    let trimmed = raw.trim();
    match trimmed {
        "all" => FfmpegCapabilities::all(),
        "conservative" | "none" => FfmpegCapabilities::conservative(),
        _ => {
            let names: Vec<&str> = trimmed
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            let (caps, unknown) = FfmpegCapabilities::from_names(names);
            assert!(
                unknown.is_empty(),
                "ETV_TEST_FFMPEG_CAPABILITIES contains unknown capability names: {unknown:?}"
            );
            caps
        }
    }
}

/// Each hardware suite is its own test binary, so one cached accel per process is enough.
/// Panics rather than skipping so a suite can't pass without touching the hardware.
#[allow(dead_code)]
pub async fn hardware_accel(
    known: KnownHardwareAccel,
    probe: fn() -> Option<HardwareAccel>,
) -> Option<HardwareAccel> {
    let env = test_env().await?;
    assert!(
        env.ffmpeg_info.has_hw_accel(&known),
        "{known} not available in ffmpeg"
    );
    let accel = HARDWARE_ACCEL.get_or_init(|| async { probe() }).await;
    let accel = accel.clone().unwrap_or_else(|| {
        panic!("no usable {known} device found, or it reported no capabilities")
    });
    Some(accel)
}

/// Returns the pipeline args so accel-specific tests can assert which filters were chosen.
pub async fn run_test_case(test_env: &TestEnv, mut test_case: TestCase) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let shader_cache = dir.path().join("libplacebo");
    std::fs::create_dir(&shader_cache).unwrap();
    test_case.params.filter_options.libplacebo.shader_cache = Some(shader_cache);
    let source = fixture_path(test_case.fixture_name);
    let mut probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &source).await;
    if let Some(sar) = test_case.params.probe_sar {
        for stream in &mut probe.streams {
            if let ProbeResultStream::Video(v) = stream {
                v.sample_aspect_ratio = Some(sar.to_owned());
                v.display_aspect_ratio = None;
            }
        }
    }
    let source_frame_rate = probe_avg_frame_rate(&test_env.ffprobe, &source).await;

    let accel = test_case.params.accel.clone();
    let deinterlace = test_case.params.deinterlace;
    let b_frames = test_case.params.b_frames;
    let video_format = test_case.params.video_format;
    let bit_depth = test_case.params.bit_depth;
    let video_size = test_case.params.video_size;
    let scaling_mode = test_case.params.scaling_mode;
    let disabled_filters = std::mem::take(&mut test_case.params.disabled_filters);
    let mut source_video = probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Video(v) => Some(v.clone()),
            _ => None,
        })
        .expect("no video stream found in source");
    let video_copied = test_case.expected_copy.video == Some(CopyDecision::Copy);
    let audio_copied = test_case.expected_copy.audio == Some(CopyDecision::Copy);
    // copied video keeps the source HDR, so skip the SDR check
    let source_is_hdr =
        !video_copied && (source_video.color_params.is_hdr() || source_video.dv_profile == Some(5));
    let frame_rate_normalized = test_case.params.frame_rate.is_some();
    // without frame rate normalization, output must keep the source frame rate
    let expected_frame_rate = test_case
        .params
        .frame_rate
        .clone()
        .unwrap_or(source_frame_rate);
    let watermark = match test_case.params.watermark.take() {
        Some(watermark) => Some(build_watermark_input(test_env, &watermark).await),
        None => None,
    };
    let has_watermark = watermark.is_some();
    let duration = test_case.params.duration;
    let in_point = test_case.params.in_point;
    let mut input = build_input(&source, probe, duration, watermark);
    if let Some(audio_source) = &test_case.audio_source {
        input.audio_input = build_audio_input(test_env, audio_source, duration).await;
    }
    for item in [&mut input.video_input, &mut input.audio_input] {
        item.in_point += in_point;
        item.out_point += in_point;
    }
    if let Some(subtitle_fixture) = test_case.subtitle_fixture {
        let path = fixture_path(subtitle_fixture);
        let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &path).await;
        let mut subtitle_input = local_input(&path, probe, duration);
        subtitle_input.in_point += in_point;
        subtitle_input.out_point += in_point;
        // embedded tracks are only selected by index
        if subtitle_fixture == test_case.fixture_name {
            subtitle_input.stream_index = test_case.subtitle_stream.or_else(|| {
                subtitle_input
                    .probe_result
                    .streams
                    .iter()
                    .find_map(|s| match s {
                        ProbeResultStream::Video(v) if v.is_subtitle_image() => {
                            Some(v.stream_index)
                        }
                        _ => None,
                    })
            });
        }
        input.subtitle_input = Some(subtitle_input);
    }
    let output = build_output(dir.path(), test_case.params);

    let ffmpeg_info = if disabled_filters.is_empty() {
        Cow::Borrowed(&test_env.ffmpeg_info)
    } else {
        let mut all_disabled = test_env.disabled_filters.clone();
        all_disabled.extend(disabled_filters.iter().map(|f| f.to_string()));
        let accel = output.accel.as_ref().and_then(|a| a.known_accel());
        Cow::Owned(load_ffmpeg_info(&test_env.ffmpeg, &all_disabled, accel).await)
    };

    if let Some(stream_index) = needs_frame_metadata_probe(&ffmpeg_info, &input, &output) {
        let deps = ProbeDeps {
            ffmpeg_path: &test_env.ffmpeg,
            ffprobe_path: &test_env.ffprobe,
        };
        if let FrameMetadataProbeOutcome::Probed(meta) = probe_stream_frame_metadata(
            &deps,
            &input.video_input.input_source,
            stream_index,
            input.video_input.in_point,
        )
        .await
        {
            source_video.closed_captions = source_video.closed_captions.or(meta.closed_captions);
            source_video.refs = source_video.refs.or(meta.refs);
            for stream in &mut input.video_input.probe_result.streams {
                if let ProbeResultStream::Video(v) = stream
                    && v.stream_index == stream_index
                {
                    v.closed_captions = v.closed_captions.or(meta.closed_captions);
                    v.refs = v.refs.or(meta.refs);
                }
            }
        }
    }

    let has_loudnorm = output.audio.transcode.loudness.is_some();
    let distinct_audio_input = input_has_distinct_audio(&input);
    let audio_reopens_on_fixed_qsv = input_audio_reopens_on_fixed_qsv(&input);

    let mut pipeline = generate_pipeline(&ffmpeg_info, input, output).unwrap();
    assert_eq!(
        pipeline.copy_decisions(),
        &test_case.expected_copy,
        "unexpected copy decisions"
    );
    pipeline.optimize().unwrap();
    prescale_still_images(test_env, &mut pipeline, &dir.path().join("cache")).await;
    let args: Vec<String> = pipeline.args().iter().map(|a| a.to_string()).collect();
    assert_stream_copy(&args, "-vcodec", video_copied);
    assert_stream_copy(&args, "-acodec", audio_copied);
    assert_shortest_video_buf_duration(
        &ffmpeg_info,
        accel.as_ref(),
        &source_video,
        video_copied,
        audio_copied,
        has_loudnorm,
        distinct_audio_input,
        audio_reopens_on_fixed_qsv,
        &args,
    );
    let cmd = args.join(" ");
    for filter in disabled_filters {
        assert!(
            !cmd.contains(filter),
            "disabled filter {filter} is still in the pipeline"
        );
    }

    let (success, stderr) = run_ffmpeg_pipeline(&test_env.ffmpeg, &pipeline).await;
    assert!(success, "ffmpeg failed:\n{stderr}");

    if let Some(accel) = &accel {
        assert_accel_usage(
            &ffmpeg_info,
            accel,
            &source_video,
            source_is_hdr,
            (!video_copied).then_some(video_format),
            bit_depth,
            audio_copied,
            has_loudnorm,
            distinct_audio_input,
            audio_reopens_on_fixed_qsv,
            &args,
        );
    }

    if test_case.check_segments {
        assert_segments_cut_on_keyframes(&test_env.ffprobe, dir.path()).await;
    }
    if test_case.check_watermark_persists
        && let Some(size) = video_size
    {
        assert_covers_duration(&test_env.ffprobe, dir.path(), duration).await;
        assert_watermark_on_every_frame(&test_env.ffmpeg, dir.path(), size).await;
    }

    let segment = find_first_segment(dir.path());
    assert_decodes_cleanly(&test_env.ffmpeg, &segment).await;
    if let Some((x, y)) = test_case.burned_point {
        assert_burned_in(&test_env.ffmpeg, &segment, x, y).await;
    }
    if let Some(rgb) = test_case.text_color {
        assert_text_color(&test_env.ffmpeg, &segment, rgb).await;
    }
    if test_case.check_av_alignment {
        assert_av_aligned(&test_env.ffprobe, &segment).await;
    }
    if let Some(expected_duration) = test_case.check_av_end_alignment {
        assert_av_end_aligned(&test_env.ffprobe, dir.path(), expected_duration).await;
    }
    let output_probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &segment).await;
    // scale_rkrga upscales on the default RGA3 cores shift the picture right and down by about 2 px
    let pixel_shift = match accel {
        Some(HardwareAccel::Rkmpp(_)) => 2,
        _ => 0,
    };
    assert_video(
        &output_probe,
        &test_case.expected_video_codec,
        test_case.expected_video_size,
        &expected_frame_rate,
        (!video_copied).then_some(bit_depth),
        accel,
    );
    assert_audio(&output_probe, &test_case.expected_audio_codec);
    if let Some(channel_tones) = test_case.channel_tones {
        assert_channel_tones(&test_env.ffmpeg, &output_probe, &segment, channel_tones).await;
    }
    // reference is only the scaled source. without bars, nothing else catches green output.
    let plain_picture = scaling_mode == ScalingMode::Crop
        || (!source_is_hdr
            && !has_watermark
            && test_case.subtitle_fixture.is_none()
            && !source_video.is_quarter_turn()
            && !(deinterlace && source_video.is_interlaced())
            && !frame_rate_normalized);
    if !video_copied
        && plain_picture
        && let Some(size) = video_size
    {
        assert_matches_source(
            test_env,
            dir.path(),
            &source,
            &output_probe,
            in_point,
            test_case.audio_source.is_none(),
            size,
            scaling_mode,
            pixel_shift,
        )
        .await;
    }
    if !video_copied
        && scaling_mode == ScalingMode::ScaleAndPad
        && let Some(size) = video_size
    {
        assert_black_bars(
            &test_env.ffmpeg,
            &segment,
            &source_video,
            size,
            has_watermark,
        )
        .await;
    }
    if source_video.is_quarter_turn()
        && let Some(size) = video_size
    {
        assert_pillarboxed(&test_env.ffmpeg, &segment, size).await;
    }
    if deinterlace {
        let video = output_probe
            .streams
            .iter()
            .find_map(|s| match s {
                ProbeResultStream::Video(v) => Some(v),
                _ => None,
            })
            .expect("no output video");
        // HEVC may omit field_order even for progressive output. This rejects
        // explicit interlace tags; the motion fixture also checks actual pixels.
        assert!(
            !video.is_interlaced(),
            "deinterlaced output is still tagged interlaced: {:?}",
            video.field_order
        );
        if test_case.fixture_name == "480i_h264_motion.ts" {
            let score =
                motion_combing_score(&test_env.ffmpeg, &segment, test_case.expected_video_size)
                    .await;
            assert!(
                score < 1.0,
                "deinterlacing left alternating scanlines: score={score}"
            );
        }
    }
    if source_is_hdr {
        assert_sdr_output(&output_probe);
        assert_no_hdr_side_data(&test_env.ffprobe, &segment).await;
    }
    if !video_copied && !b_frames {
        let encoder = args
            .iter()
            .rposition(|a| a == "-vcodec")
            .map(|i| args[i + 1].as_str())
            .expect("no -vcodec in pipeline args");
        assert_no_b_frames(&test_env.ffprobe, &segment, encoder).await;
    }
    args
}

/// Canvas sources may use any pixel format with alpha, not just the bgra that legacy sends, so
/// this checks that opaque, half-transparent and transparent regions all survive the overlay.
#[allow(dead_code)]
pub async fn run_canvas_test(
    test_env: &TestEnv,
    accel: Option<HardwareAccel>,
    codec: &str,
    pix_fmt: &str,
    positioned: bool,
) {
    let size = FrameSize {
        width: 640,
        height: 360,
    };
    // the region has the same content offset by `origin`, so the same pixel checks apply and
    // left of the region must stay blue. it extends past the right and bottom edges to test the
    // clip that hw overlays need
    let (origin, canvas_size) = if positioned {
        (
            FramePoint { x: 80, y: 40 },
            FrameSize {
                width: 600,
                height: 340,
            },
        )
    } else {
        (FramePoint { x: 0, y: 0 }, size)
    };
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mkv");
    let (canvas_ext, canvas_format) = if codec == "qoi" {
        ("qoi", "image2pipe")
    } else {
        ("nut", "nut")
    };
    let canvas = dir.path().join(format!("canvas.{canvas_ext}"));
    let canvas_source = format!(
        "color=black@0:s={}x{}:r=24,format=bgra,\
         drawbox=x={}:y={}:w=160:h=160:color=red@1:t=fill:replace=1,\
         drawbox=x={}:y={}:w=160:h=160:color=red@0.5:t=fill:replace=1",
        canvas_size.width,
        canvas_size.height,
        -(origin.x as i32),
        -(origin.y as i32),
        320 - origin.x as i32,
        -(origin.y as i32),
    );
    let main_source = format!("color=blue:s={}x{}:r=24", size.width, size.height);
    for (path, args) in [
        (
            &main,
            vec![
                "-f",
                "lavfi",
                "-i",
                &main_source,
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "pcm_s16le",
            ],
        ),
        (
            &canvas,
            vec![
                "-f",
                "lavfi",
                "-i",
                &canvas_source,
                "-t",
                "4",
                "-c:v",
                codec,
                "-pix_fmt",
                pix_fmt,
                "-f",
                canvas_format,
            ],
        ),
    ] {
        let generated = tokio::time::timeout(
            Duration::from_secs(30),
            ersatztv_core::process::command(&test_env.ffmpeg)
                .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
                .args(args)
                .arg(path)
                .output(),
        )
        .await
        .expect("fixture generation timed out")
        .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
    }

    let mut canvas_probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &canvas).await;
    if canvas_format == "image2pipe" {
        canvas_probe.format_name = Some("image2pipe".to_owned());
    }
    let canvas_pix_fmt = canvas_probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Video(v) => Some(v.pix_fmt.clone()),
            _ => None,
        })
        .expect("no video stream in canvas");
    assert_eq!(
        canvas_pix_fmt, pix_fmt,
        "canvas fixture has the wrong pixel format"
    );

    let graphics = WatermarkInput {
        layer_index: 0,
        input_source: InputSource::Local(LocalInputSource {
            path: canvas.to_string_lossy().into_owned(),
        }),
        probe_result: canvas_probe,
        stream_index: None,
        kind: GraphicsKind::Canvas(if positioned {
            CanvasLayout::Region { origin }
        } else {
            CanvasLayout::FullFrame
        }),
        in_point: Duration::ZERO,
    };
    let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &main).await;
    let source_video = probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Video(v) => Some(v.clone()),
            _ => None,
        })
        .expect("no video stream in main");
    let input = build_input(&main, probe, Duration::from_secs(1), Some(graphics));
    let distinct_audio_input = input_has_distinct_audio(&input);
    let audio_reopens_on_fixed_qsv = input_audio_reopens_on_fixed_qsv(&input);
    let output = build_output(
        dir.path(),
        TestOutputParams {
            video_size: Some(size),
            accel: accel.clone(),
            ..TestOutputParams::default()
        },
    );
    let mut pipeline = generate_pipeline(&test_env.ffmpeg_info, input, output).unwrap();
    pipeline.optimize().unwrap();
    let args = pipeline.args();

    let filter = args
        .windows(2)
        .filter(|a| a[0] == "-filter_complex")
        .map(|a| a[1].as_ref())
        .collect::<Vec<_>>()
        .join(";");
    let canvas_chain = filter
        .split(';')
        .find(|chain| chain.ends_with("[v_s0]"))
        .unwrap_or_else(|| panic!("no canvas chain in {filter}"));
    assert!(
        !canvas_chain.contains("yuva420p,format=bgra"),
        "canvas is converted to yuva420p and back: {canvas_chain}"
    );
    if pix_fmt == "bgra" {
        assert!(
            !canvas_chain.contains("format=bgra"),
            "bgra canvas is converted to bgra: {canvas_chain}"
        );
    }

    let (success, stderr) = run_ffmpeg_pipeline(&test_env.ffmpeg, &pipeline).await;
    assert!(success, "ffmpeg failed:\n{stderr}");

    if let Some(accel) = &accel {
        assert_accel_usage(
            &test_env.ffmpeg_info,
            accel,
            &source_video,
            false,
            Some(EncodeFormat::H264),
            8,
            false,
            false,
            distinct_audio_input,
            audio_reopens_on_fixed_qsv,
            &args,
        );
    }

    let segment = find_first_segment(dir.path());
    assert_decodes_cleanly(&test_env.ffmpeg, &segment).await;
    let decoded = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(&test_env.ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(&segment)
            .args([
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output(),
    )
    .await
    .expect("frame decode timed out")
    .unwrap();
    assert!(
        decoded.status.success(),
        "{}",
        String::from_utf8_lossy(&decoded.stderr)
    );
    let width = size.width as usize;
    assert_eq!(decoded.stdout.len(), width * size.height as usize * 3);
    let pixel = |x: usize, y: usize| &decoded.stdout[(y * width + x) * 3..(y * width + x) * 3 + 3];

    let opaque = pixel(80, 80);
    assert!(
        opaque[0] > 200 && opaque[1] < 50 && opaque[2] < 50,
        "opaque canvas region should be red: {opaque:?} ({pix_fmt})"
    );
    let half = pixel(400, 80);
    assert!(
        (90..=170).contains(&half[0]) && half[1] < 50 && (90..=170).contains(&half[2]),
        "half-transparent canvas region should blend red over blue: {half:?} ({pix_fmt})"
    );
    let transparent = pixel(480, 270);
    assert!(
        transparent[0] < 50 && transparent[1] < 50 && transparent[2] > 200,
        "transparent canvas region should show the blue main video: {transparent:?} ({pix_fmt})"
    );
    if positioned {
        let outside = pixel(40, 80);
        assert!(
            outside[0] < 50 && outside[1] < 50 && outside[2] > 200,
            "positioned canvas should not cover the frame's top left: {outside:?} ({pix_fmt})"
        );
    }
}

/// loudnorm holds back ~3 s of audio, so a shared demuxer keeps decoding video ahead of a
/// canvas that only arrives in real time (like legacy's renderer). The frames that pile up in
/// front of the overlay exhaust fixed hardware frame pools (QSV on legacy runtimes).
#[allow(dead_code)]
pub async fn run_loudnorm_canvas_test(test_env: &TestEnv, accel: Option<HardwareAccel>) {
    let size = FrameSize {
        width: 854,
        height: 480,
    };
    let duration = Duration::from_secs(5);
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mp4");
    let generated = tokio::time::timeout(
        Duration::from_secs(60),
        ersatztv_core::process::command(&test_env.ffmpeg)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-y"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=656x480:rate=30000/1001",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "8",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-g",
                "300",
                "-c:a",
                "aac",
                "-ac",
                "2",
            ])
            .arg(&main)
            .output(),
    )
    .await
    .expect("fixture generation timed out")
    .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );

    let canvas_source = format!(
        "color=black@0:s={}x{}:r=30000/1001,format=bgra,realtime",
        size.width, size.height
    );
    let graphics = WatermarkInput {
        layer_index: 0,
        input_source: InputSource::Lavfi(LavfiInputSource {
            params: canvas_source.clone(),
        }),
        probe_result: ProbeResult {
            path: canvas_source,
            streams: vec![ProbeResultStream::Video(Box::new(ProbeResultVideoStream {
                stream_index: 0,
                codec: "rawvideo".to_owned(),
                codec_type: ffpipeline::probe::CodecType::Video,
                dv_profile: None,
                profile: String::new(),
                height: Some(size.height),
                width: Some(size.width),
                frame_rate: FrameRate::parse("30000/1001"),
                sample_aspect_ratio: Some("1:1".to_owned()),
                display_aspect_ratio: None,
                pix_fmt: "bgra".to_owned(),
                color_params: Default::default(),
                field_order: None,
                rotation: None,
                closed_captions: None,
                refs: None,
            }))],
            duration: None,
            format_name: Some("lavfi".to_owned()),
        },
        stream_index: None,
        kind: GraphicsKind::Canvas(CanvasLayout::FullFrame),
        in_point: Duration::ZERO,
    };
    let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &main).await;
    let input = build_input(&main, probe, duration, Some(graphics));
    let output = build_output(
        dir.path(),
        TestOutputParams {
            video_size: Some(size),
            loudness: Some(AudioLoudnessSettings::default()),
            accel,
            ..TestOutputParams::default()
        },
    );
    let mut pipeline = generate_pipeline(&test_env.ffmpeg_info, input, output).unwrap();
    pipeline.optimize().unwrap();

    let (success, stderr) = run_ffmpeg_pipeline(&test_env.ffmpeg, &pipeline).await;
    assert!(success, "ffmpeg failed:\n{stderr}");

    let segment = find_first_segment(dir.path());
    assert_decodes_cleanly(&test_env.ffmpeg, &segment).await;
}

/// ffprobe reads the stream parameters from headers alone, so a segment whose parameter sets
/// don't match its slices (e.g. a 10-bit SPS in front of 8-bit slices) still probes fine.
pub async fn assert_decodes_cleanly(ffmpeg: &Path, path: &Path) {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffmpeg)
            .args(["-nostdin", "-hide_banner", "-v", "error", "-i"])
            .arg(path)
            .args(["-f", "null", "-"])
            .output(),
    )
    .await
    .expect("decode check timed out")
    .expect("failed to spawn ffmpeg for decode check");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.trim().is_empty(),
        "output segment does not decode cleanly:\n{stderr}"
    );
}

/// Skip the first frames: sub2video shows a subtitle only after its packet is read.
pub async fn assert_burned_in(ffmpeg: &Path, path: &Path, x: u32, y: u32) {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-vf"])
            .arg(format!(
                "select=gte(n\\,10),crop=2:2:{}:{},format=gray",
                x & !1,
                y & !1
            ))
            .args(["-frames:v", "1", "-f", "rawvideo", "-"])
            .output(),
    )
    .await
    .expect("pixel check timed out")
    .expect("failed to decode output");
    assert!(
        output.status.success() && output.stdout.len() == 4,
        "pixel check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.iter().all(|luma| *luma > 200),
        "no burned-in subtitle at {x},{y}: luma {:?}",
        output.stdout
    );
}

/// Glyphs vary by font, so this only needs a few pixels of the color where subtitles are
/// drawn. Relies on the subtitle fixtures' flat dark blue background.
pub async fn assert_text_color(ffmpeg: &Path, path: &Path, rgb: [u8; 3]) {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0:v:0", "-vf"])
            .arg("select=gte(n\\,10),crop=iw:ih/4:0:ih*3/4,format=rgb24")
            .args(["-frames:v", "1", "-f", "rawvideo", "-"])
            .output(),
    )
    .await
    .expect("text colour check timed out")
    .expect("failed to decode output");
    assert!(
        output.status.success() && !output.stdout.is_empty(),
        "text colour check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pixels = output.stdout.len() / 3;
    let matching = output
        .stdout
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|p| p.iter().zip(rgb).all(|(a, b)| a.abs_diff(b) < 60))
        .count();
    assert!(
        matching * 1000 > pixels,
        "no burned-in text of color {rgb:?}: {matching} of {pixels} pixels"
    );
}

/// A quarter-turn source is taller than it is wide, so scale-and-pad output must have black
/// pillars on both sides with the picture in the middle. Stretched or sideways output has
/// picture at the edges instead.
pub async fn assert_pillarboxed(ffmpeg: &Path, path: &Path, size: FrameSize) {
    async fn mean_luma(ffmpeg: &Path, path: &Path, crop: &str) -> f64 {
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            ersatztv_core::process::command(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(path)
                .args(["-map", "0:v:0", "-an", "-vf"])
                .arg(format!("crop={crop},format=gray"))
                .args(["-frames:v", "10", "-f", "rawvideo", "-"])
                .output(),
        )
        .await
        .expect("pixel check timed out")
        .expect("failed to decode output");
        assert!(
            output.status.success(),
            "pixel check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.stdout.is_empty(),
            "no decoded frames for pixel check"
        );
        output.stdout.iter().map(|b| f64::from(*b)).sum::<f64>() / output.stdout.len() as f64
    }

    let edge = (size.width / 10) & !1;
    let left = mean_luma(ffmpeg, path, &format!("{edge}:ih:0:0")).await;
    let right = mean_luma(ffmpeg, path, &format!("{edge}:ih:iw-{edge}:0")).await;
    let center = mean_luma(ffmpeg, path, "trunc(iw/5):ih:trunc(iw*2/5):0").await;
    assert!(
        left < 32.0 && right < 32.0,
        "rotated video is not pillarboxed: left luma {left:.1}, right luma {right:.1}"
    );
    assert!(
        center > 64.0,
        "rotated video has no picture in the centre: luma {center:.1}"
    );
}

/// Wrong scale or non-square pixels score about 0.7. Green output scores 0.
///
/// Frames are paired by time from a shared origin, so a picture that is late against
/// audio fails too; one frame either way is tolerated. With a `pixel_shift`, a picture
/// moved right and down by that many pixels also matches.
#[allow(clippy::too_many_arguments)]
pub async fn assert_matches_source(
    test_env: &TestEnv,
    output_dir: &Path,
    source: &Path,
    output_probe: &ProbeResult,
    in_point: Duration,
    audio_from_source: bool,
    size: FrameSize,
    scaling_mode: ScalingMode,
    pixel_shift: u32,
) {
    const MIN_SSIM: f64 = 0.9;
    // the largest offset reported by name; beyond it the picture just fails to match
    const MAX_OFFSET: i32 = 8;

    let (w, h) = (size.width, size.height);
    let (fit, description) = match scaling_mode {
        ScalingMode::Crop => (
            format!("scale={w}:{h}:force_original_aspect_ratio=increase,crop={w}:{h}"),
            "a cover-and-crop",
        ),
        ScalingMode::ScaleAndPad => (
            format!(
                "scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2,\
                 pad={w}:{h}:-1:-1:black"
            ),
            "a scale-and-pad",
        ),
        ScalingMode::Stretch => (format!("scale={w}:{h}"), "a stretch"),
    };
    let rate = output_probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Video(v) => Some(v.frame_rate.clone()),
            _ => None,
        })
        .expect("no video stream in output");
    // the first segment can be shorter than a source's leading hold
    let segments: Vec<String> = find_segments(output_dir)
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let output = PathBuf::from(format!("concat:{}", segments.join("|")));

    // the origin is the earliest decoded frame of either stream: the source may hold
    // undecodable video (a mid-GOP capture) that the output replaces with its first picture
    let origin = async |path: &Path| {
        let video = first_frame_time(&test_env.ffprobe, path, "v:0")
            .await
            .expect("no decodable video frame");
        let audio = match audio_from_source {
            true => first_frame_time(&test_env.ffprobe, path, "a:0").await,
            false => None,
        };
        (video, audio.map_or(video, |audio| audio.min(video)))
    };
    let (out_video, out_origin) = origin(&output).await;
    let (ref_start, ref_origin) = if in_point.is_zero() {
        let (ref_video, ref_origin) = origin(source).await;
        (ref_video - ref_origin, ref_origin)
    } else {
        // ffmpeg's -ss counts from the container start
        let start = format_start_time(&test_env.ffprobe, source).await;
        (0.0, start + in_point.as_secs_f64())
    };
    // compare from the first source picture; before it the output holds that picture
    let start = ref_start.max(out_video - out_origin);
    let end = start + 1.0;
    // decode the reference from a keyframe a little before the in point
    let ref_seek = (in_point.as_secs_f64() - 5.0).max(0.0);
    let ref_seek_arg = format!("{ref_seek:.3}");

    // a positive offset pairs each output frame with an earlier source frame
    let ssim_shifted = async |offset: i32, shift: u32| {
        let ref_shift = ref_origin - f64::from(offset) / rate.parsed_frame_rate;
        let (out_crop, ref_crop) = match shift {
            0 => (String::new(), String::new()),
            s => (
                format!(",crop=iw-{}:ih-{}:{s}:{s}", 2 * s, 2 * s),
                format!(",crop=iw-{}:ih-{}:0:0", 2 * s, 2 * s),
            ),
        };
        let fps = &rate.r_frame_rate;
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            ersatztv_core::process::command(&test_env.ffmpeg)
                // keep the timestamps ffprobe reported
                .args(["-nostdin", "-v", "info", "-copyts", "-i"])
                .arg(&output)
                // seeking to 0 isn't a no-op: avi's packed B-frames come back with other timestamps
                .args(match ref_seek > 0.0 {
                    true => vec!["-noaccurate_seek", "-ss", &ref_seek_arg],
                    false => vec![],
                })
                .args([
                    "-t",
                    &format!("{:.3}", in_point.as_secs_f64() - ref_seek + end + 2.0),
                ])
                .arg("-i")
                .arg(source)
                .arg("-filter_complex")
                // fps on both sides snaps millisecond (matroska, asf) timestamps to one grid
                // and repeats soft-telecine frames like the output's cfr does
                .arg(format!(
                    "[0:v]setpts=PTS-{out_origin}/TB,fps={fps},trim=start={start}:end={end},\
                     setsar=1,format=yuv420p{out_crop}[out];\
                     [1:v]setpts=PTS-{ref_shift}/TB,fps={fps},trim=start={start}:end={end},\
                     scale=iw*sar:ih,setsar=1,{fit},format=yuv420p{ref_crop}[ref];\
                     [out][ref]ssim=shortest=1"
                ))
                .args(["-an", "-f", "null", "-"])
                .output(),
        )
        .await
        .expect("ssim check timed out")
        .expect("failed to spawn ffmpeg for ssim check");
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(result.status.success(), "ssim check failed:\n{stderr}");
        stderr
            .rsplit_once(" All:")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or_else(|| panic!("no ssim in output:\n{stderr}"))
    };
    let ssim_at = async |offset: i32| {
        let plain = ssim_shifted(offset, 0).await;
        match pixel_shift {
            0 => plain,
            shift => plain.max(ssim_shifted(offset, shift).await),
        }
    };

    let ssim = ssim_at(0).await;
    if ssim > MIN_SSIM {
        return;
    }
    let mut best = (0, ssim);
    for offset in (1..=MAX_OFFSET).flat_map(|n| [n, -n]) {
        let score = ssim_at(offset).await;
        if score > best.1 {
            best = (offset, score);
        }
        if offset.abs() == 1 && best.1 > MIN_SSIM {
            return;
        }
    }
    let (offset, score) = best;
    if score > MIN_SSIM {
        panic!(
            "output matches {description} of the source {} frames {} (ssim {score:.3}, {ssim:.3} \
             in time)",
            offset.abs(),
            if offset > 0 { "late" } else { "early" },
        );
    }
    panic!("output does not match {description} of the source: ssim {ssim:.3}");
}

async fn format_start_time(ffprobe: &Path, path: &Path) -> f64 {
    let output = ersatztv_core::process::command(ffprobe)
        .args(["-v", "error", "-show_entries", "format=start_time"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .await
        .expect("failed to run ffprobe");
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0.0)
}

async fn assert_no_b_frames(ffprobe: &Path, path: &Path, encoder: &str) {
    // vpl-gpu-rt disables P-slices outside low-power (PSliceSupport = false) and iHD reports no
    // HEVC P-frames, so hevc_qsv/hevc_vaapi emit low-delay B-slices even with -bf 0
    // (has_b_frames=1); check pts is monotonic in decode order.
    if matches!(encoder, "hevc_qsv" | "hevc_vaapi") {
        let pkt_out = ersatztv_core::process::command(ffprobe)
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "packet=pts", "-of", "csv=p=0"])
            .arg(path)
            .output()
            .await
            .expect("failed to run ffprobe");
        assert!(
            pkt_out.status.success(),
            "ffprobe failed: {}",
            String::from_utf8_lossy(&pkt_out.stderr)
        );
        let pts: Vec<i64> = std::str::from_utf8(&pkt_out.stdout)
            .expect("ffprobe output is not utf-8")
            .lines()
            .map(|line| line.trim().trim_end_matches(','))
            .filter(|line| !line.is_empty())
            .map(|line| line.parse::<i64>().expect("non-integer packet pts"))
            .collect();
        assert!(!pts.is_empty(), "no video packets found in segment");
        assert!(
            pts.windows(2).all(|w| w[1] > w[0]),
            "expected strictly increasing packet pts (no reordering), got {pts:?}"
        );
        return;
    }

    let output = ersatztv_core::process::command(ffprobe)
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "frame=pict_type", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .await
        .expect("failed to run ffprobe");
    assert!(
        output.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let types: Vec<&str> = std::str::from_utf8(&output.stdout)
        .expect("ffprobe output is not utf-8")
        .lines()
        .map(|line| line.trim().trim_end_matches(','))
        .filter(|line| !line.is_empty())
        .collect();
    assert!(!types.is_empty(), "no video frames found in segment");
    let b_frames = types.iter().filter(|&&t| t == "B").count();
    assert_eq!(
        b_frames,
        0,
        "expected no B-frames, found {b_frames} of {} frames",
        types.len()
    );
}

async fn first_frame_time(ffprobe: &Path, path: &Path, stream: &str) -> Option<f64> {
    let output = ersatztv_core::process::command(ffprobe)
        .args(["-v", "error", "-select_streams", stream])
        .args(["-read_intervals", "%+5", "-show_entries"])
        // ffmpeg filters see the best-effort timestamp; asf frames carry no pts
        .arg("frame=best_effort_timestamp_time")
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .await
        .expect("failed to run ffprobe");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.trim().trim_end_matches(',').parse::<f64>().ok())
}

/// Checks all channels: zero YUV (green) has dark luma.
/// Skips the top/left bar with a watermark, which can cover it.
pub async fn assert_black_bars(
    ffmpeg: &Path,
    path: &Path,
    source: &ProbeResultVideoStream,
    size: FrameSize,
    has_watermark: bool,
) {
    // avoid scaler ringing and chroma bleed at the picture edge
    const MARGIN: f64 = 4.0;

    let (Some(width), Some(height)) = (source.width, source.height) else {
        return;
    };
    let sar = source
        .sample_aspect_ratio
        .as_deref()
        .and_then(|sar| sar.split_once(':'))
        .and_then(|(n, d)| Some(n.parse::<f64>().ok()? / d.parse::<f64>().ok()?))
        .filter(|sar| sar.is_finite() && *sar > 0.0)
        .unwrap_or(1.0);
    let mut source_ratio = f64::from(width) * sar / f64::from(height);
    if source.is_quarter_turn() {
        source_ratio = 1.0 / source_ratio;
    }
    let (out_w, out_h) = (f64::from(size.width), f64::from(size.height));
    let letterbox = source_ratio > out_w / out_h;
    let bar = if letterbox {
        (out_h - out_w / source_ratio) / 2.0
    } else {
        (out_w - out_h * source_ratio) / 2.0
    };
    let depth = ((bar - MARGIN).floor() as u32) & !1;
    if depth < 8 {
        return;
    }

    let crops = if letterbox {
        [
            ("top", format!("iw:{depth}:0:0")),
            ("bottom", format!("iw:{depth}:0:ih-{depth}")),
        ]
    } else {
        [
            ("left", format!("{depth}:ih:0:0")),
            ("right", format!("{depth}:ih:iw-{depth}:0")),
        ]
    };
    for (side, crop) in crops.iter().skip(usize::from(has_watermark)) {
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            ersatztv_core::process::command(ffmpeg)
                .args(["-v", "error", "-i"])
                .arg(path)
                .args(["-map", "0:v:0", "-an", "-vf"])
                .arg(format!("crop={crop},format=rgb24"))
                .args(["-frames:v", "10", "-f", "rawvideo", "-"])
                .output(),
        )
        .await
        .expect("pixel check timed out")
        .expect("failed to decode output");
        assert!(
            output.status.success(),
            "pixel check failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.stdout.is_empty(),
            "no decoded frames for pixel check"
        );
        let pixels = (output.stdout.len() / 3) as f64;
        let mut sums = [0.0; 3];
        for rgb in output.stdout.as_chunks::<3>().0 {
            for (sum, value) in sums.iter_mut().zip(rgb) {
                *sum += f64::from(*value);
            }
        }
        let mean = sums.map(|sum| sum / pixels);
        assert!(
            mean.iter().all(|channel| *channel < 12.0),
            "{side} pad bar is not black: mean rgb {:.1}/{:.1}/{:.1}",
            mean[0],
            mean[1],
            mean[2]
        );
    }
}

/// Only for 480i_h264_motion.ts: a vertical moving bar has identical rows after
/// deinterlacing. Different field times leave alternating bar positions otherwise.
/// Sample the middle third to exclude letterboxing, and ignore encoder field tags.
pub async fn motion_combing_score(ffmpeg: &Path, path: &Path, size: FrameSize) -> f64 {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(path)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-vf",
                "crop=iw:trunc(ih/3):0:trunc(ih/3),format=gray",
                "-frames:v",
                "30",
                "-f",
                "rawvideo",
                "-",
            ])
            .output(),
    )
    .await
    .expect("pixel check timed out")
    .expect("failed to decode motion fixture");
    assert!(
        output.status.success(),
        "pixel check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let width = size.width as usize;
    // crop rounds subsampled input dimensions down to even values.
    let height = (size.height as usize / 3) & !1;
    let frame_bytes = width * height;
    assert!(
        output.stdout.len() >= frame_bytes * 20,
        "too few decoded frames for pixel check"
    );
    assert_eq!(
        output.stdout.len() % frame_bytes,
        0,
        "unexpected decoded dimensions"
    );
    let mut difference = 0u64;
    let mut samples = 0u64;
    for frame in output.stdout.chunks_exact(frame_bytes) {
        assert!(
            frame.iter().max().unwrap() - frame.iter().min().unwrap() > 64,
            "motion fixture lost its foreground/background contrast"
        );
        for (a, b) in frame[..frame_bytes - width].iter().zip(&frame[width..]) {
            difference += u64::from(a.abs_diff(*b));
            samples += 1;
        }
    }
    difference as f64 / samples as f64
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ETV_TEST_FFMPEG") {
        return Some(PathBuf::from(path));
    }

    which::which("ffmpeg").ok()
}

pub fn find_ffprobe() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("ETV_TEST_FFPROBE") {
        return Some(PathBuf::from(path));
    }
    which::which("ffprobe").ok()
}

pub fn find_binaries() -> Option<(PathBuf, PathBuf)> {
    Some((find_ffmpeg()?, find_ffprobe()?))
}

pub async fn load_ffmpeg_info(
    ffmpeg: &Path,
    disabled_filters: &[String],
    accel: Option<&KnownHardwareAccel>,
) -> FfmpegInfo {
    FfmpegInfo::load(ffmpeg, disabled_filters, &[], accel)
        .await
        .expect("failed to load ffmpeg info")
}

/// `ETV_TEST_FIXTURES` points the tests at a regenerated set (see `fixtures/README.md`).
pub fn fixture_dir() -> PathBuf {
    std::env::var_os("ETV_TEST_FIXTURES").map_or_else(
        || {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests")
                .join("fixtures")
        },
        PathBuf::from,
    )
}

pub fn fixture_path(name: &str) -> PathBuf {
    let path = fixture_dir().join(name);
    assert!(path.exists(), "fixture not found: {}", path.display());
    path
}

pub async fn probe_file(ffmpeg: &Path, ffprobe: &Path, path: &Path) -> ProbeResult {
    let source = LocalInputSource {
        path: path.to_string_lossy().into_owned(),
    };
    let deps = ProbeDeps {
        ffmpeg_path: ffmpeg,
        ffprobe_path: ffprobe,
    };
    source.probe(&deps).await.expect("probe failed")
}

// --- Input/output builders ---

#[allow(dead_code)]
pub async fn build_watermark_input(
    test_env: &TestEnv,
    watermark: &TestWatermark,
) -> WatermarkInput {
    let path = fixture_path(watermark.fixture_name);
    let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &path).await;

    WatermarkInput {
        layer_index: 0,
        input_source: InputSource::Local(LocalInputSource {
            path: path.to_string_lossy().into_owned(),
        }),
        probe_result: probe,
        stream_index: None,
        in_point: Duration::ZERO,
        kind: GraphicsKind::Media(MediaGraphicsOptions {
            location: watermark.location.clone(),
            width_percent: watermark.width_percent,
            within_source_content: Some(false),
            horizontal_margin_percent: Some(5.0),
            vertical_margin_percent: Some(5.0),
            opacity_percent: watermark.opacity_percent,
            timing: watermark.timing.clone(),
        }),
    }
}

pub fn build_input(
    path: &Path,
    probe: ProbeResult,
    duration: Duration,
    watermark: Option<WatermarkInput>,
) -> InputSettings {
    InputSettings {
        start: OffsetDateTime::now_utc(),
        playout_offset: Duration::ZERO,
        audio_input: local_input(path, probe.clone(), duration),
        video_input: local_input(path, probe, duration),
        subtitle_input: None,
        graphics_inputs: watermark.into_iter().collect(),
        channel_number: None,
        video_copy_seek: None,
        video_copy_blockers: Vec::new(),
    }
}

pub fn local_input(path: &Path, probe: ProbeResult, duration: Duration) -> ProbedInput {
    ProbedInput {
        input_source: InputSource::Local(LocalInputSource {
            path: path.to_string_lossy().into_owned(),
        }),
        probe_result: probe,
        in_point: Duration::ZERO,
        out_point: duration,
        stream_index: None,
    }
}

async fn build_audio_input(
    test_env: &TestEnv,
    source: &TestAudioSource,
    duration: Duration,
) -> ProbedInput {
    match source {
        TestAudioSource::Fixture(name) => {
            let path = fixture_path(name);
            let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &path).await;
            local_input(&path, probe, duration)
        }
        // match the channel's probe hint; probing lavfi through nut reports vorbis
        TestAudioSource::Lavfi(params) => ProbedInput {
            input_source: InputSource::Lavfi(LavfiInputSource {
                params: params.to_string(),
            }),
            probe_result: ProbeResult {
                path: params.to_string(),
                streams: vec![ProbeResultStream::Audio(ProbeResultAudioStream {
                    stream_index: 0,
                    codec: String::from("pcm_s16le"),
                    channels: 2,
                })],
                duration: Some(duration),
                format_name: Some(String::from("mpegts")),
            },
            in_point: Duration::ZERO,
            out_point: duration,
            stream_index: None,
        },
    }
}

#[allow(dead_code)]
pub struct TestOutputParams {
    pub video_copy: Option<CopyPolicy<VideoFormat>>,
    pub video_format: EncodeFormat,
    pub bit_depth: u8,
    pub video_bitrate: Option<Kbps>,
    pub video_buffer: Option<Kbps>,
    pub video_size: Option<FrameSize>,
    pub scaling_mode: ScalingMode,
    pub deinterlace: bool,
    pub b_frames: bool,
    pub audio_copy: Option<CopyPolicy<String>>,
    pub audio_format: AudioFormat,
    pub audio_bitrate: Option<Kbps>,
    pub audio_channels: Option<u32>,
    pub loudness: Option<AudioLoudnessSettings>,
    pub accel: Option<HardwareAccel>,
    pub frame_rate: Option<FrameRate>,
    pub filter_options: VideoFilterOptions,
    pub watermark: Option<TestWatermark>,
    /// Hidden from `FfmpegInfo` for this test only, to force a fallback path.
    pub disabled_filters: Vec<&'static str>,
    pub in_point: Duration,
    pub duration: Duration,
    pub subtitle_force_style: Option<String>,
    pub fonts_folder: Option<String>,
    /// Replaces the probed video SAR, like a probe hint that disagrees with the container
    pub probe_sar: Option<&'static str>,
}

impl Default for TestOutputParams {
    fn default() -> Self {
        Self {
            video_copy: None,
            video_format: EncodeFormat::H264,
            bit_depth: 8,
            video_bitrate: Some(Kbps(5000)),
            video_buffer: Some(Kbps(10000)),
            video_size: None,
            scaling_mode: ScalingMode::ScaleAndPad,
            deinterlace: false,
            b_frames: true,
            audio_copy: None,
            audio_format: AudioFormat::Aac,
            audio_bitrate: Some(Kbps(192)),
            audio_channels: Some(2),
            loudness: None,
            accel: None,
            frame_rate: None,
            filter_options: VideoFilterOptions::default(),
            watermark: None,
            disabled_filters: Vec::new(),
            in_point: Duration::ZERO,
            duration: Duration::from_secs(1),
            subtitle_force_style: None,
            fonts_folder: None,
            probe_sar: None,
        }
    }
}

pub fn build_output(dir: &Path, params: TestOutputParams) -> OutputSettings {
    OutputSettings {
        audio: AudioOutputSettings {
            copy: params.audio_copy,
            transcode: AudioTranscodeSettings {
                format: params.audio_format,
                bitrate: params.audio_bitrate,
                buffer: params.audio_bitrate.map(|b| Kbps(b.0 * 2)),
                channels: params.audio_channels,
                sample_rate: Some(Hz(48000)),
                loudness: params.loudness,
            },
        },
        video: VideoOutputSettings {
            copy: params.video_copy,
            transcode: VideoTranscodeSettings {
                format: params.video_format,
                bit_depth: params.bit_depth,
                bitrate: params.video_bitrate,
                buffer: params.video_buffer,
                size: params.video_size,
                scaling_mode: params.scaling_mode,
                deinterlace: params.deinterlace,
                b_frames: params.b_frames,
                filter_options: params.filter_options,
            },
        },
        accel: params.accel,
        format: OutputFormat::Hls {
            playlist: dir.join("live.m3u8").to_string_lossy().into_owned(),
            segment_template: dir.join("segment_%03d.ts").to_string_lossy().into_owned(),
            troubleshoot: false,
        },
        pts_offset: None,
        realtime: false,
        is_live: false,
        frame_rate: params.frame_rate,
        subtitle_mode: SubtitleMode::Burn,
        fonts_folder: params.fonts_folder,
        subtitle_force_style: params.subtitle_force_style,
        reports_folder: None,
        report_id: None,
    }
}

/// The default top-left watermark at 10% width fits in the top-left 20% x 30% crop.
/// No fades: a fading frame can meet a different main frame from run to run, so even two runs
/// without pre-rendering differ.
pub async fn run_prescaled_watermark_matches(
    test_env: &TestEnv,
    accel: Option<HardwareAccel>,
    make_case: impl Fn() -> TestCase,
) {
    let mut outputs = Vec::new();
    for prescale in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut test_case = make_case();
        test_case.params.accel = accel.clone();
        let source = fixture_path(test_case.fixture_name);
        let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &source).await;
        let watermark = build_watermark_input(
            test_env,
            test_case.params.watermark.as_ref().expect("no watermark"),
        )
        .await;
        let input = build_input(&source, probe, test_case.params.duration, Some(watermark));
        let output = build_output(dir.path(), test_case.params);
        let mut pipeline = generate_pipeline(&test_env.ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        assert_eq!(
            pipeline.still_image_bakes().len(),
            1,
            "watermark is not baked"
        );
        if prescale {
            prescale_still_images(test_env, &mut pipeline, &dir.path().join("cache")).await;
            assert!(pipeline.still_image_bakes().is_empty());
        }
        let (success, stderr) = run_ffmpeg_pipeline(&test_env.ffmpeg, &pipeline).await;
        assert!(success, "ffmpeg failed (prescale {prescale}):\n{stderr}");
        outputs.push(dir);
    }

    let concat = |dir: &tempfile::TempDir| {
        let segments: Vec<String> = find_segments(dir.path())
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        format!("concat:{}", segments.join("|"))
    };
    let output = tokio::time::timeout(
        Duration::from_secs(120),
        ersatztv_core::process::command(&test_env.ffmpeg)
            .args(["-nostdin", "-v", "error", "-i", &concat(&outputs[0])])
            .args(["-i", &concat(&outputs[1])])
            .arg("-lavfi")
            .arg(
                "[0:v]setpts=N,crop=iw/5:ih*3/10:0:0[a];[1:v]setpts=N,crop=iw/5:ih*3/10:0:0[b];\
                 [a][b]ssim=stats_file=-",
            )
            .args(["-f", "null", "-"])
            .output(),
    )
    .await
    .expect("ssim timed out")
    .expect("failed to run ssim");
    assert!(
        output.status.success(),
        "ssim failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let scores: Vec<f64> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.split("All:").nth(1))
        .filter_map(|v| v.split_whitespace().next()?.parse().ok())
        .collect();
    assert!(!scores.is_empty(), "no ssim frames");
    let min = scores.iter().copied().fold(f64::INFINITY, f64::min);
    let mean = scores.iter().sum::<f64>() / scores.len() as f64;
    log::info!(
        "prescaled watermark ssim over {} frames: min {min:.5}, mean {mean:.5}",
        scores.len()
    );
    assert!(
        min >= 0.99,
        "prescaled watermark differs: min ssim {min:.5}, mean {mean:.5} over {} frames",
        scores.len()
    );
}

async fn luma_levels(test_env: &TestEnv, dir: &tempfile::TempDir, crop: &str) -> (f64, f64) {
    let segments: Vec<String> = find_segments(dir.path())
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let output = tokio::time::timeout(
        Duration::from_secs(120),
        ersatztv_core::process::command(&test_env.ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(format!("concat:{}", segments.join("|")))
            .arg("-vf")
            .arg(format!("{crop},signalstats,metadata=print:file=-"))
            .args(["-f", "null", "-"])
            .output(),
    )
    .await
    .expect("signalstats timed out")
    .expect("failed to run signalstats");
    assert!(
        output.status.success(),
        "signalstats failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mean = |key: &str| {
        let values: Vec<f64> = stdout
            .lines()
            .filter_map(|l| l.strip_prefix(key)?.parse().ok())
            .collect();
        assert!(!values.is_empty(), "no {key} in signalstats output");
        values.iter().sum::<f64>() / values.len() as f64
    };
    (
        mean("lavfi.signalstats.YLOW="),
        mean("lavfi.signalstats.YHIGH="),
    )
}

/// Luma levels, not SSIM: the watermark changes the encoder's bit spend, which alone costs
/// ~0.01 SSIM.
pub async fn run_watermark_keeps_main_range(
    test_env: &TestEnv,
    accel: Option<HardwareAccel>,
    make_case: impl Fn() -> TestCase,
) {
    let mut levels = Vec::new();
    for with_watermark in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut test_case = make_case();
        test_case.params.accel = accel.clone();
        let source = fixture_path(test_case.fixture_name);
        let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &source).await;
        let watermark = test_case.params.watermark.as_ref().expect("no watermark");
        let watermark = if with_watermark {
            Some(build_watermark_input(test_env, watermark).await)
        } else {
            None
        };
        let input = build_input(&source, probe, test_case.params.duration, watermark);
        let output = build_output(dir.path(), test_case.params);
        let mut pipeline = generate_pipeline(&test_env.ffmpeg_info, input, output).unwrap();
        pipeline.optimize().unwrap();
        let (success, stderr) = run_ffmpeg_pipeline(&test_env.ffmpeg, &pipeline).await;
        assert!(
            success,
            "ffmpeg failed (watermark {with_watermark}):\n{stderr}"
        );
        // default watermark is top-left; right half is main only
        levels.push(luma_levels(test_env, &dir, "crop=iw/2:ih:iw/2:0").await);
    }

    let [(low, high), (wm_low, wm_high)] = levels[..] else {
        unreachable!()
    };
    log::info!(
        "main luma outside watermark: low {low:.1} -> {wm_low:.1}, high {high:.1} -> {wm_high:.1}"
    );
    assert!(
        (wm_low - low).abs() <= 3.0 && (wm_high - high).abs() <= 3.0,
        "watermark changed the main video's levels: low {low:.1} -> {wm_low:.1}, \
         high {high:.1} -> {wm_high:.1}"
    );
}

#[derive(Debug, Clone, Copy)]
struct SignalRangeStats {
    min: f64,
    low: f64,
    avg: f64,
    high: f64,
    max: f64,
}

async fn measure_signal_stats(
    test_env: &TestEnv,
    dir: &tempfile::TempDir,
    filter: &str,
) -> SignalRangeStats {
    let segments: Vec<String> = find_segments(dir.path())
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let output = tokio::time::timeout(
        Duration::from_secs(120),
        ersatztv_core::process::command(&test_env.ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(format!("concat:{}", segments.join("|")))
            .arg("-vf")
            .arg(format!("{filter},signalstats,metadata=print:file=-"))
            .args(["-f", "null", "-"])
            .output(),
    )
    .await
    .expect("signalstats timed out")
    .expect("failed to run signalstats");
    assert!(
        output.status.success(),
        "signalstats failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mean = |key: &str| {
        let values: Vec<f64> = stdout
            .lines()
            .filter_map(|l| l.strip_prefix(key)?.parse().ok())
            .collect();
        assert!(!values.is_empty(), "no {key} in signalstats output");
        values.iter().sum::<f64>() / values.len() as f64
    };
    SignalRangeStats {
        min: mean("lavfi.signalstats.YMIN="),
        low: mean("lavfi.signalstats.YLOW="),
        avg: mean("lavfi.signalstats.YAVG="),
        high: mean("lavfi.signalstats.YHIGH="),
        max: mean("lavfi.signalstats.YMAX="),
    }
}

fn probe_video_color_range(probe: &ffpipeline::probe::ProbeResult) -> Option<&str> {
    probe.streams.iter().find_map(|s| match s {
        ffpipeline::probe::ProbeResultStream::Video(v) => v.color_params.color_range.as_deref(),
        _ => None,
    })
}

async fn probe_output_color_range(test_env: &TestEnv, dir: &tempfile::TempDir) -> Option<String> {
    let segments = find_segments(dir.path());
    let first = segments.first().expect("no output segments");
    let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, first).await;
    probe_video_color_range(&probe).map(str::to_owned)
}

async fn generate_sdr_ramp_fixture(
    test_env: &TestEnv,
    dir: &Path,
    range: &str,
    codec: &str,
) -> PathBuf {
    let ext = if codec == "h264" { "mp4" } else { "mkv" };
    let path = dir.join(format!("sdr_ramp_{range}_{codec}.{ext}"));
    let mut cmd = ersatztv_core::process::command(&test_env.ffmpeg);
    cmd.args([
        "-nostdin",
        "-y",
        "-v",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=640x360:r=30:d=1,format=rgb24,\
         geq=r='if(lt(X,320),128,floor((X-320)*255/319))':\
         g='if(lt(X,320),128,floor((X-320)*255/319))':\
         b='if(lt(X,320),128,floor((X-320)*255/319))'",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=r=48000:cl=stereo:d=1",
        "-vf",
        &format!("scale=out_color_matrix=bt709:out_range={range},format=yuv420p"),
        "-shortest",
    ]);
    if codec == "h264" {
        cmd.args(["-c:v", "libx264", "-crf", "12", "-preset", "veryfast"]);
    } else {
        cmd.args(["-c:v", "ffv1"]);
    }
    cmd.args([
        "-color_range",
        range,
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
    ])
    .arg(&path);
    let output = tokio::time::timeout(Duration::from_secs(60), cmd.output())
        .await
        .expect("fixture generation timed out")
        .expect("failed to generate fixture");
    assert!(
        output.status.success(),
        "fixture generation failed ({range}/{codec}): {}",
        String::from_utf8_lossy(&output.stderr)
    );
    path
}

fn pipeline_filter_graph(pipeline: &Pipeline) -> String {
    let args = pipeline.args();
    args.windows(2)
        .filter(|w| w[0] == "-filter_complex")
        .map(|w| &*w[1])
        .collect::<Vec<_>>()
        .join(";")
}

fn has_hw_overlay(filter_graph: &str) -> bool {
    [
        "overlay_vaapi",
        "overlay_qsv",
        "overlay_cuda",
        "overlay_amf",
        "overlay_videotoolbox",
        "libplacebo=inputs=2",
    ]
    .iter()
    .any(|name| filter_graph.contains(name))
}

fn main_branch_has_hwupload(filter_graph: &str, accel: Option<&HardwareAccel>) -> bool {
    // CUDA adds a no-op `hwupload` (EnsureHwUpload) even on hardware-decoded input;
    // a real upload derives the CUDA device.
    let needle = match accel {
        Some(HardwareAccel::Cuda(_)) => "hwupload=derive_device=cuda",
        _ => "hwupload",
    };
    filter_graph
        .split(';')
        .find(|chain| chain.starts_with("[0:0]"))
        .is_some_and(|chain| chain.contains(needle))
}

fn expects_sdr_hw_overlay(ffmpeg_info: &FfmpegInfo, accel: &HardwareAccel) -> bool {
    use ffpipeline::ffmpeg_info::KnownVideoFilter;

    let caps = ffmpeg_info.capabilities();
    match accel {
        HardwareAccel::Vaapi(vaapi) => {
            ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayVaapi)
                && vaapi.capabilities.can_overlay()
                && vaapi.capabilities.vpp_supports_format(&PixelFormat::Bgra)
        }
        HardwareAccel::Qsv(_) => ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayQsv),
        HardwareAccel::Cuda(_) => {
            caps.hw_overlay_honors_visible_size
                && ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayCuda)
        }
        HardwareAccel::Amf(_) => {
            caps.amf_vpp_reliable && ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayAmf)
        }
        HardwareAccel::VideoToolbox(_) => {
            ffmpeg_info.has_video_filter(&KnownVideoFilter::OverlayVideoToolbox)
        }
        HardwareAccel::Vulkan(_) => {
            ffmpeg_info.libplacebo_imports_vulkan()
                && ffmpeg_info.has_video_filter_option(&KnownVideoFilter::LibPlacebo, "timing")
        }
        HardwareAccel::Rkmpp(_) => false,
    }
}

pub async fn run_watermark_sdr_main_range(test_env: &TestEnv, accel: Option<HardwareAccel>) {
    let fixtures_dir = tempfile::tempdir().unwrap();
    let target_size: FrameSize = "640x360".parse().unwrap();

    for range in ["tv", "pc"] {
        for codec in ["ffv1", "h264"] {
            let source =
                generate_sdr_ramp_fixture(test_env, fixtures_dir.path(), range, codec).await;
            let probe = probe_file(&test_env.ffmpeg, &test_env.ffprobe, &source).await;
            let source_video = probe
                .streams
                .iter()
                .find_map(|s| match s {
                    ProbeResultStream::Video(v) => Some(v.clone()),
                    _ => None,
                })
                .expect("generated fixture has no video stream");
            let input_range = probe_video_color_range(&probe);
            assert_eq!(
                input_range,
                Some(range),
                "generated fixture {range}/{codec} has unexpected color_range {input_range:?}"
            );

            let sw_dir = tempfile::tempdir().unwrap();
            let mut sw_case = shared::transcode("", target_size, ("h264", 8), AudioFormat::Aac);
            sw_case.params.accel = None;
            let sw_input = build_input(&source, probe.clone(), sw_case.params.duration, None);
            let sw_output = build_output(sw_dir.path(), sw_case.params);
            let mut sw_pipeline =
                generate_pipeline(&test_env.ffmpeg_info, sw_input, sw_output).unwrap();
            sw_pipeline.optimize().unwrap();
            let (sw_ok, sw_stderr) = run_ffmpeg_pipeline(&test_env.ffmpeg, &sw_pipeline).await;
            assert!(
                sw_ok,
                "software reference failed ({range}/{codec}):\n{sw_stderr}"
            );
            let sw_rgb = measure_signal_stats(
                test_env,
                &sw_dir,
                "crop=iw/2:ih:iw/2:0,format=rgb24,extractplanes=g",
            )
            .await;

            let mut no_wm_y: Option<(f64, f64)> = None;
            for with_watermark in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let mut test_case = if with_watermark {
                    shared::watermark("", target_size, ("h264", 8), shared::no_alpha_watermark())
                } else {
                    shared::transcode("", target_size, ("h264", 8), AudioFormat::Aac)
                };
                test_case.params.accel = accel.clone();
                let watermark = match test_case.params.watermark.as_ref() {
                    Some(wm) => Some(build_watermark_input(test_env, wm).await),
                    None => None,
                };
                let input =
                    build_input(&source, probe.clone(), test_case.params.duration, watermark);
                let output = build_output(dir.path(), test_case.params);
                let has_loudnorm = output.audio.transcode.loudness.is_some();
                let distinct_audio_input = input_has_distinct_audio(&input);
                let mut pipeline = generate_pipeline(&test_env.ffmpeg_info, input, output).unwrap();
                pipeline.optimize().unwrap();
                let fg = pipeline_filter_graph(&pipeline);
                let main_upload = main_branch_has_hwupload(&fg, accel.as_ref());
                let hw_overlay = has_hw_overlay(&fg);
                let (ok, stderr) = run_ffmpeg_pipeline(&test_env.ffmpeg, &pipeline).await;
                assert!(
                    ok,
                    "ffmpeg failed ({range}/{codec} wm={with_watermark}):\n{stderr}"
                );

                let out_range = probe_output_color_range(test_env, &dir).await;
                let y = measure_signal_stats(test_env, &dir, "crop=iw/2:ih:iw/2:0").await;
                let rgb = measure_signal_stats(
                    test_env,
                    &dir,
                    "crop=iw/2:ih:iw/2:0,format=rgb24,extractplanes=g",
                )
                .await;

                log::info!(
                    "sdr_range {range}/{codec} wm={with_watermark} main_upload={main_upload} \
                     hw_overlay={hw_overlay} out_range={out_range:?} \
                     Y=[{:.1},{:.1},{:.1},{:.1},{:.1}] RGB=[{:.1},{:.1},{:.1},{:.1},{:.1}] \
                     sw_RGB=[{:.1},{:.1},{:.1}]",
                    y.min,
                    y.low,
                    y.avg,
                    y.high,
                    y.max,
                    rgb.min,
                    rgb.low,
                    rgb.avg,
                    rgb.high,
                    rgb.max,
                    sw_rgb.low,
                    sw_rgb.avg,
                    sw_rgb.high,
                );

                assert!(
                    (rgb.low - sw_rgb.low).abs() <= 4.0
                        && (rgb.avg - sw_rgb.avg).abs() <= 4.0
                        && (rgb.high - sw_rgb.high).abs() <= 4.0,
                    "displayed RGB drifted ({range}/{codec} wm={with_watermark}, \
                     out_range={out_range:?}): RGB low/avg/high={:.1}/{:.1}/{:.1} vs \
                     sw {:.1}/{:.1}/{:.1} (raw Y low/high={:.1}/{:.1})",
                    rgb.low,
                    rgb.avg,
                    rgb.high,
                    sw_rgb.low,
                    sw_rgb.avg,
                    sw_rgb.high,
                    y.low,
                    y.high,
                );

                // untagged means tv
                if out_range.as_deref() == Some("pc") {
                    assert!(
                        (y.low - 24.0).abs() <= 5.0 && (y.high - 229.0).abs() <= 5.0,
                        "pc-tagged output has non-full luma ({range}/{codec} wm={with_watermark}): \
                         Y low/high={:.1}/{:.1}",
                        y.low,
                        y.high,
                    );
                } else {
                    assert!(
                        (y.low - 37.0).abs() <= 5.0 && (y.high - 213.0).abs() <= 5.0,
                        "tv-tagged output has non-limited luma ({range}/{codec} wm={with_watermark}, \
                         out_range={out_range:?}): Y low/high={:.1}/{:.1}",
                        y.low,
                        y.high,
                    );
                }

                if range == "tv" {
                    assert_ne!(
                        out_range.as_deref(),
                        Some("pc"),
                        "tv input was tagged pc ({codec} wm={with_watermark})"
                    );
                    if let Some((base_low, base_high)) = no_wm_y {
                        assert!(
                            (y.low - base_low).abs() <= 3.0 && (y.high - base_high).abs() <= 3.0,
                            "watermark shifted tv luma ({codec}): low {base_low:.1} -> {:.1}, \
                             high {base_high:.1} -> {:.1}",
                            y.low,
                            y.high,
                        );
                    } else {
                        no_wm_y = Some((y.low, y.high));
                    }
                }

                let Some(accel) = accel.as_ref() else {
                    continue;
                };
                let software_fallback = expected_software_fallback(
                    &test_env.ffmpeg_info,
                    accel,
                    &source_video,
                    false,
                    has_loudnorm,
                    distinct_audio_input,
                    false,
                );
                let expect_hw_overlay = with_watermark
                    && !software_fallback
                    && expects_sdr_hw_overlay(&test_env.ffmpeg_info, accel);
                if expect_hw_overlay {
                    assert!(
                        hw_overlay,
                        "expected hardware overlay ({range}/{codec}): {fg}"
                    );
                    if codec == "ffv1" {
                        assert!(
                            main_upload,
                            "expected main hwupload for ffv1 with hardware overlay: {fg}"
                        );
                    }
                }
                if codec == "h264"
                    && !software_fallback
                    && expected_hw_decode(&test_env.ffmpeg_info, accel, &source_video)
                {
                    assert!(
                        !main_upload,
                        "expected hardware-resident h264 without main hwupload \
                         ({range} wm={with_watermark}): {fg}"
                    );
                }
            }
        }
    }
}

/// Unlike the channel, a render failure fails the test.
pub async fn prescale_still_images(
    test_env: &TestEnv,
    pipeline: &mut Pipeline,
    cache_folder: &Path,
) {
    let cache =
        ffpipeline::still_image_cache::StillImageCache::new(cache_folder, Duration::from_hours(1));
    for bake in pipeline.still_image_bakes() {
        let ffpipeline::input::InputSource::Local(local) = &bake.input_source else {
            panic!("unexpected still image source {:?}", bake.input_source);
        };
        let path = cache
            .render(&test_env.ffmpeg, &bake, Path::new(&local.path))
            .await
            .unwrap_or_else(|e| panic!("still image render failed: {e}"));
        pipeline.use_baked_still_image(&bake, &path.to_string_lossy());
    }
}

pub async fn run_ffmpeg_pipeline(ffmpeg: &Path, pipeline: &Pipeline) -> (bool, String) {
    let args = pipeline.args();
    let envs = pipeline.envs();
    log::info!("optimized pipeline: {}", args.join(" "));

    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffmpeg)
            .args(args.iter().map(Cow::as_ref))
            .envs(
                envs.iter()
                    .map(|env| (env.key.as_str(), env.value.as_str())),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .output(),
    )
    .await
    .expect("ffmpeg timed out")
    .expect("failed to spawn ffmpeg");

    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if !output.status.success() {
        log::error!("ffmpeg exited with {}", output.status);
    }
    (output.status.success(), stderr)
}

/// r_frame_rate is guessed from timestamp deltas and is wrong for irregular fixtures
/// (480p_h264_sps_change.ts reports 240/1 for 30 fps content), so the expected source
/// rate comes from avg_frame_rate instead
pub async fn probe_avg_frame_rate(ffprobe: &Path, path: &Path) -> FrameRate {
    let output = ersatztv_core::process::command(ffprobe)
        .args(["-v", "error", "-select_streams", "v:0"])
        // not csv: a stream with side data (MPEG-2 CPB properties) gets an extra
        // empty field, so the value would come out as "30/1,"
        .args([
            "-show_entries",
            "stream=avg_frame_rate",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .await
        .expect("failed to spawn ffprobe");
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .next()
        .expect("no avg_frame_rate in source")
        .trim();
    FrameRate::parse(line)
}

pub fn find_first_segment(dir: &Path) -> PathBuf {
    find_segments(dir).swap_remove(0)
}

pub fn find_segments(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("failed to read output dir")
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path().extension().is_some_and(|ext| ext == "ts")
                && e.file_name().to_string_lossy().starts_with("segment_")
        })
        .collect();
    entries.sort_by_key(|e| e.file_name());
    assert!(
        !entries.is_empty(),
        "no segment files found in {}",
        dir.display()
    );
    entries.into_iter().map(|e| e.path()).collect()
}

/// The muxer can only cut on a keyframe, so an encoder that ignores forced keyframes
/// (e.g. h264_amf without `-forced_idr`) leaves segments far longer than `SEGMENT_SECONDS`.
pub async fn assert_segments_cut_on_keyframes(ffprobe: &Path, dir: &Path) {
    let durations: Vec<f64> = std::fs::read_to_string(dir.join("live.m3u8"))
        .expect("failed to read live.m3u8")
        .lines()
        .filter_map(|l| l.strip_prefix("#EXTINF:"))
        .map(|l| l.trim_end_matches(',').parse::<f64>().unwrap())
        .collect();
    assert!(
        durations.len() > 1,
        "expected more than one segment: {durations:?}"
    );
    // forced keyframes land on the segment boundary, give or take a frame
    let max = f64::from(SEGMENT_SECONDS) + 0.1;
    assert!(
        durations.iter().all(|d| *d <= max),
        "segment longer than {max}s: {durations:?}"
    );

    for segment in find_segments(dir) {
        let output = ersatztv_core::process::command(ffprobe)
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-read_intervals", "%+#1", "-show_entries", "packet=flags"])
            .args(["-of", "csv=p=0"])
            .arg(&segment)
            .output()
            .await
            .expect("failed to run ffprobe");
        let flags = String::from_utf8_lossy(&output.stdout);
        assert!(
            flags.trim().starts_with('K'),
            "{} does not start on a keyframe: {flags:?}",
            segment.display()
        );
    }
}

/// Catches an output that ends early with ffmpeg still exiting 0.
pub async fn assert_covers_duration(ffprobe: &Path, dir: &Path, duration: Duration) {
    let mut pts: Vec<f64> = Vec::new();
    for segment in find_segments(dir) {
        let output = ersatztv_core::process::command(ffprobe)
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(&segment)
            .output()
            .await
            .expect("failed to run ffprobe");
        pts.extend(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok()),
        );
    }
    let first = pts.iter().copied().fold(f64::INFINITY, f64::min);
    let last = pts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    // allow for a dropped frame or two at either end
    let covered = last - first;
    let wanted = duration.as_secs_f64() - 0.2;
    assert!(
        covered >= wanted,
        "output video covers {covered:.3}s of {:.3}s ({} packets)",
        duration.as_secs_f64(),
        pts.len()
    );
}

/// Mean luma of a box in each output frame, in frame order.
async fn box_luma(ffmpeg: &Path, segment: &Path, side: u32, x: u32, y: u32) -> Vec<f64> {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffmpeg)
            .args(["-nostdin", "-v", "error", "-i"])
            .arg(segment)
            .args(["-map", "0:v:0", "-an", "-vf"])
            .arg(format!(
                "crop={side}:{side}:{x}:{y},signalstats,metadata=print:key=lavfi.signalstats.YAVG:file=-"
            ))
            .args(["-f", "null", "-"])
            .output(),
    )
    .await
    .expect("luma check timed out")
    .expect("failed to decode output");
    assert!(
        output.status.success(),
        "luma check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("lavfi.signalstats.YAVG="))
        .filter_map(|v| v.trim().parse().ok())
        .collect()
}

/// For `TestWatermark::default()` (top left, 10% wide, 5% margins, frame-relative) over a
/// 4:3 source in 16:9 output, so the watermark sits in the left pillar and the mirrored box
/// in the right pillar is black. A watermark lost partway through fails on that frame.
pub async fn assert_watermark_on_every_frame(ffmpeg: &Path, dir: &Path, size: FrameSize) {
    let width = size.width;
    let mark = width / 10;
    let side = (mark / 3) & !1;
    let x = (width / 20 + (mark - side) / 2) & !1;
    let y = (size.height / 20 + (mark - side) / 2) & !1;
    let mirror_x = (width - x - side) & !1;
    for segment in find_segments(dir) {
        let marked = box_luma(ffmpeg, &segment, side, x, y).await;
        let bare = box_luma(ffmpeg, &segment, side, mirror_x, y).await;
        assert!(!marked.is_empty(), "no frames in {}", segment.display());
        assert_eq!(
            marked.len(),
            bare.len(),
            "frame count differs between boxes"
        );
        for (frame, (m, b)) in marked.iter().zip(&bare).enumerate() {
            assert!(
                m - b > 20.0,
                "no watermark in frame {frame} of {}: luma {m:.1} vs {b:.1} in the bare pillar",
                segment.display()
            );
        }
    }
}

pub fn assert_video(
    probe: &ProbeResult,
    codec: &str,
    size: FrameSize,
    frame_rate: &FrameRate,
    bit_depth: Option<u8>,
    accel: Option<HardwareAccel>,
) {
    let video = probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Video(v) => Some(v),
            _ => None,
        })
        .expect("no video stream found in output");
    assert_eq!(video.codec.to_lowercase(), codec, "unexpected video codec");
    if let Some(bit_depth) = bit_depth {
        assert_eq!(
            pix_fmt_bit_depth(&video.pix_fmt),
            bit_depth,
            "unexpected video bit depth (pix_fmt {})",
            video.pix_fmt
        );
        // libx264 picks 4:4:4 for rgb input
        assert!(
            pix_fmt_is_420(&video.pix_fmt),
            "unexpected video chroma subsampling (pix_fmt {})",
            video.pix_fmt
        );
    }
    assert_eq!(video.width, Some(size.width), "unexpected video width");
    assert_eq!(video.height, Some(size.height), "unexpected video height");
    assert!(
        frame_rates_equal(&video.frame_rate, frame_rate),
        "unexpected video frame rate: expected {}, got {}",
        frame_rate.r_frame_rate,
        video.frame_rate.r_frame_rate
    );

    // RKMPP encoders don't seem to set SAR
    if accel.is_none_or(|a| !matches!(a, HardwareAccel::Rkmpp(_))) {
        assert_eq!(
            video.sample_aspect_ratio,
            Some(String::from("1:1")),
            "unexpected SAR"
        );
    }
}

/// `PixelFormat::parse` falls back to yuv420p for unknown names, which would hide a mismatch here
fn pix_fmt_bit_depth(pix_fmt: &str) -> u8 {
    match pix_fmt {
        "yuv420p" | "yuvj420p" | "nv12" | "yuv422p" | "yuv444p" => 8,
        "yuv420p10le" | "p010le" | "yuv422p10le" | "yuv444p10le" => 10,
        _ => panic!("unknown bit depth for output pix_fmt {pix_fmt}"),
    }
}

fn pix_fmt_is_420(pix_fmt: &str) -> bool {
    matches!(
        pix_fmt,
        "yuv420p" | "yuvj420p" | "nv12" | "yuv420p10le" | "p010le"
    )
}

/// Compares frame rates as exact rationals so 30000/1001 != 30 and 60/2 == 30/1
fn frame_rates_equal(a: &FrameRate, b: &FrameRate) -> bool {
    fn rational(frame_rate: &FrameRate) -> Option<(u64, u64)> {
        let text = frame_rate.r_frame_rate.trim();
        match text.split_once('/') {
            Some((num, den)) => Some((num.parse().ok()?, den.parse().ok()?)),
            None => Some((text.parse().ok()?, 1)),
        }
    }

    match (rational(a), rational(b)) {
        (Some((an, ad)), Some((bn, bd))) => an * bd == bn * ad,
        _ => a.parsed_frame_rate == b.parsed_frame_rate,
    }
}

/// The output probe can't tell copy from a same-codec transcode.
fn assert_stream_copy(args: &[String], option: &str, copied: bool) {
    let codec = args
        .iter()
        .rposition(|a| a == option)
        .map(|i| args[i + 1].as_str())
        .unwrap_or_else(|| panic!("no {option} in pipeline args"));
    assert_eq!(
        codec == "copy",
        copied,
        "expected {option} {}, got {codec}",
        if copied { "copy" } else { "an encoder" }
    );
}

pub fn assert_audio(probe: &ProbeResult, codec: &str) {
    let audio = probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Audio(a) => Some(a),
            _ => None,
        })
        .expect("no audio stream found in output");
    assert_eq!(audio.codec, codec, "unexpected audio codec");
}

/// Leaked tones must be this far below the quietest wanted tone. Encoded and downmixed
/// output measures 20+ dB.
const TONE_SEPARATION_DB: f64 = 15.0;

pub async fn assert_channel_tones(
    ffmpeg: &Path,
    probe: &ProbeResult,
    path: &Path,
    channel_tones: &[&[u32]],
) {
    let channels = probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Audio(a) => Some(a.channels),
            _ => None,
        })
        .expect("no audio stream found in output");
    assert_eq!(
        channels as usize,
        channel_tones.len(),
        "unexpected audio channel count"
    );
    let all: std::collections::BTreeSet<u32> = channel_tones
        .iter()
        .flat_map(|t| t.iter().copied())
        .collect();
    for (channel, wanted) in channel_tones.iter().enumerate() {
        let mut levels = Vec::new();
        for &tone in &all {
            levels.push((tone, tone_level(ffmpeg, path, channel, tone).await));
        }
        let quietest_wanted = levels
            .iter()
            .filter(|(t, _)| wanted.contains(t))
            .map(|(_, l)| *l)
            .fold(f64::INFINITY, f64::min);
        assert!(
            quietest_wanted > -40.0,
            "channel {channel} is missing a tone in {wanted:?}: {levels:?}"
        );
        for (tone, level) in levels.iter().filter(|(t, _)| !wanted.contains(t)) {
            assert!(
                *level < quietest_wanted - TONE_SEPARATION_DB,
                "channel {channel} carries {tone} Hz, which belongs elsewhere: {levels:?}"
            );
        }
    }
}

pub async fn tone_level(ffmpeg: &Path, path: &Path, channel: usize, tone: u32) -> f64 {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffmpeg)
            .args(["-nostdin", "-hide_banner", "-nostats", "-i"])
            .arg(path)
            .args(["-map", "0:a:0", "-af"])
            .arg(tone_filter(channel, tone))
            .args(["-f", "null", "-"])
            .output(),
    )
    .await
    .expect("tone check timed out")
    .expect("failed to decode output audio");
    let stderr = String::from_utf8_lossy(&output.stderr);
    mean_volume(&stderr)
        .unwrap_or_else(|| panic!("no mean_volume for channel {channel} at {tone} Hz:\n{stderr}"))
}

pub fn tone_filter(channel: usize, tone: u32) -> String {
    format!("pan=mono|c0=c{channel},bandpass=f={tone}:t=q:w=20,volumedetect")
}

pub fn mean_volume(volumedetect_log: &str) -> Option<f64> {
    volumedetect_log
        .split("mean_volume: ")
        .nth(1)?
        .split(' ')
        .next()?
        .parse()
        .ok()
}

/// one 30 fps video frame plus one AAC frame
const AV_ALIGNMENT_TOLERANCE: f64 = 0.06;
/// bidirectional end-alignment tolerance (catches both audio truncation and `apad` overshoot)
const AV_END_ALIGNMENT_TOLERANCE: f64 = 0.25;

async fn stream_packet_ranges(
    ffprobe: &Path,
    paths: &[PathBuf],
) -> std::collections::HashMap<String, (f64, f64)> {
    let mut ranges: std::collections::HashMap<String, (f64, f64)> = Default::default();
    for path in paths {
        let output = ersatztv_core::process::command(ffprobe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "packet=codec_type,pts_time,duration_time",
            ])
            .args(["-of", "csv=p=0"])
            .arg(path)
            .output()
            .await
            .expect("failed to run ffprobe");
        let packets = String::from_utf8_lossy(&output.stdout);

        for line in packets.lines() {
            // ffprobe adds an empty side data field
            let fields: Vec<&str> = line.split(',').collect();
            let [codec_type, pts, duration, ..] = fields[..] else {
                continue;
            };
            let (Ok(pts), Ok(duration)) = (pts.parse::<f64>(), duration.parse::<f64>()) else {
                continue;
            };
            let range = ranges
                .entry(codec_type.to_owned())
                .or_insert((f64::MAX, f64::MIN));
            range.0 = range.0.min(pts);
            range.1 = range.1.max(pts + duration);
        }
    }
    ranges
}

#[allow(dead_code)]
pub async fn assert_av_aligned(ffprobe: &Path, path: &Path) {
    let ranges = stream_packet_ranges(ffprobe, &[path.to_path_buf()]).await;
    let video = ranges.get("video").expect("no video packets");
    let audio = ranges.get("audio").expect("no audio packets");
    // a copy cut by -t can end the video before the audio
    assert!(
        (video.0 - audio.0).abs() < AV_ALIGNMENT_TOLERANCE
            && audio.1 > video.1 - AV_ALIGNMENT_TOLERANCE,
        "audio {audio:?} and video {video:?} are not aligned"
    );
}

pub async fn assert_av_end_aligned(ffprobe: &Path, dir: &Path, expected_duration: Duration) {
    let segments = find_segments(dir);
    let ranges = stream_packet_ranges(ffprobe, &segments).await;
    let video = ranges.get("video").expect("no video packets");
    let audio = ranges.get("audio").expect("no audio packets");
    let video_duration = video.1 - video.0;
    let expected = expected_duration.as_secs_f64();

    assert!(
        (video.0 - audio.0).abs() < AV_ALIGNMENT_TOLERANCE,
        "audio {audio:?} and video {video:?} start times are not aligned"
    );
    assert!(
        (audio.1 - video.1).abs() < AV_END_ALIGNMENT_TOLERANCE,
        "audio {audio:?} and video {video:?} end times are not aligned (diff {:.3}s)",
        audio.1 - video.1
    );
    assert!(
        video_duration >= expected - 0.2 && video_duration <= expected + 0.25,
        "video duration {video_duration:.3}s does not cover expected {expected:.3}s (video {video:?}, audio {audio:?})"
    );
}

/// Production replaces missing audio with lavfi silence, a distinct input.
fn input_has_distinct_audio(input: &InputSettings) -> bool {
    input.audio_input.probe_result.path != input.video_input.probe_result.path
        || !input
            .audio_input
            .probe_result
            .streams
            .iter()
            .any(|s| matches!(s, ProbeResultStream::Audio(_)))
}

/// Independently mirrors `can_reopen_input` / `own_input_keeps_sync` for fixed-pool QSV.
fn input_audio_reopens_on_fixed_qsv(input: &InputSettings) -> bool {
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
    matches!(input.audio_input.input_source, InputSource::Local(_))
        && input
            .audio_input
            .probe_result
            .format_name
            .as_deref()
            .is_some_and(|name| !name.split(',').any(|n| TS_DISCONT.contains(&n)))
}

fn expected_audio_shares_demuxer(
    ffmpeg_info: &FfmpegInfo,
    accel: Option<&HardwareAccel>,
    distinct_audio_input: bool,
    audio_reopens_on_fixed_qsv: bool,
    has_loudnorm: bool,
) -> bool {
    if distinct_audio_input {
        return false;
    }
    if ffmpeg_info
        .capabilities()
        .shortest_schedules_separate_inputs
    {
        match accel {
            Some(HardwareAccel::Rkmpp(_)) if has_loudnorm => return false,
            Some(HardwareAccel::Qsv(qsv))
                if qsv.capabilities.requires_fixed_pool() && audio_reopens_on_fixed_qsv =>
            {
                return false;
            }
            _ => {}
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn assert_shortest_video_buf_duration(
    ffmpeg_info: &FfmpegInfo,
    accel: Option<&HardwareAccel>,
    source: &ProbeResultVideoStream,
    video_copied: bool,
    audio_copied: bool,
    has_loudnorm: bool,
    distinct_audio_input: bool,
    audio_reopens_on_fixed_qsv: bool,
    args: &[String],
) {
    assert!(
        !args.iter().any(|a| a == "-shortest_buf_duration"),
        "legacy global -shortest_buf_duration must not be emitted: {args:?}"
    );
    let expect_software_fallback = accel.is_some_and(|a| {
        expected_software_fallback(
            ffmpeg_info,
            a,
            source,
            audio_copied,
            has_loudnorm,
            distinct_audio_input,
            audio_reopens_on_fixed_qsv,
        )
    });
    let effective_accel = (!expect_software_fallback).then_some(accel).flatten();
    let audio_shares_demuxer = expected_audio_shares_demuxer(
        ffmpeg_info,
        effective_accel,
        distinct_audio_input,
        audio_reopens_on_fixed_qsv,
        has_loudnorm,
    );
    let expect_early_release = ffmpeg_info.capabilities().shortest_video_early_release
        && !video_copied
        && !audio_copied
        && has_loudnorm
        && audio_shares_demuxer;
    let actual = args
        .windows(2)
        .find(|a| a[0] == "-shortest_video_buf_duration")
        .map(|a| a[1].as_str());
    assert_eq!(
        actual,
        expect_early_release.then_some("0.100"),
        "unexpected -shortest_video_buf_duration (accel={accel:?}, fallback={expect_software_fallback}, shared={audio_shares_demuxer}): {args:?}"
    );
}

fn expected_hw_decode(
    ffmpeg_info: &FfmpegInfo,
    accel: &HardwareAccel,
    source: &ProbeResultVideoStream,
) -> bool {
    let caps = ffmpeg_info.capabilities();
    let pixel_format = PixelFormat::parse(&source.pix_fmt);
    match accel {
        HardwareAccel::Amf(amf) => {
            if !caps.amf_decode_reliable {
                return false;
            }
            let amf_decoder = match source.codec.as_str() {
                "av1" => Some("av1_amf"),
                "h264" => Some("h264_amf"),
                "hevc" => Some("hevc_amf"),
                "vp9" => Some("vp9_amf"),
                _ => None,
            };
            if !amf_decoder.is_some_and(|d| ffmpeg_info.has_decoder(d)) {
                return false;
            }
            let can_decode_pq_tonemap = source.color_params.is_pq()
                && amf.capabilities.can_tonemap()
                && source
                    .codec
                    .parse::<VideoFormat>()
                    .is_ok_and(|f| amf.capabilities.can_decode(&f, &pixel_format));
            accel.can_decode(&source.codec, &source.profile, &pixel_format) || can_decode_pq_tonemap
        }
        HardwareAccel::Rkmpp(_) => {
            (caps.rkmpp_nv15_swscale_safe || pixel_format.bit_depth() != 10)
                && accel.can_decode(&source.codec, &source.profile, &pixel_format)
        }
        HardwareAccel::VideoToolbox(_) => {
            // VT encoders need limited range, converted by a software filter before upload; HDR
            // is tonemapped to limited range anyway
            let is_hdr = source.dv_profile == Some(5) || source.color_params.is_hdr();
            if !is_hdr && source.color_params.color_range.as_deref() == Some("pc") {
                return false;
            }
            if cfg!(target_arch = "x86_64")
                && !caps.videotoolbox_hw_decode_fallback_reliable
                && source.codec == "h264"
                && source.refs.is_some_and(|r| r >= 11)
            {
                return false;
            }
            accel.can_decode_stream(source)
        }
        HardwareAccel::Qsv(_) => {
            caps.qsv_decode_reliable
                && accel.can_decode(&source.codec, &source.profile, &pixel_format)
        }
        HardwareAccel::Cuda(_) | HardwareAccel::Vaapi(_) | HardwareAccel::Vulkan(_) => {
            accel.can_decode(&source.codec, &source.profile, &pixel_format)
        }
    }
}

fn expected_software_fallback(
    ffmpeg_info: &FfmpegInfo,
    accel: &HardwareAccel,
    source: &ProbeResultVideoStream,
    audio_copied: bool,
    has_loudnorm: bool,
    distinct_audio_input: bool,
    audio_reopens_on_fixed_qsv: bool,
) -> bool {
    let caps = ffmpeg_info.capabilities();
    let HardwareAccel::Qsv(qsv) = accel else {
        return false;
    };
    let windows_fixed_pool = cfg!(target_os = "windows")
        && !caps.qsv_fixed_pool_d3d11_reliable
        && qsv.capabilities.requires_fixed_pool();
    let shortest_fixed_pool = !caps.shortest_schedules_separate_inputs
        && !audio_copied
        && qsv.capabilities.requires_fixed_pool()
        && (has_loudnorm || distinct_audio_input);
    let loudnorm_shared_fixed_pool = !caps.shortest_video_early_release
        && !audio_copied
        && qsv.capabilities.requires_fixed_pool()
        && has_loudnorm
        && expected_audio_shares_demuxer(
            ffmpeg_info,
            Some(accel),
            distinct_audio_input,
            audio_reopens_on_fixed_qsv,
            has_loudnorm,
        );
    let qsv_mpeg2 = source.codec == "mpeg2video" && !expected_hw_decode(ffmpeg_info, accel, source);
    windows_fixed_pool || shortest_fixed_pool || loudnorm_shared_fixed_pool || qsv_mpeg2
}

fn expected_encoder(
    ffmpeg_info: &FfmpegInfo,
    accel: &HardwareAccel,
    source: &ProbeResultVideoStream,
    source_is_hdr: bool,
    format: EncodeFormat,
    bit_depth: u8,
    expect_software_fallback: bool,
) -> &'static str {
    let software = match format {
        EncodeFormat::Mpeg2Video => "mpeg2video",
        EncodeFormat::H264 => "libx264",
        EncodeFormat::Hevc => "libx265",
    };
    if expect_software_fallback || !accel.can_encode(&format, bit_depth) {
        return software;
    }

    let caps = ffmpeg_info.capabilities();
    let captioned_mpeg2_or_hevc = source.closed_captions == Some(true)
        && matches!(source.codec.as_str(), "mpeg2video" | "hevc");

    let hw_codec = match (accel, format) {
        (HardwareAccel::Amf(_), EncodeFormat::H264) => Some("h264_amf"),
        (HardwareAccel::Amf(_), EncodeFormat::Hevc)
            if !caps.amf_hevc_metadata_reliable && source_is_hdr =>
        {
            None
        }
        (HardwareAccel::Amf(_), EncodeFormat::Hevc) => Some("hevc_amf"),
        (HardwareAccel::Cuda(_), EncodeFormat::H264) => Some("h264_nvenc"),
        (HardwareAccel::Cuda(_), EncodeFormat::Hevc) => Some("hevc_nvenc"),
        (HardwareAccel::Qsv(_), EncodeFormat::H264)
            if !caps.skipped_picture_captions_reliable && captioned_mpeg2_or_hevc =>
        {
            None
        }
        (HardwareAccel::Qsv(_), EncodeFormat::H264) => Some("h264_qsv"),
        (HardwareAccel::Qsv(_), EncodeFormat::Hevc) => Some("hevc_qsv"),
        (HardwareAccel::Qsv(_), EncodeFormat::Mpeg2Video) => Some("mpeg2_qsv"),
        (HardwareAccel::Rkmpp(_), EncodeFormat::H264) if bit_depth == 8 => Some("h264_rkmpp"),
        (HardwareAccel::Rkmpp(_), EncodeFormat::Hevc) if bit_depth == 8 => Some("hevc_rkmpp"),
        (HardwareAccel::Vaapi(_), EncodeFormat::H264)
            if !caps.skipped_picture_captions_reliable && captioned_mpeg2_or_hevc =>
        {
            None
        }
        (HardwareAccel::Vaapi(_), EncodeFormat::H264) => Some("h264_vaapi"),
        (HardwareAccel::Vaapi(vaapi), EncodeFormat::Hevc)
            if !caps.vaapi_hevc_surface_alignment && vaapi.capabilities.is_mesa_radeonsi() =>
        {
            None
        }
        (HardwareAccel::Vaapi(_), EncodeFormat::Hevc) => Some("hevc_vaapi"),
        (HardwareAccel::Vaapi(_), EncodeFormat::Mpeg2Video) => Some("mpeg2_vaapi"),
        (HardwareAccel::VideoToolbox(_), _)
            if !caps.videotoolbox_caption_sei_reliable && source.closed_captions == Some(true) =>
        {
            None
        }
        (HardwareAccel::VideoToolbox(_), EncodeFormat::H264) => Some("h264_videotoolbox"),
        (HardwareAccel::VideoToolbox(_), EncodeFormat::Hevc) => Some("hevc_videotoolbox"),
        (HardwareAccel::Vulkan(_), EncodeFormat::H264) => Some("h264_vulkan"),
        (HardwareAccel::Vulkan(_), EncodeFormat::Hevc) => Some("hevc_vulkan"),
        _ => None,
    };

    hw_codec
        .filter(|codec| ffmpeg_info.has_encoder(codec))
        .unwrap_or(software)
}

/// The output assertions cannot tell hardware output from a software fallback, so the
/// pipeline must agree with what the accel's raw capability probe and FFmpeg profile allow
/// (independently of production `make_decoder` / `codec_for_format` selection).
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn assert_accel_usage(
    ffmpeg_info: &FfmpegInfo,
    accel: &HardwareAccel,
    source: &ProbeResultVideoStream,
    source_is_hdr: bool,
    video_format: Option<EncodeFormat>,
    bit_depth: u8,
    audio_copied: bool,
    has_loudnorm: bool,
    distinct_audio_input: bool,
    audio_reopens_on_fixed_qsv: bool,
    args: &[impl AsRef<str>],
) {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let cmd = args.join(" ");

    let hw_decode = args.contains(&"-hwaccel");
    let Some(format) = video_format else {
        assert!(
            !hw_decode,
            "{accel} used hardware decode for video stream copy"
        );
        return;
    };
    if source.rotation_degrees() != 0 {
        assert!(
            cmd.contains("transpose") || cmd.contains("hflip,vflip"),
            "rotated source must be rotated by the pipeline"
        );
    }
    let expect_software_fallback = expected_software_fallback(
        ffmpeg_info,
        accel,
        source,
        audio_copied,
        has_loudnorm,
        distinct_audio_input,
        audio_reopens_on_fixed_qsv,
    );
    let expect_hw_decode =
        !expect_software_fallback && expected_hw_decode(ffmpeg_info, accel, source);
    if expect_hw_decode {
        assert!(
            hw_decode,
            "{accel} reports it can decode {} {} but the pipeline used software decode",
            source.codec, source.pix_fmt
        );
    } else {
        assert!(
            !hw_decode,
            "{accel} should use software decode for {} {} on this FFmpeg build",
            source.codec, source.pix_fmt
        );
    }

    let actual = args
        .iter()
        .rposition(|a| *a == "-vcodec")
        .map(|i| args[i + 1])
        .expect("no -vcodec in pipeline args");
    let expected = expected_encoder(
        ffmpeg_info,
        accel,
        source,
        source_is_hdr,
        format,
        bit_depth,
        expect_software_fallback,
    );
    assert_eq!(
        actual, expected,
        "{accel} expected {expected} for {bit_depth}-bit {format} but the pipeline used {actual}"
    );

    let filter_graph = args
        .windows(2)
        .filter(|w| w[0] == "-filter_complex")
        .map(|w| w[1])
        .collect::<Vec<_>>()
        .join(";");
    let caps = ffmpeg_info.capabilities();
    if expect_software_fallback {
        for hw_filter in [
            "vpp_qsv",
            "overlay_qsv",
            "vpp_amf",
            "pad_amf",
            "overlay_amf",
            "scale_cuda",
            "overlay_cuda",
            "scale_vaapi",
            "overlay_vaapi",
            "scale_vt",
            "scale_vulkan",
            "bwdif_vulkan",
        ] {
            assert!(
                !filter_graph.contains(hw_filter),
                "software fallback pipeline unexpectedly used hardware filter {hw_filter}: {filter_graph}"
            );
        }
    } else {
        match accel {
            HardwareAccel::Amf(_) if !caps.amf_vpp_reliable => {
                for f in ["vpp_amf", "pad_amf", "overlay_amf"] {
                    assert!(
                        !filter_graph.contains(f),
                        "conservative AMF pipeline should not use {f}: {filter_graph}"
                    );
                }
            }
            HardwareAccel::Cuda(_) if !caps.hw_overlay_honors_visible_size => {
                assert!(
                    !filter_graph.contains("overlay_cuda"),
                    "conservative CUDA pipeline should not use overlay_cuda: {filter_graph}"
                );
            }
            HardwareAccel::Vaapi(_) if !caps.vaapi_libplacebo_tonemap_safe && source_is_hdr => {
                assert!(
                    !filter_graph.contains("libplacebo"),
                    "conservative VAAPI HDR pipeline should not use libplacebo: {filter_graph}"
                );
            }
            HardwareAccel::Vulkan(vulkan) if hw_decode => {
                if !caps.vulkan_temporal_filter_lock_safe
                    && vulkan.capabilities.decode_dpb_coincide()
                {
                    assert!(
                        !filter_graph.contains("bwdif_vulkan"),
                        "conservative COINCIDE Vulkan pipeline should not use bwdif_vulkan: {filter_graph}"
                    );
                }
                if !caps.scale_vulkan_honors_frame_size {
                    assert!(
                        !filter_graph.contains("scale_vulkan"),
                        "conservative Vulkan pipeline should not use scale_vulkan on decoder frames: {filter_graph}"
                    );
                }
            }
            _ => {}
        }
    }
}

// tonemapped SDR output can still carry HDR10 SEI from the filter graph's output link
pub async fn assert_no_hdr_side_data(ffprobe: &Path, path: &Path) {
    let output = tokio::time::timeout(
        Duration::from_secs(30),
        ersatztv_core::process::command(ffprobe)
            .args(["-v", "error", "-select_streams", "v:0"])
            .args(["-read_intervals", "%+#5", "-show_entries"])
            .args(["frame_side_data=side_data_type:stream_side_data=side_data_type"])
            .args(["-of", "csv=p=0"])
            .arg(path)
            .output(),
    )
    .await
    .expect("side data probe timed out")
    .expect("failed to run ffprobe");
    assert!(
        output.status.success(),
        "side data probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let side_data = String::from_utf8_lossy(&output.stdout);
    for hdr in ["Mastering display metadata", "Content light level metadata"] {
        assert!(
            !side_data.contains(hdr),
            "SDR output still carries HDR side data: {}",
            side_data.trim()
        );
    }
}

// this helps catch cases where e.g. vpp_qsv=tonemap=1 silently no-ops
pub fn assert_sdr_output(probe: &ProbeResult) {
    let video = probe
        .streams
        .iter()
        .find_map(|s| match s {
            ProbeResultStream::Video(v) => Some(v),
            _ => None,
        })
        .expect("no video stream found in output");
    assert!(
        !video.color_params.is_hdr(),
        "output is still tagged HDR: {:?}",
        video.color_params
    );
    assert_eq!(
        video.color_params.color_transfer.as_deref(),
        Some("bt709"),
        "tonemapped output should be tagged bt709: {:?}",
        video.color_params
    );
}
