use std::time::Duration;

use enum_dispatch::enum_dispatch;
use time::OffsetDateTime;

use crate::accel;
use crate::color::FrameColor;
use crate::ffmpeg_info::{FfmpegInfo, KnownVideoFilter};
use crate::frame_rate::FrameRate;
use crate::frame_size::FrameSize;
use crate::input::{PeriodicClock, PeriodicTiming, WatermarkTiming};
use crate::output_settings::{BwdifOptions, ScalingMode, W3fdifOptions, YadifOptions};
use crate::pipeline::{FrameState, FrameSurface, HdrFormat, PixelFormat, Sampling};

#[derive(Debug, Clone, Default)]
pub struct SoftwareDeinterlaceOptions {
    pub bwdif: BwdifOptions,
    pub w3fdif: W3fdifOptions,
    pub yadif: YadifOptions,
}

#[derive(Debug, Clone)]
pub enum SoftwareDeinterlaceFilter {
    Bwdif(BwdifOptions),
    Yadif(YadifOptions),
    W3fdif(W3fdifOptions),
}

#[enum_dispatch]
pub trait VideoFilterOp {
    fn evaluate(&self, state: &FrameState, ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter>;
    fn apply_to(&self, state: &mut FrameState);
    fn required_surface(&self) -> Option<FrameSurface>;
    fn as_arg(&self) -> Option<String>;
    /// Whether the filter (including hardware replacements) may preserve input surfaces.
    fn passes_frames_through(&self, _state: &FrameState) -> bool {
        false
    }
    /// A surface used only inside the filter. Its device must still be initialized.
    fn internal_surface(&self) -> Option<FrameSurface> {
        None
    }
}

#[derive(Debug, Clone)]
#[enum_dispatch(VideoFilterOp)]
pub enum VideoFilter {
    HwUpload(HwUploadFilter),
    HwDownload(HwDownloadFilter),
    Scale(ScaleFilter),
    Pad(PadFilter),
    Loop(LoopFilter),
    StillImageBoundary(StillImageBoundaryFilter),
    Fps(FpsFilter),
    Format(FormatFilter),
    ColorRange(ColorRangeFilter),
    NormalizeChroma(NormalizeChromaFilter),
    ToneMap(ToneMapFilter),
    Deinterlace(DeinterlaceFilter),
    Transpose(TransposeFilter),
    HwMap(HwMapFilter),
    Subtitles(SubtitlesFilter),
    SubtitleImageScale(SubtitleImageScaleFilter),
    ColorChannelMixer(ColorChannelMixerFilter),
    Fade(FadeFilter),
    Crop(CropFilter),
    Clip(ClipFilter),
    Dv5Workaround(Dv5WorkaroundFilter),
    EnsureAlpha(EnsureAlphaFilter),
    SetSar(SetSarFilter),
    // AMF hardware filters
    VppAmf(accel::amf::VppAmf),
    PadAmf(accel::amf::PadAmf),
    // CUDA hardware filters
    ScaleCuda(accel::cuda::ScaleCuda),
    PadCuda(accel::cuda::PadCuda),
    FormatCuda(accel::cuda::FormatCuda),
    HwUploadCudaWorkaround(accel::cuda::HwUploadCudaWorkaround),
    LibplaceboCuda(accel::cuda::LibplaceboCuda),
    DeinterlaceCuda(accel::cuda::DeinterlaceCuda),
    TransposeCuda(accel::cuda::TransposeCuda),
    // VAAPI hardware filters
    DeinterlaceVaapi(accel::vaapi::DeinterlaceVaapi),
    ScaleVaapi(accel::vaapi::ScaleVaapi),
    PadVaapi(accel::vaapi::PadVaapi),
    FormatVaapi(accel::vaapi::FormatVaapi),
    TonemapVaapi(accel::vaapi::TonemapVaapi),
    LibplaceboVaapi(accel::vaapi::LibplaceboVaapi),
    TransposeVaapi(accel::vaapi::TransposeVaapi),
    // OpenCL hardware filters
    PadOpencl(accel::opencl::PadOpencl),
    TonemapOpencl(accel::opencl::TonemapOpencl),
    // RKRGA hardware filters
    FormatRkrga(accel::rkmpp::FormatRkrga),
    ScaleRkrga(accel::rkmpp::ScaleRkrga),
    // QSV hardware filters
    VppQsv(accel::qsv::VppQsv),
    CopyQsv(accel::qsv::CopyQsv),
    // Vulkan hardware filters
    ScaleVulkan(accel::vulkan::ScaleVulkan),
    LibplaceboVulkan(accel::vulkan::LibplaceboVulkan),
    BwdifVulkan(accel::vulkan::BwdifVulkan),
    // VideoToolbox hardware filters
    ScaleVt(accel::video_toolbox::ScaleVt),
    PadVideoToolbox(accel::video_toolbox::PadVideoToolbox),
    YadifVideoToolbox(accel::video_toolbox::YadifVideoToolbox),
    TransposeVt(accel::video_toolbox::TransposeVt),
}

// --- Software filter structs ---

#[derive(Debug, Clone)]
pub struct HwUploadFilter {
    pub target_surface: FrameSurface,
    pub source_format: PixelFormat,
}

impl HwUploadFilter {
    fn target_pixel_format(surface: &FrameSurface, pixel_format: &PixelFormat) -> PixelFormat {
        match (&surface, pixel_format.bit_depth(), pixel_format.has_alpha()) {
            (_, 10.., _) => PixelFormat::P010,
            (FrameSurface::Amf, 8, true) => PixelFormat::Bgra,
            (FrameSurface::Cuda, 8, true) => PixelFormat::Yuva420p,
            (FrameSurface::Vaapi, 8, true) => PixelFormat::Bgra,
            (FrameSurface::Qsv, 8, true) => PixelFormat::Bgra,
            (FrameSurface::VideoToolbox, 8, true) => PixelFormat::Bgra,
            // libplacebo swaps red and blue in uploaded bgra
            (FrameSurface::Vulkan, 8, true) => PixelFormat::Rgba,
            _ => PixelFormat::Nv12,
        }
    }
}

impl VideoFilterOp for HwUploadFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.surface = self.target_surface;
        state.pixel_format = Self::target_pixel_format(&state.surface, &state.pixel_format);
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        None
    }

    fn as_arg(&self) -> Option<String> {
        let target_format = Self::target_pixel_format(&self.target_surface, &self.source_format);

        let format_filter = if self.source_format == target_format {
            String::new()
        } else {
            format!("format={},", target_format.as_arg())
        };

        match &self.target_surface {
            FrameSurface::Amf => Some(format!("{format_filter}hwupload")),
            // hwupload_cuda opens its own CUDA context; derive reuses -init_hw_device cuda
            // (directly, or through vk@nv when the filter device is Vulkan)
            FrameSurface::Cuda => Some(format!("{format_filter}hwupload=derive_device=cuda")),
            FrameSurface::Rkmpp => Some(format!("{format_filter}hwupload")),

            // don't pass extra_hw_frames here; it triggers bugs with filter graph reinit
            FrameSurface::Qsv => Some(format!("{format_filter}hwupload")),

            // with libplacebo on vaapi, the filter device is vulkan
            FrameSurface::Vaapi => Some(format!("{format_filter}hwupload=derive_device=vaapi")),
            FrameSurface::Vulkan => Some(format!("{format_filter}hwupload")),
            FrameSurface::VideoToolbox => Some(format!("{format_filter}hwupload")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct HwDownloadFilter {
    pub target_pixel_format: PixelFormat,
}

impl VideoFilterOp for HwDownloadFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.surface = FrameSurface::System;
        state.pixel_format = self.target_pixel_format;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        None
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!(
            "hwdownload,format={}",
            self.target_pixel_format.as_arg()
        ))
    }
}

