# Inventory Collection Notes

This package collects inventory from BMC Redfish endpoints and exports it through table, JSON, and backend sinks. Each target produces a `NodeInventory` observation with collected resources and collection errors.

See the [architecture guide](../../docs/architecture.md) for runtime orchestration and the [configuration guide](../../docs/configuration.md) for target setup.

## Pipeline

```text
Target
  -> source::RedfishSource
  -> models::NodeInventory
  -> sink::{TableSink, JsonSink, BackendSink}
```

Each observation is identified by its required configured BMC MAC in `source.mac`, formatted as uppercase colon-separated text. The collector gathers managers, systems, processors, memory modules, storage/drives, secure boot, chassis, PCIe devices, power supplies, firmware, fabrics, and switches.

Before collection, `endpoint_provider::EndpointSource` discovers credential-free BMC endpoints. `StaticEndpointSource` supplies the existing TOML targets. The collector's provider-independent `config::EndpointConfig` can also load shared settings without TOML targets and resolve any `EndpointSource`; a shared finalizer applies defaults, validates labels and identities, builds derived labels, and resolves static-target credentials to produce the `Target` values consumed by the inventory pipeline. NICo targets use the required authenticated BMC proxy without a local credential profile. The runtime shares one resolved snapshot between inventory and attestation. Future API providers implement endpoint discovery without changing hardware collection or BMC identity. See the [implementation notes](../../CONTRIBUTING.md#implementation-notes) for the provider contract.

A configured target name provides a display label. System hostnames come from the Redfish ComputerSystem resource.

## Backend Integration

All observations, including collection failures, are sent to the backend. Upload failures are reported per target, and collection errors are reported separately from upload outcomes.

Attestation identifies configured BMCs by MAC and needs each node's inventory to have been uploaded at least once. Attestation is attempted after the inventory phase for every configured BMC, independently of its inventory upload result.

## Partial Collection

A domain failure is recorded in `domainErrors` while successfully collected data remains available. A failure that prevents collection, such as an unavailable Redfish service root, is recorded in `targetError`.

Fabrics and switches are fetched independently. An unreadable member or malformed switch OEM data produces a scoped domain error. Missing collection `Members` is an error rather than an empty result.

Chassis are read as one collection. If that read fails, for example because a chassis listed in the collection returns 404 or an expanded collection omits required fields, each listed chassis is read on its own. A chassis that cannot be read produces a `chassis` domain error scoped to its sanitized resource path, for example `/redfish/v1/Chassis/Shelf:1`, and the other chassis are kept. If the fallback reads no chassis, including when its collection has no members, the original collection error is reported once, without a resource. A successful empty initial collection is reported as empty without an error.

## Domain Error Contract

Backend consumers use `domainErrors[].domain` and optional `resource` to decide which data can be updated. Scoped errors carry sanitized `@odata.id` paths, matched against stored `odataId`; consumers also accept legacy ID scopes matched against `id`. For a nested collection failure, the scope identifies its parent system or chassis, including when processor OEM decoding fails. Fabric and switch errors identify the failed fabric or switch and preserve the entire fabrics section. Error messages are descriptive and are not parsed for control flow.

| Domain | Resource | Backend write behavior |
|--------|----------|------------------------|
| `managers` | `null` | Keep stored manager data. |
| `systems` | `null` | Keep stored system data, including secure boot. |
| `systems.processors` | system resource path | Update system data while keeping stored processors. |
| `systems.memory` | system resource path | Update system data while keeping stored memory modules. |
| `systems.storage` | system resource path | Keep the system's stored storage and drives if any controller/drive read fails. |
| `chassis.powerSupplies` | chassis resource path | Update chassis data while keeping stored power supplies. |
| `systems.secureBoot` | system resource path | Update system data while keeping stored secure boot state. |
| `chassis` | `null` | Keep the entire stored chassis section, including PCIe devices. |
| `chassis` | sanitized chassis resource path (legacy chassis ID accepted) | Update reported chassis, preserve stored entries whose `odataId` matches a failed path or whose `id` matches a legacy scope, and remove unreported chassis that have no corresponding error. Reported entries take precedence over preserved entries with the same `id`. |
| `chassis.pcieDevices` | chassis resource path | Update chassis data while keeping stored PCIe devices. |
| `firmware` | `null` | Keep stored firmware data. |
| `fabrics` or `fabrics.switches` | any | Keep the entire stored fabrics section. |

Consumer support for path scopes must be deployed before collectors emit them. Hostnames, credentials, and query parameters are removed from exported resource paths.

On first ingest, the backend stores available partial data and its domain errors. A `targetError` records collection failure without updating stored inventory.

## Network Latency Measurement

`latency[]` reports TCP connection time to the BMC's Redfish port. Successful measurements include `minUs` and `medianUs`. Each probe round makes five attempts with 100 milliseconds between attempts and a two-second timeout per attempt; at least three must succeed to report latency values. Use the minimum to compare latency with less transient queuing noise. The probe excludes TLS, HTTP, and BMC application processing.

Measurement status is `ok`, `unavailable`, `intercepted`, or `disabled`. A check at the start of each local inventory command or runtime inventory phase detects local TCP interception and skips target probes when present. Disable probing with `--disable-latency-probe` or `bmcCollector.latencyProbe.enabled: false`.

Targets with `targetError` are not probed. Probe failures do not populate `domainErrors` or `targetError`.

## Output Conventions

- Local JSON output is an array of observations using schema `inventory.v1alpha1` and camelCase field names. Backend batches wrap observations with the collector metadata described in [Configuration](../../docs/configuration.md#reported-collector-behavior). Optional Redfish fields remain optional, and enum values use their Redfish spelling.
- Chassis location, processor summaries, and memory summaries retain their nested structure. Table output presents selected values without changing the model.
- Resource references use `odataId`. Standard relationships appear in `links` as arrays of references; firmware `relatedItem` is separate. Linked resources are not fetched solely to populate references.
- Exported errors are sanitized. Reference URLs omit authority and query parameters while retaining fragments.
