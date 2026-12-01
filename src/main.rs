// Copyright (c) 2025-2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::fs::OpenOptions;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

use bmc_inventory::config::{self, NicoConfigOptions};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fleet_intelligence_oob::{
    DEFAULT_BMC_BURST, DEFAULT_BMC_MAX_IN_FLIGHT, DEFAULT_BMC_REQUESTS_PER_SECOND,
    DEFAULT_INVENTORY_INTERVAL_SECONDS, DEFAULT_REDFISH_TIMEOUT_SECONDS,
    DEFAULT_TARGET_CONCURRENCY, DEFAULT_TARGET_RETRY_DELAY_SECONDS, InventoryFormat,
    InventoryOptions, RuntimeOptions, run_inventory, run_runtime,
};

#[derive(Debug, Args)]
struct ServeEndpointsArgs {
    #[arg(short, long, default_value = "config.toml")]
    config: String,
    #[command(flatten)]
    server: ServerArgs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ServerMode {
    None,
    Tcp,
    Uds,
}

#[derive(Debug, Args)]
struct ServerArgs {
    /// Endpoint API listener; disabled unless explicitly enabled.
    #[arg(long = "server-mode", value_enum, default_value = "none")]
    mode: ServerMode,
    /// Plain HTTP bind address for TCP mode.
    #[arg(long = "server-address", default_value = "127.0.0.1:8080")]
    address: std::net::SocketAddr,
    /// Shared Unix socket path for UDS mode.
    #[arg(long = "server-socket", default_value = "/run/fleetint/endpoints.sock")]
    socket: std::path::PathBuf,
    /// Additional PEM trust anchors used by the server's BMC session client.
    #[arg(long = "server-bmc-ca")]
    bmc_ca: Option<std::path::PathBuf>,
}

impl From<ServerArgs> for endpoint_provider::Config {
    fn from(args: ServerArgs) -> Self {
        Self {
            mode: match args.mode {
                ServerMode::None => endpoint_provider::ServerMode::None,
                ServerMode::Tcp => endpoint_provider::ServerMode::Tcp(args.address),
                ServerMode::Uds => endpoint_provider::ServerMode::Uds(args.socket),
            },
            bmc_ca: args.bmc_ca,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "fleet-intelligence-oob", version = bmc_inventory::COLLECTOR_VERSION)]
#[command(about = "Fleet Intelligence out-of-band collector")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = "Serve endpoint discovery and BMC session tokens without backend enrollment")]
    ServeEndpoints(ServeEndpointsArgs),
    #[command(about = "Collect BMC data and write it to local output")]
    Inventory(InventoryArgs),
    #[command(about = "List discovered endpoints without BMC credentials or hardware queries")]
    Discover(DiscoverArgs),
    #[command(about = "Continuously collect BMC data and export it to Fleet Intelligence")]
    Run(RuntimeArgs),
    #[command(about = "Generate NICo static configuration from the collector config")]
    RenderNicoConfig(RenderNicoConfigArgs),
}

#[derive(Debug, Parser)]
struct DiscoverArgs {
    #[arg(short, long, default_value = "config.toml")]
    config: String,
}

#[derive(Debug, Parser)]
struct InventoryArgs {
    #[command(flatten)]
    collector: CollectorArgs,

    #[arg(long)]
    detail: bool,

    #[arg(long, default_value = "table", value_enum)]
    format: CliInventoryFormat,
}

#[derive(Clone, Debug, Args)]
struct CollectorArgs {
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    #[arg(long)]
    insecure_tls: bool,

    #[arg(long, default_value_t = DEFAULT_TARGET_CONCURRENCY)]
    target_concurrency: usize,

    #[arg(long, default_value_t = DEFAULT_BMC_MAX_IN_FLIGHT)]
    bmc_max_in_flight: u32,

    #[arg(long, default_value_t = DEFAULT_BMC_REQUESTS_PER_SECOND)]
    bmc_requests_per_second: u64,