/// Not `fast_bilinear`: it aliases when it downscales. `bicubic` adds less than 1% to a software
/// transcode.
pub const DEFAULT_SCALE_FLAGS: &str = "bicubic";

fn scale_flags(flags: Option<&str>) -> &str {
    flags.unwrap_or(DEFAULT_SCALE_FLAGS)
}

#[derive(Debug, Clone)]
pub struct ScaleFilter {
    pub size: Option<FrameSize>,
    pub scaling_mode: ScalingMode,
    pub input_is_anamorphic: bool,
    pub flags: Option<String>,
}

impl VideoFilterOp for ScaleFilter {
    fn passes_frames_through(&self, state: &FrameState) -> bool {
        // A SAR-only correction becomes a passthrough vpp_qsv followed by setsar.
        self.size.is_none_or(|size| size == state.size)
    }

    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        let target = self.size?;
        if state.size == target && !state.is_anamorphic {
            return None;
        }

        let size = match self.scaling_mode {
            ScalingMode::ScaleAndPad => target.square_pixel_size_contain(state),
            ScalingMode::Stretch => target,
            ScalingMode::Crop => target.square_pixel_size_cover(state),
        };

        if self.scaling_mode == ScalingMode::Crop && size == state.size && !state.is_anamorphic {
            return None;
        }

        Some(
            ScaleFilter {
                size: Some(size),
                scaling_mode: self.scaling_mode,
                input_is_anamorphic: state.is_anamorphic,
                flags: self.flags.clone(),
            }
            .into(),
        )
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.set_square_pixels();
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        // force_original_aspect_ratio must not be used because it ignores sar
        self.size.map(|size| {
            format!(
                "scale={}:{}:flags={},setsar=1",
                size.width,
                size.height,
                scale_flags(self.flags.as_deref())
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct PadFilter {
    pub size: Option<FrameSize>,
    pub scaling_mode: ScalingMode,
}

impl VideoFilterOp for PadFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if self.scaling_mode != ScalingMode::ScaleAndPad {
            return None;
        }

        match &self.size {
            Some(target) if state.size != *target => Some(self.clone().into()),
            _ => None,
        }
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::System;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        self.size
            .as_ref()
            .map(|size| format!("pad={}:{}:-1:-1:color=black", size.width, size.height))
    }
}

/// Ends a looped still image's static filters, which are rendered once. Emits nothing.
#[derive(Debug, Clone)]
pub struct StillImageBoundaryFilter;

impl VideoFilterOp for StillImageBoundaryFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        Some(self.clone().into())
    }

