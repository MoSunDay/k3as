#!/usr/bin/env bash
# Stage minimal self-contained CLONE_NEWNET host rootfs for game-mu on node02 (TODO 07-3).
# Keeps /data/mu/mysql55-data and /data/mu/server/muserver outside the rootfs (mounted via host-mounts).
set -euo pipefail

ROOTFS="${1:-/root/k3as-d/node-agent/engine/images/mu-runtime}"
TMP="${ROOTFS}.staging.$$"
trap 'rm -rf "$TMP"' ERR

rm -rf "$TMP"
mkdir -p "$TMP"/{bin,sbin,usr/bin,usr/sbin,usr/lib,usr/lib/jvm,usr/share/zoneinfo/Asia,lib,lib64,etc/ssl,proc,sys,dev,tmp,run,var/log,opt/mu-mysql55/bin,opt/mu-web-server}
mkdir -p "$TMP"/srv/mu/{mysql55-data,mysql55-logs,muserver,gclog-843,gclog-login,gclog-game,web-dist,web-assets,web-uploads,web-logs}
chmod 1777 "$TMP/tmp"

copy_with_deps() {
  local src="$1"
  local dst_rel="${2:-$1}"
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

# Essential POSIX/bash tools for entrypoint wait loops and secret-to-XML rendering
for bin in /bin/bash /bin/dash /bin/cat /bin/chmod /bin/cp /bin/ln /bin/mkdir /bin/rm /bin/sed /bin/sleep /bin/uname /usr/bin/tr /usr/bin/dirname /usr/bin/basename /usr/bin/env /usr/bin/id /usr/bin/timeout; do
  if [[ -e "$bin" ]]; then
    copy_with_deps "$bin" "$bin"
  fi
done
ln -sfn /bin/dash "$TMP/bin/sh"

# Ensure glibc NSS/DNS resolvers + libgcc_s + libstdc++ are present for Java 8 & MySQL 5.5
for pat in "libnss_files.so*" "libnss_dns.so*" "libresolv.so*" "libgcc_s.so*" "libstdc++.so*" "libz.so*" "libaio.so*" "libcrypt.so*"; do
  for f in /lib/x86_64-linux-gnu/$pat /usr/lib/x86_64-linux-gnu/$pat; do
    [[ -e "$f" ]] || continue
    rel="${f#/}"
    mkdir -p "$TMP/$(dirname "$rel")"
    cp -a "$f" "$TMP/$rel" 2>/dev/null || true
  done
done

# Java 8 JRE + config
cp -a /usr/lib/jvm/java-8-openjdk-amd64 "$TMP/usr/lib/jvm/java-8-openjdk-amd64"
if [[ -d /etc/java-8-openjdk ]]; then
  cp -aL /etc/java-8-openjdk "$TMP/etc/java-8-openjdk"
fi
# Ensure all JRE native .so dependencies resolve cleanly
while read -r so; do
  while read -r lib; do
    [[ -n "$lib" && -e "$lib" ]] || continue
    rel="${lib#/}"
    if [[ ! -e "$TMP/$rel" ]]; then
      mkdir -p "$TMP/$(dirname "$rel")"
      cp -aL "$lib" "$TMP/$rel" 2>/dev/null || true
    fi
  done < <(ldd "$so" 2>/dev/null | awk '/=> \//{print $3}')
done < <(find /usr/lib/jvm/java-8-openjdk-amd64/jre/lib/amd64 -maxdepth 2 -name "*.so")

# MySQL 5.5.53 server binary + error messages share dir (zero data files copied!)
copy_with_deps /data/mu/mysql55/bin/mysqld /opt/mu-mysql55/bin/mysqld
cp -a /data/mu/mysql55/share "$TMP/opt/mu-mysql55/share"

# Game static server & MU entrypoint helpers (TODO 07-4)
if [[ -x /usr/local/bin/k3as-game-static ]]; then
  copy_with_deps /usr/local/bin/k3as-game-static /usr/local/bin/k3as-game-static
fi
if [[ -x /usr/local/bin/mu-entrypoint.sh ]]; then
  mkdir -p "$TMP/usr/local/bin"
  install -m 0755 /usr/local/bin/mu-entrypoint.sh "$TMP/usr/local/bin/mu-entrypoint.sh"
fi

# MU Rust web server binary (ready for TODO 07-4 co-location in game-mu)
if [[ -x /opt/mu-web-server/mu-web-server ]]; then
  copy_with_deps /opt/mu-web-server/mu-web-server /opt/mu-web-server/mu-web-server
fi

# Minimal /etc & timezone (Asia/Shanghai)
cat <<'ETC' > "$TMP/etc/passwd"
root:x:0:0:root:/root:/bin/sh
www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin
nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin
ETC
cat <<'ETC' > "$TMP/etc/group"
root:x:0:
www-data:x:33:
nogroup:x:65534:
ETC
cat <<'ETC' > "$TMP/etc/hosts"
127.0.0.1 localhost
::1 localhost
ETC
cat <<'ETC' > "$TMP/etc/nsswitch.conf"
passwd: files
group: files
hosts: files dns
ETC
cp -a /etc/resolv.conf "$TMP/etc/resolv.conf" 2>/dev/null || printf "nameserver 127.0.0.1\n" > "$TMP/etc/resolv.conf"
cp -aL /usr/share/zoneinfo/Asia/Shanghai "$TMP/usr/share/zoneinfo/Asia/Shanghai"
ln -sfn /usr/share/zoneinfo/Asia/Shanghai "$TMP/etc/localtime"
printf "Asia/Shanghai\n" > "$TMP/etc/timezone"
if [[ -d /etc/ssl/certs ]]; then
  cp -aL /etc/ssl/certs "$TMP/etc/ssl/certs"
fi

# Build ld.so.cache inside rootfs (covers glibc + Java 8 jli/server libs)
cat <<LD > "$TMP/etc/ld.so.conf"
/lib/x86_64-linux-gnu
/usr/lib/x86_64-linux-gnu
/usr/lib/jvm/java-8-openjdk-amd64/jre/lib/amd64/jli
/usr/lib/jvm/java-8-openjdk-amd64/jre/lib/amd64/server
LD
ldconfig -r "$TMP"

# Smoke-test chroot execution BEFORE publishing atomically
chroot "$TMP" /usr/lib/jvm/java-8-openjdk-amd64/bin/java -version 2>&1 | head -n 2
chroot "$TMP" /opt/mu-mysql55/bin/mysqld --version
chroot "$TMP" /bin/bash -c "echo BASH_CHROOT_OK"

rm -rf "$ROOTFS"
mv "$TMP" "$ROOTFS"
echo "STAGED_OK: $ROOTFS ($(du -sh "$ROOTFS" | awk '{print $1}'))"
