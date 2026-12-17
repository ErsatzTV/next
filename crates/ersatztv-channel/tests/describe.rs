use std::path::{Path, PathBuf};
use std::process::Command;

use ersatztv_channel::describe::Describe;
use ersatztv_channel::runtime_capability::{AccelStatus, FfmpegProfile, RuntimeCapability};
#[cfg(unix)]
use ffpipeline::ffmpeg_info::{FfmpegCapabilities, FfmpegInfo};
use serde_json::json;

#[test]
fn prints_describe_document() {
    let output = Command::new(env!("CARGO_BIN_EXE_ersatztv-channel"))
        .arg("describe")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let printed: Describe = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(printed, Describe::new());
}

#[test]
fn committed_schema_is_current() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/describe.json");
    let committed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let generated = serde_json::to_value(schemars::schema_for!(Describe)).unwrap();
    assert_eq!(
        committed, generated,
        "regenerate: cargo run --bin gen-describe-schema > schema/describe.json"
    );
}

/// A partial config: the probe fills in everything it doesn't read.
fn probe(ffmpeg: &Path, accel: &str) -> RuntimeCapability {
    let dir = tempfile::tempdir().unwrap();
    let config = json!({
        "version": ersatztv_channel::config::SCHEMA.uri(),
        "ffmpeg": { "ffmpeg_path": ffmpeg },
        "normalization": { "video": { "accel": accel } },
    });
    let path = dir.path().join("channel.json");
    std::fs::write(&path, config.to_string()).unwrap();

    let runtime = run_probe(&[path.as_os_str()]);
    let configured = runtime.accels.iter().filter(|a| a.configured).count();
    let on_platform = runtime.accels.iter().any(|a| a.accel == accel);
    assert_eq!(configured, usize::from(on_platform), "{:?}", runtime.accels);
    runtime
}

fn run_probe(args: &[&std::ffi::OsStr]) -> RuntimeCapability {
    let output = Command::new(env!("CARGO_BIN_EXE_ersatztv-channel"))
        .args(["describe", "--probe"])
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let mut printed: Describe = serde_json::from_slice(&output.stdout).unwrap();
    let runtime = printed
        .runtime_capability
        .take()
        .expect("runtime_capability");
    assert_eq!(
        printed,
        Describe::new(),
        "--probe only adds runtime_capability"
    );
    runtime
}

/// an ffmpeg with no hwaccels, so no driver is probed
#[cfg(unix)]
fn fake_ffmpeg(dir: &Path, version: &str) -> PathBuf {
    fake_ffmpeg_with_capabilities(dir, version, None)
}

#[cfg(unix)]
fn fake_ffmpeg_with_capabilities(
    dir: &Path,
    version: &str,
    capabilities_json: Option<&str>,
) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let caps_branch = match capabilities_json {
        Some(json) => format!("'-hide_banner -etv_capabilities') echo '{json}'; exit 0 ;;"),
        None => String::from("'-hide_banner -etv_capabilities') exit 1 ;;"),
    };
    let ffmpeg = dir.join("ffmpeg");
    std::fs::write(
        &ffmpeg,
        format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
               '-version '*) echo 'ffmpeg version {version} Copyright'; exit 0 ;;\n\
               {caps_branch}\n\
             esac\n\
             exit 0\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&ffmpeg, std::fs::Permissions::from_mode(0o755)).unwrap();
    ffmpeg
}

