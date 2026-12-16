@0xb7c8d9eaf1021324;

# scootie state-key registry — revision 2.
#
# Shared contract for typed state keys exchanged over the bus. A state key not
# listed in this enum cannot be named by a client at compile time.
#
# The enum value is the typed handle; `wire` is its textual key name used on
# the CLI and in diagnostics. Dynamic keys (queues, topics) remain free-form
# Text in `bus.capnp`.

enum StateKey {
  vehicle            @0;   # hash  — scootie-vehicle
  settings           @1;   # hash  — broker settings capability
  powerManager       @2;   # hash  — pm-service
  powerManagerBusy   @3;   # hash  — pm-service
  battery0           @4;   # hash  — battery-service
  battery1           @5;   # hash  — battery-service
  auxBattery         @6;   # hash  — bluetooth-service
  cbBattery          @7;   # hash  — bluetooth-service
  engineEcu          @8;   # hash  — ecu-service
  dashboard          @9;   # hash  — scootui
  system             @10;  # hash  — scootie-vehicle
  motion             @11;  # hash  — motion-service
  keycard            @12;  # hash  — keycard-service
  ble                @13;  # hash  — bluetooth-service
  gps                @14;  # hash  — modem-service
  internet           @15;  # hash  — modem-service
  ota                @16;  # hash  — update-service
  navigation         @17;  # hash  — scootui
  scooter            @18;  # hash  — bluetooth-service
  trip               @19;  # hash  — scootie-vehicle (trip counter folded into scootie-vehicle)
  tripCounter        @20;  # hash  — scootie-vehicle
  modem              @21;  # hash  — modem-service
  remoteAccess       @22;  # hash  — telemetry-service
  alarm              @23;  # hash  — alarm-service
  versionDbc         @24;  # hash  — version-service (cross-board)
  versionMdb         @25;  # hash  — version-service
  sms                @26;  # hash  — modem-service (diagnostic-only)
  powerMux           @27;  # hash  — bluetooth-service
  clock              @28;  # hash  — modem-service
  otaBle             @29;  # hash  — bluetooth-service (diagnostic-only)
  tripReady          @30;  # key   — scootie-vehicle
  tripCommandResult  @31;  # hash  — scootie-vehicle
  profile            @32;  # reserved/retired
  tripExpunge        @33;  # reserved/retired
  access             @34;  # hash  — bluetooth-service (guest grant projection)
}

# A scalar `key` is carried as a hash with the single field `value`; `hash`
# keys carry named fields.

enum Mechanism {
  hash   @0;   # keyed fields + pub/sub notifications → State
  key    @1;   # scalar value → State
  set    @2;   # membership set → Set
  stream @3;   # append-only bounded log → Topic
  queue  @4;   # FIFO command queue → Queue
}

struct StateKeyDef {
  key       @0 :StateKey;
  wire      @1 :Text;       # textual wire key name
  mechanism @2 :Mechanism;
  owner     @3 :Text;
}

const registry :List(StateKeyDef) = [
  (key = vehicle,          wire = "vehicle",                       mechanism = hash, owner = "scootie-vehicle"),
  (key = settings,         wire = "settings",                      mechanism = hash, owner = "broker (settings capability)"),
  (key = powerManager,     wire = "power-manager",                 mechanism = hash, owner = "pm-service"),
  (key = powerManagerBusy, wire = "power-manager:busy-services",   mechanism = hash, owner = "pm-service"),
  (key = battery0,         wire = "battery:0",                     mechanism = hash, owner = "battery-service"),
  (key = battery1,         wire = "battery:1",                     mechanism = hash, owner = "battery-service"),
  (key = auxBattery,       wire = "aux-battery",                   mechanism = hash, owner = "bluetooth-service"),
  (key = cbBattery,        wire = "cb-battery",                    mechanism = hash, owner = "bluetooth-service"),
  (key = engineEcu,        wire = "engine-ecu",                    mechanism = hash, owner = "ecu-service"),
  (key = dashboard,        wire = "dashboard",                     mechanism = hash, owner = "scootui"),
  (key = system,           wire = "system",                        mechanism = hash, owner = "scootie-vehicle"),
  (key = motion,           wire = "motion",                        mechanism = hash, owner = "motion-service"),
  (key = keycard,          wire = "keycard",                       mechanism = hash, owner = "keycard-service"),
  (key = ble,              wire = "ble",                           mechanism = hash, owner = "bluetooth-service"),
  (key = gps,              wire = "gps",                           mechanism = hash, owner = "modem-service"),
  (key = internet,         wire = "internet",                      mechanism = hash, owner = "modem-service"),
  (key = ota,              wire = "ota",                           mechanism = hash, owner = "update-service"),
  (key = navigation,       wire = "navigation",                    mechanism = hash, owner = "scootui"),
  (key = scooter,          wire = "scooter",                       mechanism = hash, owner = "bluetooth-service"),
  (key = trip,             wire = "trip",                          mechanism = hash, owner = "scootie-vehicle"),
  (key = tripCounter,      wire = "trip:counter",                  mechanism = hash, owner = "scootie-vehicle"),
  (key = modem,            wire = "modem",                         mechanism = hash, owner = "modem-service"),
  (key = remoteAccess,     wire = "remote-access",                 mechanism = hash, owner = "telemetry-service"),
  (key = alarm,            wire = "alarm",                         mechanism = hash, owner = "alarm-service"),
  (key = versionDbc,       wire = "version:dbc",                   mechanism = hash, owner = "version-service"),
  (key = versionMdb,       wire = "version:mdb",                   mechanism = hash, owner = "version-service"),
  (key = sms,              wire = "sms",                           mechanism = hash, owner = "modem-service"),
  # bluetooth-service writes power-mux.selected-input.
  (key = powerMux,         wire = "power-mux",                     mechanism = hash, owner = "bluetooth-service"),
  # modem-service writes clock.source/synced-at; bluetooth-service reads them.
  (key = clock,            wire = "clock",                         mechanism = hash, owner = "modem-service"),
  # bluetooth-service's OTA receiver diagnostic state.
  (key = otaBle,           wire = "ota:ble",                       mechanism = hash, owner = "bluetooth-service"),
  # Trip readiness flag and command-result hash (scootie-vehicle).
  (key = tripReady,        wire = "trip:ready",                    mechanism = key, owner = "scootie-vehicle"),
  (key = tripCommandResult, wire = "trip:command-result",          mechanism = hash, owner = "scootie-vehicle"),
  # Guest grant projection owned by bluetooth-service (no secrets).
  (key = access,           wire = "access",                        mechanism = hash, owner = "bluetooth-service"),
];
