// No console window when started from the Start menu or a shortcut.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod audio;
mod cast;
mod encoder;
mod mirror;
mod mute;
mod session;
mod stream_server;
mod tray;
mod video;

use anyhow::{anyhow, Context, Result};
use cast::Device;
use clap::Parser;
use session::{Options, Session};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tracing::info;

/// Cast this computer's screen + system audio to an Android TV (or any
/// Chromecast-compatible receiver) over the local network. Without --cli it
/// runs as a tray icon.
#[derive(Parser, Debug)]
#[command(name = "dualen", version, about)]
struct Args {
    /// Run in the terminal instead of the tray.
    #[arg(long)]
    cli: bool,

    /// Check screen capture, sound capture and the encoders without a TV.
    #[arg(long)]
    self_test: bool,

    /// Internal: the Wayland capture helper.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true)]
    wayland_capture: Option<String>,

    /// With --cli: display to cast, counting from 1. Defaults to the main one.
    #[arg(long, requires = "cli")]
    display: Option<usize>,

    /// IP address of the Chromecast / Android TV. Use it if the TV is not
    /// discovered automatically.
    #[arg(long)]
    tv_ip: Option<IpAddr>,

    /// Frame rate.
    #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=60))]
    fps: u32,

    /// Largest width sent to the TV; bigger screens are scaled down.
    #[arg(long, default_value_t = 1920)]
    width: u32,

    /// Largest height sent to the TV.
    #[arg(long, default_value_t = 1080)]
    height: u32,

    /// Use the TV's media player (HLS) instead of mirroring. It lags by several
    /// seconds; TVs that refuse mirroring get it automatically.
    #[arg(long)]
    hls: bool,

    /// Mirroring: how long the TV buffers before showing a frame. Raise it if
    /// the picture or sound stutters.
    #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u32).range(50..=2000))]
    delay_ms: u32,

    /// With --cli: stop after this many seconds.
    #[arg(long, requires = "cli")]
    seconds: Option<u64>,

    /// HLS only: port the local HTTP server listens on (must be reachable from the TV).
    #[arg(long, default_value_t = 8090)]
    port: u16,

    /// HLS only: segment duration in seconds. Lower = less latency but more chances
    /// of stalling on a weak Wi-Fi link.
    #[arg(long, default_value_t = 1)]
    hls_segment_seconds: u32,

    /// Leave the PC's speakers on while casting (they are muted by default).
    #[arg(long)]
    keep_pc_audio: bool,

    /// HLS only: directory to write segments into. Defaults to a fresh temp dir.
    #[arg(long)]
    hls_dir: Option<PathBuf>,
}

/// Windows gives this program no console of its own, so text output goes to
/// the terminal it was started from, if any.
fn attach_to_terminal() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn main() -> Result<()> {
    // `--help`, `--version` and mistakes are reported here.
    let args = Args::try_parse().unwrap_or_else(|e| {
        attach_to_terminal();
        e.exit()
    });
    if args.cli || args.self_test {
        attach_to_terminal();
    }

    // Before anything else: this process's stdout carries video frames.
    #[cfg(target_os = "linux")]
    if let Some(display) = &args.wayland_capture {
        return video::wayland_helper(display);
    }

    let log_path = (!args.cli && !args.self_test).then(|| std::env::temp_dir().join("dualen.log"));
    match &log_path {
        Some(path) => {
            let file = std::fs::File::create(path)
                .with_context(|| format!("creating {}", path.display()))?;
            tracing_subscriber::fmt().with_ansi(false).with_writer(Mutex::new(file)).init();
        }
        None => tracing_subscriber::fmt::init(),
    }

    let options = Options {
        encoder: encoder::EncoderConfig {
            fps: args.fps,
            max_width: args.width,
            max_height: args.height,
            hls_segment_seconds: args.hls_segment_seconds,
        },
        hls_only: args.hls,
        delay_ms: args.delay_ms,
        port: args.port,
        hls_dir: args.hls_dir,
        mute_pc: !args.keep_pc_audio,
        ffmpeg_log: log_path,
    };
    let fixed_device = args.tv_ip.map(|ip| Device {
        name: "TV".to_string(),
        ip,
        port: cast::CAST_PORT,
    });

    // A copy that was killed while casting leaves the sound redirected.
    #[cfg(target_os = "linux")]
    mute::remove_leftover();

    if args.self_test {
        self_test(&options)
    } else if args.cli {
        run_cli(options, fixed_device, args.display, args.seconds)
    } else {
        tray::run(options, fixed_device)
    }
}

fn self_test(options: &Options) -> Result<()> {
    let displays = video::displays()?;
    for display in &displays {
        println!("{}", display.label);
    }
    let display = displays
        .iter()
        .find(|d| d.primary)
        .or_else(|| displays.first())
        .ok_or_else(|| anyhow!("no display found"))?;
    let capture = video::ScreenCapture::start(&display.id, options.encoder.fps)?;
    let config = mirror::MirrorConfig {
        video: mirror::VideoConfig {
            fps: options.encoder.fps,
            max_width: options.encoder.max_width,
            max_height: options.encoder.max_height,
        },
        delay_ms: options.delay_ms,
        ffmpeg_log: None,
    };
    let (video, audio) = mirror::self_test(&capture, &config)?;
    println!("5 seconds: {video} video frames, {audio} audio frames");
    if video < 30 || audio < 100 {
        return Err(anyhow!("too few frames"));
    }
    Ok(())
}

/// The only device found on the LAN, or an interactive pick if there are more.
fn pick_device() -> Result<Device> {
    info!("no --tv-ip given, scanning LAN for Cast devices (5s)...");
    let mut devices = cast::discover(Duration::from_secs(5))?;
    if devices.is_empty() {
        return Err(anyhow!(
            "no Cast devices found on the LAN. Make sure the TV and this PC are on the same \
             network, then retry or pass --tv-ip <address>."
        ));
    }
    if devices.len() == 1 {
        return Ok(devices.remove(0));
    }

    println!("Found multiple Cast devices:");
    for (i, d) in devices.iter().enumerate() {
        println!("  [{i}] {} ({})", d.name, d.ip);
    }
    print!("Pick one by number: ");
    io::stdout().flush().ok();
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let index: usize = line.trim().parse().context("not a number")?;
    devices.get(index).cloned().ok_or_else(|| anyhow!("no device at index {index}"))
}

fn run_cli(
    options: Options,
    device: Option<Device>,
    display: Option<usize>,
    seconds: Option<u64>,
) -> Result<()> {
    let displays = video::displays()?;
    let display = match display {
        Some(n) => displays.get(n.wrapping_sub(1)),
        // Some systems mark no screen as the main one.
        None => displays.iter().find(|d| d.primary).or_else(|| displays.first()),
    }
    .ok_or_else(|| anyhow!("no such display ({} connected)", displays.len()))?;
    let device = match device {
        Some(device) => device,
        None => pick_device()?,
    };

    let runtime = tokio::runtime::Runtime::new()?;
    let mut session = Session::start(&runtime, &display.id, &device, &options)?;
    let screen = &display.label;
    info!(%screen, tv = %device.name, "casting - press Ctrl+C to stop");

    runtime.block_on(async {
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        let started = std::time::Instant::now();
        loop {
            if seconds.is_some_and(|s| started.elapsed().as_secs() >= s) {
                return Ok(());
            }
            tokio::select! {
                _ = &mut ctrl_c => return Ok(()),
                _ = tokio::time::sleep(Duration::from_secs(1)) => session.check()?,
            }
        }
    })
}
