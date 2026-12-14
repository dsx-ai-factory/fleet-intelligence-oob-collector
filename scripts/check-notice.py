#!/usr/bin/env python3
# Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
"""Check locked collector dependencies, component revisions, and shared NOTICE references."""

import argparse
from pathlib import Path
import re
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parent.parent
COMPONENTS = (
    "Fleet Intelligence OOB Collector", "NICo hardware health (carbide-health)",
    "Fleet Intelligence OpenTelemetry gateway", "Go runtime and standard library",
    "SHARED DEPENDENCY NOTICES", "SHARED LICENSE TEXTS",
)
DEPENDENCY_HEADER = re.compile(
    r"^([-A-Za-z0-9_]+) \(([0-9][^\n]*)\)\nLicense: ([^\n]+)(?:\n|$)", re.M)
SOURCE_LICENSE_NAME = re.compile(
    r"^(?:licen[cs]e|copying|unlicense|copyright|notice|authors)(?:$|[-_.])", re.I)


def source_pins(root):
    nico = re.findall(r"^  NICO_SOURCE_REF: ([a-f0-9]{40})$",
                      (root / ".github/workflows/release.yml").read_text(), re.M)
    agent = re.findall(r"^AGENT_REF \?= ([a-f0-9]{40})$", (root / "Makefile").read_text(), re.M)
    if len(nico) != 1 or len(agent) != 1:
        raise ValueError("Expected exactly one pinned NICo and agent source revision")
    return nico[0], agent[0]


def check_gateway_image(image, agent_ref):
    match = re.fullmatch(r"nvcr.io/nvidia/fleet-intelligence/otel-gateway:([0-9][\w.-]*)", image)
    if not match:
        raise SystemExit(f"Expected one versioned FI gateway image, got {image!r}")
    tag = "v" + match[1]
    ref = f"refs/tags/{tag}"
    # Annotated tags point at a tag object. Prefer its peeled commit when present.
    peeled = ref + "^{}"
    result = subprocess.run(
        ["git", "ls-remote", "--tags", "https://github.com/dsx-ai-factory/fleet-intelligence-agent.git",
         ref, peeled], capture_output=True, text=True, timeout=60)
    if result.returncode:
        raise SystemExit(f"Cannot look up FI agent tag {tag}: {result.stderr.strip()}")
    refs = {name: sha for sha, name in (line.split() for line in result.stdout.splitlines())}
    commit = refs.get(peeled, refs.get(ref))
    if not commit:
        raise SystemExit(f"No FI agent release tag {tag} for {image}")
    if commit != agent_ref:
        raise SystemExit(f"Helm gateway {tag} resolves to {commit}, but native AGENT_REF is {agent_ref}. "
                         "Align the default image tag, Makefile and NOTICE.")
    print(f"Helm gateway {tag} matches native AGENT_REF {commit}.")


def dependency_entries(text, definitions, errors):
    headers = list(DEPENDENCY_HEADER.finditer(text))
    boundary = re.compile(
        r"^(?:" + "|".join(re.escape(heading) for heading in COMPONENTS)
        + r"|Shared (?:dependency notice|license text) [A-Z][0-9]+"
        + r"|Apache License 2\.0 \(appendix\)|BUNDLED COMPONENT NOTICES)$"
        + r"|^\[See shared dependency notice ", re.M)
    # Recognize inline license grants, rather than metadata, copyright lines,
    # file labels, or paths standing in for license text.
    grant = re.compile(
        r"Permission\s+(?:is\s+(?:hereby\s+)?granted|to\s+use)"
        r"|Redistribution\s+and\s+use|Grant\s+of\s+Copyright\s+License"
        r"|Data Recipient may (?:use|share)|This is free and unencumbered"
        r"|CC0.*?waiv|GNU.*?TERMS AND CONDITIONS|Mozilla Public License.*?Definitions",
        re.I | re.S)
    def shared_text(body):
        return any(grant.search(definitions.get(("license text", identifier), ""))
                   for identifier in re.findall(r"\[See shared license text ([AM][0-9]+) below\.\]", body))

    appendix_available = False
    for appendix in re.finditer(r"^Apache License 2\.0 \(appendix\)$", text, re.M):
        stop = boundary.search(text, appendix.end())
        appendix_available |= shared_text(text[appendix.end():stop.start() if stop else len(text)])
    entries = set()
    for index, header in enumerate(headers):
        end = headers[index + 1].start() if index + 1 < len(headers) else len(text)
        stop = boundary.search(text, header.end(), end)
        body = text[header.end():stop.start() if stop else end]
        appendix = ("Apache-2.0" in header[3]
                    and re.search(r"terms in (?:the )?appendix below", body)
                    and appendix_available)
        if shared_text(body) or appendix or grant.search(body):
            entries.add((header[1], header[2]))
        else:
            errors.append(f"Missing license text or shared reference in NOTICE entry: {header[1]} ({header[2]})")
    return entries


