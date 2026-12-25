# LiveMan HTTP API

Live777 Cluster Manager

## WHIP && WHEP

`POST` `/whip/:streamId`

Response: [201]

`POST` `/whep/:streamId`

Response: [201]

* * *

`PATCH` `/session/:streamId/:sessionId`

Response: [204]

`DELETE` `/session/:streamId/:sessionId`

Response: [204]

## Recording & Playback

Recording and playback related APIs (proxy and index listing)

### List Streams with Recording Index

`GET` `/api/playback`

Response: [200] `application/json`
```json
["camera01", "roomA", "web-0001"]
```

### List Index by Stream

`GET` `/api/playback/{stream}`

Response: [200] `application/json`
```json
[
  { "year": 2025, "month": 7, "day": 24, "mpd_path": "camera01/2025/07/24/manifest.mpd" }
]
```

### Get Segment File via Proxy

`GET` `/api/record/object/{path}`

- `path`: URL-encoded storage path of the recorded object (e.g. `camera01/2025/07/24/manifest.mpd`)

Response: [200] Binary media data, content-type inferred by extension (e.g. `application/dash+xml` for `.mpd`, `video/mp4` for `.m4s`/`.mp4`).


Response: [200] `application/dash+xml`
```xml
<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" ...>
  <!-- MPEG-DASH manifest content -->
</MPD>
```

### Get Segment File

Proxy access to recorded segment files.

`GET` `/api/record/object/{path}`

Path parameter: Storage path of the segment file (URL encoded)

Response: [200] Binary media data or [302] redirect to storage URL

## Node

`GET` `/api/nodes/`

Response: [200]

- `alias`: String, Alias must be unique
- `url`: String, Node API URL
- `status`: StringEnum("running" | "stopped"), Node contact health: the latest poll result for `poll` nodes (any HTTP response counts as reachable), the SSE connection state for `sse` nodes, and the discovery presence for net4mqtt nodes
- `accepting`: Boolean, whether unpinned new streams and automatic cascades may be placed on this node
- `draining`: Boolean, inverse of `accepting`; draining never blocks existing explicitly pinned streams or sessions
- `peerConnectionCount`: Integer, aggregate non-closed publisher/subscriber PeerConnections observed in the current node snapshot
- `peerConnectionLimit`: Optional integer configured by `max_peer_connections`
- `activeStreamCount`: Integer, streams with at least one non-closed publisher or subscriber session
- `ingressBps` / `egressBps`: Integer, aggregate current media bitrate from the node snapshot
- `lastSeenAt`: Integer or `null`, Unix time in milliseconds of the most recent successful node contact (refreshed by polls, SSE events, and SSE keepalive comments)
- `duration`: String, Round-trip of the latest node contact (e.g. `"12ms"`): the poll RTT for `poll` nodes, the SSE connect handshake RTT for `sse` nodes, or the `/api/info` fetch RTT whenever liveman refreshes the node's build info; `"-"` until the first successful contact
- `info`: Object, optional — the node's own `GET /api/info` build information (`version`, `gitHash`, `buildTime`, `features`), cached by liveman and refetched on reconnect; absent until the first successful fetch

For Example:

```json
[
  {
    "alias": "buildin-0",
    "url": "http://127.0.0.1:55581",
    "status": "running",
    "accepting": true,
    "draining": false,
    "peerConnectionCount": 12,
    "peerConnectionLimit": 2000,
    "activeStreamCount": 5,
    "ingressBps": 4200000,
    "egressBps": 16800000,
    "lastSeenAt": 1797000000000,
    "duration": "3ms",
    "info": {
      "version": "v0.10.2",
      "gitHash": "b789a64",
      "buildTime": "2026-09-28T10:00:00+00:00",
      "features": ["webui", "cascade", "recorder", "source-all"]
    }
  },
  {
    "alias": "buildin-1",
    "url": "http://127.0.0.1:55582",
    "status": "running",
    "accepting": true,
    "draining": false,
    "peerConnectionCount": 0,
    "peerConnectionLimit": null,
    "activeStreamCount": 0,
    "ingressBps": 0,
    "egressBps": 0,
    "lastSeenAt": 1797000000000,
    "duration": "5ms"
  },
  {
    "alias": "buildin-2",
    "url": "http://127.0.0.1:55583",
    "status": "stopped",
    "accepting": true,
    "draining": false,
    "peerConnectionCount": 0,
    "peerConnectionLimit": null,
    "activeStreamCount": 0,
    "ingressBps": 0,
    "egressBps": 0,
    "lastSeenAt": null,
    "duration": "-"
  }
]
```

