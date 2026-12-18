use crate::ArgVec;
use crate::accel::LibplaceboPad;
use crate::audio_filter::AudioFilter;
use crate::ffmpeg_info::FfmpegInfo;
use crate::hw_accel::{HardwareAccel, HwAccel};
use crate::output_settings::VideoFilterOptions;
use crate::overlay_filter::{OverlayFilter, OverlayKind, OverlayKindOp, OverlaySource};
use crate::pipeline::{FrameState, FrameSurface, HdrFormat, PixelFormat, Sampling, SurfaceSet};
use crate::video_filter::{
    ColorRangeFilter, FormatFilter, HwDownloadFilter, HwUploadFilter, PadFilter, VideoFilter,
    VideoFilterOp,
};

/// what the encoder takes as input
#[derive(Debug, Clone)]
pub(crate) struct EncoderTarget {
    pub(crate) surface: FrameSurface,
    pub(crate) pixel_format: Option<PixelFormat>,
    /// on `surface`, passed to the encoder without conversion
    pub(crate) also_accepts: Vec<PixelFormat>,
    pub(crate) limited_range: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadFor {
    Filters,
    Encoder,
}

#[derive(Debug, Clone, Copy)]
struct UploadTarget {
    pixel_format: Option<PixelFormat>,
    upload_for: UploadFor,
}

impl UploadTarget {
    fn new(pixel_format: Option<PixelFormat>, upload_for: UploadFor) -> Self {
        Self {
            pixel_format,
            upload_for,
        }
    }

    fn filters(pixel_format: Option<PixelFormat>) -> Self {
        Self::new(pixel_format, UploadFor::Filters)
    }
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum PipelineFilter {
    Audio(AudioFilter),
    Video(VideoFilter),
    Overlay(OverlayFilter),
}

#[derive(Debug, Clone)]
pub(crate) struct FilterChain {
    pub(crate) filters: Vec<PipelineFilter>,
    surfaces: SurfaceSet,
    audio_label: String,
    video_label: String,
    audio_complex_filter: String,
    video_complex_filter: String,
    strip_hdr_side_data: bool,
}

// Tonemap filters don't clear HDR side data on their output link, which libx264, libx265 and
// nvenc write as SEI; sidedata clears both frame and link.
const STRIP_HDR_SIDE_DATA: &str = "sidedata=mode=delete:type=MASTERING_DISPLAY_METADATA,sidedata=mode=delete:type=CONTENT_LIGHT_LEVEL";

impl FilterChain {
    pub(crate) fn new(filters: Vec<PipelineFilter>) -> FilterChain {
        FilterChain {
            filters,
            surfaces: SurfaceSet::new(),
            audio_label: String::new(),
            video_label: String::new(),
            audio_complex_filter: String::new(),
            video_complex_filter: String::new(),
            strip_hdr_side_data: false,
        }
    }

    /// Disables/drops all audio filters from the filter chain.
    pub(crate) fn disable_audio(&mut self) {
        self.filters
            .retain(|f| !matches!(f, PipelineFilter::Audio(_)));
    }

    /// Disables/drops all video filters from the filter chain.
    pub(crate) fn disable_video(&mut self) {
        debug_assert!(
            !self
                .filters
                .iter()
                .any(|f| matches!(f, PipelineFilter::Overlay(_))),
            "video copy can't carry an overlay"
        );
        self.filters
            .retain(|f| !matches!(f, PipelineFilter::Video(_)));
    }

    /// Optimizes the filter chain by passing the frame state through each filter.
    /// Filters will be dropped when the input state already matches the desired output state.
    pub(crate) fn evaluate(
        &mut self,
        initial_state: &FrameState,
        ffmpeg_info: &FfmpegInfo,
    ) -> FrameState {
        let mut state = initial_state.to_owned();
        let mut active_filters = Vec::new();

        for filter in &self.filters {
            match filter {
                PipelineFilter::Audio(af) => {
                    if let Some(new_filter) = af.evaluate(&state) {
                        new_filter.apply_to(&mut state);
                        active_filters.push(PipelineFilter::Audio(new_filter));
                    }
                }
                PipelineFilter::Video(vf) => {
                    if let Some(new_filter) = vf.evaluate(&state, ffmpeg_info) {
                        state.decoder_frames &= new_filter.passes_frames_through(&state);
                        new_filter.apply_to(&mut state);
                        active_filters.push(PipelineFilter::Video(new_filter));
                    }
                }
                PipelineFilter::Overlay(of) => {
                    let new_filter = of.clone();
                    new_filter.kind.apply_to(&mut state);
                    state.decoder_frames = false;
                    active_filters.push(PipelineFilter::Overlay(new_filter));
                }
            }
        }

        self.filters = active_filters;
        state
    }

    /// Resolves the filter chain by walking each filter in order, tracking the
    /// current frame state (surface, pixel format, etc.) and inserting any
    /// surface transfers (hw download/upload/map) or pixel format conversions
    /// needed between filters or before the encoder.
    ///
    /// Each video filter is passed through the hardware accelerator's
    /// [`HwAccel::best_filter`] to select a hardware-optimized variant when
    /// available. After all filters are resolved, the final state is reconciled
    /// with the encoder's expected surface and pixel format, appending
    /// additional transfer or format filters as needed.
    pub(crate) fn resolve(
        &mut self,
        ffmpeg_info: &FfmpegInfo,
        accel: &Option<HardwareAccel>,
        filter_options: &VideoFilterOptions,
        initial_state: &FrameState,
        encoder: &EncoderTarget,
    ) {
        self.resolve_for(
            ffmpeg_info,
            accel,
            filter_options,
            initial_state,
            encoder,
            UploadFor::Encoder,
        );
    }

    fn resolve_for(
        &mut self,
        ffmpeg_info: &FfmpegInfo,
        accel: &Option<HardwareAccel>,
        filter_options: &VideoFilterOptions,
        initial_state: &FrameState,
        encoder: &EncoderTarget,
        target_upload: UploadFor,
    ) {
        let encoder_surface = &encoder.surface;
        let encoder_pixel_format = &encoder.pixel_format;
        let mut resolved = Vec::new();
        let mut current_state = initial_state.clone();
        let mut surfaces = SurfaceSet::new();

        // eagerly convert to 8-bit if it allows us to use a hardware overlay
        // skip hdr input because tonemap needs 10-bit frames and outputs 8-bit frames
        if let Some(a) = accel.as_ref()
            && let Some(pf) = encoder_pixel_format
            && pf.bit_depth() == 8
            && initial_state.pixel_format.bit_depth() > 8
            && initial_state.hdr_format == HdrFormat::None
        {
            let initial_state_8bit = FrameState {
                pixel_format: *pf,
                ..initial_state.clone()
            };

            let eager_unlocks_hw_overlay = self.filters.iter().any(|f| {
                let PipelineFilter::Overlay(o) = f else {
                    return false;
                };
                let at_input = a.best_overlay(o, ffmpeg_info, initial_state, filter_options);
                let at_8bit = a.best_overlay(o, ffmpeg_info, &initial_state_8bit, filter_options);
                matches!(at_input.kind, OverlayKind::Software(_))
                    && !matches!(at_8bit.kind, OverlayKind::Software(_))
            });

            if eager_unlocks_hw_overlay {
                let fmt: Option<VideoFilter> = if initial_state.surface == FrameSurface::System {
                    Some(FormatFilter { format: *pf }.into())
                } else if a.can_convert_pixel_format(ffmpeg_info, &initial_state.pixel_format, pf) {
                    a.format_filter(ffmpeg_info, pf, initial_state)
                } else {
                    None
                };

                if let Some(fmt) = fmt {
                    fmt.apply_to(&mut current_state);
                    resolved.push(PipelineFilter::Video(fmt));
                }
            }
        }

        for filter in &self.filters {
            match filter {
                PipelineFilter::Video(video_filter) => {
                    if let VideoFilter::Pad(pad) = video_filter
                        && Self::fold_pad_into_libplacebo(&mut resolved, pad, &mut current_state)
                    {
                        continue;
                    }

                    let mut best = match accel {
                        Some(a) => {
                            a.best_filter(video_filter, ffmpeg_info, &current_state, filter_options)
                        }
                        _ => video_filter.clone(),
                    };

                    // reverse hwmap only works on frames the OpenCL filter got from it, so
                    // nothing can go between them
                    if matches!(best, VideoFilter::Fps(_) | VideoFilter::SetSar(_))
                        && current_state.surface == FrameSurface::OpenCL
                        && let Some(mapped_from) = resolved.iter().rev().find_map(|f| match f {
                            PipelineFilter::Video(VideoFilter::HwMap(m))
                                if m.to_surface == FrameSurface::OpenCL =>
                            {
                                Some(m.from_surface)
                            }
                            _ => None,
                        })
                    {
                        Self::transfer_surface(
                            ffmpeg_info,
                            accel,
                            &mut resolved,
                            &mut current_state,
                            mapped_from,
                            UploadTarget::filters(*encoder_pixel_format),
                            &mut surfaces,
                        );
                    }

                    if let Some(required) = best.required_surface()
                        && current_state.surface != required
                        && !Self::transfer_surface(
                            ffmpeg_info,
                            accel,
                            &mut resolved,
                            &mut current_state,
                            required,
                            UploadTarget::filters(*encoder_pixel_format),
                            &mut surfaces,
                        )
                    {
                        best = video_filter.clone();
                    }

                    best.apply_to(&mut current_state);
                    surfaces.insert(current_state.surface);
                    surfaces.extend(best.internal_surface());
                    resolved.push(PipelineFilter::Video(best));
                }
                PipelineFilter::Audio(_) => {
                    // not sure if we should actually apply audio filters to the state
                    // since they are separate in the real filter graph
                    //audio_filter.apply_to(&mut current_state);
                    resolved.push(filter.clone());
                }
                PipelineFilter::Overlay(overlay) => {
                    let mut best = match accel {
                        Some(a) => {
                            a.best_overlay(overlay, ffmpeg_info, &current_state, filter_options)
                        }
                        _ => overlay.clone(),
                    };

                    // ensure main input matches overlay required surface
                    let main_req = best.kind.main_input_state(&current_state);
                    if current_state.surface != main_req.surface {
                        Self::transfer_surface(
                            ffmpeg_info,
                            accel,
                            &mut resolved,
                            &mut current_state,
                            main_req.surface,
                            UploadTarget::filters(*encoder_pixel_format),
                            &mut surfaces,
                        );
                    }

                    best.kind.configure(&current_state);

                    // ensure main input matches overlay required pixel format
                    let main_req = best.kind.main_input_state(&current_state);
                    if current_state.pixel_format != main_req.pixel_format {
                        Self::convert_pixel_format(
                            ffmpeg_info,
                            &mut resolved,
                            &mut current_state,
                            &main_req.pixel_format,
                            accel,
                            UploadFor::Filters,
                            &mut surfaces,
                        );
                    }

                    // ensure secondary input matches overlay required surface, pixel format
                    let sec_req = best.kind.secondary_input_state(&current_state);
                    Self::use_overlay_rgb_format(&mut best.secondary, sec_req.pixel_format);
                    let mut sec = FilterChain::new(
                        Self::convert_before_still_image_boundary(&best.secondary, &sec_req, accel)
                            .into_iter()
                            .map(PipelineFilter::Video)
                            .collect(),
                    );
                    sec.evaluate(&best.secondary_initial_state, ffmpeg_info);

                    // ignore hw accel if secondary needs to stay in software anyway
                    let sec_accel = if sec_req.surface == FrameSurface::System {
                        &None
                    } else {
                        accel
                    };

                    sec.resolve_for(
                        ffmpeg_info,
                        sec_accel,
                        filter_options,
                        &best.secondary_initial_state,
                        &EncoderTarget {
                            surface: sec_req.surface,
                            pixel_format: Some(sec_req.pixel_format),
                            also_accepts: Vec::new(),
                            limited_range: false,
                        },
                        UploadFor::Filters,
                    );
                    best.secondary = sec
                        .filters
                        .into_iter()
                        .filter_map(|f| match f {
                            PipelineFilter::Video(v) => Some(v),
                            _ => None,
                        })
                        .collect();
                    if matches!(best.kind, OverlayKind::Software(_)) {
                        Self::pin_limited_range(&mut best.secondary, sec_req.pixel_format);
                    } else {
                        if current_state.hdr_format == HdrFormat::None
                            && Self::pin_limited_range_before_main_upload(&mut resolved)
                        {
                            current_state.color.set_full_range(false);
                        }
                        if sec_req.pixel_format.sampling() != Sampling::Rgb {
                            Self::pin_range_before_upload(
                                &mut best.secondary,
                                sec_req.pixel_format,
                                current_state.color.is_full_range(),
                            );
                        }
                    }

                    // track all secondary surfaces
                    surfaces.extend(sec.surfaces.iter().copied());

                    best.kind.apply_to(&mut current_state);
                    surfaces.insert(current_state.surface);
                    resolved.push(PipelineFilter::Overlay(best));
                }
            }
        }

        if encoder.limited_range
            && current_state.hdr_format == HdrFormat::None
            && current_state.color.is_full_range()
        {
            if current_state.surface == FrameSurface::System {
                let pin: VideoFilter = ColorRangeFilter { full_range: false }.into();
                pin.apply_to(&mut current_state);
                resolved.push(PipelineFilter::Video(pin));
            } else if Self::pin_limited_range_before_main_upload(&mut resolved) {
                current_state.color.set_full_range(false);
            } else {
                log::warn!("full-range frames reach an encoder that requires limited range");
            }
        }

        if current_state.surface != *encoder_surface {
            log::trace!(
                "current surface {:?} doesn't match encoder {:?}",
                current_state.surface,
                *encoder_surface
            );

            let (from_surface, from_format) = (current_state.surface, current_state.pixel_format);
            if !Self::transfer_surface(
                ffmpeg_info,
                accel,
                &mut resolved,
                &mut current_state,
                *encoder_surface,
                UploadTarget::new(*encoder_pixel_format, target_upload),
                &mut surfaces,
            ) {
                log::error!(
                    "failed to transfer {} {:?} to encoder surface {} {:?}",
                    from_surface,
                    from_format,
                    encoder_surface,
                    encoder_pixel_format
                );
            }
        }

        if let Some(pixel_format) = encoder_pixel_format
            && current_state.pixel_format != *pixel_format
            && !encoder.also_accepts.contains(&current_state.pixel_format)
        {
            Self::convert_pixel_format(
                ffmpeg_info,
                &mut resolved,
                &mut current_state,
                pixel_format,
                accel,
                target_upload,
                &mut surfaces,
            );
        }

        for filter in &mut resolved {
            if let PipelineFilter::Video(VideoFilter::LibplaceboVulkan(libplacebo)) = filter
                && libplacebo.shader_cache.is_none()
            {
                libplacebo.shader_cache = filter_options.libplacebo.shader_cache_arg(ffmpeg_info);
            }
        }

        self.filters = resolved;
        self.surfaces = surfaces;
        self.strip_hdr_side_data = initial_state.hdr_format != HdrFormat::None
            && current_state.hdr_format == HdrFormat::None;
    }