#[cfg(unix)]
#[test]
fn probe_without_ffmpeg_hwaccels() {
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg(dir.path(), "n0.0-test");
    let pin = FfmpegInfo::pinned();

    let runtime = probe(&ffmpeg, "vaapi");
    assert_eq!(runtime.ffmpeg.path, ffmpeg.display().to_string());
    assert_eq!(runtime.ffmpeg.version.as_deref(), Some("n0.0-test"));
    assert_eq!(runtime.ffmpeg.profile, FfmpegProfile::Conservative);
    assert_eq!(runtime.ffmpeg.recommended_version, pin.tag);
    assert_eq!(runtime.ffmpeg.recommended_url, pin.url);
    assert_eq!(
        runtime.ffmpeg.limitations,
        vec!["bitmap_subtitles_reopen_input"]
    );
    assert!(runtime.ffmpeg.hwaccels.is_empty());
    assert!(!runtime.accels.is_empty());
    for accel in &runtime.accels {
        assert_eq!(accel.status, AccelStatus::FfmpegMissing, "{accel:?}");
        assert!(
            accel.decode.is_empty() && accel.encode.is_empty(),
            "{accel:?}"
        );
    }
    assert_eq!(
        runtime.accels.iter().any(|a| a.accel == "vaapi"),
        cfg!(target_os = "linux")
    );
}

#[cfg(unix)]
#[test]
fn probe_9_1_2_bridge_reports_partial_profile_and_no_limitations() {
    let dir = tempfile::tempdir().unwrap();
    let pin = FfmpegInfo::pinned();
    let ffmpeg = fake_ffmpeg(dir.path(), "n9.1-etv.2");

    let runtime = run_probe(&["--ffmpeg".as_ref(), ffmpeg.as_os_str()]);
    assert_eq!(runtime.ffmpeg.profile, FfmpegProfile::Partial);
    assert_eq!(runtime.ffmpeg.recommended_version, pin.tag);
    assert_eq!(runtime.ffmpeg.recommended_url, pin.url);
    assert!(runtime.ffmpeg.limitations.is_empty());
}

#[cfg(unix)]
#[test]
fn probe_self_reported_capabilities_reports_full_and_partial_independently_of_pin() {
    let pin = FfmpegInfo::pinned();

    let full_dir = tempfile::tempdir().unwrap();
    let full_json = json!({
        "schema_version": 1,
        "capabilities": FfmpegCapabilities::ALL_NAMES,
    })
    .to_string();
    let full_ffmpeg =
        fake_ffmpeg_with_capabilities(full_dir.path(), "n9.1-etv.dev.deadbeef", Some(&full_json));
    let full_runtime = run_probe(&["--ffmpeg".as_ref(), full_ffmpeg.as_os_str()]);
    assert_eq!(full_runtime.ffmpeg.profile, FfmpegProfile::Full);
    assert_eq!(full_runtime.ffmpeg.recommended_version, pin.tag);
    assert_eq!(full_runtime.ffmpeg.recommended_url, pin.url);
    assert!(full_runtime.ffmpeg.limitations.is_empty());

    let pre_0054_dir = tempfile::tempdir().unwrap();
    let pre_0054_names: Vec<&str> = FfmpegCapabilities::ALL_NAMES
        .iter()
        .copied()
        .filter(|name| *name != "shortest_video_early_release")
        .collect();
    assert_eq!(pre_0054_names.len(), 18);
    let pre_0054_json = json!({
        "schema_version": 1,
        "capabilities": pre_0054_names,
    })
    .to_string();
    let pre_0054_ffmpeg = fake_ffmpeg_with_capabilities(
        pre_0054_dir.path(),
        "n9.1-etv.dev.cafebabe",
        Some(&pre_0054_json),
    );
    let pre_0054_runtime = run_probe(&["--ffmpeg".as_ref(), pre_0054_ffmpeg.as_os_str()]);
    assert_eq!(pre_0054_runtime.ffmpeg.profile, FfmpegProfile::Partial);
    assert!(pre_0054_runtime.ffmpeg.limitations.is_empty());

    let partial_dir = tempfile::tempdir().unwrap();
    let partial_json = json!({
        "schema_version": 1,
        "capabilities": ["qsv_decode_reliable"],
    })
    .to_string();
    let partial_ffmpeg =
        fake_ffmpeg_with_capabilities(partial_dir.path(), "n9.1-custom", Some(&partial_json));
    let partial_runtime = run_probe(&["--ffmpeg".as_ref(), partial_ffmpeg.as_os_str()]);
    assert_eq!(partial_runtime.ffmpeg.profile, FfmpegProfile::Partial);
    assert_eq!(partial_runtime.ffmpeg.recommended_version, pin.tag);
    assert_eq!(partial_runtime.ffmpeg.recommended_url, pin.url);
    assert_eq!(
        partial_runtime.ffmpeg.limitations,
        vec!["bitmap_subtitles_reopen_input"]
    );

    let scoped_dir = tempfile::tempdir().unwrap();
    let scoped_json = json!({
        "schema_version": 1,
        "capabilities": ["paced_input_handles_sparse_subtitles"],
    })
    .to_string();
    let scoped_ffmpeg =
        fake_ffmpeg_with_capabilities(scoped_dir.path(), "n9.1-custom", Some(&scoped_json));
    let scoped_runtime = run_probe(&["--ffmpeg".as_ref(), scoped_ffmpeg.as_os_str()]);
    assert_eq!(scoped_runtime.ffmpeg.profile, FfmpegProfile::Partial);
    assert!(
        scoped_runtime.ffmpeg.limitations.is_empty(),
        "hardware-scoped limitations must not appear when no hardware accels are available: {:?}",
        scoped_runtime.ffmpeg.limitations
    );
    assert!(
        scoped_runtime
            .accels
            .iter()
            .all(|a| a.status == AccelStatus::FfmpegMissing),
        "{:?}",
        scoped_runtime.accels
    );
}