def check_notice(text, root=ROOT):
    errors = []
    with (root / "Cargo.lock").open("rb") as lockfile:
        locked = {(package["name"], package["version"])
                  for package in tomllib.load(lockfile)["package"] if package.get("source")}
    positions = []
    for heading in COMPONENTS:
        matches = list(re.finditer(r"^" + re.escape(heading) + r"$", text, re.M))
        if len(matches) != 1:
            errors.append(f"Expected exactly one NOTICE section: {heading}")
        else:
            positions.append(matches[0].start())
    if len(positions) != len(COMPONENTS):
        return errors
    if positions != sorted(positions):
        return errors + ["NOTICE component/shared sections are out of order"]
    sections = [text[start:end] for start, end in zip(positions, positions[1:] + [len(text)])]
    for index in (0, 1):
        if not re.search(r"^License: |\[See shared dependency notice D", sections[index], re.M):
            errors.append(f"Missing dependency notices in {COMPONENTS[index]}")
    for section, pin in zip(sections[1:3], source_pins(root)):
        if f"Revision: {pin}\n" not in section:
            errors.append("NOTICE component revision does not match its source pin")
    if "THIRD PARTY LICENSES AND NOTICES" not in sections[2] or "Copyright" not in sections[2]:
        errors.append("Missing gateway license/attribution content")
    if "Copyright" not in sections[3] or "Redistribution and use" not in sections[3]:
        errors.append("Missing Go standard-library license content")

    definitions = {}
    for kind, section in (("dependency notice", sections[4]), ("license text", sections[5])):
        matches = list(re.finditer(r"^Shared " + kind + r" ([ADM][0-9]+)\n\n", section, re.M))
        for index, match in enumerate(matches):
            key = (kind, match[1])
            body = section[match.end():matches[index + 1].start() if index + 1 < len(matches) else len(section)]
            if key in definitions:
                errors.append(f"Duplicate shared definition: {key}")
            if not body.strip().strip("=").strip():
                errors.append(f"Empty shared definition: {key}")
            if kind == "license text" and "[See shared " in body:
                errors.append(f"Shared license definitions must contain text, not further references: {key}")
            definitions[key] = body
    references = re.findall(r"\[See shared (license text|dependency notice) ([A-Za-z][0-9]+)([^\]\n]*)\]", text)
    # Count marker starts independently: incomplete pointers must not disappear
    # from both sides of the syntax check when a closing bracket is missing.
    if len(references) != text.count("[See shared"):
        errors.append("Malformed shared notice/license reference")
    if "[See shared dependency notice " in sections[4]:
        errors.append("Shared dependency definitions must not reference other dependency definitions")
    for kind, identifier, suffix in references:
        key = (kind, identifier)
        if key not in definitions:
            errors.append(f"Broken shared reference: {key}")
        elif kind == "dependency notice":
            expected = ": " + definitions[key].splitlines()[0] + "."
            if suffix != expected:
                errors.append(f"Dependency reference label does not match {identifier}")
        elif suffix != " below.":
            errors.append(f"Malformed license reference: {identifier}")
    for key in definitions.keys() - {(kind, identifier) for kind, identifier, _ in references}:
        errors.append(f"Unreferenced shared definition: {key}")
    if not references or not definitions:
        errors.append("Missing shared notice/license references or definitions")
    entries = dependency_entries(text, definitions, errors)
    for name, version in sorted(locked - entries):
        errors.append(f"Missing NOTICE entry for locked dependency: {name} ({version})")
    return errors