    /// saves a pad pass; on Mesa, a software pad
    fn fold_pad_into_libplacebo(
        resolved: &mut [PipelineFilter],
        pad: &PadFilter,
        state: &mut FrameState,
    ) -> bool {
        let Some(output) = pad.size else {
            return false;
        };
        let input = state.size;
        if output.width < input.width || output.height < input.height {
            return false;
        }

        // fps only drops or repeats frames
        let previous = resolved.iter_mut().rev().find(|f| {
            !matches!(
                f,
                PipelineFilter::Audio(_) | PipelineFilter::Video(VideoFilter::Fps(_))
            )
        });
        let slot = match previous {
            Some(PipelineFilter::Video(VideoFilter::LibplaceboVaapi(l))) => &mut l.pad,
            Some(PipelineFilter::Video(VideoFilter::LibplaceboVulkan(l))) => &mut l.pad,
            _ => return false,
        };
        if slot.is_some() {
            return false;
        }

        *slot = Some(LibplaceboPad { input, output });
        state.size = output;
        state.set_square_pixels();
        true
    }

    pub(crate) fn surfaces(&self) -> &SurfaceSet {
        &self.surfaces
    }

    pub(crate) fn prepend(&mut self, filters: Vec<PipelineFilter>) {
        let mut new_filters = filters;
        new_filters.append(&mut self.filters);
        self.filters = new_filters;
    }

    /// convert a still image to the overlay's secondary format before it is looped, so the
    /// conversion runs once instead of on every repeated frame
    /// so the upload format is rendered once with the still image
    fn convert_before_still_image_boundary(
        secondary: &[VideoFilter],
        sec_req: &FrameState,
        accel: &Option<HardwareAccel>,
    ) -> Vec<VideoFilter> {
        let mut filters = secondary.to_vec();
        let Some(loop_index) = filters
            .iter()
            .position(|f| matches!(f, VideoFilter::StillImageBoundary(_)))
        else {
            return filters;
        };

        // only fade is known to keep an alpha format after the boundary
        let format = sec_req.pixel_format;
        let safe_after_loop = format.has_alpha()
            && filters[loop_index + 1..]
                .iter()
                .all(|f| matches!(f, VideoFilter::Fade(_)));

        // otherwise the upload would convert again to a format it accepts
        let uploadable = sec_req.surface == FrameSurface::System
            || accel
                .as_ref()
                .is_none_or(|a| a.accepts_upload_format(&format));

        if safe_after_loop && uploadable {
            filters.insert(loop_index, FormatFilter { format }.into());
        }
        filters
    }

    /// A canvas picks bgra before the overlay is known; use the overlay's RGB alpha format
    /// (Vulkan: rgba) instead to avoid a second conversion.
    fn use_overlay_rgb_format(secondary: &mut [VideoFilter], format: PixelFormat) {
        let rgb_alpha = |f: PixelFormat| f.has_alpha() && f.sampling() == Sampling::Rgb;
        if let Some(VideoFilter::Format(filter)) = secondary.first_mut()
            && rgb_alpha(filter.format)
            && rgb_alpha(format)
        {
            filter.format = format;
        }
    }

    /// After the overlay format conversion, so a still image bakes it in; on an earlier RGB
    /// link it would not reach the overlay input.
    fn pin_limited_range(secondary: &mut Vec<VideoFilter>, format: PixelFormat) {
        let index = secondary
            .iter()
            .rposition(|f| matches!(f, VideoFilter::Format(f) if f.format == format))
            .map_or(secondary.len(), |i| i + 1);
        secondary.insert(index, ColorRangeFilter { full_range: false }.into());
    }

    /// YUV hardware overlays (overlay_cuda) don't convert range and fail negotiation on a
    /// mismatch. RGB uploads are converted.
    fn pin_range_before_upload(
        secondary: &mut Vec<VideoFilter>,
        format: PixelFormat,
        full_range: bool,
    ) {
        if let Some(index) = secondary
            .iter()
            .rposition(|f| matches!(f, VideoFilter::Format(f) if f.format == format))
        {
            secondary.insert(index + 1, ColorRangeFilter { full_range }.into());
        }
    }

    /// Stops a full-range overlay (BGRA JPEG) from negotiating full range back through hwupload
    /// onto a software-decoded main. Returns `true` if main has an `HwUpload` (now limited range).
    fn pin_limited_range_before_main_upload(resolved: &mut Vec<PipelineFilter>) -> bool {
        if let Some(index) = resolved
            .iter()
            .rposition(|f| matches!(f, PipelineFilter::Video(VideoFilter::HwUpload(_))))
        {
            let already_pinned = index > 0
                && matches!(
                    resolved[index - 1],
                    PipelineFilter::Video(VideoFilter::ColorRange(ColorRangeFilter {
                        full_range: false
                    }))
                );
            if !already_pinned {
                resolved.insert(
                    index,
                    PipelineFilter::Video(ColorRangeFilter { full_range: false }.into()),
                );
            }
            true
        } else {
            false
        }
    }

    fn transfer_surface(
        ffmpeg_info: &FfmpegInfo,
        accel: &Option<HardwareAccel>,
        resolved: &mut Vec<PipelineFilter>,
        current_state: &mut FrameState,
        required: FrameSurface,
        upload: UploadTarget,
        surfaces: &mut SurfaceSet,
    ) -> bool {
        log::trace!(
            "Determining surface transfer. State: {}, accel: {:?}, required surface: {}",
            current_state,
            accel,
            required
        );
        // Check if we're moving down to system (software) frames
        if required == FrameSurface::System {
            let target_pixel_format = match (
                current_state.surface,
                current_state.pixel_format.bit_depth(),
            ) {
                // overlay_cuda leaves yuv420p; hwdownload can't convert
                _ if current_state.pixel_format == PixelFormat::Yuv420p => PixelFormat::Yuv420p,
                (FrameSurface::Rkmpp, 10) => PixelFormat::Nv15,
                (_, 10) => PixelFormat::P010,
                _ => PixelFormat::Nv12,
            };

            let download: VideoFilter = HwDownloadFilter {
                target_pixel_format,
            }
            .into();
            download.apply_to(current_state);
            surfaces.insert(current_state.surface);
            resolved.push(PipelineFilter::Video(download));
            return true;
        }

        // If we're moving into hardware from software
        // first check if the current pixel formats are compatiable, otherwise
        // we will need explicit converesion
        if current_state.surface == FrameSurface::System {
            let accepts_upload = |pf: &PixelFormat| {
                accel.as_ref().is_none_or(|a| match upload.upload_for {
                    UploadFor::Filters => a.accepts_upload_format(pf),
                    UploadFor::Encoder => a.accepts_encoder_upload_format(pf),
                })
            };

            // with no format filter (videotoolbox) the encoder converts; do it here instead so
            // we don't upload a 10-bit frame for an 8-bit encode. converting after upload also
            // needs the accel filters to accept the uploaded format
            let hw_can_convert = |pf: &PixelFormat| {
                accel.as_ref().is_none_or(|a| {
                    a.accepts_upload_format(&current_state.pixel_format)
                        && a.can_convert_pixel_format(ffmpeg_info, &current_state.pixel_format, pf)
                        && a.format_filter(ffmpeg_info, pf, current_state).is_some()
                })
            };

            let needs_format_change = upload
                .pixel_format
                .is_some_and(|pf| pf != current_state.pixel_format);

            let convert_in_sw = !accepts_upload(&current_state.pixel_format)
                || (needs_format_change
                    && !upload.pixel_format.as_ref().is_some_and(hw_can_convert));

            if convert_in_sw {
                let canonical = match (
                    current_state.surface,
                    current_state.pixel_format.bit_depth(),
                ) {
                    (FrameSurface::Rkmpp, 10) => PixelFormat::Nv15,
                    (_, 10) => PixelFormat::P010,
                    _ => PixelFormat::Nv12,
                };

                let target = upload
                    .pixel_format
                    .filter(|pf| accepts_upload(pf))
                    .or_else(|| accepts_upload(&canonical).then_some(canonical))
                    .ok_or(());

                let target = match target {
                    Ok(pf) => pf,
                    Err(()) => return false,
                };

                let format: VideoFilter = FormatFilter { format: target }.into();
                format.apply_to(current_state);
                resolved.push(PipelineFilter::Video(format));
            }

            let upload_surface = accel
                .as_ref()
                .map_or(required, |a| a.upload_surface(&required));
            let upload_filter: VideoFilter = HwUploadFilter {
                target_surface: upload_surface,
                source_format: current_state.pixel_format,
            }
            .into();
            upload_filter.apply_to(current_state);
            surfaces.insert(current_state.surface);
            resolved.push(PipelineFilter::Video(upload_filter));
            if current_state.surface == required {
                return true;
            }
        }

        // Lastly, if we're doing a hw -> hw transition, see if we can do so
        // using the accel's hwmap impl.
        if let Some(map) = accel
            .as_ref()
            .and_then(|a| a.hw_map_filter(&current_state.surface, &required))
        {
            map.apply_to(current_state);
            surfaces.insert(current_state.surface);
            resolved.push(PipelineFilter::Video(map));
            return true;
        }

        false
    }

    fn convert_pixel_format(
        ffmpeg_info: &FfmpegInfo,
        resolved: &mut Vec<PipelineFilter>,
        current_state: &mut FrameState,
        pixel_format: &PixelFormat,
        accel: &Option<HardwareAccel>,
        upload_for: UploadFor,
        surfaces: &mut SurfaceSet,
    ) {
        log::debug!(
            "current pixel format {:?} doesn't match required {:?}",
            current_state.pixel_format,
            *pixel_format
        );

        match (&current_state.surface, accel) {
            (FrameSurface::System, _) => {
                let format: VideoFilter = FormatFilter {
                    format: pixel_format.to_owned(),
                }
                .into();
                format.apply_to(current_state);
                resolved.push(PipelineFilter::Video(format))
            }
            (_, Some(a))
                if a.can_convert_pixel_format(
                    ffmpeg_info,
                    &current_state.pixel_format,
                    pixel_format,
                ) =>
            {
                if let Some(f) = a.format_filter(ffmpeg_info, pixel_format, current_state) {
                    f.apply_to(current_state);
                    resolved.push(PipelineFilter::Video(f));
                }
            }
            (_, Some(_)) => {
                let original_surface = current_state.surface;

                // hw can't do the format change, so use sw
                // hwdownload -> format -> hwupload
                Self::transfer_surface(
                    ffmpeg_info,
                    accel,
                    resolved,
                    current_state,
                    FrameSurface::System,
                    UploadTarget::filters(None),
                    surfaces,
                );
                let format: VideoFilter = FormatFilter {
                    format: *pixel_format,
                }
                .into();
                format.apply_to(current_state);
                resolved.push(PipelineFilter::Video(format));
                if !Self::transfer_surface(
                    ffmpeg_info,
                    accel,
                    resolved,
                    current_state,
                    original_surface,
                    UploadTarget::new(Some(*pixel_format), upload_for),
                    surfaces,
                ) {
                    log::error!(
                        "failed to re-upload {:?} to {} after software format conversion",
                        pixel_format,
                        original_surface
                    );
                }
            }
            _ => {}
        }
    }

