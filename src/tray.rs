//! KDE StatusNotifier tray integration.

use std::sync::LazyLock;
use std::sync::mpsc::Sender;

use anyhow::{Result, anyhow};
use ksni::blocking::{Handle, TrayMethods};
use ksni::menu::{MenuItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{Icon, Status, ToolTip, Tray};

use crate::{Action, State};

const APP_ID: &str = "elgato-virtualcam";
const APP_TITLE: &str = "Elgato Facecam";
const ICON_SIZE: i32 = 32;

const READY_COLOR: [u8; 3] = [127, 140, 141];
const STARTING_COLOR: [u8; 3] = [246, 116, 0];
const STREAMING_COLOR: [u8; 3] = [39, 174, 96];
const ERROR_COLOR: [u8; 3] = [218, 68, 83];

static ICONS: LazyLock<[Icon; 4]> = LazyLock::new(|| {
    [
        render_camera(READY_COLOR),
        render_camera(STARTING_COLOR),
        render_camera(STREAMING_COLOR),
        render_camera(ERROR_COLOR),
    ]
});

pub(crate) struct TrayHandle {
    handle: Handle<TrayIcon>,
}

impl TrayHandle {
    pub fn modes(&self, modes: Vec<crate::camera::Mode>, video: &crate::config::Video) {
        self.handle.update(move |tray| {
            tray.selected = modes.iter().position(|m| m.matches(video));
            tray.modes = modes;
        });
    }

    pub fn select(&self, mode: crate::camera::Mode) {
        self.handle
            .update(|tray| tray.selected = tray.modes.iter().position(|m| *m == mode));
    }

    pub(crate) fn update(&self, state: State, message: &str, wanted: bool) {
        let _ = self.handle.update(|tray: &mut TrayIcon| {
            tray.state = state;
            tray.wanted = wanted;
            tray.message.clear();
            tray.message.push_str(message);
        });
    }
}

pub(crate) fn spawn(tx: Sender<Action>) -> Result<TrayHandle> {
    let tray = TrayIcon {
        tx,
        state: State::Ready,
        message: String::new(),
        wanted: false,
        modes: Vec::new(),
        selected: None,
    };
    let handle = tray
        .assume_sni_available(true)
        .spawn()
        .map_err(|err| anyhow!("could not start status notifier tray: {err}"))?;
    Ok(TrayHandle { handle })
}

struct TrayIcon {
    tx: Sender<Action>,
    modes: Vec<crate::camera::Mode>,
    selected: Option<usize>,
    state: State,
    message: String,
    wanted: bool,
}

impl TrayIcon {
    fn send(&self, action: Action) {
        let _ = self.tx.send(action);
    }
}

impl Tray for TrayIcon {
    fn id(&self) -> String {
        APP_ID.to_owned()
    }

    fn title(&self) -> String {
        APP_TITLE.to_owned()
    }

    fn status(&self) -> Status {
        if self.state == State::Error {
            Status::NeedsAttention
        } else {
            Status::Active
        }
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![ICONS[state_index(self.state)].clone()]
    }

    fn tool_tip(&self) -> ToolTip {
        let description = if self.message.trim().is_empty() {
            state_description(self.state).to_owned()
        } else {
            self.message.clone()
        };
        ToolTip {
            title: format!("{APP_TITLE} — {}", state_label(self.state)),
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(Action::Toggle);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let (toggle_label, toggle_icon) = if self.wanted {
            ("Stop Camera", "media-playback-stop")
        } else {
            ("Start Camera", "media-playback-start")
        };
        let refresh_label = if self.state == State::Error {
            "Retry"
        } else {
            "Refresh"
        };

        vec![
            StandardItem {
                label: "Open Facecam".into(),
                icon_name: "elgato-facecam".into(),
                activate: Box::new(|_| {
                    std::thread::spawn(|| {
                        // The tray handles signals on a dedicated thread. A separate
                        // window must not inherit its blocked termination signals.
                        if let Err(err) = nix::sys::signal::SigSet::empty().thread_set_mask() {
                            eprintln!("Cannot restore panel signal mask: {err}");
                            return;
                        }
                        let result = std::env::current_exe().and_then(|bin| {
                            std::process::Command::new(bin.with_file_name("elgato-facecam")).status()
                        });
                        if !matches!(result, Ok(status) if status.success()) {
                            eprintln!("Opening Facecam failed: {result:?}");
                            let _ = std::process::Command::new("notify-send")
                                .args(["Elgato Facecam", "Cannot open the control panel. Check the desktop installation."])
                                .status();
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: toggle_label.to_owned(),
                icon_name: toggle_icon.to_owned(),
                activate: Box::new(|tray: &mut Self| tray.send(Action::Toggle)),
                ..Default::default()
            }
            .into(),
            SubMenu {
                label: self
                    .selected
                    .map(|i| format!("Video: {}", self.modes[i]))
                    .unwrap_or_else(|| "Resolution & frame rate".into()),
                enabled: !self.modes.is_empty(),
                submenu: vec![
                    RadioGroup {
                        selected: self.selected.unwrap_or(usize::MAX),
                        options: self
                            .modes
                            .iter()
                            .map(|mode| RadioItem {
                                label: mode.to_string(),
                                ..Default::default()
                            })
                            .collect(),
                        select: Box::new(|tray: &mut Self, index| {
                            if let Some(mode) = tray.modes.get(index) {
                                tray.send(Action::Select(*mode));
                            }
                        }),
                    }
                    .into(),
                ],
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: refresh_label.to_owned(),
                icon_name: "view-refresh".to_owned(),
                activate: Box::new(|tray: &mut Self| tray.send(Action::Refresh)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".to_owned(),
                icon_name: "application-exit".to_owned(),
                activate: Box::new(|tray: &mut Self| tray.send(Action::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        // Keep the service alive; ksni re-registers when the watcher returns.
        true
    }
}

fn state_index(state: State) -> usize {
    match state {
        State::Ready => 0,
        State::Starting => 1,
        State::Streaming => 2,
        State::Error => 3,
    }
}

fn state_label(state: State) -> &'static str {
    match state {
        State::Ready => "Ready",
        State::Starting => "Starting",
        State::Streaming => "Streaming",
        State::Error => "Error",
    }
}

fn state_description(state: State) -> &'static str {
    match state {
        State::Ready => "Camera is ready.",
        State::Starting => "Starting camera...",
        State::Streaming => "Camera is streaming.",
        State::Error => "Camera error.",
    }
}

fn render_camera(rgb: [u8; 3]) -> Icon {
    let mut data = Vec::with_capacity((ICON_SIZE * ICON_SIZE * 4) as usize);
    for y in 0..ICON_SIZE {
        for x in 0..ICON_SIZE {
            let alpha = (camera_coverage(x as f32 + 0.5, y as f32 + 0.5) * 255.0).round() as u8;
            data.extend_from_slice(&[alpha, rgb[0], rgb[1], rgb[2]]);
        }
    }
    Icon {
        width: ICON_SIZE,
        height: ICON_SIZE,
        data,
    }
}

fn camera_coverage(x: f32, y: f32) -> f32 {
    let body = rounded_box_sdf(x, y, 16.0, 18.0, 13.0, 9.0, 3.0);
    let viewfinder = rounded_box_sdf(x, y, 16.0, 9.0, 5.5, 3.5, 1.8);
    let outer = body.min(viewfinder);

    let lens_outer = circle_sdf(x, y, 16.0, 18.0, 4.6);
    let lens_inner = circle_sdf(x, y, 16.0, 18.0, 2.6);
    let lens_gap = lens_outer.max(-lens_inner);

    coverage(outer.max(-lens_gap))
}

fn coverage(signed_distance: f32) -> f32 {
    (0.5 - signed_distance).clamp(0.0, 1.0)
}

fn rounded_box_sdf(
    x: f32,
    y: f32,
    center_x: f32,
    center_y: f32,
    half_width: f32,
    half_height: f32,
    radius: f32,
) -> f32 {
    let qx = (x - center_x).abs() - (half_width - radius);
    let qy = (y - center_y).abs() - (half_height - radius);
    let outside_x = qx.max(0.0);
    let outside_y = qy.max(0.0);
    (outside_x * outside_x + outside_y * outside_y).sqrt() + qx.max(qy).min(0.0) - radius
}

fn circle_sdf(x: f32, y: f32, center_x: f32, center_y: f32, radius: f32) -> f32 {
    let dx = x - center_x;
    let dy = y - center_y;
    (dx * dx + dy * dy).sqrt() - radius
}