    #[arg(long, default_value_t = DEFAULT_BMC_BURST)]
    bmc_burst: u64,

    #[arg(long, default_value_t = DEFAULT_REDFISH_TIMEOUT_SECONDS)]
    timeout_seconds: u64,

    /// Skip the per-BMC TCP connect latency probe.
    #[arg(long, env = "FLEETINT_DISABLE_LATENCY_PROBE")]
    disable_latency_probe: bool,
}

#[derive(Debug, Parser)]
struct RuntimeArgs {
    #[command(flatten)]
    collector: CollectorArgs,

    #[arg(long, env = "FLEETINT_BACKEND_URL")]
    backend_url: Option<String>,

    /// Service key with the Fleet Intelligence Enroll Machines scope.
    #[arg(long, env = "FLEETINT_SERVICE_KEY", hide_env_values = true)]
    service_key: Option<String>,

    #[arg(long, default_value_t = DEFAULT_INVENTORY_INTERVAL_SECONDS)]
    interval_seconds: u64,

    /// Seconds to wait before collecting targets that failed as a whole once
    /// more in the same cycle; 0 skips the retry. Hidden: for tests.
    #[arg(long, hide = true, default_value_t = DEFAULT_TARGET_RETRY_DELAY_SECONDS)]
    target_retry_delay_seconds: u64,
}

#[derive(Debug, Parser)]
struct RenderNicoConfigArgs {
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    #[arg(short, long)]
    output: String,

    #[arg(long, default_value = "http://localhost:4317")]
    otlp_endpoint: String,

    #[arg(long, default_value = "0.0.0.0:9009")]
    metrics_endpoint: String,

    /// Seconds between NICo FirmwareInventory status polls.
    #[arg(long, default_value_t = 1_800)]
    resource_status_firmware_poll_interval_seconds: u64,

    /// Disable periodic Redfish resource status OTLP logs from NICo.
    #[arg(long)]
    disable_resource_status_collection: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CliInventoryFormat {
    Table,
    Json,
}

impl From<CliInventoryFormat> for InventoryFormat {
    fn from(format: CliInventoryFormat) -> Self {
        match format {
            CliInventoryFormat::Table => Self::Table,
            CliInventoryFormat::Json => Self::Json,
        }
    }
}

impl CollectorArgs {
    fn into_inventory_options(self, detail: bool, format: InventoryFormat) -> InventoryOptions {
        InventoryOptions {
            config: self.config,
            insecure_tls: self.insecure_tls,
            detail,
            format,
            target_concurrency: self.target_concurrency,
            bmc_max_in_flight: self.bmc_max_in_flight,
            bmc_requests_per_second: self.bmc_requests_per_second,
            bmc_burst: self.bmc_burst,
            timeout_seconds: self.timeout_seconds,
            latency_probe: !self.disable_latency_probe,
        }
    }
}

fn write_private_file(path: &str, contents: &str) -> Result<(), Box<dyn Error>> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    options.mode(0o640);
    let mut file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o640))?;
    file.write_all(contents.as_bytes())?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let log_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let log_level = log_filter.to_string();
    tracing_subscriber::fmt()
        .with_env_filter(log_filter)
        .with_writer(std::io::stderr)
        .with_target(true)
        .compact()
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::ServeEndpoints(args) => {
            let server: endpoint_provider::Config = args.server.into();
            let credentials_file = if server.mode == endpoint_provider::ServerMode::None {
                None
            } else {
                config::load_provider_source_config(&args.config)
                    .await?
                    .settings
                    .credentials_file()
                    .map(std::path::Path::to_owned)
            };
            let source = std::sync::Arc::new(ServerSource {
                path: args.config,
                credentials_file: credentials_file.clone(),
            });
            endpoint_provider::serve(
                source,
                credentials_file,
                server,
                fleet_intelligence_oob::shutdown_signal(),
            )
            .await
            .map_err(|error| error as Box<dyn Error>)?;
        }

        Command::Discover(args) => {
            let selected = config::load_source_config(&args.config).await?;
            let endpoints = selected.discover().await?;
            endpoint_provider::write_discovery_json(&endpoints, std::io::stdout().lock())
                .map_err(|error| error as Box<dyn Error>)?;
        }
        Command::Inventory(args) => {
            let format = args.format.into();
            run_inventory(args.collector.into_inventory_options(args.detail, format)).await?
        }
        Command::Run(args) => {
            let format = InventoryFormat::Json;
            run_runtime(RuntimeOptions {
                inventory: args.collector.into_inventory_options(false, format),
                backend_url: args.backend_url,
                service_key: args.service_key,
                interval_seconds: args.interval_seconds,
                target_retry_delay: (args.target_retry_delay_seconds > 0)
                    .then(|| std::time::Duration::from_secs(args.target_retry_delay_seconds)),
                log_level,
            })
            .await?
        }
        Command::RenderNicoConfig(args) => {
            let collector_config = config::load_config(&args.config)?;
            let rendered = config::render_nico_config(
                &collector_config,
                &NicoConfigOptions {
                    otlp_endpoint: args.otlp_endpoint,
                    metrics_endpoint: args.metrics_endpoint,
                    resource_status_collection: !args.disable_resource_status_collection,
                    resource_status_firmware_poll_interval_seconds: args
                        .resource_status_firmware_poll_interval_seconds,
                },
            )?;
            write_private_file(&args.output, &rendered)?;
        }
    }
    Ok(())
}

