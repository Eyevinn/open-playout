//! playout-server: CLI entry point. Milestone 1 provides the `play` subcommand.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use playout_pipeline::{
    ClipSpec, Output, Playout, PlayoutConfig, ProgramConfig, ProgramFormat, SingleFile, SrtConfig,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[derive(Parser)]
#[command(name = "playout-server", version, about = "Open Playout server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Play a local media file out as continuous MPEG-TS over SRT (caller mode).
    Play {
        /// Local media file. Must match the program format exactly (no scaling or rate conversion).
        #[arg(long)]
        file: PathBuf,
        /// SRT destination, caller mode only:
        /// srt://HOST:PORT?streamid=ID[&passphrase=..&latency=..]
        #[arg(long, env = "PLAYOUT_SRT_URI", hide_env_values = true)]
        srt_uri: String,
        /// Repeat the file forever.
        #[arg(long = "loop")]
        looping: bool,
        /// Program format WIDTHxHEIGHT@FPS (audio is 48 kHz stereo).
        #[arg(long, default_value = "1280x720@25")]
        format: ProgramFormat,
        /// Video bitrate in kbit/s (CBR).
        #[arg(long, default_value_t = 4000)]
        video_bitrate: u32,
        /// Audio bitrate in kbit/s.
        #[arg(long, default_value_t = 128)]
        audio_bitrate: u32,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            tracing::error!("{e:#}");
            ExitCode::from(2)
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Play {
            file,
            srt_uri,
            looping,
            format,
            video_bitrate,
            audio_bitrate,
        } => {
            playout_pipeline::init()?;
            let srt = SrtConfig::parse(&srt_uri)?;
            let spec = ClipSpec::from_path(&file)?;

            // Fail fast on a clip that cannot be played, before the output is touched.
            let info = playout_pipeline::probe(&spec.uri, Duration::from_secs(10))?;
            playout_pipeline::validate(&spec.uri, &info, &format)?;
            if let Some(d) = info.duration {
                tracing::info!(file = %file.display(), duration = %d, "clip validated against {format}");
            }

            let mut program = ProgramConfig::new(format, Output::Srt(srt.clone()));
            program.video_bitrate_kbps = video_bitrate;
            program.audio_bitrate_kbps = audio_bitrate;
            if video_bitrate == 0 || audio_bitrate == 0 {
                bail!("bitrates must be > 0");
            }
            tracing::info!(output = %srt, "starting playout{}", if looping { " (looping)" } else { "" });
            let playout =
                Playout::start(PlayoutConfig::new(program), SingleFile::new(spec, looping))
                    .context("starting playout")?;

            let status = playout.status_handle();
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            let mut last_log = std::time::Instant::now();
            loop {
                tokio::select! {
                    _ = &mut ctrl_c => {
                        tracing::info!("Ctrl-C: draining and shutting down");
                        playout.stop();
                        break;
                    }
                    _ = tick.tick() => {
                        if playout.is_finished() { break; }
                        if last_log.elapsed() >= Duration::from_secs(10) {
                            last_log = std::time::Instant::now();
                            let s = status.snapshot();
                            tracing::info!(
                                state = ?s.state, output = ?s.output,
                                item = s.current.as_ref().map(|c| c.uri.as_str()).unwrap_or("-"),
                                position = %s.current.as_ref().map(|c| c.position).unwrap_or_default(),
                                fill_frames = s.fill_video_frames, underflows = s.underflows,
                                "status"
                            );
                        }
                    }
                }
            }
            let final_status = tokio::task::spawn_blocking(move || playout.wait()).await?;
            tracing::info!(
                completed = final_status.clips_completed,
                failed = final_status.clips_failed,
                fill_frames = final_status.fill_video_frames,
                "playout finished"
            );
            Ok(if final_status.clips_failed > 0 {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
    }
}
