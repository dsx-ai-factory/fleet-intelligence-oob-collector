# Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

"""Exercise direct Redfish trust and redirect policies through the real CLI."""

import contextlib
import http.server
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
import sys
import tempfile
import threading
import unittest
from urllib.parse import urlsplit


ROOT = Path(__file__).resolve().parent.parent
BINARY = Path(os.environ.get("BMC_COLLECTOR_BIN", ROOT / "target/debug/bmc-collector"))
SERVICE_ROOT = {
    "@odata.id": "/redfish/v1/",
    "@odata.type": "#ServiceRoot.v1_15_0.ServiceRoot",
    "Id": "RootService",
    "Name": "Synthetic TLS fixture",
    "RedfishVersion": "1.15.1",
    "Vendor": "Contoso",
    "Links": {"Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"}},
}


class RedfishTLS(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        if not BINARY.is_file():
            raise RuntimeError("Build the CLI first with cargo build --locked --bin bmc-collector")
        if not shutil.which("openssl"):
            raise RuntimeError("These integration tests require openssl")
        cls.directory = tempfile.TemporaryDirectory(prefix="redfish-tls-")
        cls.addClassCleanup(cls.directory.cleanup)
        cls.files = Path(cls.directory.name)
        for name in ("trusted", "untrusted"):
            cls.openssl(
                "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
                "-subj", f"/CN=Synthetic {name} CA",
                "-addext", "basicConstraints=critical,CA:TRUE",
                "-addext", "keyUsage=critical,keyCertSign,cRLSign",
                "-keyout", f"{name}.key", "-out", f"{name}.pem",
            )
        for name, san in (("server", "IP:127.0.0.1,DNS:localhost"), ("wrong-host", "DNS:wrong.invalid")):
            cls.openssl(
                "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=Synthetic BMC",
                "-keyout", f"{name}.key", "-out", f"{name}.csr",
            )
            (cls.files / f"{name}.ext").write_text(
                "basicConstraints=critical,CA:FALSE\n"
                "keyUsage=critical,digitalSignature,keyEncipherment\n"
                "extendedKeyUsage=serverAuth\n"
                f"subjectAltName={san}\n"
            )
            cls.openssl(
                "x509", "-req", "-in", f"{name}.csr", "-CA", "trusted.pem",
                "-CAkey", "trusted.key", "-CAcreateserial", "-days", "2", "-sha256",
                "-extfile", f"{name}.ext", "-out", f"{name}.pem",
            )
        (cls.files / "empty-roots").mkdir()

    @classmethod
    def openssl(cls, *args):
        subprocess.run(
            ["openssl", *args], cwd=cls.files, check=True,
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )

    @contextlib.contextmanager
    def server(self, route=None, certificate="server"):
        requests = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append((self.path, {key.lower(): value for key, value in self.headers.items()}))
                status, headers, body = route(self.path) if route else (200, {}, SERVICE_ROOT)
                payload = json.dumps(body).encode()
                self.send_response(status)
                for key, value in headers.items():
                    self.send_header(key, value)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *_):
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        if certificate:
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(self.files / f"{certificate}.pem", self.files / f"{certificate}.key")
            server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            scheme = "https" if certificate else "http"
            yield f"{scheme}://127.0.0.1:{server.server_port}", requests
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)

    def collect(self, address, trust="trusted", insecure=False):
        target = urlsplit(address)
        with tempfile.TemporaryDirectory(prefix="redfish-config-") as directory:
            directory = Path(directory)
            (directory / "credentials.json").write_text(json.dumps({
                "profiles": {"test": {"username": "fixture-user", "password": "fixture-password"}}
            }))
            (directory / "credentials.json").chmod(0o600)
            (directory / "config.toml").write_text(
                '[credentials]\nfile = "credentials.json"\n'
                '[[targets]]\nkind = "compute"\n'
                f'ip = "{target.hostname}"\nport = {target.port}\n'
                'mac = "02:00:00:00:00:01"\ncredentials_profile = "test"\n'
            )
            env = {k: v for k, v in os.environ.items() if "proxy" not in k.lower()}
            env.update({
                "SSL_CERT_FILE": str(self.files / f"{trust}.pem"),
                "SSL_CERT_DIR": str(self.files / "empty-roots"),
                "RUST_LOG": "warn",
            })
            command = [
                str(BINARY), "inventory", "--config", str(directory / "config.toml"),
                "--format", "json", "--disable-latency-probe", "--timeout-seconds", "5",
            ]
            if insecure:
                command.append("--insecure-tls")
            result = subprocess.run(command, env=env, capture_output=True, text=True, timeout=20)
            self.assertEqual(result.returncode, 0, result.stderr)
            rows = json.loads(result.stdout)
            self.assertEqual(len(rows), 1)
            return rows[0]

    @unittest.skipUnless(sys.platform.startswith("linux"), "SSL_CERT_FILE selects native trust on Linux")
    def test_private_ca_in_native_trust_is_accepted(self):
        with self.server(certificate="server") as (address, requests):
            inventory = self.collect(address)
        self.assertIsNone(inventory.get("targetError"), inventory.get("targetError"))
        self.assertTrue(requests)

    def test_untrusted_certificate_is_rejected(self):
        with self.server(certificate="server") as (address, requests):
            inventory = self.collect(address, trust="untrusted")
        self.assertTrue(inventory.get("targetError"))
        self.assertEqual(requests, [], "untrusted servers must receive no HTTP credentials")

    @unittest.skipUnless(sys.platform.startswith("linux"), "SSL_CERT_FILE selects native trust on Linux")
    def test_trusted_ca_does_not_bypass_hostname_verification(self):
        with self.server(certificate="wrong-host") as (address, requests):
            inventory = self.collect(address)
        self.assertTrue(inventory.get("targetError"))
        self.assertEqual(requests, [])

    def test_explicit_insecure_option_remains_supported(self):
        with self.server(certificate="server") as (address, requests):
            inventory = self.collect(address, trust="untrusted", insecure=True)
        self.assertIsNone(inventory.get("targetError"), inventory.get("targetError"))
        self.assertTrue(requests)

    def test_same_origin_redirect_preserves_authentication(self):
        def route(path):
            if path == "/redfish/v1":
                return 302, {"Location": "/redfish/v1/"}, {}
            return 200, {}, SERVICE_ROOT

        with self.server(route) as (address, requests):
            inventory = self.collect(address, insecure=True)
        self.assertIsNone(inventory.get("targetError"), inventory.get("targetError"))
        self.assertEqual([path for path, _ in requests], ["/redfish/v1", "/redfish/v1/"])
        for _, headers in requests:
            self.assertTrue(headers.get("authorization"))

    def test_cross_origin_redirect_is_not_followed(self):
        with self.server() as (other, received):
            with self.server(lambda _: (302, {"Location": other + "/redfish/v1/"}, {})) as (address, _):
                inventory = self.collect(address, insecure=True)
        self.assertTrue(inventory.get("targetError"))
        self.assertEqual(received, [], "cross-origin destinations must receive no requests")

    def test_same_origin_redirect_chain_is_bounded(self):
        def route(path):
            depth = int(path.rsplit("/", 1)[-1]) if path.startswith("/redirect/") else 0
            if depth == 4:
                return 200, {}, SERVICE_ROOT
            return 302, {"Location": f"/redirect/{depth + 1}"}, {}

        with self.server(route) as (address, requests):
            inventory = self.collect(address, insecure=True)
        self.assertTrue(inventory.get("targetError"))
        self.assertNotIn("/redirect/4", [path for path, _ in requests])


if __name__ == "__main__":
    unittest.main()
