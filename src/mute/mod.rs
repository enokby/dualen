//! Silences the computer's speakers while casting, so sound only comes from
//! the TV. `SpeakerMute::new` silences them; dropping the value restores.

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::SpeakerMute;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{remove_leftover, SpeakerMute};

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::SpeakerMute;
