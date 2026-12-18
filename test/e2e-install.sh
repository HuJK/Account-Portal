#!/bin/bash
# Installs a compute node the way the portal's 機器 token page says to, in a stock Ubuntu
# VM, and checks the result (deploy/install-node.sh):
#
#   test/e2e-install.sh <jammy|noble> [ga|hwe]
#
# The host runs portal-server behind a TLS front end with a CA of its own (as
# deploy/make-ip-cert.sh makes), seeds a team with one user and a machine token, and serves the
# downloads from deploy/build-downloads.sh. The guest
#   1. (hwe) installs the HWE kernel and reboots into it,
#   2. fetches the CA, checks its checksum, and pipes /install/node.sh into bash,
#   3. checks: the user exists, sshd reads the central keys, DKMS built and loaded the
#      module, the timer runs; runs the script a second time (an upgrade keeps everything),
#   4. reboots and checks the module and the timer come back.
#
# Needs what kmod/portal_nfs/test/run-distro.sh needs, plus socat and openssl.
set -euo pipefail

REL=${1:?usage: e2e-install.sh <jammy|noble> [ga|hwe]}
FLAVOUR=${2:-ga}
case $REL in jammy) VER=22.04 ;; noble) VER=24.04 ;; *) echo "unknown release $REL" >&2; exit 2 ;; esac
ROOT=$(cd "$(dirname "$0")/.." && pwd)
CACHE=${CACHE:-$HOME/.cache/portal_nfs}
WORK=${WORK:-$(mktemp -d)}
PORT=${PORT:-18131}
TLS_PORT=${TLS_PORT:-18443}
mkdir -p "$CACHE" "$WORK"
echo "== work dir $WORK"

# ---- host: portal behind TLS ------------------------------------------------------------
(cd "$ROOT" && cargo build -q --release -p portal-server)
bash "$ROOT/deploy/build-downloads.sh" "$WORK/downloads" >/dev/null

openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj "/CN=e2e install CA" \
	-keyout "$WORK/ca.key" -out "$WORK/ca.pem" -addext basicConstraints=critical,CA:TRUE 2>/dev/null
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=10.0.2.2" \
	-keyout "$WORK/server.key" -out "$WORK/server.csr" 2>/dev/null
openssl x509 -req -in "$WORK/server.csr" -CA "$WORK/ca.pem" -CAkey "$WORK/ca.key" -CAcreateserial -days 2 \
	-extfile <(printf 'subjectAltName=IP:10.0.2.2\n') -out "$WORK/server.pem" 2>/dev/null
cp "$WORK/ca.pem" "$WORK/downloads/ca.pem"

export PORTAL_DB=$WORK/portal.db PORTAL_DOWNLOADS=$WORK/downloads
PORTAL_ADMIN_PASSWORD=e2e-install-pass "$ROOT/target/release/portal-server" admin root >/dev/null
PORTAL_LISTEN=127.0.0.1:$PORT "$ROOT/target/release/portal-server" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!
socat "OPENSSL-LISTEN:$TLS_PORT,bind=127.0.0.1,reuseaddr,fork,cert=$WORK/server.pem,key=$WORK/server.key,verify=0" \
	"TCP:127.0.0.1:$PORT" 2>"$WORK/socat.log" &
SOCAT_PID=$!
trap 'kill $SERVER_PID $SOCAT_PID 2>/dev/null || true' EXIT
for _ in $(seq 50); do curl -fsS "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1 && break; sleep 0.2; done

API=http://127.0.0.1:$PORT/api/v1
TOK=$(curl -fsS -H 'Content-Type: application/json' -d '{"login":"root","password":"e2e-install-pass"}' "$API/auth/login" |
	python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])')
call() { curl -fsS -H "Authorization: Bearer $TOK" -H 'Content-Type: application/json' "$@"; }
id_of() { python3 -c 'import sys,json;print(json.load(sys.stdin)["id"])'; }
ORG=$(call -d '{"name":"e2e"}' "$API/orgs" | id_of)
TEAM=$(call -d '{"name":"nodes","uid_ranges":[[5000,5999]],"gid_ranges":[[6000,6999]]}' "$API/orgs/$ORG/teams" | id_of)
USER_ID=$(call -d '{"username":"alice","full_name":"Alice","password":"alice-pass-123"}' "$API/teams/$TEAM/users" | id_of)
ssh-keygen -q -t ed25519 -N "" -C e2e-install-key -f "$WORK/alice_key"
KEY=$(cat "$WORK/alice_key.pub")
call -d "{\"key\":\"$KEY\"}" "$API/teams/$TEAM/users/$USER_ID/ssh-keys" >/dev/null
call -d '{"name":"vm-node"}' "$API/teams/$TEAM/tokens" | python3 -c 'import sys,json;print(json.load(sys.stdin)["token"])' >"$WORK/token"
CA_SUM=$(curl -fsS "$API/install" | python3 -c 'import sys,json;print(json.load(sys.stdin)["files"]["ca.pem"]["sha256"])')
echo "== portal up; CA sha256 $CA_SUM"

# ---- guest -------------------------------------------------------------------------------
BASE=https://images.linuxcontainers.org/images/ubuntu/$REL/amd64/cloud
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
qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$DISK" 16G
cp /usr/share/OVMF/OVMF_VARS_4M.fd "$WORK/$REL-vars.fd"