    fn apply_to(&self, _state: &mut FrameState) {}

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct LoopFilter {
    pub is_still_image: bool,
    /// `None` loops forever
    pub loops: Option<u32>,
}

impl VideoFilterOp for LoopFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if self.is_still_image {
            Some(self.clone().into())
        } else {
            None
        }
    }

    fn apply_to(&self, _state: &mut FrameState) {}

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        match self.loops {
            Some(loops) => Some(format!("loop={loops}:1")),
            None => Some(String::from("loop=-1:1")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct FpsFilter {
    pub frame_rate: Option<FrameRate>,
}

impl VideoFilterOp for FpsFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        self.frame_rate.as_ref().map(|_| self.clone().into())
    }

    fn apply_to(&self, _state: &mut FrameState) {}

    // fps only changes timing, so any surface works
    fn required_surface(&self) -> Option<FrameSurface> {
        None
    }

    fn as_arg(&self) -> Option<String> {
        self.frame_rate
            .as_ref()
            .map(|frame_rate| format!("fps={}", frame_rate.r_frame_rate))
    }

    fn passes_frames_through(&self, _state: &FrameState) -> bool {
        true
    }
}

#[derive(Debug, Clone)]
pub struct FormatFilter {
    pub format: PixelFormat,
}

impl VideoFilterOp for FormatFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if state.pixel_format == self.format {
            None
        } else {
            Some(self.clone().into())
        }
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.format;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("format={}", self.format.as_arg()))
    }
}

/// Overlay uses one range for both inputs: a full-range secondary (JPEG) expands a main
/// converted before the overlay, and YUV hardware overlays fail on a range mismatch.
#[derive(Debug, Clone)]
pub struct ColorRangeFilter {
    pub full_range: bool,
}

impl VideoFilterOp for ColorRangeFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        Some(self.clone().into())
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.color.set_full_range(self.full_range);
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        let range = if self.full_range { "pc" } else { "tv" };
        Some(format!("format=color_ranges={range}"))
    }
}

#[derive(Debug, Clone)]
pub struct NormalizeChromaFilter;

impl VideoFilterOp for NormalizeChromaFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        match (
            state.pixel_format.sampling(),
            state.pixel_format.bit_depth(),
        ) {
            (Sampling::Yuv420, 12 | 16) => Some(
                FormatFilter {
                    format: PixelFormat::Yuv420p10le,
                }
                .into(),
            ),
            (Sampling::Yuv420 | Sampling::Rgb, _) => None,
            (Sampling::Yuv444 | Sampling::Yuv422, 8) => Some(
                FormatFilter {
                    format: PixelFormat::Yuv420p,
                }
                .into(),
            ),
            (Sampling::Yuv444 | Sampling::Yuv422, _) => Some(
                FormatFilter {
                    format: PixelFormat::Yuv420p10le,
                }
                .into(),
            ),
        }
    }

    fn apply_to(&self, _state: &mut FrameState) {}

    fn required_surface(&self) -> Option<FrameSurface> {
        None
    }

    fn as_arg(&self) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct ToneMapFilter {
    pub algorithm: Option<String>,
    pub output_format: PixelFormat,
}

impl VideoFilterOp for ToneMapFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if state.hdr_format != HdrFormat::None {
            Some(self.clone().into())
        } else {
            None
        }
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.output_format;
        state.apply_tonemap();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,tonemap=tonemap={}:desat=0,zscale=t=bt709:m=bt709:r=tv,format={}",
            self.algorithm.as_deref().unwrap_or("linear"),
            self.output_format.as_arg()
        ))
    }
}

#[derive(Debug, Clone)]
pub struct DeinterlaceFilter {
    pub filter: SoftwareDeinterlaceFilter,
    pub options: SoftwareDeinterlaceOptions,
    pub input_is_interlaced: bool,
}

impl VideoFilterOp for DeinterlaceFilter {
    fn evaluate(&self, _state: &FrameState, ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if self.input_is_interlaced {
            let best = ffmpeg_info.find_best_fit(&[
                KnownVideoFilter::Yadif,
                KnownVideoFilter::Bwdif,
                KnownVideoFilter::W3fdif,
            ]);

            if let Some(known_filter) = best {
                let software_filter = match known_filter {
                    KnownVideoFilter::Yadif => {
                        SoftwareDeinterlaceFilter::Yadif(self.options.yadif.clone())
                    }
                    KnownVideoFilter::Bwdif => {
                        SoftwareDeinterlaceFilter::Bwdif(self.options.bwdif.clone())
                    }
                    KnownVideoFilter::W3fdif => {
                        SoftwareDeinterlaceFilter::W3fdif(self.options.w3fdif.clone())
                    }
                    _ => return None,
                };
                return Some(
                    DeinterlaceFilter {
                        filter: software_filter,
                        // unused after this point
                        options: SoftwareDeinterlaceOptions::default(),
                        input_is_interlaced: self.input_is_interlaced,
                    }
                    .into(),
                );
            }
        }

        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.is_interlaced = false;
        state.pixel_format = state.pixel_format.planar();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        match &self.filter {
            SoftwareDeinterlaceFilter::Yadif(options) => {
                let mode = options.mode.as_deref().unwrap_or("0");
                Some(format!("yadif={mode}"))
            }
            SoftwareDeinterlaceFilter::Bwdif(options) => {
                let mode = options.mode.as_deref().unwrap_or("0");
                Some(format!("bwdif={mode}"))
            }
            SoftwareDeinterlaceFilter::W3fdif(options) => {
                let mode = options.mode.as_deref().unwrap_or("0");
                Some(format!("w3fdif=mode={mode}"))
            }
        }
    }
}