### Drain or re-enable a node

`PUT` `/api/nodes/{alias}/state`

Request:

```json
{ "accepting": false }
```

Response: [200] `application/json` — the updated node view. Unknown aliases return `422` plain text (`requested media node does not exist`). With PostgreSQL (`--features postgres`), the policy is shared across all Liveman replicas and survives restarts; with file-backed SQLite, it survives single-instance restarts. Omitting `accepting` in `[[nodes]]` preserves the persisted policy (defaulting to `true` on first registration), while setting it explicitly overrides the database value on startup.

## Explicit Node Pinning

Callers can pin requests via `POST /whip/{stream}?nodes={alias}` and `POST /whep/{stream}?nodes={alias}`, or directly via `POST /api/whip/{alias}/{stream}` and `POST /api/whep/{alias}/{stream}`. Liveman routes strictly to the requested node(s) without silently falling back or cascading to an unrequested node, and persists returned session routes in the shared database (`liveman_session_routes`) so `PATCH`/`POST`/`DELETE /session/{stream}/{session}` (and `/layer`, which never evicts the session route on `DELETE`) work across replicas and restarts. Errors are returned as `text/plain`:

- `422 Unprocessable Entity` (`requested media node does not exist`): unknown alias (or none of `?nodes=` match a configured node)
- `502 Bad Gateway` (`requested media node is unhealthy` / `upstream node request failed`): pinned node is offline, upstream call failed, or upstream 2xx response lacked a valid `Location`
- `503 Service Unavailable` (`no available node`): matching online nodes have no capacity (or all unpinned nodes are draining)
- `404 Not Found` (`resource not exists`): stream or session route does not exist

### Cluster state lifecycle snapshot

`GET` `/api/cluster-state`

Response: [200] `application/json`

Returns aggregate counts and cleanup telemetry for replicated Liveman state (`sessionRouteCount`, `cascadeIntentCount`, `oldestSessionRouteUpdatedAtMs`, `oldestSessionRouteAgeMs`, `lastCleanupStartedAtMs`, `lastSuccessAtMs`, `lastRoutesDeleted`, `cleanupSkippedTotal`, `cleanupFailuresTotal`). No session IDs or stream names are exposed.

## Multi-Destination Cascade Intents

Liveman tracks desired cascade hops by `(stream, destination)` in `liveman_cascade_intents`, allowing draining destinations and multiple explicit fan-out targets to coexist without colliding.

### Create or update a cascade intent

`PUT` `/api/cascades/{stream}/{destination}`

Request:

```json
{
  "sourceNode": "edge-0",
  "recordingRequired": true
}
```

- `recordingRequired` (optional boolean): when `true`, prevents the idle reaper from tearing down the hop even with zero active viewers.
- Stream-scoped JWTs require management scope (`x`) matching `{stream}`.
- Returns `204 No Content`, or plain-text `400` (`sourceNode == destination`), `422` (unknown node), or `502` (offline node).

### Release a recording lease on a cascade intent

`DELETE` `/api/cascades/{stream}/{destination}/recording`

Clears `recordingRequired` without refreshing demand timestamp so the idle reaper can reclaim the hop once viewers leave. Requires management scope (`x`) matching `{stream}`. Returns `204 No Content`.

## Source

