use clap::{Parser, Subcommand};
use ffpipeline::capabilities::amf::{AmfCapabilities, AmfDeviceTarget};
use ffpipeline::capabilities::nvidia::NvidiaCapabilities;
use ffpipeline::capabilities::nvidia::NvidiaProbeShutdown;
use ffpipeline::capabilities::opencl::OpenCLCapabilities;
use ffpipeline::capabilities::qsv::QsvCapabilities;
use ffpipeline::capabilities::rkmpp::RkmppCapabilities;
use ffpipeline::capabilities::vaapi::{RateControlMode, VaapiCapabilities};
use ffpipeline::capabilities::videotoolbox::VideoToolboxCapabilities;
use ffpipeline::capabilities::vulkan::{
    VulkanCapabilities, VulkanDevice, format_uuid, list_devices,
};
use ffpipeline::pipeline::{PixelFormat, VideoFormat};

#[derive(Parser)]
#[command(name = "probe-capabilities")]
#[command(about = "Probe and display hardware acceleration capabilities")]
struct Cli {
    #[command(subcommand)]
    accel: Accel,
}

#[derive(Subcommand)]
enum Accel {
    Amf {
        /// DXGI adapter index (Windows only); default is the discrete AMD adapter
        #[arg(long)]
        adapter: Option<u32>,
    },
    Cuda,
    Qsv,
    Rkmpp,
    Vaapi {
        #[arg(long, default_value = "/dev/dri/renderD128")]
        device: String,
        #[arg(long)]
        driver: Option<String>,
    },
    VideoToolbox,
    Vulkan {
        /// Index or part of the device name, like `vulkan_device`; default is the best GPU
        #[arg(long)]
        device: Option<String>,
    },
    Opencl,
}

const ALL_FORMATS: &[VideoFormat] = &[
    VideoFormat::Av1,
    VideoFormat::H264,
    VideoFormat::Hevc,
    VideoFormat::Mpeg2Video,
    VideoFormat::Vc1,
    VideoFormat::Vp8,
    VideoFormat::Vp9,
];

const VPP_FORMATS: &[PixelFormat] = &[
    PixelFormat::Nv12,
    PixelFormat::P010,
    PixelFormat::Yuv420p,
    PixelFormat::Yuv420p10le,
    PixelFormat::Bgra,
];

fn yn(supported: bool) -> &'static str {
    if supported { "yes" } else { "-" }
}

fn format_name(f: &VideoFormat) -> &'static str {
    match f {
        VideoFormat::Av1 => "AV1",
        VideoFormat::H264 => "H.264",
        VideoFormat::Hevc => "HEVC",
        VideoFormat::Mpeg2Video => "MPEG-2",
        VideoFormat::Vc1 => "VC-1",
        VideoFormat::Vp8 => "VP8",
        VideoFormat::Vp9 => "VP9",
    }
}

