@0xa5b6c7d8e9f00112;

# scootie settings schema — revision 10.
#
# Defines all settings keys, their scalar kinds, defaults, owning services,
# transient and read-only flags, enum value sets, numeric bounds, and
# `url`/`duration`/custom string format validators (`shortcut-items`). The
# broker validates every settings write against this schema and seeds the
# global settings set from it so validation and defaults stay in sync.
#
# Revision 10 removes 24 unconsumed keys, leaving 75 active keys.
# SettingDef numbering stays append-only; shrinking the default list does not
# renumber the wire schema.
#
# Keycard credential keys are stored in the central settings store:
#   keycard.authorized  the rider/authorized-card list
#   keycard.masters     the master-card list
#   keycard.labels      JSON object mapping UID -> display label (owner-only)
# Encoding: a single comma-separated string of canonical UPPERCASE-hex UIDs,
# each 1–10 bytes (even number of hex digits), e.g. "04A1B2C3,9F". The empty
# string "" denotes an empty list. `keycard.masters` MAY additionally hold the
# literal sentinel `NONE` (no master cards configured).
# `keycard.phone-keys` holds one hex-encoded P-256 DER public key per line;
# absent or empty means no phone enrolled. Private keys never leave the phone.

struct SettingDef {
  key         @0 :Text;    # dotted path, e.g. "scooter.auto-standby-seconds"
  kind        @1 :ScalarKind;
  defaultText @2 :Text;    # canonical string form; "" = empty
  hasDefault  @3 :Bool;    # true when a default value is defined
  reserved4   @4 :Bool;    # @4 reserved (former userVisible)
  owner       @5 :Text;    # owning service name
  transient   @6 :Bool;    # never read from / written to TOML
  readOnly    @7 :Bool;    # refused on external write
  values      @8 :List(Text);  # allowed values for enum-typed keys
  hasMin      @9 :Bool;    # true when a minimum bound is defined
  min         @10 :Float64;
  hasMax      @11 :Bool;   # true when a maximum bound is defined
  max         @12 :Float64;
  url         @13 :Bool;   # must parse as an absolute URL
  duration    @14 :Bool;   # duration string (e.g. "10s", "6h")
  format      @15 :Text;   # validated format: "shortcut-items"
  durable     @16 :Bool;   # must fsync to store before publishing/acknowledging
  credential  @17 :Bool;   # ownership credential (creates provisioned marker)
}

struct SettingOverlayField {
  key   @0 :Text;
  value @1 :Text;
}

struct SettingOverlay {
  name      @0 :Text;
  statusKey @1 :Text;
  fields    @2 :List(SettingOverlayField);
}

enum ScalarKind {
  str      @0;
  integer  @1;
  boolean  @2;
  floating @3;
}

const revision :Text = "10";

