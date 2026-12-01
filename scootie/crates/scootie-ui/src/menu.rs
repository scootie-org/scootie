//! The dashboard menu tree + the screen-navigation state machine.
//!
//! Apple/Tesla-minimal rider menu: every row maps to a real, live feature or
//! real live vehicle data — zero dead ends, zero developer clutter, and zero
//! unimplemented capture stubs.
//!
//! Pure: the model holds only its own state and returns what the effectful
//! shell must do ([`Selected`]); it never touches the bus or the display, so
//! navigation is asserted with no renderer (`tests/unit.rs`).

use crate::service::Screen;

/// A row's destination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Descend into another level (`MenuStore::navigateDown` on a submenu).
    Level(&'static str),
    /// Open a full-screen surface (`closeForScreen()` + the screen target).
    Screen(Screen),
    /// Open a screen with a page index (System Info's pages 0..3).
    ScreenPage(Screen, i32),
    /// Run a top-level action.
    Verb(Verb),
}

/// A top-level menu action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// `hop_on_activate` — queue the hop-on engage and close.
    ActivateHopOn,
    /// `stop_navigation` — clear active navigation destination.
    StopNavigation,
    /// `lock_scooter` — push `scooter:state=lock`.
    LockScooter,
    /// `hazard_lights` — push `scooter:blinker=both|off`.
    ToggleHazards,
    /// `switch_map` / `switch_cluster` — the base screen.
    SwitchToMap,
    SwitchToCluster,
    /// Settings ▸ Theme — toggle dark/light (`dashboard.theme`).
    ToggleTheme,
    /// Settings ▸ Backlight — cycle Auto / Low / Medium / High (`dashboard.backlight-mode`).
    CycleBacklight,
    /// Settings ▸ Alarm — toggle `alarm.enabled`.
    ToggleAlarm,
    /// Settings ▸ Updates — trigger `check-now` on MDB & DBC update queues.
    CheckUpdates,
    /// `exit` — close the menu.
    Exit,
}

/// One menu row: its `kind` drives the trailing affordance in `menu.slint`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: &'static str,
    pub title: &'static str,
    pub kind: &'static str,
    pub target: Target,
}

impl Item {
    /// Shared labels and icon keys for the live menu and capture fixtures.
    pub fn presentation(&self) -> (&'static str, &'static str, &'static str) {
        match self.id {
            "hop_on_activate" => ("Hop-on", "Unlock with brakes", "hop"),
            "navigate" => ("Navigate", "Enter destination", "navigation"),
            "stop_navigation" => ("Stop guidance", "Clear destination", "navigation"),
            "switch_map" => ("Map view", "Navigation map", "map"),
            "switch_cluster" => ("Dashboard", "Vehicle status", "cluster"),
            "lock_scooter" => ("Lock scooter", "Secure the scooter", "lock"),
            "hazard_lights" => ("Hazards", "All turn indicators", "hazard"),
            "settings" => ("Settings", "Display and vehicle", "settings"),
            "info" => ("Information", "Vehicle and system", "info"),
            "exit" => ("Close menu", "Return to ride", "exit"),
            "settings_theme" => ("Theme", "Display appearance", "theme"),
            "settings_backlight" => ("Backlight", "Panel brightness", "backlight"),
            "settings_alarm" => ("Alarm", "Motion anti-theft", "alarm"),
            "settings_hop_on" => ("Hop-on", "Brake unlock combo", "hop"),
            "hop_on_learn" => ("Set brake combo", "Record unlock sequence", "hop"),
            "hop_on_info" => ("About Hop-on", "How brake lock works", "hop"),
            "settings_keycards" => ("Keycards", "NFC cards & phones", "keycard"),
            "settings_bluetooth_pin" => ("Bluetooth PIN", "Phone pairing code", "bluetooth"),
            "settings_updates" => ("Updates", "Check for firmware", "update"),
            "info_components" => ("Components", "Firmware versions", "info"),
            "info_connectivity" => ("Connectivity", "Modem & Bluetooth", "bluetooth"),
            "info_batteries" => ("Batteries", "Pack health & charge", "info"),
            "info_maps" => ("Maps", "GPS & offline routing", "map"),
            "faults" => ("Faults", "Active system faults", "hazard"),
            "about" => ("About", "Scootie firmware", "info"),
            _ if matches!(self.target, Target::Level(_)) => (self.title, "", "settings"),
            _ => (self.title, "", "info"),
        }
    }
}

fn row(id: &'static str, title: &'static str, target: Target) -> Item {
    Item {
        id,
        title,
        kind: if matches!(target, Target::Level(_)) {
            "submenu"
        } else {
            "action"
        },
        target,
    }
}

/// The state the tree's static shape depends on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Ctx {
    pub has_combo: bool,
    pub parked: bool,
    pub on_map: bool,
    pub navigating: bool,
}

