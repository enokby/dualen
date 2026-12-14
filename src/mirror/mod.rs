//! Screen mirroring with sound, using the protocol behind Chrome's "Cast
//! screen" (Cast Streaming). Latency is a fraction of a second.

mod control;
mod encode;
mod rtp;

use crate::audio::AudioFeed;
use crate::cast::Device;
use crate::video::{Latest, ScreenCapture};
use anyhow::{anyhow, bail, Context, Result};
use control::Control;
pub use control::Refused;
pub use encode::VideoConfig;
use encode::{Encoder, Media};
use rtp::Stream;
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Android TV receivers expect these payload types.
const VIDEO_PAYLOAD: u8 = 96;
const AUDIO_PAYLOAD: u8 = 127;

const MIN_BITRATE: u32 = 1_500_000;
const START_BITRATE: u32 = 6_000_000;
const MAX_BITRATE: u32 = 10_000_000;

#[derive(Debug, Clone)]
pub struct MirrorConfig {
    pub video: VideoConfig,
    /// How long the TV holds a frame before showing it.
    pub delay_ms: u32,
    /// Where ffmpeg's messages go; `None` means the console.
    pub ffmpeg_log: Option<PathBuf>,
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow!("random numbers: {e}"))?;
    Ok(bytes)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn offer(cfg: &MirrorConfig, audio: &Stream, video: &Stream) -> Value {
    let common = |index: u32, kind: &str, codec: &str, stream: &Stream| {
        json!({
            "index": index,
            "type": kind,
            "codecName": codec,
            "rtpProfile": "cast",
            "rtpPayloadType": stream.payload_type,
            "ssrc": stream.ssrc,
            "targetDelay": cfg.delay_ms,
            "aesKey": hex(&stream.key),
            "aesIvMask": hex(&stream.iv_mask),
            "timeBase": format!("1/{}", stream.clock_rate),
            "receiverRtcpEventLog": false,
        })
    };
    let mut sound = common(0, "audio_source", "opus", audio);
    sound["channels"] = json!(2);
    sound["bitRate"] = json!(128_000);
    let mut picture = common(1, "video_source", "vp8", video);
    picture["channels"] = json!(1);
    picture["maxFrameRate"] = json!(format!("{}/1", cfg.video.fps));
    picture["maxBitRate"] = json!(MAX_BITRATE);
    picture["resolutions"] =
        json!([{"width": cfg.video.max_width, "height": cfg.video.max_height}]);

    json!({"castMode": "mirroring", "supportedStreams": [sound, picture]})
}

/// Runs capture and both encoders for a few seconds without a TV, and returns
/// how many video and audio frames came out.
pub fn self_test(capture: &ScreenCapture, cfg: &MirrorConfig) -> Result<(u32, u32)> {
    let first = capture.first_frame()?;
    let (tx, rx) = mpsc::channel();
    let log = cfg.ffmpeg_log.as_deref();
    let feed = AudioFeed::start()?;
    let _sound = encode::audio(feed.port, feed.epoch.clone(), log, tx.clone())?;
    let _picture = encode::video(cfg.video, START_BITRATE, first, capture.latest.clone(), log, tx)?;

    let (mut video, mut audio) = (0, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left) {
            Ok(Media::Video { .. }) => video += 1,
            Ok(Media::Audio { .. }) => audio += 1,
            Ok(Media::Failed(what)) => bail!("the {what} encoder stopped"),
            Err(_) => break,
        }
    }
    Ok((video, audio))
}

/// A running mirroring session. Dropping it stops the TV.
pub struct Mirror {
    stop: Arc<AtomicBool>,
    sender: Option<JoinHandle<()>>,
    failure: Arc<Mutex<Option<String>>>,
    control: Control,
    pub has_audio: bool,
}

