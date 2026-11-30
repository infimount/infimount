#!/usr/bin/env python3
"""Qualify real Keycloak client-credentials tokens against the hosted executable.

Requires the disposable Python environment from qualify-hosted-process.py, Java
21 or later, and the pinned official Keycloak server archive. The provider, realm,
users, credentials, database, TLS CA and storage all live in a temporary directory.
Tokens and secrets stay in memory and are never written to fixtures or the report.
This script does not contact an existing identity provider or publish anything.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.parse


ROOT = Path(__file__).resolve().parent.parent
KEYCLOAK_VERSION = "26.8.2"
KEYCLOAK_ARCHIVE_SHA256 = "dd124787283918bc597628887168333465ee2a811a389e0003569e52be7e487f"
KEYCLOAK_ARCHIVE_URL = (
    "https://github.com/keycloak/keycloak/releases/download/26.8.2/keycloak-26.8.2.tar.gz"
)


def load_process_fixtures():
    spec = importlib.util.spec_from_file_location(
        "hosted_process_fixtures", ROOT / "scripts/qualify-hosted-process.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def decode_claims(token):
    # Inspection is used only to assert the real provider's wire profile and
    # schedule expiry checks. The production verifier independently verifies it.
    return json.loads(base64.urlsafe_b64decode(token.split(".")[1] + "=="))


class Keycloak:
    def __init__(self, directory, archive, fixture, helpers):
        self.directory, self.fixture, self.helpers = directory, fixture, helpers
        digest = hashlib.sha256()
        with archive.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                digest.update(chunk)
        assert digest.hexdigest() == KEYCLOAK_ARCHIVE_SHA256, "Keycloak archive digest mismatch"
        with tarfile.open(archive, "r:gz") as source:
            source.extractall(directory, filter="data")
        self.home = directory / ("keycloak-" + KEYCLOAK_VERSION)
        self.port = helpers.free_port()
        self.origin = f"https://localhost:{self.port}"
        self.issuer = self.origin + "/realms/infimount-qualification"
        self.admin_password = secrets.token_urlsafe(32)
        self.user_password = secrets.token_urlsafe(32)
        self.client_secrets = {name: secrets.token_urlsafe(32) for name in (
            "platform-gateway", "foreign-audience", "unlisted-client", "short-lived"
        )}
        self.sensitive = [self.admin_password, self.user_password, *self.client_secrets.values()]
        self.log = directory / "keycloak.log"
        self.process = self.output = None
        self.admin_token = None
        self.subjects = {}

    def request(self, method, path, body=None, token=None, form=False, expected=200):
        headers = {"Accept": "application/json"}
        if form:
            headers["Content-Type"] = "application/x-www-form-urlencoded"
            body = urllib.parse.urlencode(body).encode()
        elif body is not None:
            headers["Content-Type"] = "application/json"
            body = self.helpers.compact(body)
        if token:
            headers["Authorization"] = "Bearer " + token
        connection = http.client.HTTPSConnection(
            "localhost", self.port, context=self.fixture.context, timeout=20
        )
        try:
            connection.request(method, path, body=body, headers=headers)
            response = connection.getresponse()
            content = response.read()
            assert response.status == expected, f"provider {method} returned HTTP {response.status}"
            return json.loads(content) if content else None
        finally:
            connection.close()

    def start(self):
        environment = {key: value for key, value in os.environ.items()
                       if not key.startswith(("KC_", "KEYCLOAK_"))}
        environment.update({
            "KC_BOOTSTRAP_ADMIN_USERNAME": "qualification-admin",
            "KC_BOOTSTRAP_ADMIN_PASSWORD": self.admin_password,
            "JAVA_OPTS_APPEND": "-Xms64m -Xmx512m -XX:ActiveProcessorCount=2",
        })
        command = [
            str(self.home / "bin/kc.sh"), "start-dev",
            "--http-enabled=false", "--http-host=127.0.0.1",
            f"--hostname={self.origin}", f"--https-port={self.port}",
            f"--https-certificate-file={self.fixture.directory / 'server.pem'}",
            f"--https-certificate-key-file={self.fixture.directory / 'server.key'}",
            "--db=dev-file",
            "--log-level=warn", "--health-enabled=false", "--metrics-enabled=false",
        ]
        self.output = self.log.open("wb")
        self.process = subprocess.Popen(command, env=environment, stdout=self.output, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 120
        while time.monotonic() < deadline:
            assert self.process.poll() is None, "disposable Keycloak exited during startup"
            try:
                self.request("GET", "/realms/master/.well-known/openid-configuration")
                break
            except (OSError, http.client.HTTPException, AssertionError):
                time.sleep(0.2)
        else:
            raise AssertionError("disposable Keycloak readiness deadline expired")
        response = self.request("POST", "/realms/master/protocol/openid-connect/token", {
            "grant_type": "password", "client_id": "admin-cli",
            "username": "qualification-admin", "password": self.admin_password,
        }, form=True)
        self.admin_token = response["access_token"]
        self.sensitive.append(self.admin_token)
        self.configure()

    def configure(self):
        scopes = self.helpers.SCOPES.split(" ")
        clients = []
        for name, secret in self.client_secrets.items():
            audience = ("https://foreign.example.invalid/mcp" if name == "foreign-audience"
                        else self.fixture.origin + "/mcp")
            clients.append({
                "clientId": name, "enabled": True, "protocol": "openid-connect",
                "publicClient": False, "secret": secret, "serviceAccountsEnabled": True,
                # Deliberately enable a user grant on the listed client in this
                # disposable fixture. Client ID alone must not confer the
                # service-account profile on that client's user or ID tokens.
                "standardFlowEnabled": False, "directAccessGrantsEnabled": name == "platform-gateway",
                "fullScopeAllowed": False,
                "defaultClientScopes": ["basic"], "optionalClientScopes": scopes,
                "attributes": {"access.token.lifespan": "4" if name == "short-lived" else "300"},
                "protocolMappers": [{
                    "name": "infimount-resource-audience", "protocol": "openid-connect",
                    "protocolMapper": "oidc-audience-mapper",
                    "config": {"included.custom.audience": audience,
                               "access.token.claim": "true", "id.token.claim": "true"},
                }],
            })
        realm = {
            "realm": "infimount-qualification", "enabled": True, "sslRequired": "all",
            "accessTokenLifespan": 300, "registrationAllowed": False,
            "clients": clients,
            "clientScopes": [{
                "name": "basic", "protocol": "openid-connect",
                "attributes": {"include.in.token.scope": "false"},
                "protocolMappers": [{
                    "name": "subject", "protocol": "openid-connect",
                    "protocolMapper": "oidc-sub-mapper",
                    "config": {"access.token.claim": "true", "introspection.token.claim": "true"},
                }],
            }] + [{
                "name": scope, "protocol": "openid-connect",
                "attributes": {"include.in.token.scope": "true"},
            } for scope in scopes],
            "users": [{
                "username": "disposable-user", "enabled": True,
                "email": "qualification@example.invalid", "emailVerified": True,
                "firstName": "Disposable", "lastName": "Qualification",
                "credentials": [{"type": "password", "value": self.user_password, "temporary": False}],
            }],
        }
        self.request("POST", "/admin/realms", realm, self.admin_token, expected=201)
        for name in self.client_secrets:
            rows = self.request("GET", "/admin/realms/infimount-qualification/clients?" +
                                urllib.parse.urlencode({"clientId": name}), token=self.admin_token)
            assert len(rows) == 1, "provider client provisioning was ambiguous"
            user = self.request("GET", "/admin/realms/infimount-qualification/clients/" +
                                rows[0]["id"] + "/service-account-user", token=self.admin_token)
            self.subjects[name] = user["id"]

    def token(self, client="platform-gateway", scope=None, user=False):
        request = {
            "client_id": client, "client_secret": self.client_secrets[client],
            "grant_type": "password" if user else "client_credentials",
            "scope": scope if scope is not None else self.helpers.SCOPES,
        }
        if user:
            request.update({"username": "disposable-user", "password": self.user_password,
                            "scope": "openid " + self.helpers.SCOPES})
        result = self.request("POST", "/realms/infimount-qualification/protocol/openid-connect/token",
                              request, form=True)
        for field in ("access_token", "refresh_token", "id_token"):
            if field in result:
                self.sensitive.append(result[field])
        return result

    def close(self):
        if self.process is not None and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=15)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=5)
        if self.output:
            self.output.close()


def exercise(args):
    helpers = load_process_fixtures()
    passed = []
    with tempfile.TemporaryDirectory(prefix="infimount-keycloak-") as temporary:
        directory = Path(temporary)
        fixture = helpers.Fixture(directory)
        provider = service = None
        try:
            provider = Keycloak(directory, args.keycloak_archive, fixture, helpers)
            provider.start()
            config = json.loads((ROOT / "deploy/hosted/example-local.json").read_text())
            data = directory / "artifacts"
            data.mkdir(mode=0o700)
            config.update({"public_url": fixture.origin, "listen": f"127.0.0.1:{fixture.backend_port}",
                           "allow_non_loopback": False})
            config["storages"][0]["record"]["config"]["root"] = str(data)
            clients = ["platform-gateway", "foreign-audience", "short-lived"]
            config["auth"].update({
                "issuer": provider.issuer, "audience": fixture.origin + "/mcp",
                "jwks_url": provider.issuer + "/protocol/openid-connect/certs",
                "service_clients": [{"profile": "keycloak", "subject": provider.subjects[name],
                                     "client_id": name, "tenant": "platform"} for name in clients],
            })
            config["grants"] = [{
                "issuer": provider.issuer, "subject": provider.subjects[name], "tenant": "platform",
                "client_id": name, "storage_id": "hosted-artifacts",
                "prefix": "tenants/alpha/users/alice", "read": True, "create": True, "download": True,
            } for name in clients]
            config["audit"] = {"acting_for_clients": [{
                "issuer": provider.issuer, "subject": provider.subjects["platform-gateway"],
                "tenant": "platform", "client_id": "platform-gateway",
            }]}
            token = provider.token()["access_token"]
            claims = decode_claims(token)
            assert claims["sub"] == provider.subjects["platform-gateway"]
            assert claims["azp"] == "platform-gateway" and claims["typ"] == "Bearer"
            assert "tenant_id" not in claims and "client_id" not in claims
            assert claims["jti"] and set(helpers.SCOPES.split()).issubset(set(claims["scope"].split()))
            service = helpers.Service(args, fixture, config, data)
            service.start()
            path = helpers.ALICE + "/real-provider.txt"
            fixture.tool(token, "write_file", {"path": path, "content": "real-provider-bytes",
                                               "acting_for": "qualification-owner"})
            read = fixture.tool(token, "read_file", {"path": path})
            assert base64.b64decode(read["content"]) == b"real-provider-bytes"
            passed.append("real Keycloak client_credentials token, pinned tenant and hosted create/read")

            def denied(candidate):
                body = helpers.compact({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}})
                status, _, response = fixture.request("POST", "/mcp", candidate, body,
                                                       {"Content-Type": "application/json"})
                assert status == 401, f"rejected provider token returned HTTP {status}"
                assert candidate.encode() not in response, "rejected provider token escaped in a response"

            denied(provider.token("foreign-audience")["access_token"])
            denied(provider.token("unlisted-client")["access_token"])
            oidc = provider.token("platform-gateway", user=True)
            assert "id_token" in oidc, "controlled provider did not issue a real ID token"
            for field in ("id_token", "access_token"):
                user_claims = decode_claims(oidc[field])
                assert user_claims["azp"] == "platform-gateway"
                assert user_claims["sub"] != provider.subjects["platform-gateway"]
                audience = user_claims["aud"]
                assert config["auth"]["audience"] in (audience if isinstance(audience, list) else [audience])
            user_access = decode_claims(oidc["access_token"])
            assert user_access["typ"] == "Bearer"
            assert set(helpers.SCOPES.split()).issubset(set(user_access["scope"].split()))
            denied(oidc["id_token"])
            denied(oidc["access_token"])
            passed.append("real provider foreign audience and unlisted service rejected")
            passed.append("listed client's real ID and user tokens rejected despite matching client and resource audience")

            read_only = provider.token(scope="infimount:read")["access_token"]
            fixture.tool(read_only, "stat_path", {"path": path})
            rejected = fixture.tool(read_only, "write_file", {"path": helpers.ALICE + "/scope-denied",
                                                              "content": "x"}, error=True)
            assert rejected == {"error": "forbidden"}
            passed.append("provider scopes remain authoritative after tenant pinning")

            short = provider.token("short-lived")["access_token"]
            fixture.tool(short, "stat_path", {"path": path})
            expiry = decode_claims(short)["exp"]
            assert expiry - time.time() <= 5, "short-lived fixture token has unexpected lifetime"
            while time.time() <= expiry:
                time.sleep(0.1)
            denied(short)
            passed.append("real expired service-account token rejected after successful initial use")

            service.stop()
            # The same live provider token must not become a generic JWT fallback
            # when the explicit compatibility configuration is removed.
            config["auth"]["service_clients"] = []
            service.start()
            denied(token)
            service.stop()
            passed.append("default configuration rejects provider-specific JWT profile")

            logs = service.log.read_text() + provider.log.read_text()
            for sensitive in provider.sensitive:
                assert sensitive not in logs, "provider token or disposable credential leaked to logs"
            events = [json.loads(line) for line in service.log.read_text().splitlines() if line.startswith("{")]
            audit = [json.loads(entry["fields"]["event"]) for entry in events
                     if entry.get("target") == "infimount_hosted::audit"]
            expected_audit = {
                "operation": "write_file", "decision": "allowed", "error_code": None,
                "acting_for": "qualification-owner", "issuer": provider.issuer,
                "subject": provider.subjects["platform-gateway"], "tenant": "platform",
                "client_id": "platform-gateway", "path_sha256": helpers.sha(path.encode()),
            }
            assert any(all(entry.get(key) == value for key, value in expected_audit.items())
                       for entry in audit), "provider principal missing in publication audit"
            passed.append("provider secrets and tokens absent from logs, verified principal retained in audit")
        except BaseException:
            # Retain useful failure evidence without turning a fixture failure
            # into a token/credential dump. Temporary runtime data is removed.
            for log in (service.log if service else None, provider.log if provider else None):
                if log and log.exists():
                    sanitized = log.read_text(errors="replace")
                    for sensitive in provider.sensitive if provider else []:
                        sanitized = sanitized.replace(sensitive, "[redacted]")
                    sanitized = re.sub(r"eyJ[A-Za-z0-9_.-]+", "[redacted JWT]", sanitized)
                    print(sanitized[-6000:], file=sys.stderr)
            raise
        finally:
            if service:
                service.stop()
            if provider:
                provider.close()
            fixture.close()
    return {"provider": "Keycloak", "version": KEYCLOAK_VERSION,
            "archive_sha256": KEYCLOAK_ARCHIVE_SHA256, "target": "production-binary",
            "fixture_scope": "real disposable local provider with private-CA HTTPS, no external tenant",
            "passed": passed}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, help="production infimount-hosted executable")
    parser.add_argument("--keycloak-archive", required=True, type=Path,
                        help="pinned official archive from " + KEYCLOAK_ARCHIVE_URL)
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    args.image = None
    evidence = exercise(args)
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(json.dumps(evidence, indent=2) + "\n")
    for scenario in evidence["passed"]:
        print("PASS " + scenario, flush=True)
    print(f"Controlled Keycloak acceptance passed: {len(evidence['passed'])} scenario groups.", flush=True)


if __name__ == "__main__":
    main()
