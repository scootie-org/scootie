@0xc9dae1f203142536;

# scootie typed bus — wire schema, revision 2.
#
# Revision 2 appends `Field.generation` (per-write counter, carried by both a
# `Hash` read and every `StateDelta`) and `StateDelta.generation`. Both are
# appended Cap'n Proto fields for wire compatibility.
#
# Supported bus primitives:
#   State.get / push / subscribe      (keyed fields + StateDelta notifications)
#   Queue.send / receive              (FIFO queue, single-item Response.payload)
#   Topic.publish / subscribe         (bounded append-only log, TopicEntry notify)
#   Set.add / remove / has / all      (membership set, SetChange notify)
#   Rpc.call / register / invoke      (request/reply with broker-enforced deadline)
#   Transaction                       (atomic server-side batch)
#   Fault.raise / clear               (atomic fault set + event stream update)
#   State.seedIfAbsent                (atomic write-if-missing)
#   Update.checkAndMark is retired (wire ordinals @23 / @12 remain reserved).
#
# Transport: Cap'n Proto serialization framed over a Unix socket (or TCP bridge)
# with a single request/response/notify envelope.

using StateKey = import "state-keys.capnp".StateKey;

# ------------------------------------------------------------------ values --

struct Value {
  union {
    absent   @0 :Void;    # explicit "no value" — used to delete a field
    text     @1 :Text;
    integer  @2 :Int64;
    boolean  @3 :Bool;
    floating @4 :Float64;
  }
}

# `generation` is the broker-assigned write counter for this field. It advances
# on every successful state write — including a write that leaves the value
# unchanged — so a polling consumer can tell two identical consecutive writes
# apart. It is carried both in a `Hash` read and in `StateDelta.changed`.
struct Field {
  name       @0 :Text;
  value      @1 :Value;
  generation @2 :UInt64;
}

struct Hash {
  fields @0 :List(Field);
}

# ------------------------------------------------------------------ envelope -

struct Envelope {
  union {
    request  @0 :Request;
    response @1 :Response;
    notify   @2 :Notify;
  }
}

# ------------------------------------------------------------------ request --

struct Key      { key  @0 :StateKey; }
struct KeyField { key  @0 :StateKey; field @1 :Text; }   # field "" = whole hash
struct Push     { key  @0 :StateKey; fields @1 :List(Field); }
struct Expire   { key  @0 :StateKey; ttlMillis @1 :UInt64; }
struct QueueSend    { queue @0 :Text; payload @1 :Data; }
struct QueueReceive { queue @0 :Text; deadlineMillis @1 :UInt64; }
struct TopicPublish { topic @0 :Text; payload @1 :Data; maxLen @2 :UInt32; }
struct TopicSubscribe { topic @0 :Text; fromSeq @1 :UInt64; }
struct SetOp    { set @0 :Text; member @1 :Text; }
struct SetName  { set @0 :Text; }
# `desc @2` is reserved/unused on the wire; the broker ignores it.
struct Fault    { code @0 :Text; group @1 :Text; desc @2 :Text; }

# Retired wire layouts. Retain the field types and ordinals for decoding old
# clients; the broker rejects updateCheckAndMark without mutating state.
struct UpdateTicket {
  version       @0 :Text;   # expected `version:dbc`.`version_id`
  status        @1 :Text;   # `ota`.`status:dbc`
  updateVersion @2 :Text;   # `ota`.`update-version:dbc`
  origin        @3 :Text;   # `ota`.`state-origin:dbc`
}

struct UpdateResult {
  outdated @0 :Bool;   # the ticket no longer matches `version:dbc` — no write
  ack      @1 :Bool;   # the `ota` mark was written
}
struct RpcCall   { method @0 :Text; payload @1 :Data; deadlineMillis @2 :UInt64; }
struct RpcInvoke { callId @0 :UInt64; method @1 :Text; payload @2 :Data; }
struct RpcReply  { callId @0 :UInt64; payload @1 :Data; error @2 :Text; }

struct Op {
  union {
    push         @0 :Push;
    seedIfAbsent @1 :Push;
    setAdd       @2 :SetOp;
    setRemove    @3 :SetOp;
    topicPublish @4 :TopicPublish;
    faultRaise   @5 :Fault;
    faultClear   @6 :Fault;
    expire       @7 :Expire;
  }
}

struct Transaction { ops @0 :List(Op); }

struct Request {
  id @0 :UInt64;
  union {
    stateGet          @1  :Key;
    statePush         @2  :Push;
    stateSeedIfAbsent @3  :Push;
    stateSubscribe    @4  :KeyField;
    stateExpire       @5  :Expire;
    queueSend         @6  :QueueSend;
    queueReceive      @7  :QueueReceive;
    topicPublish      @8  :TopicPublish;
    topicSubscribe    @9  :TopicSubscribe;
    setAdd            @10 :SetOp;
    setRemove         @11 :SetOp;
    setHas            @12 :SetOp;
    setAll            @13 :SetName;
    setSubscribe      @14 :SetName;
    faultRaise        @15 :Fault;
    faultClear        @16 :Fault;
    transaction       @17 :Transaction;
    rpcCall           @18 :RpcCall;
    rpcRegister       @19 :Text;       # method name this connection serves
    rpcInvoke         @20 :RpcInvoke;  # broker -> registered handler
    rpcReply          @21 :RpcReply;   # handler -> broker
    status            @22 :Void;
    updateCheckAndMark @23 :UpdateTicket;  # retired; reserved ordinal
  }
}

# ----------------------------------------------------------------- response --

struct Status {
  settingsReady @0 :Bool;
  seededFields  @1 :UInt32;
}

struct Response {
  id    @0 :UInt64;
  ok    @1 :Bool;
  error @2 :Text;
  union {
    empty    @3  :Void;
    hash     @4  :Hash;          # stateGet
    changed  @5  :List(Text);    # statePush / seedIfAbsent / set* / fault*
    members  @6  :List(Text);    # setAll
    has      @7  :Bool;          # setHas
    payload  @8  :Data;          # queueReceive / rpc reply
    seq      @9  :UInt64;        # topicPublish
    status   @10 :Status;        # status
    seeded   @11 :List(Field);   # seedIfAbsent changed field values
    update   @12 :UpdateResult;  # retired; reserved ordinal
  }
}

# ------------------------------------------------------------------- notify --

struct StateDelta {
  key        @0 :StateKey;
  changed    @1 :List(Field);
  generation @2 :UInt64;  # the highest write generation in this delta
}
# `QueueItem` / `Notify.queueItem @1` are reserved/unused; Queue.receive replies
# with `Response.payload` directly.
struct QueueItem  { queue @0 :Text; payload @1 :Data; }
struct TopicEntry { topic @0 :Text; seq @1 :UInt64; payload @2 :Data; }
struct SetChange  { set @0 :Text; member @1 :Text; added @2 :Bool; }

struct Notify {
  union {
    stateDelta @0 :StateDelta;
    queueItem  @1 :QueueItem;   # reserved/unused
    topicEntry @2 :TopicEntry;
    setChange  @3 :SetChange;
  }
}
