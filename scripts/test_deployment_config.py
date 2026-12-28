# Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Verify Helm configuration and Linux service settings, including shared defaults."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest


ROOT = Path(__file__).resolve().parents[1]
CHART = ROOT / "deployments/helm/fleet-intelligence-oob-collector"
PACKAGE = ROOT / "deployments/packages"
DEFAULT_NICO_SETTINGS = {
    "bmc_request_concurrency": 2,
    "sensor_fetch_interval_seconds": 60,
    "discovery_refresh_interval_seconds": 3600,
    "include_sensor_thresholds": False,
    "logs_mode": "auto",
    "logs_auto_retry_sse_after_downgrade": True,
    "reachability_enabled": True,
    "reachability_interval_seconds": 60,
}


def render(settings, template="configmap.yaml", workload=None, *, use_ci_values=True, helm_args=()):
    """Render one chart template with explicit NICo setting overrides."""
    command = [
        "helm", "template", "test", str(CHART),
        "--show-only", f"templates/{template}", *helm_args,
    ]
    if use_ci_values:
        command.extend(["--values", str(CHART / "ci/test-values.yaml")])
    else:
        targets = [{"bmc": {"ip": "192.0.2.10", "mac": "02:00:00:00:00:01"}}]
        command.extend(["--set-json", f"inventory.targets={json.dumps(targets)}"])
    for key, value in settings.items():
        command.extend(["--set-json", f"nicoHardwareHealth.config.{key}={json.dumps(value)}"])
    for key, value in (workload or {}).items():
        command.extend(["--set-json", f"nicoHardwareHealth.{key}={json.dumps(value)}"])
    return subprocess.run(command, capture_output=True, text=True, check=False)


class StaticTargetHelmTests(unittest.TestCase):
    def test_requires_nested_bmc_and_unique_mac(self):
        bmc = {"ip": "192.0.2.1", "mac": "00:11:22:33:44:55"}
        for targets in [
            [{"address": bmc["ip"], "mac": bmc["mac"]}],
            [{"bmc": bmc, "port": 443}],
            [{"bmc": {"ip": bmc["ip"]}}],
            [{"bmc": {**bmc, "password": "unused"}}],
            [{"bmc": bmc}, {"bmc": {"ip": "192.0.2.2", "mac": "001122334455"}}],
        ]:
            with self.subTest(targets=targets):
                result = render({}, helm_args=("--set-json", f"inventory.targets={json.dumps(targets)}"))
                self.assertNotEqual(result.returncode, 0, result.stdout)


class NicoDiscoveryHelmTests(unittest.TestCase):
    def render(self, **overrides):
        settings = {
            "targetSource.type": "nico",
            "targetSource.apiUrl": "https://nico.example.com/v2",
            "targetSource.org": "example-org",
            "targetSource.oauth2.credentialsSecretName": "nico-oauth2-credentials",
            "targetSource.oauth2.tokenUrl": "https://idp.example.com/token",
            "targetSource.bmcProxy.url": "https://proxy.example.com:1079",
            "targetSource.bmcProxy.tlsSecretName": "nico-bmc-proxy-client",
            "nicoHardwareHealth.enabled": False,
            "otelGateway.enabled": False,
        } | overrides
        command = ["helm", "template", "test", str(CHART)]
        for key, value in settings.items():
            command.extend(["--set-json", f"{key}={json.dumps(value)}"])
        return subprocess.run(command, capture_output=True, text=True)

    def test_discovery_mounts_oauth2_credentials_and_generates_collector_config(self):
        result = self.render()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.count("kind: Deployment"), 1)
        self.assertIn('secretName: "nico-oauth2-credentials"', result.stdout)
        self.assertRegex(result.stdout, r'key: client_id\s+path: client_id')
        self.assertRegex(result.stdout, r'key: client_secret\s+path: client_secret')
        self.assertIn("mountPath: /run/secrets/nico-oauth2", result.stdout)
        self.assertNotIn("subPath:", result.stdout)
        contents = result.stdout.split("  collector.toml: |\n", 1)[1].split("\n---", 1)[0]
        config = tomllib.loads(textwrap.dedent(contents))
        self.assertNotIn("targets", config)
        self.assertEqual(config["target_source"], {
            "type": "nico", "api_url": "https://nico.example.com/v2", "org": "example-org",
            "timeout_seconds": 30,
            "oauth2": {
                "token_url": "https://idp.example.com/token",
                "client_id_file": "/run/secrets/nico-oauth2/client_id",
                "client_secret_file": "/run/secrets/nico-oauth2/client_secret",
                "scopes": [],
            },
            "bmc_proxy": {
                "url": "https://proxy.example.com:1079",
                "ca_cert_file": "/run/secrets/nico-bmc-proxy/ca.crt",
                "client_cert_file": "/run/secrets/nico-bmc-proxy/tls.crt",
                "client_key_file": "/run/secrets/nico-bmc-proxy/tls.key",
            },
        })
        self.assertNotIn("credentials", config)
        self.assertNotIn("nico_health", config)
        self.assertNotIn("bmc_proxy", config)
        self.assertNotIn("name: bmc-credentials", result.stdout)
        self.assertIn('secretName: "nico-bmc-proxy-client"', result.stdout)
        self.assertIn("mountPath: /run/secrets/nico-bmc-proxy", result.stdout)

    def test_optional_nico_site_is_rendered_for_scoped_discovery(self):
        result = self.render(**{"targetSource.siteId": "site-a"})
        self.assertEqual(result.returncode, 0, result.stderr)
        contents = result.stdout.split("  collector.toml: |\n", 1)[1].split("\n---", 1)[0]
        config = tomllib.loads(textwrap.dedent(contents))
        self.assertEqual(config["target_source"]["site_id"], "site-a")

    def test_configured_oauth2_scopes_are_rendered(self):
        result = self.render(**{"targetSource.oauth2.scopes": ["inventory.read", "site.read"]})
        self.assertEqual(result.returncode, 0, result.stderr)
        contents = result.stdout.split("  collector.toml: |\n", 1)[1].split("\n---", 1)[0]
        config = tomllib.loads(textwrap.dedent(contents))
        self.assertEqual(config["target_source"]["oauth2"]["scopes"], ["inventory.read", "site.read"])

    def test_null_oauth2_scopes_render_as_an_empty_toml_array(self):
        result = self.render(**{"targetSource.oauth2.scopes": None})
        self.assertEqual(result.returncode, 0, result.stderr)
        contents = result.stdout.split("  collector.toml: |\n", 1)[1].split("\n---", 1)[0]
        config = tomllib.loads(textwrap.dedent(contents))
        self.assertEqual(config["target_source"]["oauth2"]["scopes"], [])

    def test_missing_timeout_renders_the_default(self):
        # An omitted discovery budget uses its default.
        result = self.render(**{"targetSource.timeoutSeconds": None})
        self.assertEqual(result.returncode, 0, result.stderr)
        contents = result.stdout.split("  collector.toml: |\n", 1)[1].split("\n---", 1)[0]
        config = tomllib.loads(textwrap.dedent(contents))
        self.assertEqual(config["target_source"]["timeout_seconds"], 30)

    def test_unicode_blank_placement_is_omitted_not_rendered_empty(self):
        # The schema pattern treats only ASCII as blank, while Helm's trim also
        # removes Unicode spaces; the collector rejects an empty placement.
        for key in ("inventory.computeZone", "inventory.nodeGroup"):
            for value in ("\u00a0", "\u2003"):
                with self.subTest(key=key, value=repr(value)):
                    result = self.render(**{key: value})
                    self.assertEqual(result.returncode, 0, result.stderr)
                    contents = result.stdout.split("  collector.toml: |\n", 1)[1].split("\n---", 1)[0]
                    config = tomllib.loads(textwrap.dedent(contents))
                    self.assertNotIn("compute_zone", config)
                    self.assertNotIn("node_group", config)

    def test_discovery_rejects_missing_access_and_ambiguous_deployments(self):
        cases = [{f"targetSource.{key}": ""} for key in ("apiUrl", "org", "oauth2.tokenUrl", "oauth2.credentialsSecretName", "bmcProxy.url", "bmcProxy.tlsSecretName")]
        cases.extend([
            {"endpointSource.type": "nico"},
            {"targetSource.credentialsProfile": "bmc"},
            {"targetSource.unexpectedSetting": "unused"},
            {"targetSource.oauth2.unexpectedSetting": "unused"},
            {"targetSource.bmcProxy.unexpectedSetting": "unused"},
            {"targetSource.bmcProxy.url": "http://proxy.example.com"},
            {"targetSource.bmcProxy.tlsSecretName": "   "},
            {"targetSource.siteId": "   "},
            {"inventory.targets": [{"bmc": {"ip": "192.0.2.1", "mac": "00:11:22:33:44:55"}}]},
            {"inventory.computeZone": "zone-a"},
            {"inventory.nodeGroup": "group-a"},
            {"nicoHardwareHealth.enabled": True},
            {"otelGateway.enabled": True},
            {"bmcCollector.enabled": False},
        ])
        for settings in cases:
            with self.subTest(settings=settings):
                self.assertNotEqual(self.render(**settings).returncode, 0)


