#!/bin/bash
# Runs suite.sh inside a stock Ubuntu VM image from images.linuxcontainers.org, on that
# release's HWE kernel: the guest installs the kernel and its headers, reboots into it,
# builds the module with the compiler the kernel was built with, and runs the suite.
#
#   test/run-distro.sh <jammy|noble|resolute>
#
# Needs: qemu-system-x86_64 with KVM, OVMF, qemu-img, cloud-localds, curl. The guest needs
# outbound network access for apt. Images are cached in $CACHE (default ~/.cache/portal_nfs).
set -euo pipefail

REL=${1:?usage: run-distro.sh <jammy|noble|resolute>}
case $REL in jammy) VER=22.04 ;; noble) VER=24.04 ;; resolute) VER=26.04 ;; *) echo "unknown release $REL" >&2; exit 2 ;; esac
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=$(dirname "$HERE")
CACHE=${CACHE:-$HOME/.cache/portal_nfs}
WORK=${WORK:-$(mktemp -d)}
BASE=https://images.linuxcontainers.org/images/ubuntu/$REL/amd64/cloud
mkdir -p "$CACHE" "$WORK"

IMG=$CACHE/$REL.qcow2
if [ ! -s "$IMG" ]; then
	build=$(curl -fsS "$BASE/" | grep -o 'href="[0-9][^"]*/"' | tail -1 | cut -d'"' -f2)
	echo "== downloading $REL image ${build%/}"
	curl -fL --progress-bar -o "$IMG.part" "$BASE/${build}disk.qcow2"
	want=$(curl -fsSL "$BASE/${build}SHA256SUMS" | awk '$2=="disk.qcow2"{print $1}')
	echo "$want  $IMG.part" | sha256sum -c --quiet -
	mv "$IMG.part" "$IMG"
fi

DISK=$WORK/$REL-disk.qcow2
rm -f "$DISK"
qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$DISK" 16G
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$WORK/$REL-vars.fd"

b64() { base64 -w0 "$1"; }
cat >"$WORK/$REL-guest.sh" <<'G'
#!/bin/bash
# stage 1 (first boot): install the HWE kernel and tools, reboot.
# stage 2 (next boot):  build, run the suite, power off.
cd /opt/pn
# The serial console is reopened for every line: the login prompt started on it later hangs
# up whatever was open before.
LOG=/opt/pn/out.$$.log
: >$LOG
exec >>$LOG 2>&1
(tail -n +1 -F $LOG | while IFS= read -r line; do printf '%s\n' "$line" >/dev/ttyS0; done) &
export DEBIAN_FRONTEND=noninteractive
VER=$(. /etc/os-release; echo $VERSION_ID)
fail() { echo "RESULT: FAIL ($*)"; sync; sleep 3; poweroff -f; exit 1; }

if [ ! -e stage1.done ]; then
	echo "== guest: $(. /etc/os-release; echo $PRETTY_NAME), booted on $(uname -r)"
	apt-get -q update >apt.log 2>&1 || fail "apt-get update, see below: $(tail -3 apt.log)"
	flavour=hwe
	if ! apt-get -q -y install linux-image-virtual-hwe-$VER linux-headers-virtual-hwe-$VER >>apt.log 2>&1; then
		# A release has no HWE stack until its second point release.
		flavour=ga
		apt-get -q -y install linux-image-virtual linux-headers-virtual >>apt.log 2>&1 ||
			fail "kernel install: $(tail -3 apt.log)"
	fi
	echo $flavour >flavour
	apt-get -q -y install make nfs-kernel-server kmod util-linux >>apt.log 2>&1 || fail "tools: $(tail -3 apt.log)"
	touch stage1.done
	echo "== guest: kernel packages installed ($flavour), rebooting"
	sync
	sleep 3
	reboot
	exit 0
fi
[ -e done ] && exit 0
touch done

KREL=$(uname -r)
echo "== guest: $(. /etc/os-release; echo $PRETTY_NAME), kernel $KREL ($(cat flavour) stack)"
# Build with the compiler the kernel was built with; the release default may be older.
CC=$(grep -o 'gcc-[0-9]*' /proc/version | head -1)
CC=${CC:-gcc}
command -v $CC >/dev/null || apt-get -q -y install $CC >>apt.log 2>&1 || fail "cannot install $CC"
[ -d /lib/modules/$KREL/build ] || apt-get -q -y install linux-headers-$KREL >>apt.log 2>&1 ||
	fail "no headers for $KREL"
make -C /opt/pn/src KVER=$KREL CC=$CC >build.log 2>&1 || { tail -30 build.log; fail "build"; }
echo "== guest: built with $($CC --version | head -1)"

# Run the suite's own server rather than the packaged units, with the same settings as
# run-vm.sh. Ubuntu turns manage-gids on by default; this test is about the wire groups.
systemctl stop nfs-server nfs-mountd >/dev/null 2>&1
mkdir -p /etc/nfs.conf.d
printf '[mountd]\nmanage-gids=n\n' >/etc/nfs.conf.d/portal-test.conf
mount -t tmpfs tmpfs /srv
dmesg -C
SETPRIV=setpriv KO=/opt/pn/src/portal_nfs.ko sh /opt/pn/suite.sh
echo "== guest done"
sync
sleep 3
poweroff -f
G

cat >"$WORK/$REL-user-data" <<U
#cloud-config
write_files:
  - {path: /opt/pn/src/portal_nfs.c, encoding: b64, content: $(b64 "$SRC/portal_nfs.c")}
  - {path: /opt/pn/src/Kbuild, encoding: b64, content: $(b64 "$SRC/Kbuild")}
  - {path: /opt/pn/src/Makefile, encoding: b64, content: $(b64 "$SRC/Makefile")}
  - {path: /opt/pn/suite.sh, encoding: b64, content: $(b64 "$HERE/suite.sh")}
  - {path: /opt/pn/guest.sh, permissions: '0755', encoding: b64, content: $(b64 "$WORK/$REL-guest.sh")}
  - path: /etc/systemd/system/pn-test.service
    content: |
      [Unit]
      After=network-online.target
      Wants=network-online.target
      ConditionPathExists=/opt/pn/stage1.done
      [Service]
      Type=oneshot
      ExecStart=/opt/pn/guest.sh
      [Install]
      WantedBy=multi-user.target
runcmd:
  - systemctl enable pn-test.service
  - /opt/pn/guest.sh
U
printf 'instance-id: pn-%s-%s\nlocal-hostname: pn-%s\n' "$REL" "$(date +%s)" "$REL" >"$WORK/$REL-meta-data"
cloud-localds "$WORK/$REL-seed.img" "$WORK/$REL-user-data" "$WORK/$REL-meta-data"

echo "== booting Ubuntu $VER ($REL)"
LOG=$WORK/console-$REL.log
timeout "${TIMEOUT:-2400}" qemu-system-x86_64 -accel kvm -cpu host -m 4096 -smp 4 -nographic \
	-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
	-drive if=pflash,format=raw,file="$WORK/$REL-vars.fd" \
	-device virtio-scsi-pci -drive if=none,id=root,file="$DISK",format=qcow2 -device scsi-hd,drive=root \
	-drive if=virtio,format=raw,file="$WORK/$REL-seed.img" \
	-nic user,model=virtio-net-pci </dev/null | tee "$LOG" |
	grep -a --line-buffered -E '^(== |ok |FAIL |RESULT|# )' || true

grep -aq '^RESULT: PASS' "$LOG"
