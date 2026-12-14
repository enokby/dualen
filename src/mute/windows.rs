//! Mutes the PC's speakers while casting, so sound only comes from the TV.

use anyhow::{Context, Result};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};

/// Keeps the default output device muted, and restores it when dropped.
pub struct SpeakerMute {
    volume: IAudioEndpointVolume,
    was_muted: bool,
}

impl SpeakerMute {
    pub fn new() -> Result<Self> {
        unsafe {
            // Fails harmlessly if this thread already initialised COM.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let volume: IAudioEndpointVolume = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("no default output device")?
                .Activate(CLSCTX_ALL, None)?;
            let was_muted = volume.GetMute()?.as_bool();
            volume.SetMute(true, std::ptr::null())?;
            Ok(Self { volume, was_muted })
        }
    }
}

impl Drop for SpeakerMute {
    fn drop(&mut self) {
        if let Err(e) = unsafe { self.volume.SetMute(self.was_muted, std::ptr::null()) } {
            tracing::warn!("could not restore the speaker mute state: {e}");
        }
    }
}