# The one global settings set's schema + defaults. The broker seeds the settings
# state from this plus /data/settings.toml; /data wins, this supplies the rest.
const defaults :List(SettingDef) = [
  (key = "dashboard.road-display", kind = str, defaultText = "street", hasDefault = true, owner = "scootui", transient = false, readOnly = false, values = ["street", "limit", "overspeed", "none"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "alarm.duration", kind = integer, defaultText = "30", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = true, max = 300, url = false, duration = false, format = ""),
  (key = "alarm.enabled", kind = boolean, defaultText = "true", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "alarm.hairtrigger", kind = boolean, defaultText = "false", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "alarm.hairtrigger-duration", kind = integer, defaultText = "3", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = true, min = 1, hasMax = true, max = 30, url = false, duration = false, format = ""),
  (key = "alarm.honk", kind = boolean, defaultText = "false", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "alarm.l1-cooldown", kind = integer, defaultText = "15", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = true, min = 1, hasMax = true, max = 60, url = false, duration = false, format = ""),
  (key = "alarm.seatbox-trigger", kind = boolean, defaultText = "true", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "alarm.trigger.handlebar", kind = boolean, defaultText = "false", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "alarm.trigger.motion", kind = boolean, defaultText = "true", hasDefault = true, owner = "alarm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "cellular.apn", kind = str, defaultText = "", hasDefault = true, owner = "modem-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "cellular.auth", kind = str, defaultText = "none", hasDefault = true, owner = "modem-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "cellular.password", kind = str, defaultText = "", hasDefault = true, owner = "modem-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "cellular.sim-pin", kind = str, defaultText = "", hasDefault = true, owner = "modem-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "cellular.username", kind = str, defaultText = "", hasDefault = true, owner = "modem-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.backlight-mode", kind = str, defaultText = "auto", hasDefault = true, owner = "scootie-ui", transient = false, readOnly = false, values = ["auto", "low", "medium", "high"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.hop-on-combo", kind = str, defaultText = "", hasDefault = true, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.map.view-mode", kind = str, defaultText = "3d", hasDefault = true, owner = "scootui", transient = false, readOnly = false, values = ["3d", "2d"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.saved-locations.0.created-at", kind = str, defaultText = "", hasDefault = false, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.saved-locations.0.label", kind = str, defaultText = "", hasDefault = false, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.saved-locations.0.last-used-at", kind = str, defaultText = "", hasDefault = false, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.saved-locations.0.latitude", kind = floating, defaultText = "", hasDefault = false, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = true, min = -90, hasMax = true, max = 90, url = false, duration = false, format = ""),
  (key = "dashboard.saved-locations.0.longitude", kind = floating, defaultText = "", hasDefault = false, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = true, min = -180, hasMax = true, max = 180, url = false, duration = false, format = ""),
  (key = "dashboard.saved-locations.0.uuid", kind = str, defaultText = "", hasDefault = false, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.service-mode-active", kind = boolean, defaultText = "false", hasDefault = true, owner = "settings-service", transient = true, readOnly = true, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "dashboard.shortcut-menu.items", kind = str, defaultText = "[\"view\",\"route-overview\",\"skip-stop\",\"stop-navigation\"]", hasDefault = true, owner = "scootui", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "shortcut-items"),
  (key = "dashboard.theme", kind = str, defaultText = "auto", hasDefault = true, owner = "scootui", transient = false, readOnly = false, values = ["light", "dark", "auto"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "engine-ecu.boost", kind = boolean, defaultText = "false", hasDefault = true, owner = "ecu-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "engine-ecu.kers", kind = str, defaultText = "enabled", hasDefault = true, owner = "ecu-service", transient = false, readOnly = false, values = ["enabled", "disabled"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "engine-ecu.kers-power", kind = integer, defaultText = "", hasDefault = false, owner = "ecu-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = true, max = 65535, url = false, duration = false, format = ""),
  (key = "engine-ecu.kers-power-dual", kind = integer, defaultText = "", hasDefault = false, owner = "ecu-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = true, max = 65535, url = false, duration = false, format = ""),
  (key = "keycard.authorized", kind = str, defaultText = "", hasDefault = true, owner = "keycard-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true, credential = true),
  (key = "keycard.labels", kind = str, defaultText = "{}", hasDefault = true, owner = "keycard-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true),
  (key = "internal.trip-counter", kind = str, defaultText = "", hasDefault = false, owner = "scootie-vehicle", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true),
  (key = "keycard.phone-keys", kind = str, defaultText = "", hasDefault = false, owner = "keycard-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true, credential = true),
  (key = "keycard.masters", kind = str, defaultText = "", hasDefault = true, owner = "keycard-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true, credential = true),
  (key = "pm.default-state", kind = str, defaultText = "suspend", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = ["run", "suspend"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "pm.hibernation-timer", kind = integer, defaultText = "259200", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "pm.last-ditch-hibernate-enabled", kind = boolean, defaultText = "true", hasDefault = true, owner = "pm-service", transient = true, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "pm.scheduled-hibernate-cron", kind = str, defaultText = "", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "pm.scheduled-hibernate-duration", kind = str, defaultText = "0s", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = true, format = ""),
  (key = "pm.scheduled-hibernate-enabled", kind = boolean, defaultText = "false", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "pm.suspend-when-online", kind = boolean, defaultText = "true", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "pm.wake-timer-ack-timeout", kind = str, defaultText = "10s", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = true, format = ""),
  (key = "pm.wake-timer-max-seconds", kind = integer, defaultText = "604800", hasDefault = true, owner = "pm-service", transient = false, readOnly = false, values = [], hasMin = true, min = 60, hasMax = true, max = 604800, url = false, duration = false, format = ""),
  (key = "scooter.auto-standby-seconds", kind = integer, defaultText = "900", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.battery-aux-low-keep-active-enter-mv", kind = integer, defaultText = "11500", hasDefault = true, owner = "battery-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.battery-aux-low-keep-active-exit-mv", kind = integer, defaultText = "12000", hasDefault = true, owner = "battery-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.battery-keep-active-on-seatbox-open", kind = boolean, defaultText = "false", hasDefault = true, owner = "battery-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.brake-hibernation", kind = str, defaultText = "enabled", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = ["enabled", "disabled"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.dbc-blinker-led", kind = str, defaultText = "disabled", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = ["enabled", "disabled"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.dual-battery", kind = boolean, defaultText = "false", hasDefault = true, owner = "battery-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.enable-horn", kind = str, defaultText = "true", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = ["true", "false", "in-drive"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.handlebar-unlocked", kind = boolean, defaultText = "false", hasDefault = true, owner = "scootie-vehicle", transient = true, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.horn-when-seatbox-open", kind = boolean, defaultText = "false", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.lock-on-bluetooth-disconnect-seconds", kind = integer, defaultText = "0", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.max-voltage-delta", kind = integer, defaultText = "1000", hasDefault = true, owner = "battery-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.onboarding-completed", kind = boolean, defaultText = "false", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.open-seatbox-on-unlock", kind = boolean, defaultText = "false", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "scooter.usb0-policy", kind = str, defaultText = "auto", hasDefault = true, owner = "scootie-vehicle", transient = true, readOnly = false, values = ["always-on", "auto"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "trip.counter-reset", kind = str, defaultText = "ride", hasDefault = true, owner = "scootie-vehicle", transient = false, readOnly = false, values = ["ride", "day", "battery", "manual"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "updates.dbc.channel", kind = str, defaultText = "None", hasDefault = true, owner = "update-service", transient = true, readOnly = false, values = ["None", "stable", "testing", "nightly"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "updates.dbc.check-interval", kind = str, defaultText = "6h", hasDefault = true, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = true, format = ""),
  (key = "updates.dbc.dry-run", kind = boolean, defaultText = "false", hasDefault = true, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "updates.dbc.last-check-time", kind = str, defaultText = "", hasDefault = false, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "updates.dbc.releases-url", kind = str, defaultText = "https://scootie-org.github.io/scootie/releases", hasDefault = true, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = true, duration = false, format = ""),
  (key = "updates.mdb.channel", kind = str, defaultText = "None", hasDefault = true, owner = "update-service", transient = true, readOnly = false, values = ["None", "stable", "testing", "nightly"], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "updates.mdb.check-interval", kind = str, defaultText = "6h", hasDefault = true, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = true, min = 0, hasMax = false, max = 0, url = false, duration = true, format = ""),
  (key = "updates.mdb.dry-run", kind = boolean, defaultText = "false", hasDefault = true, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "updates.mdb.last-check-time", kind = str, defaultText = "", hasDefault = false, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = ""),
  (key = "updates.mdb.releases-url", kind = str, defaultText = "https://scootie-org.github.io/scootie/releases", hasDefault = true, owner = "update-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = true, duration = false, format = ""),
  (key = "cloud.enabled", kind = boolean, defaultText = "", hasDefault = false, owner = "telemetry-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true),
  (key = "cloud.identifier", kind = str, defaultText = "", hasDefault = false, owner = "telemetry-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true),
  (key = "cloud.server-url", kind = str, defaultText = "", hasDefault = false, owner = "telemetry-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = true, duration = false, format = "", durable = true),
  (key = "cloud.token", kind = str, defaultText = "", hasDefault = false, owner = "telemetry-service", transient = false, readOnly = false, values = [], hasMin = false, min = 0, hasMax = false, max = 0, url = false, duration = false, format = "", durable = true),
];

# Named temporary overlays applied via `settings:overlay`. Forced values are
# never persisted to /data/settings.toml; external writes update the captured
# base and `clear:<name>` restores it.
const overlays :List(SettingOverlay) = [
  (
    name = "service",
    statusKey = "dashboard.service-mode-active",
    fields = [
      (key = "scooter.auto-standby-seconds", value = "0"),
      (key = "pm.hibernation-timer", value = "0"),
      (key = "pm.default-state", value = "run"),
      (key = "alarm.enabled", value = "false"),
      (key = "scooter.usb0-policy", value = "always-on"),
      (key = "scooter.handlebar-unlocked", value = "true"),
    ],
  ),
];
