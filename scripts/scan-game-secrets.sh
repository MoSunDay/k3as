#!/usr/bin/env bash
# Static secret/credential gate for manifests/games/ (TODO 06-2).
# Fails non-zero on any real Secret file, hardcoded password/token/key, or literal sensitive env value.
set -euo pipefail

TARGET="${1:-manifests/games}"
if [[ ! -d "$TARGET" ]]; then
  echo "ERROR: target dir not found: $TARGET" >&2
  exit 2
fi

python3 - "$TARGET" <<'PY'
import pathlib, re, sys, yaml

root = pathlib.Path(sys.argv[1])
errors = []

SENSITIVE_ENV_RE = re.compile(r"(PASSWORD|PASSWD|SECRET|TOKEN|API_KEY|PRIVATE_KEY|SIGNING_KEY|DSN)$", re.I)
HARDCODED_PATTERNS = [
    ("private key block", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----")),
    ("OpenAI/API sk- key", re.compile(r"\bsk-[A-Za-z0-9]{16,}\b")),
    ("credentialed DB URL", re.compile(r"(mysql|postgres|postgresql|redis|mongodb)://[^/\s:@]+:[^/\s@]+@", re.I)),
    ("bearer token literal", re.compile(r"Bearer\s+[A-Za-z0-9._-]{16,}", re.I)),
]
PLACEHOLDER_RE = re.compile(r"^REPLACE_WITH_[A-Z0-9_]+$")

for path in sorted(root.rglob("*")):
    if not path.is_file():
        continue
    rel = str(path)
    is_example = path.name.endswith(".example")
    if path.suffix in (".env", ".key", ".pem") and not is_example:
        errors.append(f"{rel}: forbidden secret/key artifact in git tree")
        continue
    if path.name.endswith(".secret.yaml") or path.name.endswith(".secret.yml"):
        errors.append(f"{rel}: non-example Secret file must not be tracked in git")
        continue
    text = path.read_text(encoding="utf-8", errors="replace")
    for label, pat in HARDCODED_PATTERNS:
        if pat.search(text):
            errors.append(f"{rel}: matched forbidden pattern ({label})")
    if path.suffix not in (".yaml", ".yml") and not path.name.endswith(".yaml.example"):
        continue
    try:
        docs = [d for d in yaml.safe_load_all(text) if isinstance(d, dict)]
    except Exception as e:
        errors.append(f"{rel}: invalid YAML ({e})")
        continue
    for doc in docs:
        kind = doc.get("kind", "")
        if kind == "Secret":
            if not is_example:
                errors.append(f"{rel}: kind=Secret is forbidden unless file ends with .example")
            else:
                if doc.get("data"):
                    errors.append(f"{rel}: .example Secret must use stringData with REPLACE_WITH_* placeholders, not base64 data")
                for k, v in (doc.get("stringData") or {}).items():
                    if not isinstance(v, str) or not PLACEHOLDER_RE.match(v):
                        errors.append(f"{rel}: .example Secret key {k!r} must use REPLACE_WITH_* placeholder")
        pod_spec = None
        if kind in ("Deployment", "StatefulSet", "DaemonSet"):
            pod_spec = (doc.get("spec") or {}).get("template", {}).get("spec")
        elif kind == "Pod":
            pod_spec = doc.get("spec")
        if isinstance(pod_spec, dict):
            for c in pod_spec.get("containers") or []:
                for env in c.get("env") or []:
                    ename = str(env.get("name") or "")
                    if SENSITIVE_ENV_RE.search(ename) and "value" in env:
                        errors.append(
                            f"{rel}: sensitive env {ename!r} in container {c.get('name')!r} uses literal value (must use secretKeyRef or envFrom.secretRef)"
                        )

if errors:
    for err in errors:
        print(f"SECRET-GATE FAIL: {err}", file=sys.stderr)
    sys.exit(1)

print(f"SECRET-GATE PASS: {root} (0 sensitive findings)")
PY