    pub(crate) fn optimize(&mut self) {
        self.drop_dv5_workaround_for_libplacebo();

        loop {
            let mut changed = false;

            let mut i = 0;
            while i + 1 < self.filters.len() {
                // skip non-video filters
                if !matches!(self.filters[i], PipelineFilter::Video(_)) {
                    i += 1;
                    continue;
                }

                // find the next video filter (before overlay). skipping fps is safe: only
                // per-frame filters come after it. setsar only tags frames.
                let mut j = i + 1;
                while j < self.filters.len()
                    && matches!(
                        self.filters[j],
                        PipelineFilter::Audio(_)
                            | PipelineFilter::Video(VideoFilter::Fps(_))
                            | PipelineFilter::Video(VideoFilter::SetSar(_))
                    )
                {
                    j += 1;
                }
                if j >= self.filters.len() || !matches!(self.filters[j], PipelineFilter::Video(_)) {
                    i += 1;
                    continue;
                }

                let fused = Self::try_fuse_cuda(&self.filters[i], &self.filters[j])
                    .or_else(|| Self::try_fuse_qsv(&self.filters[i], &self.filters[j]))
                    .or_else(|| Self::try_fuse_amf(&self.filters[i], &self.filters[j]))
                    .or_else(|| Self::try_fuse_vulkan(&self.filters[i], &self.filters[j]))
                    .or_else(|| Self::try_fuse_vt(&self.filters[i], &self.filters[j]));
                if let Some(fused) = fused {
                    self.filters[i] = fused;
                    self.filters.remove(j);
                    changed = true;
                } else {
                    i += 1;
                }
            }

            if !changed {
                break;
            }
        }
    }

    /// try to fuse consecutive scale_cuda (format, resize) into a single scale_cuda kernel
    fn try_fuse_cuda(a: &PipelineFilter, b: &PipelineFilter) -> Option<PipelineFilter> {
        use VideoFilter::{FormatCuda, LibplaceboCuda, ScaleCuda};
        let (PipelineFilter::Video(va), PipelineFilter::Video(vb)) = (a, b) else {
            return None;
        };
        match (va, vb) {
            (FormatCuda(_), FormatCuda(f)) => Some(PipelineFilter::Video(FormatCuda(f.clone()))),
            (FormatCuda(f), ScaleCuda(s)) if s.size.is_some() => Some(PipelineFilter::Video(
                ScaleCuda(crate::accel::cuda::ScaleCuda {
                    format: Some(s.format.unwrap_or(f.format)),
                    ..s.clone()
                }),
            )),
            (ScaleCuda(s), FormatCuda(f)) if s.size.is_some() => Some(PipelineFilter::Video(
                ScaleCuda(crate::accel::cuda::ScaleCuda {
                    format: Some(f.format),
                    ..s.clone()
                }),
            )),
            // only fuse a tonemap followed by a downscale
            (LibplaceboCuda(l), ScaleCuda(s))
                if s.size
                    .is_some_and(|size| size.pixel_count() < l.input_size.pixel_count())
                    && s.format.is_none_or(|f| f == l.format) =>
            {
                Some(PipelineFilter::Video(LibplaceboCuda(
                    crate::accel::cuda::LibplaceboCuda {
                        size: s.size,
                        ..l.clone()
                    },
                )))
            }
            _ => None,
        }
    }

    fn try_fuse_qsv(a: &PipelineFilter, b: &PipelineFilter) -> Option<PipelineFilter> {
        let (
            PipelineFilter::Video(VideoFilter::VppQsv(va)),
            PipelineFilter::Video(VideoFilter::VppQsv(vb)),
        ) = (a, b)
        else {
            return None;
        };
        // CopyQsv must stay: without input state, VPP may be a passthrough.
        va.fuse(vb)
            .map(|fused| PipelineFilter::Video(VideoFilter::VppQsv(fused)))
    }

    /// libplacebo handles DV5 color itself, so the setparams workaround is not needed.
    /// Keep it for uploaded frames: they pass through swscale first, which can't convert ipt-c2.
    fn drop_dv5_workaround_for_libplacebo(&mut self) {
        let Some(libplacebo) = self.filters.iter().position(|f| {
            matches!(
                f,
                PipelineFilter::Video(VideoFilter::LibplaceboCuda(_))
                    | PipelineFilter::Video(VideoFilter::LibplaceboVaapi(_))
            ) || matches!(f, PipelineFilter::Video(VideoFilter::LibplaceboVulkan(l)) if l.tonemap)
        }) else {
            return;
        };
        let uploaded = self.filters[..libplacebo].iter().any(|f| {
            matches!(
                f,
                PipelineFilter::Video(
                    VideoFilter::HwUpload(_) | VideoFilter::HwUploadCudaWorkaround(_)
                )
            )
        });
        if !uploaded {
            self.filters
                .retain(|f| !matches!(f, PipelineFilter::Video(VideoFilter::Dv5Workaround(_))));
        }
    }

    fn try_fuse_vulkan(a: &PipelineFilter, b: &PipelineFilter) -> Option<PipelineFilter> {
        let (
            PipelineFilter::Video(VideoFilter::LibplaceboVulkan(va)),
            PipelineFilter::Video(VideoFilter::LibplaceboVulkan(vb)),
        ) = (a, b)
        else {
            return None;
        };
        va.fuse(vb)
            .map(|fused| PipelineFilter::Video(VideoFilter::LibplaceboVulkan(fused)))
    }

    fn try_fuse_amf(a: &PipelineFilter, b: &PipelineFilter) -> Option<PipelineFilter> {
        let (
            PipelineFilter::Video(VideoFilter::VppAmf(va)),
            PipelineFilter::Video(VideoFilter::VppAmf(vb)),
        ) = (a, b)
        else {
            return None;
        };
        va.fuse(vb)
            .map(|fused| PipelineFilter::Video(VideoFilter::VppAmf(fused)))
    }

    fn try_fuse_vt(a: &PipelineFilter, b: &PipelineFilter) -> Option<PipelineFilter> {
        let (
            PipelineFilter::Video(VideoFilter::ScaleVt(va)),
            PipelineFilter::Video(VideoFilter::ScaleVt(vb)),
        ) = (a, b)
        else {
            return None;
        };
        va.fuse(vb)
            .map(|fused| PipelineFilter::Video(VideoFilter::ScaleVt(fused)))
    }

    pub(crate) fn build(
        &mut self,
        audio_label: &str,
        video_label: &str,
        subtitle_label: Option<&String>,
        graphics_labels: &[Option<String>],
    ) {
        self.audio_label = audio_label.to_owned();
        self.video_label = video_label.to_owned();

        self.audio_complex_filter.clear();
        self.video_complex_filter.clear();

        let mut video_filter_chains: Vec<String> = Vec::new();

        // build filter chain
        let audio_filter_count = self
            .filters
            .iter()
            .filter(|f| matches!(f, PipelineFilter::Audio(_)))
            .count();

        if audio_filter_count > 0 {
            let mut filter_chain = String::new();

            filter_chain.push_str(&format!("[{}]", self.audio_label));

            let mut audio_chain: Vec<String> = Vec::new();

            for filter in self.filters.iter() {
                if let PipelineFilter::Audio(audio_filter) = filter
                    && let Some(arg) = audio_filter.as_arg()
                {
                    audio_chain.push(arg)
                }
            }

            filter_chain.push_str(&audio_chain.join(","));

            self.audio_label = String::from("[a]");
            filter_chain.push_str(&self.audio_label);

            self.audio_complex_filter = filter_chain;
        }

        let video_filter_count = self
            .filters
            .iter()
            .filter(|f| matches!(f, PipelineFilter::Video(_) | PipelineFilter::Overlay(_)))
            .count();

        if video_filter_count > 0 {
            let mut current_in = self.video_label.clone();
            let mut pending: Vec<String> = Vec::new();
            let mut overlay_num: usize = 0;

            let flush =
                |chains: &mut Vec<String>, pending: &mut Vec<String>, from: &str, to: &str| {
                    chains.push(format!("[{}]{}[{}]", from, pending.join(","), to));
                    pending.clear();
                };

            for filter in &self.filters {
                match filter {
                    PipelineFilter::Video(video_filter) => {
                        if let Some(arg) = video_filter.as_arg() {
                            pending.push(arg);
                        }
                    }
                    PipelineFilter::Overlay(overlay) => {
                        let sec_label = match overlay.secondary_source {
                            OverlaySource::Subtitle => subtitle_label,
                            OverlaySource::Graphics(layer_index) => {
                                graphics_labels.get(layer_index).and_then(Option::as_ref)
                            }
                        };

                        let Some(sec_in) = sec_label else {
                            continue;
                        };

                        let main_label = format!("v_m{}", overlay_num);
                        if !pending.is_empty() {
                            flush(
                                &mut video_filter_chains,
                                &mut pending,
                                &current_in,
                                &main_label,
                            );
                            current_in = main_label;
                        }

                        let sec_args: Vec<String> = overlay
                            .secondary
                            .iter()
                            .filter_map(|f| f.as_arg())
                            .collect();
                        let sec_ref = if sec_args.is_empty() {
                            sec_in.to_owned()
                        } else {
                            let sec_label = format!("v_s{}", overlay_num);
                            video_filter_chains.push(format!(
                                "[{}]{}[{}]",
                                sec_in,
                                sec_args.join(","),
                                sec_label
                            ));
                            sec_label
                        };

                        let out_label = format!("v_o{}", overlay_num);
                        if let Some(arg) = overlay.kind.as_arg(overlay.location.clone()) {
                            video_filter_chains.push(format!(
                                "[{}][{}]{}[{}]",
                                current_in, sec_ref, arg, out_label
                            ));
                        }
                        current_in = out_label;
                        overlay_num += 1;
                    }
                    _ => {}
                }
            }

            if self.strip_hdr_side_data {
                pending.push(String::from(STRIP_HDR_SIDE_DATA));
            }

            if !pending.is_empty() {
                flush(&mut video_filter_chains, &mut pending, &current_in, "v");
                self.video_label = String::from("[v]");
            } else if overlay_num > 0 {
                self.video_label = format!("[{}]", current_in);
            }
        }

        self.video_complex_filter = video_filter_chains.join(";");
    }

    pub(crate) fn audio_label(&self) -> &str {
        &self.audio_label
    }

    pub(crate) fn video_label(&self) -> &str {
        &self.video_label
    }

