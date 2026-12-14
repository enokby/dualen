//! Discovers Chromecast-protocol receivers on the LAN (every Android TV has
//! one built in) via mDNS, and tells a chosen device to play our HLS stream
//! in its Default Media Receiver. All calls here block.

use anyhow::{anyhow, Context, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent};
use rust_cast::channels::media::{Media, StreamType};
use rust_cast::channels::receiver::CastDeviceApp;
use rust_cast::CastDevice;
use std::net::IpAddr;
use std::time::{Duration, Instant};
use tracing::info;

const GOOGLECAST_SERVICE: &str = "_googlecast._tcp.local.";
pub const CAST_PORT: u16 = 8009;
const DEFAULT_DESTINATION_ID: &str = "receiver-0";
/// Bit of the `ca` TXT record that marks a device with video output.
const CAPABILITY_VIDEO_OUT: u32 = 1;

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub name: String,
    pub ip: IpAddr,
    pub port: u16,
}

/// Returns the Cast devices with a screen seen within the scan window.
pub fn discover(scan_time: Duration) -> Result<Vec<Device>> {
    let mdns = ServiceDaemon::new().context("starting mDNS daemon")?;
    let receiver = mdns.browse(GOOGLECAST_SERVICE).context("browsing for _googlecast._tcp")?;

    let mut found: Vec<Device> = Vec::new();
    let deadline = Instant::now() + scan_time;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Ok(event) = receiver.recv_timeout(remaining) else {
            break; // timed out
        };
        let ServiceEvent::ServiceResolved(info) = event else {
            continue;
        };
        // Skip speakers and speaker groups.
        let capabilities = info.get_property_val_str("ca").and_then(|v| v.parse::<u32>().ok());
        if capabilities.is_some_and(|c| c & CAPABILITY_VIDEO_OUT == 0) {
            continue;
        }
        let Some(ip) = info.get_addresses_v4().into_iter().next().copied() else {
            continue;
        };
        let name = info.get_property_val_str("fn").map(str::to_string).unwrap_or_else(|| {
            info.get_fullname()
                .trim_end_matches(&format!(".{GOOGLECAST_SERVICE}"))
                .to_string()
        });
        let device = Device { name, ip: ip.into(), port: info.get_port() };
        if !found.iter().any(|d| d.ip == device.ip && d.port == device.port) {
            found.push(device);
        }
    }

    // Wait for the daemon to confirm, or it logs an error on exit.
    if let Ok(done) = mdns.shutdown() {
        let _ = done.recv_timeout(Duration::from_secs(1));
    }
    found.sort_by(|a, b| (&a.name, a.ip).cmp(&(&b.name, b.ip)));
    Ok(found)
}

fn connect(device: &Device) -> Result<CastDevice<'static>> {
    let cast = CastDevice::connect_without_host_verification(device.ip.to_string(), device.port)
        .map_err(|e| anyhow!("connecting to {} ({}): {e}", device.name, device.ip))?;
    cast.connection
        .connect(DEFAULT_DESTINATION_ID)
        .map_err(|e| anyhow!("connect(receiver-0): {e}"))?;
    cast.heartbeat.ping().map_err(|e| anyhow!("heartbeat ping: {e}"))?;
    Ok(cast)
}

/// Launches the Default Media Receiver and loads `stream_url` into it.
/// Returns the receiver session id, which [`stop`] needs.
pub fn start(device: &Device, stream_url: &str) -> Result<String> {
    let cast = connect(device)?;
    let app = cast
        .receiver
        .launch_app(&CastDeviceApp::DefaultMediaReceiver)
        .map_err(|e| anyhow!("launching Default Media Receiver: {e}"))?;
    cast.connection
        .connect(app.transport_id.as_str())
        .map_err(|e| anyhow!("connect(app transport): {e}"))?;

    let media = Media {
        content_id: stream_url.to_string(),
        content_type: "application/x-mpegURL".to_string(),
        stream_type: StreamType::Live,
        duration: None,
        metadata: None,
    };
    cast.media
        .load(app.transport_id.as_str(), app.session_id.as_str(), &media)
        .map_err(|e| anyhow!("loading media: {e}"))?;

    info!(device = %device.name, %stream_url, "sent LOAD to Cast device");
    Ok(app.session_id)
}

/// Closes the receiver app on the TV.
pub fn stop(device: &Device, session_id: &str) -> Result<()> {
    connect(device)?
        .receiver
        .stop_app(session_id)
        .map_err(|e| anyhow!("stopping the receiver: {e}"))
}
