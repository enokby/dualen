//! One cast of one display to one device. Mirroring is used when the TV
//! supports it; otherwise the TV's media player is fed an HLS stream
//! (capture -> ffmpeg -> HTTP -> TV), which lags by several seconds.

use crate::audio::AudioFeed;
use crate::cast::{self, Device};
use crate::encoder::{Encoder, EncoderConfig};
use crate::mirror::{Mirror, MirrorConfig, Refused, VideoConfig};
use crate::mute::SpeakerMute;
use crate::stream_server;
use crate::video::ScreenCapture;
use anyhow::{bail, Context, Result};
use std::fs::File;
use std::net::{IpAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct Options {
    pub encoder: EncoderConfig,
    /// Never mirror; always use the delayed HLS method.
    pub hls_only: bool,
    /// How long the TV holds a mirrored frame before showing it.
    pub delay_ms: u32,
    pub port: u16,
    pub hls_dir: Option<PathBuf>,
    /// Mute the speakers while casting, so only the TV plays sound.
    pub mute_pc: bool,
    /// Where ffmpeg's messages go; `None` means the console.
    pub ffmpeg_log: Option<PathBuf>,
}

/// Dropping a session stops the TV and everything feeding it, then restores
/// the speakers.
pub struct Session<'rt> {
    // Fields are dropped in this order.
    kind: Kind<'rt>,
    // Only read on Windows; elsewhere it is held to be dropped.
    #[cfg_attr(not(windows), allow(dead_code))]
    mute: Option<SpeakerMute>,
}

enum Kind<'rt> {
    Mirror { mirror: Mirror, capture: ScreenCapture },
    Hls(Hls<'rt>),
}

impl<'rt> Session<'rt> {
    /// Blocks until the TV is playing or has been told to.
    pub fn start(
        runtime: &'rt Runtime,
        display_id: &str,
        device: &Device,
        options: &Options,
    ) -> Result<Self> {
        // Before any audio capture starts: on Linux the sound is redirected, and
        // the capture has to record the new output. Restored if starting fails.
        let mute = options
            .mute_pc
            .then(|| {
                // Casting still works if this fails, so only warn.
                SpeakerMute::new()
                    .inspect_err(|e| tracing::warn!("could not silence the speakers: {e:#}"))
                    .ok()
            })
            .flatten();
        let kind = match Self::start_mirror(display_id, device, options)? {
            Some(kind) => kind,
            None => Kind::Hls(Hls::start(runtime, display_id, device, options)?),
        };
        // A mirroring TV that takes no sound leaves it on the PC.
        let silent_tv = matches!(&kind, Kind::Mirror { mirror, .. } if !mirror.has_audio);
        Ok(Self { kind, mute: mute.filter(|_| !silent_tv) })
    }

    /// `None` means HLS should be used instead.
    fn start_mirror(
        display_id: &str,
        device: &Device,
        options: &Options,
    ) -> Result<Option<Kind<'rt>>> {
        if options.hls_only {
            return Ok(None);
        }
        let capture = ScreenCapture::start(display_id, options.encoder.fps)?;
        let config = MirrorConfig {
            video: VideoConfig {
                fps: options.encoder.fps,
                max_width: options.encoder.max_width,
                max_height: options.encoder.max_height,
            },
            delay_ms: options.delay_ms,
            ffmpeg_log: options.ffmpeg_log.clone(),
        };
        match Mirror::start(device, &capture, &config) {
            Ok(mirror) => Ok(Some(Kind::Mirror { mirror, capture })),
            Err(e) if e.is::<Refused>() => {
                tracing::warn!("{e:#}; using the delayed method instead");
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Whether this is the HLS fallback, which lags by several seconds.
    pub fn is_delayed(&self) -> bool {
        matches!(self.kind, Kind::Hls(_))
    }

    /// Fails when the cast can no longer continue.
    pub fn check(&mut self) -> Result<()> {
        // The user may have selected another sound output.
        #[cfg(windows)]
        if let Some(mute) = &mut self.mute {
            mute.follow();
        }
        match &mut self.kind {
            Kind::Mirror { mirror, capture } => {
                check_capture(capture)?;
                mirror.check()
            }
            Kind::Hls(hls) => hls.check(),
        }
    }
}

fn check_capture(capture: &ScreenCapture) -> Result<()> {
    if capture.is_finished() {
        bail!("the screen capture stopped (was the display disconnected?)");
    }
    Ok(())
}

struct Hls<'rt> {
    // Fields are dropped in this order.
    tv: Option<(Device, String)>,
    encoder: Encoder,
    _audio: AudioFeed,
    capture: ScreenCapture,
    size: (u32, u32),
    _server: Server<'rt>,
    _temp_dir: Option<tempfile::TempDir>,
}

struct Server<'rt> {
    runtime: &'rt Runtime,
    task: Option<JoinHandle<Result<()>>>,
}