/// Discriminants are the `dir`/`transpose` option values shared by ffmpeg's transpose filters
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransposeDir {
    Clock = 1,
    CClock = 2,
    Reversal = 4,
}

impl TransposeDir {
    /// ffprobe reports `av_display_rotation_get` (counter-clockwise positive) while ffmpeg's
    /// autorotate applies the negated angle, so a probed 270 is a clockwise quarter turn
    pub fn from_rotation(degrees: i32) -> Option<TransposeDir> {
        match degrees {
            270 => Some(TransposeDir::Clock),
            90 => Some(TransposeDir::CClock),
            180 => Some(TransposeDir::Reversal),
            _ => None,
        }
    }

    pub fn is_quarter_turn(&self) -> bool {
        matches!(self, TransposeDir::Clock | TransposeDir::CClock)
    }
}

#[derive(Debug, Clone, Default)]
pub struct TransposeFilter {
    pub dir: Option<TransposeDir>,
}

impl VideoFilterOp for TransposeFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        let dir = TransposeDir::from_rotation(state.rotation?)?;
        Some(TransposeFilter { dir: Some(dir) }.into())
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.apply_rotation();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        // the software transpose filter has no half-turn direction
        self.dir.map(|dir| match dir {
            TransposeDir::Reversal => String::from("hflip,vflip"),
            dir => format!("transpose={}", dir as u32),
        })
    }
}

#[derive(Debug, Clone)]
pub struct HwMapFilter {
    pub from_surface: FrameSurface,
    pub to_surface: FrameSurface,
    pub reverse: bool,
}

impl VideoFilterOp for HwMapFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        None
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.surface = self.to_surface;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        None
    }

    fn as_arg(&self) -> Option<String> {
        let reverse_part = if self.reverse { ":reverse=1" } else { "" };
        self.to_surface
            .device_name()
            .map(|name| format!("hwmap=derive_device={name}{reverse_part}"))
    }
}

#[derive(Debug, Clone)]
pub struct SubtitlesFilter {
    pub path: String,
    /// position among the file's subtitle streams; libass otherwise burns the first one
    pub subtitle_index: usize,
    pub seek: Duration,
    pub fonts_folder: Option<String>,
    pub force_style: Option<String>,
}

impl VideoFilterOp for SubtitlesFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if !self.path.is_empty() {
            Some(self.clone().into())
        } else {
            None
        }
    }

    fn apply_to(&self, _state: &mut FrameState) {
        // no change to state
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        let mut filter_args = FfmpegInfo::escape_path(&self.path);
        if self.subtitle_index > 0 {
            filter_args.push_str(&format!(":si={}", self.subtitle_index));
        }
        if let Some(fonts_folder) = &self.fonts_folder {
            filter_args.push_str(&format!(
                ":fontsdir={}",
                FfmpegInfo::escape_path(fonts_folder)
            ));
        }
        if let Some(force_style) = &self.force_style {
            filter_args.push_str(&format!(
                ":force_style={}",
                FfmpegInfo::escape_filter_value(force_style)
            ));
        }

        if self.seek > Duration::ZERO {
            Some(format!(
                "setpts=PTS+{}/TB,subtitles={},setpts=PTS-STARTPTS",
                self.seek.as_secs_f64(),
                filter_args,
            ))
        } else {
            Some(format!("subtitles={}", filter_args))
        }
    }
}

#[derive(Debug, Clone)]
pub struct SubtitleImageScaleFilter {
    pub size: FrameSize,
    pub flags: Option<String>,
}

impl VideoFilterOp for SubtitleImageScaleFilter {
    fn evaluate(&self, _state: &FrameState, _info: &FfmpegInfo) -> Option<VideoFilter> {
        Some(self.clone().into())
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.size = self.size;
        state.set_square_pixels();
        state.surface = FrameSurface::System;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    // If the probe has no subtitle size, ffmpeg sizes the canvas from the video, then sends frames
    // at another size. A fixed output size keeps hwupload and overlay valid.
    fn as_arg(&self) -> Option<String> {
        let (width, height) = (self.size.width, self.size.height);
        Some(format!(
            "scale={width}:{height}:flags={}:force_original_aspect_ratio=decrease,\
             pad={width}:{height}:-1:-1:color=black@0:eval=frame,setsar=1",
            scale_flags(self.flags.as_deref()),
        ))
    }
}

#[derive(Debug, Clone)]
pub struct ColorChannelMixerFilter {
    pub alpha: f32,
}

impl VideoFilterOp for ColorChannelMixerFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if self.alpha == 1f32 {
            None
        } else {
            Some(self.clone().into())
        }
    }

    // colorchannelmixer only accepts rgb, so ffmpeg converts other input to rgba
    fn apply_to(&self, state: &mut FrameState) {
        if !matches!(state.pixel_format, PixelFormat::Bgra | PixelFormat::Rgba) {
            state.pixel_format = PixelFormat::Rgba;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("colorchannelmixer=aa={}", self.alpha))
    }
}