Source management is proxied to a named node (`{alias}`): liveman rewrites each request to the same path on that node and forwards it with the node's bearer token injected, so cluster clients manage per-node sources through liveman only. Request/response bodies are the node's liveion source API — see [live777 API / Source](/guide/live777-api#source). An unknown alias fails with [503].

`GET` `/api/sources/{alias}`

List the node's sources.

`POST` `/api/sources/{alias}/{stream}`

Create a source. On success liveman eagerly registers the stream→node mapping so WHEP routing sees it before the next node snapshot.

`GET` `/api/sources/{alias}/{stream}`

Get source info.

`DELETE` `/api/sources/{alias}/{stream}`

Delete the source.

`GET` `/api/sources/{alias}/{stream}/state`

Get the source runtime state.

`GET` `/api/sources/{alias}/{stream}/bitrate`

Get the encoder bitrate telemetry.

`GET` `/api/sources/{alias}/{stream}/tier`

Get the source quality tiers.

`POST` `/api/sources/{alias}/{stream}/tier`

Apply a source quality tier.

## Stream

### Get all Stream

**This API will merge all nodes streams**

`GET` `/api/streams/`

Response: [200]

- `id`: String, `streamId`
- `createdAt`: Int, `timestamp`
- `publish`: `Object(PubSub)`, about publisher
- `subscribe`: `Object(PubSub)`, about subscriber
- `(publish | subscribe).leaveAt`: Int, `timestamp`
- `(publish | subscribe).sessions`: Array, `sessions`
- `(publish | subscribe).sessions.[].id`: String, `sessionId`
- `(publish | subscribe).sessions.[].createdAt`: Int, `timestamp`
- `(publish | subscribe).sessions.[].state`: String, [RTCPeerConnection/connectionState](https://developer.mozilla.org/en-US/docs/Web/API/RTCPeerConnection/connectionState#value)
- `(publish | subscribe).sessions.[].cascade`: Optional(Object(Cascade)

For Example:

```json
[
  {
    "id": "push",
    "createdAt": 1719326206862,
    "publish": {
      "leaveAt": 0,
      "sessions": [
        {
          "id": "08c1f2a0a60b0deeb66ee572bd369f80",
          "createdAt": 1719326206947,
          "state": "connected"
        }
      ]
    },
    "subscribe": {
      "leaveAt": 1719326206862,
      "sessions": []
    }
  },
  {
    "id": "pull",
    "createdAt": 1719326203854,
    "publish": {
      "leaveAt": 0,
      "sessions": [
        {
          "id": "41b2c52da4fb1eed5a3bff9a9a200d80",
          "createdAt": 1719326205079,
          "state": "connected",
          "cascade": {
            "src": "http://localhost:7777/whep/web-0",
            "resource": "http://localhost:7777/session/web-0/aabc02240abfc7f4800e8d9a6f087808"
          }
        }
      ]
    },
    "subscribe": {
      "leaveAt": 1719326203854,
      "sessions": []
    }
  },
  {
    "id": "web-0",
    "createdAt": 1719326195910,
    "publish": {
      "leaveAt": 0,
      "sessions": [
        {
          "id": "0dc47d8da8eb0a64fe40f461f47c2a36",
          "createdAt": 1719326196264,
          "state": "connected"
        }
      ]
    },
    "subscribe": {
      "leaveAt": 0,
      "sessions": [
        {
          "id": "aabc02240abfc7f4800e8d9a6f087808",
          "createdAt": 1719326204997,
          "state": "connected"
        },
        {
          "id": "dab1a9e88b2400cfd4bcfb4487588ef3",
          "createdAt": 1719326206798,
          "state": "connected",
          "cascade": {
            "dst": "http://localhost:7777/whip/push",
            "resource": "http://localhost:7777/session/push/08c1f2a0a60b0deeb66ee572bd369f80"
          }
        },
        {
          "id": "685beee8650b761116b581a4a87ca9b9",
          "createdAt": 1719326228314,
          "state": "connected"
        }
      ]
    }
  }
]
```

### Get a Stream Details

**This API will return a stream in all nodes**

`GET` `/api/streams/:streamId`

Response: [200]

```json
{
  "buildin-1": {
    "id": "web-0",
    "createdAt": 1719415906241,
    "publish": {
      "leaveAt": 0,
      "sessions": []
    },
    "subscribe": {
      "leaveAt": 0,
      "sessions": [
        {
          "id": "04eaae154975b61d62fc2e81b2b0862f",
          "createdAt": 1719415906274,
          "state": "connected"
        }
      ]
    }
  },
  "buildin-0": {
    "id": "web-0",
    "createdAt": 1719415876416,
    "publish": {
      "leaveAt": 0,
      "sessions": [
        {
          "id": "6ea2c116b93dde47032c7ea19349dc78",
          "createdAt": 1719415876510,
          "state": "connected"
        }
      ]
    },
    "subscribe": {
      "leaveAt": 0,
      "sessions": [
        {
          "id": "369227db507bf2addbb55313e0eb99a0",
          "createdAt": 1719415885569,
          "state": "connected"
        }
      ]
    }
  }
}
```

### Streams SSE

**This API pushes the same merged view as `GET /api/streams/`**

`GET` `/api/sse/streams`

Server-Sent Events endpoint. Requires the same auth as admin routes.

Pushes the full merged snapshot of all streams (per-node snapshots merged by stream id) whenever the stored cluster state changes. Each SSE message is a JSON array of stream objects, in the same shape as `GET /api/streams/` (including the `statsScope` marking). The optional `?nodes=<alias>` query parameter (repeatable) restricts the view to the given nodes, exactly like `GET /api/streams/`.

The first message is sent when the connection is established; subsequent messages are sent on every state change, with identical consecutive payloads suppressed. Nodes updated by polling refresh on the poll cadence while at least one client is connected.

