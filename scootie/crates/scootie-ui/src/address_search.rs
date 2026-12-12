//! Pure handlebar-driven offline address search state machine.
//!
//! Driven exclusively by the scooter's brake levers (`left:tap` = next option,
//! `right:tap` = pick/confirm, `left:long-tap` = delete/back/exit), backed by
//! [`crate::geocoder::Geocoder`]. Degrades cleanly to [`Phase::Unavailable`]
//! when no `.scootiemap` bundle is mounted.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::geocoder::{Geocoder, HouseMatch, PlaceMatch, StreetMatch};
use crate::routing::LatLng;

/// Auto-switch from letter carousel to scrollable list when matches drop to this count.
pub const MAX_LIST_ITEMS: usize = 8;
/// Auto-switch from digit narrowing to scrollable house list at this count.
pub const HOUSE_LIST_THRESHOLD: usize = 10;

/// Current step in the address selection flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Unavailable,
    CityLetters,
    CityList,
    StreetLetters,
    StreetList,
    HouseDigits,
    HouseList,
    Confirm,
}

/// Effect returned by [`AddressSearch`] input handlers.
#[derive(Clone, Debug, PartialEq)]
pub enum AddressAction {
    None,
    Close,
    StartNavigation { lat: f64, lon: f64, label: String },
}

/// One row displayed in list phases (`CityList`, `StreetList`, `HouseList`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressListItem {
    pub label: String,
    pub subtitle: String,
}

/// Snapshot projected into Slint `AddressSelectionScreen`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddressView {
    /// `"unavailable"`, `"chars"`, `"list"`, or `"confirm"`.
    pub mode: &'static str,
    pub eyebrow: String,
    pub title: String,
    pub prefix: String,
    pub match_hint: String,
    pub chars: Vec<String>,
    pub char_index: usize,
    pub items: Vec<AddressListItem>,
    pub list_index: usize,
    pub confirm_primary: String,
    pub confirm_secondary: String,
    pub confirm_distance: String,
    pub error: String,
}

impl Default for AddressView {
    fn default() -> Self {
        Self {
            mode: "unavailable",
            eyebrow: "DESTINATION".into(),
            title: "Destination".into(),
            prefix: String::new(),
            match_hint: String::new(),
            chars: Vec::new(),
            char_index: 0,
            items: Vec::new(),
            list_index: 0,
            confirm_primary: String::new(),
            confirm_secondary: String::new(),
            confirm_distance: String::new(),
            error: "No map pack installed.".into(),
        }
    }
}

/// Handlebar-operated offline address picker.
#[derive(Clone)]
pub struct AddressSearch {
    geocoder: Option<Arc<Geocoder>>,
    phase: Phase,
    city_prefix: String,
    street_prefix: String,
    house_prefix: String,
    valid_chars: Vec<char>,
    char_index: usize,
    city_items: Vec<PlaceMatch>,
    street_items: Vec<StreetMatch>,
    all_houses: Vec<HouseMatch>,
    filtered_houses: Vec<HouseMatch>,
    list_index: usize,
    selected_city: Option<PlaceMatch>,
    selected_street: Option<StreetMatch>,
    selected_house: Option<HouseMatch>,
    dest_lat: f64,
    dest_lon: f64,
    dest_label: String,
}

impl Default for AddressSearch {
    fn default() -> Self {
        Self::new(None)
    }
}

impl AddressSearch {
    pub fn new(geocoder: Option<Arc<Geocoder>>) -> Self {
        let mut s = Self {
            geocoder,
            phase: Phase::Unavailable,
            city_prefix: String::new(),
            street_prefix: String::new(),
            house_prefix: String::new(),
            valid_chars: Vec::new(),
            char_index: 0,
            city_items: Vec::new(),
            street_items: Vec::new(),
            all_houses: Vec::new(),
            filtered_houses: Vec::new(),
            list_index: 0,
            selected_city: None,
            selected_street: None,
            selected_house: None,
            dest_lat: 0.0,
            dest_lon: 0.0,
            dest_label: String::new(),
        };
        s.reset();
        s
    }

    pub fn set_geocoder(&mut self, geocoder: Option<Arc<Geocoder>>) {
        self.geocoder = geocoder;
        self.reset();
    }

