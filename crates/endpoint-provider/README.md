# Endpoint Provider

This crate owns endpoint discovery and configuration shared by inventory and attestation. It has no dependency on either collection crate.

`EndpointSource` returns a complete, credential-free `EndpointSnapshot` or an error. `StaticEndpointSource` supplies configured endpoints; `NicoRestEndpointSource` discovers machines and placement through NICo REST. Provider-specific API types stay inside their adapter. Sources such as NetBox or Nautobot can implement the same interface.

Shared models live in `models.rs`: `Endpoint`, `EndpointSnapshot`, `TargetKind`, `OAuth2Config`, and `Target`. Configuration loading and finalization apply placement defaults, validate identities and labels, and resolve static BMC credentials. NICo endpoints require the authenticated BMC proxy and omit local BMC credentials. The BMC MAC remains the identity for both collection paths.

`config::load_source_config` loads discovery settings without contacting a provider. `config::load_config_async` resolves the selected provider for one collection cycle. Static configuration tools use `config::load_config`; the NICo health renderer projects the shared endpoint configuration into the bundled health service's format.

Run the provider and configuration tests with `cargo test -p endpoint-provider --locked`. See [configuration](../../docs/configuration.md) and the [implementation notes](../../CONTRIBUTING.md#implementation-notes) for the operator settings and runtime contract.