/// A level's title and rows for `id`.
fn level(id: &'static str, ctx: Ctx) -> (&'static str, Vec<Item>) {
    match id {
        "root" => {
            let mut items = Vec::new();
            if ctx.has_combo {
                items.push(row(
                    "hop_on_activate",
                    "Activate Hop-on",
                    Target::Verb(Verb::ActivateHopOn),
                ));
            }
            if ctx.navigating {
                items.push(row(
                    "stop_navigation",
                    "Stop Navigation",
                    Target::Verb(Verb::StopNavigation),
                ));
            }
            items.push(row(
                "navigate",
                "Navigate",
                Target::Screen(Screen::AddressSelection),
            ));
            if ctx.on_map {
                items.push(row(
                    "switch_cluster",
                    "Switch to Cluster View",
                    Target::Verb(Verb::SwitchToCluster),
                ));
            } else {
                items.push(row(
                    "switch_map",
                    "Switch to Map View",
                    Target::Verb(Verb::SwitchToMap),
                ));
            }
            if ctx.parked {
                items.push(row(
                    "lock_scooter",
                    "Lock Scooter",
                    Target::Verb(Verb::LockScooter),
                ));
            }
            items.push(row(
                "hazard_lights",
                "Toggle Hazard Lights",
                Target::Verb(Verb::ToggleHazards),
            ));
            items.push(row("settings", "Settings", Target::Level("settings")));
            items.push(row("info", "Info", Target::Level("info")));
            items.push(row("exit", "Exit", Target::Verb(Verb::Exit)));
            ("MENU", items)
        }
        "settings" => (
            "SETTINGS",
            vec![
                row("settings_theme", "Theme", Target::Verb(Verb::ToggleTheme)),
                row(
                    "settings_backlight",
                    "Backlight",
                    Target::Verb(Verb::CycleBacklight),
                ),
                row("settings_alarm", "Alarm", Target::Verb(Verb::ToggleAlarm)),
                row("settings_hop_on", "Hop-on", Target::Level("hop_on")),
                row(
                    "settings_keycards",
                    "Keycards",
                    Target::Screen(Screen::KeycardEnroll),
                ),
                row(
                    "settings_bluetooth_pin",
                    "Bluetooth PIN",
                    Target::Screen(Screen::BluetoothPin),
                ),
                row(
                    "settings_updates",
                    "Updates",
                    Target::Verb(Verb::CheckUpdates),
                ),
            ],
        ),
        "hop_on" => (
            "HOP-ON",
            vec![
                row(
                    "hop_on_learn",
                    "Set new combo",
                    Target::Screen(Screen::HopOnLearn),
                ),
                row(
                    "hop_on_info",
                    "About Hop-on",
                    Target::Screen(Screen::HopOnInfo),
                ),
            ],
        ),
        "info" => (
            "INFO",
            vec![
                row(
                    "info_components",
                    "Components",
                    Target::ScreenPage(Screen::SystemInfo, 0),
                ),
                row(
                    "info_connectivity",
                    "Connectivity",
                    Target::ScreenPage(Screen::SystemInfo, 1),
                ),
                row(
                    "info_batteries",
                    "Batteries",
                    Target::ScreenPage(Screen::SystemInfo, 2),
                ),
                row(
                    "info_maps",
                    "Maps",
                    Target::ScreenPage(Screen::SystemInfo, 3),
                ),
                row("faults", "Faults", Target::Screen(Screen::Faults)),
                row("about", "About", Target::Screen(Screen::About)),
            ],
        ),
        _ => ("", Vec::new()),
    }
}

/// One open level: its id, title and selected row.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Open {
    id: &'static str,
    title: &'static str,
    items: Vec<Item>,
    selected: usize,
}

/// The menu and the screen it navigates.
#[derive(Clone, Debug, Default)]
pub struct Menu {
    open: bool,
    stack: Vec<Open>,
    /// Where the menu was when a full-screen page took over, replayed on back.
    resume: Vec<(String, usize)>,
    /// Set when `select` opened a full-screen surface, cleared on return.
    page: Option<Screen>,
    /// Active page index for multi-page screens (`SystemInfo` 0..3).
    page_index: i32,
}

/// What [`Menu::select`] asks the shell to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selected {
    /// Nothing (empty level).
    None,
    /// Descended into a submenu; the visible level changed.
    Descend,
    /// The selection moved (no screen change).
    Moved,
    /// A full-screen surface opened (the caller sets [`Screen`]).
    Screen(Screen),
    /// A verb (the caller performs it).
    Verb(Verb),
    /// Back to the parent level (or the menu closed at the root).
    Back,
    /// The menu closed.
    Close,
}

impl Menu {
    pub fn new() -> Menu {
        Menu::default()
    }

    pub fn open(&self) -> bool {
        self.open
    }

    /// The screen a full-screen page replaced, restored by [`Menu::dismiss_page`].
    pub fn page(&self) -> Option<Screen> {
        self.page
    }

