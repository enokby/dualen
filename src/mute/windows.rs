//! Mutes the PC's speakers while casting, so sound only comes from the TV.

use anyhow::{Context, Result};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

fn default_output() -> Result<IMMDevice> {
    unsafe {
        // Fails harmlessly if this thread already initialised COM.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        devices.GetDefaultAudioEndpoint(eRender, eConsole).context("no default output device")
    }
}

fn id_of(device: &IMMDevice) -> Result<String> {
    unsafe {
        let raw = device.GetId()?;
        let id = raw.to_string();
        CoTaskMemFree(Some(raw.0 as *const _));
        Ok(id?)
    }
}

/// Keeps the default output device muted, and restores it when dropped.
pub struct SpeakerMute {
    id: String,
    volume: IAudioEndpointVolume,
    was_muted: bool,
}

impl SpeakerMute {
    pub fn new() -> Result<Self> {
        let device = default_output()?;
        let id = id_of(&device)?;
        unsafe {
            let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None)?;
            let was_muted = volume.GetMute()?.as_bool();
            volume.SetMute(true, std::ptr::null())?;
            Ok(Self { id, volume, was_muted })
        }
    }

    /// Call regularly. When another output is selected, mutes that one and
    /// restores the previous one.
    pub fn follow(&mut self) {
        if !default_output().and_then(|d| id_of(&d)).is_ok_and(|id| id != self.id) {
            return;
        }
        match Self::new() {
            // Replacing the old value restores its device.
            Ok(new) => *self = new,
            Err(e) => tracing::warn!("could not silence the new output: {e:#}"),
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
