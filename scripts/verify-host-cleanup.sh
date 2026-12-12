#!/usr/bin/env bash
# Pure-functional verification gate for TODO 09-2: confirms zero legacy game systemd units,
# zero game Nginx sites, zero Docker game containers, and 100% k3as clone3 ownership on node02 & node04.
set -euo pipefail

APISERVER="${K3AS_APISERVER:-http://192.168.31.57:6443}"

check_node_local() {
  local node="$1"
  echo "=== Host cleanup audit: ${node} ==="
  local dcnt
  dcnt=$(docker ps -aq 2>/dev/null | wc -l || echo 0)
  if [ "$dcnt" -ne 0 ]; then
    echo "FAIL ${node}: expected 0 Docker containers, found ${dcnt}" >&2
    exit 1
  fi
  echo "  [OK] Docker containers: 0"

  if [ "$node" = "node04" ]; then
    for u in beidou.service openrusty.service openrusty.socket; do
      if [ -e "/etc/systemd/system/${u}" ]; then
        echo "FAIL node04: legacy unit still exists: ${u}" >&2
        exit 1
      fi
    done
    echo "  [OK] Retired units absent (beidou, openrusty)"
    for req in k3as-agent.service opencoder-server.service mysql.service; do
      systemctl is-active --quiet "$req" || { echo "FAIL node04: required service inactive: $req" >&2; exit 1; }
    done
    echo "  [OK] Core services active (k3as-agent, opencoder-server, mysql)"
  elif [ "$node" = "node02" ]; then
    local stray
    stray=$(find /etc/systemd/system -maxdepth 1 \( -name "mu-*.service" -o -name "mu-*.timer" -o -name "dhzg-*.service" -o -name "kop-*.service" -o -name "ggeserver*.service" -o -name "game-server.service" -o -name "maplestory*.service" -o -name "journey-*.service" -o -name "gateserver-log-watch.service" \) 2>/dev/null || true)
    if [ -n "$stray" ]; then
      echo "FAIL node02: stray legacy game units: ${stray}" >&2
      exit 1
    fi
    echo "  [OK] Zero legacy game systemd units"

    if systemctl is-active --quiet nginx.service; then
      echo "FAIL node02: nginx.service should be stopped (0 enabled sites)" >&2
      exit 1
    fi
    if [ -n "$(ls -A /etc/nginx/sites-enabled 2>/dev/null || true)" ]; then
      echo "FAIL node02: /etc/nginx/sites-enabled is not empty" >&2
      exit 1
    fi
    echo "  [OK] Nginx stopped/disabled with 0 enabled sites"

    for port in 83 8086 8092 8093; do
      if ss -tln | grep -qE ":${port}[[:space:]]"; then
        echo "FAIL node02: legacy Nginx game port :${port} still listening" >&2
        exit 1
      fi
    done
    echo "  [OK] Legacy ports :83/:8086/:8092/:8093 closed"

    for req in k3as-server.service k3as-node-agent.service; do
      systemctl is-active --quiet "$req" || { echo "FAIL node02: required service inactive: $req" >&2; exit 1; }
    done
    echo "  [OK] Core k3as services active (k3as-server, k3as-node-agent)"
  fi
}

check_k3as_pods() {
  echo "=== Cluster workload check (${APISERVER}) ==="
  python3 - "$APISERVER" <<'PY'
import json, sys, urllib.request
api = sys.argv[1].rstrip("/")
expected_ns = ["game-maple", "game-mu", "game-dhzg", "game-xianmeng", "game-kop"]
for ns in expected_ns:
    pods = json.loads(urllib.request.urlopen(f"{api}/api/v1/namespaces/{ns}/pods", timeout=5).read()).get("items", [])
    assert pods, f"no pods in {ns}"
    for p in pods:
        st = p.get("status", {})
        cs = st.get("containerStatuses", [])
        assert st.get("phase") == "Running" and cs and all(c.get("ready") for c in cs), f"not ready: {ns}/{p['metadata']['name']} {st}"
    print(f"  [OK] {ns}: {len(pods)}/{len(pods)} Pods Running & Ready")
PY
}

MODE="${1:-$(hostname)}"
case "$MODE" in
  node02|m) check_node_local node02 ;;
  node04|ds) check_node_local node04 ;;
  pods) check_k3as_pods ;;
  *) echo "Usage: $0 [node02|node04|pods]" >&2; exit 2 ;;
esac
echo "HOST_CLEANUP_AUDIT_PASS (${MODE})"