    /// The active page index for multi-page surfaces (`SystemInfo`).
    pub fn page_index(&self) -> i32 {
        self.page_index
    }

    /// Advance the active page index modulo `count` (e.g. left-tap on `SystemInfo`).
    pub fn cycle_page_index(&mut self, count: i32) {
        if count > 0 {
            self.page_index = (self.page_index + 1) % count;
        }
    }

    /// Replace the active page screen while retaining the saved resume stack
    /// (e.g. `HopOnInfo` → `HopOnLearn` when the rider confirms "Start").
    pub fn replace_page(&mut self, screen: Screen) {
        self.page = Some(screen);
    }

    /// Build the tree at the root with the current context.
    pub fn show(&mut self, ctx: Ctx) {
        self.stack.clear();
        self.push_level("root", ctx, 0);
        self.open = true;
    }

    /// Retain the last selection while the view fades out. `show` rebuilds
    /// the root with fresh vehicle conditions the next time it opens.
    pub fn close(&mut self, _ctx: Ctx) {
        self.open = false;
        self.resume.clear();
        self.page = None;
    }

    fn push_level(&mut self, id: &'static str, ctx: Ctx, selected: usize) {
        let (title, items) = level(id, ctx);
        let selected = if items.is_empty() {
            0
        } else {
            selected.min(items.len() - 1)
        };
        self.stack.push(Open {
            id,
            title,
            items,
            selected,
        });
    }

    /// Move the selection to the next row (wraps around).
    pub fn down(&mut self) -> Selected {
        let Some(open) = self.stack.last_mut() else {
            return Selected::None;
        };
        if open.items.is_empty() {
            return Selected::None;
        }
        open.selected = (open.selected + 1) % open.items.len();
        Selected::Moved
    }

    /// Descend into a submenu, open a screen, run a verb, or close at `exit`.
    pub fn select(&mut self, ctx: Ctx) -> Selected {
        let Some(open) = self.stack.last() else {
            return Selected::None;
        };
        let Some(item) = open.items.get(open.selected) else {
            return Selected::None;
        };
        let target = item.target.clone();
        match target {
            Target::Level(id) => {
                self.push_level(id, ctx, 0);
                Selected::Descend
            }
            Target::Screen(s) => {
                self.page = Some(s);
                self.page_index = 0;
                self.save_resume();
                self.open = false;
                Selected::Screen(s)
            }
            Target::ScreenPage(s, page) => {
                self.page = Some(s);
                self.page_index = page;
                self.save_resume();
                self.open = false;
                Selected::Screen(s)
            }
            Target::Verb(v) => {
                if v == Verb::Exit {
                    self.close(ctx);
                    return Selected::Close;
                }
                if matches!(v, Verb::SwitchToMap | Verb::SwitchToCluster | Verb::StopNavigation) {
                    self.close(ctx);
                    return Selected::Verb(v);
                }
                Selected::Verb(v)
            }
        }
    }

    /// Up one level, or close at the root.
    pub fn back(&mut self, ctx: Ctx) -> Selected {
        if self.stack.len() > 1 {
            self.stack.pop();
            Selected::Back
        } else {
            self.close(ctx);
            Selected::Close
        }
    }

    /// A full-screen page is dismissed: reopen the menu where it stood, else
    /// hand back to the cluster.
    pub fn dismiss_page(&mut self, ctx: Ctx) -> Screen {
        self.page = None;
        if !self.resume.is_empty() {
            self.open = true;
            self.restore_resume(ctx);
            Screen::Menu
        } else {
            self.open = false;
            Screen::Cluster
        }
    }

    fn save_resume(&mut self) {
        self.resume = self
            .stack
            .iter()
            .map(|o| (o.id.to_string(), o.selected))
            .collect();
    }

    fn restore_resume(&mut self, ctx: Ctx) {
        let saved = std::mem::take(&mut self.resume);
        self.stack.clear();
        for (id, selected) in saved {
            let id: &'static str = match id.as_str() {
                "root" => "root",
                "settings" => "settings",
                "hop_on" => "hop_on",
                "info" => "info",
                _ => continue,
            };
            self.push_level(id, ctx, selected);
        }
        if self.stack.is_empty() {
            self.push_level("root", ctx, 0);
        }
    }

    // ---------------------------------------------------------- rendering

    pub fn title(&self) -> &str {
        self.stack.last().map(|o| o.title).unwrap_or("MENU")
    }

    pub fn items(&self) -> &[Item] {
        self.stack.last().map(|o| o.items.as_slice()).unwrap_or(&[])
    }

    pub fn selected(&self) -> usize {
        self.stack.last().map(|o| o.selected).unwrap_or(0)
    }

    pub fn parent_title(&self) -> &str {
        if self.stack.len() > 1 {
            self.stack[self.stack.len() - 2].title
        } else {
            ""
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/menu.rs"]
mod tests;
