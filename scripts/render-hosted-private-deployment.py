#!/usr/bin/env python3
"""Render a private-registry S3 deployment with explicit dependency-only egress.

The output is a Kubernetes List in JSON, accepted directly by kubectl. No image
tags, guessed digests, credentials, wildcard Internet rules or runtime package
downloads are generated. Every dependency hostname must have operator-supplied
private CIDRs. The production binary validates the exact input configuration.
"""
from __future__ import annotations

import argparse
import hashlib
import ipaddress
import json
from pathlib import Path
import re
import ssl
import subprocess
import urllib.parse
import uuid


PRIVATE_NETWORKS = tuple(ipaddress.ip_network(value) for value in
                         ("10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16", "fc00::/7"))
NAME = re.compile(r"[a-z0-9](?:[-a-z0-9]{0,61}[a-z0-9])?\Z")
LABEL = re.compile(r"(?:[a-z0-9.-]+/)?[A-Za-z0-9](?:[-_.A-Za-z0-9]{0,61}[A-Za-z0-9])?\Z")
IMAGE = re.compile(r"[a-z0-9.-]+(?::[0-9]{1,5})?/[a-z0-9/._-]+@sha256:[0-9a-f]{64}\Z")
ENV = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,127}\Z")
KEY = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,252}\Z")


def require_name(value):
    if not NAME.fullmatch(value):
        raise ValueError("Kubernetes names must be canonical DNS labels")
    return value


def label_pair(value):
    key, separator, label = value.partition("=")
    if not separator or not LABEL.fullmatch(key) or not KEY.fullmatch(label) or len(label) > 63:
        raise ValueError("selectors require canonical key=value labels")
    return key, label


def endpoint(url):
    parsed = urllib.parse.urlsplit(url)
    if (parsed.scheme != "https" or not parsed.hostname or parsed.username or parsed.password
            or parsed.query or parsed.fragment or any(character.isspace() for character in url)):
        raise ValueError("all private dependencies require HTTPS URLs without embedded credentials")
    return parsed.hostname.lower(), parsed.port or 443


def private_cidrs(values):
    result = {}
    for value in values:
        host, separator, cidr = value.partition("=")
        if not separator or not host or host != host.lower():
            raise ValueError("dependency mappings require hostname=private-CIDR")
        network = ipaddress.ip_network(cidr, strict=True)
        if not any(network.version == parent.version and network.subnet_of(parent) for parent in PRIVATE_NETWORKS):
            raise ValueError("dependency egress must stay inside explicit RFC1918 or IPv6 ULA networks")
        try:
            address = ipaddress.ip_address(host)
        except ValueError:
            address = None
        if address is not None and address not in network:
            raise ValueError("literal dependency address is outside its supplied CIDR")
        result.setdefault(host, set()).add(str(network))
    return result


def secret_refs(config):
    references = []
    for storage in config["storages"]:
        references.extend(storage.get("credentials", {}).values())
    for section, field in (("events", "bearer_token"), ("telemetry", "bearer_token"), ("delivery", "issuer_token"), ("state", "connection")):
        value = config.get(section, {}).get(field)
        if value is not None:
            references.append(value)
    environment = set()
    for reference in references:
        if reference.get("kind") == "env" and ENV.fullmatch(reference.get("name", "")):
            if reference["name"] in ("SSL_CERT_FILE", "AWS_EC2_METADATA_DISABLED"):
                raise ValueError("credential references cannot replace deployment transport settings")
            environment.add(reference["name"])
        elif reference.get("kind") == "file":
            path = reference.get("path", "")
            key = path.removeprefix("/run/secrets/infimount/")
            if key == path or not KEY.fullmatch(key) or key in (".", ".."):
                raise ValueError("file secrets must be direct keys under /run/secrets/infimount/")
        else:
            raise ValueError("credential fields require explicit file or environment secret references")
    return environment


