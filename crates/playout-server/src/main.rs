//! playout-server: CLI entry point. Milestone 1 provides the `play` subcommand.

mod control;
mod resolver;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use playout_core::Playlist;
use playout_pipeline::SchedulerDriver;
use playout_pipeline::{
    ClipSpec, Output, Playout, PlayoutConfig, ProgramConfig, ProgramFormat, SingleFile, SrtConfig,
};
use resolver::{TamsAuthConfig, TamsResolver};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tams_client::{AuthHeader, AuthMode};

#[derive(Parser)]
#[command(name = "playout-server", version, about = "Open Playout server")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // parsed once at startup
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
    /// Play a playlist of TAMS references in sequence as continuous MPEG-TS over SRT (caller mode).
    Run {
        /// Playlist JSON (see examples/playlist.json).
        #[arg(long)]
        playlist: PathBuf,
        /// SRT destination, caller mode only.
        #[arg(long, env = "PLAYOUT_SRT_URI", hide_env_values = true)]
        srt_uri: String,
        /// Program format WIDTHxHEIGHT@FPS (audio is 48 kHz stereo).
        #[arg(long, default_value = "1280x720@25")]
        format: ProgramFormat,
        #[arg(long, default_value_t = 4000)]
        video_bitrate: u32,
        #[arg(long, default_value_t = 128)]
        audio_bitrate: u32,
        /// Resolve and pre-roll the next item this many seconds before the current ends.
        #[arg(long, default_value_t = 10)]
        resolve_ahead: u64,
        /// Seconds of black/silence for an item that cannot be resolved.
        #[arg(long, env = "PLAYOUT_SKIP_FALLBACK", default_value_t = 2)]
        skip_fallback: u64,
        /// TAMS auth mode: static, osc or none. Unset/none = no authentication.
        #[arg(long, env = "TAMS_AUTH_MODE")]
        tams_auth_mode: Option<String>,
        /// Static bearer token for the TAMS gateway.
        #[arg(long, env = "TAMS_API_TOKEN", hide_env_values = true)]
        tams_api_token: Option<String>,
        /// OSC personal access token (exchanged for a short-lived SAT).
        #[arg(long, env = "OSC_ACCESS_TOKEN", hide_env_values = true)]
        osc_access_token: Option<String>,
        /// Override the OSC token service URL (tests).
        #[arg(long, env = "TAMS_OSC_TOKEN_URL")]
        osc_token_url: Option<String>,
        /// OSC service id the SAT is scoped to (default: derived from the gateway host).
        #[arg(long, env = "TAMS_OSC_SERVICE_ID")]
        osc_service_id: Option<String>,
        /// Header carrying the token: authorization, xjwt or both.
        #[arg(long, env = "TAMS_AUTH_HEADER")]
        tams_auth_header: Option<String>,
        /// TAMS gateway origin(s) the static token may be sent to (comma separated). The playlist
        /// names the store, so the token is refused for any origin not listed here.
        #[arg(long, env = "TAMS_URL", value_delimiter = ',')]
        tams_url: Vec<String>,
        /// Extra TAMS origins a SAT may be sent to (comma separated; tests/private gateways).
        #[arg(long, env = "TAMS_ALLOW_GATEWAYS", value_delimiter = ',')]
        allow_gateway: Vec<String>,
        #[command(flatten)]
        control: control::ControlArgs,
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

            drive(playout).await
        }
        Command::Run {
            playlist,
            srt_uri,
            format,
            video_bitrate,
            audio_bitrate,
            resolve_ahead,
            skip_fallback,
            tams_auth_mode,
            tams_api_token,
            osc_access_token,
            osc_token_url,
            tams_auth_header,
            allow_gateway,
            tams_url,
            osc_service_id,
            control,
        } => {
            if video_bitrate == 0 || audio_bitrate == 0 {
                bail!("bitrates must be > 0");
            }
            playout_pipeline::init()?;
            let srt = SrtConfig::parse(&srt_uri)?;
            let text = std::fs::read_to_string(&playlist)
                .with_context(|| format!("reading {}", playlist.display()))?;
            let pl = Playlist::from_json(&text).context("invalid playlist")?;
            let auth_header = match tams_auth_header.as_deref().map(str::to_ascii_lowercase) {
                None => None,
                Some(h) => Some(match h.as_str() {
                    "authorization" => AuthHeader::Authorization,
                    "xjwt" | "x-jwt" => AuthHeader::XJwt,
                    "both" => AuthHeader::Both,
                    other => bail!("unknown TAMS_AUTH_HEADER {other:?}"),
                }),
            };
            let tams_auth_mode = match tams_auth_mode.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(m) if m.eq_ignore_ascii_case("none") => None,
                Some(m) => Some(m.parse::<AuthMode>().map_err(|e| anyhow::anyhow!("{e}"))?),
            };
            let resolver = Arc::new(TamsResolver::new(TamsAuthConfig {
                mode: tams_auth_mode,
                api_token: tams_api_token,
                osc_access_token,
                osc_token_url,
                osc_service_id,
                auth_header,
                allow_gateways: allow_gateway,
                static_token_origins: tams_url,
            }));
            // Validates the control/scheduler settings at startup (e.g. SCTE-35 pre-roll < horizon).
            // The driver overrides `timeline_origin_unix_ns` with the real program start.
            let mut sched_cfg = control.scheduler_config(
                (format.fps_num, format.fps_den),
                i64::try_from(resolve_ahead)
                    .unwrap_or(10)
                    .saturating_mul(1_000_000_000),
                unix_now_ns(),
            )?;
            // Black/silence for an item that cannot be resolved (0 = skip without fill).
            sched_cfg.fill = playout_core::scheduler::FillPolicy::Fixed(
                i64::try_from(skip_fallback)
                    .unwrap_or(2)
                    .saturating_mul(1_000_000_000),
            );
            let mut program = ProgramConfig::new(format, Output::Srt(srt.clone()));
            program.video_bitrate_kbps = video_bitrate;
            program.audio_bitrate_kbps = audio_bitrate;
            if control.scte35_enabled {
                program.scte35 = Some(playout_pipeline::Scte35Out {
                    pid: control.scte35_pid,
                    null_interval_ms: control.scte35_null_interval_ms,
                });
            }
            tracing::info!(
                output = %srt, playlist = %pl.id, revision = pl.revision, items = pl.items.len(),
                looping = pl.loop_playlist, "starting playlist playout"
            );
            let playout = Playout::start_commanded(PlayoutConfig::new(program))
                .context("starting playout")?;
            let (driver, controller) = SchedulerDriver::start(
                &playout,
                sched_cfg,
                pl,
                resolver,
                tokio::runtime::Handle::current(),
            )
            .context("starting scheduler driver")?;
            // HTTP control API. A bind failure must not stop the output.
            let http_args = control.clone();
            let ctl = Arc::new(controller);
            let ctl_http = ctl.clone();
            tokio::spawn(async move {
                if let Err(e) = control::serve(&http_args, Some(ctl_http)).await {
                    tracing::error!("{e:#}; continuing without the HTTP control API");
                }
            });
            let code = drive(playout).await;
            control::write_event_log(&control, &*ctl);
            driver.stop();
            code
        }
    }
}

fn unix_now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Run until the output finishes or Ctrl-C, logging status periodically.
async fn drive(playout: Playout) -> Result<ExitCode> {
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
        skipped = final_status.items_skipped,
        fill_frames = final_status.fill_video_frames,
        "playout finished"
    );
    Ok(if final_status.clips_failed > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}
