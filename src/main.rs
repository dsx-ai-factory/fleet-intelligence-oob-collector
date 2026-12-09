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
use std::fs::{self, OpenOptions};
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

    /// Service name of the bundled Kubernetes OTLP gateway.
    #[arg(
        long,
        requires = "kubernetes_namespace",
        conflicts_with = "otlp_endpoint"
    )]
    kubernetes_gateway_service: Option<String>,

    /// Namespace of the bundled gateway Service and NICo pod.
    #[arg(long, requires = "kubernetes_gateway_service")]
    kubernetes_namespace: Option<String>,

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

fn kubernetes_gateway_endpoint(service: &str, namespace: &str, resolv_conf: &str) -> String {
    let namespace_prefix = format!("{namespace}.svc.");
    // Read the full search directive because musl skips resolver lines over its limit.
    let search = resolv_conf.lines().rev().find_map(|line| {
        let mut fields = line.split(['#', ';']).next()?.split_ascii_whitespace();
        (fields.next()? == "search").then_some(fields)
    });
    let suffix = search.and_then(|fields| {
        fields
            .map(|suffix| suffix.trim_end_matches('.'))
            .find(|suffix| suffix.starts_with(&namespace_prefix))
    });
    if let Some(suffix) = suffix {
        return format!("http://{service}.{suffix}.:4317");
    }

    tracing::warn!(
        "could not discover Kubernetes cluster DNS domain from /etc/resolv.conf, using the short OTLP gateway name"
    );
    format!("http://{service}:4317")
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
            let otlp_endpoint = match (args.kubernetes_gateway_service, args.kubernetes_namespace) {
                (Some(service), Some(namespace)) => {
                    let resolv_conf = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
                    kubernetes_gateway_endpoint(&service, &namespace, &resolv_conf)
                }
                _ => args.otlp_endpoint,
            };
            let rendered = config::render_nico_config(
                &collector_config,
                &NicoConfigOptions {
                    otlp_endpoint,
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
mod tests {
    use super::*;

    #[test]
    fn gateway_discovery_reads_an_oversized_search_line() {
        let node_suffix = format!(
            "{}.{}.{}.{}.example",
            "a".repeat(48),
            "b".repeat(48),
            "c".repeat(48),
            "d".repeat(48)
        );
        let search =
            format!("search qa.svc.cluster.local svc.cluster.local cluster.local {node_suffix}");
        assert_eq!(search.len(), 263);
        let resolv_conf = format!("{search}\nnameserver 192.0.2.53\noptions ndots:5\n");
        assert_eq!(
            kubernetes_gateway_endpoint("gateway", "qa", &resolv_conf),
            "http://gateway.qa.svc.cluster.local.:4317"
        );
    }

    #[test]
    fn gateway_discovery_selects_the_namespace_suffix_from_the_last_search_line() {
        let resolv_conf = "search qa.svc.old.example\n\
            search other.svc.example qa.svc.k8s.example. qa.svc.later.example # comment\n";
        assert_eq!(
            kubernetes_gateway_endpoint("gateway", "qa", resolv_conf),
            "http://gateway.qa.svc.k8s.example.:4317"
        );
    }

    #[test]
    fn gateway_discovery_falls_back_without_a_namespace_suffix() {
        for resolv_conf in [
            "",
            "search other.svc.example svc.example # qa.svc.comment.example\n",
            "search qa.svc.\n",
        ] {
            assert_eq!(
                kubernetes_gateway_endpoint("gateway", "qa", resolv_conf),
                "http://gateway:4317"
            );
        }
    }

    #[test]
    fn gateway_discovery_flags_are_paired_and_exclude_an_explicit_endpoint() {
        let parse = |options: &[&str]| {
            RenderNicoConfigArgs::try_parse_from(
                ["render-nico-config", "--output", "nico.toml"]
                    .into_iter()
                    .chain(options.iter().copied()),
            )
        };
        let gateway = ["--kubernetes-gateway-service", "gateway"];
        let namespace = ["--kubernetes-namespace", "qa"];
        let external = ["--otlp-endpoint", "https://gateway.example:4317"];
        assert!(parse(&[gateway, namespace].concat()).is_ok());
        assert!(parse(&gateway).is_err());
        assert!(parse(&namespace).is_err());
        assert!(parse(&[gateway, namespace, external].concat()).is_err());
        assert_eq!(parse(&external).unwrap().otlp_endpoint, external[1]);
        assert_eq!(parse(&[]).unwrap().otlp_endpoint, "http://localhost:4317");
    }
}
