# fleet-intelligence-oob-collector Helm chart

This chart deploys the OOB inventory and attestation collector, NICo hardware health, and a telemetry gateway. Follow the [installation guide](../../../docs/installation.md) to install it.

The chart is published as `fleet-intelligence-oob-collector` at `https://helm.ngc.nvidia.com/nvidia/fleet-intelligence`.

## Minimal values

```yaml
inventory:
  targets:
    - kind: compute
      bmc:
        ip: 192.0.2.10
        mac: "00:11:22:33:44:55"
        credentialsProfile: compute
credentials:
  existingSecret: fleet-intelligence-bmc-credentials
  secretKey: credentials.json
backend:
  url: https://data.fleet-intelligence.nvidia.com
  serviceKey:
    existingSecret: fleet-intelligence-service-key
    secretKey: service-key
```

Each target needs a unique BMC MAC and an IP address in `bmc.ip`. Set `bmc.port` separately if the BMC doesn't use the HTTPS default. `kind` is `compute`, `nvswitch`, `power_shelf`, or `unknown` (the default).

The two Secrets hold the [BMC credentials file](../../../credentials.example.json) and the service key for Fleet Intelligence with the **Enroll Machines** scope. Create them by hand, or sync them from Vault or OpenBao with the [examples](../examples/) and the [credentials guide](../../../docs/credentials.md).

See [Fleet Intelligence connection](../../../docs/configuration.md#fleet-intelligence-connection) for how the chart selects the service key Secret.

Configure backend egress with `proxy`, optional static-target BMC forward proxies with `bmcCollector.proxy`, and NICo REST/OAuth2 forwarding with `targetSource.proxy`. All three blocks accept `enabled`, `httpProxy`, `httpsProxy`, `allProxy`, and `noProxy`. These are separate from the authenticated NICo BMC proxy in `targetSource.bmcProxy`. See [proxy and TLS](../../../docs/configuration.md#proxy-and-tls) for routing and native environment variables.

## Choosing components

| To run | Set |
| --- | --- |
| Everything (default) | Nothing |
| Inventory and attestation only | `nicoHardwareHealth.enabled: false` and `otelGateway.enabled: false` |
| Health telemetry only | `bmcCollector.enabled: false` |
| NICo with your own OTLP/gRPC collector | `telemetry.endpoint` and `otelGateway.enabled: false` |

The gateway requires NICo. NICo's init container uses the collector image even when the collector is disabled.

The gateway requests 256 MiB of memory per pod and defaults to a 1 GiB limit. Override these values under `otelGateway.resources`. Backend exports use HTTP/1.1 so concurrent requests can use separate TCP connections. Metrics and logs each have 16 workers and a 192 MiB in-memory queue. The two queues can hold up to 384 MiB of serialized payloads combined. A full queue drops new batches for that signal. Allow additional memory for in-flight requests and processing.

## How it works

With release name `fleet-intelligence-oob-collector`, the workloads are named `fleet-intelligence-oob-collector`, `nico-hardware-health`, and `fleet-intelligence-oob-collector-otel-gateway`.

The chart turns `inventory` and optional NICo collection settings into a collector TOML file. NICo's init container runs `bmc-collector render-nico-config` on that file to generate NICo's configuration in a pod-local volume; every target kind becomes a generic Redfish endpoint. The collector, the init container, and NICo all mount the same credentials file at `/run/secrets/bmc/credentials.json`.

Set optional flat fields under `nicoHardwareHealth.config` to configure NICo collection. See [NICo collection controls](../../../docs/configuration.md#nico-collection-controls) for supported fields and defaults.

Every workload accepts `enabled`, `image`, `resources`, `nodeSelector`, `tolerations`, `affinity`, `podAnnotations`, and `logLevel`. Collector and NICo image tags default to the chart version, and `imagePullSecrets` sets registry credentials.

Helm checks value types, label key syntax, MAC uniqueness, and component combinations when you install. The collector checks the remaining rules, such as reserved label names, label counts, and value lengths, when it loads the configuration, including in NICo's init container.

After you change values, run `helm upgrade`. See [rotation and ownership](../../../docs/credentials.md#rotation-and-ownership) for what restarts automatically and what doesn't, and [values.yaml](values.yaml) and the [configuration reference](../../../docs/configuration.md) for every setting.

## NICo REST target discovery

Set `targetSource.type=nico` and configure REST access through `targetSource.apiUrl`, `targetSource.org`, and `targetSource.oauth2`. Set `targetSource.bmcProxy.url` and `targetSource.bmcProxy.tlsSecretName` (keys `ca.crt`, `tls.crt`, `tls.key`). Optionally set `targetSource.siteId` to the site served by that proxy. When unset, discovery lists machines across the organization and rejects a listing spanning multiple sites. NICo mode mounts the OAuth2 and proxy TLS Secrets instead of BMC credentials. Omit `inventory.targets` and disable the bundled health and gateway workloads. See [target source configuration](../../../docs/configuration.md#target-source) for the values and Secret requirements.
