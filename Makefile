# Copyright (c) 2025-2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#
# SPDX-License-Identifier: Apache-2.0

.PHONY: test coverage coverage-html build container-build nico-container-build chart-lint chart-template deb rpm package packages-check-deb packages-check-rpm packages-test-hooks packages-test-build package-binaries package-collector package-nico package-gateway package-native-check package-source-check package-static-check

NFPM ?= nfpm
CARGO ?= cargo
RUSTUP ?= rustup
MUSL_CC ?= musl-gcc
STRIP ?= strip
RUST_TARGET = $(if $(filter amd64,$(ARCH)),x86_64-unknown-linux-musl,$(if $(filter arm64,$(ARCH)),aarch64-unknown-linux-musl,unsupported))
# Keep Rust's self-contained musl linker defaults; musl-gcc can add an ELF
# interpreter to static PIE executables on amd64. C dependencies still need musl.
export CC_x86_64_unknown_linux_musl = $(MUSL_CC)
export CC_aarch64_unknown_linux_musl = $(MUSL_CC)
GO ?= go
OCB_VERSION ?= v0.166.0
NICO_REF ?= $(shell sed -n 's/^  NICO_SOURCE_REF: //p' .github/workflows/release.yml)
# FI agent v1.6.1, matching the default otelGateway image in the Helm chart.
AGENT_REF ?= 7094483a72cb78b598657aa50d7ae3d8a437c1dc
PACKAGE_SOURCEDIR ?= dist/package-sources
NICO_SOURCE ?= $(PACKAGE_SOURCEDIR)/infra-controller-$(NICO_REF)
AGENT_SOURCE ?= $(PACKAGE_SOURCEDIR)/fleet-intelligence-agent-$(AGENT_REF)
PACKAGE_BUILDDIR ?= dist/package-build
VERSION ?= 0.1.0~prototype1
ARCH ?= $(shell uname -m | sed -e 's/x86_64/amd64/' -e 's/aarch64/arm64/')
INPUTDIR ?= dist/package-input
OUTPUTDIR ?= dist/packages
export OOB_PACKAGE_VERSION = $(VERSION)
export OOB_PACKAGE_ARCH = $(ARCH)
export OOB_PACKAGE_INPUT = $(abspath $(INPUTDIR))

package: deb rpm

deb rpm: package-source-check package-binaries
	mkdir -p "$(OUTPUTDIR)"
	$(NFPM) package --config deployments/packages/nfpm/fleetint-oob.yaml \
		--packager $@ --target "$(OUTPUTDIR)/"

# Native builds; each toolchain reuses its normal incremental build cache.
package-binaries: package-collector package-nico package-gateway
	$(MAKE) package-static-check

package-static-check:
	@set -e; for binary in bmc-collector nico-hardware-health otel-gateway; do \
		headers=$$(readelf -l "$(INPUTDIR)/$$binary"); \
		dynamic=$$(readelf -d "$(INPUTDIR)/$$binary"); \
		if printf '%s\n%s\n' "$$headers" "$$dynamic" | grep -Eq 'INTERP|\(NEEDED\)'; then \
			echo "$$binary is dynamically linked; refusing to package it" >&2; exit 1; \
		fi; \
	done

package-source-check:
	@test -n "$(NICO_REF)" -a -n "$(AGENT_REF)" || { echo 'Pinned NICo and agent revisions are required' >&2; exit 1; }
	@notice_ref=$$(sed -n '/^NICo hardware health (carbide-health)$$/,/^Targets:/s/^Revision: //p' NOTICE); \
		test "$(NICO_REF)" = "$$notice_ref" || { echo 'Effective NICO_REF does not match the revision covered by NOTICE' >&2; exit 1; }
	@notice_ref=$$(sed -n '/^Fleet Intelligence OpenTelemetry gateway$$/,/^Manifest:/s/^Revision: //p' NOTICE); \
		test "$(AGENT_REF)" = "$$notice_ref" || { echo 'Effective AGENT_REF does not match the revision covered by NOTICE' >&2; exit 1; }

package-native-check: package-source-check
	@test "$$(uname -s)" = Linux || { echo 'Host packages must be built on Linux' >&2; exit 1; }
	@test "$(ARCH)" = "$$(uname -m | sed -e 's/x86_64/amd64/' -e 's/aarch64/arm64/')" || { echo 'Build natively for ARCH=$(ARCH); cross-compilation is not configured' >&2; exit 1; }

package-collector: package-native-check
	$(RUSTUP) target add "$(RUST_TARGET)"
	mkdir -p "$(INPUTDIR)"
	FLEETINT_BUILD_VERSION="$(VERSION)" $(CARGO) build --release --locked --target "$(RUST_TARGET)" --bin bmc-collector
	install -m 0755 "target/$(RUST_TARGET)/release/bmc-collector" "$(INPUTDIR)/bmc-collector"
	$(STRIP) "$(INPUTDIR)/bmc-collector"