#[test]
#[ignore = "needs ETV_TEST_FFMPEG (or ffmpeg on PATH); probes this machine's GPUs"]
fn probe_with_real_ffmpeg() {
    let ffmpeg =
        std::env::var_os("ETV_TEST_FFMPEG").map_or_else(|| PathBuf::from("ffmpeg"), PathBuf::from);
    for configured in ["vulkan", "vaapi"] {
        let runtime = probe(&ffmpeg, configured);
        assert!(runtime.ffmpeg.version.is_some());

        let mut sorted = runtime.ffmpeg.limitations.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(runtime.ffmpeg.limitations, sorted);
        if runtime.ffmpeg.profile == FfmpegProfile::Full {
            assert!(runtime.ffmpeg.limitations.is_empty());
        }

        let available_accels: std::collections::HashSet<&str> = runtime
            .accels
            .iter()
            .filter(|a| a.status == AccelStatus::Available)
            .map(|a| a.accel.as_str())
            .collect();
        for key in &runtime.ffmpeg.limitations {
            for accel in [
                "amf",
                "cuda",
                "qsv",
                "rkmpp",
                "vaapi",
                "videotoolbox",
                "vulkan",
            ] {
                if key.starts_with(&format!("{accel}_")) {
                    assert!(
                        available_accels.contains(accel),
                        "limitation `{key}` reported without available `{accel}` accel"
                    );
                }
            }
        }

        for accel in &runtime.accels {
            match accel.status {
                AccelStatus::Available => assert!(accel.error.is_none(), "{accel:?}"),
                _ => {
                    assert!(accel.error.is_some(), "{accel:?}");
                    assert!(
                        accel.decode.is_empty() && accel.encode.is_empty(),
                        "{accel:?}"
                    );
                }
            }
            if accel.status == AccelStatus::FfmpegMissing {
                assert!(!runtime.ffmpeg.hwaccels.contains(&accel.accel), "{accel:?}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn probe_without_config() {
    let dir = tempfile::tempdir().unwrap();
    let ffmpeg = fake_ffmpeg(dir.path(), "n0.0-test");

    let runtime = run_probe(&["--ffmpeg".as_ref(), ffmpeg.as_os_str()]);
    assert_eq!(runtime.ffmpeg.path, ffmpeg.display().to_string());
    assert!(!runtime.accels.is_empty());
    assert!(
        runtime.accels.iter().all(|a| !a.configured),
        "{:?}",
        runtime.accels
    );
}
