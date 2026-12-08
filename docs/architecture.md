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

In NICo mode, deployed through Helm, the OOB collector discovers BMCs through NICo REST and sends inventory and attestation Redfish requests through NICo's authenticated BMC proxy. The collector authenticates to the proxy with mTLS, identifies each target by BMC MAC, and uses no local BMC credentials. Operators run the collector alongside the site's existing health and telemetry services. TCP latency probes still connect directly to the discovered BMC IP for geolocation tracking. See [endpoint source configuration](configuration.md#endpoint-source) for access and configuration requirements.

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
- **A BMC rejects the password.** Every rejected login counts toward the BMC's account lockout, which also locks out other clients that share the account. After a `401 Unauthorized`, neither inventory nor attestation sends that password to the BMC again until the next cycle. The collector sends one BMC's requests one at a time, so each rejected password costs one failed login per cycle. A new password from the credentials file is still tried, and costs one more failed login if the BMC rejects it too.
- **A whole BMC fails.** If the BMC can't be read at all, for example because its Redfish service is down or it rejected the password, the collector holds the node back, waits five minutes, reloads the credentials file, and collects it once more. Attestation does the same for a BMC that rejected the password, or where the BMC or any GPU's evidence kept failing transiently. Only the second result is uploaded, unless it read nothing and the first read part of the node's inventory, in which case the first is kept. If neither read anything, the node is uploaded with a `targetError` and no inventory. On shutdown during the wait or the second attempt, held inventory nodes whose second attempt hasn't finished are uploaded as they were; attestation stops without uploading.
- **An upload is partly rejected.** The collector logs whether Fleet Intelligence accepted or rejected each node, or didn't confirm it either way. One bad node doesn't hold back the rest of its batch, and later batches still run unless the collector is shutting down or can't enroll again.
- **A nonce request fails.** That BMC's attestation is skipped until the next cycle. Skipped BMCs are logged and counted.
- **The Fleet Intelligence session expires.** If an upload or nonce request is rejected with `401 Unauthorized`, the collector enrolls again with the service key and retries once. This also applies to the attestation retry pass.
- **A BMC password changes.** If a BMC rejects the login during attestation, the collector reloads the credentials file and, if the password changed, retries once, using the same nonce and evidence.

## Request limits

The collector protects BMCs from overload. By default, it reads 64 BMCs at a time, sends at most 2 simultaneous requests and 10 requests per second to any one BMC, and allows short bursts of up to 10 requests. At most 64 × 2 = 128 requests are in flight in total.

Inventory and attestation share these limits. The scheduler takes turns between BMCs and between inventory and attestation, so one slow BMC or one busy workflow can't hold up the others. NICo schedules its own requests separately, and these limits don't cover it.

See [collection settings](configuration.md#collection-settings) to change the limits.

## Security

**Credentials.** Passwords live only in the credentials file. The Helm values and the collector and NICo configuration generated from them refer to the file by path and never copy passwords into it. With Helm, the file is mounted from a Kubernetes Secret.

**Kubernetes workloads.** All workloads run as non-root, with read-only root filesystems, no Linux capabilities, and no Kubernetes API token. The collector and NICo restart with `Recreate`, so two copies never collect at the same time; the gateway can be scaled out and uses rolling updates. A NetworkPolicy allows traffic to the gateway's OTLP ports (4317 and 4318) only from pods in the same release and namespace, if your cluster's network plugin enforces NetworkPolicies.

**URLs in BMC data.** BMCs sometimes include full URLs in their responses. Before inventory or attestation data leaves the collector, whether as an upload, JSON, or a table, the collector strips the host, credentials, and query string from Redfish resource links and from URLs inside error and status messages. Links that can't be parsed are replaced with `[URL_REDACTED]`. Inventory fields that are meant to hold addresses, hostnames, and MACs are kept, and attestation evidence and certificates are not changed. This removes URLs only; it doesn't detect other kinds of secrets in BMC text.

## HTTP endpoint provider

Serve BMC endpoints and shared Redfish session tokens alongside collection:

```bash
bmc-collector run --config config.toml --backend-url https://api.example.com \
  --server-mode unix --server-socket /run/fleetint/endpoints.sock
```

Set `FLEETINT_SERVICE_KEY` for collection. The API is disabled by default. For Unix serving, create the socket's parent directory and arrange shared group access for the collector and NICo health. The socket has mode `0660`; its permissions control API access. Startup removes a stale socket, and shutdown removes the owned socket. An active listener or a non-socket file is preserved and causes startup to fail. Collection and serving share shutdown handling.

For TCP on the same host, use `--server-mode tcp`; it listens on `127.0.0.1:9412` using HTTP. Use `--server-address` to select another literal IP and port. Bindings beyond loopback require TLS and a client CA that authorizes every connecting client:

```bash
bmc-collector run --config config.toml --backend-url https://api.example.com \
  --server-mode tcp --server-address 0.0.0.0:9412 \
  --server-tls-cert /run/secrets/endpoints/server.crt \
  --server-tls-key /run/secrets/endpoints/server.key \
  --server-client-ca /run/secrets/endpoints/client-ca.crt
```

Use a dedicated client CA: any certificate it signs with client-authentication usage can access the token route. The server certificate must cover the hostname or IP in NICo's provider URL. TLS is optional on loopback; setting `--server-client-ca` also enables mandatory client authentication there. Certificates and keys are loaded at startup; restart the collector and NICo after rotating their provider TLS material. Unix socket permissions and cleanup apply only to Unix serving.

| Route | Request and response |
| --- | --- |
| `GET /v1/endpoints` | Returns `{"endpoints":[...]}` with canonical BMC MAC IDs, addresses, kinds, placement and labels; excludes credentials. |
| `POST /v1/endpoints/{id}/token` | Send `{}` to obtain `{"type":"session","token":"..."}`. Cache the token in memory and use it as the BMC's `X-Auth-Token`. |

After a BMC `401`, send `{"rejected_token":"<token you used>"}` to replace it. Before replacement, the provider checks the token with a `GET` to the session’s own validated Location. A successful check returns the same token; `401`, `404` or `410` permits replacement. Other failures preserve the session and return `502`. Concurrent reports for the same invalid token share one replacement, and replacements are limited to one per 60 seconds. A BMC `403` is a permission failure. There is no periodic renewal or background keepalive. Session creation skips BMC certificate verification by default; set `--insecure-tls=false` to verify. Provider TCP TLS/mTLS and backend verification are independent. Keep tokens out of logs and persistent storage.

Discovery and credentials refresh every 30 seconds. Failed refreshes log the reason and preserve the last list for at most its original 120-second monotonic deadline; expired lists return `503`. Missing endpoint credentials leave discovery available and return `503` for that endpoint's token route. A temporarily unresolved profile preserves the existing BMC session without issuing grants or using its previous password; restoring the same account resumes token reuse. Endpoints with invalid metadata or labels and duplicate endpoints are skipped with a warning. Served labels match static NICo rendering: shared labels are merged with per-target overrides, then `machine_name`, `compute_zone`, `node_group` and `oob=true` are added when applicable. With serving enabled, collection also skips unusable targets. Label changes preserve cached and in-progress sessions; account or address changes retire them and attempt to delete known BMC sessions. A login `401` backs off for 15 minutes; other failures back off for 60 seconds. Account or address changes reset the cooldown. Restart after changing the credential-file path. NICo endpoints can be listed, but NICo mode rejects local `[credentials]` and cannot issue tokens; proxy token exchange is outside this API.

Session API traffic uses a separate BMC client and bypasses the collector’s per-BMC concurrency and rate limits. A `504` means waiting for a session exceeded 20 seconds; a login already in progress continues independently of that wait.

See the [two-route API contract](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/crates/endpoint-provider/openapi.yaml) for endpoint fields and response statuses.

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
