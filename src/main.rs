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

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ServerMode {
    None,
    Unix,
    Tcp,
}

#[derive(Debug, Args)]
struct ServerArgs {
    /// Endpoint API listener; disabled unless explicitly enabled.
    #[arg(long = "server-mode", value_enum, default_value = "none")]
    mode: ServerMode,
    /// Unix socket path (unix only; default /run/fleetint/endpoints.sock).
    #[arg(long = "server-socket")]
    socket: Option<std::path::PathBuf>,
    /// TCP bind address (tcp only; default 127.0.0.1:9412).
    #[arg(long = "server-address")]
    address: Option<std::net::SocketAddr>,
    /// PEM server certificate chain (tcp only; loaded at startup).
    #[arg(long = "server-tls-cert", requires = "tls_key")]
    tls_cert: Option<std::path::PathBuf>,
    /// PEM private key matching the server certificate (tcp only).
    #[arg(long = "server-tls-key", requires = "tls_cert")]
    tls_key: Option<std::path::PathBuf>,
    /// Client CA bundle requiring mTLS (mandatory off loopback; tcp only).
    #[arg(long = "server-client-ca", requires = "tls_cert")]
    client_ca: Option<std::path::PathBuf>,
}

impl TryFrom<ServerArgs> for endpoint_provider::Config {
    type Error = String;

    fn try_from(args: ServerArgs) -> Result<Self, Self::Error> {
        let tcp_options = args.address.is_some()
            || args.tls_cert.is_some()
            || args.tls_key.is_some()
            || args.client_ca.is_some();
        let mode = match args.mode {
            ServerMode::None => {
                if args.socket.is_some() || tcp_options {
                    return Err("server transport options require --server-mode unix or tcp".into());
                }
                endpoint_provider::ServerMode::None
            }
            ServerMode::Unix => {
                if tcp_options {
                    return Err("TCP/TLS options require --server-mode tcp".into());
                }
                endpoint_provider::ServerMode::Unix(
                    args.socket
                        .unwrap_or_else(|| "/run/fleetint/endpoints.sock".into()),
                )
            }
            ServerMode::Tcp => {
                if args.socket.is_some() {
                    return Err("--server-socket requires --server-mode unix".into());
                }
                let tls = match (args.tls_cert, args.tls_key) {
                    (Some(cert), Some(key)) => Some(endpoint_provider::TlsConfig {
                        cert,
                        key,
                        client_ca: args.client_ca,
                    }),
                    (None, None) if args.client_ca.is_none() => None,
                    _ => {
                        return Err("server TLS requires both a certificate and private key".into());
                    }
                };
                endpoint_provider::ServerMode::Tcp {
                    addr: args
                        .address
                        .unwrap_or_else(|| ([127, 0, 0, 1], 9412).into()),
                    tls,
                }
            }
        };
        mode.validate()?;
        Ok(Self {
            mode,
            ..Self::default()
        })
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

    /// Skip BMC certificate verification; set --insecure-tls=false to verify.
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set,
        num_args = 0..=1, default_missing_value = "true", require_equals = true)]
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
    server: ServerArgs,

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
            let insecure_tls = args.collector.insecure_tls;
            let endpoint_server: endpoint_provider::Config = args.server.try_into()?;
            run_runtime(RuntimeOptions {
                inventory: args.collector.into_inventory_options(false, format),
                backend_url: args.backend_url,
                service_key: args.service_key,
                interval_seconds: args.interval_seconds,
                target_retry_delay: (args.target_retry_delay_seconds > 0)
                    .then(|| std::time::Duration::from_secs(args.target_retry_delay_seconds)),
                log_level,
                endpoint_server: endpoint_provider::Config {
                    insecure_tls,
                    ..endpoint_server
                },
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

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn bmc_tls_is_skipped_by_default_and_can_be_verified_explicitly() {
        for (flags, expected) in [
            (vec![], true),
            (vec!["--insecure-tls"], true),
            (vec!["--insecure-tls=true"], true),
            (vec!["--insecure-tls=false"], false),
        ] {
            for command in ["run", "inventory"] {
                let cli =
                    Cli::try_parse_from([vec!["bmc-collector", command], flags.clone()].concat())
                        .unwrap();
                let actual = match cli.command {
                    Command::Run(args) => args.collector.insecure_tls,
                    Command::Inventory(args) => args.collector.insecure_tls,
                    _ => unreachable!(),
                };
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn tcp_defaults_and_invalid_transport_combinations() {
        let cli = Cli::try_parse_from(["bmc-collector", "run", "--server-mode", "tcp"]).unwrap();
        let Command::Run(args) = cli.command else {
            panic!("wrong command");
        };
        let config: endpoint_provider::Config = args.server.try_into().unwrap();
        assert_eq!(
            config.mode,
            endpoint_provider::ServerMode::Tcp {
                addr: "127.0.0.1:9412".parse().unwrap(),
                tls: None
            }
        );
        for args in [
            vec!["--server-mode", "tcp", "--server-address", "0.0.0.0:9412"],
            vec!["--server-mode", "tcp", "--server-socket", "/tmp/a.sock"],
            vec![
                "--server-mode",
                "unix",
                "--server-address",
                "127.0.0.1:9412",
            ],
            vec!["--server-address", "127.0.0.1:9412"],
            vec!["--server-mode", "tcp", "--server-tls-cert", "cert.pem"],
            vec!["--server-mode", "tcp", "--server-client-ca", "ca.pem"],
        ] {
            let args = [vec!["bmc-collector", "run"], args].concat();
            let accepted = Cli::try_parse_from(args).ok().is_some_and(|cli| {
                let Command::Run(args) = cli.command else {
                    return false;
                };
                endpoint_provider::Config::try_from(args.server).is_ok()
            });
            assert!(!accepted);
        }
    }

    #[test]
    fn endpoint_server_is_disabled_by_default() {
        let cli = Cli::try_parse_from(["bmc-collector", "run"]).unwrap();
        let Command::Run(args) = cli.command else {
            panic!("wrong command")
        };
        assert_eq!(args.server.mode, ServerMode::None);
    }

    #[test]
    fn endpoint_server_can_be_enabled_on_run() {
        let cli = Cli::try_parse_from([
            "bmc-collector",
            "run",
            "--server-mode",
            "unix",
            "--server-socket",
            "/tmp/endpoints.sock",
        ])
        .unwrap();
        let Command::Run(args) = cli.command else {
            panic!("wrong command")
        };
        let config: endpoint_provider::Config = args.server.try_into().unwrap();
        assert_eq!(
            config.mode,
            endpoint_provider::ServerMode::Unix("/tmp/endpoints.sock".into())
        );
        assert!(Cli::try_parse_from(["bmc-collector", "serve-endpoints"]).is_err());
    }
}