    pub fn has_geocoder(&self) -> bool {
        self.geocoder.is_some()
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// Reset to the initial step (`CityLetters`, or `CityList` if ≤ 8 cities, or `Unavailable`).
    pub fn reset(&mut self) {
        self.city_prefix.clear();
        self.street_prefix.clear();
        self.house_prefix.clear();
        self.valid_chars.clear();
        self.char_index = 0;
        self.city_items.clear();
        self.street_items.clear();
        self.all_houses.clear();
        self.filtered_houses.clear();
        self.list_index = 0;
        self.selected_city = None;
        self.selected_street = None;
        self.selected_house = None;
        self.dest_label.clear();

        let Some(ref gc) = self.geocoder else {
            self.phase = Phase::Unavailable;
            return;
        };
        if gc.place_count() == 0 {
            self.phase = Phase::Unavailable;
            return;
        }
        if gc.city_match_count("", MAX_LIST_ITEMS + 1) <= MAX_LIST_ITEMS {
            self.enter_city_list(false);
        } else {
            self.enter_city_letters(String::new(), true);
        }
    }

    /// Left brake tap: cycle highlighted letter/digit or list row.
    pub fn on_left_tap(&mut self) {
        match self.phase {
            Phase::CityLetters | Phase::StreetLetters | Phase::HouseDigits => {
                if !self.valid_chars.is_empty() {
                    self.char_index = (self.char_index + 1) % self.valid_chars.len();
                }
            }
            Phase::CityList => {
                if !self.city_items.is_empty() {
                    self.list_index = (self.list_index + 1) % self.city_items.len();
                }
            }
            Phase::StreetList => {
                if !self.street_items.is_empty() {
                    self.list_index = (self.list_index + 1) % self.street_items.len();
                }
            }
            Phase::HouseList => {
                // Row 0 is "Street center", followed by filtered_houses.
                let total = 1 + self.filtered_houses.len();
                self.list_index = (self.list_index + 1) % total;
            }
            Phase::Confirm | Phase::Unavailable => {}
        }
    }

    /// Right brake tap: pick highlighted character/item, or start navigation on Confirm.
    pub fn on_right_tap(&mut self) -> AddressAction {
        match self.phase {
            Phase::Unavailable => AddressAction::Close,
            Phase::CityLetters => {
                if let Some(&ch) = self.valid_chars.get(self.char_index) {
                    let mut next = self.city_prefix.clone();
                    next.push(ch);
                    self.advance_city_prefix(next);
                }
                AddressAction::None
            }
            Phase::CityList => {
                if let Some(city) = self.city_items.get(self.list_index).cloned() {
                    self.select_city(city);
                }
                AddressAction::None
            }
            Phase::StreetLetters => {
                if let Some(&ch) = self.valid_chars.get(self.char_index) {
                    let mut next = self.street_prefix.clone();
                    next.push(ch);
                    self.advance_street_prefix(next);
                }
                AddressAction::None
            }
            Phase::StreetList => {
                if let Some(st) = self.street_items.get(self.list_index).cloned() {
                    self.select_street(st);
                }
                AddressAction::None
            }
            Phase::HouseDigits => {
                if let Some(&ch) = self.valid_chars.get(self.char_index) {
                    if ch == '•' {
                        // Rider skipped house number -> navigate to street center.
                        self.enter_confirm(None);
                    } else {
                        let mut next = self.house_prefix.clone();
                        next.push(ch);
                        self.advance_house_prefix(next);
                    }
                }
                AddressAction::None
            }
            Phase::HouseList => {
                if self.list_index == 0 {
                    self.enter_confirm(None);
                } else if let Some(hn) = self.filtered_houses.get(self.list_index - 1).cloned() {
                    self.enter_confirm(Some(hn));
                }
                AddressAction::None
            }
            Phase::Confirm => AddressAction::StartNavigation {
                lat: self.dest_lat,
                lon: self.dest_lon,
                label: self.dest_label.clone(),
            },
        }
    }

    /// Left brake long-tap: backspace one character, step back a phase, or exit.
    pub fn on_left_long_tap(&mut self) -> AddressAction {
        match self.phase {
            Phase::Unavailable => AddressAction::Close,
            Phase::CityLetters => {
                if self.city_prefix.is_empty() {
                    return AddressAction::Close;
                }
                let prev = pop_to_branch_city(self.geocoder.as_deref(), &self.city_prefix);
                self.enter_city_letters(prev, false);
                AddressAction::None
            }
            Phase::CityList => {
                if self.city_prefix.is_empty() {
                    return AddressAction::Close;
                }
                let prev = pop_to_branch_city(self.geocoder.as_deref(), &self.city_prefix);
                self.enter_city_letters(prev, false);
                AddressAction::None
            }
            Phase::StreetLetters => {
                if self.street_prefix.is_empty() {
                    self.back_to_city();
                } else {
                    let place_idx = self
                        .selected_city
                        .as_ref()
                        .map(|c| c.place_idx)
                        .unwrap_or(0);
                    let prev = pop_to_branch_street(
                        self.geocoder.as_deref(),
                        place_idx,
                        &self.street_prefix,
                    );
                    self.enter_street_letters(prev, false);
                }
                AddressAction::None
            }
            Phase::StreetList => {
                if self.street_prefix.is_empty() {
                    self.back_to_city();
                } else {
                    let place_idx = self
                        .selected_city
                        .as_ref()
                        .map(|c| c.place_idx)
                        .unwrap_or(0);
                    let prev = pop_to_branch_street(
                        self.geocoder.as_deref(),
                        place_idx,
                        &self.street_prefix,
                    );
                    self.enter_street_letters(prev, false);
                }
                AddressAction::None
            }
            Phase::HouseDigits => {
                if self.house_prefix.is_empty() {
                    self.back_to_street();
                } else {
                    let mut p = self.house_prefix.clone();
                    p.pop();
                    self.enter_house_digits(p, false);
                }
                AddressAction::None
            }
            Phase::HouseList => {
                if self.house_prefix.is_empty() {
                    self.back_to_street();
                } else {
                    let mut p = self.house_prefix.clone();
                    p.pop();
                    self.enter_house_digits(p, false);
                }
                AddressAction::None
            }
            Phase::Confirm => {
                if self.all_houses.is_empty() {
                    self.back_to_street();
                } else if self.filtered_houses.len() <= HOUSE_LIST_THRESHOLD {
                    self.phase = Phase::HouseList;
                } else {
                    self.enter_house_digits(self.house_prefix.clone(), false);
                }
                AddressAction::None
            }
        }
    }

    fn advance_city_prefix(&mut self, prefix: String) {
        let Some(ref gc) = self.geocoder else {
            return;
        };
        let count = gc.city_match_count(&prefix, MAX_LIST_ITEMS + 1);
        self.city_prefix = prefix;
        if count <= MAX_LIST_ITEMS {
            self.enter_city_list(true);
        } else {
            self.enter_city_letters(self.city_prefix.clone(), true);
        }
    }

    fn enter_city_letters(&mut self, prefix: String, auto_pick: bool) {
        self.phase = Phase::CityLetters;
        self.city_prefix = prefix;
        self.char_index = 0;
        self.valid_chars = self
            .geocoder
            .as_deref()
            .map(|gc| gc.valid_city_chars(&self.city_prefix))
            .unwrap_or_default();
        if auto_pick && self.valid_chars.len() == 1 {
            let mut next = self.city_prefix.clone();
            next.push(self.valid_chars[0]);
            self.advance_city_prefix(next);
        }
    }

    fn enter_city_list(&mut self, auto_select_single: bool) {
        self.phase = Phase::CityList;
        self.list_index = 0;
        self.city_items = self
            .geocoder
            .as_deref()
            .map(|gc| gc.matching_cities(&self.city_prefix, MAX_LIST_ITEMS))
            .unwrap_or_default();
        if auto_select_single && self.city_items.len() == 1 {
            let only = self.city_items[0].clone();
            self.select_city(only);
        }
    }

    fn select_city(&mut self, city: PlaceMatch) {
        let place_idx = city.place_idx;
        self.selected_city = Some(city);
        self.street_prefix.clear();
        self.selected_street = None;
        let count = self
            .geocoder
            .as_deref()
            .map(|gc| gc.street_match_count(place_idx, "", MAX_LIST_ITEMS + 1))
            .unwrap_or(0);
        if count <= MAX_LIST_ITEMS {
            self.enter_street_list(false);
        } else {
            self.enter_street_letters(String::new(), true);
        }
    }

    fn advance_street_prefix(&mut self, prefix: String) {
        let Some(ref gc) = self.geocoder else {
            return;
        };
        let place_idx = self
            .selected_city
            .as_ref()
            .map(|c| c.place_idx)
            .unwrap_or(0);
        let count = gc.street_match_count(place_idx, &prefix, MAX_LIST_ITEMS + 1);
        self.street_prefix = prefix;
        if count <= MAX_LIST_ITEMS {
            self.enter_street_list(true);
        } else {
            self.enter_street_letters(self.street_prefix.clone(), true);
        }
    }

    fn enter_street_letters(&mut self, prefix: String, auto_pick: bool) {
        self.phase = Phase::StreetLetters;
        self.street_prefix = prefix;
        self.char_index = 0;
        let place_idx = self
            .selected_city
            .as_ref()
            .map(|c| c.place_idx)
            .unwrap_or(0);
        self.valid_chars = self
            .geocoder
            .as_deref()
            .map(|gc| gc.valid_street_chars(place_idx, &self.street_prefix))
            .unwrap_or_default();
        if auto_pick && self.valid_chars.len() == 1 {
            let mut next = self.street_prefix.clone();
            next.push(self.valid_chars[0]);
            self.advance_street_prefix(next);
        }
    }

    fn enter_street_list(&mut self, auto_select_single: bool) {
        self.phase = Phase::StreetList;
        self.list_index = 0;
        let place_idx = self
            .selected_city
            .as_ref()
            .map(|c| c.place_idx)
            .unwrap_or(0);
        self.street_items = self
            .geocoder
            .as_deref()
            .map(|gc| gc.matching_streets(place_idx, &self.street_prefix, MAX_LIST_ITEMS))
            .unwrap_or_default();
        if auto_select_single && self.street_items.len() == 1 {
            let only = self.street_items[0].clone();
            self.select_street(only);
        }
    }

    fn select_street(&mut self, street: StreetMatch) {
        let houses = self
            .geocoder
            .as_deref()
            .map(|gc| gc.house_numbers(street.street_idx))
            .unwrap_or_default();
        self.selected_street = Some(street);
        self.all_houses = houses;
        self.house_prefix.clear();
        if self.all_houses.is_empty() {
            self.filtered_houses.clear();
            self.enter_confirm(None);
        } else if self.all_houses.len() <= HOUSE_LIST_THRESHOLD {
            self.filtered_houses = self.all_houses.clone();
            self.list_index = 0;
            self.phase = Phase::HouseList;
        } else {
            self.enter_house_digits(String::new(), false);
        }
    }

    fn advance_house_prefix(&mut self, prefix: String) {
        self.house_prefix = prefix;
        self.filtered_houses = self
            .all_houses
            .iter()
            .filter(|h| h.housenumber.starts_with(&self.house_prefix))
            .cloned()
            .collect();
        if self.filtered_houses.len() <= HOUSE_LIST_THRESHOLD {
            self.list_index = if self.filtered_houses.is_empty() {
                0
            } else {
                1
            };
            self.phase = Phase::HouseList;
        } else {
            self.enter_house_digits(self.house_prefix.clone(), false);
        }
    }

    fn enter_house_digits(&mut self, prefix: String, _auto_pick: bool) {
        self.phase = Phase::HouseDigits;
        self.house_prefix = prefix;
        self.char_index = 0;
        let mut digits = BTreeSet::new();
        for h in &self.all_houses {
            if let Some(rest) = h.housenumber.strip_prefix(&self.house_prefix) {
                if let Some(ch) = rest.chars().next() {
                    if ch.is_ascii_digit() {
                        digits.insert(ch);
                    }
                }
            }
        }
        // Leading '•' lets the rider jump straight to street center without a number.
        let mut out = vec!['•'];
        out.extend(digits);
        self.valid_chars = out;
    }

    fn enter_confirm(&mut self, house: Option<HouseMatch>) {
        let city = self
            .selected_city
            .as_ref()
            .map(|c| c.display.as_str())
            .unwrap_or("");
        let (street_disp, pc, slat, slon) = self
            .selected_street
            .as_ref()
            .map(|s| (s.display.as_str(), s.postcode.as_str(), s.lat, s.lon))
            .unwrap_or(("", "", 0.0, 0.0));
        let (lat, lon, primary) = match &house {
            Some(h) => (h.lat, h.lon, format!("{street_disp} {}", h.housenumber)),
            None => (slat, slon, street_disp.to_string()),
        };
        self.selected_house = house;
        self.dest_lat = lat;
        self.dest_lon = lon;
        self.dest_label = if pc.is_empty() {
            format!("{primary}, {city}")
        } else {
            format!("{primary}, {pc} {city}")
        };
        self.phase = Phase::Confirm;
    }

    fn back_to_city(&mut self) {
        self.selected_city = None;
        self.selected_street = None;
        self.street_prefix.clear();
        if self.city_items.len() > 1 {
            self.phase = Phase::CityList;
        } else {
            let prev = pop_to_branch_city(self.geocoder.as_deref(), &self.city_prefix);
            self.enter_city_letters(prev, false);
        }
    }

    fn back_to_street(&mut self) {
        self.selected_street = None;
        self.all_houses.clear();
        self.filtered_houses.clear();
        self.house_prefix.clear();
        if self.street_items.len() > 1 {
            self.phase = Phase::StreetList;
        } else {
            let place_idx = self
                .selected_city
                .as_ref()
                .map(|c| c.place_idx)
                .unwrap_or(0);
            let prev =
                pop_to_branch_street(self.geocoder.as_deref(), place_idx, &self.street_prefix);
            self.enter_street_letters(prev, false);
        }
    }

    /// Build the pure UI projection for `AddressSelectionScreen`.
    pub fn view(&self, current_pos: Option<LatLng>) -> AddressView {
        match self.phase {
            Phase::Unavailable => AddressView::default(),
            Phase::CityLetters => {
                let count = self
                    .geocoder
                    .as_deref()
                    .map(|gc| gc.city_match_count(&self.city_prefix, 999))
                    .unwrap_or(0);
                AddressView {
                    mode: "chars",
                    eyebrow: "STEP 1 / 3 · CITY".into(),
                    title: "Enter City".into(),
                    prefix: self.city_prefix.to_uppercase(),
                    match_hint: if count >= 999 {
                        "999+ places".into()
                    } else {
                        format!("{count} places")
                    },
                    chars: self.valid_chars.iter().map(format_picker_char).collect(),
                    char_index: self.char_index,
                    ..AddressView::default()
                }
            }
            Phase::CityList => AddressView {
                mode: "list",
                eyebrow: "STEP 1 / 3 · CITY".into(),
                title: "Select City".into(),
                prefix: self.city_prefix.to_uppercase(),
                items: self
                    .city_items
                    .iter()
                    .map(|c| AddressListItem {
                        label: c.display.clone(),
                        subtitle: if c.matched_alias != c.display {
                            c.matched_alias.clone()
                        } else {
                            String::new()
                        },
                    })
                    .collect(),
                list_index: self.list_index,
                ..AddressView::default()
            },
            Phase::StreetLetters => {
                let city = self
                    .selected_city
                    .as_ref()
                    .map(|c| c.display.as_str())
                    .unwrap_or("");
                let pid = self
                    .selected_city
                    .as_ref()
                    .map(|c| c.place_idx)
                    .unwrap_or(0);
                let count = self
                    .geocoder
                    .as_deref()
                    .map(|gc| gc.street_match_count(pid, &self.street_prefix, 999))
                    .unwrap_or(0);
                AddressView {
                    mode: "chars",
                    eyebrow: format!("STEP 2 / 3 · {}", city.to_uppercase()),
                    title: "Enter Street".into(),
                    prefix: self.street_prefix.to_uppercase(),
                    match_hint: if count >= 999 {
                        "999+ streets".into()
                    } else {
                        format!("{count} streets")
                    },
                    chars: self.valid_chars.iter().map(format_picker_char).collect(),
                    char_index: self.char_index,
                    ..AddressView::default()
                }
            }
            Phase::StreetList => {
                let city = self
                    .selected_city
                    .as_ref()
                    .map(|c| c.display.as_str())
                    .unwrap_or("");
                AddressView {
                    mode: "list",
                    eyebrow: format!("STEP 2 / 3 · {}", city.to_uppercase()),
                    title: "Select Street".into(),
                    prefix: self.street_prefix.to_uppercase(),
                    items: self
                        .street_items
                        .iter()
                        .map(|s| AddressListItem {
                            label: s.display.clone(),
                            subtitle: if s.show_postcode {
                                s.postcode.clone()
                            } else {
                                String::new()
                            },
                        })
                        .collect(),
                    list_index: self.list_index,
                    ..AddressView::default()
                }
            }
            Phase::HouseDigits => {
                let st = self
                    .selected_street
                    .as_ref()
                    .map(|s| s.display.as_str())
                    .unwrap_or("");
                let count = self
                    .all_houses
                    .iter()
                    .filter(|h| h.housenumber.starts_with(&self.house_prefix))
                    .count();
                AddressView {
                    mode: "chars",
                    eyebrow: format!("STEP 3 / 3 · {}", st.to_uppercase()),
                    title: "House Number".into(),
                    prefix: self.house_prefix.clone(),
                    match_hint: format!("{count} numbers · • = Center"),
                    chars: self
                        .valid_chars
                        .iter()
                        .map(|c| {
                            if *c == '•' {
                                "CTR".into()
                            } else {
                                c.to_string()
                            }
                        })
                        .collect(),
                    char_index: self.char_index,
                    ..AddressView::default()
                }
            }
            Phase::HouseList => {
                let st = self
                    .selected_street
                    .as_ref()
                    .map(|s| s.display.as_str())
                    .unwrap_or("");
                let mut items = Vec::with_capacity(1 + self.filtered_houses.len());
                items.push(AddressListItem {
                    label: "Street center".into(),
                    subtitle: "No house number".into(),
                });
                for h in &self.filtered_houses {
                    items.push(AddressListItem {
                        label: format!("{st} {}", h.housenumber),
                        subtitle: String::new(),
                    });
                }
                AddressView {
                    mode: "list",
                    eyebrow: "STEP 3 / 3 · NUMBER".into(),
                    title: st.to_string(),
                    prefix: self.house_prefix.clone(),
                    items,
                    list_index: self.list_index,
                    ..AddressView::default()
                }
            }
            Phase::Confirm => {
                let city = self
                    .selected_city
                    .as_ref()
                    .map(|c| c.display.as_str())
                    .unwrap_or("");
                let (st, pc) = self
                    .selected_street
                    .as_ref()
                    .map(|s| (s.display.as_str(), s.postcode.as_str()))
                    .unwrap_or(("", ""));
                let primary = match &self.selected_house {
                    Some(h) => format!("{st} {}", h.housenumber),
                    None => st.to_string(),
                };
                let secondary = if pc.is_empty() {
                    city.to_string()
                } else {
                    format!("{pc} {city}")
                };
                let confirm_distance = current_pos
                    .filter(|p| p.is_valid())
                    .map(|p| {
                        let d = p.distance_m(LatLng::new(self.dest_lat, self.dest_lon));
                        crate::routing::format_distance_m(d.round() as i64)
                    })
                    .unwrap_or_default();
                AddressView {
                    mode: "confirm",
                    eyebrow: "CONFIRM DESTINATION".into(),
                    title: "Start Guidance".into(),
                    confirm_primary: primary,
                    confirm_secondary: secondary,
                    confirm_distance,
                    ..AddressView::default()
                }
            }
        }
    }
}

fn format_picker_char(c: &char) -> String {
    match *c {
        ' ' => "␣".into(),
        other => other.to_uppercase().to_string(),
    }
}

/// Pop characters until reaching a branching prefix (or empty) so backspace skips
/// auto-completed single-option stretches.
fn pop_to_branch_city(gc: Option<&Geocoder>, prefix: &str) -> String {
    let mut s = prefix.to_string();
    s.pop();
    if let Some(gc) = gc {
        while !s.is_empty() && gc.valid_city_chars(&s).len() <= 1 {
            s.pop();
        }
    }
    s
}

fn pop_to_branch_street(gc: Option<&Geocoder>, place_idx: u32, prefix: &str) -> String {
    let mut s = prefix.to_string();
    s.pop();
    if let Some(gc) = gc {
        while !s.is_empty() && gc.valid_street_chars(place_idx, &s).len() <= 1 {
            s.pop();
        }
    }
    s
}

#[cfg(test)]
#[path = "../tests/unit/address_search.rs"]
mod tests;