#[derive(Debug, Clone)]
pub struct FadeFilter {
    point: FadePoint,
    duration: Duration,
}

impl FadeFilter {
    pub fn for_graphics(
        timing: Option<&WatermarkTiming>,
        item_start: OffsetDateTime,
        playout_offset: Duration,
        duration: Duration,
    ) -> Vec<FadeFilter> {
        if let Some(WatermarkTiming::Periodic(timing)) = timing {
            let fade_duration = Duration::from_millis(timing.fade_ms.unwrap_or(1000));
            let points = FadePoint::periodic(timing, item_start, playout_offset, duration);
            points
                .iter()
                .map(|p| FadeFilter {
                    point: *p,
                    duration: fade_duration,
                })
                .collect()
        } else {
            Vec::new()
        }
    }
}

impl VideoFilterOp for FadeFilter {
    fn evaluate(&self, _state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        Some(self.clone().into())
    }

    fn apply_to(&self, _state: &mut FrameState) {
        // no change to state
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        let in_out = match self.point.mode {
            FadeMode::In => "in",
            FadeMode::Out => "out",
        };

        Some(format!(
            "fade={in_out}:st={}:d={}:alpha=1:enable='between(t,{},{})'",
            self.point.time.as_secs_f64(),
            self.duration.as_secs_f64(),
            self.point.enable_start.as_secs_f64(),
            self.point.enable_finish.as_secs_f64(),
        ))
    }
}

#[derive(Debug, Clone, Copy)]
enum FadeMode {
    In,
    Out,
}

#[derive(Debug, Clone, Copy)]
struct FadePoint {
    mode: FadeMode,
    time: Duration,
    enable_start: Duration,
    enable_finish: Duration,
}

impl FadePoint {
    fn new(mode: FadeMode, time: Duration) -> Self {
        Self {
            mode,
            time,
            // periodic chaining assigns both bounds after collecting every point
            enable_start: Duration::ZERO,
            enable_finish: Duration::ZERO,
        }
    }

    pub fn periodic(
        timing: &PeriodicTiming,
        item_start: OffsetDateTime,
        playout_offset: Duration,
        duration: Duration,
    ) -> Vec<FadePoint> {
        let mut result = Vec::new();

        let interval_start = item_start + playout_offset;
        let interval_finish = interval_start + duration;

        let frequency = Duration::from_millis(timing.frequency_ms);
        let fade = Duration::from_millis(timing.fade_ms.unwrap_or(1000));
        let hold = Duration::from_millis(timing.hold_ms);

        if fade > hold || 2 * fade + hold > frequency {
            log::error!("graphics layer requires fade <= hold and 2 * fade + hold <= frequency");
            return result;
        }

        // find periodic base
        let mut current_time = match timing.clock {
            PeriodicClock::Content => {
                let phase_ms = timing.phase_offset_ms.unwrap_or(0);
                let offset_ms = playout_offset.as_millis() as u64;
                let cycle_ms = if offset_ms >= phase_ms {
                    phase_ms + ((offset_ms - phase_ms) / timing.frequency_ms) * timing.frequency_ms
                } else {
                    phase_ms
                };
                item_start + Duration::from_millis(cycle_ms)
            }
            PeriodicClock::Wall => {
                let phase = timing.phase_offset_ms.unwrap_or(0) as i64;
                let freq = timing.frequency_ms as i64;

                let interval_ms = (interval_start.unix_timestamp_nanos() / 1_000_000) as i64;

                let n = (interval_ms - phase).div_euclid(freq);
                let last_ms = n * freq + phase;

                OffsetDateTime::UNIX_EPOCH + Duration::from_millis(last_ms as u64)
            }
        };

        let stop_at = timing
            .disable_after_ms
            .map(|d| item_start + Duration::from_millis(d))
            .unwrap_or(interval_finish + frequency);

        let fade_ms = fade.as_millis() as i128;
        let hold_ms = hold.as_millis() as i128;

        // include the first cycle after this pipeline interval.
        // a future fade-in keeps alpha at zero when the entire interval falls between appearances.
        while current_time < stop_at && current_time < interval_finish + frequency {
            let delta_ms = (current_time - interval_start).whole_milliseconds();

            let fade_in_time_ms = delta_ms;
            let fade_out_time_ms = delta_ms + fade_ms + hold_ms;

            let fade_in_time = if fade_in_time_ms >= 0 {
                Some(Duration::from_millis(fade_in_time_ms as u64))
            } else {
                None
            };

            let fade_out_time = if fade_out_time_ms >= 0 {
                Some(Duration::from_millis(fade_out_time_ms as u64))
            } else {
                None
            };

            if let Some(t) = fade_in_time {
                result.push(FadePoint::new(FadeMode::In, t));
            }

            if let Some(t) = fade_out_time {
                result.push(FadePoint::new(FadeMode::Out, t));
            }

            current_time += frequency;
        }

        // with no remaining appearances (for example after disable_after), a
        // future fade-in establishes transparent alpha for the whole interval
        if result.is_empty() {
            result.push(FadePoint::new(FadeMode::In, duration + fade));
        }

        // overlap 'enable' windows on consecutive fades
        for i in 0..result.len() {
            result[i].enable_start = if i == 0 {
                Duration::ZERO
            } else {
                result[i - 1].time + fade
            };
        }

        for i in 0..result.len() {
            result[i].enable_finish = if i == result.len() - 1 {
                duration
            } else {
                result[i + 1].time.saturating_sub(fade)
            };
        }

        result.retain(|p| p.enable_start < p.enable_finish);

        result
    }
}

