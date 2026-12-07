# Tests

Unit tests live next to the code they test, under `src/` and `crates/*/src/`. This directory holds workspace-level integration tests: tests that go through the public crate API, run the CLI, or walk fixture-backed Redfish trees.

All tests use local HTTP or HTTPS fixtures. They never contact real BMCs or Fleet Intelligence backends.

Run the package you changed first, then the whole workspace:

```bash
cargo test -p bmc-inventory
cargo test --workspace
```

Where to look:

| Area | Tests |
| --- | --- |
| Runtime cycle, shutdown, upload batching, re-enrollment | `tests/shutdown.rs`, which runs the collector as a child process against localhost fixtures |
| Attestation uploads and response matching | `crates/bmc-attestation/src/sink/backend_tests.rs` |
| BMC credential reload and retry | Attestation source unit tests in `crates/bmc-attestation/src/source/` |
| Backend URL validation, endpoint paths, enrollment, HTTP errors | `crates/backend-client/src/lib.rs` |
| Direct Redfish TLS trust, hostname checks, and redirect restrictions | `tests/test_redfish_tls.py`, which runs the built CLI against temporary HTTPS fixtures |

Run the direct Redfish TLS tests after `cargo build --locked --bin bmc-collector` with `python3 -m unittest discover -s tests -p 'test_redfish_tls.py' -v`. They require Python 3 and OpenSSL. CI runs them on Linux, where subprocess-local `SSL_CERT_FILE` and `SSL_CERT_DIR` settings select temporary native trust roots without modifying the host trust store. On other platforms, the native-root acceptance and hostname tests are skipped; untrusted-certificate, explicit-insecure, and redirect checks still run. Set `BMC_COLLECTOR_BIN` to test a binary in another build directory.

Run `make debian-test` for a real three-component Debian package installation, non-root daemon startup, authenticated telemetry export to loopback fixtures, upgrade/reinstall behavior, removal, and purge. These checks use shell scripts in Docker.

Run `make rpm-test` for the same daemon runtime and authenticated telemetry checks with real RPM installation, upgrade/reinstall, and removal transactions, including retention of operator configuration and credentials in a Rocky Linux 9 container. These tests execute the packaged RPM scriptlets and stub only the systemd manager.

## Script responsibilities

| Area | Entry points and scope |
| --- | --- |
| Package builds | `Makefile` builds and inspects packages; `deployments/packages/Dockerfile` provides the Linux toolchains. |
| Signing | `scripts/package-signing.sh` shares the signing request implementation across packages, checksum manifests, and complete releases. |
| Verification | `scripts/verify-package-release.sh` checks the complete signed inventory; `scripts/verify-linux-package-signature.sh` verifies an individual DEB/RPM and is included in release assets. |
| GitHub releases | `scripts/package-release.cjs` reserves a draft and uploads immutable verified assets. |
| Installed services | `deployments/packages/run-service` loads collector/gateway tokens; `run-nico` renders private NICo configuration. Distro-specific hooks remain separate for package-manager lifecycle semantics. |
| Package tests | `hooks.sh` and `build.sh` use isolated mocks; `smoke.sh` and `rpm.sh` execute actual package transactions; shared `startup.sh` and `runtime.sh` cover the installed daemons. `lifecycle.sh` checks active-service restart and failure handling during Debian package transactions; `linking.sh` validates the musl toolchain. |
| Release tests | The host-package workflow runs helper tests once, then installs/tests actual packages on each architecture. `make release-test` runs signing/tamper tests with ephemeral keys and a fake signing service, plus GitHub API fixture tests. It uses no production credentials or signing requests. |
| Docs | `docs-fetch-versions.py` stages versioned docs; `check-docs-links.py` validates source/staged links. Their Python tests cover distinct behaviors. |
| Deployment configuration | `test_deployment_config.py` covers Helm rendering, NICo controls, and Linux launchers under `sh` and `bash`. It compares packaged defaults and overrides with Helm and checks validation, service key file handling, and component log levels. |
| Static notices | `check-notice.py` checks collector Cargo.lock crate/version coverage, component sections and source revisions, and shared references. Its optional `--crate-sources` audit checks root and nested license/attribution files against each dependency's expanded notice. `test_notice.py` covers missing terms and malformed references, source discovery, declared license files, source identity, and audit failures using local crate fixtures. Installed package tests compare the complete NOTICE with the source file validated by CI. |