impl Mirror {
    /// Fails with [`Refused`] if the TV does not support mirroring.
    pub fn start(device: &Device, capture: &ScreenCapture, cfg: &MirrorConfig) -> Result<Self> {
        let first = capture.first_frame()?;

        let audio_ssrc = 1 + (u32::from_be_bytes(random()?) >> 2);
        let mut audio = Stream::new(audio_ssrc, AUDIO_PAYLOAD, 48_000, random()?, random()?);
        let mut video =
            Stream::new(audio_ssrc + 500_000, VIDEO_PAYLOAD, 90_000, random()?, random()?);

        let (control, answer) = Control::start(device, offer(cfg, &audio, &video))?;

        // The TV lists the streams it took, with its own id for each.
        let receiver_ssrc = |index: u64| {
            let position =
                answer["sendIndexes"].as_array()?.iter().position(|i| i.as_u64() == Some(index))?;
            u32::try_from(answer["ssrcs"][position].as_u64()?).ok()
        };
        let Some(video_receiver) = receiver_ssrc(1) else {
            bail!("the TV accepted no video stream: {answer}");
        };
        video.receiver_ssrc = video_receiver;
        let has_audio = match receiver_ssrc(0) {
            Some(ssrc) => {
                audio.receiver_ssrc = ssrc;
                true
            }
            None => {
                tracing::warn!("the TV accepted no audio stream; casting without sound");
                false
            }
        };
        let port = answer["udpPort"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .context("the TV gave no UDP port")?;

        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.connect((device.ip, port))?;
        socket.set_nonblocking(true)?;

        let start = Instant::now();
        let (media_tx, media_rx) = mpsc::channel();
        let log = cfg.ffmpeg_log.clone();
        let sound = if has_audio {
            let feed = AudioFeed::start()?;
            let encoder =
                encode::audio(feed.port, feed.epoch.clone(), log.as_deref(), media_tx.clone())?;
            // The encoder is dropped before the feed it reads from.
            Some((encoder, feed))
        } else {
            None
        };
        let picture = encode::video(
            cfg.video,
            START_BITRATE,
            first.clone(),
            capture.latest.clone(),
            log.as_deref(),
            media_tx.clone(),
        )?;

        let stop = Arc::new(AtomicBool::new(false));
        let failure: Arc<Mutex<Option<String>>> = Arc::default();
        let worker = Sender {
            socket,
            start,
            audio: has_audio.then_some(audio),
            video,
            cfg: cfg.clone(),
            latest: capture.latest.clone(),
            size: (first.width, first.height),
            bitrate: START_BITRATE,
            media: media_tx,
            _sound: sound,
            picture: Some(picture),
        };
        let sender = std::thread::spawn({
            let (stop, failure) = (stop.clone(), failure.clone());
            move || {
                if let Err(e) = worker.run(media_rx, &stop) {
                    *failure.lock().unwrap() = Some(format!("{e:#}"));
                }
            }
        });

        Ok(Self { stop, sender: Some(sender), failure, control, has_audio })
    }

    /// Fails when the session can no longer continue.
    pub fn check(&self) -> Result<()> {
        if self.control.ended_by_tv() {
            bail!("the TV ended the session");
        }
        if let Some(failure) = self.failure.lock().unwrap().clone() {
            bail!(failure);
        }
        Ok(())
    }
}

impl Drop for Mirror {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(sender) = self.sender.take() {
            let _ = sender.join();
        }
    }
}

/// The thread that moves encoded frames to the TV and reacts to its feedback.
struct Sender {
    socket: UdpSocket,
    /// Zero point of the media timestamps.
    start: Instant,
    audio: Option<Stream>,
    video: Stream,
    cfg: MirrorConfig,
    latest: Latest,
    size: (u32, u32),
    bitrate: u32,
    media: mpsc::Sender<Media>,
    _sound: Option<(Encoder, AudioFeed)>,
    picture: Option<Encoder>,
}

impl Sender {
    /// Replaces the video encoder, which makes it start with a key frame.
    fn restart_video(&mut self) -> Result<()> {
        let Some(picture) = self.latest.lock().unwrap().clone() else {
            return Ok(());
        };
        self.size = (picture.width, picture.height);
        self.picture = None; // stop the old one first
        self.picture = Some(encode::video(
            self.cfg.video,
            self.bitrate,
            picture,
            self.latest.clone(),
            self.cfg.ffmpeg_log.as_deref(),
            self.media.clone(),
        )?);
        Ok(())
    }

