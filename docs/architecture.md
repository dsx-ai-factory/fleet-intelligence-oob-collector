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
    ├─► OOB collector ──► Fleet Intelligence inventory, attestation, and NVLink APIs
    │       ├─ request scheduler ──► BMC Redfish endpoints
    │       └─ NVLink resolver ──► NVOS/NVUE and the discovered NMX-C controller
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
4. **Collect NVLink-domain inventory.** When at least one static NVSwitch target has an NVOS endpoint, the collector probes every NVOS address on NMX-C gRPC port `9370`, reads each discovered domain's complete compute/GPU and switch/ASIC identity catalog twice, and accepts the catalog only when both reads and the reported counts agree. It reads physical ASIC GUIDs through NVUE and uses the fresh Redfish GPU GUID evidence collected earlier in this cycle. Exact complete GUID-set equality creates a time-bounded component-to-domain claim; a domain UUID or physical placement alone does not. A failure in this phase is logged and does not prevent attestation.
5. **Collect attestation.** For each BMC, the collector asks Fleet Intelligence for a one-time nonce, collects signed GPU evidence from the BMC, and uploads it. This step runs even if some inventory or NVLink collection failed. Fleet Intelligence verifies the evidence against the model and firmware details from inventory, so a machine's inventory must have been uploaded at least once.
6. **Wait.** The collector waits for `bmcCollector.intervalSeconds` (24 hours by default), then starts the next cycle.

The collector sends NVLink snapshots as a separate payload to `PUT /v1/agent/oob_nvlink_fabrics`, using the same backend session as inventory and attestation. Each snapshot remains valid for the configured collection interval plus one hour. Each NMX-C compute and switch node contains the membership claims associated with that node; its `memberships` array is empty when no configured target resolves to it. A membership uses the enclosing controller's domain UUID rather than repeating it. The batch-level `unmatchedTargets` array preserves configured targets that cannot be associated with any NMX-C node and therefore cannot be assigned to one domain snapshot. These snapshots contain NMX-C domain and node identity, normalized evidence, membership state, and scoped errors. They do not contain rack entities, partitions, domain health, ports, or links. Fleet Intelligence resolves the supplied BMC MACs and GPU UUID evidence to its canonical entities and owns authoritative current relationships after reconciliation.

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
