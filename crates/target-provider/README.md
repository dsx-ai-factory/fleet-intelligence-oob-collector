# Target provider

A `Target` represents one managed device. It owns the kind, name, compute zone, node group, and user labels. Its required `BmcEndpoint` holds the Redfish IP address, optional port, BMC MAC, and optional credential profile name. Fleet Intelligence uses the BMC MAC to identify the device across inventory and attestation.

## Discovery

`TargetSource::discover` returns an immutable `TargetSnapshot` shared across consumers. A failed listing returns an error. The caller owns file reloads and chooses when to start a new discovery.

- `StaticTargetSource::from_config` converts flat `StaticTargetConfig` records from `[[targets]]` into devices. It requires a valid MAC for every BMC.
- `NicoRestTargetSource` authenticates with OAuth2, checks site scope, reads paginated machine metadata, and maps each eligible machine to a compute target. The collector configures the NICo BMC proxy separately.

`write_discovery_json` writes an array of targets. Each record exposes `ip`, `mac`, and `credentials_profile` alongside the device metadata and omits the port. Discovery never needs the BMC credentials file.

## Collection

The collector applies placement defaults, validates labels and identity, and builds its own collection records. For static targets, `CredentialStore::resolve` takes the BMC MAC and optional profile name. Each field in a MAC override takes precedence over the corresponding profile field. Reload the store to pick up a rotated file. Resolved credentials stay separate from the discovered target.

Run `cargo test -p target-provider --locked` for the source and credential tests and `cargo test -p bmc-inventory --locked` for the collector integration. See the [configuration guide](../../docs/configuration.md) and [implementation notes](../../CONTRIBUTING.md#implementation-notes).