PORTAL=https://10.0.2.2:$TLS_PORT
cat >"$WORK/guest.sh" <<G
#!/bin/bash
cd /opt/pi
LOG=/opt/pi/out.\$\$.log
: >\$LOG
exec >>\$LOG 2>&1
(tail -n +1 -F \$LOG | while IFS= read -r line; do printf '%s\n' "\$line" >/dev/ttyS0; done) &
export DEBIAN_FRONTEND=noninteractive
fail() { echo "RESULT: FAIL (\$*)"; sync; sleep 3; poweroff -f; exit 1; }
check() { if eval "\$2"; then echo "ok \$1"; else echo "FAIL \$1"; FAILED=1; fi; }
FAILED=0

if [ ! -e stage1.done ]; then
	touch stage1.done
	echo "== guest: \$(. /etc/os-release; echo \$PRETTY_NAME), booted on \$(uname -r)"
	if [ "$FLAVOUR" = hwe ]; then
		apt-get -q update >apt.log 2>&1
		apt-get -q -y install linux-image-virtual-hwe-$VER >>apt.log 2>&1 || fail "hwe kernel: \$(tail -3 apt.log)"
		echo "== guest: HWE kernel installed, rebooting"
		sync; sleep 2; reboot; exit 0
	fi
fi

if [ ! -e stage2.done ]; then
	touch stage2.done
	echo "== guest: installing on \$(uname -r)"
	# A compute node has sshd; this cloud image does not.
	apt-get -q update >apt.log 2>&1; apt-get -q -y install openssh-server >>apt.log 2>&1 || fail "openssh-server: \$(tail -3 apt.log)"
	# The command the 機器 token page shows, with --token-file and --yes for a run without a terminal.
	curl -fsSk $PORTAL/install/files/ca.pem -o /tmp/portal-ca.pem &&
		echo "$CA_SUM  /tmp/portal-ca.pem" | sha256sum -c &&
		curl -fsS --cacert /tmp/portal-ca.pem $PORTAL/install/node.sh |
		bash -s -- --server $PORTAL --ca /tmp/portal-ca.pem --token-file /opt/pi/token --yes
	echo "== install exit \${PIPESTATUS[*]}"
	check "alice from the portal" 'getent passwd alice | grep -q ":5000:"'
	check "central ssh key" 'grep -q e2e-install-key /etc/ssh/authorized_keys.d/alice'
	check "sshd reads it" 'sshd -T 2>/dev/null | grep -qi "authorizedkeysfile .*authorized_keys.d/%u"'
	check "dkms installed" 'dkms status 2>/dev/null | grep -q "installed"'
	check "module loaded" 'test -e /proc/fs/portal_nfs/nodes'
	check "loads on boot" 'grep -qx portal_nfs /etc/modules-load.d/portal_nfs.conf'
	check "timer enabled" 'systemctl is-enabled account-agent.timer | grep -q enabled'
	check "a sync ran" 'systemctl show account-agent.service -p Result --value | grep -q success'
	check "token is root 0600" '[ "\$(stat -c %a:%U /etc/account-agent/token)" = 600:root ]'
	echo "== guest: running the installer again"
	curl -fsS --cacert /etc/account-agent/ca.pem $PORTAL/install/node.sh |
		bash -s -- --server $PORTAL --ca /etc/account-agent/ca.pem --yes
	RC=\$?
	check "second run" '[ \$RC = 0 ]'
	check "one dkms version" '[ "\$(dkms status 2>/dev/null | grep -c portal-nfs)" = 1 ]'
	[ \$FAILED = 0 ] || fail "after install"
	echo "== guest: rebooting"
	sync; sleep 2; reboot; exit 0
fi

[ -e done ] && exit 0
touch done
echo "== guest: after reboot, \$(uname -r)"
check "module back after boot" 'test -e /proc/fs/portal_nfs/nodes'
check "timer active" 'systemctl is-active account-agent.timer | grep -q active'
check "alice still there" 'getent passwd alice >/dev/null'
[ \$FAILED = 0 ] && echo "RESULT: PASS" || echo "RESULT: FAIL (after reboot)"
sync; sleep 3; poweroff -f
G

b64() { base64 -w0 "$1"; }
cat >"$WORK/user-data" <<U
#cloud-config
write_files:
  - {path: /opt/pi/token, permissions: '0600', encoding: b64, content: $(b64 "$WORK/token")}
  - {path: /opt/pi/guest.sh, permissions: '0755', encoding: b64, content: $(b64 "$WORK/guest.sh")}
  - path: /etc/systemd/system/pi-test.service
    content: |
      [Unit]
      After=network-online.target
      Wants=network-online.target
      ConditionPathExists=/opt/pi/stage1.done
      [Service]
      Type=oneshot
      ExecStart=/opt/pi/guest.sh
      [Install]
      WantedBy=multi-user.target
runcmd:
  - systemctl enable pi-test.service
  - /opt/pi/guest.sh
U
printf 'instance-id: pi-%s-%s\nlocal-hostname: pi-%s\n' "$REL" "$(date +%s)" "$REL" >"$WORK/meta-data"
cloud-localds "$WORK/seed.img" "$WORK/user-data" "$WORK/meta-data"

echo "== booting Ubuntu $VER ($REL, $FLAVOUR kernel)"
LOG=$WORK/console.log
timeout "${TIMEOUT:-2400}" qemu-system-x86_64 -accel kvm -cpu host -m 4096 -smp 4 -nographic \
	-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd \
	-drive if=pflash,format=raw,file="$WORK/$REL-vars.fd" \
	-device virtio-scsi-pci -drive if=none,id=root,file="$DISK",format=qcow2 -device scsi-hd,drive=root \
	-drive if=virtio,format=raw,file="$WORK/seed.img" \
	-nic user,model=virtio-net-pci </dev/null | tee "$LOG" |
	grep -a --line-buffered -E '^(== |==> |ok |FAIL |RESULT|警告|錯誤|  )' || true

grep -aq '^RESULT: PASS' "$LOG"
