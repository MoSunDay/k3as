#!/usr/bin/env bash
# Stage minimal (~6 MB) CLONE_NEWNET host rootfs for k3as-game-static Pods on node02 (TODO 08-1).
set -euo pipefail

ROOTFS="${1:-/root/k3as-d/node-agent/engine/images/game-static-runtime}"
TMP="${ROOTFS}.staging.$$"
trap 'rm -rf "$TMP"' ERR

rm -rf "$TMP"
mkdir -p "$TMP"/{usr/local/bin,lib,lib64,etc,proc,sys,dev,tmp,run,srv/dhzg/client/export/web,srv/dhzg/client/assets/audio,srv/dhzg/legacy-client/music,srv/kop/web,srv/kop/assets}
chmod 1777 "$TMP/tmp"

copy_with_deps() {
  local src="$1" dst_rel="${2:-$1}"
  dst_rel="${dst_rel#/}"
  mkdir -p "$TMP/$(dirname "$dst_rel")"
  cp -aL "$src" "$TMP/$dst_rel"
  local lib
  while read -r lib; do
    [[ -n "$lib" && -e "$lib" ]] || continue
    local rel="${lib#/}"
    if [[ ! -e "$TMP/$rel" ]]; then
      mkdir -p "$TMP/$(dirname "$rel")"
      cp -aL "$lib" "$TMP/$rel"
    fi
  done < <(ldd "$src" 2>/dev/null | awk '/=> \//{print $3} /^\t\//{print $1}')
}

copy_with_deps /usr/local/bin/k3as-game-static /usr/local/bin/k3as-game-static

printf "root:x:0:0:root:/root:/bin/sh\nnobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin\n" > "$TMP/etc/passwd"
printf "root:x:0:\nnogroup:x:65534:\n" > "$TMP/etc/group"
printf "127.0.0.1 localhost\n::1 localhost\n" > "$TMP/etc/hosts"
printf "/lib/x86_64-linux-gnu\n/usr/lib/x86_64-linux-gnu\n" > "$TMP/etc/ld.so.conf"
ldconfig -r "$TMP"

chroot "$TMP" /usr/local/bin/k3as-game-static --version
rm -rf "$ROOTFS"
mv "$TMP" "$ROOTFS"
echo "STAGED_OK: $ROOTFS ($(du -sh "$ROOTFS" | awk '{print $1}'))"
