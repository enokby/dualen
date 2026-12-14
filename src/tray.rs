//! Tray icon. Clicking it lists the displays connected to this PC, and each
//! display lists the TVs it can be cast to.
//!
//! The UI thread only draws the menu. Casting and network scans block, so they
//! run on their own threads and report back through the event loop.

use crate::cast::{self, Device};
use crate::session::{Options, Session};
use crate::video::{self, Display};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::time::Duration;
use tao::event::{Event, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{Icon, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const STOP: &str = "stop";
const RESCAN: &str = "rescan";
const OPEN_LOG: &str = "open-log";
const QUIT: &str = "quit";

enum Command {
    Cast(Display, Device),
    Stop,
    Quit,
}

#[derive(Clone, PartialEq)]
enum Status {
    Idle,
    Starting(String),
    Casting(String),
}

enum UserEvent {
    Menu(MenuId),
    Clicked,
    Displays(Vec<Display>),
    /// `None` while the first scan is still running.
    Devices(Vec<Device>),
    Status(Status),
    WorkerDone,
}

#[derive(Default)]
struct State {
    displays: Vec<Display>,
    devices: Option<Vec<Device>>,
    status: Option<Status>,
}

/// Runs the tray application. Does not return until the user quits.
pub fn run(options: Options, fixed_device: Option<Device>) -> Result<()> {
    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    // A menu-bar app: no Dock icon.
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }

    let proxy = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
        let _ = proxy.send_event(UserEvent::Menu(e.id));
    })));
    let proxy = event_loop.create_proxy();
    TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
        if let TrayIconEvent::Click { button_state: MouseButtonState::Up, .. } = e {
            let _ = proxy.send_event(UserEvent::Clicked);
        }
    }));

    let log_path = options.ffmpeg_log.clone();
    let (commands, command_rx) = mpsc::channel();
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || worker(options, command_rx, proxy));

    let (rescan, rescan_rx) = mpsc::channel();
    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || scan_devices(fixed_device, rescan_rx, proxy));

    let proxy = event_loop.create_proxy();
    std::thread::spawn(move || watch_displays(proxy));

    let mut state = State { status: Some(Status::Idle), ..State::default() };
    let mut choices: HashMap<MenuId, (Display, Device)> = HashMap::new();
    let mut tray: Option<TrayIcon> = None;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let mut redraw = false;

        match event {
            // The tray icon must be created once the event loop is running.
            Event::NewEvents(StartCause::Init) => {
                match TrayIconBuilder::new().with_menu_on_left_click(true).build() {
                    Ok(icon) => tray = Some(icon),
                    Err(e) => {
                        show_error(format!("Could not create the tray icon: {e}"));
                        *control_flow = ControlFlow::Exit;
                    }
                }
                redraw = true;
            }
            Event::UserEvent(UserEvent::Displays(displays)) => {
                state.displays = displays;
                redraw = true;
            }
            Event::UserEvent(UserEvent::Devices(devices)) => {
                redraw = state.devices.as_ref() != Some(&devices);
                state.devices = Some(devices);
            }
            Event::UserEvent(UserEvent::Status(status)) => {
                state.status = Some(status);
                redraw = true;
            }
            Event::UserEvent(UserEvent::Clicked) => {
                let _ = rescan.send(());
            }
            Event::UserEvent(UserEvent::Menu(id)) => match id.0.as_str() {
                STOP => {
                    let _ = commands.send(Command::Stop);
                }
                RESCAN => {
                    let _ = rescan.send(());
                }
                OPEN_LOG => {
                    if let Some(path) = &log_path {
                        open_file(path);
                    }
                }
                QUIT => {
                    // Exit once the worker has stopped the TV and ffmpeg.
                    tray = None;
                    let _ = commands.send(Command::Quit);
                }
                _ => {
                    if let Some((display, device)) = choices.get(&id) {
                        let _ = commands.send(Command::Cast(display.clone(), device.clone()));
                    }
                }
            },
            Event::UserEvent(UserEvent::WorkerDone) => *control_flow = ControlFlow::Exit,
            _ => {}
        }

        if redraw {
            if let Some(tray) = &tray {
                if let Err(e) = draw(tray, &state, &mut choices) {
                    tracing::error!("updating the tray menu: {e:#}");
                }
            }
        }
    })
}

/// Menu text treats `&` as a mnemonic marker.
fn escape(text: &str) -> String {
    text.replace('&', "&&")
}