#[derive(Debug, Clone)]
pub struct CropFilter {
    pub size: Option<FrameSize>,
    pub scaling_mode: ScalingMode,
}

impl VideoFilterOp for CropFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if self.scaling_mode != ScalingMode::Crop {
            return None;
        }

        match &self.size {
            Some(target) if state.size != *target => Some(self.clone().into()),
            _ => None,
        }
    }

    fn apply_to(&self, state: &mut FrameState) {
        if let Some(size) = &self.size {
            state.size = *size;
            state.surface = FrameSurface::System;
        }
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        self.size
            .as_ref()
            .map(|size| format!("crop={}:{}", size.width, size.height))
    }
}

#[derive(Debug, Clone)]
pub struct ClipFilter {
    pub size: FrameSize,
}

impl VideoFilterOp for ClipFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        (state.size != self.size).then(|| self.clone().into())
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.size = self.size;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("crop={}:{}:0:0", self.size.width, self.size.height))
    }
}

#[derive(Debug, Clone)]
pub struct Dv5WorkaroundFilter;

impl VideoFilterOp for Dv5WorkaroundFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if state.hdr_format == HdrFormat::Dv5 {
            Some(self.clone().into())
        } else {
            None
        }
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.color = FrameColor::hdr10();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        None
    }

    fn as_arg(&self) -> Option<String> {
        FrameColor::hdr10().to_setparams()
    }

    // setparams changes only metadata
    fn passes_frames_through(&self, _state: &FrameState) -> bool {
        true
    }
}

/// Frames keep the container's SAR, which a probe hint can misreport as square
#[derive(Debug, Clone)]
pub struct SetSarFilter;

impl VideoFilterOp for SetSarFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        (!state.sar_written && !state.is_anamorphic).then(|| self.clone().into())
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.set_square_pixels();
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        None
    }

    fn as_arg(&self) -> Option<String> {
        Some(String::from("setsar=1"))
    }

    fn passes_frames_through(&self, _state: &FrameState) -> bool {
        true
    }
}

#[derive(Debug, Clone)]
pub struct EnsureAlphaFilter {
    pub format: PixelFormat,
}

impl VideoFilterOp for EnsureAlphaFilter {
    fn evaluate(&self, state: &FrameState, _ffmpeg_info: &FfmpegInfo) -> Option<VideoFilter> {
        if state.pixel_format.has_alpha() {
            None
        } else {
            Some(self.clone().into())
        }
    }

    fn apply_to(&self, state: &mut FrameState) {
        state.pixel_format = self.format;
    }

    fn required_surface(&self) -> Option<FrameSurface> {
        Some(FrameSurface::System)
    }

    fn as_arg(&self) -> Option<String> {
        Some(format!("format={}", self.format.as_arg()))
    }
}

#[cfg(test)]
mod tests {
    use time::{Date, Month, Time, UtcOffset};

    use super::*;

    #[test]
    fn subtitles_filter_selects_stream_after_the_first() {
        let filter = |subtitle_index| SubtitlesFilter {
            path: String::from("/media/movie.mkv"),
            subtitle_index,
            seek: Duration::ZERO,
            fonts_folder: Some(String::from("/fonts")),
            force_style: None,
        };
        let first = filter(0).as_arg().unwrap();
        let second = filter(1).as_arg().unwrap();
        assert!(!first.contains(":si="), "{first}");
        assert!(second.contains(":si=1:fontsdir="), "{second}");
    }