fn pixel_format_name(f: &PixelFormat) -> &'static str {
    match f {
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
        PixelFormat::Bgra => "bgra",
        PixelFormat::Rgba => "rgba",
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
        PixelFormat::Unknown => "unknown",
    }
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    let _probe_shutdown = NvidiaProbeShutdown::for_process();
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("debug")).init();
    let result = match cli.accel {
        Accel::Amf { adapter } => print_amf(adapter),
        Accel::Cuda => print_cuda(),
        Accel::Qsv => print_qsv(),
        Accel::Rkmpp => print_rkmpp(),
        Accel::Vaapi { device, driver } => print_vaapi(&device, driver.as_deref()),
        Accel::VideoToolbox => print_videotoolbox(),
        Accel::Vulkan { device } => print_vulkan(device.as_deref()),
        Accel::Opencl => print_opencl(),
    };
    if let Err(e) = result {
        eprintln!("error: {e}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

fn print_amf(adapter: Option<u32>) -> Result<(), String> {
    let target = adapter.map_or(AmfDeviceTarget::Auto, AmfDeviceTarget::Adapter);
    let caps = AmfCapabilities::probe_with(target).map_err(|e| e.to_string())?;
    println!("=== AMF (AMD) Capabilities ===");
    match caps.adapter() {
        Some(adapter) => println!(
            "  Adapter: {} ({:04x}:{:04x} {})",
            adapter.index, adapter.vendor_id, adapter.device_id, adapter.description
        ),
        None => println!("  Adapter: (runtime default)"),
    }
    match caps.runtime_version() {
        Some((major, minor, release, build)) => {
            println!("  Runtime: {major}.{minor}.{release}.{build}");
        }
        None => println!("  Runtime: unknown"),
    }
    println!(
        "  Device:  {}",
        caps.device().map_or("(none)", |d| d.name())
    );
    println!();

    print_decode_table(ALL_FORMATS, |f, bd| caps.can_decode(f, bd));

    println!();
    println!("Encoders:");
    println!(
        "  {:<12} {:<8} {:<8} {:<8} {:<12} {:<8}",
        "Codec", "8-bit", "10-bit", "B-Frames", "Max Profile", "Max Level"
    );
    println!(
        "  {:<12} {:<8} {:<8} {:<8} {:<12} {:<8}",
        "-----", "-----", "------", "--------", "-----------", "---------"
    );
    for f in ALL_FORMATS {
        if let Some(encoder) = caps.encoder(f) {
            println!(
                "  {:<12} {:<8} {:<8} {:<8} {:<12} {:<8}",
                format_name(f),
                yn(caps.can_encode(f, 8)),
                yn(caps.can_encode(f, 10)),
                yn(encoder.b_frames),
                encoder
                    .max_profile
                    .map_or_else(|| String::from("?"), |p| p.to_string()),
                encoder
                    .max_level
                    .map_or_else(|| String::from("?"), |l| l.to_string()),
            );
        }
    }

    println!();
    print_vpp_table(|pf| caps.vpp_supports_format(pf));

    println!();
    println!("AMFVideoConverter (vpp_amf) Surface Formats:");
    let input = caps.vpp_input_formats();
    let output = caps.vpp_output_formats();
    println!(
        "  Input:  {}",
        if input.is_empty() {
            String::from("(none)")
        } else {
            input.join(" ")
        }
    );
    println!(
        "  Output: {}",
        if output.is_empty() {
            String::from("(none)")
        } else {
            output.join(" ")
        }
    );

    Ok(())
}

fn print_cuda() -> Result<(), String> {
    let caps = NvidiaCapabilities::probe().map_err(|e| e.to_string())?;
    println!("=== CUDA (NVIDIA) Capabilities ===");
    println!();

    print_decode_table(ALL_FORMATS, |f, bd| caps.can_decode(f, bd));

    println!();
    println!("Encoders:");
    if let Some(err) = caps.encode_probe_error() {
        println!("  unavailable: {err}");
    } else {
        println!(
            "  {:<12} {:<8} {:<8} {:<8} {:<8}",
            "Codec", "8-bit", "10-bit", "B-Ref", "Max-B"
        );
        println!(
            "  {:<12} {:<8} {:<8} {:<8} {:<8}",
            "-----", "-----", "------", "-----", "-----"
        );
        for f in ALL_FORMATS {
            let enc8 = caps.can_encode(f, 8);
            let enc10 = caps.can_encode(f, 10);
            if enc8 || enc10 {
                println!(
                    "  {:<12} {:<8} {:<8} {:<8} {:<8}",
                    format_name(f),
                    yn(enc8),
                    yn(enc10),
                    yn(caps.b_frame_ref_mode(f)),
                    caps.max_b_frames(f),
                );
            }
        }
    }

    println!();
    print_vpp_table(|pf| caps.vpp_supports_format(pf));

    println!();
    print_cuda_vulkan_tonemap(&caps);

    Ok(())
}

/// HDR on CUDA decodes through Vulkan so libplacebo can tone map, so the answer
/// depends on what the Vulkan device backing this CUDA device can decode.
fn print_cuda_vulkan_tonemap(caps: &NvidiaCapabilities) {
    println!("Vulkan Tone Mapping (HDR):");

    let device_uuid = caps.device_uuid();
    println!(
        "  CUDA device:   {}",
        device_uuid.map_or_else(|| String::from("(uuid unavailable)"), format_uuid)
    );
    let vulkan = match VulkanCapabilities::probe_for_nvidia(device_uuid) {
        Ok(vulkan) => vulkan,
        Err(e) => {
            println!("  Vulkan:        unavailable ({e})");
            println!("  HDR falls back to NVDEC decode with software tone mapping.");
            return;
        }
    };

    println!();
    println!("  {:<12} {:<8} {:<8}", "Codec", "8-bit", "10-bit");
    println!("  {:<12} {:<8} {:<8}", "-----", "-----", "------");

    let mut any = false;
    for f in ALL_FORMATS {
        // the pipeline only reaches the Vulkan branch for codecs NVDEC also handles
        let hdr8 = caps.can_decode(f, &PixelFormat::Yuv420p)
            && vulkan.can_decode(f, &PixelFormat::Yuv420p);
        let hdr10 = caps.can_decode(f, &PixelFormat::Yuv420p10le)
            && vulkan.can_decode(f, &PixelFormat::Yuv420p10le);
        if hdr8 || hdr10 {
            println!("  {:<12} {:<8} {:<8}", format_name(f), yn(hdr8), yn(hdr10));
            any = true;
        }
    }
    if !any {
        println!("  (no codec can decode on both NVDEC and Vulkan)");
    }

    println!();
    println!("  10-bit is the column that matters; HDR sources are 10-bit.");
    println!("  Also requires ffmpeg with the vulkan hwaccel and the libplacebo filter.");
}

fn print_vaapi_vulkan(device: &str, caps: &VaapiCapabilities) {
    println!("Vulkan (libplacebo):");
    println!(
        "  VA PCI device id:  {}",
        caps.pci_device_id()
            .map_or_else(|| String::from("(unavailable)"), |id| format!("0x{id:04x}"))
    );
    match VulkanCapabilities::probe_for_vaapi(device, caps) {
        Ok(vulkan) => {
            println!("  Device index:      {}", vulkan.device_index());
            println!("  DRM_PRIME import:  {}", yn(vulkan.can_import_drm_prime()));
        }
        Err(e) => println!("  unavailable ({e})"),
    }
}

fn print_qsv() -> Result<(), String> {
    let caps = QsvCapabilities::probe().map_err(|e| e.to_string())?;
    println!("=== QSV (Intel VPL) Capabilities ===");
    println!();

    print_decode_table(ALL_FORMATS, |f, bd| caps.can_decode(f, bd));
    println!();
    print_encode_table(ALL_FORMATS, |f, bd| caps.can_encode(f, bd));

    println!();
    match caps.runtime_api() {
        Some((major, minor)) => println!("Runtime API: {major}.{minor}"),
        None => println!("Runtime API: unknown"),
    }
    let filters = caps.vpp_filters();
    if filters.is_empty() {
        println!("VPP Filters: (none reported; legacy Media SDK runtimes cannot list them)");
    } else {
        println!("VPP Filters: {}", filters.join(" "));
    }
    println!("Can Tonemap: {}", caps.can_tonemap());
    let qsv_formats = [PixelFormat::Nv12, PixelFormat::P010, PixelFormat::Bgra];
    for pf in qsv_formats {
        println!(
            "Upload {}: {}",
            pixel_format_name(&pf),
            yn(caps.can_upload(&pf))
        );
    }
    for input in qsv_formats {
        for output in qsv_formats {
            println!(
                "Convert {} -> {}: {}",
                pixel_format_name(&input),
                pixel_format_name(&output),
                yn(caps.can_convert(&input, &output))
            );
        }
    }
    for pf in qsv_formats {
        println!(
            "Rotation {}: {}",
            pixel_format_name(&pf),
            yn(caps.can_rotate(&pf))
        );
    }
    for input in [PixelFormat::Nv12, PixelFormat::P010] {
        for output in [PixelFormat::Nv12, PixelFormat::P010] {
            println!(
                "Pad {} -> {}: {}",
                pixel_format_name(&input),
                pixel_format_name(&output),
                yn(caps.can_pad(&input, &output))
            );
        }
    }

    Ok(())
}

fn print_rkmpp() -> Result<(), String> {
    let caps = RkmppCapabilities::probe().map_err(|e| e.to_string())?;
    println!("=== RKMPP (Rockchip MPP) Capabilities ===");
    println!();

    print_decode_table(ALL_FORMATS, |f, bd| caps.can_decode(f, bd));
    println!();
    print_encode_table(ALL_FORMATS, |f, bd| caps.can_encode(f, bd));

    Ok(())
}

fn print_vaapi(device: &str, driver: Option<&str>) -> Result<(), String> {
    let caps = VaapiCapabilities::probe(device, driver).map_err(|e| e.to_string())?;
    println!("=== VAAPI Capabilities ===");
    println!("  Vendor:  {}", caps.vendor());
    println!("  Device:  {device}");
    println!("  Driver:  {}", driver.unwrap_or("(auto-detected)"));
    if let Some(engine) = caps.amd_encode_engine() {
        println!("  AMD encode engine: {engine:?}");
    }
    println!();

    print_decode_table(ALL_FORMATS, |f, pf| {
        let (codec, profile) = default_profile(f, pf.bit_depth());
        caps.can_decode(codec, profile, pf)
    });

    println!();
    println!("Encoders:");
    println!(
        "  {:<12} {:<8} {:<8} {:<8}",
        "Codec", "8-bit", "10-bit", "LP"
    );
    println!(
        "  {:<12} {:<8} {:<8} {:<8}",
        "-----", "-----", "------", "-----"
    );
    for f in ALL_FORMATS {
        let enc8 = caps.can_encode(f, 8);
        let enc10 = caps.can_encode(f, 10);
        let lp8 = caps.can_encode_low_power(f, 8);
        let lp10 = caps.can_encode_low_power(f, 10);
        if enc8 || enc10 || lp8 || lp10 {
            let lp_str = match (lp8, lp10) {
                (true, true) => "8+10",
                (true, false) => "8",
                (false, true) => "10",
                (false, false) => "-",
            };
            println!(
                "  {:<12} {:<8} {:<8} {:<8}",
                format_name(f),
                yn(enc8),
                yn(enc10),
                lp_str,
            );
        }
    }

    println!();
    print_vpp_table(|pf| caps.vpp_supports_format(pf));

    println!();
    println!("HDR Tone Mapping:");
    for pf in &[PixelFormat::Nv12, PixelFormat::P010] {
        let hdr_sdr = caps.can_hdr_to_sdr_tonemap(pf);
        let hdr_hdr = caps.can_hdr_to_hdr_tonemap(pf);
        if hdr_sdr || hdr_hdr {
            println!(
                "  {:<14} HDR->SDR: {:<5} HDR->HDR: {:<5}",
                pixel_format_name(pf),
                yn(hdr_sdr),
                yn(hdr_hdr),
            );
        }
    }

    println!();
    print_vaapi_vulkan(device, &caps);

    println!();
    println!("Overlay: {}", yn(caps.can_overlay()));
    println!("Pad: {}", yn(caps.can_pad()));
    for dir in [
        ffpipeline::video_filter::TransposeDir::Clock,
        ffpipeline::video_filter::TransposeDir::CClock,
        ffpipeline::video_filter::TransposeDir::Reversal,
    ] {
        println!("Rotation {dir:?}: {}", yn(caps.can_rotate(dir)));
    }

    println!();
    println!("Encode entrypoints (vaapi_low_power auto / never):");
    println!(
        "  {:<12} {:<6} {:<16} {:<16} {:<18} {:<18}",
        "Codec", "Bits", "EncSlice RC", "EncSliceLP RC", "auto", "never"
    );
    println!(
        "  {:<12} {:<6} {:<16} {:<16} {:<18} {:<18}",
        "-----", "----", "-----------", "-------------", "----", "-----"
    );
    for f in ALL_FORMATS {
        for bd in [8u8, 10] {
            if !caps.can_encode(f, bd) && !caps.can_encode_low_power(f, bd) {
                continue;
            }
            let rc = |low_power| {
                caps.encode_rate_control_modes(f, bd, low_power)
                    .map_or_else(|| String::from("-"), |modes| modes.join(","))
            };
            let selected =
                |prefer_low_power| match caps.encode_entrypoint_for(f, bd, prefer_low_power) {
                    Some(e) => format!(
                        "{}{}",
                        if e.low_power {
                            "EncSliceLP"
                        } else {
                            "EncSlice"
                        },
                        if e.rate_control == Some(RateControlMode::Cqp) {
                            " CQP"
                        } else {
                            ""
                        }
                    ),
                    None => String::from("-"),
                };
            println!(
                "  {:<12} {:<6} {:<16} {:<16} {:<18} {:<18}",
                format_name(f),
                bd,
                rc(false),
                rc(true),
                selected(true),
                selected(false),
            );
        }
    }

    Ok(())
}

fn print_videotoolbox() -> Result<(), String> {
    let caps = VideoToolboxCapabilities::probe().map_err(|e| e.to_string())?;
    println!("=== VideoToolbox Capabilities ===");
    println!();

    print_decode_table(ALL_FORMATS, |f, bd| caps.can_decode(f, bd));
    println!();
    print_interlaced_decode_table(
        ALL_FORMATS,
        |f, bd| caps.can_decode(f, bd),
        |f, bd| caps.can_decode_interlaced(f, bd),
    );
    println!();
    print_encode_table(ALL_FORMATS, |f, bd| caps.can_encode(f, bd));

    Ok(())
}

fn print_vulkan(device: Option<&str>) -> Result<(), String> {
    println!("=== Vulkan Devices ===");
    println!();
    for d in list_devices().map_err(|e| e.to_string())? {
        let default = if d.is_default { " (default)" } else { "" };
        println!("  {}: {} [{}]{default}", d.index, d.name, d.device_type);
    }
    println!();

    let device = device.map(VulkanDevice::from);
    let caps = VulkanCapabilities::probe_device(device.as_ref()).map_err(|e| e.to_string())?;
    println!(
        "=== Vulkan Video Capabilities (device {}) ===",
        caps.device_index()
    );
    println!();

    print_decode_table(ALL_FORMATS, |f, bd| caps.can_decode(f, bd));
    println!();
    print_encode_table(ALL_FORMATS, |f, bd| caps.can_encode(f, bd));

    Ok(())
}

fn print_opencl() -> Result<(), String> {
    let caps = OpenCLCapabilities::probe().map_err(|e| e.to_string())?;
    println!("=== OpenCL Video Capabilities ===");
    println!();

    println!("can_tonemap = {}", caps.can_tonemap());
    println!();
    println!("can_pad = {}", caps.can_pad());

    Ok(())
}

fn print_decode_table(
    formats: &[VideoFormat],
    can_decode: impl Fn(&VideoFormat, &PixelFormat) -> bool,
) {
    println!("Decoders:");
    println!("  {:<12} {:<8} {:<8}", "Codec", "8-bit", "10-bit");
    println!("  {:<12} {:<8} {:<8}", "-----", "-----", "------");
    for f in formats {
        let dec8 = can_decode(f, &PixelFormat::Yuv420p);
        let dec10 = can_decode(f, &PixelFormat::Yuv420p10le);
        if dec8 || dec10 {
            println!("  {:<12} {:<8} {:<8}", format_name(f), yn(dec8), yn(dec10),);
        }
    }
}

/// keep unsupported rows, so missing interlaced decode shows as "-"
fn print_interlaced_decode_table(
    formats: &[VideoFormat],
    can_decode: impl Fn(&VideoFormat, &PixelFormat) -> bool,
    can_decode_interlaced: impl Fn(&VideoFormat, &PixelFormat) -> bool,
) {
    println!("Interlaced Decoders:");
    println!("  {:<12} {:<8} {:<8}", "Codec", "8-bit", "10-bit");
    println!("  {:<12} {:<8} {:<8}", "-----", "-----", "------");
    for f in formats {
        if f.has_interlaced_coding()
            && (can_decode(f, &PixelFormat::Yuv420p) || can_decode(f, &PixelFormat::Yuv420p10le))
        {
            println!(
                "  {:<12} {:<8} {:<8}",
                format_name(f),
                yn(can_decode_interlaced(f, &PixelFormat::Yuv420p)),
                yn(can_decode_interlaced(f, &PixelFormat::Yuv420p10le)),
            );
        }
    }
}

fn print_encode_table(formats: &[VideoFormat], can_encode: impl Fn(&VideoFormat, u8) -> bool) {
    println!("Encoders:");
    println!("  {:<12} {:<8} {:<8}", "Codec", "8-bit", "10-bit");
    println!("  {:<12} {:<8} {:<8}", "-----", "-----", "------");
    for f in formats {
        let enc8 = can_encode(f, 8);
        let enc10 = can_encode(f, 10);
        if enc8 || enc10 {
            println!("  {:<12} {:<8} {:<8}", format_name(f), yn(enc8), yn(enc10),);
        }
    }
}

fn print_vpp_table(supports: impl Fn(&PixelFormat) -> bool) {
    println!("VPP Pixel Formats:");
    let mut any = false;
    for pf in VPP_FORMATS {
        if supports(pf) {
            println!("  {}", pixel_format_name(pf));
            any = true;
        }
    }
    if !any {
        println!("  (none detected)");
    }
}

fn default_profile(format: &VideoFormat, bit_depth: u8) -> (&'static str, &'static str) {
    match (format, bit_depth) {
        (VideoFormat::H264, 10) => ("h264", "high 10"),
        (VideoFormat::H264, _) => ("h264", "main"),
        (VideoFormat::Hevc, 10) => ("hevc", "main 10"),
        (VideoFormat::Hevc, _) => ("hevc", "main"),
        (VideoFormat::Mpeg2Video, _) => ("mpeg2video", "main"),
        (VideoFormat::Vc1, _) => ("vc1", "main"),
        (VideoFormat::Vp8, _) => ("vp8", "0"),
        (VideoFormat::Vp9, 10) => ("vp9", "profile 2"),
        (VideoFormat::Vp9, _) => ("vp9", "profile 0"),
        (VideoFormat::Av1, _) => ("av1", "main"),
    }
}