    fn run(mut self, media: Receiver<Media>, stop: &AtomicBool) -> Result<()> {
        let mut last_report: Option<Instant> = None;
        let mut last_feedback = Instant::now();
        let mut last_restart = Instant::now();
        let (mut window, mut window_start) = (self.video.stats, Instant::now());
        let mut clean_windows = 0;
        // How long after capture sound reaches this thread.
        let (mut audio_lag, mut audio_frames) = (Duration::ZERO, 0u32);
        let mut buffer = [0u8; 2048];

        while !stop.load(Ordering::Relaxed) {
            if last_report.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
                self.video.send_report(&self.socket, self.start);
                if let Some(audio) = &self.audio {
                    audio.send_report(&self.socket, self.start);
                }
                last_report = Some(Instant::now());
            }

            match media.recv_timeout(Duration::from_millis(5)) {
                Ok(Media::Video { data, key, captured }) => {
                    self.video.send_frame(&self.socket, data, key, self.start, captured);
                }
                Ok(Media::Audio { data, captured }) => {
                    if let Some(audio) = &mut self.audio {
                        audio_lag += captured.elapsed();
                        audio_frames += 1;
                        audio.send_frame(&self.socket, data, true, self.start, captured);
                    }
                }
                Ok(Media::Failed(what)) => bail!("the {what} encoder stopped (see the log)"),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("the encoders stopped"),
            }

            let mut picture_lost = false;
            loop {
                match self.socket.recv(&mut buffer) {
                    Ok(n) => {
                        let mut streams = vec![&mut self.video];
                        streams.extend(self.audio.as_mut());
                        picture_lost |= rtp::on_rtcp(&self.socket, &mut streams, &buffer[..n]);
                        last_feedback = Instant::now();
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            self.video.nudge(&self.socket);
            if let Some(audio) = &mut self.audio {
                audio.nudge(&self.socket);
            }
            if last_feedback.elapsed() > Duration::from_secs(10) {
                bail!("lost contact with the TV");
            }

            // Lower the bitrate on a lossy network, raise it on a clean one.
            let mut new_bitrate = self.bitrate;
            if window_start.elapsed() >= Duration::from_secs(5) {
                let sent = self.video.stats.packets - window.packets;
                let resent = self.video.stats.resent - window.resent;
                if sent > 0 && resent * 10 > sent {
                    new_bitrate = (self.bitrate / 10 * 7).max(MIN_BITRATE);
                    clean_windows = 0;
                } else if resent * 50 < sent {
                    clean_windows += 1;
                    if clean_windows >= 6 {
                        new_bitrate = (self.bitrate / 10 * 13).min(MAX_BITRATE);
                        clean_windows = 0;
                    }
                } else {
                    clean_windows = 0;
                }
                (window, window_start) = (self.video.stats, Instant::now());
            }

            let resized = self
                .latest
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|p| (p.width, p.height) != self.size);
            let wanted = picture_lost && last_restart.elapsed() > Duration::from_secs(1);
            if wanted || resized || new_bitrate != self.bitrate {
                tracing::info!(picture_lost, resized, bitrate = new_bitrate, "new video encoder");
                self.bitrate = new_bitrate;
                self.restart_video()?;
                last_restart = Instant::now();
            }
        }

        for (name, stream) in
            [("video", Some(&self.video)), ("audio", self.audio.as_ref())]
        {
            let Some(s) = stream.map(|s| s.stats) else {
                continue;
            };
            tracing::info!(
                frames = s.frames,
                acknowledged = s.acknowledged,
                packets = s.packets,
                resent = s.resent,
                feedback = s.feedback,
                "{name} stream"
            );
        }
        if audio_frames > 0 {
            tracing::info!(average = ?(audio_lag / audio_frames), "audio capture-to-send time");
        }
        Ok(())
    }
}