class NicoHelmTests(unittest.TestCase):
    def test_static_source_allows_missing_optional_source_settings(self):
        # Missing optional source settings do not change static rendering.
        # Helm removes null keys during value coalescing.
        expected = (CHART / "ci/expected-configmap.yaml").read_text()
        for missing in ["targetSource", "targetSource.type", "targetSource.oauth2", "targetSource.bmcProxy"]:
            with self.subTest(missing=missing):
                result = subprocess.run([
                    "helm", "template", "test", str(CHART),
                    "--values", str(CHART / "ci/test-values.yaml"),
                    "--set-json", f"{missing}=null",
                    "--show-only", "templates/configmap.yaml",
                ], capture_output=True, text=True, check=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                # Helm 4 retains trailing document newlines that Helm 3 removes.
                self.assertEqual(result.stdout.rstrip("\n"), expected.rstrip("\n"))

    def test_bundled_gateway_uses_absolute_service_name_with_default_domain(self):
        gateway = render({}, "otel-gateway-service.yaml")
        self.assertEqual(gateway.returncode, 0, gateway.stderr)
        service_name = "test-fleet-intelligence-oob-collector-otel-gateway"
        self.assertIn(f"metadata:\n  name: {service_name}\n", gateway.stdout)

        nico = render({}, "nico-hardware-health-deployment.yaml", helm_args=("--namespace", "default"))
        self.assertEqual(nico.returncode, 0, nico.stderr)
        endpoint = f"http://{service_name}.default.svc.cluster.local.:4317"
        self.assertRegex(nico.stdout, rf'- --otlp-endpoint\s+- "{re.escape(endpoint)}"')

    def test_bundled_gateway_uses_custom_domain_and_namespace(self):
        endpoint = "http://test-fleet-intelligence-oob-collector-otel-gateway.qa.svc.kube.example.:4317"
        for domain in ("kube.example", "kube.example."):
            with self.subTest(domain=domain):
                nico = render({}, "nico-hardware-health-deployment.yaml", helm_args=(
                    "--namespace", "qa", "--set-string", f"clusterDomain={domain}",
                ))
                self.assertEqual(nico.returncode, 0, nico.stderr)
                self.assertRegex(nico.stdout, rf'- --otlp-endpoint\s+- "{re.escape(endpoint)}"')

    def test_external_gateway_preserves_explicit_endpoint(self):
        endpoint = "http://collector.observability.svc.cluster.local.:4317"
        nico = render({}, "nico-hardware-health-deployment.yaml", helm_args=(
            "--set", "otelGateway.enabled=false", "--set-string", f"telemetry.endpoint={endpoint}",
            "--set-string", "clusterDomain=kube.example",
        ))
        self.assertEqual(nico.returncode, 0, nico.stderr)
        self.assertRegex(nico.stdout, rf'- --otlp-endpoint\s+- "{re.escape(endpoint)}"')

    def test_invalid_cluster_domains_are_rejected(self):
        for domain in ("kube..example", "kube.example..", "kube.example/path"):
            with self.subTest(domain=domain):
                result = render({}, helm_args=("--set-string", f"clusterDomain={domain}"))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("clusterDomain", result.stderr)

    def test_bundle_defaults_without_collection_overrides(self):
        result = render({}, use_ci_values=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        config = tomllib.loads(textwrap.dedent(result.stdout.split("  collector.toml: |\n", 1)[1]))
        self.assertEqual(config["nico_health"], DEFAULT_NICO_SETTINGS)
        result = render({}, "bmc-collector-deployment.yaml", use_ci_values=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(result.stdout, r'- --bmc-max-in-flight\s+- "2"')
        self.assertIn("- --insecure-tls", result.stdout)
        self.assertRegex(result.stdout, r'- name: FLEETINT_NICO_LOG_LEVEL\s+value: "warn"')
        result = render({}, "nico-hardware-health-deployment.yaml", use_ci_values=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertRegex(result.stdout, r'- name: RUST_LOG\s+value: "warn"')

    def test_collector_bmc_certificate_verification_override(self):
        result = subprocess.run([
            "helm", "template", "test", str(CHART),
            "--values", str(CHART / "ci/test-values.yaml"),
            "--show-only", "templates/bmc-collector-deployment.yaml",
            "--set", "bmcCollector.redfish.insecureTls=false",
        ], capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("--insecure-tls", result.stdout)

    def test_sensor_range_export_override(self):
        """Allow opting into ranges and leaving the decision to the renderer."""
        for value in (True, False, None):
            with self.subTest(value=value):
                result = render({"includeSensorThresholds": value}, use_ci_values=False)
                self.assertEqual(result.returncode, 0, result.stderr)
                config = tomllib.loads(textwrap.dedent(result.stdout.split("  collector.toml: |\n", 1)[1]))
                self.assertEqual(config["nico_health"].get("include_sensor_thresholds"), value)

    def test_optional_settings_render_as_top_level_toml(self):
        """Preserve independent overrides, defaults, and shared target configuration."""
        for interval, concurrency in [(None, None), (120, None), (None, 2), (300, 1), (4294967295, 4294967295)]:
            with self.subTest(interval=interval, concurrency=concurrency):
                result = render({
                    "sensorFetchIntervalSeconds": interval,
                    "bmcRequestConcurrency": concurrency,
                })
                self.assertEqual(result.returncode, 0, result.stderr)
                contents = textwrap.dedent(result.stdout.split("  collector.toml: |\n", 1)[1])
                config = tomllib.loads(contents)
                expected = {
                    key: value for key, value in DEFAULT_NICO_SETTINGS.items()
                    if key not in ("sensor_fetch_interval_seconds", "bmc_request_concurrency")
                }
                if interval is not None:
                    expected["sensor_fetch_interval_seconds"] = interval
                if concurrency is not None:
                    expected["bmc_request_concurrency"] = concurrency
                self.assertEqual(config.get("nico_health", {}), expected)
                self.assertEqual(len(config["targets"]), 3)
                self.assertEqual(config["targets"][0]["bmc"]["credentials_profile"], "bmc")
                self.assertEqual(config["credentials"]["file"], "/run/secrets/bmc/credentials.json")

    def test_all_flat_controls_preserve_names_values_and_placement(self):
        """Pass every typed setting through Helm, including false, zero, and []."""
        source = tomllib.loads((ROOT / "crates/bmc-inventory/tests/fixtures/nico-health-settings.toml").read_text())

        settings = {
            re.sub(r"_([a-z])", lambda match: match[1].upper(), key): value
            for key, value in source.items()
        }
        result = render(settings)
        self.assertEqual(result.returncode, 0, result.stderr)
        config = tomllib.loads(textwrap.dedent(result.stdout.split("  collector.toml: |\n", 1)[1]))
        self.assertEqual(config["nico_health"], source)
        self.assertEqual(len(config["targets"]), 3)
        self.assertEqual(config["credentials"]["file"], "/run/secrets/bmc/credentials.json")

    def test_log_mode_and_recovery_overrides(self):
        """Preserve explicit modes and false recovery; null delegates to native defaults."""
        for mode, recovery in [("sse", False), ("periodic", True), ("auto", False), (None, None)]:
            with self.subTest(mode=mode, recovery=recovery):
                result = render({
                    "logsMode": mode,
                    "logsAutoRetrySseAfterDowngrade": recovery,
                })
                self.assertEqual(result.returncode, 0, result.stderr)
                config = tomllib.loads(textwrap.dedent(result.stdout.split("  collector.toml: |\n", 1)[1]))
                settings = config["nico_health"]
                if mode is None:
                    self.assertNotIn("logs_mode", settings)
                    self.assertNotIn("logs_auto_retry_sse_after_downgrade", settings)
                else:
                    self.assertEqual(settings["logs_mode"], mode)
                    self.assertEqual(settings["logs_auto_retry_sse_after_downgrade"], recovery)

    def test_flat_validation_and_rollout(self):
        """Reject invalid flat settings and roll NICo after a flat control edit."""
        for key, value in [
            ("leakDetectorEnabled", "false"),
            ("leakDetectorPollIntervalSeconds", 0),
            ("logsMode", "unsupported"),
            ("logsSseInitialBackoffSeconds", -1),
            ("logsAutoConnectFailureThreshold", 0),
            ("logsExcludeServices", [False]),
            ("reachabilityLogMode", "invalid"),
            ("rateLimitMaxJitterMilliseconds", -1),
            ("discoveryConcurrency", 4294967296),
            ("unknownControl", True),
        ]:
            with self.subTest(key=key, value=value):
                self.assertNotEqual(render({key: value}).returncode, 0)
        for settings in [
            {"logsSseInitialBackoffSeconds": 31},
            {"logsSseInitialBackoffSeconds": 10, "logsSseMaxBackoffSeconds": 9},
        ]:
            result = render(settings)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("logsSseMaxBackoffSeconds must be at least", result.stderr)
        for settings in [
            {"logsSseMaxBackoffSeconds": 1},
            {"logsSseInitialBackoffSeconds": 60, "logsSseMaxBackoffSeconds": 60},
        ]:
            result = render(settings)
            self.assertEqual(result.returncode, 0, result.stderr)
        checksums = []
        for settings in [
            {}, {"leakDetectorEnabled": False}, {"logsSseMaxBackoffSeconds": 60},
            {"logsMode": "sse"}, {"logsAutoRetrySseAfterDowngrade": False},
        ]:
            result = render(settings, "nico-hardware-health-deployment.yaml")
            self.assertEqual(result.returncode, 0, result.stderr)
            checksums.append(re.search(r"checksum/config: ([0-9a-f]{64})", result.stdout)[1])
        self.assertEqual(len(set(checksums)), 5)

    def test_collection_settings_are_separate_from_workload_settings(self):
        """Validate both boundaries and preserve component reporting metadata."""
        self.assertNotEqual(render({"image": {"tag": "test"}}).returncode, 0)
        self.assertNotEqual(render({}, workload={"logsMode": "sse"}).returncode, 0)
        self.assertNotEqual(render({"enabled": False}).returncode, 0)
        result = render({"logsMode": "sse"}, "nico-hardware-health-deployment.yaml",
                        workload={"image.tag": "config-boundary-test", "logLevel": "debug"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("nico-hardware-health:config-boundary-test", result.stdout)
        self.assertIn('value: "debug"', result.stdout)
        result = render({}, "bmc-collector-deployment.yaml")
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in ["FLEETINT_NICO_ENABLED", "FLEETINT_NICO_LOG_LEVEL", "FLEETINT_NICO_TELEMETRY_DESTINATION"]:
            self.assertIn(name, result.stdout)
        result = render({}, workload={"config": None})
        self.assertEqual(result.returncode, 0, result.stderr)
        config = tomllib.loads(textwrap.dedent(result.stdout.split("  collector.toml: |\n", 1)[1]))
        self.assertNotIn("nico_health", config)

    def test_invalid_settings_fail_schema_validation(self):
        """Reject invalid types and values before producing a ConfigMap."""
        for key in ["sensorFetchIntervalSeconds", "bmcRequestConcurrency"]:
            for value in [0, -1, 1.5, "120", True, 4294967296]:
                with self.subTest(key=key, value=value):
                    result = render({key: value})
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn(key, result.stderr)

    def test_collection_settings_change_nico_pod_checksum(self):
        """Restart NICo when collection timing or range export changes."""
        checksums = []
        for settings in [{}, {"sensorFetchIntervalSeconds": 300}, {"bmcRequestConcurrency": 1},
                         {"includeSensorThresholds": True}]:
            result = render(settings, "nico-hardware-health-deployment.yaml")
            self.assertEqual(result.returncode, 0, result.stderr)
            checksum = re.search(r"checksum/config: ([0-9a-f]{64})", result.stdout)
            self.assertIsNotNone(checksum)
            checksums.append(checksum.group(1))
        self.assertEqual(len(set(checksums)), 4)


class HostConfigTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)
        self.mock = self.directory / "daemon"
        self.mock.write_text('''#!/bin/sh
if [ -n "${TEST_PROXY_ENV_FILE-}" ]; then
  printf 'http=%s\\nhttps=%s\\nno=%s\\nall=%s\\nlower=%s\\n' \\
    "${HTTP_PROXY-}" "${HTTPS_PROXY-}" "${NO_PROXY-}" "${ALL_PROXY-unset}" \\
    "${http_proxy-unset},${https_proxy-unset},${all_proxy-unset},${no_proxy-unset}" > "$TEST_PROXY_ENV_FILE"
fi
printf '%s\\n' "$@"
printf 'rust_log=%s\\n' "${RUST_LOG-}"
printf 'gateway_log=%s\\n' "${FLEETINT_OTEL_GATEWAY_LOG_LEVEL-}"
printf 'gateway_config=%s\\n' "${FLEETINT_GATEWAY_LOG_CONFIG-}"
printf 'service_key=%s\\n' "${FLEETINT_SERVICE_KEY-}"
''')
        self.mock.chmod(0o755)
        self.launcher = self.directory / "run-service"
        self.launcher.write_text((PACKAGE / "run-service").read_text()
                                 .replace("/usr/bin/bmc-collector", str(self.mock))
                                 .replace("/usr/lib/fleetint-oob/otel-gateway", str(self.mock)))
        renderer = self.directory / "renderer"
        renderer.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$TEST_RENDER_ARGS"\n')
        renderer.chmod(0o755)
        self.nico = self.directory / "run-nico"
        self.nico.write_text((PACKAGE / "run-nico").read_text()
                             .replace("/usr/bin/bmc-collector", str(renderer))
                             .replace("/usr/lib/fleetint-oob/nico-hardware-health", str(self.mock))
                             .replace("/run/fleetint-nico-health", str(self.directory)))
        self.defaults = dict(line.split("=", 1) for line in (PACKAGE / "config/service.conf").read_text().splitlines()
                             if line and not line.startswith("#") and "=" in line)

    def launch(self, settings=None, *, service="collector", shell="sh", nico=False):
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("FLEETINT_") and key != "RUST_LOG"}
        env.update(settings or {})
        env.setdefault("FLEETINT_SERVICE_KEY", "test-service-key")
        env["TEST_RENDER_ARGS"] = str(self.directory / "render-args")
        command = [shell, str(self.nico if nico else self.launcher)]
        if not nico:
            command.append(service)
        return subprocess.run(command, env=env, capture_output=True, text=True)

    def arguments(self, result):
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()[:-4]

    def helm(self, overrides=None, template="bmc-collector-deployment.yaml"):
        command = ["helm", "template", "test", str(CHART), "--show-only", f"templates/{template}",
                   "--set-json", 'inventory.targets=[{"bmc":{"ip":"192.0.2.10","mac":"02:00:00:00:00:01"}}]']
        for key, value in (overrides or {}).items():
            command.extend(["--set", f"{key}={value}"])
        result = subprocess.run(command, capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def compare_collector(self, settings, overrides=None):
        rendered = self.helm(overrides)
        block = rendered.split("          args:\n", 1)[1].split("          env:\n", 1)[0]
        expected = [arg.strip('"') for arg in re.findall(r'^\s+- (.+)$', block, re.M)]
        expected[expected.index("--config") + 1] = "/etc/fleetint-oob/config.toml"
        for shell in ("sh", "bash"):
            with self.subTest(shell=shell):
                self.assertEqual(self.arguments(self.launch(settings, shell=shell)), expected)

    def test_packaged_defaults_match_helm(self):
        settings = self.defaults | {"FLEETINT_SERVICE_KEY": "test-service-key"}
        self.compare_collector(settings)
        rendered = self.helm()
        for name, expected in (("RUST_LOG", self.defaults["RUST_LOG"]),
                               ("FLEETINT_NICO_LOG_LEVEL", self.defaults["FLEETINT_NICO_LOG_LEVEL"]),
                               ("FLEETINT_OTEL_GATEWAY_LOG_LEVEL", self.defaults["FLEETINT_OTEL_GATEWAY_LOG_LEVEL"])):
            self.assertRegex(rendered, rf'- name: {name}\s+value: "{expected}"')

    def test_host_proxy_settings_are_scoped_and_replace_ambient_variables(self):
        output = self.directory / "proxy-env"
        ambient = {key: "http://wrong.example.com:9999" for key in (
            "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
            "http_proxy", "https_proxy", "all_proxy", "no_proxy")}
        scoped = {
            "FLEETINT_BACKEND_HTTP_PROXY": "http://backend.example.com:3128",
            "FLEETINT_BACKEND_HTTPS_PROXY": "http://backend.example.com:3129",
            "FLEETINT_BACKEND_NO_PROXY": "backend.internal",
            "FLEETINT_BMC_HTTP_PROXY": "http://bmc.example.com:4128",
            "FLEETINT_BMC_HTTPS_PROXY": "http://bmc.example.com:4129",
            "FLEETINT_BMC_NO_PROXY": "localhost,127.0.0.1,10.0.0.0/8",
        }
        for shell in ("sh", "bash"):
            for nico, prefix in ((False, "BACKEND"), (True, "BMC")):
                for enabled in (False, True):
                    with self.subTest(shell=shell, nico=nico, enabled=enabled):
                        settings = ambient | {"TEST_PROXY_ENV_FILE": str(output)}
                        if enabled:
                            settings |= scoped
                        self.arguments(self.launch(settings, shell=shell, service="gateway", nico=nico))
                        actual = dict(line.split("=", 1) for line in output.read_text().splitlines())
                        self.assertEqual(actual["http"], scoped[f"FLEETINT_{prefix}_HTTP_PROXY"] if enabled else "")
                        self.assertEqual(actual["https"], scoped[f"FLEETINT_{prefix}_HTTPS_PROXY"] if enabled else "")
                        self.assertEqual(actual["no"], scoped[f"FLEETINT_{prefix}_NO_PROXY"] if enabled
                                         else "localhost,127.0.0.1" if nico else "")
                        self.assertEqual(actual["all"], "unset")
                        self.assertEqual(actual["lower"], "unset,unset,unset,unset")

    def test_helm_routes_each_proxy_only_to_its_consumers(self):
        settings = {
            "proxy.enabled": "true", "proxy.httpProxy": "http://backend.example.com:3128",
            "proxy.httpsProxy": "http://backend.example.com:3129", "proxy.noProxy": "backend.internal",
            "bmcCollector.proxy.enabled": "true", "bmcCollector.proxy.httpProxy": "http://bmc.example.com:4128",
            "bmcCollector.proxy.httpsProxy": "http://bmc.example.com:4129", "bmcCollector.proxy.noProxy": "bmc.internal",
            "targetSource.proxy.enabled": "true", "targetSource.proxy.httpProxy": "http://source.example.com:5128",
            "targetSource.proxy.httpsProxy": "http://source.example.com:5129", "targetSource.proxy.noProxy": "source.internal",
        }
        def variables(template, overrides=None):
            rendered = self.helm(settings | (overrides or {}), template)
            return dict(re.findall(r'- name: ([A-Za-z_][A-Za-z_0-9]*)\s+value: "([^"\n]*)"', rendered))
        collector = variables("bmc-collector-deployment.yaml")
        gateway = variables("otel-gateway-deployment.yaml")
        nico = variables("nico-hardware-health-deployment.yaml")
        for scope, native in (("BACKEND", gateway), ("BMC", nico)):
            for suffix in ("HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY"):
                self.assertEqual(collector[f"FLEETINT_{scope}_{suffix}"], native[suffix])
        for suffix, expected in (("HTTP_PROXY", "http://source.example.com:5128"),
                                 ("HTTPS_PROXY", "http://source.example.com:5129"),
                                 ("NO_PROXY", "source.internal")):
            self.assertEqual(collector[f"FLEETINT_TARGET_SOURCE_{suffix}"], expected)
        self.assertNotIn("HTTP_PROXY", collector)
        self.assertNotIn("bmc.example.com", str(gateway))
        self.assertNotIn("backend.example.com", str(nico))
        self.assertNotIn("source.example.com", str(gateway))
        self.assertNotIn("source.example.com", str(nico))
        for native in (gateway, nico):
            for key in ("ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"):
                self.assertEqual(native[key], "")
        disabled = variables("otel-gateway-deployment.yaml", {"proxy.enabled": "false"})
        self.assertEqual(disabled["HTTPS_PROXY"], "")
        disabled_collector = variables("bmc-collector-deployment.yaml", {"proxy.enabled": "false"})
        self.assertEqual(disabled_collector["FLEETINT_BACKEND_HTTPS_PROXY"], "")
        self.assertEqual(disabled_collector["FLEETINT_BMC_HTTPS_PROXY"], "http://bmc.example.com:4129")
        disabled_source = variables("bmc-collector-deployment.yaml", {"targetSource.proxy.enabled": "false"})
        self.assertEqual(disabled_source["FLEETINT_TARGET_SOURCE_HTTPS_PROXY"], "")
        self.assertEqual(disabled_source["FLEETINT_BACKEND_HTTPS_PROXY"], "http://backend.example.com:3129")
        fallback = variables("bmc-collector-deployment.yaml", {
            "proxy.httpProxy": "", "proxy.httpsProxy": "", "proxy.allProxy": "socks5://fallback.example.com:1080"})
        self.assertEqual(fallback["FLEETINT_BACKEND_HTTP_PROXY"], "socks5://fallback.example.com:1080")
        self.assertEqual(fallback["FLEETINT_BACKEND_HTTPS_PROXY"], "socks5://fallback.example.com:1080")

    def test_host_proxy_credentials_are_rejected_without_echoing_values(self):
        for shell in ("sh", "bash"):
            for nico, scope in ((False, "BACKEND"), (True, "BMC")):
                for protocol in ("HTTP", "HTTPS"):
                    for userinfo in ("fixture-user:fixture-secret", "fixture-user", ":fixture-secret", "fixture%2Duser:fixture%2Dsecret"):
                        with self.subTest(shell=shell, nico=nico, protocol=protocol, userinfo=userinfo):
                            setting = f"FLEETINT_{scope}_{protocol}_PROXY"
                            result = self.launch({setting: f"http://{userinfo}@proxy.example.com:3128"},
                                                 shell=shell, service="gateway", nico=nico)
                            self.assertEqual(result.returncode, 2)
                            self.assertIn(f"FLEETINT_{scope}", result.stderr)
                            self.assertNotIn("fixture", result.stderr + result.stdout)
                            self.assertNotIn("proxy.example.com", result.stderr + result.stdout)
                # Settings for another route are irrelevant to this process.
                other = "BACKEND" if nico else "BMC"
                self.arguments(self.launch({f"FLEETINT_{other}_HTTPS_PROXY": "http://fixture-user:fixture-secret@proxy.example.com"},
                                           shell=shell, service="gateway", nico=nico))

    def test_native_wildcard_bypass_includes_ip_destinations(self):
        output = self.directory / "wildcard-env"
        for nico, scope, block, template in (
            (False, "BACKEND", "proxy", "otel-gateway-deployment.yaml"),
            (True, "BMC", "bmcCollector.proxy", "nico-hardware-health-deployment.yaml"),
        ):
            for bypass in ("*", "localhost,  *  ,192.0.2.0/24", "*.example.com", "localhost,192.0.2.0/24"):
                wildcard = "*" in [part.strip() for part in bypass.split(",")]
                http, https = "http://proxy.example.com:3128", "http://proxy.example.com:3129"
                for shell in ("sh", "bash"):
                    settings = {f"FLEETINT_{scope}_HTTP_PROXY": http,
                                f"FLEETINT_{scope}_HTTPS_PROXY": https,
                                f"FLEETINT_{scope}_NO_PROXY": bypass,
                                "TEST_PROXY_ENV_FILE": str(output)}
                    self.arguments(self.launch(settings, shell=shell, service="gateway", nico=nico))
                    actual = dict(line.split("=", 1) for line in output.read_text().splitlines())
                    self.assertEqual(actual["http"], "" if wildcard else http)
                    self.assertEqual(actual["https"], "" if wildcard else https)
                    self.assertEqual(actual["no"], bypass)
                settings = {f"{block}.enabled": "true", f"{block}.httpProxy": http,
                            f"{block}.httpsProxy": https, f"{block}.noProxy": bypass.replace(",", r"\,")}
                rendered = self.helm(settings, template)
                actual = dict(re.findall(r'- name: ([A-Za-z_][A-Za-z_0-9]*)\s+value: "([^"\n]*)"', rendered))
                self.assertEqual(actual["HTTP_PROXY"], "" if wildcard else http)
                self.assertEqual(actual["HTTPS_PROXY"], "" if wildcard else https)
                self.assertEqual(actual["NO_PROXY"], bypass)
                collector = self.helm(settings)
                self.assertRegex(collector, rf'- name: FLEETINT_{scope}_HTTPS_PROXY\s+value: "{re.escape(https)}"')
            for shell in ("sh", "bash"):
                result = self.launch({f"FLEETINT_{scope}_HTTPS_PROXY": "http://fixture-user:fixture-secret@proxy.example.com",
                                      f"FLEETINT_{scope}_NO_PROXY": "*"},
                                     shell=shell, service="gateway", nico=nico)
                self.assertEqual(result.returncode, 2)
                self.assertNotIn("fixture", result.stdout + result.stderr)

    def test_all_collector_overrides_match_helm(self):
        self.compare_collector({
            "FLEETINT_INTERVAL_SECONDS": "60", "FLEETINT_TARGET_CONCURRENCY": "7",
            "FLEETINT_BMC_MAX_IN_FLIGHT": "3", "FLEETINT_BMC_REQUESTS_PER_SECOND": "4",
            "FLEETINT_TIMEOUT_SECONDS": "12", "FLEETINT_BMC_INSECURE_TLS": "false",
            "FLEETINT_DISABLE_LATENCY_PROBE": "true",
        }, {
            "bmcCollector.intervalSeconds": "60", "bmcCollector.targetConcurrency": "7",
            "bmcCollector.redfish.maxInFlight": "3", "bmcCollector.redfish.requestsPerSecond": "4",
            "bmcCollector.redfish.timeoutSeconds": "12", "bmcCollector.redfish.insecureTls": "false",
            "bmcCollector.latencyProbe.enabled": "false",
        })

    def test_service_key_secret_is_shared_by_both_workloads(self):
        legacy = {"backend.agentToken.existingSecret": "custom-agent-token",
                  "backend.agentToken.secretKey": "legacy-key"}
        service_key = {"backend.serviceKey.existingSecret": "custom-service-key",
                       "backend.serviceKey.secretKey": "credential"}
        cases = (
            ("1.0.0 defaults", {}, "fleet-intelligence-oob-collector-agent-token", "agent-token"),
            ("1.0.0 name override", {"backend.agentToken.existingSecret": "custom-agent-token"},
             "custom-agent-token", "agent-token"),
            ("1.0.0 key override", {"backend.agentToken.secretKey": "legacy-key"},
             "fleet-intelligence-oob-collector-agent-token", "legacy-key"),
            ("1.0.0 explicit reference", legacy, "custom-agent-token", "legacy-key"),
            ("service key reference", service_key, "custom-service-key", "credential"),
            ("service key takes precedence", legacy | service_key, "custom-service-key", "credential"),
        )
        for case, settings, secret, key in cases:
            for template in ("bmc-collector-deployment.yaml", "otel-gateway-deployment.yaml"):
                with self.subTest(case=case, template=template):
                    rendered = self.helm(settings, template)
                    self.assertRegex(rendered,
                                     r'- name: FLEETINT_SERVICE_KEY\s+valueFrom:\s+secretKeyRef:\s+'
                                     rf'name: "{re.escape(secret)}"\s+key: "{re.escape(key)}"')
        config = self.helm(service_key, "otel-gateway-configmap.yaml")
        self.assertIn("sak_token: ${env:FLEETINT_SERVICE_KEY}", config)

    def test_gateway_export_and_memory(self):
        native = (PACKAGE / "config/gateway.yaml").read_text()
        helm = self.helm(template="otel-gateway-configmap.yaml")
        for config in (native, helm):
            backend = config.split("otlp_http/backend:", 1)[1]
            self.assertIn("force_attempt_http2: false", backend)
            queue = backend.split("sending_queue:", 1)[1].split("service:", 1)[0]
            for setting in ("enabled: true", "num_consumers: 16", "sizer: bytes",
                            "queue_size: 201326592", "block_on_overflow: false"):
                self.assertIn(setting, queue)
        self.assertIn("limit_mib: 768", native)
        self.assertIn("spike_limit_mib: 192", native)
        deployment = self.helm(template="otel-gateway-deployment.yaml")
        self.assertIn("memory: 1Gi", deployment)
        self.assertIn("memory: 256Mi", deployment)

    def test_empty_collector_settings_use_defaults(self):
        self.compare_collector({name: "" for name in (
            "FLEETINT_INTERVAL_SECONDS", "FLEETINT_TARGET_CONCURRENCY",
            "FLEETINT_BMC_MAX_IN_FLIGHT", "FLEETINT_BMC_REQUESTS_PER_SECOND",
            "FLEETINT_TIMEOUT_SECONDS", "FLEETINT_BMC_INSECURE_TLS",
            "FLEETINT_DISABLE_LATENCY_PROBE")})

    def test_zero_interval_is_preserved_and_burst_tracks_rate(self):
        args = self.arguments(self.launch({"FLEETINT_INTERVAL_SECONDS": "0", "FLEETINT_BMC_REQUESTS_PER_SECOND": "17"}))
        self.assertEqual(args[args.index("--interval-seconds") + 1], "0")
        self.assertEqual(args[args.index("--bmc-burst") + 1], "17")

    def test_invalid_settings_stop_before_starting_daemon(self):
        cases = {"FLEETINT_INTERVAL_SECONDS": ("-1", "abc"),
                 "FLEETINT_TARGET_CONCURRENCY": ("0", "-1", "abc"),
                 "FLEETINT_BMC_MAX_IN_FLIGHT": ("0", "-1", "1.2"),
                 "FLEETINT_BMC_REQUESTS_PER_SECOND": ("0", "abc"),
                 "FLEETINT_TIMEOUT_SECONDS": ("0", "-1"),
                 "FLEETINT_BMC_INSECURE_TLS": ("yes", "FALSE"),
                 "FLEETINT_DISABLE_LATENCY_PROBE": ("yes", "FALSE")}
        for shell in ("sh", "bash"):
            for name, values in cases.items():
                for value in values:
                    with self.subTest(shell=shell, setting=name, value=value):
                        result = self.launch({name: value}, shell=shell)
                        self.assertEqual(result.returncode, 2)
                        self.assertEqual(result.stdout, "")
                        self.assertIn(name, result.stderr)

    def test_service_key_file_takes_precedence_for_both_services(self):
        key_file = self.directory / "service-key"
        key_file.write_text("file-key\n")
        settings = {"FLEETINT_SERVICE_KEY_FILE": str(key_file), "FLEETINT_SERVICE_KEY": "environment-key"}
        for service in ("collector", "gateway"):
            with self.subTest(service=service):
                result = self.launch(settings, service=service)
                self.assertNotIn("file-key", " ".join(self.arguments(result)))
                self.assertNotIn("environment-key", result.stdout)
                self.assertIn("service_key=file-key", result.stdout)
        gateway_config = (PACKAGE / "config/gateway.yaml").read_text()
        self.assertIn("sak_token: ${env:FLEETINT_SERVICE_KEY}", gateway_config)

    def test_nico_log_default_and_override_are_independent(self):
        for shell in ("sh", "bash"):
            for settings, expected in (({"RUST_LOG": "info"}, "warn"),
                                       ({"RUST_LOG": "error", "FLEETINT_NICO_LOG_LEVEL": "debug"}, "debug")):
                with self.subTest(shell=shell, settings=settings):
                    result = self.launch(settings, shell=shell, nico=True)
                    self.arguments(result)
                    self.assertIn(f"rust_log={expected}", result.stdout)
            result = self.launch({"FLEETINT_NICO_LOG_LEVEL": "invalid"}, shell=shell, nico=True)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(result.stdout, "")

    def test_gateway_log_default_and_override_reach_configuration(self):
        for shell in ("sh", "bash"):
            for settings, expected in (({}, "warn"), ({"FLEETINT_OTEL_GATEWAY_LOG_LEVEL": "debug"}, "debug")):
                with self.subTest(shell=shell, settings=settings):
                    result = self.launch(settings, shell=shell, service="gateway")
                    args = self.arguments(result)
                    self.assertEqual(args, ["--config=/etc/fleetint-oob/gateway.yaml",
                                            "--config=env:FLEETINT_GATEWAY_LOG_CONFIG"])
                    self.assertIn(f"gateway_log={expected}", result.stdout)
                    self.assertIn("gateway_config=service: {telemetry: {logs: {level: " + expected + "}}}", result.stdout)
            result = self.launch({"FLEETINT_OTEL_GATEWAY_LOG_LEVEL": "trace"}, shell=shell, service="gateway")
            self.assertEqual(result.returncode, 2)
            self.assertEqual(result.stdout, "")

    def test_nico_resource_status_controls_remain_configurable(self):
        self.launch({"FLEETINT_NICO_RESOURCE_STATUS_ENABLED": "false",
                     "FLEETINT_NICO_RESOURCE_STATUS_FIRMWARE_POLL_INTERVAL_SECONDS": "90"}, nico=True)
        args = (self.directory / "render-args").read_text().splitlines()
        self.assertIn("--disable-resource-status-collection", args)
        self.assertEqual(args[args.index("--resource-status-firmware-poll-interval-seconds") + 1], "90")


class DsxPublicationTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        (self.directory / "dist").mkdir()
        self.chart = self.directory / "registry-chart"
        self.copy_log = self.directory / "copies"
        workflow = (ROOT / ".github/workflows/release.yml").read_text()
        step = workflow.split("      - name: Copy released artifacts to DSX\n", 1)[1]
        run = step.split("        run: |\n", 1)[1]
        self.script = textwrap.dedent(re.split(r"^      - ", run, maxsplit=1, flags=re.MULTILINE)[0])
        fixture = "#!" + sys.executable + "\n" + r"""
import hashlib
import os
from pathlib import Path
import shutil
import sys

args, env = sys.argv[1:], os.environ
root = Path(env["RUNNER_TEMP"])
mode = env["FAILURE"]
prefix = "docker://nvcr.io/" + env["DSX_NGC_ORG_TEAM"] + "/"
manifest = b'{"schemaVersion":2,"manifests":[{"platform":{"os":"linux","architecture":"amd64"}},{"platform":{"os":"linux","architecture":"arm64"}}]}'


def value(option):
    return args[args.index(option) + 1]


def auth(option, key):
    assert Path(value(option)).read_text() == key, "wrong registry credentials"


def fail(reason):
    print(reason, file=sys.stderr)
    sys.exit(1)


def registry_error(reference, reason):
    repository, version = reference.removeprefix("docker://").rsplit(":", 1)
    fail(f'level=fatal msg="Error parsing image name \\"{reference}\\": '
         f'reading manifest {version} in {repository}: {reason}"')


if Path(sys.argv[0]).name == "helm":
    print('    image: "nvcr.io/nvidia/fleet-intelligence/otel-gateway:4.5.6"')
elif Path(sys.argv[0]).name == "skopeo":
    if args[0] == "login":
        Path(value("--authfile")).write_text(sys.stdin.read())
    elif args[0] == "inspect":
        reference = args[-1]
        destination = reference.startswith(prefix)
        auth("--authfile", "destination-key" if destination else "source-key")
        stored = root / hashlib.sha256(reference.encode()).hexdigest()
        reasons = {"unauthorized": "unauthorized: authentication required",
                   "network": "network is unavailable: manifest unknown"}
        if destination and mode in reasons:
            registry_error(reference, reasons[mode])
        if destination and mode == "image-conflict":
            sys.stdout.buffer.write(b"different manifest")
        elif not destination or stored.exists():
            sys.stdout.buffer.write(stored.read_bytes() if destination else manifest)
        else:
            registry_error(reference, "manifest unknown")
    elif args[0] == "copy":
        assert "--all" in args and "--preserve-digests" in args
        assert args[-2].endswith("@sha256:" + hashlib.sha256(manifest).hexdigest())
        assert args[-1].startswith(prefix)
        auth("--src-authfile", "source-key")
        auth("--dest-authfile", "destination-key")
        (root / hashlib.sha256(args[-1].encode()).hexdigest()).write_bytes(manifest)
        with (root / "copies").open("a") as log:
            log.write(args[-1] + "\n")
else:
    assert Path(sys.argv[0]).name == "ngc" and env["NGC_CLI_API_KEY"] == "destination-key"
    archive = root / "registry-chart"
    basename = "fleet-intelligence-oob-collector-" + env["VERSION"] + ".tgz"
    target = env["DSX_NGC_ORG_TEAM"] + "/fleet-intelligence-oob-collector"
    assert target + (":" + env["VERSION"] if args[2] in ("push", "pull") else "") in args
    if args[2] == "push":
        if archive.exists() or mode in ("chart-missing", "chart-auth"):
            fail("upload failed")
        archive.write_bytes(b"corrupt" if mode == "chart-corrupt" else Path(basename).read_bytes())
        if mode == "chart-interrupted":
            fail("lost upload response")
    elif args[2] == "pull":
        if mode == "chart-auth" or not archive.exists():
            fail("download failed")
        shutil.copyfile(archive, Path(value("--dest")) / basename)
"""
        for tool in ("ngc", "skopeo", "helm"):
            executable = self.directory / tool
            executable.write_text(fixture)
            executable.chmod(0o755)

    def publish(self, failure="", org_team="example-org/artifacts"):
        (self.directory / "dist/fleet-intelligence-oob-collector-1.2.3.tgz").write_bytes(b"released chart")
        env = dict(os.environ, PATH=str(self.directory) + os.pathsep + os.environ["PATH"],
                   RUNNER_TEMP=str(self.directory), VERSION="1.2.3", FAILURE=failure,
                   DSX_NGC_ORG_TEAM=org_team, DSX_KEY="destination-key", SOURCE_KEY="source-key",
                   IMAGE="nvcr.io/source/published/oob-collector",
                   NICO_IMAGE="nvcr.io/source/published/nico-hardware-health")
        return subprocess.run(["bash", "-e", "-o", "pipefail", "-c", self.script],
                              cwd=self.directory, env=env, capture_output=True, text=True, timeout=10)

    def copies(self):
        return self.copy_log.read_text().splitlines() if self.copy_log.exists() else []

    def test_release_copy_preserves_images_and_accepts_identical_retries(self):
        result = self.publish()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.copies(), ["docker://nvcr.io/example-org/artifacts/" + image for image in (
            "fleet-intelligence-oob-collector:1.2.3",
            "fleet-intelligence-nico-hardware-health:1.2.3",
            "fleet-intelligence-otel-gateway:4.5.6")])
        self.assertEqual(self.publish().returncode, 0)
        self.assertEqual(len(self.copies()), 3)
        self.assertEqual(self.chart.read_bytes(), b"released chart")

    def test_repository_names_are_not_treated_as_error_reasons(self):
        for org_team in ("network/artifacts", "example-org/tls", "orgnetwork/teamtls"):
            with self.subTest(org_team=org_team):
                self.copy_log.unlink(missing_ok=True)
                self.chart.unlink(missing_ok=True)
                result = self.publish(org_team=org_team)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(len(self.copies()), 3)
                self.assertEqual(self.chart.read_bytes(), b"released chart")

    def test_authorization_network_and_image_conflicts_stop_before_writing(self):
        for failure in ("unauthorized", "network", "image-conflict"):
            with self.subTest(failure=failure):
                result = self.publish(failure)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(self.copies(), [])
                self.assertFalse(self.chart.exists())

    def test_lost_chart_upload_response_is_verified_by_download(self):
        result = self.publish("chart-interrupted")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.chart.read_bytes(), b"released chart")

    def test_chart_conflicts_corruption_and_failed_reads_are_rejected(self):
        for failure in ("chart-conflict", "chart-corrupt", "chart-missing", "chart-auth"):
            with self.subTest(failure=failure):
                self.chart.unlink(missing_ok=True)
                if failure in ("chart-conflict", "chart-auth"):
                    self.chart.write_bytes(b"existing chart")
                self.assertNotEqual(self.publish(failure).returncode, 0)
                if failure in ("chart-conflict", "chart-auth"):
                    self.assertEqual(self.chart.read_bytes(), b"existing chart")


if __name__ == "__main__":
    unittest.main()
