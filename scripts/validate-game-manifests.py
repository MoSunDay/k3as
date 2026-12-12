#!/usr/bin/env python3
"""Validate manifests/games/ against k3as clone3 + Router contracts and live k3as apiserver (TODO 06-2)."""

import argparse
import copy
import json
import pathlib
import sys
import urllib.error
import urllib.request
import yaml

ALLOWED_ROUTER_ANNS = {
    "router.init-pro.io/strip-prefix",
    "router.init-pro.io/response-headers",
    "router.init-pro.io/deny-paths",
    "router.init-pro.io/deny-status",
    "router.init-pro.io/ws-idle-timeout",
    "router.init-pro.io/timeout-ms",
}

API_PATHS = {
    ("v1", "Secret"): "/api/v1/namespaces/{ns}/secrets",
    ("v1", "Service"): "/api/v1/namespaces/{ns}/services",
    ("apps/v1", "Deployment"): "/apis/apps/v1/namespaces/{ns}/deployments",
    ("apps/v1", "StatefulSet"): "/apis/apps/v1/namespaces/{ns}/statefulsets",
    ("networking.k8s.io/v1", "Ingress"): "/apis/networking.k8s.io/v1/namespaces/{ns}/ingresses",
}


def validate_host_mounts(raw, vol_mounts, rel, errs):
    seen = set()
    for item in raw.split(","):
        item = item.strip()
        if not item:
            continue
        if "=" not in item:
            errs.append(f"{rel}: host-mounts item {item!r} missing '='")
            continue
        cpath, rest = item.split("=", 1)
        parts = rest.split(":")
        if len(parts) == 1:
            hpath, mode = parts[0], "rw"
        elif len(parts) == 2 and parts[1] in ("ro", "rw"):
            hpath, mode = parts[0], parts[1]
        else:
            errs.append(f"{rel}: host-mounts item {item!r} invalid mode (expected :ro or :rw)")
            continue
        cpath, hpath = cpath.strip(), hpath.strip()
        for label, p in (("container", cpath), ("host", hpath)):
            if not p.startswith("/") or ".." in p.split("/"):
                errs.append(f"{rel}: host-mounts {label} path {p!r} must be absolute without '..'")
        if cpath in seen:
            errs.append(f"{rel}: duplicate host-mounts container path {cpath!r}")
        seen.add(cpath)
        if cpath in vol_mounts:
            errs.append(f"{rel}: host-mounts path {cpath!r} collides with container volumeMounts")


def validate_workload(doc, rel, errs):
    tpl = (doc.get("spec") or {}).get("template") or {}
    anns = (tpl.get("metadata") or {}).get("annotations") or {}
    pspec = tpl.get("spec") or {}

    node = pspec.get("nodeName") or (pspec.get("nodeSelector") or {}).get("kubernetes.io/hostname")
    if node == "node03":
        errs.append(f"{rel}: games MUST NOT schedule onto LLM GPU node03")
    for tol in pspec.get("tolerations") or []:
        if tol.get("key") == "init-pro.io/workload" and tol.get("value") == "llm-inference":
            errs.append(f"{rel}: games MUST NOT tolerate llm-inference taint")

    grace = pspec.get("terminationGracePeriodSeconds")
    if not isinstance(grace, int) or grace < 30:
        errs.append(f"{rel}: terminationGracePeriodSeconds must be >= 30 (got {grace!r})")

    vol_mount_paths = set()
    for c in pspec.get("containers") or []:
        cname = c.get("name", "<unnamed>")
        limits = (c.get("resources") or {}).get("limits") or {}
        if not limits.get("cpu") or not limits.get("memory"):
            errs.append(f"{rel}: container {cname!r} must define resources.limits.cpu and memory")
        if not c.get("readinessProbe") or not c.get("livenessProbe"):
            errs.append(f"{rel}: container {cname!r} must declare both readinessProbe and livenessProbe")
        for vm in c.get("volumeMounts") or []:
            if vm.get("mountPath"):
                vol_mount_paths.add(vm["mountPath"])

    for vol in pspec.get("volumes") or []:
        sec = vol.get("secret")
        if isinstance(sec, dict):
            dm = sec.get("defaultMode")
            if dm is not None and dm != 384:
                errs.append(f"{rel}: secret volume {vol.get('name')!r} defaultMode must be 384 (0600), got {dm!r}")

    if "init-pro.io/host-mounts" in anns:
        validate_host_mounts(str(anns["init-pro.io/host-mounts"]), vol_mount_paths, rel, errs)


