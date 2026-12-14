//! Windows: the Graphics Capture API, via the `windows-capture` crate.

use super::{label, Display, Latest, Picture};
use anyhow::{anyhow, Result};
use std::sync::Arc;
use std::time::Duration;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};

pub fn displays() -> Result<Vec<Display>> {
    let primary = Monitor::primary().ok().map(|m| m.as_raw_hmonitor());
    let monitors = Monitor::enumerate().map_err(|e| anyhow!("listing displays: {e}"))?;

    let mut out = Vec::new();
    for (i, m) in monitors.into_iter().enumerate() {
        let id = m.device_name().map_err(|e| anyhow!("display device name: {e}"))?;
        let is_primary = primary == Some(m.as_raw_hmonitor());

        let name = m.name().unwrap_or_default();
        let size = m.width().ok().zip(m.height().ok());
        let label = label(i, &name, size, is_primary);

        out.push(Display { id, label, primary: is_primary });
    }
    Ok(out)
}

struct Handler {
    latest: Latest,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Latest;
    type Error = anyhow::Error;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { latest: ctx.flags })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let (width, height) = (frame.width(), frame.height());
        let mut buffer = frame.buffer()?;
        let data = buffer.as_nopadding_buffer()?.to_vec();
        *self.latest.lock().unwrap() = Some(Arc::new(Picture { format: "bgra", width, height, data }));
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

pub struct Backend {
    control: Option<CaptureControl<Handler, anyhow::Error>>,
}

impl Backend {
    pub fn start(display_id: &str, fps: u32, latest: Latest) -> Result<Self> {
        let monitor = Monitor::enumerate()
            .map_err(|e| anyhow!("listing displays: {e}"))?
            .into_iter()
            .find(|m| m.device_name().is_ok_and(|n| n == display_id))
            .ok_or_else(|| anyhow!("display {display_id} is no longer connected"))?;

        // Older Windows builds reject these settings, so only ask when supported.
        let border = if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
            DrawBorderSettings::WithoutBorder
        } else {
            DrawBorderSettings::Default
        };
        let interval =
            if GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false) {
                MinimumUpdateIntervalSettings::Custom(Duration::from_secs(1) / fps)
            } else {
                MinimumUpdateIntervalSettings::Default
            };

        let settings = Settings::new(
            monitor,
            CursorCaptureSettings::WithCursor,
            border,
            SecondaryWindowSettings::Default,
            interval,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            latest,
        );
        let control = Handler::start_free_threaded(settings)
            .map_err(|e| anyhow!("starting screen capture: {e}"))?;

        Ok(Self { control: Some(control) })
    }

    pub fn first_frame_timeout(&self) -> Duration {
        Duration::from_secs(5)
    }

    pub fn is_finished(&self) -> bool {
        self.control.as_ref().is_none_or(|c| c.is_finished())
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            if let Err(e) = control.stop() {
                tracing::warn!("stopping screen capture: {e}");
            }
        }
    }
}
