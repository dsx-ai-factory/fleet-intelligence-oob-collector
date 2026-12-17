# Configure Linux packages

Configure the DEB/RPM installation through files under `/etc/fleetint-oob/`. The OOB collector, NICo health service, and gateway run as `fleetint-oob`. Follow [Install on Linux](host-installation.md) for the initial setup and service-health checks. For Kubernetes, use the [Helm configuration guide](configuration.md).

## Configuration files and permissions

| File | Purpose | Ownership and mode |
| --- | --- | --- |
| `/etc/fleetint-oob/config.toml` | Shared targets, placement, credential-file path, and NICo controls | `root:fleetint-oob`, `0640` |
| `/etc/fleetint-oob/service.conf` | Backend and service key settings and service environment variables | `root:root`, `0600`; systemd reads it before starting each service |
| `/etc/fleetint-oob/credentials/credentials.json` | Operator-created BMC credentials | `root:fleetint-oob`, `0640` |
| `/etc/fleetint-oob/service-key` | Optional operator-created service key file | `root:fleetint-oob`, `0640` |
| `/etc/fleetint-oob/gateway.yaml` | OTLP receivers, backend export, and gateway processing | Installed root-owned, `0644` |

Keep `/etc/fleetint-oob/` and its `credentials/` directory owned by `root:fleetint-oob` with mode `0750`. Installation grants service access to standard configuration and credential paths. Package hooks leave credential symlink targets unchanged. At custom paths or symlink targets, you provide read access for `fleetint-oob`, including access through parent directories. The service sandbox hides home directories and gives services private temporary directories; place persistent service credentials under `/etc`, not a user's home or `/tmp`.

