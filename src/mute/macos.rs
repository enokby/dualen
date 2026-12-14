//! macOS: mute through AppleScript.

use anyhow::{bail, Context, Result};
use std::process::Command;

fn osascript(script: &str) -> Result<String> {
    let output = Command::new("osascript")
        .args(["-e", script])
        .output()
        .context("running osascript")?;
    if !output.status.success() {
        bail!("osascript failed: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub struct SpeakerMute {
    was_muted: bool,
}

impl SpeakerMute {
    pub fn new() -> Result<Self> {
        let was_muted = osascript("output muted of (get volume settings)")? == "true";
        osascript("set volume output muted true")?;
        Ok(Self { was_muted })
    }
}

impl Drop for SpeakerMute {
    fn drop(&mut self) {
        if let Err(e) = osascript(&format!("set volume output muted {}", self.was_muted)) {
            tracing::warn!("could not restore the speaker mute state: {e:#}");
        }
    }
}
