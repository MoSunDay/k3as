#!/usr/bin/env bash
# Safely create/update a k3as Secret from a host-local 0600 KEY=VALUE env file (TODO 06-2).
# Never echoes secret values to stdout/stderr or shell logs.
set -euo pipefail

if [[ $# -lt 3 ]]; then
  echo "Usage: $0 <namespace> <secret-name> <env-file-0600> [apiserver-url]" >&2
  exit 2
fi

NS="$1"
NAME="$2"
ENV_FILE="$3"
API="${4:-${INIT_PRO_SERVER:-http://192.168.31.57:6443}}"

if [[ ! -f "$ENV_FILE" ]]; then
  echo "ERROR: env file not found: $ENV_FILE" >&2
  exit 1
fi

MODE="$(stat -c '%a' "$ENV_FILE")"
if [[ "$MODE" != "600" && "$MODE" != "400" ]]; then
  echo "ERROR: refusing to read $ENV_FILE with loose mode $MODE (require 600 or 400)" >&2
  exit 1
fi

python3 - "$NS" "$NAME" "$ENV_FILE" "$API" <<'PY'
import json, sys, urllib.error, urllib.request

ns, name, env_file, api = sys.argv[1:5]
data = {}
with open(env_file, "r", encoding="utf-8") as fh:
    for lineno, raw in enumerate(fh, 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            raise SystemExit(f"ERROR: malformed line {lineno} in env file (expected KEY=VALUE)")
        k, v = line.split("=", 1)
        k = k.strip()
        if not k or any(c.isspace() for c in k):
            raise SystemExit(f"ERROR: invalid env key on line {lineno}")
        if len(v) >= 2 and v[0] == v[-1] and v[0] in ("'", '"'):
            v = v[1:-1]
        # k3as kubelet (env.rs + volumes.rs) projects Secret.data as plain strings (never base64)
        data[k] = v

if not data:
    raise SystemExit("ERROR: env file contains zero keys")

payload = {
    "apiVersion": "v1",
    "kind": "Secret",
    "metadata": {"name": name, "namespace": ns, "labels": {"app.kubernetes.io/part-of": "k3as-games"}},
    "type": "Opaque",
    "data": data,
}

def call(method, url):
    req = urllib.request.Request(
        url, data=json.dumps(payload).encode(), headers={"Content-Type": "application/json"}, method=method
    )
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status
    except urllib.error.HTTPError as e:
        return e.code

coll = f"{api.rstrip('/')}/api/v1/namespaces/{ns}/secrets"
st = call("POST", coll)
if st == 409:
    st = call("PUT", f"{coll}/{name}")
if st not in (200, 201):
    raise SystemExit(f"ERROR: apiserver returned HTTP {st} for Secret {ns}/{name}")
print(f"OK: Secret {ns}/{name} applied ({len(data)} keys, values redacted)")
PY
