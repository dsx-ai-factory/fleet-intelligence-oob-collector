# Architecture

This page explains what runs, what one collection cycle does, and how the collector keeps BMCs and credentials safe.

## What runs

| Component | What it does |
| --- | --- |
| OOB collector | Collects hardware inventory and GPU attestation evidence from BMCs over Redfish and uploads them to Fleet Intelligence |
| [NICo hardware health](https://github.com/NVIDIA/infra-controller/tree/main/crates/health) | Collects BMC metrics and logs |
| Telemetry gateway | Signs in to Fleet Intelligence and forwards NICo's metrics and logs |

With static targets, the collector and bundled NICo health read the same target list and credentials file, so you configure each BMC once:

```text
target list + credentials file
    ├─► OOB collector ──► Fleet Intelligence inventory and attestation APIs
    │       └─ request scheduler ──► BMC Redfish endpoints
    │
    └─► NICo config generator ──► NICo hardware health
                                             │
                                      metrics and logs
                                             ▼
                                      telemetry gateway
                                             ▼
                                   Fleet Intelligence telemetry API
```

In NICo mode, deployed through Helm, the OOB collector discovers BMCs through NICo REST and sends inventory and attestation Redfish requests through NICo's authenticated BMC proxy. The collector authenticates to the proxy with mTLS, identifies each target by BMC MAC, and uses no local BMC credentials. Operators run the collector alongside the site's existing health and telemetry services. TCP latency probes still connect directly to the discovered BMC IP for geolocation tracking. See [target source configuration](configuration.md#target-source) for access and configuration requirements.

Each machine is identified by its BMC MAC address, from configuration through inventory, attestation, and telemetry.

## A collection cycle

When the collector starts, it exchanges its service key for a Fleet Intelligence session, then runs its first cycle right away. Each cycle does the following:

1. **Reload configuration.** In static mode, the collector re-reads the target list and BMC credentials file. In NICo mode, it discovers the current targets and reads the proxy TLS files for each collection phase. If the new configuration is invalid, it skips the cycle rather than collect from an outdated target list.
2. **Collect inventory.** The collector reads many BMCs in parallel and uploads finished nodes in small batches while collection continues. A batch is sent when it has as many nodes as `bmcCollector.targetConcurrency`, after 30 seconds, or when inventory collection ends.
3. **Measure latency.** After reading each BMC, the collector measures how long a TCP connection to it takes and includes the result in that node's inventory. See [network latency measurement](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/crates/bmc-inventory/README.md#network-latency-measurement).
4. **Collect attestation.** For each BMC, the collector asks Fleet Intelligence for a one-time nonce, collects signed GPU evidence from the BMC, and uploads it. This step runs even if some inventory failed. Fleet Intelligence verifies the evidence against the model and firmware details from inventory, so a machine's inventory must have been uploaded at least once.
5. **Wait.** The collector waits for `bmcCollector.intervalSeconds` (24 hours by default), then starts the next cycle.

On `SIGINT` or `SIGTERM`, the collector stops collecting, uploads the inventory it has already finished, completes uploads that are in progress, and exits. It doesn't start new attestation uploads.

## When things fail

The collector keeps whatever it could collect, and reports failures node by node.

- **Part of a BMC fails.** If one area, such as memory or firmware, can't be read, the rest of the node's inventory is still uploaded, and the failure is listed in `domainErrors`. Fleet Intelligence keeps its previously stored data for that area. See the [domain error contract](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/crates/bmc-inventory/README.md#domain-error-contract).
- **A request times out or the BMC is busy.** If a read times out, loses its connection, or gets `429`, `502`, `503`, or `504`, the collector sends it again after about 1 and then 2 seconds. Requests that change BMC state, such as the attestation measurement request, are sent once.
- **A BMC rejects the password.** Every rejected login counts toward the BMC's account lockout, which also locks out other clients that share the account. When a password request returns `401 Unauthorized`, inventory, attestation and the session API skip that username and password for the same BMC until the next cycle. The session API also remembers a rejected login across cycles. A token `401` does not block password requests. A new password from the credentials file is still tried, and costs one more failed login if the BMC rejects it too.
- **A whole BMC fails.** If the BMC can't be read at all, for example because its Redfish service is down or it rejected the password, the collector holds the node back, waits five minutes, reloads the credentials file, and collects it once more. Attestation does the same for a BMC that rejected the password, or where the BMC or any GPU's evidence kept failing transiently. Only the second result is uploaded, unless it read nothing and the first read part of the node's inventory, in which case the first is kept. If neither read anything, the node is uploaded with a `targetError` and no inventory. On shutdown during the wait or the second attempt, held inventory nodes whose second attempt hasn't finished are uploaded as they were; attestation stops without uploading.
- **An upload is partly rejected.** The collector logs whether Fleet Intelligence accepted or rejected each node, or didn't confirm it either way. One bad node doesn't hold back the rest of its batch, and later batches still run unless the collector is shutting down or can't enroll again.
- **A nonce request fails.** That BMC's attestation is skipped until the next cycle. Skipped BMCs are logged and counted.
- **The Fleet Intelligence session expires.** If an upload or nonce request is rejected with `401 Unauthorized`, the collector enrolls again with the service key and retries once. This also applies to the attestation retry pass.
- **A BMC password changes.** If a BMC rejects the login during attestation, the collector reloads the credentials file and, if the password changed, retries once, using the same nonce and evidence.

## Request limits

The collector protects BMCs from overload. By default, it reads 64 BMCs at a time, sends at most 2 simultaneous requests and 10 requests per second to any one BMC, and allows short bursts of up to 10 requests. At most 64 × 2 = 128 requests are in flight in total.

Inventory, attestation and Redfish session requests share these limits. The scheduler takes turns between BMCs and between the three queues on each BMC. NICo schedules its own requests separately, and these limits don't cover it.

See [collection settings](configuration.md#collection-settings) to change the limits.

## Security

**Credentials.** Passwords live only in the credentials file. The Helm values and the collector and NICo configuration generated from them refer to the file by path and never copy passwords into it. With Helm, the file is mounted from a Kubernetes Secret.

**Kubernetes workloads.** All workloads run as non-root, with read-only root filesystems, no Linux capabilities, and no Kubernetes API token. The collector and NICo restart with `Recreate`, so two copies never collect at the same time; the gateway can be scaled out and uses rolling updates. A NetworkPolicy allows traffic to the gateway's OTLP ports (4317 and 4318) only from pods in the same release and namespace, if your cluster's network plugin enforces NetworkPolicies.

**URLs in BMC data.** BMCs sometimes include full URLs in their responses. Before inventory or attestation data leaves the collector, whether as an upload, JSON, or a table, the collector strips the host, credentials, and query string from Redfish resource links and from URLs inside error and status messages. Links that can't be parsed are replaced with `[URL_REDACTED]`. Inventory fields that are meant to hold addresses, hostnames, and MACs are kept, and attestation evidence and certificates are not changed. This removes URLs only; it doesn't detect other kinds of secrets in BMC text.

## HTTP target provider

Serve targets and shared Redfish session tokens alongside collection:

```bash
bmc-collector run --config config.toml --backend-url https://api.example.com \
  --server-mode unix
```

Set `FLEETINT_SERVICE_KEY` for collection. The API is disabled by default. Unix mode listens on `/run/fleetint/targets.sock` unless you set `--server-socket`. Use a dedicated parent directory owned by the collector, with group access for NICo health and mode `0750`. This limits access while the collector binds the socket and sets its permissions. The socket has mode `0660`; its permissions control API access. Startup removes a stale socket, and shutdown removes the owned socket. An active listener or a non-socket file is preserved and causes startup to fail. Collection and serving share shutdown handling.

| Route | Request and response |
| --- | --- |
| `GET /v1/targets` | Returns a `targets` array. Each device has an `id` (currently the canonical BMC MAC), `kind`, `name`, `compute_zone`, `node_group`, `labels`, and a `bmc` object with `mac`, `ip`, and effective `port`. |
| `POST /v1/targets/{id}/bmc/token` | Send the discovered `bmc` object as `expected_bmc` to obtain `{"type":"session","token":"..."}`. Cache the token in memory and use it as the BMC's `X-Auth-Token`. |

### Discovery and refresh

Enabling the API keeps the usual collection checks. For static targets, configure at least one usable BMC and provide valid credentials for each surviving target before startup.

Discovery publishes a snapshot at startup and at the start of each subsequent collection cycle. The default collection interval is 24 hours. The API serves the latest snapshot until discovery publishes another one. If discovery, label validation, or credential-file loading fails, the collector logs the failure and the API keeps serving the previous snapshot. Enabling the API does not change the discovery schedule.

- Discovery ignores invalid names and placement fields. It skips all targets that share a BMC MAC or the same BMC IP and effective port.
- Each target’s labels override shared labels with the same key. NICo health applies its own label rules and maps placement fields to telemetry labels.
- NICo mode supports listing targets only. It uses the BMC proxy, rejects local `[credentials]`, and cannot issue session tokens.

### Session tokens and recovery

Session requests honor the same BMC forward proxy and bypass settings as inventory and attestation. Login, verification and logout each use one dispatcher slot. Returning a cached token requires no BMC request. The collector allows up to 32 logins at a time across all BMCs. The client verifies BMC certificates unless you pass `--insecure-tls`. Keep tokens out of logs and persistent storage. Sessions have no periodic renewal or keepalive.

| What you see | What to do |
| --- | --- |
| Token request returns `409` | Refresh the target list and retry with the current `expected_bmc`. An empty request object skips the connection check. |
| A BMC returns `401` for a resource request | Send the token as `rejected_token`. The provider checks the session and returns the same token if it still works. |
| A BMC returns `403` | Check the account’s permissions for that resource. |
| A login returns `502` and the provider logs “no safe Location for logout” | Check the BMC’s Redfish SessionService response. The BMC may have created a session that the collector cannot safely delete. Subsequent requests return `503` even after a password change. Correct the response before restarting the collector or removing and rediscovering that endpoint. |
| Session verification returns `502` | Check BMC connectivity and the provider logs. An inconclusive check preserves the session. |
| Either endpoint returns `503` during shutdown | Keep existing clients and retry discovery after the collector restarts. A successful empty list means discovery found no targets. |
| The target list still shows old devices | Check the collection interval and the latest collection cycle logs for discovery or credential-file errors. |
| One target’s token request returns `503` | Retry with backoff if the BMC already has 32 token requests in progress, the collector has 32 pending logins, or the request queue is full. Otherwise, check its credential profile and recent login failures. If a profile disappears after startup, the target stays visible but token requests fail until discovery publishes valid credentials. |
| A token request returns `504` | The 20-second wait expired. Queued requests stop waiting. A login already in progress can still finish. |

The provider reads the credentials file before creating a session. At the next discovery, it retires the session if the resolved username or password differs from the one used to log in. After a BMC login returns `401`, the provider blocks further logins with that username and password for the same BMC. A later token request can use changed credentials without waiting for the next collection cycle. The block is held in memory and ends if the target is removed or the collector restarts. Transient login failures trigger a 60-second wait. The provider replaces a rejected session at most once per minute. If the replacement also proves invalid, requests return `503` for the rest of that minute.

On graceful shutdown, the provider stops issuing tokens and allows up to 10 seconds in total to finish requests and delete BMC sessions. If cleanup times out, remaining sessions may persist until the BMC expires them.

See the [two-route API contract](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/crates/target-provider/openapi.yaml) for target fields and response statuses.

## Host packages

The experimental `fleetint-oob` host package runs the same three components as
`fleetint-oob-collector`, `fleetint-nico-health`, and `fleetint-otel-gateway` systemd
services, grouped by `fleetint-oob.target` for full-stack start and stop. The
`run-nico` launcher replaces the Kubernetes init container and renders a private
configuration under `/run/fleetint-nico-health`. These services run as the dedicated non-root `fleetint-oob` account with
systemd sandboxing; the gateway
listens only on loopback. Rust binaries are built statically with musl and the
gateway with Go's CGO disabled; package builds verify no ELF interpreter or
shared-library requirements remain. See the [host package prototype](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/packages/README.md)
for installation, credentials, and validation limits.