def validate_ingress(doc, rel, errs):
    anns = (doc.get("metadata") or {}).get("annotations") or {}
    for k in anns:
        if k.startswith("router.init-pro.io/") and k not in ALLOWED_ROUTER_ANNS:
            errs.append(f"{rel}: unknown router annotation {k!r}")
    if not (doc.get("spec") or {}).get("rules"):
        errs.append(f"{rel}: Ingress must define spec.rules")


def k8s_call(base, method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    hdrs = {"Content-Type": "application/json"} if data is not None else {}
    req = urllib.request.Request(f"{base}{path}", data=data, headers=hdrs, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, r.read().decode("utf-8", "replace")
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode("utf-8", "replace")


def apiserver_validate(api, docs):
    ns = "games-scaffold-validate"
    created = []
    try:
        st, body = k8s_call(api, "POST", "/api/v1/namespaces", {"apiVersion": "v1", "kind": "Namespace", "metadata": {"name": ns}})
        assert st in (200, 201, 409), f"create ns {ns}: {st} {body}"

        # Confirm Q59 fail-closed ?dryRun=All behavior returns 400 Unsupported without writing.
        st_dr, body_dr = k8s_call(api, "POST", f"/api/v1/namespaces/{ns}/services?dryRun=All", {"apiVersion": "v1", "kind": "Service", "metadata": {"name": "dr-check", "namespace": ns}, "spec": {"ports": [{"port": 80}]}})
        assert st_dr == 400 and "Unsupported" in body_dr, f"expected Q59 dryRun=All 400 Unsupported, got {st_dr}: {body_dr}"

        for rel, orig in docs:
            key = (orig.get("apiVersion"), orig.get("kind"))
            if key not in API_PATHS:
                continue
            obj = copy.deepcopy(orig)
            obj.setdefault("metadata", {})["namespace"] = ns
            if key[1] in ("Deployment", "StatefulSet"):
                obj.setdefault("spec", {})["replicas"] = 0
            if key[1] == "Service":
                obj.setdefault("spec", {})["clusterIP"] = "None"
            if key[1] == "Secret" and "stringData" in obj:
                import base64
                obj["data"] = {k: base64.b64encode(str(v).encode()).decode() for k, v in obj.pop("stringData").items()}
            coll = API_PATHS[key].format(ns=ns)
            st, body = k8s_call(api, "POST", coll, obj)
            assert st in (200, 201), f"apiserver rejected {rel} ({key[1]}): HTTP {st} {body}"
            created.append((coll, obj["metadata"]["name"]))
        print(f"APISERVER-VALIDATE PASS: {len(created)} resources accepted cleanly (0 pods spawned, Q59 dryRun=All verified)")
    finally:
        for coll, name in reversed(created):
            k8s_call(api, "DELETE", f"{coll}/{name}")
        k8s_call(api, "DELETE", f"/api/v1/namespaces/{ns}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("target", nargs="?", default="manifests/games")
    ap.add_argument("--apiserver", default=None)
    args = ap.parse_args()

    root = pathlib.Path(args.target)
    errs, docs = [], []
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        if path.suffix not in (".yaml", ".yml") and not path.name.endswith(".yaml.example"):
            continue
        rel = str(path)
        for doc in yaml.safe_load_all(path.read_text(encoding="utf-8")):
            if not isinstance(doc, dict):
                continue
            docs.append((rel, doc))
            kind = doc.get("kind")
            if kind in ("Deployment", "StatefulSet"):
                validate_workload(doc, rel, errs)
            elif kind == "Ingress":
                validate_ingress(doc, rel, errs)

    if errs:
        for e in errs:
            print(f"VALIDATE FAIL: {e}", file=sys.stderr)
        sys.exit(1)
    print(f"STATIC-VALIDATE PASS: {len(docs)} manifests in {root} obey clone3 + Router contract")

    if args.apiserver:
        apiserver_validate(args.apiserver.rstrip("/"), docs)


if __name__ == "__main__":
    main()