def render(config, ca_bundle, *, image, namespace, secret_name, image_pull_secret,
           ingress_namespace, ingress_labels, dependency_cidrs, replicas=1, state_pvc=None,
           dns_namespace="kube-system", dns_labels=None, postgres_endpoint=None, content_pvc=None):
    for name in (namespace, secret_name, image_pull_secret, ingress_namespace, dns_namespace):
        require_name(name)
    if not IMAGE.fullmatch(image) or image.rsplit(":", 1)[1] in {character * 64 for character in "0123456789abcdef"}:
        raise ValueError("a real private-registry image reference pinned by sha256 digest is required")
    replication = config.get("replication")
    if replication is not None:
        try:
            valid_id = str(uuid.UUID(replication["deployment_id"])) == replication["deployment_id"]
        except (ValueError, KeyError, TypeError):
            valid_id = False
        if (not valid_id or config.get("state", {}).get("mode") != "postgres"
                or not config.get("workspace") or config.get("grants")
                or config.get("delivery", {}).get("mode", "proxy") != "proxy"
                or config.get("events", {}).get("mode", "disabled") != "disabled"):
            raise ValueError("replicas require the PostgreSQL proxy workspace profile")
    if replicas < 1 or (replicas != 1 and replication is None):
        raise ValueError("multiple replicas require an explicitly initialized replicated workspace deployment")
    if not ingress_labels:
        raise ValueError("an explicit ingress pod selector is required")
    if len(dict(ingress_labels)) != len(ingress_labels):
        raise ValueError("ingress selector keys must be unique")
    if len(ca_bundle.encode()) > 1024 * 1024 or "PRIVATE KEY" in ca_bundle:
        raise ValueError("CA bundle must contain only bounded public certificates")
    ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT).load_verify_locations(cadata=ca_bundle)
    public_host, public_port = endpoint(config["public_url"])
    if ":" in public_host:
        public_host = f"[{public_host}]"
    probe_host = public_host if public_port == 443 else f"{public_host}:{public_port}"
    if config.get("listen") != "0.0.0.0:8080" or config.get("allow_non_loopback") is not True:
        raise ValueError("deployment configuration must explicitly listen on 0.0.0.0:8080")
    dependencies = {endpoint(config["auth"]["issuer"]), endpoint(config["auth"]["jwks_url"])}
    local_content = []
    for storage in config["storages"]:
        record = storage["record"]
        if record["backend"] == "local":
            if (not content_pvc or record["config"].get("root") != "/data/content"
                    or not storage.get("dedicated_local") or not config.get("workspace")
                    or config.get("grants") or config.get("state", {}).get("mode") not in ("sqlite", "postgres")):
                raise ValueError("managed file workspaces require a content PVC and dedicated /data/content root")
            local_content.append(record)
        elif record["backend"] == "s3":
            dependencies.add(endpoint(record["config"]["endpoint"]))
        else:
            raise ValueError("private deployment renderer supports S3 or managed file workspaces")
    if len(local_content) > 1 or (content_pvc and not local_content):
        raise ValueError("a content PVC maps exactly one managed file storage")
    if content_pvc:
        require_name(content_pvc)
    for section, field in (("events", "endpoint"), ("telemetry", "endpoint"), ("delivery", "issuer_url")):
        value = config.get(section, {}).get(field)
        if value:
            dependencies.add(endpoint(value))
    postgres = config.get("state", {}).get("mode") == "postgres"
    if postgres:
        if not postgres_endpoint:
            raise ValueError("PostgreSQL requires its explicit non-secret network endpoint")
        parsed = urllib.parse.urlsplit(postgres_endpoint)
        if (parsed.scheme != "postgresql" or not parsed.hostname or parsed.username is not None
                or parsed.password is not None or parsed.path not in ("", "/")
                or parsed.query or parsed.fragment or any(c.isspace() for c in postgres_endpoint)):
            raise ValueError("PostgreSQL endpoint must be postgresql://host:port without credentials or database")
        if config["state"].get("ca_cert") not in (None, "/run/private-ca/ca.pem"):
            raise ValueError("PostgreSQL CA must use the mounted private CA bundle")
        dependencies.add((parsed.hostname.lower(), parsed.port or 5432))
    elif postgres_endpoint:
        raise ValueError("a PostgreSQL endpoint is only used by postgres state mode")
    mappings = private_cidrs(dependency_cidrs)
    if set(mappings) != {host for host, _ in dependencies}:
        raise ValueError("each dependency hostname needs explicit private CIDRs, with no unused mappings")
    environment = secret_refs(config)
    shared = config.get("state", {}).get("mode") in ("shared_filesystem", "sqlite", "postgres")
    if replication:
        if state_pvc or config["state"].get("root") != "/data/state":
            raise ValueError("replicas require disposable pod state at /data/state, without a state PVC")
    elif shared:
        if not state_pvc or config["state"].get("root") != "/data/state":
            raise ValueError("standalone durable state requires an existing PVC and root /data/state")
        require_name(state_pvc)
    elif state_pvc:
        raise ValueError("a state PVC is only used by shared_filesystem, sqlite or postgres mode")
    config_text = json.dumps(config, sort_keys=True, separators=(",", ":"))
    labels = {"app.kubernetes.io/name": "infimount-hosted"}
    metadata = lambda name: {"name": name, "namespace": namespace}
    volumes = [
        {"name": "config", "configMap": {"name": "infimount-hosted-config"}},
        {"name": "private-ca", "configMap": {"name": "infimount-hosted-ca"}},
        {"name": "credentials", "secret": {"secretName": secret_name, "defaultMode": 0o440}},
        {"name": "scratch", "emptyDir": {"sizeLimit": "2Gi"}},
    ]
    mounts = [
        {"name": "config", "mountPath": "/run/infimount", "readOnly": True},
        {"name": "private-ca", "mountPath": "/run/private-ca", "readOnly": True},
        {"name": "credentials", "mountPath": "/run/secrets/infimount", "readOnly": True},
        {"name": "scratch", "mountPath": "/tmp"},
    ]
    if shared:
        volumes.append({"name": "state", **({"emptyDir": {}} if replication else
                       {"persistentVolumeClaim": {"claimName": state_pvc}})})
        mounts.append({"name": "state", "mountPath": "/data/state", "subPath": "infimount"})
    if local_content:
        volumes.append({"name": "content", "persistentVolumeClaim": {"claimName": content_pvc}})
        mounts.append({"name": "content", "mountPath": "/data/content", "subPath": "infimount-managed"})
    probe = {"httpGet": {"path": "/health/live", "port": "http", "httpHeaders": [{"name": "Host", "value": probe_host}]},
             "timeoutSeconds": 3, "periodSeconds": 10}
    ready_probe = json.loads(json.dumps(probe))
    ready_probe["httpGet"]["path"] = "/health/ready"
    env = [{"name": "SSL_CERT_FILE", "value": "/run/private-ca/ca.pem"},
           {"name": "AWS_EC2_METADATA_DISABLED", "value": "true"}]
    env.extend({"name": name, "valueFrom": {"secretKeyRef": {"name": secret_name, "key": name}}}
               for name in sorted(environment))
    container = {
        "name": "storage", "image": image, "imagePullPolicy": "IfNotPresent",
        "args": ["serve", "--config", "/run/infimount/hosted.json"],
        "env": env, "ports": [{"name": "http", "containerPort": 8080}],
        "securityContext": {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                            "capabilities": {"drop": ["ALL"]}},
        "resources": {"requests": {"cpu": "250m", "memory": "256Mi", "ephemeral-storage": "1Gi"},
                      "limits": {"cpu": "2", "memory": "1Gi", "ephemeral-storage": "3Gi"}},
        "volumeMounts": mounts, "livenessProbe": probe, "readinessProbe": ready_probe,
        "startupProbe": {**probe, "failureThreshold": 30, "periodSeconds": 5},
    }
    ingress = {"from": [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": ingress_namespace}},
                         "podSelector": {"matchLabels": dict(ingress_labels)}}],
               "ports": [{"protocol": "TCP", "port": 8080}]}
    egress = [{"to": [{"namespaceSelector": {"matchLabels": {"kubernetes.io/metadata.name": dns_namespace}},
                       "podSelector": {"matchLabels": dict(dns_labels or {"k8s-app": "kube-dns"})}}],
               "ports": [{"protocol": protocol, "port": 53} for protocol in ("UDP", "TCP")]}]
    for host, port in sorted(dependencies):
        egress.append({"to": [{"ipBlock": {"cidr": cidr}} for cidr in sorted(mappings[host])],
                       "ports": [{"protocol": "TCP", "port": port}]})
    items = [
        {"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": namespace, "labels": {
            "pod-security.kubernetes.io/enforce": "restricted",
            "pod-security.kubernetes.io/audit": "restricted",
            "pod-security.kubernetes.io/warn": "restricted"}}},
        {"apiVersion": "v1", "kind": "ConfigMap", "metadata": metadata("infimount-hosted-config"),
         "data": {"hosted.json": config_text}},
        {"apiVersion": "v1", "kind": "ConfigMap", "metadata": metadata("infimount-hosted-ca"),
         "data": {"ca.pem": ca_bundle}},
        {"apiVersion": "apps/v1", "kind": "Deployment", "metadata": metadata("infimount-hosted"),
         "spec": {"replicas": replicas, "selector": {"matchLabels": labels},
                  "strategy": ({"type": "RollingUpdate", "rollingUpdate": {"maxSurge": 1, "maxUnavailable": 0}}
                               if replication else {"type": "Recreate"}),
                  "template": {"metadata": {"labels": labels, "annotations": {
                      "infimount.io/config-sha256": hashlib.sha256(config_text.encode()).hexdigest(),
                      "infimount.io/ca-sha256": hashlib.sha256(ca_bundle.encode()).hexdigest()}},
                      "spec": {"automountServiceAccountToken": False, "terminationGracePeriodSeconds": 90,
                               "imagePullSecrets": [{"name": image_pull_secret}],
                               "securityContext": {"runAsNonRoot": True, "runAsUser": 65532, "runAsGroup": 65532,
                                                   "fsGroup": 65532, "fsGroupChangePolicy": "OnRootMismatch",
                                                   "seccompProfile": {"type": "RuntimeDefault"}},
                               "containers": [container], "volumes": volumes}}}},
        {"apiVersion": "v1", "kind": "Service", "metadata": metadata("infimount-hosted"),
         "spec": {"type": "ClusterIP", "selector": labels,
                  "ports": [{"name": "http", "port": 8080, "targetPort": "http"}]}},
        {"apiVersion": "networking.k8s.io/v1", "kind": "NetworkPolicy", "metadata": metadata("infimount-hosted-boundary"),
         "spec": {"podSelector": {"matchLabels": labels}, "policyTypes": ["Ingress", "Egress"],
                  "ingress": [ingress], "egress": egress}},
    ]
    if shared:
        # The PVC root belongs to fsGroup. A private child keeps the service's
        # manifest and stage files mode0700/0600. OnRootMismatch avoids a later
        # replica recursively widening those permissions when mounting it.
        items[3]["spec"]["template"]["spec"]["initContainers"] = [{
            "name": "prepare-state", "image": image, "imagePullPolicy": "IfNotPresent",
            "command": ["/bin/sh", "-ec", "umask 077; test ! -L /data/pvc/infimount; mkdir -p /data/pvc/infimount; chmod 0700 /data/pvc/infimount"],
            "securityContext": {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                                "capabilities": {"drop": ["ALL"]}},
            "volumeMounts": [{"name": "state", "mountPath": "/data/pvc"}],
            "resources": {"requests": {"cpu": "10m", "memory": "16Mi"},
                          "limits": {"cpu": "100m", "memory": "32Mi"}},
        }]
    if local_content:
        items[3]["spec"]["template"]["spec"].setdefault("initContainers", []).append({
            "name": "prepare-content", "image": image, "imagePullPolicy": "IfNotPresent",
            "command": ["/bin/sh", "-ec", "umask 077; test ! -L /data/pvc/infimount-managed; mkdir -p /data/pvc/infimount-managed; chmod 0700 /data/pvc/infimount-managed"],
            "securityContext": {"allowPrivilegeEscalation": False, "readOnlyRootFilesystem": True,
                                "capabilities": {"drop": ["ALL"]}},
            "volumeMounts": [{"name": "content", "mountPath": "/data/pvc"}],
            "resources": {"requests": {"cpu": "10m", "memory": "16Mi"},
                          "limits": {"cpu": "100m", "memory": "32Mi"}},
        })
    return {"apiVersion": "v1", "kind": "List", "items": items}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--binary", type=Path, required=True, help="qualified production binary used for offline config validation")
    parser.add_argument("--image", required=True)
    parser.add_argument("--ca-bundle", type=Path, required=True)
    parser.add_argument("--namespace", default="infimount-hosted")
    parser.add_argument("--secret-name", required=True)
    parser.add_argument("--image-pull-secret", required=True)
    parser.add_argument("--ingress-namespace", required=True)
    parser.add_argument("--ingress-label", action="append", type=label_pair, required=True)
    parser.add_argument("--dependency", action="append", required=True, help="exact dependency hostname=private-CIDR, repeat for every issuer/S3/webhook/collector host")
    parser.add_argument("--replicas", type=int, default=1, help="multiple replicas require the replicated PostgreSQL workspace profile")
    parser.add_argument("--state-pvc")
    parser.add_argument("--content-pvc", help="shared managed content volume mounted at /data/content")
    parser.add_argument("--postgres-endpoint", help="non-secret postgresql://host:port for explicit database egress")
    parser.add_argument("--dns-namespace", default="kube-system")
    parser.add_argument("--dns-label", action="append", type=label_pair)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        if args.config.stat().st_size > 1024 * 1024 or args.ca_bundle.stat().st_size > 1024 * 1024:
            raise ValueError("configuration or CA input is oversized")
        subprocess.run([str(args.binary.resolve()), "check", "--config", str(args.config.resolve())],
                       check=True, timeout=10, stdout=subprocess.DEVNULL)
        result = render(json.loads(args.config.read_text()), args.ca_bundle.read_text(), image=args.image,
                        namespace=args.namespace, secret_name=args.secret_name, image_pull_secret=args.image_pull_secret,
                        ingress_namespace=args.ingress_namespace, ingress_labels=args.ingress_label,
                        dependency_cidrs=args.dependency, replicas=args.replicas, state_pvc=args.state_pvc,
                        dns_namespace=args.dns_namespace, dns_labels=args.dns_label, postgres_endpoint=args.postgres_endpoint, content_pvc=args.content_pvc)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(result, indent=2) + "\n")
    except (OSError, ValueError, KeyError, subprocess.SubprocessError, ssl.SSLError) as error:
        parser.exit(2, f"Private deployment was not rendered: {type(error).__name__}. Check the required configuration and explicit private dependency mappings.\n")
    print(f"Rendered {len(result['items'])} Kubernetes resources. No cluster changes made.")


if __name__ == "__main__":
    main()