    pub(crate) fn as_arg(&self) -> ArgVec {
        let mut result = Vec::new();

        if !self.audio_complex_filter.is_empty() {
            result.extend(args![
                "-filter_complex",
                self.audio_complex_filter.to_owned()
            ]);
        }

        if !self.video_complex_filter.is_empty() {
            result.extend(args![
                "-filter_complex",
                self.video_complex_filter.to_owned()
            ]);
        }

        result
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::time::Duration;

    use time::OffsetDateTime;

    use super::*;
    use crate::accel::opencl::{PadOpencl, TonemapOpencl};
    use crate::accel::qsv::Qsv;
    use crate::accel::vaapi::{PadVaapi, TonemapVaapi, Vaapi, VaapiDriver};
    use crate::accel::video_toolbox::VideoToolbox;
    use crate::capabilities::opencl::OpenCLCapabilities;
    use crate::capabilities::qsv::{QsvCapabilities, QsvFourCC};
    use crate::capabilities::vaapi::VaapiCapabilities;
    use crate::capabilities::videotoolbox::VideoToolboxCapabilities;
    use crate::capabilities::vulkan::VulkanCapabilities;
    use crate::color::FrameColor;
    use crate::ffmpeg_info::{KnownHardwareAccel, KnownVideoFilter};
    use crate::frame_size::FrameSize;
    use crate::hw_accel::HardwareAccel;
    use crate::input::{PeriodicClock, PeriodicTiming, WatermarkTiming};
    use crate::output_settings::ScalingMode;
    use crate::overlay_filter::{OverlayFilter, OverlaySource, SoftwareOverlay};
    use crate::pipeline::{HdrFormat, HwPixelFormat, VideoFormat};
    use crate::video_filter::{
        FadeFilter, FormatFilter, HwMapFilter, HwUploadFilter, PadFilter, ScaleFilter,
        StillImageBoundaryFilter, ToneMapFilter,
    };

    #[rstest::rstest]
    #[case::fps("fps=25")]
    #[case::setsar("setsar=1")]
    fn optimize_fuses_qsv_vpp_across(#[case] between_arg: &str) {
        use crate::accel::qsv::VppQsv;
        use crate::frame_rate::FrameRate;
        use crate::video_filter::{FpsFilter, SetSarFilter};

        let size = FrameSize {
            width: 1280,
            height: 720,
        };
        let between: VideoFilter = match between_arg {
            "fps=25" => FpsFilter {
                frame_rate: FrameRate::parse_target("25"),
            }
            .into(),
            _ => SetSarFilter.into(),
        };
        let mut chain = FilterChain::new(vec![
            PipelineFilter::Video(VideoFilter::VppQsv(VppQsv::deinterlace(None))),
            PipelineFilter::Video(between),
            PipelineFilter::Video(VideoFilter::VppQsv(VppQsv::scale(size))),
        ]);

        chain.optimize();

        let args: Vec<_> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect();
        assert_eq!(args.len(), 2, "{args:?}");
        assert!(
            args[0].starts_with("vpp_qsv=deinterlace") && args[0].contains("w=1280"),
            "{args:?}"
        );
        assert_eq!(args[1], between_arg);
    }

    fn video_args(chain: &FilterChain) -> Vec<String> {
        chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect()
    }

    #[rstest::rstest]
    #[case::decoder_frames(true, false, true)]
    #[case::fps_keeps_decoder_frames(true, true, true)]
    #[case::software_decode(false, false, false)]
    fn evaluate_keeps_copy_qsv_only_for_decoder_frames(
        #[case] decoder_frames: bool,
        #[case] with_fps: bool,
        #[case] keeps_copy: bool,
    ) {
        use crate::accel::qsv::CopyQsv;
        use crate::frame_rate::FrameRate;
        use crate::video_filter::FpsFilter;

        let mut filters = Vec::new();
        if with_fps {
            filters.push(PipelineFilter::Video(
                FpsFilter {
                    frame_rate: FrameRate::parse_target("25"),
                }
                .into(),
            ));
        }
        filters.push(PipelineFilter::Video(CopyQsv.into()));
        let mut chain = FilterChain::new(filters);
        let state = FrameState {
            decoder_frames,
            ..sdr_state(FrameSurface::Qsv, PixelFormat::Nv12)
        };

        chain.evaluate(&state, &FfmpegInfo::default());

        let args = video_args(&chain);
        assert_eq!(
            args.iter().any(|a| a == "scale_qsv"),
            keeps_copy,
            "{args:?}"
        );
    }

    #[test]
    fn evaluate_drops_copy_qsv_after_a_filter_that_writes_new_frames() {
        use crate::accel::qsv::CopyQsv;

        let mut chain = FilterChain::new(vec![
            PipelineFilter::Video(
                ScaleFilter {
                    size: Some(FrameSize {
                        width: 1280,
                        height: 720,
                    }),
                    scaling_mode: ScalingMode::ScaleAndPad,
                    input_is_anamorphic: false,
                    flags: None,
                }
                .into(),
            ),
            PipelineFilter::Video(CopyQsv.into()),
        ]);
        let state = FrameState {
            decoder_frames: true,
            ..sdr_state(FrameSurface::Qsv, PixelFormat::Nv12)
        };

        chain.evaluate(&state, &FfmpegInfo::default());

        let args = video_args(&chain);
        assert!(!args.iter().any(|a| a == "scale_qsv"), "{args:?}");
    }

    #[rstest::rstest]
    #[case::copy_first(true)]
    #[case::copy_last(false)]
    fn optimize_keeps_copy_qsv_beside_potentially_passthrough_vpp(#[case] copy_first: bool) {
        use crate::accel::qsv::{CopyQsv, VppQsv};

        let copy = PipelineFilter::Video(CopyQsv.into());
        let vpp = PipelineFilter::Video(VideoFilter::VppQsv(VppQsv::format(PixelFormat::Nv12)));
        let mut chain = FilterChain::new(if copy_first {
            vec![copy, vpp]
        } else {
            vec![vpp, copy]
        });

        chain.optimize();

        assert_eq!(
            video_args(&chain),
            if copy_first {
                vec!["scale_qsv", "vpp_qsv=format=nv12"]
            } else {
                vec!["vpp_qsv=format=nv12", "scale_qsv"]
            }
        );
    }

    fn vaapi_accel() -> HardwareAccel {
        HardwareAccel::Vaapi(Vaapi {
            device: String::from("/dev/dri/renderD128"),
            driver: Some(VaapiDriver::Ihd),
            capabilities: VaapiCapabilities {
                vendor: String::from("test"),
                supported: HashSet::new(),
                vpp_pixel_formats: HashSet::new(),
                can_hdr_to_sdr_tonemap: HashSet::new(),
                can_hdr_to_hdr_tonemap: HashSet::new(),
                can_overlay: false,
                rotation_flags: 0,
                rate_control: HashMap::new(),
                amd_encode_engine: None,
                pci_device_id: None,
            },
            opencl_capabilities: OpenCLCapabilities::default(),
            vulkan_capabilities: None,
            prefer_low_power: true,
        })
    }

    #[test]
    fn graphics_overlays_bind_indexed_labels_in_layer_order() {
        let state = hdr_vaapi_state();
        let overlay = |layer_index| {
            PipelineFilter::Overlay(OverlayFilter {
                kind: SoftwareOverlay::default().into(),
                secondary: Vec::new(),
                secondary_initial_state: state.clone(),
                secondary_source: OverlaySource::Graphics(layer_index),
                location: None,
            })
        };
        let mut chain = FilterChain::new(vec![overlay(0), overlay(1)]);

        chain.build(
            "0:a",
            "0:v",
            None,
            &[Some(String::from("2:0")), Some(String::from("3:0"))],
        );

        let filter_complex = &chain.as_arg()[1];
        let lower = filter_complex.find("[2:0]overlay").unwrap();
        let upper = filter_complex.find("[3:0]overlay").unwrap();
        assert!(
            lower < upper,
            "layers must be composited from first to last"
        );
    }

    fn sdr_state(surface: FrameSurface, pixel_format: PixelFormat) -> FrameState {
        FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface,
            pixel_format,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    fn periodic_watermark(after_loop: Vec<VideoFilter>) -> PipelineFilter {
        let fades = FadeFilter::for_graphics(
            Some(&WatermarkTiming::Periodic(PeriodicTiming {
                clock: PeriodicClock::Content,
                frequency_ms: 2000,
                phase_offset_ms: None,
                disable_after_ms: None,
                fade_ms: Some(200),
                hold_ms: 400,
            })),
            OffsetDateTime::UNIX_EPOCH,
            Duration::ZERO,
            Duration::from_secs(4),
        );

        let mut secondary: Vec<VideoFilter> = vec![
            ScaleFilter {
                size: Some(FrameSize {
                    width: 192,
                    height: 192,
                }),
                scaling_mode: ScalingMode::ScaleAndPad,
                input_is_anamorphic: false,
                flags: None,
            }
            .into(),
            StillImageBoundaryFilter.into(),
        ];
        secondary.extend(fades.into_iter().map(VideoFilter::from));
        secondary.extend(after_loop);

        PipelineFilter::Overlay(OverlayFilter {
            kind: SoftwareOverlay::default().into(),
            secondary,
            secondary_initial_state: FrameState {
                size: FrameSize {
                    width: 200,
                    height: 200,
                },
                ..sdr_state(FrameSurface::System, PixelFormat::Rgba)
            },
            secondary_source: OverlaySource::Graphics(0),
            location: None,
        })
    }

    fn secondary_chain(
        overlay: PipelineFilter,
        accel: Option<HardwareAccel>,
        ffmpeg_info: &FfmpegInfo,
        main: FrameState,
    ) -> String {
        let mut chain = FilterChain::new(vec![overlay]);
        chain.resolve(
            ffmpeg_info,
            &accel,
            &VideoFilterOptions::default(),
            &main,
            &EncoderTarget {
                surface: main.surface,
                pixel_format: Some(main.pixel_format),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.build("0:a", "0:v", None, &[Some(String::from("1:0"))]);

        let filter_complex = &chain.as_arg()[1];
        let start = filter_complex.find("[1:0]").unwrap();
        let end = filter_complex[start..].find(';').unwrap();
        filter_complex[start..start + end].to_owned()
    }

    #[test]
    fn software_overlay_converts_still_image_before_boundary() {
        let sec = secondary_chain(
            periodic_watermark(Vec::new()),
            None,
            &FfmpegInfo::default(),
            sdr_state(FrameSurface::System, PixelFormat::Yuv420p),
        );

        assert!(
            sec.contains("setsar=1,format=yuva420p,format=color_ranges=tv,fade="),
            "unexpected secondary: {sec}"
        );
        assert_eq!(sec.matches("format=").count(), 2, "{sec}");
    }

    fn vulkan_overlay_graph(main: FrameState, libplacebo_options: &[&str]) -> String {
        let accel = HardwareAccel::Vulkan(crate::accel::vulkan::Vulkan {
            capabilities: VulkanCapabilities {
                device_index: 0,
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                can_import_drm_prime: false,
                decode_dpb_coincide: false,
            },
        });
        let ffmpeg_info = FfmpegInfo {
            video_filter_options: HashMap::from([(
                KnownVideoFilter::LibPlacebo.to_string(),
                libplacebo_options.iter().map(|o| (*o).to_owned()).collect(),
            )]),
            ..ffmpeg_info_with_libplacebo()
        };
        let mut chain = FilterChain::new(vec![periodic_watermark(Vec::new())]);
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &VideoFilterOptions::default(),
            &main,
            &EncoderTarget {
                surface: FrameSurface::Vulkan,
                pixel_format: Some(main.pixel_format),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.build("0:a", "0:v", None, &[Some(String::from("1:0"))]);
        chain.as_arg()[1].to_string()
    }

    #[test]
    fn vulkan_overlay_composites_with_libplacebo_at_output_rate() {
        let graph = vulkan_overlay_graph(
            sdr_state(FrameSurface::Vulkan, PixelFormat::Nv12),
            &["shader_cache", "timing"],
        );

        assert!(
            graph.contains("alpha=1:enable='between(t,2.8,4.4)',hwupload[v_s0]"),
            "{graph}"
        );
        assert!(
            graph.contains(
                "[0:v][v_s0]libplacebo=inputs=2:timing=first:format=nv12:colorspace=unknown:range=tv:disable_linear=1:pos_w='if(idx,iw,ow)':pos_h='if(idx,ih,oh)',setsar=1[v_o0]"
            ),
            "{graph}"
        );
        assert!(!graph.contains("hwdownload"), "{graph}");
    }

    #[test]
    fn vulkan_overlay_keeps_10_bit() {
        let graph = vulkan_overlay_graph(
            sdr_state(FrameSurface::Vulkan, PixelFormat::P010),
            &["shader_cache", "timing"],
        );
        assert!(
            graph.contains("libplacebo=inputs=2:timing=first:format=p010:"),
            "{graph}"
        );
        assert!(!graph.contains("hwdownload"), "{graph}");
    }

    #[test]
    fn vulkan_overlay_on_anamorphic_frames_stays_in_software() {
        let graph = vulkan_overlay_graph(
            FrameState {
                is_anamorphic: true,
                ..sdr_state(FrameSurface::Vulkan, PixelFormat::Nv12)
            },
            &["shader_cache", "timing"],
        );
        assert!(!graph.contains("inputs=2"), "{graph}");
        assert!(graph.contains("overlay="), "{graph}");
    }

    #[test]
    fn vulkan_overlay_converts_canvas_to_rgba_once() {
        let accel = HardwareAccel::Vulkan(crate::accel::vulkan::Vulkan {
            capabilities: VulkanCapabilities {
                device_index: 0,
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                can_import_drm_prime: false,
                decode_dpb_coincide: false,
            },
        });
        let ffmpeg_info = FfmpegInfo {
            video_filter_options: HashMap::from([(
                KnownVideoFilter::LibPlacebo.to_string(),
                HashSet::from([String::from("shader_cache"), String::from("timing")]),
            )]),
            ..ffmpeg_info_with_libplacebo()
        };
        let main = sdr_state(FrameSurface::Vulkan, PixelFormat::Nv12);
        let canvas = |format| {
            PipelineFilter::Overlay(OverlayFilter {
                kind: SoftwareOverlay::default().into(),
                secondary: vec![
                    FormatFilter {
                        format: PixelFormat::Bgra,
                    }
                    .into(),
                ],
                secondary_initial_state: sdr_state(FrameSurface::System, format),
                secondary_source: OverlaySource::Graphics(0),
                location: None,
            })
        };

        let yuva = secondary_chain(
            canvas(PixelFormat::Yuva420p),
            Some(accel.clone()),
            &ffmpeg_info,
            main.clone(),
        );
        assert_eq!(yuva, "[1:0]format=rgba,hwupload[v_s0]");

        let rgba = secondary_chain(canvas(PixelFormat::Rgba), Some(accel), &ffmpeg_info, main);
        assert_eq!(rgba, "[1:0]hwupload[v_s0]");
    }

    #[test]
    fn vulkan_overlay_needs_libplacebo_timing_option() {
        let graph = vulkan_overlay_graph(
            sdr_state(FrameSurface::Vulkan, PixelFormat::Nv12),
            &["shader_cache"],
        );
        assert!(!graph.contains("inputs=2"), "{graph}");
        assert!(graph.contains("overlay="), "{graph}");
    }

    #[test]
    fn vaapi_overlay_converts_still_image_before_boundary_and_only_uploads_after() {
        let accel = HardwareAccel::Vaapi(Vaapi {
            capabilities: VaapiCapabilities {
                vpp_pixel_formats: HashSet::from([
                    libva_sys::VA_FOURCC_NV12,
                    libva_sys::VA_FOURCC_BGRA,
                ]),
                can_overlay: true,
                ..vaapi_accel_with_tonemap(VaapiDriver::Ihd, false, false, false).capabilities
            },
            ..vaapi_accel_with_tonemap(VaapiDriver::Ihd, false, false, false)
        });

        let sec = secondary_chain(
            periodic_watermark(Vec::new()),
            Some(accel),
            &ffmpeg_info_with_filters(&[KnownVideoFilter::OverlayVaapi]),
            sdr_state(FrameSurface::Vaapi, PixelFormat::Nv12),
        );

        assert!(
            sec.contains("setsar=1,format=bgra,fade="),
            "unexpected secondary: {sec}"
        );
        assert!(
            sec.ends_with("',hwupload=derive_device=vaapi[v_s0]"),
            "{sec}"
        );
        assert_eq!(sec.matches("format=").count(), 1, "{sec}");
    }

    fn cuda_overlay_secondary_for_state(overlay: PipelineFilter, main_state: FrameState) -> String {
        use crate::accel::cuda::Cuda;
        use crate::capabilities::nvidia::NvidiaCapabilities;

        let accel = HardwareAccel::Cuda(Cuda::new(
            NvidiaCapabilities {
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                device_uuid: None,
                encode_probe_error: None,
            },
            None,
        ));
        let mut ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::OverlayCuda]);
        ffmpeg_info.capabilities = crate::ffmpeg_info::FfmpegCapabilities::all();
        secondary_chain(overlay, Some(accel), &ffmpeg_info, main_state)
    }

    fn cuda_overlay_secondary(overlay: PipelineFilter) -> String {
        cuda_overlay_secondary_for_state(overlay, sdr_state(FrameSurface::Cuda, PixelFormat::Nv12))
    }

    #[test]
    fn cuda_overlay_pins_limited_range_before_still_image_boundary() {
        let sec = cuda_overlay_secondary(periodic_watermark(Vec::new()));

        assert!(
            sec.contains("setsar=1,format=yuva420p,format=color_ranges=tv,fade="),
            "unexpected secondary: {sec}"
        );
        assert!(sec.ends_with(",hwupload=derive_device=cuda[v_s0]"), "{sec}");
        assert_eq!(sec.matches("color_ranges").count(), 1, "{sec}");
    }

    #[test]
    fn cuda_overlay_pins_limited_range_before_upload() {
        let sec = cuda_overlay_secondary(PipelineFilter::Overlay(OverlayFilter {
            kind: SoftwareOverlay::default().into(),
            secondary: Vec::new(),
            secondary_initial_state: sdr_state(FrameSurface::System, PixelFormat::Rgba),
            secondary_source: OverlaySource::Graphics(0),
            location: None,
        }));

        assert_eq!(
            sec,
            "[1:0]format=yuva420p,format=color_ranges=tv,hwupload=derive_device=cuda[v_s0]"
        );
    }

    #[test]
    fn cuda_overlay_matches_hardware_resident_full_range_main() {
        let mut main = sdr_state(FrameSurface::Cuda, PixelFormat::Nv12);
        main.color.set_full_range(true);
        let sec = cuda_overlay_secondary_for_state(
            PipelineFilter::Overlay(OverlayFilter {
                kind: SoftwareOverlay::default().into(),
                secondary: Vec::new(),
                secondary_initial_state: sdr_state(FrameSurface::System, PixelFormat::Rgba),
                secondary_source: OverlaySource::Graphics(0),
                location: None,
            }),
            main,
        );

        assert_eq!(
            sec,
            "[1:0]format=yuva420p,format=color_ranges=pc,hwupload=derive_device=cuda[v_s0]"
        );
    }

    #[test]
    fn cuda_overlay_pins_limited_range_for_uploaded_full_range_main() {
        let mut main = sdr_state(FrameSurface::System, PixelFormat::Yuv420p);
        main.color.set_full_range(true);
        let sec = cuda_overlay_secondary_for_state(
            PipelineFilter::Overlay(OverlayFilter {
                kind: SoftwareOverlay::default().into(),
                secondary: Vec::new(),
                secondary_initial_state: sdr_state(FrameSurface::System, PixelFormat::Rgba),
                secondary_source: OverlaySource::Graphics(0),
                location: None,
            }),
            main,
        );

        assert_eq!(
            sec,
            "[1:0]format=yuva420p,format=color_ranges=tv,hwupload=derive_device=cuda[v_s0]"
        );
    }

    #[test]
    fn unknown_filter_after_boundary_keeps_conversion_at_the_end() {
        let after_loop = ScaleFilter {
            size: Some(FrameSize {
                width: 96,
                height: 96,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
            input_is_anamorphic: false,
            flags: None,
        };

        let sec = secondary_chain(
            periodic_watermark(vec![after_loop.into()]),
            None,
            &FfmpegInfo::default(),
            sdr_state(FrameSurface::System, PixelFormat::Yuv420p),
        );

        assert!(sec.contains("setsar=1,fade="), "{sec}");
        assert!(
            sec.ends_with("setsar=1,format=yuva420p,format=color_ranges=tv[v_s0]"),
            "{sec}"
        );
    }

    fn vaapi_accel_with_tonemap(
        driver: VaapiDriver,
        hdr_to_sdr: bool,
        hdr_to_hdr: bool,
        opencl: bool,
    ) -> Vaapi {
        let mut can_hdr_to_sdr_tonemap = HashSet::new();
        let mut can_hdr_to_hdr_tonemap = HashSet::new();
        if hdr_to_sdr {
            can_hdr_to_sdr_tonemap.insert(libva_sys::VA_FOURCC_P010);
        }
        if hdr_to_hdr {
            can_hdr_to_hdr_tonemap.insert(libva_sys::VA_FOURCC_P010);
        }
        let vendor = match driver {
            VaapiDriver::Ihd => "Intel iHD driver for Intel(R) Gen Graphics - 26.2.4 ()",
            VaapiDriver::I965 => "Intel i965 driver for Intel(R) Haswell Desktop - 2.4.1",
            VaapiDriver::RadeonSI => {
                "Mesa Gallium driver 26.2.4 for AMD Radeon RX 550 / 550 Series (radeonsi, polaris12, ACO)"
            }
        };
        Vaapi {
            device: String::from("/dev/dri/renderD128"),
            driver: Some(driver),
            capabilities: VaapiCapabilities {
                vendor: String::from(vendor),
                supported: HashSet::new(),
                vpp_pixel_formats: HashSet::new(),
                can_hdr_to_sdr_tonemap,
                can_hdr_to_hdr_tonemap,
                can_overlay: false,
                rotation_flags: 0,
                rate_control: HashMap::new(),
                amd_encode_engine: None,
                pci_device_id: None,
            },
            opencl_capabilities: OpenCLCapabilities {
                va_api_sharing_device_count: if opencl { 1 } else { 0 },
            },
            vulkan_capabilities: None,
            prefer_low_power: true,
        }
    }

    fn ffmpeg_info_with_filters(filters: &[KnownVideoFilter]) -> FfmpegInfo {
        let mut video_filters = HashSet::new();
        for f in filters {
            video_filters.insert(f.to_string());
        }
        FfmpegInfo {
            video_filters,
            ..Default::default()
        }
    }

    fn hdr_vaapi_state() -> FrameState {
        FrameState {
            size: FrameSize {
                width: 3840,
                height: 2160,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::Vaapi,
            pixel_format: PixelFormat::P010,
            color: FrameColor::default(),
            hdr_format: HdrFormat::Hdr10,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    #[rstest::rstest]
    #[case::fps("fps=30")]
    #[case::setsar("setsar=1")]
    fn resolve_maps_back_from_opencl_before(#[case] after_arg: &str) {
        let tonemap: VideoFilter = TonemapOpencl {
            algorithm: Some(String::from("hable")),
            output_format: HwPixelFormat::Nv12,
        }
        .into();
        let after: VideoFilter = match after_arg {
            "fps=30" => crate::video_filter::FpsFilter {
                frame_rate: crate::frame_rate::FrameRate::parse_target("30"),
            }
            .into(),
            _ => crate::video_filter::SetSarFilter.into(),
        };
        let mut chain = FilterChain::new(vec![
            PipelineFilter::Video(tonemap),
            PipelineFilter::Video(after),
        ]);

        chain.resolve(
            &FfmpegInfo::default(),
            &Some(vaapi_accel()),
            &VideoFilterOptions::default(),
            &hdr_vaapi_state(),
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let args: Vec<_> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect();
        assert_eq!(args.len(), 4, "{args:?}");
        assert_eq!(args[0], "hwmap=derive_device=opencl");
        assert!(args[1].starts_with("tonemap_opencl="), "{args:?}");
        assert_eq!(args[2], "hwmap=derive_device=vaapi:reverse=1");
        assert_eq!(args[3], after_arg);
    }

    #[test]
    fn resolve_uploads_through_vaapi_for_opencl_tonemap() {
        let tonemap: VideoFilter = TonemapOpencl {
            algorithm: Some(String::from("hable")),
            output_format: HwPixelFormat::Nv12,
        }
        .into();
        let mut chain = FilterChain::new(vec![PipelineFilter::Video(tonemap)]);

        chain.resolve(
            &FfmpegInfo::default(),
            &Some(HardwareAccel::Vaapi(vaapi_accel_with_opencl(true))),
            &VideoFilterOptions::default(),
            &FrameState {
                surface: FrameSurface::System,
                ..hdr_vaapi_state()
            },
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let args: Vec<_> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect();
        assert_eq!(args.len(), 4, "{args:?}");
        assert_eq!(args[0], "hwupload=derive_device=vaapi");
        assert_eq!(args[1], "hwmap=derive_device=opencl");
        assert!(args[2].starts_with("tonemap_opencl="), "{args:?}");
        assert_eq!(args[3], "hwmap=derive_device=vaapi:reverse=1");
    }

    #[test]
    fn resolve_inserts_hwmap_for_opencl_tonemap_on_vaapi() {
        let accel = vaapi_accel();
        let initial_state = hdr_vaapi_state();
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let tonemap: VideoFilter = TonemapOpencl {
            algorithm: Some(String::from("hable")),
            output_format: HwPixelFormat::Nv12,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(tonemap)]);

        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        assert!(
            video_filters.len() >= 3,
            "expected at least 3 video filters (hwmap + tonemap + hwmap), got {}",
            video_filters.len()
        );

        assert!(
            matches!(
                video_filters[0],
                VideoFilter::HwMap(HwMapFilter {
                    from_surface: FrameSurface::Vaapi,
                    to_surface: FrameSurface::OpenCL,
                    reverse: false
                })
            ),
            "first filter should be HwMap from Vaapi to OpenCL"
        );

        assert!(
            matches!(video_filters[1], VideoFilter::TonemapOpencl(_)),
            "second filter should be the tonemap opencl filter"
        );

        assert!(
            matches!(
                video_filters[2],
                VideoFilter::HwMap(HwMapFilter {
                    from_surface: FrameSurface::OpenCL,
                    to_surface: FrameSurface::Vaapi,
                    reverse: true,
                })
            ),
            "third filter should be HwMap from OpenCL back to Vaapi"
        );
    }

    #[test]
    fn resolve_and_build_produces_correct_filter_complex_for_opencl_tonemap() {
        let accel = vaapi_accel();
        let initial_state = hdr_vaapi_state();
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let tonemap: VideoFilter = TonemapOpencl {
            algorithm: Some(String::from("hable")),
            output_format: HwPixelFormat::Nv12,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(tonemap)]);

        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.build("0:a", "0:v", None, &[]);

        let args = chain.as_arg();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-filter_complex");

        let filter_complex = &args[1];
        assert!(
            filter_complex.contains("hwmap=derive_device=opencl"),
            "filter_complex should contain hwmap to opencl: {filter_complex}"
        );
        assert!(
            filter_complex.contains("tonemap_opencl="),
            "filter_complex should contain tonemap_opencl: {filter_complex}"
        );
        assert!(
            filter_complex.contains("hwmap=derive_device=vaapi"),
            "filter_complex should contain hwmap back to vaapi: {filter_complex}"
        );

        let expected_order = "hwmap=derive_device=opencl,tonemap_opencl=";
        assert!(
            filter_complex.contains(expected_order),
            "hwmap to opencl should appear immediately before tonemap_opencl: {filter_complex}"
        );
    }

    // vpp_qsv lists RGB4 but its format= cannot emit bgra, so the conversion must go
    // through software instead of silently leaving the frame in the wrong format
    fn qsv_accel_with_rgb4() -> HardwareAccel {
        HardwareAccel::Qsv(Qsv {
            capabilities: QsvCapabilities {
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                upload_formats: HashSet::from([
                    QsvFourCC(libvpl_sys::MFX_FOURCC_NV12),
                    QsvFourCC(libvpl_sys::MFX_FOURCC_RGB4),
                ]),
                convert_pairs: HashSet::from([
                    (
                        QsvFourCC(libvpl_sys::MFX_FOURCC_NV12),
                        QsvFourCC(libvpl_sys::MFX_FOURCC_NV12),
                    ),
                    (
                        QsvFourCC(libvpl_sys::MFX_FOURCC_RGB4),
                        QsvFourCC(libvpl_sys::MFX_FOURCC_NV12),
                    ),
                ]),
                vpp_filters: HashSet::new(),
                rotation_formats: HashSet::new(),
                composite_pairs: HashSet::new(),
                runtime_api: None,
            },
        })
    }

    fn sdr_1080p_state(surface: FrameSurface, pixel_format: PixelFormat) -> FrameState {
        FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface,
            pixel_format,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    fn resolve_to_qsv_bgra(initial_state: &FrameState) -> Vec<PipelineFilter> {
        let mut chain = FilterChain::new(Vec::new());
        chain.resolve(
            &FfmpegInfo::default(),
            &Some(qsv_accel_with_rgb4()),
            &VideoFilterOptions::default(),
            initial_state,
            &EncoderTarget {
                surface: FrameSurface::Qsv,
                pixel_format: Some(PixelFormat::Bgra),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.filters
    }

    #[test]
    fn resolve_converts_to_bgra_in_software_on_the_qsv_surface() {
        let filters = resolve_to_qsv_bgra(&sdr_1080p_state(FrameSurface::Qsv, PixelFormat::Nv12));

        assert!(
            matches!(
                filters.as_slice(),
                [
                    PipelineFilter::Video(VideoFilter::HwDownload(_)),
                    PipelineFilter::Video(VideoFilter::Format(FormatFilter {
                        format: PixelFormat::Bgra
                    })),
                    PipelineFilter::Video(VideoFilter::HwUpload(_)),
                ]
            ),
            "expected hwdownload -> format=bgra -> hwupload, got {:?}",
            filters
        );
    }

    #[test]
    fn resolve_converts_to_bgra_before_upload_to_qsv() {
        let filters =
            resolve_to_qsv_bgra(&sdr_1080p_state(FrameSurface::System, PixelFormat::Yuv420p));

        assert!(
            matches!(
                filters.as_slice(),
                [
                    PipelineFilter::Video(VideoFilter::Format(FormatFilter {
                        format: PixelFormat::Bgra
                    })),
                    PipelineFilter::Video(VideoFilter::HwUpload(_)),
                ]
            ),
            "expected format=bgra -> hwupload, got {:?}",
            filters
        );
    }

    #[test]
    fn resolve_converts_10bit_to_8bit_before_upload_to_videotoolbox() {
        let accel = HardwareAccel::VideoToolbox(VideoToolbox::new(VideoToolboxCapabilities {
            supported_decoders: HashSet::new(),
            supported_interlaced_decoders: HashSet::new(),
            supported_encoders: HashSet::from([(VideoFormat::Hevc, 8)]),
        }));
        let mut chain = FilterChain::new(Vec::new());
        chain.resolve(
            &FfmpegInfo::default(),
            &Some(accel),
            &VideoFilterOptions::default(),
            &sdr_1080p_state(FrameSurface::System, PixelFormat::Yuv420p10le),
            &EncoderTarget {
                surface: FrameSurface::VideoToolbox,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        assert!(
            matches!(
                chain.filters.as_slice(),
                [
                    PipelineFilter::Video(VideoFilter::Format(FormatFilter {
                        format: PixelFormat::Nv12
                    })),
                    PipelineFilter::Video(VideoFilter::HwUpload(HwUploadFilter {
                        source_format: PixelFormat::Nv12,
                        ..
                    })),
                ]
            ),
            "expected format=nv12 -> hwupload, got {:?}",
            chain.filters
        );
    }

    #[test]
    fn resolve_does_not_insert_hwmap_when_surfaces_match() {
        let accel = vaapi_accel();
        let initial_state = hdr_vaapi_state();
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let format_filter: VideoFilter = FormatFilter {
            format: PixelFormat::Nv12,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(format_filter)]);

        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let has_hwmap = chain
            .filters
            .iter()
            .any(|f| matches!(f, PipelineFilter::Video(VideoFilter::HwMap(_))));

        assert!(
            !has_hwmap,
            "no HwMap should be inserted when no hw-to-hw transition is needed"
        );
    }

    // -- tonemap_vaapi best_filter tests --

    #[test]
    fn best_filter_skips_tonemap_opencl_on_mesa() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, true, false, true);
        let ffmpeg_info = ffmpeg_info_with_filters(&[
            KnownVideoFilter::TonemapOpencl,
            KnownVideoFilter::TonemapVaapi,
        ]);

        let result = vaapi.best_filter(
            &libplacebo_tonemap(PixelFormat::Nv12),
            &ffmpeg_info,
            &hdr_vaapi_state(),
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::TonemapVaapi(_)),
            "{:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_selects_tonemap_vaapi_for_hdr_to_sdr_when_capable() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, true, false, false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::TonemapVaapi]);
        let state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(
                result,
                VideoFilter::TonemapVaapi(TonemapVaapi {
                    output_format: HwPixelFormat::Nv12
                })
            ),
            "expected TonemapVaapi with Nv12 output, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_selects_tonemap_vaapi_for_hdr_to_hdr_when_capable() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, false, true, false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::TonemapVaapi]);
        let state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::P010,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(
                result,
                VideoFilter::TonemapVaapi(TonemapVaapi {
                    output_format: HwPixelFormat::P010
                })
            ),
            "expected TonemapVaapi with P010le output, got {:?}",
            result.as_arg()
        );
    }

    fn vaapi_accel_with_libplacebo(can_import_drm_prime: bool) -> Vaapi {
        Vaapi {
            vulkan_capabilities: Some(VulkanCapabilities {
                device_index: 0,
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                can_import_drm_prime,
                decode_dpb_coincide: false,
            }),
            // enable the other tonemap routes, so libplacebo must win over them
            ..vaapi_accel_with_tonemap(VaapiDriver::Ihd, true, true, true)
        }
    }

    fn ffmpeg_info_with_libplacebo() -> FfmpegInfo {
        FfmpegInfo {
            capabilities: crate::ffmpeg_info::FfmpegCapabilities::all(),
            hwaccels: HashSet::from([KnownHardwareAccel::Vulkan.to_string()]),
            video_filter_options: HashMap::from([(
                KnownVideoFilter::LibPlacebo.to_string(),
                HashSet::from([String::from("shader_cache")]),
            )]),
            ..ffmpeg_info_with_filters(&[
                KnownVideoFilter::LibPlacebo,
                KnownVideoFilter::ScaleVulkan,
                KnownVideoFilter::TonemapOpencl,
                KnownVideoFilter::TonemapVaapi,
            ])
        }
    }

    #[test]
    fn resolve_uses_shader_cache_for_vulkan_format_only_conversion() {
        let accel = HardwareAccel::Vulkan(crate::accel::vulkan::Vulkan {
            capabilities: VulkanCapabilities {
                device_index: 0,
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                can_import_drm_prime: false,
                decode_dpb_coincide: false,
            },
        });
        let ffmpeg_info = FfmpegInfo {
            video_filter_options: HashMap::from([(
                KnownVideoFilter::LibPlacebo.to_string(),
                HashSet::from([String::from("shader_cache")]),
            )]),
            ..ffmpeg_info_with_libplacebo()
        };
        let mut options = VideoFilterOptions::default();
        options.libplacebo.shader_cache = Some("cache/libplacebo".into());

        let mut chain = FilterChain::new(Vec::new());
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &options,
            &sdr_state(FrameSurface::Vulkan, PixelFormat::P010),
            &EncoderTarget {
                surface: FrameSurface::Vulkan,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        assert_eq!(
            video_args(&chain),
            ["libplacebo=format=nv12:shader_cache=cache/libplacebo/"]
        );
    }

    fn resolve_vulkan(filters: Vec<VideoFilter>, size: FrameSize) -> Vec<String> {
        let accel = HardwareAccel::Vulkan(crate::accel::vulkan::Vulkan {
            capabilities: VulkanCapabilities {
                device_index: 0,
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                can_import_drm_prime: false,
                decode_dpb_coincide: false,
            },
        });
        let mut chain = FilterChain::new(filters.into_iter().map(PipelineFilter::Video).collect());
        chain.resolve(
            &ffmpeg_info_with_libplacebo(),
            &Some(accel),
            &VideoFilterOptions::default(),
            &FrameState {
                size,
                ..sdr_state(FrameSurface::Vulkan, PixelFormat::Nv12)
            },
            &EncoderTarget {
                surface: FrameSurface::Vulkan,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        video_args(&chain)
    }

    #[test]
    fn resolve_folds_scale_and_pad_into_libplacebo_on_vulkan() {
        let scale: VideoFilter = ScaleFilter {
            size: Some(FrameSize {
                width: 1440,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
            input_is_anamorphic: false,
            flags: None,
        }
        .into();
        let args = resolve_vulkan(
            vec![scale, pad_to_1080p()],
            FrameSize {
                width: 640,
                height: 480,
            },
        );
        assert_eq!(
            args,
            [
                "libplacebo=w=1920:h=1080:pos_x=240:pos_y=0:pos_w=1440:pos_h=1080:fillcolor=black,setsar=1"
            ]
        );
    }

    #[test]
    fn resolve_pads_with_libplacebo_on_vulkan() {
        let args = resolve_vulkan(
            vec![pad_to_1080p()],
            FrameSize {
                width: 1920,
                height: 800,
            },
        );
        assert_eq!(
            args,
            [
                "libplacebo=w=1920:h=1080:pos_x=0:pos_y=140:pos_w=1920:pos_h=800:fillcolor=black,setsar=1"
            ]
        );
    }

    fn dv5_vulkan_tonemap_args(decoded: FrameSurface, pixel_format: PixelFormat) -> Vec<String> {
        let accel = HardwareAccel::Vulkan(crate::accel::vulkan::Vulkan {
            capabilities: VulkanCapabilities {
                device_index: 0,
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                can_import_drm_prime: false,
                decode_dpb_coincide: false,
            },
        });
        let mut chain = FilterChain::new(vec![
            PipelineFilter::Video(crate::video_filter::Dv5WorkaroundFilter.into()),
            PipelineFilter::Video(libplacebo_tonemap(PixelFormat::Yuv420p)),
        ]);
        chain.resolve(
            &ffmpeg_info_with_libplacebo(),
            &Some(accel),
            &VideoFilterOptions::default(),
            &FrameState {
                hdr_format: HdrFormat::Dv5,
                ..sdr_state(decoded, pixel_format)
            },
            &EncoderTarget {
                surface: FrameSurface::System,
                pixel_format: Some(PixelFormat::Yuv420p),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.optimize();
        video_args(&chain)
    }

    #[test]
    fn dv5_workaround_dropped_when_libplacebo_gets_decoded_vulkan_frames() {
        let args = dv5_vulkan_tonemap_args(FrameSurface::Vulkan, PixelFormat::P010);
        assert!(
            args.iter().any(|a| a.starts_with("libplacebo=tonemapping")),
            "{args:?}"
        );
        assert!(!args.iter().any(|a| a.starts_with("setparams")), "{args:?}");
    }

    #[test]
    fn dv5_workaround_kept_before_upload_from_software_decode() {
        let args = dv5_vulkan_tonemap_args(FrameSurface::System, PixelFormat::Yuv420p10le);
        let setparams = args.iter().position(|a| a.starts_with("setparams"));
        let upload = args.iter().position(|a| a.contains("hwupload"));
        assert!(
            args.iter().any(|a| a.starts_with("libplacebo=tonemapping")),
            "{args:?}"
        );
        assert!(
            setparams.is_some() && setparams < upload,
            "setparams must precede the format conversion and hwupload: {args:?}"
        );
    }

    fn libplacebo_tonemap(output_format: PixelFormat) -> VideoFilter {
        ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format,
        }
        .into()
    }

    #[test]
    fn best_filter_prefers_libplacebo_for_hdr_to_sdr() {
        let result = vaapi_accel_with_libplacebo(true).best_filter(
            &libplacebo_tonemap(PixelFormat::Yuv420p),
            &ffmpeg_info_with_libplacebo(),
            &hdr_vaapi_state(),
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::LibplaceboVaapi(_)),
            "{:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_keeps_libplacebo_off_hdr_to_hdr() {
        let result = vaapi_accel_with_libplacebo(true).best_filter(
            &libplacebo_tonemap(PixelFormat::Yuv420p10le),
            &ffmpeg_info_with_libplacebo(),
            &hdr_vaapi_state(),
            &VideoFilterOptions::default(),
        );
        assert!(
            !matches!(result, VideoFilter::LibplaceboVaapi(_)),
            "{:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_skips_libplacebo_without_drm_prime_import() {
        let result = vaapi_accel_with_libplacebo(false).best_filter(
            &libplacebo_tonemap(PixelFormat::Yuv420p),
            &ffmpeg_info_with_libplacebo(),
            &hdr_vaapi_state(),
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::TonemapOpencl(_)),
            "{:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_skips_libplacebo_without_vulkan_import() {
        let ffmpeg_info = FfmpegInfo {
            video_filter_options: HashMap::new(),
            ..ffmpeg_info_with_libplacebo()
        };
        let result = vaapi_accel_with_libplacebo(true).best_filter(
            &libplacebo_tonemap(PixelFormat::Yuv420p),
            &ffmpeg_info,
            &hdr_vaapi_state(),
            &VideoFilterOptions::default(),
        );
        assert!(
            matches!(result, VideoFilter::TonemapOpencl(_)),
            "{:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_skips_libplacebo_without_scale_vulkan() {
        let ffmpeg_info = FfmpegInfo {
            hwaccels: HashSet::from([KnownHardwareAccel::Vulkan.to_string()]),
            ..ffmpeg_info_with_filters(&[KnownVideoFilter::LibPlacebo])
        };
        let result = vaapi_accel_with_libplacebo(true).best_filter(
            &libplacebo_tonemap(PixelFormat::Yuv420p),
            &ffmpeg_info,
            &hdr_vaapi_state(),
            &VideoFilterOptions::default(),
        );
        assert!(
            !matches!(result, VideoFilter::LibplaceboVaapi(_)),
            "{:?}",
            result.as_arg()
        );
    }

    #[test]
    fn resolve_libplacebo_on_vaapi_initializes_vulkan_from_vaapi() {
        let vaapi = vaapi_accel_with_libplacebo(true);
        let mut chain = FilterChain::new(vec![PipelineFilter::Video(libplacebo_tonemap(
            PixelFormat::Yuv420p,
        ))]);

        chain.resolve(
            &ffmpeg_info_with_libplacebo(),
            &Some(HardwareAccel::Vaapi(vaapi.clone())),
            &VideoFilterOptions::default(),
            &hdr_vaapi_state(),
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let args: Vec<_> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect();
        assert_eq!(args.len(), 1, "{args:?}");
        assert!(
            args[0].starts_with("hwmap=derive_device=drm,format=drm_prime,libplacebo=tonemapping=")
                && args[0]
                    .ends_with(":format=rgba,scale_vulkan=format=nv12:out_range=limited,hwmap=derive_device=vaapi:reverse=1,format=vaapi"),
            "{args:?}"
        );

        assert!(chain.surfaces().contains(&FrameSurface::Vulkan));
        let init = vaapi.init_hw_device(chain.surfaces());
        assert_eq!(
            init,
            args![
                "-init_hw_device",
                "drm=dr:/dev/dri/renderD128",
                "-init_hw_device",
                "vaapi=va@dr",
                "-init_hw_device",
                "vulkan=vk@va",
                "-filter_hw_device",
                "vk"
            ]
        );
    }

    fn resolve_libplacebo_vaapi(filters: Vec<VideoFilter>, size: FrameSize) -> Vec<String> {
        let mut chain = FilterChain::new(filters.into_iter().map(PipelineFilter::Video).collect());
        chain.resolve(
            &ffmpeg_info_with_libplacebo(),
            &Some(HardwareAccel::Vaapi(vaapi_accel_with_libplacebo(true))),
            &VideoFilterOptions::default(),
            &FrameState {
                size,
                ..hdr_vaapi_state()
            },
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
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

    fn pad_to_1080p() -> VideoFilter {
        PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into()
    }

    #[test]
    fn resolve_folds_pad_into_libplacebo_on_vaapi() {
        let args = resolve_libplacebo_vaapi(
            vec![libplacebo_tonemap(PixelFormat::Yuv420p), pad_to_1080p()],
            FrameSize {
                width: 1920,
                height: 800,
            },
        );
        assert_eq!(args.len(), 1, "{args:?}");
        assert!(
            args[0].contains(
                "libplacebo=w=1920:h=1080:pos_x=0:pos_y=140:pos_w=1920:pos_h=800:fillcolor=black:tonemapping="
            ) && args[0].ends_with("format=vaapi,setsar=1"),
            "{args:?}"
        );
    }

    #[test]
    fn resolve_folds_pad_into_libplacebo_across_fps() {
        let fps: VideoFilter = crate::video_filter::FpsFilter {
            frame_rate: crate::frame_rate::FrameRate::parse_target("30"),
        }
        .into();
        let args = resolve_libplacebo_vaapi(
            vec![
                libplacebo_tonemap(PixelFormat::Yuv420p),
                fps,
                pad_to_1080p(),
            ],
            FrameSize {
                width: 1440,
                height: 1080,
            },
        );
        assert_eq!(args.len(), 2, "{args:?}");
        assert!(args[0].contains("pos_x=240:pos_y=0:"), "{args:?}");
        assert_eq!(args[1], "fps=30");
    }

    #[test]
    fn best_filter_falls_back_to_software_tonemap_without_vaapi_capability() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, false, false, false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::TonemapVaapi]);
        let state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::ToneMap(_)),
            "expected software ToneMap fallback, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_prefers_opencl_over_vaapi_when_available() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::Ihd, true, false, true);
        let ffmpeg_info = ffmpeg_info_with_filters(&[
            KnownVideoFilter::TonemapOpencl,
            KnownVideoFilter::TonemapVaapi,
        ]);
        let state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::TonemapOpencl(_)),
            "expected TonemapOpencl on iHD when both are available, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_uses_vaapi_tonemap_when_opencl_unavailable() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::Ihd, true, false, false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::TonemapVaapi]);
        let state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::TonemapVaapi(_)),
            "expected TonemapVaapi on iHD when opencl is unavailable, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_falls_back_to_software_when_no_hw_tonemap_filter() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, true, true, false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[]);
        let state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::ToneMap(_)),
            "expected software ToneMap when ffmpeg has no hw tonemap filters, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_falls_back_for_non_p010le_input() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, true, true, false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::TonemapVaapi]);
        let filter_options = VideoFilterOptions::default();

        let mut state = hdr_vaapi_state();
        state.pixel_format = PixelFormat::Nv12;

        let input: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::ToneMap(_)),
            "expected software ToneMap for non-P010le input, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn resolve_tonemap_vaapi_does_not_insert_hwmap() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, true, false, false);
        let accel = HardwareAccel::Vaapi(vaapi);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::TonemapVaapi]);
        let initial_state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let tonemap: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(tonemap)]);
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        let has_hwmap = video_filters
            .iter()
            .any(|f| matches!(f, VideoFilter::HwMap(_)));
        assert!(
            !has_hwmap,
            "tonemap_vaapi stays on VAAPI surface, no HwMap needed"
        );

        assert!(
            matches!(video_filters[0], VideoFilter::TonemapVaapi(_)),
            "first video filter should be TonemapVaapi, got {:?}",
            video_filters[0].as_arg()
        );
    }

    #[test]
    fn build_strips_hdr_side_data_only_after_tonemap() {
        let fps = || -> VideoFilter {
            crate::video_filter::FpsFilter {
                frame_rate: crate::frame_rate::FrameRate::parse_target("30"),
            }
            .into()
        };
        let tonemap: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Yuv420p,
        }
        .into();
        let hdr = FrameState {
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p10le,
            ..hdr_vaapi_state()
        };
        let sdr = sdr_state(FrameSurface::System, PixelFormat::Yuv420p);

        for (filters, state, expect_strip) in
            [(vec![tonemap, fps()], hdr, true), (vec![fps()], sdr, false)]
        {
            let mut chain =
                FilterChain::new(filters.into_iter().map(PipelineFilter::Video).collect());
            chain.resolve(
                &FfmpegInfo::default(),
                &None,
                &VideoFilterOptions::default(),
                &state,
                &EncoderTarget {
                    surface: FrameSurface::System,
                    pixel_format: Some(PixelFormat::Yuv420p),
                    also_accepts: Vec::new(),
                    limited_range: false,
                },
            );
            chain.build("0:a", "0:v", None, &[]);
            let filter_complex = &chain.as_arg()[1];
            assert_eq!(
                filter_complex.ends_with(&format!("{STRIP_HDR_SIDE_DATA}[v]")),
                expect_strip,
                "{filter_complex}"
            );
        }
    }

    #[test]
    fn resolve_and_build_produces_correct_filter_complex_for_vaapi_tonemap() {
        let vaapi = vaapi_accel_with_tonemap(VaapiDriver::RadeonSI, true, false, false);
        let accel = HardwareAccel::Vaapi(vaapi);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::TonemapVaapi]);
        let initial_state = hdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let tonemap: VideoFilter = ToneMapFilter {
            algorithm: Some(String::from("hable")),
            output_format: PixelFormat::Nv12,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(tonemap)]);
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.build("0:a", "0:v", None, &[]);

        let args = chain.as_arg();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-filter_complex");

        let filter_complex = &args[1];
        assert!(
            filter_complex.contains("tonemap_vaapi=format=nv12:t=bt709:m=bt709:p=bt709"),
            "filter_complex should contain tonemap_vaapi: {filter_complex}"
        );
        assert!(
            !filter_complex.contains("hwmap"),
            "filter_complex should not contain hwmap for vaapi tonemap: {filter_complex}"
        );
    }

    // -- pad best_filter tests --

    fn vaapi_accel_with_opencl(opencl: bool) -> Vaapi {
        vaapi_accel_with_vendor(
            "Intel iHD driver for Intel(R) Gen Graphics - 26.2.4 ()",
            opencl,
        )
    }

    fn vaapi_accel_with_vendor(vendor: &str, opencl: bool) -> Vaapi {
        Vaapi {
            device: String::from("/dev/dri/renderD128"),
            driver: None,
            capabilities: VaapiCapabilities {
                vendor: String::from(vendor),
                supported: HashSet::new(),
                vpp_pixel_formats: HashSet::from([libva_sys::VA_FOURCC_NV12]),
                can_hdr_to_sdr_tonemap: HashSet::new(),
                can_hdr_to_hdr_tonemap: HashSet::new(),
                can_overlay: false,
                rotation_flags: 0,
                rate_control: HashMap::new(),
                amd_encode_engine: None,
                pci_device_id: None,
            },
            opencl_capabilities: OpenCLCapabilities {
                va_api_sharing_device_count: if opencl { 1 } else { 0 },
            },
            vulkan_capabilities: None,
            prefer_low_power: true,
        }
    }

    fn sdr_vaapi_state() -> FrameState {
        FrameState {
            size: FrameSize {
                width: 1280,
                height: 720,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::Vaapi,
            pixel_format: PixelFormat::Nv12,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        }
    }

    #[test]
    fn best_filter_selects_pad_vaapi_when_available() {
        let vaapi = vaapi_accel_with_opencl(true);
        let ffmpeg_info =
            ffmpeg_info_with_filters(&[KnownVideoFilter::PadVaapi, KnownVideoFilter::PadOpencl]);
        let state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::PadVaapi(PadVaapi { .. })),
            "expected PadVaapi when both pad_vaapi and pad_opencl available, got {:?}",
            result.as_arg()
        );
    }

    #[rstest::rstest]
    #[case::opencl(true)]
    #[case::software(false)]
    fn best_filter_pads_in_software_on_mesa(#[case] opencl: bool) {
        let vaapi = vaapi_accel_with_vendor(
            "Mesa Gallium driver 26.0.3 for AMD Radeon Vega Mobile Gfx (radeonsi, raven, ACO)",
            opencl,
        );
        let ffmpeg_info =
            ffmpeg_info_with_filters(&[KnownVideoFilter::PadVaapi, KnownVideoFilter::PadOpencl]);
        let state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::Pad(_)),
            "expected software Pad on Mesa, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_selects_pad_opencl_when_pad_vaapi_unavailable() {
        let vaapi = vaapi_accel_with_opencl(true);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::PadOpencl]);
        let state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::PadOpencl(PadOpencl { .. })),
            "expected PadOpencl when pad_vaapi unavailable, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_falls_back_to_software_pad_without_hw_filters() {
        let vaapi = vaapi_accel_with_opencl(false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[]);
        let state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::Pad(_)),
            "expected software Pad fallback, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn best_filter_ignores_pad_opencl_without_opencl_capabilities() {
        let vaapi = vaapi_accel_with_opencl(false);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::PadOpencl]);
        let state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let input: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let result = vaapi.best_filter(&input, &ffmpeg_info, &state, &filter_options);
        assert!(
            matches!(result, VideoFilter::Pad(_)),
            "expected software Pad when no OpenCL capabilities, got {:?}",
            result.as_arg()
        );
    }

    #[test]
    fn resolve_inserts_hwmap_for_opencl_pad_on_vaapi() {
        let vaapi = vaapi_accel_with_opencl(true);
        let accel = HardwareAccel::Vaapi(vaapi);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::PadOpencl]);
        let initial_state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let pad: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(pad)]);
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        assert!(
            video_filters.len() >= 3,
            "expected at least 3 video filters (hwmap + pad + hwmap), got {}",
            video_filters.len()
        );

        assert!(
            matches!(
                video_filters[0],
                VideoFilter::HwMap(HwMapFilter {
                    from_surface: FrameSurface::Vaapi,
                    to_surface: FrameSurface::OpenCL,
                    reverse: false
                })
            ),
            "first filter should be HwMap from Vaapi to OpenCL"
        );

        assert!(
            matches!(video_filters[1], VideoFilter::PadOpencl(_)),
            "second filter should be PadOpencl"
        );

        assert!(
            matches!(
                video_filters[2],
                VideoFilter::HwMap(HwMapFilter {
                    from_surface: FrameSurface::OpenCL,
                    to_surface: FrameSurface::Vaapi,
                    reverse: true,
                })
            ),
            "third filter should be HwMap from OpenCL back to Vaapi"
        );
    }

    #[test]
    fn resolve_pad_vaapi_does_not_insert_hwmap() {
        let vaapi = vaapi_accel_with_opencl(true);
        let accel = HardwareAccel::Vaapi(vaapi);
        let ffmpeg_info =
            ffmpeg_info_with_filters(&[KnownVideoFilter::PadVaapi, KnownVideoFilter::PadOpencl]);
        let initial_state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let pad: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(pad)]);
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        let has_hwmap = video_filters
            .iter()
            .any(|f| matches!(f, VideoFilter::HwMap(_)));
        assert!(
            !has_hwmap,
            "pad_vaapi stays on VAAPI surface, no HwMap needed"
        );

        assert!(
            matches!(video_filters[0], VideoFilter::PadVaapi(_)),
            "first video filter should be PadVaapi, got {:?}",
            video_filters[0].as_arg()
        );
    }

    #[test]
    fn resolve_and_build_produces_correct_filter_complex_for_opencl_pad() {
        let vaapi = vaapi_accel_with_opencl(true);
        let accel = HardwareAccel::Vaapi(vaapi);
        let ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::PadOpencl]);
        let initial_state = sdr_vaapi_state();
        let filter_options = VideoFilterOptions::default();

        let pad: VideoFilter = PadFilter {
            size: Some(FrameSize {
                width: 1920,
                height: 1080,
            }),
            scaling_mode: ScalingMode::ScaleAndPad,
        }
        .into();

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(pad)]);
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );
        chain.build("0:a", "0:v", None, &[]);

        let args = chain.as_arg();
        assert_eq!(args.len(), 2);
        assert_eq!(args[0], "-filter_complex");

        let filter_complex = &args[1];
        assert!(
            filter_complex.contains("hwmap=derive_device=opencl"),
            "filter_complex should contain hwmap to opencl: {filter_complex}"
        );
        assert!(
            filter_complex.contains("pad_opencl=1920:1080:-1:-1:color=black"),
            "filter_complex should contain pad_opencl: {filter_complex}"
        );
        assert!(
            filter_complex.contains("hwmap=derive_device=vaapi"),
            "filter_complex should contain hwmap back to vaapi: {filter_complex}"
        );

        let expected_order = "hwmap=derive_device=opencl,pad_opencl=";
        assert!(
            filter_complex.contains(expected_order),
            "hwmap to opencl should appear immediately before pad_opencl: {filter_complex}"
        );
    }

    #[test]
    fn build_keeps_stream_specifier_when_only_filter_emits_no_arg() {
        // this scale filter emits no args
        let upload: VideoFilter = ScaleFilter {
            size: None,
            scaling_mode: ScalingMode::Stretch,
            input_is_anamorphic: false,
            flags: None,
        }
        .into();
        assert!(upload.as_arg().is_none());

        let mut chain = FilterChain::new(vec![PipelineFilter::Video(upload)]);
        chain.build("0:1", "0:0", None, &[]);

        assert_eq!(chain.video_label(), "0:0");
        let args = chain.as_arg();
        assert!(
            args.is_empty(),
            "no filter_complex should be emitted: {args:?}"
        );
    }

    #[test]
    fn resolve_converts_in_software_before_upload_when_vpp_unavailable() {
        // 10-bit source lands us at System/p010le, encoder wants Vaapi/nv12,
        // but the driver has no VPP so scale_vaapi=format=nv12 would fail.
        // The chain must convert in software before hwupload and not emit any VPP filter.
        let accel = vaapi_accel(); // vpp_pixel_formats is empty
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let initial_state = FrameState {
            size: FrameSize {
                width: 1280,
                height: 720,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::System,
            pixel_format: PixelFormat::P010,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        };

        let mut chain = FilterChain::new(Vec::new());

        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        assert_eq!(
            video_filters.len(),
            2,
            "expected exactly [format, hwupload]",
        );

        assert!(
            matches!(
                video_filters[0],
                VideoFilter::Format(FormatFilter {
                    format: PixelFormat::Nv12
                })
            ),
            "first filter should be a software format=nv12",
        );

        assert!(
            matches!(
                video_filters[1],
                VideoFilter::HwUpload(HwUploadFilter {
                    target_surface: FrameSurface::Vaapi,
                    source_format: PixelFormat::Nv12,
                })
            ),
            "second filter should be hwupload to Vaapi with NV12 source",
        );

        assert!(
            !video_filters
                .iter()
                .any(|f| matches!(f, VideoFilter::FormatVaapi(_) | VideoFilter::ScaleVaapi(_))),
            "must not emit any VPP filter when vpp_pixel_formats is empty",
        );
    }

    #[test]
    fn resolve_uploads_without_format_change_when_encoder_format_matches() {
        // sw already at NV12 — upload should be a single hwupload
        // with no format= prefix and no VPP filter inserted.
        let accel = vaapi_accel();
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let initial_state = FrameState {
            size: FrameSize {
                width: 1280,
                height: 720,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Nv12,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        };

        let mut chain = FilterChain::new(Vec::new());
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        assert_eq!(video_filters.len(), 1, "expected exactly [hwupload]");
        assert!(matches!(
            video_filters[0],
            VideoFilter::HwUpload(HwUploadFilter {
                target_surface: FrameSurface::Vaapi,
                source_format: PixelFormat::Nv12,
            })
        ),);
    }

    #[test]
    fn resolve_falls_back_to_nv12_when_yuv420p_not_accepted_for_upload() {
        // System/Yuv420p with no encoder hint and an accel that doesn't
        // accept Yuv420p directly on upload (free-driver VAAPI). Previously the
        // ladder gave up and returned false. Should now pick the canonical 8-bit
        // surface format (NV12) and succeed.
        let accel = vaapi_accel();
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let initial_state = FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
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

        let mut chain = FilterChain::new(Vec::new());
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: None,
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        assert_eq!(video_filters.len(), 2, "expected [format=nv12, hwupload]",);

        assert!(
            matches!(
                video_filters[0],
                VideoFilter::Format(FormatFilter {
                    format: PixelFormat::Nv12
                })
            ),
            "first filter should be software format=nv12",
        );

        assert!(
            matches!(
                video_filters[1],
                VideoFilter::HwUpload(HwUploadFilter {
                    target_surface: FrameSurface::Vaapi,
                    source_format: PixelFormat::Nv12,
                })
            ),
            "second filter should be hwupload to Vaapi with NV12 source",
        );
    }

    #[test]
    fn resolve_preserves_bit_depth_when_10bit_input_has_no_encoder_hint() {
        // System/Yuv420p10le with no encoder hint. Previously this fell
        // into the eager 10 -> 8 branch and converted to NV12, throwing away two
        // bits per channel. Should now convert to P010le instead - the canonical
        // 10-bit surface format, which is accepted on upload.
        let accel = vaapi_accel();
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let initial_state = FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p10le,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        };

        let mut chain = FilterChain::new(Vec::new());
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: None,
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        assert_eq!(video_filters.len(), 2, "expected [format=p010le, hwupload]",);

        assert!(
            matches!(
                video_filters[0],
                VideoFilter::Format(FormatFilter {
                    format: PixelFormat::P010
                })
            ),
            "first filter should be software format=p010le (no bit-depth loss)",
        );

        assert!(
            matches!(
                video_filters[1],
                VideoFilter::HwUpload(HwUploadFilter {
                    target_surface: FrameSurface::Vaapi,
                    source_format: PixelFormat::P010,
                })
            ),
            "second filter should be hwupload to Vaapi with P010le source",
        );
    }

    #[test]
    fn resolve_uses_encoder_format_when_present_over_bit_depth_canonical() {
        // 10-bit input but encoder explicitly wants 8-bit NV12: the encoder
        // hint must take precedence over the bit-depth-preserving fallback,
        // because the encoder is what actually defines what's downstream.
        let accel = vaapi_accel();
        let ffmpeg_info = FfmpegInfo::default();
        let filter_options = VideoFilterOptions::default();

        let initial_state = FrameState {
            size: FrameSize {
                width: 1920,
                height: 1080,
            },
            is_anamorphic: false,
            is_interlaced: false,
            sample_aspect_ratio: None,
            display_aspect_ratio: None,
            surface: FrameSurface::System,
            pixel_format: PixelFormat::Yuv420p10le,
            color: FrameColor::default(),
            hdr_format: HdrFormat::None,
            rotation: None,
            decoder_frames: false,
            sar_written: false,
        };

        let mut chain = FilterChain::new(Vec::new());
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &filter_options,
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Vaapi,
                pixel_format: Some(PixelFormat::Nv12),
                also_accepts: Vec::new(),
                limited_range: false,
            },
        );

        let video_filters: Vec<&VideoFilter> = chain
            .filters
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(vf) => Some(vf),
                _ => None,
            })
            .collect();

        assert!(
            matches!(
                video_filters[0],
                VideoFilter::Format(FormatFilter {
                    format: PixelFormat::Nv12
                })
            ),
            "encoder format hint (NV12) should win over bit-depth canonical (P010le)",
        );
    }

    fn resolve_rgba_upload_to_cuda(encoder_pixel_format: PixelFormat) -> Vec<String> {
        resolve_upload_to_cuda(Vec::new(), PixelFormat::Rgba, encoder_pixel_format)
    }

    fn resolve_upload_to_cuda(
        filters: Vec<PipelineFilter>,
        pixel_format: PixelFormat,
        encoder_pixel_format: PixelFormat,
    ) -> Vec<String> {
        use crate::accel::cuda::Cuda;
        use crate::capabilities::nvidia::NvidiaCapabilities;

        let accel = HardwareAccel::Cuda(Cuda::new(
            NvidiaCapabilities {
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                device_uuid: None,
                encode_probe_error: None,
            },
            None,
        ));

        let initial_state = sdr_state(FrameSurface::System, pixel_format);
        let mut chain = FilterChain::new(filters);
        chain.evaluate(&initial_state, &FfmpegInfo::default());
        chain.resolve(
            &FfmpegInfo::default(),
            &Some(accel),
            &VideoFilterOptions::default(),
            &initial_state,
            &EncoderTarget {
                surface: FrameSurface::Cuda,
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
    fn resolve_drops_alpha_before_cuda_upload_for_opaque_target() {
        assert_eq!(
            resolve_rgba_upload_to_cuda(PixelFormat::Nv12),
            vec!["format=nv12", "hwupload=derive_device=cuda"]
        );
    }

    #[test]
    fn resolve_keeps_alpha_for_cuda_upload_to_alpha_target() {
        assert_eq!(
            resolve_rgba_upload_to_cuda(PixelFormat::Yuva420p),
            vec!["format=yuva420p", "hwupload=derive_device=cuda"]
        );
    }

    fn resolve_cuda_overlay(
        encoder_surface: FrameSurface,
        encoder_pixel_format: PixelFormat,
        encoder_also_accepts: &[PixelFormat],
    ) -> Vec<String> {
        use crate::accel::cuda::Cuda;
        use crate::capabilities::nvidia::NvidiaCapabilities;

        let accel = HardwareAccel::Cuda(Cuda::new(
            NvidiaCapabilities {
                supported_decoders: HashMap::new(),
                supported_encoders: HashMap::new(),
                device_uuid: None,
                encode_probe_error: None,
            },
            None,
        ));
        let mut ffmpeg_info = ffmpeg_info_with_filters(&[KnownVideoFilter::OverlayCuda]);
        ffmpeg_info.capabilities = crate::ffmpeg_info::FfmpegCapabilities::all();
        let initial_state = sdr_state(FrameSurface::Cuda, PixelFormat::Nv12);
        let mut chain = FilterChain::new(vec![PipelineFilter::Overlay(OverlayFilter {
            kind: SoftwareOverlay::default().into(),
            secondary: Vec::new(),
            secondary_initial_state: sdr_state(FrameSurface::System, PixelFormat::Rgba),
            secondary_source: OverlaySource::Graphics(0),
            location: None,
        })]);
        chain.resolve(
            &ffmpeg_info,
            &Some(accel),
            &VideoFilterOptions::default(),
            &initial_state,
            &EncoderTarget {
                surface: encoder_surface,
                pixel_format: Some(encoder_pixel_format),
                also_accepts: encoder_also_accepts.to_vec(),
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
    fn resolve_downloads_cuda_overlay_output_for_software_encoder() {
        assert_eq!(
            resolve_cuda_overlay(FrameSurface::System, PixelFormat::Yuv420p, &[]),
            vec!["scale_cuda=format=yuv420p", "hwdownload,format=yuv420p"]
        );
    }

    #[test]
    fn resolve_passes_cuda_overlay_output_to_accepting_encoder() {
        assert_eq!(
            resolve_cuda_overlay(
                FrameSurface::Cuda,
                PixelFormat::Nv12,
                &[PixelFormat::Yuv420p]
            ),
            vec!["scale_cuda=format=yuv420p"]
        );
    }

    #[test]
    fn resolve_converts_cuda_overlay_output_for_nv12_encoder() {
        assert_eq!(
            resolve_cuda_overlay(FrameSurface::Cuda, PixelFormat::Nv12, &[]),
            vec!["scale_cuda=format=yuv420p", "scale_cuda=format=nv12"]
        );
    }

    #[test]
    fn resolve_converts_after_opacity_before_cuda_upload() {
        let opacity = PipelineFilter::Video(
            crate::video_filter::ColorChannelMixerFilter { alpha: 0.5 }.into(),
        );
        assert_eq!(
            resolve_upload_to_cuda(vec![opacity], PixelFormat::Yuva420p, PixelFormat::Yuva420p),
            vec![
                "colorchannelmixer=aa=0.5",
                "format=yuva420p",
                "hwupload=derive_device=cuda"
            ]
        );
    }

    #[test]
    fn pin_limited_range_before_main_upload_pins_once_before_hwupload() {
        let mut resolved = vec![
            PipelineFilter::Video(
                FormatFilter {
                    format: PixelFormat::Nv12,
                }
                .into(),
            ),
            PipelineFilter::Video(
                HwUploadFilter {
                    target_surface: FrameSurface::Qsv,
                    source_format: PixelFormat::Nv12,
                }
                .into(),
            ),
        ];

        FilterChain::pin_limited_range_before_main_upload(&mut resolved);
        FilterChain::pin_limited_range_before_main_upload(&mut resolved);

        let args: Vec<_> = resolved
            .iter()
            .filter_map(|f| match f {
                PipelineFilter::Video(v) => v.as_arg(),
                _ => None,
            })
            .collect();
        assert_eq!(
            args,
            vec!["format=nv12", "format=color_ranges=tv", "hwupload"]
        );
    }
}