fn draw(
    tray: &TrayIcon,
    state: &State,
    choices: &mut HashMap<MenuId, (Display, Device)>,
) -> Result<()> {
    let status = state.status.as_ref().unwrap_or(&Status::Idle);
    let (text, busy) = match status {
        Status::Idle => ("Not casting".to_string(), false),
        Status::Starting(what) => (format!("Connecting: {what}"), true),
        Status::Casting(what) => (format!("Casting: {what}"), true),
    };

    choices.clear();
    let menu = Menu::new();
    menu.append(&MenuItem::new(escape(&text), false, None))?;
    menu.append(&PredefinedMenuItem::separator())?;

    if state.displays.is_empty() {
        menu.append(&MenuItem::new("No display found", false, None))?;
    }
    for (i, display) in state.displays.iter().enumerate() {
        let submenu = Submenu::new(escape(&format!("Cast {}", display.label)), true);
        match &state.devices {
            None => submenu.append(&MenuItem::new("Searching for TVs...", false, None))?,
            Some(devices) if devices.is_empty() => {
                submenu.append(&MenuItem::new("No TVs found", false, None))?
            }
            Some(devices) => {
                for (j, device) in devices.iter().enumerate() {
                    let id = MenuId::new(format!("cast-{i}-{j}"));
                    let label = escape(&format!("to {} ({})", device.name, device.ip));
                    submenu.append(&MenuItem::with_id(id.clone(), label, true, None))?;
                    choices.insert(id, (display.clone(), device.clone()));
                }
            }
        }
        menu.append(&submenu)?;
    }

    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&MenuItem::with_id(STOP, "Stop casting", busy, None))?;
    menu.append(&MenuItem::with_id(RESCAN, "Search for TVs again", true, None))?;
    menu.append(&MenuItem::with_id(OPEN_LOG, "Open log", true, None))?;
    menu.append(&MenuItem::with_id(QUIT, "Quit", true, None))?;

    tray.set_menu(Some(Box::new(menu)));
    // Windows truncates long tooltips.
    let tooltip: String = format!("Dualen - {text}").chars().take(120).collect();
    tray.set_tooltip(Some(tooltip))?;
    tray.set_icon(Some(icon(busy)?))?;
    Ok(())
}

/// The app icon; its artwork turns green while casting.
fn icon(active: bool) -> Result<Icon> {
    const SIZE: u32 = 64;
    let rgba: &[u8] = if active {
        include_bytes!("../assets/tray-active.rgba")
    } else {
        include_bytes!("../assets/tray-idle.rgba")
    };
    Icon::from_rgba(rgba.to_vec(), SIZE, SIZE).context("building the tray icon")
}

fn open_file(path: &std::path::Path) {
    let program = if cfg!(windows) {
        "notepad"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let opened = std::process::Command::new(program)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Err(e) = opened {
        tracing::warn!("could not open {}: {e}", path.display());
    }
}

fn show_error(message: String) {
    tracing::error!("{message}");
    // On its own thread so it does not block the caller.
    std::thread::spawn(move || message_box(&message));
}

#[cfg(windows)]
fn message_box(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, title) = (wide(message), wide("Dualen"));
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

#[cfg(target_os = "macos")]
fn message_box(message: &str) {
    // The text is passed as an argument, so it needs no quoting.
    let script = "on run argv\ndisplay alert \"Dualen\" message (item 1 of argv)\nend run";
    let _ = std::process::Command::new("osascript").args(["-e", script, message]).status();
}

#[cfg(target_os = "linux")]
fn message_box(message: &str) {
    // A desktop notification; the message is in the log either way.
    let _ = std::process::Command::new("notify-send").args(["Dualen", message]).status();
}

/// Owns the current cast session.
fn worker(options: Options, commands: Receiver<Command>, ui: EventLoopProxy<UserEvent>) {
    let status = |s: Status| {
        let _ = ui.send_event(UserEvent::Status(s));
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => return show_error(format!("Could not start: {e}")),
    };
    let mut session: Option<Session> = None;

    loop {
        match commands.recv_timeout(Duration::from_secs(1)) {
            Ok(Command::Cast(display, device)) => {
                session = None; // stop the previous cast first
                let what = format!("{} to {}", display.label, device.name);
                status(Status::Starting(what.clone()));
                match Session::start(&runtime, &display.id, &device, &options) {
                    Ok(new) => {
                        let note = if new.is_delayed() { " (delayed mode)" } else { "" };
                        session = Some(new);
                        status(Status::Casting(format!("{what}{note}")));
                    }
                    Err(e) => {
                        status(Status::Idle);
                        show_error(format!("Could not cast {what}.\n\n{e:#}"));
                    }
                }
            }
            Ok(Command::Stop) => {
                session = None;
                status(Status::Idle);
            }
            Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(Err(e)) = session.as_mut().map(Session::check) {
                    session = None;
                    status(Status::Idle);
                    show_error(format!("Casting stopped: {e:#}"));
                }
            }
        }
    }

    drop(session);
    let _ = ui.send_event(UserEvent::WorkerDone);
}

/// Scans for TVs at start-up, every 30 seconds, and on request.
fn scan_devices(fixed: Option<Device>, rescan: Receiver<()>, ui: EventLoopProxy<UserEvent>) {
    loop {
        let mut devices = cast::discover(Duration::from_secs(4)).unwrap_or_else(|e| {
            tracing::warn!("searching for TVs: {e:#}");
            Vec::new()
        });
        if let Some(fixed) = &fixed {
            devices.retain(|d| d.ip != fixed.ip);
            devices.insert(0, fixed.clone());
        }
        if ui.send_event(UserEvent::Devices(devices)).is_err() {
            return;
        }
        // Requests that arrived during the scan are already answered.
        while rescan.try_recv().is_ok() {}
        if rescan.recv_timeout(Duration::from_secs(30)) == Err(RecvTimeoutError::Disconnected) {
            return;
        }
    }
}

/// Reports screens being plugged in, unplugged or reconfigured.
fn watch_displays(ui: EventLoopProxy<UserEvent>) {
    let mut known: Option<Vec<Display>> = None;
    loop {
        match video::displays() {
            Ok(displays) if known.as_ref() != Some(&displays) => {
                known = Some(displays.clone());
                if ui.send_event(UserEvent::Displays(displays)).is_err() {
                    return;
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("{e:#}"),
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}