def audit_crate_sources(text, source_roots):
    """Check published crate files against each dependency's own expanded notice."""
    errors = []
    roots = [Path(root) for root in source_roots]
    for root in roots:
        if not root.is_dir():
            errors.append(f"Crate source directory does not exist: {root}")
    if errors:
        return errors

    # Expand shared licenses before comparing file content. Shared dependency
    # definitions contain ordinary dependency headers and are audited once.
    definitions = list(re.finditer(r"^Shared license text ([AM][0-9]+)\n\n", text, re.M))
    licenses = {
        match[1]: text[match.end():definitions[index + 1].start()
                       if index + 1 < len(definitions) else len(text)].strip().rstrip("=").strip()
        for index, match in enumerate(definitions)
    }
    expanded = re.sub(r"\[See shared license text ([AM][0-9]+) below\.\]",
                      lambda match: licenses.get(match[1], match[0]), text)
    boundary = re.compile(
        r"^={57}$|^Shared (?:dependency notice|license text) [A-Z][0-9]+$"
        r"|^(?:" + "|".join(re.escape(heading) for heading in COMPONENTS)
        + r"|Apache License 2\.0 \(appendix\)|BUNDLED COMPONENT NOTICES)$", re.M)
    appendices = []
    for match in re.finditer(r"^Apache License 2\.0 \(appendix\)$", expanded, re.M):
        stop = boundary.search(expanded, match.end())
        appendices.append(expanded[match.end():stop.start() if stop else len(expanded)])

    headers = list(DEPENDENCY_HEADER.finditer(expanded))
    source_files = {}
    for index, header in enumerate(headers):
        key = (header[1], header[2])
        name = f"{key[0]}-{key[1]}"
        if key not in source_files:
            directories = {root / name for root in roots if (root / name).is_dir()}
            if len(directories) != 1:
                errors.append(f"Expected one published crate source directory for {name}; found {len(directories)}")
                source_files[key] = []
                continue
            crate = directories.pop()
            try:
                manifest = tomllib.loads((crate / "Cargo.toml").read_text(encoding="utf-8"))
                package = manifest.get("package", {})
                if (package.get("name"), package.get("version")) != key:
                    raise ValueError("Cargo.toml name/version does not match NOTICE")
                # Match conventional legal filenames at every depth. Redfish
                # License_v1.xml files are schemas, not attribution documents.
                paths = {path for path in crate.rglob("*")
                         if path.is_file() and SOURCE_LICENSE_NAME.match(path.name)
                         and path.suffix.lower() != ".xml"}
                declared = package.get("license-file")
                if declared:
                    paths.add(crate / declared)
                files = []
                for path in sorted(paths):
                    if not path.resolve().is_relative_to(crate.resolve()):
                        raise ValueError("license file resolves outside its crate")
                    content = " ".join(path.read_text(encoding="utf-8").split())
                    if not content:
                        raise ValueError(f"empty license/attribution file: {path.relative_to(crate)}")
                    if re.fullmatch(r"(?:\.\.?/)[^\s]+", content):
                        raise ValueError(f"license file contains only a path: {path.relative_to(crate)}; "
                                         "review upstream terms manually")
                    files.append((path.relative_to(crate), content))
                if not files:
                    raise ValueError("no license/attribution files found; review upstream terms manually")
                source_files[key] = files
            except (OSError, ValueError) as error:
                errors.append(f"Cannot audit {name}: {error}")
                source_files[key] = []

        end = headers[index + 1].start() if index + 1 < len(headers) else len(expanded)
        stop = boundary.search(expanded, header.end(), end)
        body = expanded[header.end():stop.start() if stop else end]
        if re.search(r"terms in (?:the )?appendix below", body):
            body += "\n" + "\n".join(appendices)
        normalized = " ".join(body.split())
        for path, content in source_files[key]:
            # Existing NOTICE entries may put the Apache terms in a common
            # appendix and retain the application appendix beside attribution.
            parts = content.split("APPENDIX:", 1)
            covered = content in normalized or (
                len(parts) == 2 and parts[0].strip() in normalized
                and ("APPENDIX:" + parts[1]) in normalized)
            if not covered:
                errors.append(f"Missing source license/attribution text in NOTICE: {name}/{path}")
    return errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--crate-sources", action="append", type=Path, default=[], metavar="DIRECTORY",
                        help="also audit published name-version crate directories recursively; repeat for multiple registries")
    parser.add_argument("--gateway-image", help="verify the default Helm image against the native agent pin on GitHub")
    args = parser.parse_args()
    text = (ROOT / "NOTICE").read_text(encoding="utf-8")
    errors = check_notice(text)
    if args.crate_sources and not errors:
        errors.extend(audit_crate_sources(text, args.crate_sources))
    if errors:
        raise SystemExit("\n".join(errors))
    if args.gateway_image is not None:
        check_gateway_image(args.gateway_image, source_pins(ROOT)[1])
    print("NOTICE locked dependencies, components, and shared references checked.")
    if args.crate_sources:
        print("Published crate license/attribution files checked recursively against NOTICE.")


if __name__ == "__main__":
    main()
