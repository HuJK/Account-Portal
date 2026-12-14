#!/bin/bash
# The whole line in a throwaway QEMU guest: portal-server, portal-agent, an NFS server, an
# NFS mount and the portal_nfs kernel module. A user in more groups than NFS carries
# creates a volume in the portal and then works in it on the "node".
#
#   test/e2e-vm.sh [kernel-release]        default: the running kernel
#
# Builds on kmod/portal_nfs/test/run-vm.sh and needs what that needs, plus curl and jq.
# Nothing on the host is loaded or mounted.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
(cd "$ROOT" && cargo build -q -p portal-server -p portal-agent)
BIN=$ROOT/target/debug
export SUITE=$ROOT/test/e2e-guest.sh
export EXTRA_BINS="$BIN/portal-server $BIN/portal-agent $(command -v curl) $(command -v jq)"
exec "$ROOT/kmod/portal_nfs/test/run-vm.sh" "$@"
