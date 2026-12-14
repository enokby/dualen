//! Linux: `parec` records the monitor of the default output. It works with
//! PulseAudio and with PipeWire's PulseAudio service.

use super::Sink;
use anyhow::{anyhow, Context, Result};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

pub fn capture(sink: &mut Sink, stop: &AtomicBool) -> Result<()> {
    let mut child = Command::new("parec")
        .args(["--device=@DEFAULT_MONITOR@", "--format=float32le", "--rate=48000"])
        .args(["--channels=2", "--latency-msec=20", "--raw"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("could not start parec (package pulseaudio-utils)")?;
    let mut out = child.stdout.take().context("parec stdout not piped")?;

    // Reading on its own thread keeps this one free to notice `stop`.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);
    let reader = std::thread::spawn(move || {
        let mut chunk = [0u8; 3840]; // 10 ms
        while out.read_exact(&mut chunk).is_ok() && tx.send(chunk.to_vec()).is_ok() {}
    });

    let mut result = Ok(());
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(10)) {
            Ok(chunk) => {
                if sink.push(&chunk).is_err() {
                    break; // ffmpeg exited
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                result = Err(anyhow!("parec stopped"));
                break;
            }
        }
        if sink.keep_up().is_err() {
            break;
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    drop(rx);
    let _ = reader.join();
    result
}
