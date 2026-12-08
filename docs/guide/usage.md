# Resource usage and standard costs

Liveion observes media; liveman owns cluster collection, TURN provider adapters
and standard network costs. This does not charge users or allocate invoices.
All endpoints require configured authentication and a wildcard operator token.
No statistics endpoint exposes SDP, candidate addresses or TURN credentials.
Usage endpoints bypass HTTP body trace logging, including credential issuance.

Everything on this page is compiled only with the `usage` feature (`--features
usage`); it is off by default. On liveman it is always active (the journal
lives in liveman's configured `database.url`); on liveion it activates only
where `[usage].database` is set. Without the feature, WHIP/WHEP signaling is
byte-identical to a build before metering existed.

## Liveion

```toml
[usage]
database = "/data/liveion-usage.wal" # append-only journal directory
node_id = "edge-1" # stable, unique node identity
```

`GET /api/usage?cursor=0&limit=256` returns `records`, `cursor`, `hasMore`,
`journalId`, and `warnings`. Optional `resourceId` filters the results.
Optional `ack` is the consumer's committed cursor: journal segments fully
below it are deleted on the next poll, so an acknowledged consumer shrinks
the edge journal instead of growing it forever. A journal nobody acks is
capped at 64 segments; the oldest un-acked segments are dropped with a
warning rather than filling the disk, and the drop is reported as
`journal_truncated_unacked` in `warnings`, so consumers see the gap instead
of replaying past it silently. `journalId` comes from a `generation`
file in the journal directory: replacing the directory creates a new identity
and consumers replay from zero. The journal is append-only frames
(`len/seq/JSON` per record) fsynced once per batch; a torn tail from an
interrupted write is truncated at startup, and the cursor is the logical
frame sequence, so deletion never renumbers anything.
`X-Live777-Usage` on a WHIP/WHEP POST is a JSON object containing optional
`resourceId`, `participantId`, `purpose`, and `operationId`. Values are opaque
ASCII identifiers (128 bytes each); metadata grants no permissions. Application
proxies must replace browser-supplied metadata with server-authorized values.
When metering is enabled, a malformed header is a fail-closed `400`; when
disabled, the header is ignored. The record retains session/stream/role,
node/boot identities and close reason.

Measurements are cumulative:

* `sfu.transport.{ingress,egress}.{bytes,packets}`: transport datagrams handled
  by the WebRTC stack, including STUN, DTLS, SRTP/SRTCP and retransmissions;
  excludes IP/UDP/TCP headers and TURN-client encapsulation outside this peer.
* `sfu.rtp.{ingress,egress}.payload_bytes`: WebRTC RTP statistics, a separate
  media view; never add to transport bytes.
* `sfu.datachannel.{ingress,egress}.payload_bytes`: application payload only,
  also a separate view.

`paths` retains each observed ICE candidate pair with traffic, its candidate
**types** and cumulative non-STUN datagram counters from the ICE handler. Path
IDs are hashed; raw addresses/credentials are not serialized. Missing types
remain `unknown`. A remote relay protocol is not inferred. STUN is included in
transport totals, excluded from path counters; the residual is not advertised
as an exact STUN-only measurement. Candidate-pair counter resets mark the
record incomplete rather than attributing an entire session to its last path.

Checkpoints run every two seconds, outside RTP forwarding, persisting all
sampled records as one fsynced batch of frames per tick. Every registered
publisher/subscriber (including cascade peers) is sampled and finalized through
the shared removal funnels; explicit deletion, replacement, timeout and stream
teardown retain records. Graceful shutdown closes and samples remaining peers.
Abrupt termination can lose the un-flushed tail. On restart old active rows
become `interrupted/incomplete`, not zero. Reconnects have new session IDs.
Pair history depends on the underlying stack retaining its candidate counters;
this is not a lossless packet-by-packet path event log.

## Liveman

```toml
[usage]
rates_file = "/etc/live777/network-rates.json"
# default_turn = "relay-eu"

[[usage.turns]]
kind = "coturn"
id = "relay-eu"
urls = ["turn:relay.example.com:3478?transport=udp"]
secret = "shared-turn-secret"

# Alternative:
# [[usage.turns]]
# kind = "cloudflare"
# id = "relay-cloud"
# account_id = "account-id"
# key_id = "turn-key-id"
# key_token = "turn-key-token"
# analytics_token = "analytics-token"
```

Provider secrets live in the operator-managed config file (the same as
`auth.tokens`); they are redacted from Debug output, so config dumps and
startup logs never print them.

Configure `[usage]` on every node. Liveman polls all known nodes, including
dynamically discovered ones, every five seconds. Data and source cursor/identity
commit atomically; the committed cursor is passed back as the node's retention
ack, so acknowledged journals stay small. Unavailable nodes leave a warning on
the unified API; a successful API request is not proof all nodes were
collected. Nodes with replaced journal directories have a new journal ID and
are replayed from zero — and never ack old-generation data away.

`GET /api/usage` has the same wire format. Updates replace the same record by
ID/revision. Never add successive snapshots or sum node and liveman views.
The center database — liveman's configured `database.url` via Sea-ORM, the
same connection as the rest of the service — retains the latest cumulative
version of every record; it has no automatic retention deletion. Back up the
database and manage storage explicitly. Consumers may replay from zero. Keep
this operator API internal.

Cascade sessions have `feature=cascade`, separate node identities and
credential-stripped source/destination origins when known. Charge or allocate
infrastructure transfer once by an explicit direction (typically sender
outbound); node work may include both endpoints. Applications supply opaque
resource metadata for participant and internal AI-audio subscribers separately.
An automatic cascade may have no application resource ID; keep that cost
unallocated instead of guessing a meeting from a reusable stream name.

### TURN scopes

`POST /api/usage/turn/credentials` accepts:

```json
{"context":{"resourceId":"meeting-opaque","participantId":"user-opaque","purpose":"camera"},"providerId":"relay-eu","ttl":3600}
```

It returns `scopeId` and `iceServers`. Attribution is persisted before issuing
credentials. TTL is bounded to 60–86400 seconds. Do not reuse scopes between
meetings. Cloudflare gets `customIdentifier=scopeId`; Coturn gets an expiring
`timestamp:scopeId` username. A scope may have several allocations.
When `default_turn` is set, attributed WHIP/WHEP requests through liveman
receive managed TURN credentials in their ICE Link headers automatically.
The provider must be a configured `[[usage.turns]]` entry, and attributed
signaling depends on the TURN provider being reachable.
For clients requiring ICE servers before the offer, call the credential API
first. Unattributed requests retain legacy ICE behavior.

Canonical TURN metrics (directions viewed **from the TURN server**):

| Metric | Direction |
| --- | --- |
| `turn.client.ingress.bytes` | TURN client → TURN |
| `turn.client.egress.bytes` | TURN → TURN client |
| `turn.peer.ingress.bytes` | peer/SFU → TURN |
| `turn.peer.egress.bytes` | TURN → peer/SFU |

Do not sum all four as unique media bytes. Cloudflare only provides the client
side and currently prices client egress, including authenticated TURN overhead;
missing peer values are absent, not zero. Coturn exposes both sides. Hosting
network costs may include outbound on both sides, and differ in IP overhead.
Rate configuration must document that accounting boundary.

Cloudflare GraphQL is queried by account/key/customIdentifier over the scope
lifetime, with repeated lookback for 24 hours after credential expiry. Analytics
is delayed (the provider currently documents roughly 30 seconds), provisional,
and not an invoice. Results replace cumulative scope records; they are never
added to estimates from SFU relay paths. Failed GraphQL responses leave existing
observations intact and expose a collection warning. This first implementation
has a 10,000-row guard and no automatic historical invoice ingestion. Extend
lookback or replay deliberately if provider reporting is delayed further.

### Coturn companion

Enable Coturn `redis-statsdb`, then run the `coturn-usage` binary:

```sh
coturn-usage \
  --redis-url redis://127.0.0.1/ \
  --instance-id turn-process-unique-id \
  --provider-id relay-eu \
  --database /data/coturn-outbox.wal \
  --liveman-url http://liveman:8888 \
  --liveman-token "$OPERATOR_TOKEN"
```

Use a stable ID for each **Coturn process lifetime**; keep it across companion
restarts, change it when Coturn restarts. The companion consumes native
`total_traffic` and `total_traffic/peer` Redis events, merges both halves, writes
a durable local outbox, and retries authenticated snapshot uploads. Periodic
`/traffic` events are interval deltas and deliberately not used as totals.
The POST `/api/usage/turn/coturn` also supports trusted collectors supplying
cumulative `CoturnSnapshot` JSON with source revision, process/allocation/scope
IDs, nullable side counters, and completeness/final flags.

Redis Pub/Sub does not replay gaps. The durable outbox protects events already
received, not events lost before collection; keep scopes with no observations
pending, and use a durable native event/log bridge if stricter guarantees are
required. Coturn process crashes may lose final totals. This adapter reports
allocation final totals, not live per-allocation billing. Prometheus is for
monitoring; do not enable unbounded ephemeral username labels for accounting.

## Cost rates

A JSON array contains versioned `Rate` objects:

```json
[{"id":"example-v1","provider":"live777","model":"","feature":"media",
  "metric":"sfu.transport.egress.bytes","currency":"CNY",
  "unitQuantity":1000000000,"unitCostNanos":800000000}]
```

This is an **illustrative** rate, not a vendor quote. Provider matches a node
measurement's provider (`live777`) or a configured TURN provider ID. Empty model
or feature is a wildcard; more specific selectors override the same metric.
Use decimal GB (1e9 bytes) or GiB (1073741824) explicitly. Amounts are integer
billionths of the specified currency; calculate with u128, round once per
cumulative record. Rates are frozen when a record is first seen. Never sum
currencies or add token subset prices to their parent totals. Missing rates
are `unpriced`, not free. Zero is valid only with an explicit zero-price rate.
This is standard metered network cost, not actual provider invoices, monthly
free allowances, fixed host rental, taxes, FX conversion or a retail multiplier.
