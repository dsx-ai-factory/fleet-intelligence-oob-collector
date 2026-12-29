# Configuration

You configure the collector through your Helm values file. This page covers each part of it, in the order you'd fill it in. [Installation](installation.md#save-your-values-file) has a complete minimal example, and [values.yaml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/helm/fleet-intelligence-oob-collector/values.yaml) lists every setting with its default.

Passwords never go in the values file. They live in a separate [BMC credentials file](#bmc-credentials-file) that you store in a Kubernetes Secret, and the chart only references it.

For DEB/RPM installations, use the [Linux package guide](host-configuration.md).

## Target source

Run `bmc-collector discover --config config.toml` to inspect the selected devices without reading BMC passwords or contacting hardware. Each entry in the JSON array includes the device kind, name, placement, and labels. The `bmc` object groups connection details in the output. An omitted port or credential profile appears as `null`. A profile name identifies the account configuration without exposing its credentials.

```json
[
  {
    "kind": "compute",
    "name": "node-01",
    "compute_zone": "us-west-dc1",
    "node_group": "gb200-training",
    "bmc": {
      "ip": "192.0.2.10",
      "port": 8443,
      "mac": "00:11:22:33:44:55",
      "credentials_profile": "compute"
    },
    "labels": { "rack": "rack-12" }
  }
]
```

Check stderr for warnings even when `discover` exits with code `0`. Static and NICo discovery skip devices with a missing or invalid BMC IP or MAC, an unspecified IP such as `0.0.0.0` or `::`, or port zero.

Device names are optional. Discovery trims surrounding whitespace and treats blank names as absent. If a name exceeds 1024 bytes after trimming, the collector logs a warning with the BMC MAC and keeps the device with `"name": null`. Invalid placement values are dropped individually. A static target then inherits any configured placement defaults.

Discovery skips every device sharing a BMC MAC or the same IP and effective port. An omitted port counts as `443` for this check. For example, `192.0.2.1` and `::ffff:192.0.2.1` identify the same IP. Two BMCs can share that IP if they have distinct MACs and different ports. A device with a bad MAC still counts toward address conflicts, and a device with a bad IP still counts toward MAC conflicts.

Each `skipping target` warning includes the source and reason, plus the device name, MAC, IP, and configured port when available. The collector omits URL-like device names and arbitrary text in malformed address fields from warnings. NICo warnings also include the machine ID. The static discovery summary reports configured, discovered, and skipped counts. Standard output contains only the JSON array of usable devices. If none remain, `discover` exits with code `1` and writes no JSON.

Invalid TOML, incorrect field types, unknown fields, and invalid global settings still fail the entire load. Collection requires valid labels and credentials for the retained devices. Helm validation and `render-nico-config` remain strict.

NICo REST discovery and its OAuth2 token requests share the optional forward-proxy settings under `targetSource.proxy`. This route is separate from backend egress, static BMC forward proxies, and the NICo mTLS BMC proxy. Leave it disabled for direct discovery access. When running the CLI directly, export `FLEETINT_TARGET_SOURCE_HTTP_PROXY`, `FLEETINT_TARGET_SOURCE_HTTPS_PROXY`, and optional `FLEETINT_TARGET_SOURCE_NO_PROXY`; unset proxy URLs mean direct access. See [proxy and TLS](#proxy-and-tls) for a complete values example.

Static targets are the default and connect directly to BMCs. The BMC proxy is specific to the NICo target source. To discover compute-host BMCs through NICo, omit `inventory.targets` and configure:

```yaml
targetSource:
  type: nico
  apiUrl: https://nico.example.com/v2
  org: example-org
  timeoutSeconds: 30
  oauth2:
    tokenUrl: https://idp.example.com/token
    credentialsSecretName: fi-nico-oauth2-credentials
    scopes: [nico] # Use scopes configured by your identity-provider administrator.
  bmcProxy:
    url: https://bmc-proxy.example.com:1079
    tlsSecretName: fi-nico-bmc-proxy-client
nicoHardwareHealth:
  enabled: false
otelGateway:
  enabled: false
```

Your platform supplies the OAuth2 client and a Secret with `client_id` and `client_secret` keys. The identity needs permission to read the configured site, or list visible sites when `siteId` is unset, and read machine BMC metadata. The collector rereads the mounted files and obtains a fresh token for each discovery; `scopes` defaults to `[]`. `timeoutSeconds` limits each HTTP request, including OAuth2, site lookup, and each machine page. It defaults to 30 and accepts 1–3600 seconds. Discovery reads up to 100,000 machines per organization and can take longer than one request timeout while reading all pages. There is no separate timeout for the complete discovery. During collector startup or a later cycle's discovery, `SIGINT` or `SIGTERM` cancels discovery and exits without starting collection. Keep your Fleet Intelligence backend settings and service key. NICo mode requires the authenticated BMC proxy for inventory and attestation and uses no local BMC credential file or profile.

Provide the proxy client identity and CA bundle in `targetSource.bmcProxy.tlsSecretName`, using the keys `tls.crt`, `tls.key`, and `ca.crt`. NICo must trust and authorize that client identity for the inventory GET requests and attestation measurement POST, data GET, and task-poll GET requests. The collector identifies each BMC with its MAC in a `Forwarded` header; the proxy resolves the target and supplies BMC credentials. The collector verifies the proxy certificate against this CA bundle even when `bmcCollector.redfish.insecureTls` is enabled. Proxy traffic bypasses environment HTTP/SOCKS proxies, and neither redirects nor proxy failures cause a direct Redfish connection to a BMC. The proxy must support MAC target selection and follow any required same-origin BMC redirects itself.

TCP latency probes still connect directly to each discovered BMC IP on port 443 for geolocation tracking. Keep network access to these BMC ports as well as to the NICo API, identity provider, BMC proxy, and Fleet Intelligence backend. The existing probe settings and per-BMC limits apply. If direct BMC access is blocked, the measurement reports `status: unavailable`, with `minUs` and `medianUs` set to `null`; inventory and attestation through the proxy continue independently. These measurements cannot provide geolocation without direct connectivity. To omit measurements in a proxy-only network, explicitly set `bmcCollector.latencyProbe.enabled: false`; the collector does not disable them automatically.

The BMC proxy serves one site. Leave `targetSource.siteId` unset for the default organization-wide discovery flow used by DSX: the collector lists visible sites for placement, then lists machines across the organization. All returned machines must share one `siteId`. If they span multiple sites, discovery fails, lists the sites' IDs, and asks you to set `target_source.site_id` (`targetSource.siteId` in Helm). Sites with no returned machines do not affect this check, and zero usable targets still fails discovery rather than becoming an empty snapshot.

To select the proxy's site explicitly, set `targetSource.siteId` (or `target_source.site_id` in the local test configuration). The collector retrieves that site's details directly for placement and filters every machine-list page with `siteId`. A missing or forbidden site, a failed site request, or any returned machine belonging to another site fails the entire discovery; no partial or empty listing is adopted.

Each machine takes its placement from its NICo site: the site's name is its node group, and its lowercased, hyphen-separated country/state/city is its compute zone, such as `usa-az-phoenix`. Leave `inventory.nodeGroup` and `inventory.computeZone` empty; the chart rejects them with NICo discovery, because one value would put every site in the same group. Missing location components are omitted; no usable location leaves compute zone unset. NICo machine labels are ignored.

With organization-wide discovery, the collector matches each returned machine to its listed site for placement. A visible site with no returned machines does not block discovery. Machines that can't be collected safely are skipped after the site checks, and the remaining machines in the selected site are collected. Use the `machine_id` and `reason` fields to investigate a skipped machine. Decommissioned machines are logged only at debug level.

| `reason` in the log | What to check in NICo |
| --- | --- |
| `decommissioned or decommissioning` | Nothing; retired machines aren't collected. |
| `missing BMC metadata` | That the service identity can read machine BMC metadata. If every machine reports this, discovery fails with `no usable BMC targets`. |
| `missing, invalid, or unspecified BMC IP` | The machine's BMC IP; a placeholder such as `0.0.0.0` counts as unspecified. |
| `missing or invalid BMC MAC` | The machine's BMC MAC. |
| `BMC MAC shared with another machine` | The record that reports the same `mac`. Neither machine is collected until one record is corrected, because either could be wrong. |
| `BMC address shared with another machine` | The record that reports the same `ip` and effective port. Neither machine is collected until one record is corrected. |

If a site's name or location can't be used as a node group or compute zone, the collector logs a warning and leaves that value unset for the site's machines. Each successful discovery logs one `NICo discovery completed` line with site, machine, target, and skipped-machine counts.

All site and machine pages must succeed before BMC collection begins. A failed discovery skips that cycle instead of using a partial list, and the next cycle discovers again. If discovery fails when the collector starts, for example because NICo or the identity provider isn't reachable yet, the collector exits and Kubernetes restarts it with its usual backoff.

Deploy NICo integration on Kubernetes through Helm. Configure discovery and proxy access with the values above, and disable the bundled NICo health and telemetry gateway workloads. NICo integration is not supported by the Linux packages. For local development tests, [config.nico.example.toml](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/config.nico.example.toml) exercises the same NICo API and BMC proxy path. See [rotation and ownership](credentials.md#rotation-and-ownership) for certificate renewal. Use `bmc-collector discover --config config.nico.example.toml` with your local test endpoints and OAuth2 credential paths to inspect discovered targets without contacting BMCs.

The local NICo configuration keeps REST authentication in `[target_source.oauth2]` and proxy transport in `[target_source.bmc_proxy]`. Set the proxy TLS paths with `ca_cert_file`, `client_cert_file`, and `client_key_file`. Optional top-level `[labels]` apply to every discovered target. NICo mode rejects top-level `compute_zone` and `node_group`, `[credentials]`, `[[targets]]`, `credentials_profile`, and `[nico_health]`; placement comes from the site and health collection stays with the existing NICo service.

## Targets

List one entry under `inventory.targets` for each BMC. The collector and NICo hardware health both read this list.

```yaml
inventory:
  computeZone: us-west-dc1
  nodeGroup: gb200-training
  labels:
    site: dc1
  targets:
    - kind: compute
      name: node-01
      address: 192.0.2.10
      mac: "00:11:22:33:44:55"
      credentialsProfile: compute
      labels:
        rack: rack-12
    - kind: nvswitch
      name: switch-tray-01
      address: 192.0.2.11
      mac: "02:00:0a:00:00:0b"
      credentialsProfile: nvswitch
    - kind: power_shelf
      name: power-shelf-01
      address: 192.0.2.12
      port: 8443
      mac: "02:00:0a:00:00:0c"
      credentialsProfile: power_shelf
```

You need at least one target. The chart rejects fields it doesn't recognize, so a typo fails the install instead of being ignored.

| Field | Required | Description |
| --- | --- | --- |
| `address` | Yes | IPv4 or IPv6 address of the BMC, with no scheme or port. |
| `mac` | Yes | MAC address of the BMC. See [target identity](#target-identity). |
| `port` | No | Redfish port. Defaults to the HTTPS port. |
| `kind` | No | `compute`, `nvswitch`, `power_shelf`, or `unknown` (the default). |
| `name` | No | Display name, shown as the inventory `name` and the NICo `machine_name` label. |
| `credentialsProfile` | No | Profile to use from the credentials file. Optional only when a MAC override supplies the credentials. |
| `computeZone` | No | Overrides `inventory.computeZone` for this target. See [placement](#placement). |
| `nodeGroup` | No | Overrides `inventory.nodeGroup` for this target. |
| `labels` | No | Extra telemetry labels for this target. See [labels](#labels). |

These settings apply to every target unless the target overrides them:

| Field | Description |
| --- | --- |
| `inventory.computeZone` | Default compute zone for static targets. Leave empty with NICo discovery. |
| `inventory.nodeGroup` | Default node group for static targets. Leave empty with NICo discovery. |
| `inventory.labels` | Labels for every target. A target label with the same key wins. |

### Target identity

Fleet Intelligence recognizes a machine by its BMC MAC address, not its IP address. That keeps inventory, attestation, and telemetry for the same machine together even if its IP changes, so every target needs its real BMC MAC.

Write the MAC with colons (`00:11:22:33:44:55`), hyphens, or no separators, in any letter case. Quote it in YAML. Fleet Intelligence shows it as uppercase with colons. Two targets with the same MAC, however it is spelled, are rejected as duplicates.

### Placement

`computeZone` and `nodeGroup` place each machine in a Fleet Intelligence compute zone and node group. Use the exact names configured in your Fleet Intelligence account; the values on this page are only examples. A compute zone is typically a location or failure domain, such as `us-west-dc1`. A node group is typically a pool of similar hardware or workloads, such as `gb200-training`.

Set them under `inventory` when every target shares the same placement, and override them on any target that differs:

```yaml
inventory:
  computeZone: us-west-dc1
  nodeGroup: gb200-training
  targets:
    - name: node-01
      address: 192.0.2.10
      mac: "02:00:0a:00:00:0a"
      credentialsProfile: compute
    - name: node-02
      address: 192.0.2.11
      mac: "02:00:0a:00:00:0b"
      credentialsProfile: compute
      computeZone: us-west-dc2
      nodeGroup: gb200-inference
```

Here `node-01` uses the shared values, while `node-02` is in `us-west-dc2` and `gb200-inference`. If neither place sets a value, the machine is sent without it. With [NICo discovery](#target-source), each machine takes its placement from its NICo site instead.

The collector sends placement with the inventory and adds it to telemetry as the `compute_zone` and `node_group` labels. Custom labels such as `site` stay labels; they don't set placement.

### Labels

Labels are added to NICo telemetry for each target.

- Keys must match `[a-zA-Z_][a-zA-Z0-9_]*`.
- Each target can have up to 32 labels. That count includes the labels added automatically: `oob="true"`, plus `machine_name`, `compute_zone`, and `node_group` when `name`, `computeZone`, and `nodeGroup` are set.
- Label values, and the `name`, `computeZone`, and `nodeGroup` fields, can be up to 1,024 bytes. Those three fields are trimmed and can't be blank when set.
- You can't use reserved names: the four labels above, and the labels NICo sets itself, such as `bmc_ip`, `endpoint_mac`, `gpu_uuid`, `machine_id`, and `system_uuid`. The full list is `RESERVED_NICO_LABELS` in the [configuration source](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/crates/bmc-inventory/src/config/targets.rs).

Helm checks key syntax when you install. The remaining rules are checked when the collector and NICo's init container load the configuration, so a violation shows up as a failed pod.

## BMC credentials file

The credentials file holds named `profiles` and per-BMC `overrides`, keyed by MAC address:

```json
{
  "profiles": {
    "compute": { "username": "admin", "password": "replace-with-compute-password" },
    "nvswitch": { "username": "switch-admin", "password": "replace-with-nvswitch-password" },
    "power_shelf": { "username": "admin", "password": "replace-with-power-shelf-password" }
  },
  "overrides": {
    "02:00:0a:00:00:0b": { "password": "replace-with-target-password" }
  }
}
```

Store it in a Kubernetes Secret, either [by hand](installation.md#create-the-secrets) or [from Vault or OpenBao](credentials.md), and point the chart at it:

```yaml
credentials:
  existingSecret: fleet-intelligence-bmc-credentials
  secretKey: credentials.json
```

The chart mounts the file into the collector and NICo at `/run/secrets/bmc/credentials.json`. A complete example is in [credentials.example.json](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/credentials.example.json).

### How credentials are resolved

For each BMC, the collector and NICo look up each field (`username`, `password`) in this order:

1. The override for that BMC's MAC, if there is one.
2. The profile named in the target's `credentialsProfile`.

A field that is missing or `null` in the override comes from the profile. An empty string `""` is a real value: it is used as-is and doesn't fall back to the profile. There is no default profile.

Every target must end up with a username. If neither source sets a password, the password is empty.

Override keys follow the same MAC rules as targets: any separator or case works, and two keys for the same MAC are rejected.

The collector rejects a credentials file with unknown fields, invalid MACs, malformed JSON, unknown profile names, or a target without a username. Error messages never include credential values.

### When credential changes take effect

You can change passwords without restarting anything: the collector and NICo both re-read the file. See [rotation](credentials.md#rotation-and-ownership) for timing and for what does need a restart.

## Fleet Intelligence connection

```yaml
backend:
  url: https://data.fleet-intelligence.nvidia.com
  serviceKey:
    existingSecret: fleet-intelligence-service-key
    secretKey: service-key
```

`backend.url` defaults to the production endpoint shown above. Change it only if you use a different Fleet Intelligence endpoint. Use the API's base address, without a path such as `/v1/agent`. The URL can't contain a username, password, query string, or fragment.

The collector and bundled gateway use the same service key Secret. An explicit `backend.serviceKey` takes precedence over `backend.agentToken`, which is supported for existing deployments. If you set neither reference, the chart uses `fleet-intelligence-oob-collector-agent-token` with the data key `agent-token`.

## Components and telemetry

By default, the chart runs the collector, NICo hardware health, and a gateway that forwards NICo's metrics and logs to Fleet Intelligence. Each has an `enabled` switch:

| To run | Set |
| --- | --- |
| Everything (default) | Nothing |
| Inventory and attestation only | `nicoHardwareHealth.enabled: false` and `otelGateway.enabled: false` |
| Health telemetry only | `bmcCollector.enabled: false` |
| NICo with your own OTLP/gRPC collector | `telemetry.endpoint` (an `http://` or `https://` URL) and `otelGateway.enabled: false` |

The gateway requires NICo.

The chart configures NICo with the bundled gateway's full Kubernetes Service DNS name using the release namespace and the top-level `clusterDomain` value. The default is `cluster.local`. If your cluster uses a custom DNS domain, set `clusterDomain` to match it.

NICo defaults to automatic log collection: it starts with Redfish SSE streaming, falls back to periodic polling when SSE is unavailable or keeps failing, and retries SSE after 30 minutes of polling. You can select fixed SSE streaming or periodic polling with `nicoHardwareHealth.config.logsMode`. NICo's discovery, manager, and firmware collectors also emit each System, Manager, Chassis, and FirmwareInventory resource's `Status` as an OTLP log. It sends metrics and logs in batches of up to 512 records, at least every two seconds.

### NICo collection controls

Set these optional values under `nicoHardwareHealth.config`. Workload settings such as `image`, `resources`, and scheduling remain under `nicoHardwareHealth`. Omitted or `null` settings use the defaults below, including on native installations without a `[nico_health]` section. Timing settings alone preserve each collector's enabled state: metrics, telemetry reports, firmware, and the iteration limiter require their corresponding `*Enabled: true` setting to start. TCP reachability checks are enabled by default; set `reachabilityEnabled: false` to disable them. Logs default to auto mode with SSE recovery enabled.

| Helm field under `nicoHardwareHealth.config` | TOML field under `[nico_health]` | Default | Description |
| --- | --- | --- | --- |
| `bmcRequestConcurrency` | `bmc_request_concurrency` | `2` | Shared maximum concurrent Redfish operations per BMC. |
| `endpointDiscoveryIntervalSeconds` | `endpoint_discovery_interval_seconds` | `300` | Interval between endpoint reconciliation iterations. |
| `discoveryRefreshIntervalSeconds` | `discovery_refresh_interval_seconds` | `3600` | Interval between Redfish entity-tree discovery iterations. |
| `discoveryConcurrency` | `discovery_concurrency` | `4` | Concurrent endpoint identity resolutions. |
| `sensorFetchIntervalSeconds` | `sensor_fetch_interval_seconds` | `60` | Interval between sensor fetch iterations. |
| `sensorsEnabled` | `sensors_enabled` | `true` | Collect sensor readings. |
| `includeSensorThresholds` | `include_sensor_thresholds` | `false` | Export sensor range min/max metrics and critical-threshold attributes. |
| `leakDetectorEnabled` | `leak_detector_enabled` | `true` | Query thermal-subsystem leak detectors. |
| `leakDetectorPollIntervalSeconds` | `leak_detector_poll_interval_seconds` | `60` | Interval between leak-detector polls. |
| `leakDetectorStateRefreshIntervalSeconds` | `leak_detector_state_refresh_interval_seconds` | `1800` | Interval between leak-detector discovery refreshes. |
| `logsEnabled` | `logs_enabled` | `true` | Collect BMC logs. |
| `logsMode` | `logs_mode` | `auto` | `sse`, `periodic`, or `auto` (SSE with per-endpoint polling fallback). |
| `logsSseInitialBackoffSeconds` | `logs_sse_initial_backoff_seconds` | `1` | Initial reconnect backoff, before jitter. |
| `logsSseMaxBackoffSeconds` | `logs_sse_max_backoff_seconds` | `30` | Maximum reconnect backoff, before jitter. |
| `logsCollectionIntervalSeconds` | `logs_collection_interval_seconds` | `300` | Interval between log polls in periodic mode or auto fallback. |
| `logsStateRefreshIntervalSeconds` | `logs_state_refresh_interval_seconds` | `1800` | Interval between log-service discovery refreshes. |
| `logsExcludeServices` | `logs_exclude_services` | `["Journal"]` | Skip LogServices whose resource IDs contain any listed substring; `[]` includes every service. |
| `logsSkipInitialHistory` | `logs_skip_initial_history` | `false` | Skip retained history on the first successful baseline without a checkpoint. |
| `logsAutoSseNotAvailableThreshold` | `logs_auto_sse_not_available_threshold` | `1` | Unsupported-SSE attempts before falling back to polling. |
| `logsAutoConnectFailureWindowSeconds` | `logs_auto_connect_failure_window_seconds` | `300` | Window for counting SSE connection failures. |
| `logsAutoConnectFailureThreshold` | `logs_auto_connect_failure_threshold` | `5` | Connection failures within that window before falling back. |
| `logsAutoRetrySseAfterDowngrade` | `logs_auto_retry_sse_after_downgrade` | `true` | In auto mode, retry SSE after 30 minutes of polling fallback. Set `false` to remain in polling mode. |
| `metricsEnabled` | `metrics_enabled` | `false` | Collect Redfish entity metrics. |
| `metricsFetchIntervalSeconds` | `metrics_fetch_interval_seconds` | `120` | Interval between entity-metric iterations. |
| `telemetryEnabled` | `telemetry_enabled` | `false` | Collect Redfish TelemetryService reports. |
| `telemetryFetchIntervalSeconds` | `telemetry_fetch_interval_seconds` | `60` | Interval between report-fetch iterations. |
| `firmwareEnabled` | `firmware_enabled` | `false` | Collect firmware inventory in NICo. |
| `firmwareRefreshIntervalSeconds` | `firmware_refresh_interval_seconds` | `7200` | Interval between firmware iterations. |
| `managerEnabled` | `manager_enabled` | `true` | Poll Manager status for NICo power-shelf endpoints. |
| `managerPollIntervalSeconds` | `manager_poll_interval_seconds` | `300` | Interval between eligible Manager polls. |
| `reachabilityEnabled` | `reachability_enabled` | `true` | Probe eligible endpoint TCP ports. |
| `reachabilityIntervalSeconds` | `reachability_interval_seconds` | `60` | Interval between TCP probe cycles. |
| `reachabilityTimeoutSeconds` | `reachability_timeout_seconds` | `3` | Timeout for one TCP connection attempt. |
| `reachabilityLogMode` | `reachability_log_mode` | `unreachable` | Log failed probes (`unreachable`) or every probe (`all`). |
| `rateLimitEnabled` | `rate_limit_enabled` | `false` | Enable NICo's global collector-iteration token bucket. |
| `rateLimitBucketBurst` | `rate_limit_bucket_burst` | `100` | Collector iterations admitted in a burst. |
| `rateLimitBucketReplenishMilliseconds` | `rate_limit_bucket_replenish_milliseconds` | `30` | Interval between token replenishments. |
| `rateLimitMaxJitterMilliseconds` | `rate_limit_max_jitter_milliseconds` | `50` | Maximum token-bucket jitter; `0` disables this jitter. |

Sensor range metrics (`*_hw_sensor_*_range_min_*` and `*_hw_sensor_*_range_max_*`) are omitted by default to reduce telemetry cardinality. NICo keeps reading ranges and thresholds for local health evaluation, and emitted sensor alerts include the reading and available ranges and thresholds in their detail message. Set `nicoHardwareHealth.config.includeSensorThresholds: true` to export range metrics and critical-threshold attributes for dashboards or rules that use them. On native installations, set `include_sensor_thresholds = true` under `[nico_health]`.

For example:

```yaml
nicoHardwareHealth:
  config:
    sensorFetchIntervalSeconds: 120
    bmcRequestConcurrency: 2
    leakDetectorPollIntervalSeconds: 120
    logsSseMaxBackoffSeconds: 60
```

Integer controls accept `1` through `4294967295`; `rateLimitMaxJitterMilliseconds` also accepts `0`. SSE maximum backoff must be at least its initial backoff. Explicit `false`, zero jitter, and empty exclusion arrays are preserved.

Controls apply to all NICo targets, independently of inventory and attestation. Polling intervals are waits between iterations. Each collector runs independently, so disabling sensors leaves discovery for GPU identity and other enabled collectors active. Established SSE streams release their concurrency slot after the handshake. The global limiter counts collector iterations, not HTTP requests.

Auto fallback uses the configured log-polling fields. Mode changes can replay or miss records when SSE and LogService histories differ; temporary checkpoints can be lost on pod replacement or native directory cleanup. Manager polling normally requires power-shelf metadata, but enabling resource-status logs broadens it to the renderer's generic Redfish endpoints.

Apply with `helm upgrade`, or use flat snake_case fields under `[nico_health]` and restart `fleetint-nico-health.service` on native installations.

## Collection settings

| Setting | Default | Description |
| --- | --- | --- |
| `bmcCollector.intervalSeconds` | `86400` | Wait time after one collection cycle ends before the next starts (24 hours). |
| `bmcCollector.targetConcurrency` | `64` | Number of BMCs collected at the same time. |
| `bmcCollector.redfish.maxInFlight` | `2` | Maximum simultaneous requests to one BMC. |
| `bmcCollector.redfish.requestsPerSecond` | `10` | Maximum request rate to one BMC. Short bursts up to the same number are allowed. |
| `bmcCollector.redfish.timeoutSeconds` | `30` | Redfish request timeout. |
| `bmcCollector.redfish.insecureTls` | `true` | Skip BMC certificate verification. See [TLS](#proxy-and-tls). |
| `bmcCollector.latencyProbe.enabled` | `true` | Measure network latency to each BMC. |
| `nicoHardwareHealth.resourceStatus.enabled` | `true` | Emit periodic System, Manager, Chassis, and FirmwareInventory status OTLP logs. |
| `nicoHardwareHealth.resourceStatus.firmwarePollIntervalSeconds` | `1800` | Seconds between NICo FirmwareInventory status polls. |

When resource status is enabled, NICo emits System and Chassis status from entity discovery, Manager status from manager collection, and FirmwareInventory status from firmware collection. The setting above controls only the firmware cadence; the other resource types follow their source collector's cadence. Enabling resource status forces firmware collection on at that cadence, even if `nicoHardwareHealth.config.firmwareEnabled` is `false`. When resource status is disabled, the firmware collector follows `firmwareEnabled` and `firmwareRefreshIntervalSeconds` normally.

These limits apply to the collector only. NICo makes its own requests to the BMCs on its source collectors' schedules. The two concurrency limits are independent, so inventory and NICo can each issue two requests to the same BMC at once with the defaults. See [request limits](architecture.md#request-limits) for how they work together.

## Workload settings

Every workload (`bmcCollector`, `nicoHardwareHealth`, and `otelGateway`) accepts `enabled`, `image`, `resources`, `nodeSelector`, `tolerations`, `affinity`, `podAnnotations`, and `logLevel`. `otelGateway.replicas` sets the number of gateway replicas.

NICo application logging defaults to `warn` to suppress routine per-reading messages. Set `nicoHardwareHealth.logLevel` to `info` or `debug` when investigating collection. This setting controls application log verbosity; BMC event log collection and telemetry export continue independently.

Collector and NICo image tags default to the chart version. If you pull images through a private registry mirror, set `imagePullSecrets`.

## Reported collector behavior

With each inventory upload, the collector reports its version and the settings it is running with, such as the collection interval, request limits, and which telemetry components are enabled. The report never includes secrets, credential references, or URLs. It describes configuration, not whether those components are healthy.

`collector.config.nicoHealth` reports explicitly configured controls in camelCase from each cycle's `[nico_health]` snapshot. Omitted controls stay omitted. These are configured values; checking what NICo has loaded requires checking that service after a restart.

NICo reports also include `enabled`, `logLevel`, and `telemetryDestination`. Pod settings such as image, resources, and scheduling stay in Helm. Component reports require explicit deployment metadata, supplied by Helm or native `service.conf`; a manually started collector without it omits those reports.

## Proxy and TLS

To send Fleet Intelligence backend requests through an HTTP proxy, enable `proxy` and set the proxy URLs. They must be reachable from the cluster and can't contain credentials.

```yaml
proxy:
  enabled: true
  httpsProxy: http://egress-proxy.example.com:3128
  noProxy: localhost,127.0.0.1,.svc,.cluster.local
bmcCollector:
  proxy:
    enabled: false # Direct BMC access. Enable only when BMCs need a forward proxy.
    httpsProxy: http://bmc-proxy.example.com:3128
    noProxy: localhost,127.0.0.1,.svc,.cluster.local
targetSource:
  proxy:
    enabled: false # Optional NICo REST and OAuth2 egress proxy.
    httpsProxy: http://discovery-proxy.example.com:3128
    noProxy: ""
```

All three forward-proxy blocks accept `httpProxy`, `httpsProxy`, `allProxy`, and `noProxy`. `allProxy` supplies the fallback for an unset protocol-specific proxy URL. Proxy URLs must not contain credentials. An HTTP CONNECT proxy for HTTPS destinations uses an `http://` URL in `httpsProxy`. An unset or disabled block means direct access for that route. Backend egress, BMC collection, and target discovery use separate settings.

| Traffic | Route |
| --- | --- |
| Collector enrollment, inventory uploads, nonce requests, and attestation uploads | `proxy` supplies `FLEETINT_BACKEND_HTTP_PROXY`, `FLEETINT_BACKEND_HTTPS_PROXY`, and `FLEETINT_BACKEND_NO_PROXY`. |
| OTel gateway enrollment, metrics, and logs | The chart translates `proxy` into standard proxy variables only in the gateway container. |
| Redfish requests for static targets | `bmcCollector.proxy` supplies `FLEETINT_BMC_HTTP_PROXY`, `FLEETINT_BMC_HTTPS_PROXY`, and `FLEETINT_BMC_NO_PROXY`. |
| Bundled NICo hardware-health collection | The chart translates `bmcCollector.proxy` into standard proxy variables only in the NICo health container. |
| NICo REST discovery and OAuth2 token requests | `targetSource.proxy` supplies `FLEETINT_TARGET_SOURCE_HTTP_PROXY`, `FLEETINT_TARGET_SOURCE_HTTPS_PROXY`, and `FLEETINT_TARGET_SOURCE_NO_PROXY` only to the collector. |
| Redfish requests for NICo targets | The authenticated mTLS proxy in `targetSource.bmcProxy`, independently of all forward-proxy blocks. |

With direct BMC access, leave `bmcCollector.proxy.enabled` false; BMC addresses need no backend `noProxy` entries. Each block's `noProxy` affects only that route. Keep the BMC block's local and in-cluster exclusions when using bundled NICo health, so its telemetry reaches the gateway directly. The collector's backend and Redfish clients ignore unprefixed proxy variables. For native packages or a directly run CLI, see the [prefixed environment variables](host-configuration.md#proxy-and-tls).

TCP latency probes always measure the configured BMC address directly; they do not traverse an HTTP forward proxy. Disable the probes with `bmcCollector.latencyProbe.enabled: false` when the collector has no direct BMC network access.

`bmcCollector.redfish.insecureTls` defaults to `true`, turning off BMC certificate checks for the collector. Set it to `false` to verify BMC certificates. It doesn't change how the collector verifies the Fleet Intelligence backend or the NICo BMC proxy. Bundled NICo health doesn't verify BMC certificates, whatever this setting is.

With certificate verification enabled, direct inventory collection trusts the CA certificates installed in the collector's operating system or container. For BMCs signed by a private CA, install that CA in this trust store. On Linux, you can also select a PEM CA bundle with `SSL_CERT_FILE`; mount it into the collector container before setting the variable. The bundle must contain the roots needed for all connections that use it, including the Fleet Intelligence backend. Certificates must match the configured BMC IP address. This trust configuration is separate from the NICo proxy's explicit CA bundle.
