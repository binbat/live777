# Resource usage

Liveion observes media; liveman owns cluster collection. live777 only meters
media traffic — pricing and billing belong to the consuming application. There
are no rates, currencies, cost lines or invoices anywhere in this system.
TURN providers (coturn, Cloudflare) are the application's own infrastructure:
provider credentials and analytics stay outside live777.

All endpoints require configured authentication and a wildcard operator token.
No statistics endpoint exposes SDP, candidate addresses or credentials.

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
`journalId`, and `warnings`. Optional `ack` is the consumer's committed
cursor and must be paired with `ackJournalId` from the same page; the node
ignores acknowledgements for a different journal generation. Journal segments
fully below it are deleted on the next poll, so an
acknowledged consumer shrinks the edge journal instead of growing it forever.
A journal nobody acks is capped at 64 segments; the oldest un-acked segments
are dropped with a warning rather than filling the disk, and the drop is
reported as `journal_truncated_unacked` in `warnings`, so consumers see the
gap instead of replaying past it silently. The warning survives node restarts.
`journalId` comes from a
`generation` file in the journal directory: replacing the directory creates a
new identity and consumers replay from zero. The journal is append-only frames
(`len/seq/JSON` per record) fsynced once per batch; a torn tail from an
interrupted write is truncated at startup, and the cursor is the logical
frame sequence, so deletion never renumbers anything. Records carry
session/stream/role, node/boot identities and the close reason — there is no
client-supplied attribution: applications correlate sessions to their own
resources externally by session id.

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

Checkpoints ride the manager's two-second stats tick — one sampling loop
feeding both the metrics and the usage plane — persisting all sampled
records as one fsynced batch of frames per tick. Every registered
publisher/subscriber (including cascade peers) is sampled and finalized through
the shared removal funnels; explicit deletion, replacement, timeout and stream
teardown retain records. Graceful shutdown closes and samples remaining peers.
Abrupt termination can lose the un-flushed tail. On restart old active rows
become `interrupted/incomplete`, not zero. Reconnects have new session IDs.
Pair history depends on the underlying stack retaining its candidate counters;
this is not a lossless packet-by-packet path event log.

## Liveman

Configure one provider for each TURN service whose traffic liveman should
collect:

```toml
[[usage.turns]]
kind = "coturn"
id = "relay-eu"
urls = ["turn:relay.example.com:3478?transport=udp"]
secret = "shared-turn-secret"

# Or use Cloudflare's managed TURN service:
# [[usage.turns]]
# kind = "cloudflare"
# id = "relay-cloud"
# account_id = "account-id"
# key_id = "turn-key-id"
# key_token = "turn-key-token"
# analytics_token = "analytics-token"
```

Provider secrets are redacted from configuration debug output.

Liveman polls all known nodes, including dynamically discovered ones, every
five seconds. Data and source cursor/identity commit atomically; the committed
cursor and journal ID are passed back as the node's retention ack, so a stale
cursor cannot truncate a replacement journal. Nodes with replaced journal
directories are replayed from zero. Node journal-loss warnings are kept in the
unified API alongside collection-health warnings while the node stays on that
journal generation — the node forgets them when its journal is replaced, so
liveman drops the replaced generation's warnings too. A successful API request
is not proof that all nodes were collected without data loss.

`GET /api/usage` has the same wire format. Updates replace the same record by
ID/revision. Never add successive snapshots or sum node and liveman views.
The center database — liveman's configured `database.url` via Sea-ORM, the
same connection as the rest of the service — retains the latest cumulative
version of every record; it has no automatic retention deletion. Back up the
database and manage storage explicitly. Consumers may replay from zero. Keep
this operator API internal.

