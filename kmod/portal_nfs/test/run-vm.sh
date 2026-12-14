#!/bin/bash
# Boots a throwaway QEMU guest on the given kernel, with an NFS server and client inside,
# and runs suite.sh against the module. Nothing on the host is loaded or mounted.
#
#   test/run-vm.sh [kernel-release]        default: the running kernel
#
# SUITE names another script to run in the guest instead of suite.sh, EXTRA_BINS a list of
# programs to put into it along with their shared libraries.
#
# Needs: qemu-system-x86_64, busybox (static), zstd, cpio, kernel headers for the release,
# and the NFS server tools (exportfs, rpc.mountd, rpc.nfsd, rpcbind, mount.nfs). If those
# are not installed, point NFSUTILS at a directory with the Debian packages nfs-common,
# nfs-kernel-server and rpcbind unpacked into it (dpkg -x).
set -euo pipefail

KVER=${1:-$(uname -r)}
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=${SRC:-$(dirname "$HERE")}
WORK=${WORK:-$(mktemp -d)}
NFSUTILS=${NFSUTILS:-}
ROOT=$WORK/root-$KVER
MODDIR=/lib/modules/$KVER

echo "== building portal_nfs for $KVER"
BUILD=$WORK/build-$KVER
rm -rf "$BUILD" "$ROOT"
mkdir -p "$BUILD" "$ROOT"
cp "$SRC"/portal_nfs.c "$SRC"/Kbuild "$SRC"/Makefile "$BUILD"/
make -s -C "$BUILD" KVER="$KVER" >"$BUILD/build.log" 2>&1 || { cat "$BUILD/build.log"; exit 1; }

mkdir -p "$ROOT"/{bin,sbin,lib,lib64,etc,proc,sys,dev,run,tmp,mnt,srv,mods,var/lib/nfs}

copy_bin() { # binary plus the shared libraries it links
	local src=$1 lib
	cp -L "$src" "$ROOT/bin/"
	ldd "$src" | awk '/=> \//{print $3} /^\t\/.* \(/{print $1}' | while read -r lib; do
		mkdir -p "$ROOT$(dirname "$lib")"
		[ -e "$ROOT$lib" ] || cp -L "$lib" "$ROOT$lib"
	done
}
find_tool() {
	local name=$1 p
	for p in ${NFSUTILS:+"$NFSUTILS"/usr/sbin "$NFSUTILS"/sbin} /usr/sbin /sbin /usr/bin; do
		[ -x "$p/$name" ] && { echo "$p/$name"; return; }
	done
	echo "missing tool: $name (see NFSUTILS in this script's header)" >&2
	exit 1
}

cp -L "$(command -v busybox)" "$ROOT/bin/busybox"
for t in rpcbind rpc.mountd rpc.nfsd exportfs mount.nfs setpriv; do copy_bin "$(find_tool $t)"; done
# busybox has an applet of the same name that its shell prefers and that cannot set ids.
mv "$ROOT/bin/setpriv" "$ROOT/bin/setpriv-full"
# More programs for the guest, for suites that need them (test/e2e-vm.sh).
for t in ${EXTRA_BINS:-}; do copy_bin "$t"; done

# Modules in dependency order, as modprobe would load them.
: >"$ROOT/mods/order"
for m in nfsv3 nfsv4 nfsd; do
	modprobe -S "$KVER" --show-depends "$m" | awk '$1=="insmod"{print $2}'
done | awk '!seen[$0]++' | while read -r ko; do
	name=$(basename "${ko%.zst}")
	case $ko in *.zst) zstd -dqf "$ko" -o "$ROOT/mods/$name" ;; *) cp "$ko" "$ROOT/mods/$name" ;; esac
	echo "$name" >>"$ROOT/mods/order"
done
cp "$BUILD/portal_nfs.ko" "$ROOT/mods/"

cp /etc/netconfig /etc/services /etc/protocols /etc/rpc "$ROOT/etc/" 2>/dev/null || true
cat >"$ROOT/etc/passwd" <<P
root:x:0:0:root:/:/bin/sh
_rpc:x:101:65534::/run:/bin/false
statd:x:102:65534::/var/lib/nfs:/bin/false
nobody:x:65534:65534:nobody:/:/bin/false
P
printf 'root:x:0:\nnogroup:x:65534:\n' >"$ROOT/etc/group"
cp "${SUITE:-$HERE/suite.sh}" "$ROOT/suite.sh"

cat >"$ROOT/init" <<'I'
#!/bin/busybox sh
/bin/busybox --install -s /bin
export PATH=/bin:/sbin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
mount -t tmpfs tmpfs /run; mount -t tmpfs tmpfs /tmp; mount -t tmpfs tmpfs /srv
for m in $(cat /mods/order); do insmod /mods/$m || echo "insmod $m failed"; done
ip link set lo up
sh /suite.sh
echo "== guest done"
poweroff -f
I
chmod +x "$ROOT/init"

(cd "$ROOT" && find . | cpio -o -H newc --quiet | gzip -1) >"$WORK/initrd-$KVER.gz"

echo "== booting $KVER"
ACCEL=(-accel tcg)
[ -w /dev/kvm ] && ACCEL=(-accel kvm -cpu host)
timeout 900 qemu-system-x86_64 "${ACCEL[@]}" -m 2048 -smp 4 -nographic -no-reboot \
	-kernel "/boot/vmlinuz-$KVER" -initrd "$WORK/initrd-$KVER.gz" \
	-append "console=ttyS0 rdinit=/init panic=-1 loglevel=4 ${GUEST_ARGS:-}" </dev/null | tee "$WORK/console-$KVER.log" |
	grep -a --line-buffered -E '^(== |ok |FAIL |RESULT|# )|BUG|WARNING|Oops|portal_nfs' || true

grep -aq '^RESULT: PASS' "$WORK/console-$KVER.log"
