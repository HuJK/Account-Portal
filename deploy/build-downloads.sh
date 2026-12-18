#!/bin/bash
# Builds what the portal hands to compute nodes (deploy/install-node.sh) into one directory:
#   portal-agent        static x86_64 binary (musl), runs on any distribution
#   portal_nfs.tar.gz   the kernel module's source, for DKMS on the node
# Copy them into the server's PORTAL_DOWNLOADS directory, together with ca.pem when the
# portal is reached by address with a certificate from its own CA (deploy/make-ip-cert.sh: its ca.crt).
#
#   deploy/build-downloads.sh [out-dir]     (default target/downloads)
set -euo pipefail
cd "$(dirname "$0")/.."
OUT=${1:-target/downloads}
mkdir -p "$OUT"

# Without musl-tools, the TLS library's C code is compiled with plain gcc (docs/ENGINEERING.md §1).
if ! command -v musl-gcc >/dev/null; then
	export CC_x86_64_unknown_linux_musl=gcc
	export CFLAGS_x86_64_unknown_linux_musl="-U_FORTIFY_SOURCE -D_FORTIFY_SOURCE=0 -fno-stack-protector"
fi
cargo build -q -p portal-agent --release --target x86_64-unknown-linux-musl
install -m 0755 target/x86_64-unknown-linux-musl/release/portal-agent "$OUT/portal-agent"

VER=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"/\1/p' kmod/portal_nfs/dkms.conf)
NAME=$(sed -n 's/^PACKAGE_NAME="\(.*\)"/\1/p' kmod/portal_nfs/dkms.conf)
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 \
	--transform "s|^kmod/portal_nfs|$NAME-$VER|" -czf "$OUT/portal_nfs.tar.gz" \
	kmod/portal_nfs/portal_nfs.c kmod/portal_nfs/Kbuild kmod/portal_nfs/Makefile \
	kmod/portal_nfs/dkms.conf kmod/portal_nfs/README.md
(cd "$OUT" && sha256sum portal-agent portal_nfs.tar.gz)
