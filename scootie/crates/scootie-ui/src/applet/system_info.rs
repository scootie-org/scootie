//! SystemInfo screen model population (Components, Connectivity, Batteries, Maps).

use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::routing::valhalla_tiles_present;

use super::snapshot::{UiCache, UiSnapshot};
use super::{read_map_manifest, resolve_mbtiles_path, Dashboard, InfoRow, SystemInfo};

fn info_row(label: &str, value: impl Into<String>) -> InfoRow {
    InfoRow {
        label: label.into(),
        value: value.into().into(),
        has_icon: false,
        before: "".into(),
        after: "".into(),
        icon_code: 0,
    }
}

fn rows_model(rows: Vec<InfoRow>) -> ModelRc<InfoRow> {
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

pub(super) fn refresh_system_info(ui: &Dashboard, snap: &UiSnapshot, cache: &mut UiCache) {
    let c = &snap.cluster;
    let si = ui.global::<SystemInfo>();
    if cache.sysinfo_page != Some(snap.system_info_page) {
        cache.sysinfo_page = Some(snap.system_info_page);
        si.set_page(snap.system_info_page);
    }

    let sig: Vec<(String, String)> = vec![
        ("page".into(), snap.system_info_page.to_string()),
        ("mdb".into(), c.firmware.mdb.clone().unwrap_or_default()),
        ("dbc".into(), c.firmware.dbc.clone().unwrap_or_default()),
        ("nrf".into(), c.firmware.nrf.clone().unwrap_or_default()),
        ("ecu".into(), c.firmware.ecu_fw.clone().unwrap_or_default()),
        ("state".into(), c.vehicle.state.clone()),
        ("odo".into(), c.drive.odometer_m.to_string()),
        (
            "bt".into(),
            c.connectivity.bluetooth_status.clone().unwrap_or_default(),
        ),
        (
            "net".into(),
            c.connectivity.internet_status.clone().unwrap_or_default(),
        ),
        (
            "sig".into(),
            c.connectivity
                .signal_quality
                .map(|v| v.to_string())
                .unwrap_or_default(),
        ),
        (
            "b0".into(),
            format!("{:?}/{:?}", c.packs[0].charge_pct, c.packs[0].voltage_mv),
        ),
        (
            "b1".into(),
            format!("{:?}/{:?}", c.packs[1].charge_pct, c.packs[1].voltage_mv),
        ),
        (
            "cb".into(),
            format!(
                "{:?}/{:?}",
                c.low_voltage.cb_charge_pct, c.low_voltage.cb_voltage_mv
            ),
        ),
        (
            "aux".into(),
            format!(
                "{:?}/{:?}",
                c.low_voltage.aux_charge_pct, c.low_voltage.aux_voltage_mv
            ),
        ),
        (
            "gps".into(),
            format!(
                "{:?}/{:?}/{:?}",
                c.gps.fix, c.gps.satellites_used, snap.nav.routing_status
            ),
        ),
    ];
    if cache.sysinfo_signature.as_ref() == Some(&sig) {
        return;
    }
    cache.sysinfo_signature = Some(sig);

    let mbtiles_path = resolve_mbtiles_path();
    let map_tiles_installed = std::fs::metadata(&mbtiles_path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false);
    let valhalla_tiles_installed = valhalla_tiles_present();
    let manifest = read_map_manifest();
    let pack_region = manifest
        .as_ref()
        .and_then(|m| m.get("region"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let pack_version = manifest
        .as_ref()
        .and_then(|m| m.get("version"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);
    let pack_addrs = manifest
        .as_ref()
        .and_then(|m| m.get("geocoder"))
        .and_then(|g| g.get("addresses"))
        .and_then(|v| v.as_u64());

    // Page 0: Components
    si.set_mdb(rows_model(vec![
        info_row("Version:", c.firmware.mdb.as_deref().unwrap_or("Unknown")),
        info_row(
            "State:",
            if c.vehicle.state.is_empty() {
                "—"
            } else {
                &c.vehicle.state
            },
        ),
    ]));
    si.set_dbc(rows_model(vec![
        info_row("Version:", c.firmware.dbc.as_deref().unwrap_or("Unknown")),
        info_row("UI:", env!("CARGO_PKG_VERSION")),
    ]));
    si.set_nrf(rows_model(vec![info_row(
        "Firmware:",
        c.firmware.nrf.as_deref().unwrap_or("Unknown"),
    )]));
    si.set_ecu(rows_model(vec![
        info_row(
            "Firmware:",
            c.firmware.ecu_fw.as_deref().unwrap_or("Unknown"),
        ),
        info_row(
            "Odometer:",
            format!("{} km", crate::viewmodel::total_text(c.drive.odometer_m)),
        ),
    ]));

    // Page 1: Connectivity
    si.set_bluetooth(rows_model(vec![
        info_row(
            "Status:",
            c.connectivity.bluetooth_status.as_deref().unwrap_or("Off"),
        ),
        info_row(
            "Pairing PIN:",
            c.connectivity.ble_pin.as_deref().unwrap_or("None"),
        ),
    ]));
    si.set_identity(rows_model(vec![
        info_row("IMEI:", c.connectivity.sim_imei.as_deref().unwrap_or("—")),
        info_row("ICCID:", c.connectivity.sim_iccid.as_deref().unwrap_or("—")),
        info_row(
            "Modem:",
            c.connectivity.modem_power_state.as_deref().unwrap_or("—"),
        ),
    ]));
    si.set_network(rows_model(vec![
        info_row(
            "Internet:",
            c.connectivity
                .internet_status
                .as_deref()
                .unwrap_or("Disconnected"),
        ),
        info_row(
            "Signal:",
            c.connectivity
                .signal_quality
                .map(|q| {
                    format!(
                        "{q}% {}",
                        c.connectivity.access_tech.as_deref().unwrap_or("")
                    )
                })
                .unwrap_or_else(|| "—".into()),
        ),
        info_row(
            "Cloud:",
            c.connectivity.cloud_status.as_deref().unwrap_or("—"),
        ),
        info_row("APN:", c.connectivity.modem_apn.as_deref().unwrap_or("—")),
    ]));

    // Page 2: Batteries
    let fmt_pack = |pack: &crate::viewmodel::MainBatteryPack, faults: usize| {
        vec![
            info_row(
                "Charge:",
                pack.charge_pct
                    .map(|p| format!("{p}%"))
                    .unwrap_or_else(|| "Absent".into()),
            ),
            info_row(
                "Health:",
                pack.health_pct
                    .map(|h| format!("{h}%"))
                    .unwrap_or_else(|| "—".into()),
            ),
            info_row(
                "Voltage:",
                pack.voltage_mv
                    .map(|v| format!("{:.2} V", v as f64 / 1000.0))
                    .unwrap_or_else(|| "—".into()),
            ),
            info_row("Faults:", faults.to_string()),
        ]
    };
    si.set_battery0(rows_model(fmt_pack(&c.packs[0], c.faults.battery0.len())));
    si.set_battery1(rows_model(fmt_pack(&c.packs[1], c.faults.battery1.len())));
    si.set_cbb(rows_model(vec![
        info_row(
            "Charge:",
            c.low_voltage
                .cb_charge_pct
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".into()),
        ),
        info_row(
            "Voltage:",
            c.low_voltage
                .cb_voltage_mv
                .map(|v| format!("{v} mV"))
                .unwrap_or_else(|| "—".into()),
        ),
    ]));
    si.set_aux(rows_model(vec![
        info_row(
            "Charge:",
            c.low_voltage
                .aux_charge_pct
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| "—".into()),
        ),
        info_row(
            "Voltage:",
            c.low_voltage
                .aux_voltage_mv
                .map(|v| format!("{v} mV"))
                .unwrap_or_else(|| "—".into()),
        ),
    ]));

    // Page 3: Maps & Routing
    let sats = match (c.gps.satellites_used, c.gps.satellites_visible) {
        (Some(u), Some(v)) => format!("{u} / {v}"),
        (Some(u), None) => u.to_string(),
        _ => "—".into(),
    };
    si.set_region(rows_model(vec![
        info_row(
            "Map Pack:",
            pack_region.as_deref().unwrap_or("Not installed"),
        ),
        info_row("Version:", pack_version.as_deref().unwrap_or("—")),
        info_row("GPS Fix:", c.gps.fix.as_deref().unwrap_or("None")),
        info_row("Satellites:", sats),
    ]));
    si.set_display(rows_model(vec![
        info_row(
            "Map Tiles:",
            if map_tiles_installed {
                "Installed"
            } else {
                "Not installed"
            },
        ),
        info_row(
            "Addresses:",
            pack_addrs.map(|n| n.to_string()).unwrap_or_else(|| {
                if snap.address.mode == "unavailable" {
                    "Not installed".into()
                } else {
                    "Ready".into()
                }
            }),
        ),
        info_row(
            "View:",
            if snap.map_view_2d {
                "2D North-Up"
            } else {
                "3D Follow"
            },
        ),
    ]));
    si.set_routing(rows_model(vec![
        info_row(
            "Routing Tiles:",
            if valhalla_tiles_installed {
                "Installed"
            } else {
                "Not installed"
            },
        ),
        info_row(
            "Engine:",
            if snap.nav.routing_status.is_empty() {
                "Idle"
            } else {
                &snap.nav.routing_status
            },
        ),
    ]));
}