$(NICO_SOURCE)/Cargo.toml:
	mkdir -p "$(dir $(NICO_SOURCE))"
	test -d "$(NICO_SOURCE)/.git" || git clone --no-checkout --depth 1 https://github.com/dsx-ai-factory/infra-controller.git "$(NICO_SOURCE)"
	git -C "$(NICO_SOURCE)" fetch --depth 1 origin "$(NICO_REF)"
	git -C "$(NICO_SOURCE)" checkout --detach FETCH_HEAD

package-nico: package-native-check $(NICO_SOURCE)/Cargo.toml
	@actual=$$(git -C "$(NICO_SOURCE)" rev-parse HEAD) && expected=$$(git -C "$(NICO_SOURCE)" rev-parse "$(NICO_REF)^{commit}") && test "$$actual" = "$$expected" || { echo 'NICo checkout does not match NICO_REF' >&2; exit 1; }
	@command -v protoc >/dev/null || { echo 'NICo requires protobuf-compiler and libprotobuf-dev (sudo apt-get install protobuf-compiler libprotobuf-dev)' >&2; exit 1; }
	mkdir -p "$(INPUTDIR)" "$(PACKAGE_BUILDDIR)/nico"
	cd "$(NICO_SOURCE)" && $(RUSTUP) target add "$(RUST_TARGET)"
	cd "$(NICO_SOURCE)" && VERSION="$(VERSION)" CI_COMMIT_SHORT_SHA="$$(git rev-parse HEAD)" \
		CARBIDE_VERSION_AVOID_REBUILD=1 FORGE_VERSION_AVOID_REBUILD=1 \
		CARGO_TARGET_DIR="$(abspath $(PACKAGE_BUILDDIR))/nico" \
		$(CARGO) build --release --locked --target "$(RUST_TARGET)" -p carbide-health --bin forge-hw-health
	install -m 0755 "$(PACKAGE_BUILDDIR)/nico/$(RUST_TARGET)/release/forge-hw-health" "$(INPUTDIR)/nico-hardware-health"
	$(STRIP) "$(INPUTDIR)/nico-hardware-health"

$(AGENT_SOURCE)/otelcol/otelcol-builder.yaml:
	mkdir -p "$(dir $(AGENT_SOURCE))"
	test -d "$(AGENT_SOURCE)/.git" || git clone --no-checkout --depth 1 https://github.com/dsx-ai-factory/fleet-intelligence-agent.git "$(AGENT_SOURCE)"
	git -C "$(AGENT_SOURCE)" fetch --depth 1 origin "$(AGENT_REF)"
	git -C "$(AGENT_SOURCE)" checkout --detach FETCH_HEAD

package-gateway: package-native-check $(AGENT_SOURCE)/otelcol/otelcol-builder.yaml
	@actual=$$(git -C "$(AGENT_SOURCE)" rev-parse HEAD) && expected=$$(git -C "$(AGENT_SOURCE)" rev-parse "$(AGENT_REF)^{commit}") && test "$$actual" = "$$expected" || { echo 'Agent checkout does not match AGENT_REF' >&2; exit 1; }
	mkdir -p "$(INPUTDIR)" "$(PACKAGE_BUILDDIR)/gateway"
	cd "$(AGENT_SOURCE)/otelcol" && CGO_ENABLED=0 GOOS=linux GOARCH="$(ARCH)" \
		$(GO) run go.opentelemetry.io/collector/cmd/builder@$(OCB_VERSION) \
		--config=otelcol-builder.yaml --output-path="$(abspath $(PACKAGE_BUILDDIR))/gateway"
	install -m 0755 "$(PACKAGE_BUILDDIR)/gateway/fleetint-otelcol" "$(INPUTDIR)/otel-gateway"
	$(STRIP) "$(INPUTDIR)/otel-gateway"

.PHONY: packages-test-linking
packages-test-linking: package-native-check
	$(RUSTUP) target add "$(RUST_TARGET)"
	sh deployments/packages/tests/linking.sh "$(RUST_TARGET)" "$(CARGO)"

packages-test-build:
	sh deployments/packages/tests/build.sh

packages-test-hooks:
	sh deployments/packages/tests/hooks.sh

# Native package inspection; never installs packages or starts services.
packages-check-deb:
	@set -- "$(OUTPUTDIR)"/fleetint-oob_*.deb; test -f "$$1" || { echo 'No DEB packages found in $(OUTPUTDIR)' >&2; exit 1; }
	@set -e; for package in "$(OUTPUTDIR)"/fleetint-oob_*.deb; do \
		test -f "$$package" || continue; \
		dpkg-deb --info "$$package" >/dev/null; \
		name=$$(dpkg-deb --field "$$package" Package); \
		test "$$name" = fleetint-oob; \
		for config in /etc/fleetint-oob/config.toml /etc/fleetint-oob/service.conf /etc/fleetint-oob/gateway.yaml; do \
			dpkg-deb --ctrl-tarfile "$$package" | tar --wildcards -xOf - '*conffiles' | grep -Fx "$$config"; \
		done; \
		if dpkg-deb --fsys-tarfile "$$package" | tar -tf - | grep -E '(^|/)([^/]*-token|[^/]*service-key|username|password)$$'; then \
			echo 'Credential file found in package' >&2; exit 1; \
		fi; \
	done
	@set -e; for script in deployments/packages/scripts/* deployments/packages/scripts/*/*; do \
		test -f "$$script" || continue; sh -n "$$script"; \
	done

