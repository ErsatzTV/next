mod channel_session;
mod dossier;
mod fallback;
mod local_proxy;
mod logging;
mod playlist_manager;
mod playout_loader;
mod pts_scanner;
mod still_image;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use ersatztv_channel::config::ChannelConfig;
use ersatztv_channel::describe::Describe;
use ersatztv_channel::error::ChannelError;
use ersatztv_core::SHUTDOWN_DEADLINE;
use ersatztv_core::process::{kill_descendants_on_exit, parent_exit, shutdown_signal};
use ffpipeline::capabilities::nvidia::NvidiaProbeShutdown;
use ffpipeline::ffmpeg_info::FfmpegInfo;

use crate::channel_session::ChannelSession;

#[derive(Parser, Debug)]
#[command(version = ersatztv_core::VERSION, about, long_about = None)]
struct Args {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Print debug information using the provided configuration
    Debug {
        #[arg(required = true, num_args = 1..)]
        config_paths: Vec<PathBuf>,
    },
    /// Run the channel using the provided configuration
    Run {
        #[arg(required = true, num_args = 1..)]
        config_paths: Vec<PathBuf>,
        #[arg(short, long)]
        output_folder: PathBuf,
        #[arg(short, long)]
        number: String,
        #[arg(short, long)]
        troubleshoot: bool,
        /// Keep running if the parent process exits
        #[arg(long)]
        detached: bool,
    },
    /// Print what this binary supports as JSON
    Describe {
        /// Also probe this machine, optionally with a channel config. Overlays merge in order; `-`
        /// reads one from stdin
        #[arg(long, num_args = 0.., value_name = "CONFIG")]
        probe: Option<Vec<PathBuf>>,
        /// ffmpeg to probe with, instead of the config's or `ffmpeg` on `PATH`
        #[arg(long, requires = "probe", value_name = "PATH")]
        ffmpeg: Option<PathBuf>,
    },
}

pub fn main() -> ExitCode {
    // first, so a parent that dies during startup is still seen
    let parent_exit = parent_exit();

    // clap may exit here; nothing is spawned yet
    let args = Args::parse();
    let _probe_shutdown = NvidiaProbeShutdown::for_process();

    if let Commands::Describe { probe, ffmpeg } = &args.command {
        return describe(probe.as_deref(), ffmpeg.as_deref());
    }

    logging::init();
    let span = match &args.command {
        Commands::Run { number, .. } => tracing::info_span!("channel", number = %number),
        Commands::Debug { .. } | Commands::Describe { .. } => tracing::Span::none(),
    };
    // tasks spawned from here need .in_current_span() to keep the channel number
    let _span = span.enter();

    kill_descendants_on_exit();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            log::error!("failed to start runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let watch_parent = matches!(
        args.command,
        Commands::Run {
            detached: false,
            ..
        }
    );

    let result = runtime.block_on(run_until_shutdown(args, watch_parent, parent_exit));

    // process::exit skips drops, so kill_on_drop children would outlive us
    runtime.shutdown_timeout(SHUTDOWN_DEADLINE);

    match result {
        Ok(()) => ExitCode::SUCCESS,
        // no viewers is not a failure; supervisors treat non-zero as a crash
        Err(err @ ChannelError::IdleTimeout(_)) => {
            log::info!("{err}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            log::error!("{err}");
            ExitCode::FAILURE
        }
    }
}

fn describe(probe: Option<&[PathBuf]>, ffmpeg: Option<&Path>) -> ExitCode {
    let mut describe = Describe::new();
    if let Some(probe) = probe {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(err) => {
                eprintln!("failed to start runtime: {err}");
                return ExitCode::FAILURE;
            }
        };
        let probed = runtime.block_on(async {
            let mut config = ChannelConfig::from_sources_over(
                ersatztv_channel::runtime_capability::base_config(),
                probe,
                &std::env::temp_dir(),
                "describe",
            )
            .await?;
            if let Some(ffmpeg) = ffmpeg {
                config.ffmpeg.ffmpeg_path = Some(ffmpeg.to_path_buf());
            }
            ersatztv_channel::runtime_capability::probe(&config).await
        });
        match probed {
            Ok(capability) => describe.runtime_capability = Some(capability),
            Err(err) => {
                eprintln!("failed to probe: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    match serde_json::to_string_pretty(&describe) {
        Ok(json) => {
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("failed to describe: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_until_shutdown(
    args: Args,
    watch_parent: bool,
    parent_exit: impl Future<Output = ()>,
) -> Result<(), ChannelError> {
    // tokio never restores the default signal action, so a second SIGTERM can't kill us;
    // shutdown_timeout is the backstop
    tokio::select! {
        result = run(args) => result,
        signal = shutdown_signal() => {
            // dropping run() killed ffmpeg
            log::info!("received {signal}; shutting down");
            Ok(())
        }
        // a killed parent can't stop us, and .heartbeat goes stale
        _ = parent_exit, if watch_parent => {
            log::warn!("parent process exited; shutting down");
            Ok(())
        }
    }
}

async fn run(args: Args) -> Result<(), ChannelError> {
    match args.command {
        Commands::Run {
            config_paths,
            output_folder,
            number,
            troubleshoot,
            ..
        } => {
            let channel_config =
                ChannelConfig::from_sources(&config_paths, &output_folder, &number).await?;

            // start channel session
            let mut channel_session = ChannelSession::new(channel_config).await?;
            channel_session.run(troubleshoot).await
        }
        Commands::Debug { config_paths } => {
            let channel_config =
                ChannelConfig::from_sources(&config_paths, &std::env::temp_dir(), "debug").await?;

            log::debug!("{:?}", channel_config);

            let ffmpeg_path = channel_config
                .ffmpeg
                .ffmpeg_path
                .as_deref()
                .unwrap_or(Path::new("ffmpeg"));
            let hw_accel = channel_session::probe_hw_accel(&channel_config);

            let configured_accel = channel_config
                .normalization
                .video
                .accel
                .as_ref()
                .map(|a| a.known_accel());
            let ffmpeg_info = FfmpegInfo::load(
                ffmpeg_path,
                &channel_config.ffmpeg.disabled_filters,
                &channel_config.ffmpeg.preferred_filters,
                configured_accel.as_ref(),
            )
            .await?;

            if let Some(warning) = ffmpeg_info.conservative_warning() {
                log::warn!("{warning}");
            }

            log::debug!("{:?}", ffmpeg_info);

            hw_accel.await;

            Ok(())
        }
        Commands::Describe { .. } => unreachable!("handled before the runtime starts"),
    }
}
