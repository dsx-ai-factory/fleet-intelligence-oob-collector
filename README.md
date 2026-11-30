# Fleet Intelligence Out-of-Band Collector

The Fleet Intelligence out-of-band (OOB) collector gathers hardware inventory and GPU attestation evidence from server BMCs over Redfish. Its Helm deployment and Linux packages include NICo hardware health for BMC metrics and logs, and an authenticated OpenTelemetry gateway for telemetry export. Collection runs independently of the host operating system, without an in-band host agent.

## What it provides

- Inventory collection for systems, managers, chassis, processors, PCIe devices, memory modules, storage/drives, power supplies, firmware, fabrics, switches, and secure boot state.
- GPU attestation using backend-issued nonces and Redfish evidence collection.
- Per-BMC concurrency and rate limiting shared by inventory and attestation.
- [NICo hardware health](https://github.com/NVIDIA/infra-controller/tree/main/crates/health) from the `infra-controller` health crate for metrics and BMC log collection.
- An authenticated OpenTelemetry gateway for telemetry export.
- The `fleet-intelligence-oob-collector` Helm chart for Kubernetes deployment from NGC.
- DEB/RPM host packages that run the collector, NICo health, and gateway with systemd.

## How it works

The Helm chart deploys three components by default; the Linux package bundles the same components:

```text
OOB collector ──────────────► inventory and attestation APIs
      │
      └─ shared BMC config ─► NICo hardware health
                                      │
                               metrics and logs
                                      ▼
                               OTLP gateway ─► telemetry API
```

The OOB collector enrolls with Fleet Intelligence and uploads inventory from configured BMCs in batches. It preserves successfully collected data when an individual Redfish domain fails. GPU attestation uses backend-issued nonces and configured BMC MACs. Attestation needs the node's inventory to have been uploaded at least once. NICo reads the shared target configuration and BMC credentials to export metrics and logs through the gateway.

## Getting started

For a first Kubernetes installation, start with one BMC and use the bundled NICo health service and telemetry gateway. If NICo already monitors that BMC, use the [manual Helm steps for an existing NICo deployment](docs/installation.md#keep-an-existing-nico-deployment).

Run the interactive installer from a terminal with Bash 3.2 or later, Helm 3 or 4, and `kubectl`:

```bash
curl --fail --silent --show-error \
  https://raw.githubusercontent.com/dsx-ai-factory/fleet-intelligence-oob-collector/main/install.sh | bash
```

See [interactive installation](docs/installation.md#interactive-installation) for installer options and prerequisites.

## Documentation

- For Kubernetes and Linux installation, target discovery, credentials, and troubleshooting, see the [OOB Collector documentation](https://docs.nvidia.com/fleet-intel/oob-collector). Choose the version that matches your Helm chart or Linux package release.
- For service setup and the dashboard, see the [Fleet Intelligence service documentation](https://docs.nvidia.com/fleet-intel).

## Contributing

See [CONTRIBUTING.md](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/CONTRIBUTING.md) for development setup and guidelines.

See [RELEASE.md](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/RELEASE.md) for release artifacts.

## Security

Do not report vulnerabilities in public issues. Follow the [security policy](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/SECURITY.md) for private reporting instructions.

## Notice and disclaimer

NOTICE AND DISCLAIMER: This software automatically retrieves, accesses or interacts with external materials.  Those retrieved materials are not distributed with this software and are governed solely by separate terms, conditions and licenses.  You are solely responsible for finding, reviewing and complying with all applicable terms, conditions, and licenses, and for verifying the security, integrity and suitability of any retrieved materials for your specific use case. This software is provided "AS IS", without warranty of any kind. The author makes no representations or warranties regarding any retrieved materials, and assumes no liability for any losses, damages, liabilities or legal consequences from your use or inability to use this software or any retrieved materials. Use this software and the retrieved materials at your own risk.

The native package targets in the [Makefile](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/Makefile) retrieve the NICo hardware health source from [infra-controller](https://github.com/dsx-ai-factory/infra-controller) and the OpenTelemetry gateway build definition from [fleet-intelligence-agent](https://github.com/dsx-ai-factory/fleet-intelligence-agent), and run the [OpenTelemetry Collector builder](https://github.com/open-telemetry/opentelemetry-collector/tree/main/cmd/builder). Each is governed by its own license. The components built from those sources are bundled with their license files in the NICo hardware health image (under `/licenses`) and in the native packages (the combined `NOTICE` and project `copyright` file). See the [packaging guide](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/deployments/packages/README.md).

## License

This project is licensed under the Apache License 2.0. See the [LICENSE](https://github.com/dsx-ai-factory/fleet-intelligence-oob-collector/blob/main/LICENSE) file for details.