`GET /api/usage/totals` is the O(1) rollup for dashboards: all-time totals
grouped by node/stream/measurement key, accumulated in the same transaction
as each import from the accepted per-record deltas (replays never
double-count). Summing an edge node's feed is meaningless once acks have
truncated its journal — this rollup is the only honest cluster total. Rows
are keyed by the node's configured `node_id`, which is not necessarily the
liveman alias. The liveman dashboard shows these totals on the streams
overview.

Cascade sessions have `feature=cascade`, separate node identities and
credential-stripped source/destination origins when known. Attribute
infrastructure transfer once by an explicit direction (typically sender
outbound); node work may include both endpoints. Correlate participant and
internal AI-audio subscribers externally by session id. An automatic cascade
has no application resource ID; keep that traffic unallocated instead of
guessing a meeting from a reusable stream name.

Applications correlate media sessions to their own resources externally by
session id (the WHIP/WHEP response Location). The managed TURN credential API
can additionally record opaque meeting/participant context and issue a scoped
Coturn or Cloudflare credential. Keep raw personal data out of that context.

### TURN scopes

`POST /api/usage/turn/credentials` accepts:

```json
{"context":{"resourceId":"meeting-opaque","participantId":"user-opaque","purpose":"camera"},"providerId":"relay-eu","ttl":3600}
```

It returns `scopeId` and `iceServers`. Attribution is persisted before issuing
credentials. TTL is bounded to 60–86400 seconds. Do not reuse scopes between
meetings. Cloudflare gets `customIdentifier=scopeId`; Coturn gets an expiring
`timestamp:scopeId` username. A scope may have several allocations.
For clients requiring ICE servers before the offer, call the credential API
first. This is the only way scopes are issued — WHIP/WHEP signaling does not
inject credentials automatically. The provider must be a configured
`[[usage.turns]]` entry, and attribution depends on the TURN provider being
reachable.

Canonical TURN metrics (directions viewed **from the TURN server**):

| Metric | Direction |
| --- | --- |
| `turn.client.ingress.bytes` | TURN client → TURN |
| `turn.client.egress.bytes` | TURN → TURN client |
| `turn.peer.ingress.bytes` | peer/SFU → TURN |
| `turn.peer.egress.bytes` | TURN → peer/SFU |

Do not sum all four as unique media bytes. Cloudflare only provides the client
side; missing peer values are absent, not zero. Coturn exposes both sides.
Hosting network costs may include outbound on both sides, and differ in IP
overhead; accounting configuration must document that boundary.

Cloudflare GraphQL is queried once per TURN key per minute — grouped by
customIdentifier instead of once per scope — and rows are distributed to the
scopes liveman issued, on a collector task separate from node polling so a slow
provider never starves it. The query window covers the scopes' lifetime, with
repeated lookback for 24 hours after credential expiry; expired scope registry
entries are then deleted (marker records remain in the journal). Analytics is
delayed (the provider currently documents roughly 30 seconds), provisional,
and not an invoice. Results replace cumulative scope records; they are never
added to estimates from SFU relay paths. Failed GraphQL responses leave existing
observations intact and expose a collection warning. Each key query has a
10,000-row guard and there is no automatic historical invoice ingestion. Extend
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
`total_traffic` and `total_traffic/peer` Redis events, merges both halves in
memory (the outbox is replayed once at startup), writes a durable local outbox,
and uploads snapshots in batches, retrying durably. Periodic
`/traffic` events are interval deltas and deliberately not used as totals.
The POST `/api/usage/turn/coturn` accepts a single snapshot or an array
(up to 256) of cumulative `CoturnSnapshot` JSON with source revision,
process/allocation/scope IDs, nullable side counters, and completeness/final
flags.

Redis Pub/Sub does not replay gaps. The durable outbox protects events already
received, not events lost before collection; keep scopes with no observations
pending, and use a durable native event/log bridge if stricter guarantees are
required. Coturn process crashes may lose final totals. This adapter reports
allocation final totals, not live per-allocation billing. Prometheus is for
monitoring; do not enable unbounded ephemeral username labels for accounting.