// Enclosing TOML parsing stays in the collector. The provider only sees its own
// source interface; each refresh reloads endpoint definitions and placement.
struct ServerSource {
    path: String,
    credentials_file: Option<std::path::PathBuf>,
}

#[async_trait::async_trait]
impl endpoint_provider::EndpointSource for ServerSource {
    async fn discover(
        &self,
    ) -> Result<endpoint_provider::EndpointSnapshot, endpoint_provider::EndpointSourceError> {
        let selected = config::load_provider_source_config(&self.path)
            .await
            .map_err(|error| error.to_string())?;
        if selected.settings.credentials_file() != self.credentials_file.as_deref() {
            return Err("credential file path changed; restart the endpoint server".into());
        }
        let endpoints = selected
            .discover()
            .await
            .map_err(|error| error.to_string())?;
        Ok(endpoints.into())
    }
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn endpoint_server_is_disabled_by_default() {
        let cli = Cli::try_parse_from(["bmc-collector", "serve-endpoints"]).unwrap();
        let Command::ServeEndpoints(args) = cli.command else {
            panic!("wrong command")
        };
        assert_eq!(args.server.mode, ServerMode::None);
    }
}

#[cfg(test)]
mod server_source_tests {
    use super::*;
    use endpoint_provider::EndpointSource;

    #[tokio::test]
    async fn reloads_endpoint_definitions_and_rejects_credential_path_changes() {
        let directory = std::env::temp_dir().join(format!(
            "ep-source-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("config.toml");
        let config = |ip: &str, credentials: &str| {
            format!(
                "[credentials]\nfile = '{credentials}'\n[[targets]]\nip = '{ip}'\nmac = '001122334455'\n"
            )
        };
        std::fs::write(&path, config("192.0.2.1", "credentials.json")).unwrap();
        let source = ServerSource {
            path: path.to_string_lossy().into_owned(),
            credentials_file: Some(directory.join("credentials.json")),
        };
        assert_eq!(
            source.discover().await.unwrap()[0].ip.to_string(),
            "192.0.2.1"
        );
        std::fs::write(&path, config("192.0.2.2", "credentials.json")).unwrap();
        assert_eq!(
            source.discover().await.unwrap()[0].ip.to_string(),
            "192.0.2.2"
        );
        std::fs::write(&path, config("192.0.2.2", "other.json")).unwrap();
        assert!(
            source
                .discover()
                .await
                .unwrap_err()
                .to_string()
                .contains("restart")
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
