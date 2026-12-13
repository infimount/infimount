#!/usr/bin/env python3
"""Exercise the deployment renderer's authority and isolation boundaries."""
import copy
import hashlib
import importlib.util
import json
from pathlib import Path
import ssl
import unittest


ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location("private_deployment", ROOT / "scripts/render-hosted-private-deployment.py")
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class DeploymentBoundaryTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        # This fixture tests PEM parsing only. Private-CA end-to-end behavior is
        # qualified by the production process harness, using newly minted CAs.
        roots = Path(ssl.get_default_verify_paths().cafile).read_text()
        cls.ca = roots[:roots.index("-----END CERTIFICATE-----") + len("-----END CERTIFICATE-----")] + "\n"

    def setUp(self):
        self.config = json.loads((ROOT / "deploy/hosted/example-s3.json").read_text())
        self.config["auth"].update(issuer="https://issuer.internal/realm", jwks_url="https://issuer.internal/keys")
        self.config["storages"][0]["record"]["config"]["endpoint"] = "https://s3.internal:9443"
        self.arguments = {
            "image": "registry.internal/infimount/hosted@sha256:" + hashlib.sha256(b"test-only image identity").hexdigest(),
            "namespace": "infimount-hosted", "secret_name": "storage-credentials", "image_pull_secret": "registry-credentials",
            "ingress_namespace": "gateway", "ingress_labels": [("app", "gateway")],
            "dependency_cidrs": ["issuer.internal=10.12.0.4/32", "s3.internal=10.13.0.0/24"],
        }

    def render(self, **changes):
        return MODULE.render(self.config, self.ca, **{**self.arguments, **changes})

    def test_pins_image_and_only_allows_explicit_dependency_ports(self):
        result = self.render()
        deployment = next(item for item in result["items"] if item["kind"] == "Deployment")
        policy = next(item for item in result["items"] if item["kind"] == "NetworkPolicy")
        pod = deployment["spec"]["template"]["spec"]
        self.assertEqual(deployment["spec"]["replicas"], 1)
        self.assertEqual(deployment["spec"]["strategy"], {"type": "Recreate"})
        self.assertEqual(pod["containers"][0]["image"], self.arguments["image"])
        self.assertFalse(pod["automountServiceAccountToken"])
        self.assertEqual(pod["containers"][0]["securityContext"]["capabilities"]["drop"], ["ALL"])
        cidrs = {peer["ipBlock"]["cidr"] for rule in policy["spec"]["egress"] for peer in rule["to"] if "ipBlock" in peer}
        self.assertEqual(cidrs, {"10.12.0.4/32", "10.13.0.0/24"})
        s3 = next(rule for rule in policy["spec"]["egress"] if rule["to"] == [{"ipBlock": {"cidr": "10.13.0.0/24"}}])
        self.assertEqual(s3["ports"], [{"protocol": "TCP", "port": 9443}])
        self.assertEqual(policy["metadata"]["name"], "infimount-hosted-boundary")
        self.assertFalse(any(item["kind"] == "Secret" for item in result["items"]))

    def test_refuses_floating_or_placeholder_images(self):
        for image in ("registry.internal/infimount:latest", "infimount:local", "registry.internal/infimount@sha256:" + "0" * 64):
            with self.subTest(image=image), self.assertRaises(ValueError):
                self.render(image=image)

    def test_refuses_public_egress_and_missing_or_unused_dependencies(self):
        mappings = self.arguments["dependency_cidrs"]
        for extra in ("s3.internal=0.0.0.0/0", "s3.internal=::/0", "s3.internal=1.1.1.1/32"):
            with self.subTest(mapping=extra), self.assertRaises(ValueError):
                self.render(dependency_cidrs=[mappings[0], extra])
        for values in (mappings[:1], mappings + ["unused.internal=10.1.1.1/32"]):
            with self.assertRaises(ValueError):
                self.render(dependency_cidrs=values)

    def test_additional_webhook_requires_explicit_egress(self):
        self.config["events"] = {"mode": "webhook", "endpoint": "https://events.internal/publish"}
        with self.assertRaises(ValueError):
            self.render()
        self.render(dependency_cidrs=self.arguments["dependency_cidrs"] + ["events.internal=10.14.0.5/32"])

    def test_rejects_multiple_replicas_even_with_shared_state(self):
        for shared in (False, True):
            if shared:
                self.config["state"] = {"mode": "shared_filesystem", "root": "/data/state", "quotas": [], "retention": []}
            for replicas in (0, 2, 4):
                with self.subTest(shared=shared, replicas=replicas), self.assertRaises(ValueError):
                    self.render(replicas=replicas, state_pvc="hosted-state" if shared else None)

    def test_single_replica_shared_state_preserves_private_volume_without_rollout_overlap(self):
        self.config["state"] = {"mode": "shared_filesystem", "root": "/data/state", "quotas": [], "retention": []}
        with self.assertRaises(ValueError):
            self.render()
        result = self.render(state_pvc="hosted-state")
        deployment = next(item for item in result["items"] if item["kind"] == "Deployment")
        self.assertEqual(deployment["spec"]["replicas"], 1)
        self.assertEqual(deployment["spec"]["strategy"], {"type": "Recreate"})
        pod = deployment["spec"]["template"]["spec"]
        state = next(mount for mount in pod["containers"][0]["volumeMounts"] if mount["name"] == "state")
        self.assertEqual(state["subPath"], "infimount")
        self.assertEqual(pod["initContainers"][0]["image"], self.arguments["image"])
        self.assertIn("chmod 0700", pod["initContainers"][0]["command"][-1])

    def test_credentials_cannot_escape_secret_mount_or_override_ca(self):
        for reference in ({"kind": "file", "path": "/etc/passwd"},
                          {"kind": "file", "path": "/run/secrets/infimount/../token"},
                          {"kind": "env", "name": "SSL_CERT_FILE"},
                          {"kind": "plaintext", "value": "not-a-reference"}):
            with self.subTest(reference=reference), self.assertRaises(ValueError):
                config = copy.deepcopy(self.config)
                config["storages"][0]["credentials"]["accessKeyId"] = reference
                MODULE.render(config, self.ca, **self.arguments)

    def test_sqlite_needs_only_private_local_state_and_no_database_egress(self):
        self.config["state"] = {"mode": "sqlite", "root": "/data/state"}
        with self.assertRaises(ValueError):
            self.render()
        result = self.render(state_pvc="hosted-state")
        deployment = next(item for item in result["items"] if item["kind"] == "Deployment")
        policy = next(item for item in result["items"] if item["kind"] == "NetworkPolicy")
        pod = deployment["spec"]["template"]["spec"]
        self.assertEqual(deployment["spec"]["replicas"], 1)
        self.assertEqual(deployment["spec"]["strategy"], {"type": "Recreate"})
        self.assertTrue(any(mount["name"] == "state" for mount in pod["containers"][0]["volumeMounts"]))
        self.assertFalse(any(port["port"] == 5432 for rule in policy["spec"]["egress"] for port in rule["ports"]))
        with self.assertRaises(ValueError):
            self.render(state_pvc="hosted-state", postgres_endpoint="postgresql://db.internal:5432")
        with self.assertRaises(ValueError):
            self.render(state_pvc="hosted-state", replicas=2)

    def test_postgres_keeps_local_staging_and_explicit_private_database_egress(self):
        self.config["state"] = {"mode": "postgres", "root": "/data/state",
            "connection": {"kind": "env", "name": "INFIMOUNT_POSTGRES_URL"},
            "ca_cert": "/run/private-ca/ca.pem"}
        with self.assertRaises(ValueError):
            self.render(state_pvc="hosted-state")
        arguments = {"state_pvc": "hosted-state", "postgres_endpoint": "postgresql://db.internal:5432",
            "dependency_cidrs": self.arguments["dependency_cidrs"] + ["db.internal=10.14.0.5/32"]}
        result = self.render(**arguments)
        deployment = next(item for item in result["items"] if item["kind"] == "Deployment")
        pod = deployment["spec"]["template"]["spec"]
        self.assertEqual(deployment["spec"]["strategy"], {"type": "Recreate"})
        self.assertTrue(any(mount["name"] == "state" for mount in pod["containers"][0]["volumeMounts"]))
        self.assertTrue(any(env["name"] == "INFIMOUNT_POSTGRES_URL" and "valueFrom" in env
                            for env in pod["containers"][0]["env"]))
        policy = next(item for item in result["items"] if item["kind"] == "NetworkPolicy")
        self.assertTrue(any(rule["to"] == [{"ipBlock": {"cidr": "10.14.0.5/32"}}]
                            and rule["ports"] == [{"protocol": "TCP", "port": 5432}]
                            for rule in policy["spec"]["egress"]))
        for endpoint in ("https://db.internal", "postgresql://user:secret@db.internal",
                         "postgresql://db.internal/database", "postgresql://db.internal?sslmode=disable"):
            with self.subTest(endpoint=endpoint), self.assertRaises(ValueError):
                self.render(**{**arguments, "postgres_endpoint": endpoint})
        self.config["state"]["connection"] = {"kind": "file", "path": "/etc/passwd"}
        with self.assertRaises(ValueError):
            self.render(**arguments)

    def test_replicated_workspace_uses_pod_scratch_and_rolling_updates(self):
        self.config["state"] = {"mode": "postgres", "root": "/data/state",
            "connection": {"kind": "env", "name": "INFIMOUNT_POSTGRES_URL"}}
        self.config["workspace"] = {"storage_id": self.config["storages"][0]["record"]["id"], "prefix": "workspaces"}
        self.config["grants"] = []
        self.config["replication"] = {"deployment_id": "8fd953d7-2a99-4667-8b07-b7fbe4edf8b2"}
        arguments = {"postgres_endpoint": "postgresql://db.internal:5432", "replicas": 3,
            "dependency_cidrs": self.arguments["dependency_cidrs"] + ["db.internal=10.14.0.5/32"]}
        result = self.render(**arguments)
        deployment = next(item for item in result["items"] if item["kind"] == "Deployment")
        self.assertEqual(deployment["spec"]["replicas"], 3)
        self.assertEqual(deployment["spec"]["strategy"]["type"], "RollingUpdate")
        pod = deployment["spec"]["template"]["spec"]
        state = next(volume for volume in pod["volumes"] if volume["name"] == "state")
        self.assertEqual(state, {"name": "state", "emptyDir": {}})
        self.assertFalse(any("init-state" in item.get("args", []) for item in pod["initContainers"]))
        with self.assertRaises(ValueError):
            self.render(**arguments, state_pvc="unsafe-shared-scratch")
        self.config["state"]["mode"] = "sqlite"
        with self.assertRaises(ValueError):
            self.render(**arguments)

    def test_managed_file_content_has_a_separate_persistent_volume(self):
        self.config["state"] = {"mode": "sqlite", "root": "/data/state"}
        self.config["workspace"] = {"storage_id": self.config["storages"][0]["record"]["id"], "prefix": "workspaces"}
        self.config["grants"] = []
        storage = self.config["storages"][0]
        storage["record"].update(backend="local", config={"root": "/data/content"})
        storage.update(credentials={}, dedicated_local=True)
        arguments = {"state_pvc": "metadata", "content_pvc": "content",
                     "dependency_cidrs": ["issuer.internal=10.12.0.4/32"]}
        result = self.render(**arguments)
        deployment = next(item for item in result["items"] if item["kind"] == "Deployment")
        pod = deployment["spec"]["template"]["spec"]
        volumes = {volume["name"]: volume for volume in pod["volumes"]}
        self.assertEqual(volumes["state"]["persistentVolumeClaim"]["claimName"], "metadata")
        self.assertEqual(volumes["content"]["persistentVolumeClaim"]["claimName"], "content")
        self.assertEqual({item["name"] for item in pod["initContainers"]}, {"prepare-state", "prepare-content"})
        with self.assertRaises(ValueError):
            self.render(**{**arguments, "content_pvc": None})

    def test_rejects_leaf_private_keys_and_http_dependencies(self):
        with self.assertRaises(ValueError):
            MODULE.render(self.config, self.ca + "\n-----BEGIN PRIVATE KEY-----", **self.arguments)
        self.config["storages"][0]["record"]["config"]["endpoint"] = "http://s3.internal"
        with self.assertRaises(ValueError):
            self.render()


if __name__ == "__main__":
    unittest.main()
