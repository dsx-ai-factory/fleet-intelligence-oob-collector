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
use std::path::PathBuf;

use bmc_inventory::config::{self, NicoConfigOptions};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fleet_intelligence_oob::{
    DEFAULT_BMC_BURST, DEFAULT_BMC_MAX_IN_FLIGHT, DEFAULT_BMC_REQUESTS_PER_SECOND,
    DEFAULT_INVENTORY_INTERVAL_SECONDS, DEFAULT_REDFISH_TIMEOUT_SECONDS,
    DEFAULT_TARGET_CONCURRENCY, DEFAULT_TARGET_RETRY_DELAY_SECONDS, DiagnosticsOptions,
    InventoryFormat, InventoryOptions, RuntimeOptions, run_diagnostics, run_inventory, run_runtime,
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
    #[command(about = "Read and attest named BMCs and print a JSON diagnostics report")]
    Diagnose(DiagnoseArgs),
}

#[derive(Debug, Parser)]
struct DiagnoseArgs {
    #[arg(short, long, default_value = "config.toml")]
    config: String,

    /// BMC MAC of a configured target to read. Repeat to read more targets.
    #[arg(long = "bmc-mac", required = true)]
    bmc_macs: Vec<String>,

    /// Write the report to this new file, readable only by you, instead of
    /// standard output. An existing file is never overwritten.
    #[arg(short, long)]
    output: Option<String>,

    #[arg(long)]
    insecure_tls: bool,

    #[arg(long, default_value_t = DEFAULT_BMC_MAX_IN_FLIGHT)]
    bmc_max_in_flight: u32,

    #[arg(long, default_value_t = DEFAULT_BMC_REQUESTS_PER_SECOND)]
    bmc_requests_per_second: u64,

    #[arg(long, default_value_t = DEFAULT_BMC_BURST)]
    bmc_burst: u64,

    #[arg(long, default_value_t = DEFAULT_REDFISH_TIMEOUT_SECONDS)]
    timeout_seconds: u64,

    /// Skip attestation, which asks the BMC's GPUs for signed measurements.
    #[arg(long)]
    skip_attestation: bool,

    /// Skip the survey, which reads every page and member of the BMC's
    /// Systems, Chassis, Managers, and FirmwareInventory collections.
    #[arg(long)]
    skip_survey: bool,

    /// Also read this Redfish path, such as /redfish/v1/Chassis?$skip=50,
    /// and include the response. Repeat to read more paths.
    #[arg(long = "path")]
    paths: Vec<String>,

    /// Include the reports `run` and `inventory` saved in this directory
    /// when collecting a named BMC failed.
    #[arg(long, env = "FLEETINT_DIAGNOSTICS_DIR")]
    diagnostics_dir: Option<PathBuf>,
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

    /// Save a diagnostics report in this directory each time collecting a
    /// BMC's inventory fails, keeping the newest 3 per BMC.
    #[arg(long, env = "FLEETINT_DIAGNOSTICS_DIR")]
    diagnostics_dir: Option<PathBuf>,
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
            diagnostics_dir: self.diagnostics_dir,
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

/// Creates `path` only if nothing, not even a symlink, is there, and leaves
/// it readable only by its owner.
fn write_new_private_file(path: &str, contents: &str) -> Result<(), Box<dyn Error>> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .map_err(|error| format!("cannot create {path}: {error}"))?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(contents.as_bytes())?;
    file.write_all(b"\n")?;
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
        Command::Diagnose(args) => {
            // Fail before reading any BMC. Creating the file stays the check
            // that keeps an existing file safe.
            if let Some(path) = &args.output
                && std::fs::symlink_metadata(path).is_ok()
            {
                return Err(format!("{path} already exists; choose a new output file").into());
            }
            let report = run_diagnostics(DiagnosticsOptions {
                config: args.config,
                bmc_macs: args.bmc_macs,
                insecure_tls: args.insecure_tls,
                bmc_max_in_flight: args.bmc_max_in_flight,
                bmc_requests_per_second: args.bmc_requests_per_second,
                bmc_burst: args.bmc_burst,
                timeout_seconds: args.timeout_seconds,
                skip_attestation: args.skip_attestation,
                skip_survey: args.skip_survey,
                paths: args.paths,
                diagnostics_dir: args.diagnostics_dir,
            })
            .await?;
            match &args.output {
                Some(path) => write_new_private_file(path, &report)?,
                None => println!("{report}"),
            }
        }
    }
    Ok(())
}
