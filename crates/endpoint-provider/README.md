# Endpoint Provider

This library owns endpoint discovery, source configuration, and BMC credential resolution for the collector and future service consumers. It also serves HTTP discovery and exchanges stored credentials for Redfish session tokens. It has no dependencies on other workspace crates or collector configuration.

`EndpointSource` returns a complete, credential-free `EndpointSnapshot` or an error. `StaticEndpointConfig` defines the static endpoint schema, and `StaticEndpointSource::from_config` parses the deserialized definitions into endpoints; `NicoRestEndpointSource` discovers machines and placement through NICo REST. Provider-specific API types stay inside their adapter. Sources such as NetBox or Nautobot can implement the same interface.

Shared models live in `models.rs`: `Endpoint`, `EndpointSnapshot`, `EndpointKind`, and `OAuth2Config`. An endpoint contains its BMC MAC, management IP/port, name, kind, placement, user labels, and a credential profile reference. Sources own upstream authentication, scope validation, filtering, pagination, and field mapping. The BMC MAC remains the endpoint identity.

Static endpoint definitions are deserializable independently of collector configuration. The caller supplies the enclosing document and file/reload policy; `static_source.rs` owns the endpoint fields, defaults, and MAC parsing. Static `mac` is required; missing, blank, or invalid values fail loading. `credentials_profile` links an endpoint to the provider-owned credential store. Discovery itself does not need to read the secret file.

`NicoRestConfig` configures NICo API discovery and OAuth2 credential file references without BMC proxy settings. The collector retains its enclosing TOML configuration, proxy TLS settings, collection labels, and bundled NICo health rendering through `bmc_inventory::config`. The collector shares the discovered endpoint listing between inventory and attestation.

`credentials.rs` owns `CredentialsConfig`, credential-file loading, canonical MAC overrides, profile resolution, and Basic Auth credentials. `CredentialStore` is a validated snapshot; load it again to observe rotated files. `resolve` returns `BasicAuthCredentials` for a MAC and optional profile. Its Debug output redacts the username and password, and resolved credentials are not serialized into endpoint discovery responses. The collector delegates initial resolution and credential reloads to this API.

`serve(source, credentials_file, config, shutdown)` runs the same library over TCP or a Unix socket. The caller supplies an `Arc<dyn EndpointSource>`, an optional credentials-file path, listener settings, and a shutdown future. No CLI or signal handling lives in this crate. Discovery refreshes every 30 seconds; credentials are reloaded with each refresh. Failed refreshes retain the previous snapshot until its original deadline. Token creation is serialized per endpoint and bounded globally; collection integration must share the host's BMC admission policy before colocating serving and collection.

The routes are `GET /v1/endpoints` and `POST /v1/endpoints/{id}/token`. The [OpenAPI contract](openapi.yaml) defines snapshots and token grants. See [HTTP endpoint provider](../../docs/architecture.md#http-endpoint-provider) for commands, access controls, and token renewal.

Run the provider tests with `cargo test -p endpoint-provider --locked`, and the collector configuration tests with `cargo test -p bmc-inventory --locked`. See [configuration](../../docs/configuration.md) and the [implementation notes](../../CONTRIBUTING.md#implementation-notes) for the operator settings and runtime contract.