    fn scale_filter(flags: Option<&str>) -> VideoFilter {
        ScaleFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
            input_is_anamorphic: false,
            flags: flags.map(str::to_owned),
        }
        .into()
    }

    fn subtitle_image_scale_filter(flags: Option<&str>) -> VideoFilter {
        SubtitleImageScaleFilter {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            flags: flags.map(str::to_owned),
        }
        .into()
    }

    #[test]
    fn scale_as_arg_defaults_to_bicubic() {
        assert_eq!(
            scale_filter(None).as_arg().as_deref(),
            Some("scale=1920:1080:flags=bicubic,setsar=1")
        );
    }

    #[test]
    fn scale_as_arg_uses_flags() {
        assert_eq!(
            scale_filter(Some("lanczos+accurate_rnd"))
                .as_arg()
                .as_deref(),
            Some("scale=1920:1080:flags=lanczos+accurate_rnd,setsar=1")
        );
    }

    #[test]
    fn scale_evaluate_keeps_flags() {
        let state = FrameState {
            size: FrameSize {
                width: 640,
                height: 480,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        };
        let evaluated = scale_filter(Some("spline"))
            .evaluate(&state, &FfmpegInfo::default())
            .unwrap();
        assert!(
            evaluated.as_arg().unwrap().contains("flags=spline,"),
            "{evaluated:?}"
        );
    }

    fn crop_state(width: u32, height: u32, sar: Option<&str>) -> FrameState {
        FrameState {
            size: FrameSize { width, height },
            is_anamorphic: sar.is_some(),
            is_interlaced: false,
            sample_aspect_ratio: sar.map(str::to_owned),
            display_aspect_ratio: None,
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    fn crop_args(state: &FrameState, target: FrameSize) -> (Option<String>, Option<String>) {
        let ffmpeg_info = FfmpegInfo::default();
        let mut state = state.clone();

        let scale = ScaleFilter {
            size: Some(target),
            scaling_mode: ScalingMode::Crop,
            input_is_anamorphic: state.is_anamorphic,
            flags: None,
        }
        .evaluate(&state, &ffmpeg_info);
        if let Some(scale) = &scale {
            scale.apply_to(&mut state);
        }

        let crop = CropFilter {
            size: Some(target),
            scaling_mode: ScalingMode::Crop,
        }
        .evaluate(&state, &ffmpeg_info);

        (
            scale.and_then(|f| f.as_arg()),
            crop.and_then(|f| f.as_arg()),
        )
    }

    const HD: FrameSize = FrameSize {
        width: 1920,
        height: 1080,
    };

    #[test]
    fn crop_downscales_same_aspect_source() {
        assert_eq!(
            crop_args(&crop_state(3840, 2160, None), HD),
            (
                Some(String::from("scale=1920:1080:flags=bicubic,setsar=1")),
                None
            )
        );
    }

    #[test]
    fn crop_downscales_wide_source_to_cover() {
        assert_eq!(
            crop_args(&crop_state(3840, 1600, None), HD),
            (
                Some(String::from("scale=2592:1080:flags=bicubic,setsar=1")),
                Some(String::from("crop=1920:1080"))
            )
        );
    }

    #[test]
    fn crop_skips_scale_when_source_already_covers() {
        assert_eq!(
            crop_args(&crop_state(2560, 1080, None), HD),
            (None, Some(String::from("crop=1920:1080")))
        );
    }

    #[test]
    fn crop_upscales_small_source_to_cover() {
        assert_eq!(
            crop_args(&crop_state(1920, 800, None), HD),
            (
                Some(String::from("scale=2592:1080:flags=bicubic,setsar=1")),
                Some(String::from("crop=1920:1080"))
            )
        );
    }

    #[test]
    fn crop_squares_large_anamorphic_source() {
        let target = FrameSize {
            width: 1280,
            height: 720,
        };
        assert_eq!(
            crop_args(&crop_state(1440, 1080, Some("4:3")), target),
            (
                Some(String::from("scale=1280:720:flags=bicubic,setsar=1")),
                None
            )
        );
    }

    #[test]
    fn crop_squares_anamorphic_source_before_cropping() {
        let target = FrameSize {
            width: 640,
            height: 480,
        };
        assert_eq!(
            crop_args(&crop_state(720, 480, Some("32:27")), target),
            (
                Some(String::from("scale=852:480:flags=bicubic,setsar=1")),
                Some(String::from("crop=640:480"))
            )
        );
    }

    #[test]
    fn subtitle_image_scale_as_arg_defaults_to_bicubic() {
        assert_eq!(
            subtitle_image_scale_filter(None).as_arg().as_deref(),
            Some(
                "scale=1920:1080:flags=bicubic:force_original_aspect_ratio=decrease,\
                 pad=1920:1080:-1:-1:color=black@0:eval=frame,setsar=1"
            )
        );
    }

    #[test]
    fn subtitle_image_scale_as_arg_uses_flags() {
        assert_eq!(
            subtitle_image_scale_filter(Some("fast_bilinear"))
                .as_arg()
                .as_deref(),
            Some(
                "scale=1920:1080:flags=fast_bilinear:force_original_aspect_ratio=decrease,\
                 pad=1920:1080:-1:-1:color=black@0:eval=frame,setsar=1"
            )
        );
    }

    #[test]
    fn hw_map_as_arg_produces_derive_device() {
        let filter: VideoFilter = HwMapFilter {
            from_surface: FrameSurface::Vaapi,
            to_surface: FrameSurface::OpenCL,
            reverse: false,
        }
        .into();
        assert_eq!(
            filter.as_arg(),
            Some(String::from("hwmap=derive_device=opencl"))
        );
    }

    #[test]
    fn hw_map_as_arg_reverse_direction() {
        let filter: VideoFilter = HwMapFilter {
            from_surface: FrameSurface::OpenCL,
            to_surface: FrameSurface::Vaapi,
            reverse: true,
        }
        .into();
        assert_eq!(
            filter.as_arg(),
            Some(String::from("hwmap=derive_device=vaapi:reverse=1"))
        );
    }

    #[test]
    fn hw_map_as_arg_returns_none_for_system() {
        let filter: VideoFilter = HwMapFilter {
            from_surface: FrameSurface::Vaapi,
            to_surface: FrameSurface::System,
            reverse: false,
        }
        .into();
        assert_eq!(filter.as_arg(), None);
    }

    #[test]
    fn hw_map_apply_to_updates_surface() {
        let mut state = FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::Vaapi,
            pixel_format: PixelFormat::P010,
            color: FrameColor::default(),
            hdr_format: HdrFormat::Pq,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        };

        let filter: VideoFilter = HwMapFilter {
            from_surface: FrameSurface::Vaapi,
            to_surface: FrameSurface::OpenCL,
            reverse: false,
        }
        .into();
        filter.apply_to(&mut state);

        assert_eq!(state.surface, FrameSurface::OpenCL);
        assert_eq!(state.pixel_format, PixelFormat::P010);
        assert_eq!(state.hdr_format, HdrFormat::Pq);
    }

    #[test]
    fn hw_map_required_surface_is_none() {
        let filter: VideoFilter = HwMapFilter {
            from_surface: FrameSurface::Vaapi,
            to_surface: FrameSurface::OpenCL,
            reverse: false,
        }
        .into();
        assert_eq!(filter.required_surface(), None);
    }

    #[test]
    fn wall_clock_periodic_uses_the_current_playout_interval() {
        // every 5 min
        let timing = PeriodicTiming {
            clock: PeriodicClock::Wall,
            frequency_ms: 300_000,
            phase_offset_ms: Some(0),
            disable_after_ms: Some(3_000_000),
            fade_ms: Some(1_000),
            hold_ms: 8_000,
        };

        // starts at midnight
        let item_start = OffsetDateTime::new_in_offset(
            Date::from_calendar_date(2026, Month::May, 1).unwrap(),
            Time::from_hms(0, 0, 0).unwrap(),
            UtcOffset::from_hms(-5, 0, 0).unwrap(),
        );

        // join at 4:45 during the hidden portion. the next appearance begins
        // 15 seconds into this pipeline, not relative to the item's midnight start.
        let playout_offset = Duration::from_mins(4) + Duration::from_secs(45);
        let points =
            FadePoint::periodic(&timing, item_start, playout_offset, Duration::from_secs(44));

        assert!(matches!(points[0].mode, FadeMode::In));
        assert_eq!(points[0].time, Duration::from_secs(15));
    }

    #[test]
    fn wall_clock_periodic_stays_hidden_when_next_cycle_is_after_pipeline_end() {
        let timing = PeriodicTiming {
            clock: PeriodicClock::Wall,
            frequency_ms: 300_000,
            phase_offset_ms: Some(0),
            disable_after_ms: None,
            fade_ms: Some(1_000),
            hold_ms: 30_000,
        };
        let item_start = OffsetDateTime::UNIX_EPOCH;

        // join four minutes into the cycle and transcode only 44 seconds. the
        // future fade-in is retained so FFmpeg initializes alpha to transparent.
        let filters = FadeFilter::for_graphics(
            Some(&WatermarkTiming::Periodic(timing)),
            item_start,
            Duration::from_mins(4),
            Duration::from_secs(44),
        );
        let arg = filters[0].as_arg().unwrap();

        assert!(arg.contains("fade=in:st=60"), "unexpected fade: {arg}");
        assert!(
            arg.contains("between(t,0,90)"),
            "future fade must control alpha from pipeline start: {arg}"
        );
    }

    #[test]
    fn wall_clock_periodic_join_during_visible_phase_fades_out_on_schedule() {
        let timing = PeriodicTiming {
            clock: PeriodicClock::Wall,
            frequency_ms: 300_000,
            phase_offset_ms: Some(0),
            disable_after_ms: None,
            fade_ms: Some(1_000),
            hold_ms: 30_000,
        };
        let points = FadePoint::periodic(
            &timing,
            OffsetDateTime::UNIX_EPOCH,
            Duration::from_mins(5) + Duration::from_secs(5),
            Duration::from_secs(44),
        );

        assert!(matches!(points[0].mode, FadeMode::Out));
        assert_eq!(points[0].time, Duration::from_secs(26));
    }

    #[test]
    fn content_clock_fast_forwards_and_chains_multiple_fades() {
        let timing = PeriodicTiming {
            clock: PeriodicClock::Content,
            frequency_ms: 10_000,
            phase_offset_ms: Some(2_000),
            disable_after_ms: None,
            fade_ms: Some(1_000),
            hold_ms: 3_000,
        };

        // an hour into the item, the prior cycle began three seconds ago. its
        // fade-out is one second ahead, followed by the next cycle at seven seconds.
        let points = FadePoint::periodic(
            &timing,
            OffsetDateTime::UNIX_EPOCH,
            Duration::from_secs(3_605),
            Duration::from_secs(22),
        );

        assert!(matches!(points[0].mode, FadeMode::Out));
        assert_eq!(points[0].time, Duration::from_secs(1));
        assert!(matches!(points[1].mode, FadeMode::In));
        assert_eq!(points[1].time, Duration::from_secs(7));
        assert_eq!(points[1].enable_start, Duration::from_secs(2));
        assert_eq!(points[1].enable_finish, Duration::from_secs(10));
        assert!(matches!(points[2].mode, FadeMode::Out));
        assert_eq!(points[2].time, Duration::from_secs(11));
        assert_eq!(points[2].enable_start, Duration::from_secs(8));
        assert_eq!(points[2].enable_finish, Duration::from_secs(16));
    }
}
