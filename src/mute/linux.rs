//! Linux: muting an output also silences what can be recorded from it, so the
//! sound is redirected to a temporary virtual output instead. `audio/linux.rs`
//! records the default output, which is then the virtual one.

use anyhow::{bail, Context, Result};
use std::process::Command;

const SINK: &str = "dualen";

fn pactl(args: &[&str]) -> Result<String> {
    let output = Command::new("pactl")
        .args(args)
        .env("LC_ALL", "C") // the output is parsed
        .output()
        .context("running pactl (package pulseaudio-utils)")?;
    if !output.status.success() {
        bail!("pactl failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Makes `sink` the default and moves what is already playing to it.
fn switch_to(sink: &str) -> Result<()> {
    pactl(&["set-default-sink", sink])?;
    for line in pactl(&["list", "short", "sink-inputs"])?.lines() {
        if let Some(id) = line.split_whitespace().next() {
            // A stream can end in the meantime.
            let _ = pactl(&["move-sink-input", id, sink]);
        }
    }
    Ok(())
}

/// Removes a virtual output left behind by a copy of the app that was killed.
pub fn remove_leftover() {
    let Ok(modules) = pactl(&["list", "short", "modules"]) else {
        return;
    };
    let argument = format!("sink_name={SINK}");
    for line in modules.lines().filter(|l| l.split_whitespace().any(|w| w == argument)) {
        if let Some(id) = line.split_whitespace().next() {
            let _ = pactl(&["unload-module", id]);
        }
    }
}

pub struct SpeakerMute {
    speakers: String,
    module: String,
}

impl SpeakerMute {
    pub fn new() -> Result<Self> {
        remove_leftover();
        let speakers = pactl(&["get-default-sink"])?;
        let module = pactl(&[
            "load-module",
            "module-null-sink",
            &format!("sink_name={SINK}"),
            "sink_properties=device.description=Dualen",
        ])?;
        let mute = Self { speakers, module };
        // Dropping `mute` undoes this if switching fails.
        switch_to(SINK)?;
        Ok(mute)
    }
}

impl Drop for SpeakerMute {
    fn drop(&mut self) {
        let restored = switch_to(&self.speakers)
            .and_then(|()| pactl(&["unload-module", &self.module]).map(drop));
        if let Err(e) = restored {
            tracing::warn!("could not restore the sound output: {e:#}");
        }
    }
}
