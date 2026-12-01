# Endpoint Provider

This library owns credential-free endpoint discovery for the collector and future service consumers. It has no dependencies on other workspace crates, BMC collection, or Redfish transport. HTTP serving and BMC session exchange can be added to this crate separately.

`EndpointSource` returns a complete, credential-free `EndpointSnapshot` or an error. `StaticEndpointConfig` defines the static endpoint schema, and `StaticEndpointSource::from_config` parses the deserialized definitions into endpoints; `NicoRestEndpointSource` discovers machines and placement through NICo REST. Provider-specific API types stay inside their adapter. Sources such as NetBox or Nautobot can implement the same interface.

Shared models live in `models.rs`: `Endpoint`, `EndpointSnapshot`, `EndpointKind`, and `OAuth2Config`. An endpoint contains its BMC MAC, management IP/port, name, kind, placement, user labels, and a credential profile reference. Sources own upstream authentication, scope validation, filtering, pagination, and field mapping. The BMC MAC remains the endpoint identity.

Static endpoint definitions are deserializable independently of collector configuration. The caller supplies the enclosing document and file/reload policy; `static_source.rs` owns the endpoint fields, defaults, and MAC parsing. `credentials_profile` is a reference, and discovery does not load BMC credentials.

`NicoRestConfig` configures NICo API discovery and OAuth2 credential file references without BMC proxy settings. The collector retains its TOML configuration, resolves BMC credentials and proxy TLS settings, applies collection labels, and renders bundled NICo health configuration through `bmc_inventory::config`. The collector shares the discovered endpoint listing between inventory and attestation.

Run the provider and configuration tests with `cargo test -p endpoint-provider --locked`. See [configuration](../../docs/configuration.md) and the [implementation notes](../../CONTRIBUTING.md#implementation-notes) for the operator settings and runtime contract.