impl Drop for Server<'_> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            // Wait so the port is free for the next session.
            let _ = self.runtime.block_on(task);
        }
    }
}

/// The address of the network interface that reaches `device`. Picking it this
/// way avoids advertising a VPN or virtual-machine adapter to the TV.
fn local_ip_towards(device: &Device) -> Result<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket
        .connect((device.ip, device.port))
        .with_context(|| format!("no network route to {}", device.ip))?;
    Ok(socket.local_addr()?.ip())
}

fn wait_for_playlist(encoder: &mut Encoder, dir: &Path) -> Result<()> {
    let playlist = dir.join("live.m3u8");
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if encoder.has_exited() {
            bail!("ffmpeg stopped before producing any video (see the log)");
        }
        let segments = std::fs::read_to_string(&playlist)
            .map(|text| text.matches("#EXTINF").count())
            .unwrap_or(0);
        if segments >= 2 {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    bail!("ffmpeg produced no video within 30 seconds (see the log)")
}

impl<'rt> Hls<'rt> {
    fn start(
        runtime: &'rt Runtime,
        display_id: &str,
        device: &Device,
        options: &Options,
    ) -> Result<Self> {
        let (temp_dir, hls_dir) = match &options.hls_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)?;
                // A playlist left by an earlier cast would look ready.
                let _ = std::fs::remove_file(dir.join("live.m3u8"));
                (None, dir.clone())
            }
            None => {
                let temp = tempfile::Builder::new().prefix("dualen-hls-").tempdir()?;
                let path = temp.path().to_path_buf();
                (Some(temp), path)
            }
        };

        let ip = local_ip_towards(device)?;
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind((ip, options.port)))
            .with_context(|| format!("port {} is not available", options.port))?;
        let server = Server {
            runtime,
            task: Some(runtime.spawn(stream_server::serve(listener, hls_dir.clone()))),
        };

        let capture = ScreenCapture::start(display_id, options.encoder.fps)?;
        let first = capture.first_frame()?;
        let size = (first.width, first.height);
        let audio = AudioFeed::start()?;
        let log = match &options.ffmpeg_log {
            Some(path) => Some(File::options().create(true).append(true).open(path)?),
            None => None,
        };
        let encoder = Encoder::start(
            &options.encoder,
            first,
            capture.latest.clone(),
            audio.port,
            &hls_dir,
            log,
        )?;

        let mut hls = Self {
            tv: None,
            encoder,
            _audio: audio,
            capture,
            size,
            _server: server,
            _temp_dir: temp_dir,
        };
        wait_for_playlist(&mut hls.encoder, &hls_dir)?;

        let url = format!("http://{ip}:{}/live.m3u8", options.port);
        let session_id = cast::start(device, &url)?;
        hls.tv = Some((device.clone(), session_id));
        Ok(hls)
    }

    fn check(&mut self) -> Result<()> {
        if self.encoder.has_exited() {
            bail!("ffmpeg stopped unexpectedly (see the log)");
        }
        check_capture(&self.capture)?;
        let current = self.capture.latest.lock().unwrap().as_ref().map(|p| (p.width, p.height));
        if current.is_some_and(|size| size != self.size) {
            bail!("the display resolution changed; start casting again");
        }
        Ok(())
    }
}

impl Drop for Hls<'_> {
    fn drop(&mut self) {
        if let Some((device, session_id)) = self.tv.take() {
            if let Err(e) = cast::stop(&device, &session_id) {
                tracing::warn!("{e:#}");
            }
        }
    }
}
