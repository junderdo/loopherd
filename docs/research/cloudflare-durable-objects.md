# Cloudflare Durable Objects — limits for the cloud authority

Read 2026-12-05 for LH-732 / D211. All Cloudflare docs pages were read as raw markdown (`.../index.md`) on that date; the pages' own `dateModified` values are noted in Sources. Workerd source was read at `cloudflare/workerd` main, commit `cf5c5f4ba246ebc29223c6c838b7f28cb1a08033`. Workerd is the open-source runtime, not the production service, so it is used only to corroborate numbers, never to override docs.

Plan assumed throughout: SQLite-backed Durable Objects (the only backend available to new accounts and to the Free plan). Hibernatable WebSocket API throughout.

## Answer

| # | Question | Answer | Source |
|---|---|---|---|
| 1 | Max concurrent WebSockets per DO | Hibernation API: hard cap of 32,768 per object, and "the CPU and memory usage of a given workload may further limit the practical number". No number is documented for the standard (non-hibernating) API. Throughput: soft limit of 1,000 requests/s per object, "not guaranteed"; overload returns an "overloaded" error. | [State API `acceptWebSocket`](https://developers.cloudflare.com/durable-objects/api/state/#acceptwebsocket); [Limits FAQ](https://developers.cloudflare.com/durable-objects/platform/limits/#how-much-work-can-a-single-durable-object-do); [Rules: message throughput](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#message-throughput-limits) |
| 2a | Memory | 128 MB per isolate (not per invocation). Several DOs of one class may share an isolate and its 128 MB; billing charges 128 MB per DO regardless. Docs do not give a separate per-DO cap. | [Workers limits: Memory](https://developers.cloudflare.com/workers/platform/limits/#memory); [Pricing footnote 5](https://developers.cloudflare.com/durable-objects/platform/pricing/#compute-billing); [In-memory state](https://developers.cloudflare.com/durable-objects/reference/in-memory-state/) |
| 2b | Storage | SQLite-backed: 10 GB per object; unlimited per account on Paid, 5 GB total on Free; unlimited objects. Row/string/BLOB 8 MB; KV-API key+value combined 8 MB; 100 columns/table; statement 100 KB; 100 bound params. KV-backed (legacy, only for accounts that already have one): key 2 KiB, value 128 KiB, 50 GB per account. | [Limits](https://developers.cloudflare.com/durable-objects/platform/limits/#sqlite-backed-durable-objects-general-limits), [SQL limits](https://developers.cloudflare.com/durable-objects/platform/limits/#sql-storage-limits) |
| 2c | WebSocket message size | Incoming: 32 MiB (raised from 1 MiB on 2025-10-25). Outgoing: no limit documented. | [Limits table](https://developers.cloudflare.com/durable-objects/platform/limits/#sqlite-backed-durable-objects-general-limits); [Release notes 2025-10-25](https://developers.cloudflare.com/durable-objects/release-notes/); [Workers WebSocket API note](https://developers.cloudflare.com/workers/runtime-apis/websockets/) |
| 2d | CPU time | 30 s per invocation (HTTP request, WebSocket message, or alarm) by default, configurable to 5 min via `limits.cpu_ms`. Alarm handler wall time 15 min. | [Limits FAQ: CPU](https://developers.cloudflare.com/durable-objects/platform/limits/#can-i-increase-durable-objects-cpu-limit); [Wall time table](https://developers.cloudflare.com/durable-objects/platform/limits/#wall-time-limits-by-invocation-type) |
| 3 | Hibernation | Sockets stay connected; in-memory state is reset and the constructor re-runs on wake. Per-socket `serializeAttachment` survives (16,384 bytes max, structured-clone value). Up to 10 tags per socket, 256 chars each, queried with `getWebSockets(tag)`. `setWebSocketAutoResponse` replies without waking (request and response each max 2,048 chars). Wakes on: incoming message, alarm, request. Hibernates after 10 s idle if eligible; the documented 70-140 s figure is eviction of a non-hibernateable object, not a socket idle timeout. A cursor and device ID fit in an attachment (and a device tag). | [WebSockets: how hibernation works](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#how-hibernation-works); [serializeAttachment](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#websocketserializeattachment); [State API](https://developers.cloudflare.com/durable-objects/api/state/#getwebsockets); [Lifecycle](https://developers.cloudflare.com/durable-objects/concepts/durable-object-lifecycle/#durable-object-lifecycle-state-transitions) |
| 4 | Alarms | One alarm per object; `setAlarm` overwrites. At-least-once; retried on uncaught exception with exponential backoff from 2 s, up to 6 retries. An alarm wakes a hibernated/inactive object (constructor runs first). An alarm can run DO code only: read/write storage, `getWebSockets()` and `send()` on connected host sockets, or outbound `fetch()`. It cannot dial a host. | [Alarms](https://developers.cloudflare.com/durable-objects/api/alarms/#background); [setAlarm](https://developers.cloudflare.com/durable-objects/api/alarms/#setalarm); [alarm()](https://developers.cloudflare.com/durable-objects/api/alarms/#alarm) |
| 5 | Fit of one-DO-per-herd | Fits with large headroom on every documented limit (see section 5). Single-threaded, input/output gates give ordered, durable-before-ack sequencing. Add a user-level directory DO for herd listing/tenancy. Different granularity only if cross-herd atomicity, >~1,000 req/s per herd, ~10 GB of history per herd, or thousands of sockets. | [Rules: gates](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#understand-how-input-and-output-gates-work); [Architecture guidance](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#find-the-right-granularity) |
| 6 | Cost, solo user | About $5.00/month (the Workers Paid minimum) with $0 of DO overage under the stated assumptions; estimated usage is under 10% of each included quota. Free plan also has DOs (SQLite only) and would probably fit if hibernation works. Arithmetic in section 6. | [DO Pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/); [Workers Pricing](https://developers.cloudflare.com/workers/platform/pricing/) |
| 7 | Unconfirmed | See "Unconfirmed". Notable: the per-DO Free storage limit contradicts itself on the Limits page, no outgoing message-size limit is documented, and the edge WebSocket idle timeout has no stated number. | below |

## 1. WebSocket concurrency and throughput

- Hard cap, Hibernation API: "The WebSocket Hibernation API permits a maximum of 32,768 WebSocket connections per Durable Object, but the CPU and memory usage of a given workload may further limit the practical number of simultaneous connections." ([State API, `acceptWebSocket`](https://developers.cloudflare.com/durable-objects/api/state/#acceptwebsocket)). As read 2026-12-05. I did not find this number in the workerd files I checked (`actor-state.c++/.h`, `web-socket.c++/.h`), so only the docs support it.
- The WebSockets best-practices page says only that a DO can "connect thousands of clients per instance" ([Use WebSockets](https://developers.cloudflare.com/durable-objects/best-practices/websockets/)). No cap is documented for standard-API sockets.
- Throughput: "An individual Object has a soft limit of 1,000 requests per second." Throughput varies with work per request; a DO that "receives too many requests will, after attempting to queue them, return an overloaded error" ([Limits FAQ](https://developers.cloudflare.com/durable-objects/platform/limits/#how-much-work-can-a-single-durable-object-do)). The rules page repeats it: "This is not guaranteed throughput" ([Rules](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#message-throughput-limits)).
- Message cost: "Sending many small messages can overwhelm a single Durable Object. This happens even if the total data volume is small." Docs recommend batching 10-100 logical messages per frame ([WebSockets: batching](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#batch-messages-to-reduce-overhead)).
- Fan-out is measured separately: "Incoming requests per second and outbound messages per second measure different work" ([Architecture guidance: Message throughput](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#step-2-size)).
- Overload error text from the 2024-09-07 release note: "Too many requests for the same object within a 10 second window" ([Release notes](https://developers.cloudflare.com/durable-objects/release-notes/)).

## 2. Memory, storage, message size, CPU

### Memory
- "Each isolate can consume up to 128 MB of memory ... This limit is per-isolate, not per-invocation." If exceeded, in-flight requests complete and a new isolate is created ([Workers limits: Memory](https://developers.cloudflare.com/workers/platform/limits/#memory)).
- "If your account creates many instances of a single Durable Object class, Durable Objects may run in the same isolate on the same physical machine and share the 128 MB of memory. These Durable Objects are still billed as if they are allocated a full 128 MB" ([Pricing, footnote 5](https://developers.cloudflare.com/durable-objects/platform/pricing/#compute-billing)).
- "For most accounts, a Durable Object is typically the only Durable Object in its isolate. However ... Different object IDs do not guarantee separate isolates." Only one thread runs JS per isolate, so synchronous work in one object can delay others ([Architecture guidance](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#shared-isolates)).
- "Memory is measured per isolate (which can host multiple Durable Objects), not per object" ([In-memory state](https://developers.cloudflare.com/durable-objects/reference/in-memory-state/)).
- Implication: keep the log out of memory. Use SQLite as source of truth; do not cache history in class fields.

### Storage (SQLite-backed, quoted from [Limits](https://developers.cloudflare.com/durable-objects/platform/limits/#sqlite-backed-durable-objects-general-limits))

| Item | Limit |
|---|---|
| Number of Objects | Unlimited (within an account or of a given class) |
| Storage per account | Unlimited (Workers Paid) / 5GB (Free) |
| Storage per class | Unlimited |
| Storage per Durable Object | 10 GB |
| Key size / Value size | "Key and value combined cannot exceed 8 MB" |
| Max string, BLOB or table row size | 8 MB |
| Columns per table / statement length / bound params | 100 / 100 KB / 100 |
| Classes per account | 500 (Paid) / 100 (Free) |

- Storage is measured in decimal GB (1 GB = 1,000,000,000 bytes) (Limits footnote 2).
- Full storage: writes fail with `database or disk is full: SQLITE_FULL`; "Read operations ... will continue to work, and `DELETE` operations will also succeed" ([Limits FAQ](https://developers.cloudflare.com/durable-objects/platform/limits/#what-happens-when-a-durable-object-exceeds-its-storage-limit)).
- Empty SQLite database is about 12 KB; each write stores nominal metadata that counts as billable storage until `deleteAll()` ([Pricing FAQ](https://developers.cloudflare.com/durable-objects/platform/pricing/#does-an-empty-table--sqlite-database-contribute-to-my-storage)).
- KV-backed (legacy): key 2 KiB, value 128 KiB, 50 GB account storage, available only to accounts that already have a KV-backed namespace. Not usable for D211 (new accounts cannot create it).
- Built-in storage cache: Cloudflare's blog says it keeps "up to several megabytes" in memory ([official blog](https://blog.cloudflare.com/durable-objects-easy-fast-correct-choose-three/)).

### WebSocket message size
- Incoming: "32 MiB (only for received messages)" ([Limits](https://developers.cloudflare.com/durable-objects/platform/limits/#sqlite-backed-durable-objects-general-limits)); over-size gets close code 1009 ([Workers WebSockets](https://developers.cloudflare.com/workers/runtime-apis/websockets/)). Release note 2025-10-25: "The maximum WebSocket message size limit has been increased from 1 MiB to 32 MiB."
- Outgoing: not documented (see Unconfirmed).
- Corroboration, workerd `src/workerd/api/web-socket.c++` line 937: `static constexpr size_t WEBSOCKET_MAX_MESSAGE_SIZE = 32u << 20;`, with a feature flag `getIncreaseWebsocketMessageSize()` raising it to `128u << 20` ([source](https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/api/web-socket.c%2B%2B#L937)). The flag is not in the docs I read; do not rely on it.

### CPU
- "By default, the maximum CPU time per Durable Objects invocation (HTTP request, WebSocket message, or Alarm) is set to 30 seconds", raisable via `limits.cpu_ms` up to 300,000 ms. CPU time excludes waiting on I/O ([Limits FAQ](https://developers.cloudflare.com/durable-objects/platform/limits/#can-i-increase-durable-objects-cpu-limit)).
- Each incoming request or WebSocket message resets the CPU budget to 30 s (Limits footnote 4).
- Alarm handler wall time: 15 minutes ([Limits: wall time](https://developers.cloudflare.com/durable-objects/platform/limits/#wall-time-limits-by-invocation-type)).

## 3. WebSocket Hibernation

Behavior (all [Use WebSockets](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#how-hibernation-works) unless noted):
- "When a Durable Object receives no events (such as alarms or messages) for a short period, it is evicted from memory. During hibernation: WebSocket clients remain connected to the Cloudflare network; In-memory state is reset; When an event arrives, the Durable Object is re-initialized and its `constructor` runs."
- Idle timing, from [Lifecycle](https://developers.cloudflare.com/durable-objects/concepts/durable-object-lifecycle/#durable-object-lifecycle-state-transitions): "Idle, in-memory hibernateable ... Currently, it is after 10 seconds of inactivity." And: "While in the idle, in-memory, non-hibernateable state, after 70-140 seconds of inactivity ... the Durable Object will be evicted entirely from memory". So "100 seconds" is the second case, not the hibernation path. Hibernated sockets are not dropped by eviction: "Objects in the hibernated state keep their Websocket clients connected, and the runtime decides if and when to transition the object to the inactive state".
- Hibernation requires all of: no `setTimeout`/`setInterval`; no unfinished I/O or `waitUntil` promise and no open outbound connection; no standard WebSocket API (`ws.accept()`); no in-flight request/event (Lifecycle). Alarms, incoming requests and scheduled callbacks prevent hibernation while active.
- `serializeAttachment(value)`: structured-clone value; "Maximum serialized size is 16,384 bytes"; "Serialized attachments persist through hibernation as long as the WebSocket remains healthy"; "If either side closes the connection, attachments are lost"; later mutation of `value` is not retained unless called again. For larger data use storage and keep the key as the attachment ([serializeAttachment](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#websocketserializeattachment)). Workerd corroborates: `MAX_ATTACHMENT_SIZE = 1024 * 16` ([web-socket.h L812](https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/api/web-socket.h#L812)).
- `deserializeAttachment()` returns the most recent value or `null`.
- Tags: `acceptWebSocket(ws, tags)` takes an optional `Array<string>`: "Each tag is a maximum of 256 characters and there can be at most 10 tags associated with a WebSocket." `getWebSockets(tag?)` filters by tag; `getTags(ws)` returns them ([State API](https://developers.cloudflare.com/durable-objects/api/state/#acceptwebsocket)). Workerd: `MAX_TAGS_PER_CONNECTION = 10`, `MAX_TAG_LENGTH = 256` ([actor-state.h L883-884](https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/api/actor-state.h#L883)). Duplicate tags are ignored.
- `getWebSockets()` "may still return WebSockets even after `ws.close` has been called" while in `CLOSING` ([State API](https://developers.cloudflare.com/durable-objects/api/state/#getwebsockets)).
- Auto-response: "`setWebSocketAutoResponse` sets an automatic response ... If a request is received matching the provided request then the auto-response will be returned without waking WebSockets in hibernation and incurring billable duration charges." Request and response are "limited to 2,048 characters each" ([State API](https://developers.cloudflare.com/durable-objects/api/state/#setwebsocketautoresponse)). One request/response pair applies to all sockets of the object.
- Protocol ping frames: "Incoming ping frames receive automatic pong responses. Ping/pong handling does not interrupt hibernation. The `webSocketMessage` handler is not called for control frames" ([Automatic ping/pong handling](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#automatic-pingpong-handling)).
- Outgoing WebSockets from a DO do not hibernate, and an open outbound connection prevents eviction for up to 15 minutes.
- Code deploys: "Connections accepted with the WebSocket Hibernation API remain connected when a Durable Object adopts new code after hibernating. A forced code update disconnects WebSockets attached to the running instance. This happens when a `deferred` code update's `max_delay` is reached before hibernation, or when the code update strategy is set to `immediate`." ([Use WebSockets, callout "WebSocket disconnection during code updates"](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#websocket-standard-api)). So a hibernated socket survives a deploy under the `deferred` strategy only if the object hibernates before `max_delay` (default 300 s) runs out; a busy herd object that stays active past `max_delay` still drops its sockets. Deferral is also best effort: "Cloudflare does not guarantee that every operation finishes or that an object keeps running its current code for the entire `max_delay`" ([Code updates: limitations](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/#limitations); the [Lifecycle](https://developers.cloudflare.com/durable-objects/concepts/durable-object-lifecycle/#code-updates) page adds "the object can reset earlier"). Design for disconnects on every deploy, not only in the forced and `immediate` cases.

Cursor and device ID per socket (design reading of the above, not a documented pattern for this exact use):
- Yes. Store `{deviceId, cursor}` as the attachment (well under 16,384 bytes) and tag the socket (for example `dev:<id>`, `herd-client`) so `getWebSockets("dev:<id>")` finds it after wake.
- Because attachments die with the socket, a reconnecting client must present its own cursor; the authority should also keep a durable per-device last-acked cursor in SQLite if it needs one across reconnects.
- Server shutdown behavior matters for resume logic: "When a Durable Object shuts down, WebSocket connections are terminated automatically" ([Lifecycle: shutdown behavior](https://developers.cloudflare.com/durable-objects/concepts/durable-object-lifecycle/#shutdown-behavior)); code updates, runtime updates and host moves can trigger this. Cloudflare's network docs also say it "may restart servers, which terminates WebSockets connections" and "will close a WebSocket connection when no data is transmitted in either direction for a period of time", recommending a client-side heartbeat ([Network: WebSockets](https://developers.cloudflare.com/network/websockets/#idle-timeout)). So: heartbeat plus reconnect-with-cursor must be a core path, not an edge case.

## 4. Alarms

All from [Alarms](https://developers.cloudflare.com/durable-objects/api/alarms/#background) as read 2026-12-05:
- "Each Durable Object is able to schedule a single alarm at a time by calling `setAlarm()`."
- "If you call `setAlarm` when there is already one scheduled, it will override the existing alarm." For many logical timers, store a schedule in storage and re-arm the single alarm for the earliest ([scheduling multiple events](https://developers.cloudflare.com/durable-objects/api/alarms/#scheduling-multiple-events-with-a-single-alarm)).
- "Alarms have guaranteed at-least-once execution and are retried automatically when the `alarm()` handler throws." "Retries are performed using exponential backoff starting at a 2 second delay from the first failure with up to 6 retries allowed." Retries "only apply to the most recent `setAlarm()` call" and to uncaught exceptions. `alarmInfo` has `retryCount` and `isRetry`.
- Workerd's local scheduler agrees: `ALARM_RETRY_START_SECONDS = 2`, `ALARM_RETRY_MAX_TRIES = 6` ([worker-interface.h L153-154](https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/io/worker-interface.h#L153)); delay doubles per retry (`RETRY_START_SECONDS << backoff`) with up to 25% jitter (`RETRY_JITTER_FACTOR = 0.25`, [alarm-scheduler.h L66](https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/server/alarm-scheduler.h#L66)). Jitter is not in the docs.
- Docs advice: catch exceptions in `alarm()` and schedule a new alarm, otherwise "a sufficiently long outage ... can exhaust the limited number of retries, causing the alarm to not be re-run in the future until the next time you call `setAlarm`."
- "Only one instance of `alarm()` will ever run at a given time per Durable Object instance."
- Duplicate fires: "In rare cases, alarms may fire more than once. Your `alarm()` handler should be safe to run multiple times" ([Rules: idempotent alarms](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#make-alarm-handlers-idempotent)). Alarms do not repeat; call `setAlarm` again.
- Wake behavior: "if the Durable Object wakes up after being inactive, the constructor is invoked before the `alarm` handler" (setAlarm note). Lifecycle: "the first incoming request or event (like an alarm) will execute the `constructor()`". Do not call `setAlarm` unconditionally in the constructor.
- Billing: an alarm invocation counts as a request; `setAlarm()` is one row written ([Pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)). No per-account alarm quota is documented (docs only contrast with Cron Trigger per-account limits).
- Spending limit: held alarms older than seven days are deleted ([Spend management: alarm recovery](https://developers.cloudflare.com/durable-objects/platform/spend-management/#alarm-recovery)).
- An alarm interrupted by `abort()` retries by default unless `{ retryAlarm: false }` ([State API](https://developers.cloudflare.com/durable-objects/api/state/#abort)).

What an alarm can do for "wake a host" (D211): it runs the DO's own code, nothing more. The docs describe no mechanism for a DO to open a connection to a client. Inside `alarm()` the DO can (inference from the documented APIs):
1. Call `this.ctx.getWebSockets(tag)` and `ws.send(...)` to a host whose hibernated socket is still open. The alarm wakes the DO, the constructor re-runs, and the socket set is available (State API `getWebSockets`). The host needs an open outbound WebSocket to the authority, which suits NAT.
2. Call `fetch()` to an external push or webhook endpoint (outbound subrequest; see [Workers limits: Subrequests](https://developers.cloudflare.com/workers/platform/limits/#subrequests)). A pending outbound request prevents hibernation until it completes, up to 15 minutes ([Lifecycle](https://developers.cloudflare.com/durable-objects/concepts/durable-object-lifecycle/)).
3. Write storage (for example mark a mailbox item due or expire a lock) so that a host sees it on its next connect.
A host that is asleep with no open socket and no push channel cannot be reached. The alarm is a durable timer inside the herd, not a path to the host.

## 5. Fit: one object per herd

Documented properties that support it:
- Single-threaded and globally unique: "Each Durable Object is a single-threaded, globally-unique instance with its own persistent storage" ([Rules](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/)); "Each Durable Object has a globally-unique name" ([What are DOs](https://developers.cloudflare.com/durable-objects/concepts/what-are-durable-objects/)). `getByName(herdId)` routes all clients to one instance. The docs' own sizing test: "the atom is the largest unit you need to update atomically, and the smallest unit you can serve on its own" ([Architecture guidance](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#find-the-right-granularity)).
- Input gates: "While a storage operation is executing, no events shall be delivered to the object except for storage completion events" (Cloudflare blog; docs paraphrase in [Rules: gates](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#understand-how-input-and-output-gates-work)). Output gates: "When a storage write operation is in progress, any new outgoing network messages will be held back until the write has completed ... If the write ultimately fails, the outgoing network messages will be discarded" ([blog](https://blog.cloudflare.com/durable-objects-easy-fast-correct-choose-three/)). The docs say output gates "hold outgoing network messages (responses, fetch requests)". Whether `ws.send` is held by the output gate is not stated in the docs pages I read; the blog says "outgoing network messages" (see Unconfirmed).
- Caution from the same page: "Input gates only protect during storage operations. Non-storage I/O like `fetch()` ... allows other requests to interleave" ([Rules: avoid race conditions](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#avoid-race-conditions-with-non-storage-io)). Assign the sequence number and write the row in one synchronous SQL step (no `fetch()` or other non-storage await in between).
- Idempotent writes: a unique index on the client-generated ID, plus insert-or-ignore, fits SQLite. Note index cost: "every row update of an index counts as an additional row" for billing ([SQLite storage API](https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/#sql-api)).
- Location: "Durable Objects do not currently change locations after they are created" and are created near the first request; a `locationHint` is respected on the first `get()` only ([Data location](https://developers.cloudflare.com/durable-objects/reference/data-location/#provide-a-location-hint)). For three herds used from desktop, laptop and phone this is a fixed round-trip cost per herd, chosen by wherever the herd was first touched. Pre-creating a herd far from where it is used hurts latency (same page).

Headroom against D211's stated load (my arithmetic, assumption: ~1 KB per event including index overhead):

| Dimension | Limit | D211 estimate | Margin |
|---|---|---|---|
| Sockets per herd | 32,768 hibernatable | about 5 (2-3 hosts + 1-2 clients) | ~6,500x |
| Requests/s per object | soft 1,000 | thousands of events/day is about 0.04/s average; even a 100 events/s burst is 10% | large |
| Storage per object | 10 GB | at 10,000 events/day for one herd: 10 MB/day, about 1,000 days (~2.7 years) to 10 GB; at 1,000/day about 27 years | years; "keep all history" is viable in v1 |
| Row / value | 8 MB | herd TOML and ledger entries are small text | large |
| CPU per message | 30 s | a SQL insert and a broadcast is milliseconds | large |
| Memory | 128 MB shared per isolate | no history in memory; a few KB per socket | large |

What would force a different granularity (using Cloudflare's own decision tree: "broadcast or socket count -> fan-out tree; write rate -> hash shards; storage growth -> time buckets or child objects; mixed workloads -> split by responsibility", [Step 7](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#step-7-scale)):
- Per-herd throughput beyond a measured target below the 1,000 req/s soft limit: shard writes. But sharding breaks one total order, which D211's single sequence number depends on; so this would be a protocol change, not a tuning step. Docs also warn: "When not to split further ... The split would require a transaction across the new objects" ([Architecture guidance](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#when-not-to-split)).
- Storage nearing 10 GB: only reachable by an unusually busy herd; the documented answer is time buckets or child objects. Full storage still allows reads and deletes, so a later compaction path stays open ([Limits FAQ](https://developers.cloudflare.com/durable-objects/platform/limits/#what-happens-when-a-durable-object-exceeds-its-storage-limit)).
- Socket count: not a realistic force at a handful of devices per herd.
- Cross-herd atomicity (moving a handoff between herds, shared locks): needs a bigger atom or a coordinator.
- Herd listing and tenancy: docs say "Tenants and users make good parents and per-entity databases" ([Architecture guidance](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#find-the-right-granularity)) and describe a parent that "coordinates and tracks children" so "Listing matches only queries the parent (children stay hibernated)" ([Rules: parent-child](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#use-parent-child-relationships-for-related-entities)). Listing herds by waking every herd object would incur a request per herd, so a per-user directory DO (or D1/KV outside the hot path) should hold herd metadata. Keep it "bounded and off the hot path" ([Architecture guidance](https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/#step-4-compose)). A single global DO for all users would be the anti-pattern ([Rules: global singleton](https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/#do-not-use-a-single-durable-object-as-a-global-singleton)).
- Auth: validate tokens in the front Worker so invalid requests are not billed against the DO ([Use WebSockets: validate requests in a Worker](https://developers.cloudflare.com/durable-objects/best-practices/websockets/#websocket-standard-api)).

## 6. Cost for one solo user

Prices (as read 2026-12-05, [DO Pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/)):

| Item | Free plan | Workers Paid |
|---|---|---|
| Requests | 100,000/day | 1 M/month, then $0.15/M. Counts HTTP, RPC sessions, WebSocket messages, alarm invocations |
| Duration | 13,000 GB-s/day | 400,000 GB-s/month, then $12.50/M GB-s; 128 MB billed per object (0.125 GB) |
| Rows read | 5 M/day | 25 B/month, then $0.001/M |
| Rows written | 100,000/day | 50 M/month, then $1.00/M |
| Stored data | 5 GB total | 5 GB-month, then $0.20/GB-month |
| Minimum | none | $5/month for the account ([Workers pricing](https://developers.cloudflare.com/workers/platform/pricing/)) |

- WebSocket billing: "a 20:1 ratio is applied to incoming WebSocket messages ... 100 WebSocket incoming messages would be charged as 5 requests". Outgoing messages and incoming protocol pings are free. Creating the connection is a request.
- Duration: "Idle objects that qualify for hibernation are not billed for duration, even before the runtime has hibernated them." `accept()` (standard API) bills the whole connection time. Auto-response messages "will not incur additional wall-clock time".
- Rounding: billable usage "is rounded up to the next billable unit" (docs example: 500,000 GB-s becomes 1,000,000 GB-s).
- Free plan: SQLite-backed only; exceeding any free limit makes further operations of that type fail; daily limits reset 00:00 UTC.
- Storage billing for SQLite-backed objects: pricing page says it "will be enabled in January 2026, with a target date of January 7, 2026 (no earlier)". Treated as live here; see Unconfirmed.
- Worker in front: WebSocket upgrades count as one Worker request each; "WebSocket messages routed through a Worker do not count as requests"; Paid includes 10 M Worker requests/month ([Workers pricing](https://developers.cloudflare.com/workers/platform/pricing/)). No egress charge (same page).

Assumptions (mine; not from Cloudflare):
- 3 herds, 5 sockets each (3 hosts + 2 clients), 15 sockets total, mostly idle.
- 3,000 events/day total (1,000 per herd) = 90,000/month, about 1 KB stored per event (payload plus index overhead).
- Each event costs 4 incoming messages (the write itself, plus ack/cursor/subscribe traffic): 12,000/day = 360,000/month.
- 10 reconnects per socket per day (laptop sleep, phone): 150/day = 4,500/month.
- 20 alarms per herd per day: 60/day = 1,800/month.
- 25 ms of handler wall time per message; 0.5 s per connect/replay; 0.5 s per alarm.
- Keepalive: app-level ping every 30 s per socket via `setWebSocketAutoResponse`: 15 sockets x 2,880/day = 43,200/day = 1,296,000/month.
- Per event, 3 rows written (log row, unique-index row on client write ID, one state row); per reconnect, 10,000 rows read (generous snapshot plus replay).

Arithmetic:
1. Requests: connects 4,500 + alarms 1,800 + messages 360,000 / 20 = 18,000 => 24,300/month. If auto-response pings were billed at 20:1 too: + 1,296,000 / 20 = 64,800 => 89,100. Both are far under 1,000,000 included => $0.00.
2. Duration (hibernating): messages 360,000 x 0.025 s = 9,000 s; connects 4,500 x 0.5 = 2,250 s; alarms 1,800 x 0.5 = 900 s; total 12,150 s x 0.125 GB = 1,519 GB-s versus 400,000 included => $0.00.
3. Duration sensitivity, if hibernation never happens (for example a stray `setInterval`, or using `accept()`): 3 herds x 2,592,000 s (30 days) x 0.125 GB = 972,000 GB-s. Minus 400,000 = 572,000, rounded up to 1,000,000 billable => 1 x $12.50 = $12.50/month. So the hibernation discipline is worth about $12.50/month, and on the Free plan it decides viability (3 x 86,400 x 0.125 = 32,400 GB-s/day against 13,000/day).
4. Rows written: 90,000 x 3 = 270,000 + 1,800 `setAlarm` rows = 271,800/month against 50 M included => $0.00. (Free: about 9,060/day against 100,000.)
5. Rows read: 4,500 reconnects x 10,000 = 45,000,000/month against 25 B included => $0.00. (Free: 1.5 M/day against 5 M.)
6. Stored data: 90,000 x 1 KB = 90 MB/month; about 1.08 GB after 12 months, against 5 GB-month included => $0.00 for roughly the first 4 years of all-history retention at this rate (5 GB / 90 MB = ~55 months).
7. Total: $5.00 (Workers Paid subscription) + $0.00 = about $5.00/month. Reference point: Cloudflare's own Example 1 is "$0.15 (requests) + $0.00 (compute duration) + minimum $5/mo usage = $5.15 per month".

Free-plan reading: all quotas hold with hibernation (requests 810/day vs 100,000; duration about 51 GB-s/day vs 13,000). Free plan would fail if hibernation is defeated (item 3). Whether Free-plan DOs inherit the Workers Free 10 ms CPU limit is not stated for DOs (see Unconfirmed).

Keepalive: protocol ping frames are answered by the runtime without waking and are not billed. Browser JavaScript cannot send protocol ping frames (general WebSocket API knowledge, not from these docs), so web clients and the CLI would use an application-level string with `setWebSocketAutoResponse("ping", "pong")`: it is answered "without waking WebSockets in hibernation and incurring billable duration charges". The 30 s interval above is my choice; Cloudflare gives no idle-timeout figure.

## Unconfirmed

Items with no primary-source answer, and what I checked:
- Standard (non-hibernating) WebSocket cap per DO: no number found on [Use WebSockets](https://developers.cloudflare.com/durable-objects/best-practices/websockets/), [Limits](https://developers.cloudflare.com/durable-objects/platform/limits/), [State](https://developers.cloudflare.com/durable-objects/api/state/). Moot if hibernation API is used.
- Whether incoming WebSocket messages count against the 1,000 req/s soft limit: the Limits FAQ says "requests per second" only; the architecture page says incoming requests/s and outbound messages/s "measure different work". Not stated explicitly.
- Outgoing WebSocket message size limit: only "32 MiB (only for received messages)" is documented.
- Dedicated per-DO memory: docs give 128 MB per isolate and say objects may share an isolate; no per-object cap is stated.
- Free-plan per-object storage: Limits table shows 10 GB per object with footnote "Accounts on the Workers Free plan are limited to 5 GB total", but the FAQ says "10 GB on Workers Paid, or 1 GB on the Free plan". The page contradicts itself.
- KV-API key+value size on SQLite-backed DOs: Limits says 8 MB combined; the Architecture guidance "Limits at a glance" table says "2 MB combined". Contradiction; the Limits page is named the source of truth, so 8 MB is used.
- Pricing page footnote 4 for KV-backed storage says deletes are "unmetered" while the same table lists $1.00/M for delete requests. Irrelevant to SQLite-backed D211.
- Whether SQLite storage billing is live: the pricing page (modified 2026-11-13) and release notes (2026-01-07 entry) still say "will be enabled ... target date of January 7, 2026 (no earlier)". No page I read states that it was switched on. The cost estimate treats it as billed; at D211's volume the result is $0 either way.
- Whether incoming auto-response messages count toward the 20:1 request billing: the pricing note only says they "will not incur additional wall-clock time, and so they will not be charged" (a duration statement). Estimate shows both cases.
- Whether `ws.send()` on a hibernatable socket is held by the output gate until a preceding SQL write is durable. Docs say output gates hold "outgoing network messages (responses, fetch requests)"; the blog says "any new outgoing network messages". Test before relying on "ack only after durable".
- Whether `serializeAttachment` is synchronously durable or billed as a storage write: docs say it "persist[s] through hibernation as long as the WebSocket remains healthy" and nothing about billing.
- Cloudflare edge WebSocket idle timeout: [Network: WebSockets](https://developers.cloudflare.com/network/websockets/#idle-timeout) says Cloudflare closes WebSockets after "a period of time" with no data and gives no number. Not stated whether an auto-response exchange counts as traffic (likely, but unconfirmed). The "100 seconds" figure is not in any DO page I read.
- Whether a Workers runtime update disconnects a hibernated object's sockets. The Use WebSockets callout answers only code updates. [Code updates: limitations](https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/#limitations) says "A code update strategy does not delay restarts unrelated to code updates, such as Workers runtime updates", and [Lifecycle: shutdown behavior](https://developers.cloudflare.com/durable-objects/concepts/durable-object-lifecycle/#shutdown-behavior) lists runtime updates as a shutdown cause and says "When a Durable Object shuts down, WebSocket connections are terminated automatically". No page says whether that applies to an object already hibernated, though Lifecycle says hibernated objects "keep their Websocket clients connected". Assume it disconnects.
- Alarm retry jitter and abandonment details beyond "up to 6 retries": jitter comes only from workerd; production behavior assumed to match but not documented. Production alarm concurrency with `webSocketMessage` handling is not described beyond "only one instance of `alarm()`" (and the `abort` note saying an alarm can run "concurrently with another request").
- Whether Free-plan DO invocations are held to the Workers Free 10 ms CPU limit: the Limits FAQ says DOs "have the same per invocation CPU limits as any Workers do", and the Workers limits page shows 10 ms on Free. Not stated for DOs on Free specifically.
- Anchors: some anchors are slugs derived from headings because the captured "On this page" lists were empty. Anchors confirmed by Cloudflare's own in-page links: `#durable-object-lifecycle-state-transitions`, `#when-does-a-durable-object-incur-duration-charges`, `#can-i-increase-durable-objects-cpu-limit`, `#shared-isolates`, `#step-2-size`, `#step-7-scale`, `#provide-a-location-hint`, `#memory`, `#cpu-time`, `#subrequests`. Checked against the live pages' HTML on 2026-12-09 (LH-817): `#when-not-to-split`, `#limitations` (Code updates), `#code-updates` and `#shutdown-behavior` (Lifecycle), `#websocket-standard-api`. Others (for example `#setalarm`, `#alarm`, `#idle-timeout`, `#understand-how-input-and-output-gates-work`, `#step-4-compose`) follow the heading text and the site's slug pattern but were not clicked.

## Sources

Cloudflare docs, all fetched 2026-12-05 (`dateModified` from page JSON-LD where present):
- Limits: https://developers.cloudflare.com/durable-objects/platform/limits/ (modified 2026-11-13)
- Pricing: https://developers.cloudflare.com/durable-objects/platform/pricing/ (modified 2026-11-13)
- Spending limits: https://developers.cloudflare.com/durable-objects/platform/spend-management/ (modified 2026-11-13)
- Use WebSockets (Hibernation API): https://developers.cloudflare.com/durable-objects/best-practices/websockets/
- Durable Object State API: https://developers.cloudflare.com/durable-objects/api/state/
- Alarms: https://developers.cloudflare.com/durable-objects/api/alarms/
- Lifecycle of a Durable Object: https://developers.cloudflare.com/durable-objects/concepts/durable-object-lifecycle/ (modified 2026-10-30)
- What are Durable Objects: https://developers.cloudflare.com/durable-objects/concepts/what-are-durable-objects/
- In-memory state: https://developers.cloudflare.com/durable-objects/reference/in-memory-state/ (modified 2026-06-29)
- SQLite-backed storage API: https://developers.cloudflare.com/durable-objects/api/sqlite-storage-api/
- Rules of Durable Objects: https://developers.cloudflare.com/durable-objects/best-practices/rules-of-durable-objects/
- Architecture guidance: https://developers.cloudflare.com/durable-objects/best-practices/architecture-guidance/
- Data location: https://developers.cloudflare.com/durable-objects/reference/data-location/
- Durable Objects code updates: https://developers.cloudflare.com/durable-objects/deployments/durable-objects-code-updates/ (fetched 2026-12-09 for LH-817)
- Durable Objects release notes: https://developers.cloudflare.com/durable-objects/release-notes/
- Changelog, billing for SQLite storage (2025-12-12): https://developers.cloudflare.com/changelog/post/2025-12-12-durable-objects-sqlite-storage-billing/
- Workers limits: https://developers.cloudflare.com/workers/platform/limits/
- Workers pricing: https://developers.cloudflare.com/workers/platform/pricing/
- Workers WebSocket API: https://developers.cloudflare.com/workers/runtime-apis/websockets/
- Network WebSockets (idle timeout): https://developers.cloudflare.com/network/websockets/ (modified 2026-08-14)

Official Cloudflare blog (used where docs are silent on the gate definitions and cache size):
- Durable Objects: Easy, Fast, Correct — Choose three: https://blog.cloudflare.com/durable-objects-easy-fast-correct-choose-three/

Workerd source (commit cf5c5f4ba246ebc29223c6c838b7f28cb1a08033; corroboration only):
- https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/api/web-socket.h (`MAX_ATTACHMENT_SIZE`, L812)
- https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/api/web-socket.c%2B%2B (`WEBSOCKET_MAX_MESSAGE_SIZE`, L937)
- https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/api/actor-state.h (`MAX_TAGS_PER_CONNECTION`, `MAX_TAG_LENGTH`, L883-884)
- https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/io/worker-interface.h (`ALARM_RETRY_*`, L153-154)
- https://github.com/cloudflare/workerd/blob/cf5c5f4ba246ebc29223c6c838b7f28cb1a08033/src/workerd/server/alarm-scheduler.h and `.c++` (backoff, jitter)