packages-check-rpm:
	@set -- "$(OUTPUTDIR)"/fleetint-oob-*.rpm; test -f "$$1" || { echo 'No RPM packages found in $(OUTPUTDIR)' >&2; exit 1; }
	@set -e; for package in "$(OUTPUTDIR)"/fleetint-oob-*.rpm; do \
		test -f "$$package" || continue; \
		rpm --checksig --nosignature "$$package"; \
		if rpm -qpl "$$package" | grep -E '(^|/)([^/]*-token|[^/]*service-key|username|password)$$'; then \
			echo 'Credential file found in package' >&2; exit 1; \
		fi; \
	done

test:
	cargo test --workspace

build:
	cargo build --bin bmc-collector

container-build:
	docker build --tag fleet-intelligence-oob-collector:dev .

# NICO_SOURCE points to a local checkout of NVIDIA/infra-controller.
nico-container-build:
	docker build --file Dockerfile.nico-hardware-health \
		--tag nico-hardware-health:dev "$${NICO_SOURCE:?set NICO_SOURCE to the infra-controller checkout}"

chart-lint:
	helm lint deployments/helm/fleet-intelligence-oob-collector \
		--values deployments/helm/fleet-intelligence-oob-collector/ci/test-values.yaml

chart-template:
	helm template fleet-intelligence-oob-collector deployments/helm/fleet-intelligence-oob-collector \
		--values deployments/helm/fleet-intelligence-oob-collector/ci/test-values.yaml

coverage:
	@cargo llvm-cov --version >/dev/null 2>&1 || { \
		echo "cargo-llvm-cov is required for coverage"; \
		echo "install with: cargo install cargo-llvm-cov"; \
		exit 1; \
	}
	cargo llvm-cov --workspace --fail-under-lines 80

coverage-html:
	@cargo llvm-cov --version >/dev/null 2>&1 || { \
		echo "cargo-llvm-cov is required for coverage"; \
		echo "install with: cargo install cargo-llvm-cov"; \
		exit 1; \
	}
	cargo llvm-cov --workspace --html --open

# Reproducible Linux environment for the same native make/nFPM build path.
.PHONY: debian-package debian-test package-snapshot
PACKAGE_VERSION ?=
PACKAGE_OUTPUT ?= dist/debian
SOURCE_DATE_EPOCH ?= $(shell git show -s --format=%ct HEAD)
debian-package: package-source-check
	docker build --file deployments/packages/Dockerfile --target export \
		--build-arg NICO_SOURCE_REF="$(NICO_REF)" \
		--build-arg NFPM_VERSION="$$(cat deployments/packages/nfpm.version)" \
		--build-arg PACKAGE_VERSION="$(PACKAGE_VERSION)" \
		--build-arg SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" \
		--output type=local,dest=$(PACKAGE_OUTPUT) .

debian-test: debian-package
	docker build --file deployments/packages/tests/Dockerfile --tag fleetint-oob-debian-test .
	docker run --rm --mount "type=bind,src=$(abspath $(PACKAGE_OUTPUT)),dst=/packages,readonly" fleetint-oob-debian-test

# RPM test upgrades are fixtures, excluded from published artifact globs.
.PHONY: rpm-package rpm-test
RPM_OUTPUT ?= dist/rpm
PACKAGE_TEST_UPGRADE ?= 0
rpm-package: package-source-check
	docker build --file deployments/packages/Dockerfile --target export \
		--build-arg NICO_SOURCE_REF="$(NICO_REF)" \
		--build-arg NFPM_VERSION="$$(cat deployments/packages/nfpm.version)" \
		--build-arg PACKAGE_VERSION="$(PACKAGE_VERSION)" \
		--build-arg PACKAGE_FORMAT=rpm \
		--build-arg PACKAGE_TEST_UPGRADE="$(PACKAGE_TEST_UPGRADE)" \
		--build-arg SOURCE_DATE_EPOCH="$(SOURCE_DATE_EPOCH)" \
		--output type=local,dest=$(RPM_OUTPUT) .

rpm-test:
	$(MAKE) rpm-package PACKAGE_TEST_UPGRADE=1
	docker build --file deployments/packages/tests/Dockerfile.rpm --tag fleetint-oob-rpm-test .
	docker run --rm --mount "type=bind,src=$(abspath $(RPM_OUTPUT)),dst=/packages,readonly" fleetint-oob-rpm-test

package-snapshot:
	$(MAKE) debian-package PACKAGE_OUTPUT=dist/snapshot PACKAGE_VERSION="$$(cargo pkgid -p fleet-intelligence-oob | sed 's/.*[#@]//')~snapshot.$$(git rev-parse --short=12 HEAD)"

.PHONY: release-test
release-test:
	docker build --file deployments/packages/tests/Dockerfile.release --tag fleetint-oob-release-test .
	docker run --rm fleetint-oob-release-test