Use `sudoedit` to edit root-owned files. See [rotation and ownership](credentials.md#rotation-and-ownership) for credential reload behavior and restart requirements.

## Targets and placement

A minimal shared configuration is:

```toml
compute_zone = "us-west-dc1"
node_group = "gb200-training"
labels = { site = "dc1" }

[credentials]
file = "/etc/fleetint-oob/credentials/credentials.json"

[[targets]]
kind = "compute"
name = "node-01"
ip = "192.0.2.10"
mac = "02:00:00:00:00:01"
credentials_profile = "compute"
labels = { rack = "rack-12" }
```

Replace the example values before starting services. Both the collector and NICo read this file.

| TOML field | Required | Description |
| --- | --- | --- |
| `credentials.file` | Yes | Path to the shared JSON credentials file. Relative paths resolve beside `config.toml`. |
| `targets` | Yes | One or more `[[targets]]` entries. |
| `targets[].ip` | Yes | BMC IPv4/IPv6 address, without scheme or port. The TOML name is `ip`; Helm uses `address`. |
| `targets[].mac` | Yes | Real BMC MAC address; duplicate MACs are rejected. |
| `targets[].credentials_profile` | Usually | Name of a credential profile. A per-MAC override can provide credentials instead. |
| `targets[].kind` | No | `compute`, `nvswitch`, `power_shelf`, or `unknown` (default). |
| `targets[].name` | No | Inventory display name and NICo `machine_name` label. |
| `targets[].port` | No | Redfish port; omission uses HTTPS port 443. |
| `compute_zone`, `node_group` | No | Defaults for placement; use names from your Fleet Intelligence account. |
| `targets[].compute_zone`, `targets[].node_group` | No | Override placement for one target. |
| `labels`, `targets[].labels` | No | Shared and per-target telemetry labels; a target value overrides the shared value. |

The shared rules for [target identity](configuration.md#target-identity), [placement](configuration.md#placement), and [label limits](configuration.md#labels) apply to TOML too. TOML uses snake_case field names. Keep passwords in the JSON credentials file.

## BMC credentials

For a target with `credentials_profile = "compute"`, the credentials file can contain:

```json
{
  "profiles": {
    "compute": {
      "username": "replace-with-bmc-user",
      "password": "replace-with-bmc-password"
    }
  }
}
```

Use the same file for all targets, with profiles and per-MAC overrides as needed. See the shared [credentials format and resolution rules](configuration.md#bmc-credentials-file) for the full reference. NICo's generated configuration points to this file; it does not copy passwords into its TOML.

## Fleet Intelligence connection

Set these variables in `service.conf`:

| Variable | Packaged default | Purpose |
| --- | --- | --- |
| `FLEETINT_BACKEND_URL` | `https://data.fleet-intelligence.nvidia.com` | Collector API origin, without an API path. |
| `BACKEND_ENDPOINT` | `https://data.fleet-intelligence.nvidia.com/api/v1/health` | Gateway telemetry base; exports use `/metrics` and `/logs` beneath it. |
| `ENROLL_ENDPOINT` | `https://data.fleet-intelligence.nvidia.com/api/v1/health/enroll` | Gateway enrollment URL. |
| `FLEETINT_SERVICE_KEY_FILE` | Empty | Protected service key file used by the collector and gateway. |
| `FLEETINT_SERVICE_KEY` | Empty | Alternative setting for the service key in the environment file. Prefer the dedicated key file. |

When using another backend, set all three URL variables explicitly. Systemd environment files do not expand variable references, so `BACKEND_ENDPOINT=${FLEETINT_BACKEND_URL}/api/v1/health` does not construct a URL.

The service key file takes precedence over `FLEETINT_SERVICE_KEY`. An explicitly configured file that is unreadable or empty stops collector/gateway startup; it does not fall back to the inline service key. The launchers load the service key into the process environment so it stays out of command-line arguments. Follow [rotation and ownership](credentials.md#rotation-and-ownership) when changing these credentials.

## Collection settings

Set collector options in `/etc/fleetint-oob/service.conf`. The packaged services use Helm's collection and log-level defaults; you can change them without editing systemd commands.

| Variable in `service.conf` | Default | Helm equivalent | Effect |
| --- | --- | --- | --- |
| `FLEETINT_INTERVAL_SECONDS` | `86400` | `bmcCollector.intervalSeconds` | Seconds between collection cycles. `0` is treated as one second by the CLI. |
| `FLEETINT_TARGET_CONCURRENCY` | `64` | `bmcCollector.targetConcurrency` | Targets collected concurrently. Must be positive. |
| `FLEETINT_BMC_MAX_IN_FLIGHT` | `2` | `bmcCollector.redfish.maxInFlight` | Concurrent Redfish requests per BMC. Must be positive. |
| `FLEETINT_BMC_REQUESTS_PER_SECOND` | `10` | `bmcCollector.redfish.requestsPerSecond` | Per-BMC request rate and burst capacity. Must be positive. |
| `FLEETINT_TIMEOUT_SECONDS` | `30` | `bmcCollector.redfish.timeoutSeconds` | Redfish request timeout. Must be positive. |
| `FLEETINT_BMC_INSECURE_TLS` | `true` | `bmcCollector.redfish.insecureTls` | Skip BMC certificate verification. See [proxy and TLS](#proxy-and-tls). |
| `FLEETINT_DISABLE_LATENCY_PROBE` | `false` | Inverse of `bmcCollector.latencyProbe.enabled` | Set to `true` to disable collector TCP latency probes. |
| `RUST_LOG` | `info` | `bmcCollector.logLevel` | Collector log level. |
| `FLEETINT_NICO_LOG_LEVEL` | `warn` | `nicoHardwareHealth.logLevel` | NICo log level: `trace`, `debug`, `info`, `warn`, `error`, or `off`. |
| `FLEETINT_OTEL_GATEWAY_LOG_LEVEL` | `warn` | `otelGateway.logLevel` | Gateway log level: `debug`, `info`, `warn`, or `error`. |

Boolean settings accept `true` or `false`. Missing or empty launcher settings use their packaged defaults. Invalid values stop startup with a configuration error. For example, to reduce BMC load and enable certificate verification:

```ini
FLEETINT_TARGET_CONCURRENCY=16
FLEETINT_BMC_MAX_IN_FLIGHT=1
FLEETINT_BMC_REQUESTS_PER_SECOND=5
FLEETINT_BMC_INSECURE_TLS=false
```

Restart the affected services as described in [apply changes](#apply-changes). Host file paths, loopback listeners, gateway memory limits, and systemd service enablement remain host settings; Kubernetes image, resource, and scheduling options apply to Helm deployments.

## NICo health collection

Add optional snake_case controls under `[nico_health]` in `config.toml`, before any `[[targets]]` entries. For example:

```toml
[nico_health]
sensor_fetch_interval_seconds = 120
bmc_request_concurrency = 2
leak_detector_poll_interval_seconds = 120
logs_mode = "auto"
logs_auto_retry_sse_after_downgrade = true
logs_sse_max_backoff_seconds = 60
```

The full [NICo collection controls](configuration.md#nico-collection-controls) table lists TOML names, defaults, and validation shared with Helm. Timing fields preserve a collector's enabled state; set its corresponding `*_enabled` field when enabling an otherwise disabled collector.

NICo regenerates its private configuration from `config.toml` every time its service starts. Restart NICo after changing these controls. Files under `/run/fleetint-nico-health/` are temporary and replaced on startup; edit the source TOML under `/etc`.

Resource-status settings live in `service.conf`:

| Variable | Default | Effect |
| --- | --- | --- |
| `FLEETINT_NICO_RESOURCE_STATUS_ENABLED` | `true` | Emit periodic System, Manager, Chassis, and FirmwareInventory status OTLP logs. Accepts `true` or `false`. |
| `FLEETINT_NICO_RESOURCE_STATUS_FIRMWARE_POLL_INTERVAL_SECONDS` | `1800` | FirmwareInventory status polling interval in seconds; must be positive. |

System and Chassis status follow discovery cadence; Manager status follows manager cadence. Enabling resource-status processing forces firmware collection on at the environment-variable cadence. When it is disabled, `[nico_health].firmware_enabled` and `firmware_refresh_interval_seconds` control firmware collection.

## Gateway and local listeners

| Variable in `service.conf` | Default | Purpose |
| --- | --- | --- |
| `FLEETINT_OTLP_ENDPOINT` | `http://127.0.0.1:4317` | NICo's metrics/logs destination. |
| `FLEETINT_METRICS_ENDPOINT` | `127.0.0.1:9009` | NICo's metrics and health listener. |

The packaged services bind the following TCP listeners. Keep these local listeners private to the host. The inventory and attestation collector does not open an inbound listener in the packaged static-target configuration.

| Component | Default bind address | Purpose | Override |
| --- | --- | --- | --- |
| Gateway | `127.0.0.1:4317` | OTLP gRPC input from NICo | `receivers.otlp.protocols.grpc.endpoint` in `gateway.yaml`; also update NICo's `FLEETINT_OTLP_ENDPOINT` destination. |
| Gateway | `127.0.0.1:4318` | OTLP HTTP input | `receivers.otlp.protocols.http.endpoint` in `gateway.yaml`; also update any clients using this input. |
| Gateway | `localhost:8888` | Gateway's own Prometheus metrics at `/metrics`; enabled by default even when omitted from `gateway.yaml` | `service.telemetry.metrics.readers` in `gateway.yaml`; see [resolve a port conflict](#resolve-a-port-conflict). |
| Gateway | `127.0.0.1:13133` | Gateway health at `/` | `extensions.health_check.endpoint` in `gateway.yaml`. |
| NICo hardware health | `127.0.0.1:9009` | NICo metrics at `/metrics` and health at `/livez` | `FLEETINT_METRICS_ENDPOINT` in `service.conf`. |

Edit `gateway.yaml` when changing the gateway's own listener addresses or processing/export configuration. Set its log level through `FLEETINT_OTEL_GATEWAY_LOG_LEVEL` in `service.conf`; this takes precedence over the log level in `gateway.yaml`. Changing `FLEETINT_OTLP_ENDPOINT` changes NICo's destination only; it does not change a gateway listener. The gateway uses the same service key as the collector but enrolls separately.

Keep the gateway's `sak_token` binding when editing its configuration so it reads the service key from the service environment:

```yaml
extensions:
  sakauth:
    sak_token: ${env:FLEETINT_SERVICE_KEY}
```

### Resolve a port conflict

Before starting the services, check for existing TCP listeners. The following command checks the default ports on Linux hosts with `ss` installed. Replace or extend the filter with your configured ports if you changed any listener addresses:

```bash
sudo ss -ltnp '( sport = :4317 or sport = :4318 or sport = :8888 or sport = :9009 or sport = :13133 )'
```

Review the local addresses and owning processes in the output. A wildcard listener such as `0.0.0.0:8888` can also conflict with a loopback listener. If the stack is already running, its own listeners appear too.

Another application can already occupy one of these ports. For example, containerd can occupy port `8888` on hosts enrolled in Lepton. If another process binds the same loopback address and port, or a conflicting wildcard address, `fleetint-otel-gateway.service` exits with an error containing `failed to create meter provider` and `localhost:8888` followed by `bind: address already in use`. NICo can then report connection refusals to `127.0.0.1:4317` because the gateway has not started.

To move only the gateway's self-metrics listener, choose an available loopback port. The example below uses `18889`; check it first:

```bash
sudo ss -ltnp 'sport = :18889'
sudoedit /etc/fleetint-oob/gateway.yaml
```

Under the existing `service.telemetry` mapping, add `metrics` beside `logs`, preserving the other gateway settings. The resulting telemetry section is:

```yaml
service:
  telemetry:
    logs:
      level: warn
    metrics:
      readers:
        - pull:
            exporter:
              prometheus:
                host: 127.0.0.1
                port: 18889
                without_scope_info: true
                without_type_suffix: true
                without_units: true
```

Keep a single `service` mapping in the file, retaining its `extensions` and `pipelines`. The `without_*` settings preserve the default metric naming. This changes the gateway's own metrics endpoint; NICo continues sending BMC metrics and logs to the existing OTLP receiver. Update any scraper of the gateway's self-metrics to use the new port.

Restart the gateway and verify its service state, recent logs, health, and relocated metrics endpoint:

```bash
sudo systemctl restart fleetint-otel-gateway.service
systemctl is-active fleetint-otel-gateway.service
sudo journalctl -u fleetint-otel-gateway.service -n 50 --no-pager
curl --fail --noproxy '*' http://127.0.0.1:13133/
curl --fail --noproxy '*' http://127.0.0.1:18889/metrics
```

The service should remain `active`, and both HTTP checks should succeed. If you changed the health listener too, use its configured address. Confirm that NICo reconnects and fresh telemetry arrives in Fleet Intelligence. For conflicts on another listener, use the override in the table above and restart the affected service; restart NICo too if you change its OTLP destination.

### Component reporting

Systemd reads `service.conf` before starting each service and passes its values through the process environment. The collector launcher turns the collection settings into CLI arguments, and the collector includes supported configuration fields in its inventory uploads under `collector.config`.

| Report section | Included settings |
| --- | --- |
| `collector.config.runtime` | Collection interval, target concurrency, per-BMC concurrency, request rate and burst capacity, timeout, BMC certificate-verification bypass, latency probes, and collector log level. |
| `collector.config.nicoHealth` | Component enablement, log level, telemetry destination, and explicitly configured `[nico_health]` controls in camelCase. |
| `collector.config.otelGateway` | Component enablement and log level. |

The runtime report describes the effective collector arguments. Component log levels are reported when their environment variables are present and non-empty; keep `FLEETINT_NICO_LOG_LEVEL` and `FLEETINT_OTEL_GATEWAY_LOG_LEVEL` explicitly set in `service.conf` for complete reports. Only supported, non-sensitive settings are included; service keys and passwords are excluded. Restart affected services after changing their environment settings so the running configuration and subsequent reports use the new values.

These environment variables describe the deployment in the collector's backend report:

| Variable | Packaged default |
| --- | --- |
| `FLEETINT_NICO_ENABLED` | `true` |
| `FLEETINT_NICO_TELEMETRY_DESTINATION` | `bundledGateway` |
| `FLEETINT_OTEL_GATEWAY_ENABLED` | `true` |

Changing reporting metadata does not start or stop a service. When omitting a component, configure service startup separately and update this metadata to match. Use `external` as NICo's telemetry destination when sending to your own gateway, or `disabled` when omitting NICo. The default `fleetint-oob.target` requests all three services, so excluding a component also requires adapting that systemd arrangement.

## Proxy and TLS

Configure backend egress and BMC access independently in `service.conf`. The collector and OTel gateway share backend settings; the collector and bundled NICo hardware-health service share BMC settings. Each route connects directly when its proxy variables are unset or empty.

Proxy URLs must not contain credentials. URLs containing credentials are rejected without echoing the supplied value.

| Variable | Applies to |
| --- | --- |
| `FLEETINT_BACKEND_HTTP_PROXY` | Backend HTTP requests. |
| `FLEETINT_BACKEND_HTTPS_PROXY` | Backend HTTPS requests, including gateway enrollment and telemetry export. |
| `FLEETINT_BACKEND_NO_PROXY` | Backend destinations that should bypass the backend proxy. |
| `FLEETINT_BMC_HTTP_PROXY` | BMC HTTP requests. |
| `FLEETINT_BMC_HTTPS_PROXY` | BMC HTTPS requests for inventory, attestation, and NICo health. |
| `FLEETINT_BMC_NO_PROXY` | Destinations that should bypass the BMC proxy; defaults to `localhost,127.0.0.1` in the package. |

For a bastion with direct BMC access and proxied backend egress, set:

```ini
FLEETINT_BACKEND_HTTPS_PROXY=http://egress-proxy.example.com:3128
FLEETINT_BMC_NO_PROXY=localhost,127.0.0.1
```

If BMC access also requires a forward proxy, add `FLEETINT_BMC_HTTPS_PROXY=http://bmc-proxy.example.com:3128`. The variable name selects the destination protocol: an HTTP CONNECT proxy for an HTTPS destination still uses an `http://` proxy URL. Each `NO_PROXY` list accepts hostnames, domain suffixes, IP addresses, CIDR ranges, or `*` and affects only its own route. Keep loopback addresses in the BMC list so NICo can send telemetry directly to the local gateway.

A standalone `*` entry, including one within a comma-separated list, bypasses that route's forward proxies for all DNS names, IPv4 addresses, and IPv6 addresses. Whitespace around entries is ignored. The collector still validates configured forward-proxy URLs before applying the bypass.

Backend and Redfish clients use only their prefixed variables, ignoring unprefixed `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, and `NO_PROXY`. The package launchers translate backend variables into standard variables only for the gateway process, and BMC variables only for the NICo health process. When running `bmc-collector` directly, export the prefixed variables in its environment.

For CLI tests with the NICo endpoint source, configure discovery and OAuth2 forwarding with the separate `FLEETINT_ENDPOINT_SOURCE_HTTP_PROXY`, `FLEETINT_ENDPOINT_SOURCE_HTTPS_PROXY`, and `FLEETINT_ENDPOINT_SOURCE_NO_PROXY` variables. Discovery ignores backend, BMC, and unprefixed proxy settings. See [endpoint source configuration](configuration.md#endpoint-source); NICo-source production deployments use Helm rather than the Linux packages.

For example, with your local NICo TOML configuration and OAuth2 credential files:

```bash
export FLEETINT_ENDPOINT_SOURCE_HTTPS_PROXY=http://discovery-proxy.example.com:3128
export FLEETINT_ENDPOINT_SOURCE_NO_PROXY=localhost,127.0.0.1
bmc-collector discover --config config.nico.example.toml
```

The packaged collector uses HTTPS and skips BMC certificate verification by default, matching Helm and allowing collection from BMCs with self-signed certificates. To verify BMC certificates, set `FLEETINT_BMC_INSECURE_TLS=false` in `service.conf` and ensure the host trusts the BMC certificates. Restart the collector after changing this setting.

When running the collector CLI directly, certificate verification is enabled unless you pass `--insecure-tls`. NICo's BMC certificate handling is separate and does not verify BMC certificates. Backend TLS verification remains enabled for the collector and gateway.

## Apply changes

Use `sudo systemctl restart fleetint-oob.target` after changing shared configuration or environment settings. For changes limited to NICo controls, restart only NICo with `sudo systemctl restart fleetint-nico-health.service`. Check the individual service states and logs afterward, as described in [installation verification](host-installation.md#start-and-verify-collection).

For password and service key rotation, follow [rotation and ownership](credentials.md#rotation-and-ownership). Changes to systemd unit files or drop-ins also require `sudo systemctl daemon-reload` before restarting the affected services.

## Troubleshooting

| Problem | What to check |
| --- | --- |
| Service stops with exit status `2` | Invalid settings or an unreadable service key file. Check the service log, correct the setting, and restart the affected service. |
| Collector repeatedly fails to enroll | Service key validity and scope, backend addresses, host connectivity, proxy, and backend certificate trust. |
| Inventory cannot read a BMC | Target address/MAC, credential profile or MAC override, and BMC certificate trust if you enabled verification. See [proxy and TLS](host-configuration.md#proxy-and-tls). |
| A BMC's inventory is missing or wrong, and the log doesn't say why | [Collect a diagnostics report](#collect-diagnostics-for-a-bmc) and review it. |
| Fleet Intelligence or the collector log reports an attestation evidence collection error | [Check attestation evidence collection](#check-attestation-evidence-collection). |
| Gateway fails with `bind: address already in use` | Identify the occupied listener and follow [resolve a port conflict](#resolve-a-port-conflict). |
| NICo fails before starting | TOML syntax, a readable credentials file, and valid `[nico_health]` settings. |
| Services run but telemetry is absent | BMC credentials, NICo logs, the OTLP destination, all gateway URLs, and gateway enrollment/export errors. |

Optional local health checks are available at `http://127.0.0.1:9009/livez` for NICo and `http://127.0.0.1:13133/` for the gateway. Confirm fresh inventory and telemetry in Fleet Intelligence to verify collection and export.

### Collect diagnostics for a BMC

The `diagnose` command reads a BMC once, uploads nothing, and saves a JSON report of its Redfish requests. [Collect diagnostics for a BMC](installation.md#collect-diagnostics-for-a-bmc) describes the report and how it is cleaned. Run this as a user who can use `sudo`. It saves the report in your working directory as a new file named with the current UTC time, and makes the file readable only by you:

```bash
(umask 077; set -C; sudo -u fleetint-oob /usr/bin/bmc-collector diagnose \
  --config /etc/fleetint-oob/config.toml --insecure-tls \
  --bmc-mac 'your-bmc-mac' > "diagnostics-$(date -u +%Y%m%dT%H%M%SZ).json")
```

`set -C` stops the command if a file with that name already exists. To read the BMC the way the service does, match the settings in `service.conf`:

- Remove `--insecure-tls` if you set `FLEETINT_BMC_INSECURE_TLS=false`.
- Add `--disable-latency-probe` if you set `FLEETINT_DISABLE_LATENCY_PROBE=true`.
- If you changed `FLEETINT_TIMEOUT_SECONDS`, `FLEETINT_BMC_MAX_IN_FLIGHT`, or `FLEETINT_BMC_REQUESTS_PER_SECOND`, add `--timeout-seconds`, `--bmc-max-in-flight`, `--bmc-requests-per-second`, and `--bmc-burst` with the same values. The service uses the requests-per-second value as the burst.
- If you set `FLEETINT_BMC_HTTPS_PROXY` or `FLEETINT_BMC_HTTP_PROXY`, pass them and `FLEETINT_BMC_NO_PROXY` with the same values, because `sudo` doesn't keep them: `sudo -u fleetint-oob env FLEETINT_BMC_HTTPS_PROXY='http://bmc-proxy.example.com:3128' FLEETINT_BMC_NO_PROXY='localhost,127.0.0.1' /usr/bin/bmc-collector diagnose ...`.

Review the report before you share it.

### Check attestation evidence collection

Use the command in [Collect diagnostics for a BMC](#collect-diagnostics-for-a-bmc) with `--attestation` after the BMC MAC. Match the service's TLS, timeout, proxy, and request limits. The signed-measurement request can start a BMC task, so run the check between scheduled attestation attempts for the same BMC. See [Check attestation evidence collection](installation.md#check-attestation-evidence-collection) for what to look for in the report.

### Run diagnostics from a standalone Linux host

Use a Linux build of `bmc-collector` for your host architecture and run it from a machine that can reach the BMC's Redfish endpoint. Run `bmc-collector diagnose --help` to confirm the command is available. Look for `--attestation` if you want to check GPU evidence collection. To build the binary from source, follow [Development setup](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/CONTRIBUTING.md#development-setup).

Get the BMC IP and MAC from the configured target. If you only have the IP, open the BMC's Redfish `Managers` collection, follow the Manager's `EthernetInterfaces` link, and read `MACAddress` from the interface that lists the BMC's IP.

Set the executable path and BMC values in the Bash example below. It uses `jq` to save your Redfish login in a private credentials file and creates a TOML config for that one BMC. Use an account that can read inventory. For attestation, use an account that can also request signed measurements and read the certificate chain.

Certificate verification is enabled by default. To match a deployment that skips BMC certificate verification, set `tls_args=(--insecure-tls)`. If your BMC route uses a forward proxy, match the deployment's [BMC proxy settings](#proxy-and-tls). Follow the [attestation timing guidance](#check-attestation-evidence-collection) before running the second command.

```bash
(
  set -e
  umask 077
  work=$(mktemp -d)
  trap 'rm -f "$work/credentials.json"' EXIT

  collector='./bmc-collector'
  bmc_ip='192.0.2.10'
  bmc_mac='00:11:22:33:44:55'
  tls_args=()

  read -rp 'Redfish username: ' username
  read -rsp 'Redfish password: ' password
  printf '\n'
  printf '%s' "$password" | jq -Rs --arg username "$username" \
    '{profiles:{diagnostics:{username:$username,password:.}}}' > "$work/credentials.json"
  unset password

  cat > "$work/config.toml" <<EOF
[credentials]
file = "credentials.json"

[[targets]]
kind = "compute"
ip = "$bmc_ip"
mac = "$bmc_mac"
credentials_profile = "diagnostics"
EOF

  "$collector" diagnose --config "$work/config.toml" \
    --bmc-mac "$bmc_mac" "${tls_args[@]}" > "$work/inventory.json"
  "$collector" diagnose --config "$work/config.toml" \
    --bmc-mac "$bmc_mac" "${tls_args[@]}" --attestation > "$work/attestation.json"

  printf 'Reports saved in %s\n' "$work"
)
```

For an inventory-only check, remove the second `diagnose` invocation before running the block. The reports stay in the printed directory, and the temporary credentials file is removed when the block exits.
