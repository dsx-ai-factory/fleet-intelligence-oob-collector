# Target provider

A `Target` represents one managed device. It owns the kind, name, compute zone, node group, and user labels. Its required `BmcEndpoint` holds the Redfish IP address, optional port, BMC MAC, and optional credential profile name. `Target::id()` returns the BMC MAC, the identity Fleet Intelligence uses for inventory and attestation.

## Discovery

`TargetSource::discover` returns an immutable `TargetSnapshot` shared across consumers. A failed listing returns an error. The caller owns file reloads and chooses when to start a new discovery.

Static and NICo discovery use the same validator. Each candidate retains its valid MAC and socket address even when another field fails. The validator canonicalizes IPv4-mapped addresses, uses port 443 for conflict checks when the port is absent, and rejects all claimants of a duplicate MAC or socket address. Blank and overlong names become absent. Overlong names trigger a warning that identifies the BMC by MAC. Invalid placement fields are dropped individually. Both sources fail if no usable targets remain.

- `discover_static_targets` returns usable devices in configuration order. Configuration tools use `StaticTargetSource::from_config` to reject invalid entries immediately.
- `NicoRestTargetSource` authenticates with OAuth2, checks site scope, reads paginated machine metadata, and maps each eligible machine to a compute target. The collector configures the NICo BMC proxy separately.

`write_discovery_json` writes an array of targets. Each record contains device metadata and a nested `bmc` object with `ip`, `port`, `mac`, and `credentials_profile`. An unspecified port or profile is `null`. Discovery never needs the BMC credentials file.

## Collection

`RuntimeTargets::discover` reads the source once, checks that the listing is nonempty and has unique MACs, applies placement defaults, and merges user labels. Target labels override shared values. Validation reserves space for the labels that inventory adds later. Diagnostic discovery applies the same placement rules and leaves user labels unmerged.

The collector attaches the cycle’s credential store to `RuntimeTargets`. The optional Unix API borrows this snapshot for publication. Inventory consumes it to build `bmc_inventory::config::ResolvedTarget` records. For static targets, `CredentialStore::resolve` takes the BMC MAC and optional profile name. Each field in a MAC override takes precedence over the corresponding profile field. Reload the store to pick up a rotated file. Resolved credentials stay separate from the discovered target.

Run `cargo test -p target-provider --locked` for the source and credential tests and `cargo test -p bmc-inventory --locked` for the collector integration. See the [configuration guide](../../docs/configuration.md) and [implementation notes](../../CONTRIBUTING.md#implementation-notes).

## Local target API

The collector enables the [Unix socket API](openapi.yaml) with `run --server-mode unix`. The runtime supplies the socket path and a dedicated HTTPS client configured with the collector’s BMC certificate policy. The runtime publishes discovery results at startup and on subsequent collection cycles. The API serves the last published snapshot without polling or expiring it. The provider caches and cleans up BMC sessions.

`GET /v1/targets` returns device metadata and a nested `bmc` connection without credential profiles or secrets. `POST /v1/targets/{id}/bmc/token` accepts the discovered connection as `expected_bmc` and returns HTTP 409 if the connection changed. See the [operator guide](../../docs/architecture.md#http-target-provider) for token renewal and timeout behavior.
