//! The control connection of a mirroring session: launch the receiver on the
//! TV, exchange OFFER/ANSWER, keep the connection alive, stop the receiver.

use crate::cast::Device;
use anyhow::{anyhow, bail, Context, Result};
use rust_cast::message_manager::{CastMessage, CastMessagePayload, MessageManager};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Google's mirroring receiver (audio + video).
const MIRRORING_APP: &str = "0F5096E8";
const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_WEBRTC: &str = "urn:x-cast:com.google.cast.webrtc";
const PLATFORM: &str = "receiver-0";

/// The TV is reachable but does not do mirroring.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the TV refused mirroring: {}", self.0)
    }
}

impl std::error::Error for Refused {}

struct Link {
    messages: MessageManager<StreamOwned<ClientConnection, TcpStream>>,
}

impl Link {
    #[allow(deprecated)] // the replacement needs a crypto provider picked by hand
    fn connect(device: &Device) -> Result<Self> {
        let config = ClientConfig::builder()
            .dangerous()
            // Cast devices present self-signed certificates.
            .with_custom_certificate_verifier(Arc::new(rust_cast::NoCertificateVerification))
            .with_no_client_auth();
        let tcp = TcpStream::connect_timeout(
            &(device.ip, device.port).into(),
            Duration::from_secs(5),
        )
        .with_context(|| format!("connecting to {} ({})", device.name, device.ip))?;
        // Short, so callers regain control; see `receive`.
        tcp.set_read_timeout(Some(Duration::from_secs(1)))?;
        let tls = ClientConnection::new(Arc::new(config), ServerName::from(device.ip))?;
        Ok(Self { messages: MessageManager::new(StreamOwned::new(tls, tcp)) })
    }

    fn send(&self, namespace: &str, destination: &str, payload: Value) -> Result<()> {
        self.messages
            .send(CastMessage {
                namespace: namespace.into(),
                source: "sender-0".into(),
                destination: destination.into(),
                payload: CastMessagePayload::String(payload.to_string()),
            })
            .map_err(|e| anyhow!("sending to the TV: {e}"))
    }

    /// The next message other than a heartbeat (those are answered here), or
    /// `None` if there was none within the read timeout.
    fn receive(&self) -> Result<Option<(String, Value)>> {
        let message = match self.messages.receive() {
            Ok(message) => message,
            Err(rust_cast::errors::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                return Ok(None)
            }
            Err(e) => bail!("reading from the TV: {e}"),
        };
        let CastMessagePayload::String(text) = message.payload else {
            return Ok(None);
        };
        let value: Value = serde_json::from_str(&text)?;
        if message.namespace == NS_HEARTBEAT {
            if value["type"] == "PING" {
                self.send(NS_HEARTBEAT, &message.source, json!({"type": "PONG"}))?;
            }
            return Ok(None);
        }
        Ok(Some((message.namespace, value)))
    }

    fn wait_for<T>(&self, mut pick: impl FnMut(&str, &Value) -> Result<Option<T>>) -> Result<T> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if let Some((namespace, value)) = self.receive()? {
                if let Some(found) = pick(&namespace, &value)? {
                    return Ok(found);
                }
            }
        }
        Err(Refused("no answer in time".into()).into())
    }
}

/// The running receiver app: its transport and session ids.
struct App {
    transport: String,
    session: String,
}

fn find_app(status: &Value) -> Option<&Value> {
    status["status"]["applications"].as_array()?.iter().find(|a| a["appId"] == MIRRORING_APP)
}

fn launch(link: &Link) -> Result<App> {
    link.send(NS_CONNECTION, PLATFORM, json!({"type": "CONNECT"}))?;
    link.send(
        NS_RECEIVER,
        PLATFORM,
        json!({"type": "LAUNCH", "appId": MIRRORING_APP, "requestId": 1}),
    )?;
    link.wait_for(|_, v| {
        if v["type"] == "LAUNCH_ERROR" {
            return Err(Refused(v.to_string()).into());
        }
        Ok(find_app(v).and_then(|a| {
            Some(App {
                transport: a["transportId"].as_str()?.to_string(),
                session: a["sessionId"].as_str()?.to_string(),
            })
        }))
    })
}

fn negotiate(link: &Link, app: &App, offer: &Value) -> Result<Value> {
    link.send(NS_CONNECTION, &app.transport, json!({"type": "CONNECT"}))?;
    link.send(
        NS_WEBRTC,
        &app.transport,
        json!({"type": "OFFER", "seqNum": 1, "offer": offer}),
    )?;
    let answer = link.wait_for(|namespace, v| {
        Ok((namespace == NS_WEBRTC && v["type"] == "ANSWER").then(|| v.clone()))
    })?;
    if answer["result"] != "ok" {
        return Err(Refused(answer.to_string()).into());
    }
    Ok(answer["answer"].clone())
}

/// Returns when asked to stop, or with `true` when the TV ended the session.
fn keep_alive(link: &Link, app: &App, stop: &AtomicBool) -> Result<bool> {
    let mut last_ping = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        if last_ping.elapsed() > Duration::from_secs(5) {
            link.send(NS_HEARTBEAT, PLATFORM, json!({"type": "PING"}))?;
            last_ping = Instant::now();
        }
        let Some((_, v)) = link.receive()? else {
            continue;
        };
        let replaced = v["type"] == "RECEIVER_STATUS"
            && find_app(&v).is_none_or(|a| a["sessionId"] != app.session.as_str());
        if v["type"] == "CLOSE" || replaced {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A negotiated session. Dropping it closes the receiver on the TV.
pub struct Control {
    stop: Arc<AtomicBool>,
    ended: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Control {
    /// Launches the receiver and returns the TV's answer to `offer`.
    pub fn start(device: &Device, offer: Value) -> Result<(Self, Value)> {
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let (answer_tx, answer_rx) = mpsc::channel();

        // The connection stays on this one thread for its whole life.
        let thread = std::thread::spawn({
            let (device, stop, ended) = (device.clone(), stop.clone(), ended.clone());
            move || {
                let opened = (|| {
                    let link = Link::connect(&device)?;
                    let app = launch(&link)?;
                    Ok::<_, anyhow::Error>((link, app))
                })();
                let (link, app) = match opened {
                    Ok(opened) => opened,
                    Err(e) => return drop(answer_tx.send(Err(e))),
                };

                let negotiated = negotiate(&link, &app, &offer);
                let accepted = negotiated.is_ok();
                let _ = answer_tx.send(negotiated);

                if accepted {
                    match keep_alive(&link, &app, &stop) {
                        Ok(false) => {}
                        Ok(true) => return ended.store(true, Ordering::Relaxed),
                        Err(e) => {
                            tracing::warn!("control connection lost: {e:#}");
                            return ended.store(true, Ordering::Relaxed);
                        }
                    }
                }
                let stopped = link.send(
                    NS_RECEIVER,
                    PLATFORM,
                    json!({"type": "STOP", "sessionId": app.session, "requestId": 2}),
                );
                if let Err(e) = stopped {
                    tracing::warn!("{e:#}");
                }
                // Give the message time to leave before the socket closes.
                let _ = link.receive();
            }
        });

        let mut control = Self { stop, ended, thread: Some(thread) };
        match answer_rx.recv() {
            Ok(Ok(answer)) => Ok((control, answer)),
            Ok(Err(e)) => {
                control.close();
                Err(e)
            }
            Err(_) => Err(anyhow!("the control thread stopped unexpectedly")),
        }
    }

    pub fn ended_by_tv(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    fn close(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Control {
    fn drop(&mut self) {
        self.close();
    }
}
