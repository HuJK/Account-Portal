#!/bin/bash
# Installs the Account Portal agent and the portal_nfs kernel module on a compute node
# running Ubuntu 22.04 or 24.04 (DESIGN §6.1, §10.7). The portal serves this file at
# /install/node.sh; the 機器 token page shows the whole command.
#
#   curl -fsS https://portal/install/node.sh | sudo bash -s -- --server https://portal [options]
#
#   --server URL       the portal (required)
#   --ca FILE          trust this CA for the portal (a portal with its own CA, e.g. Caddy `tls internal`)
#   --token-file FILE  the machine token; without it the token is asked for on the terminal
#   --no-kmod          leave the kernel module out
#   --provision        this node also creates, corrects and archives the volumes' directories
#                      (the NAS has to keep root for it). Not needed: the machine installed
#                      with --jobs does that.
#   --jobs             this machine does the portal's work on the NAS instead (DESIGN §10.8):
#                      creates the volumes' directories at once, moves old directories in and
#                      repairs group and modes. No accounts, ssh keys or kernel module are set
#                      up. It mounts the shares the portal lists as mount points by itself
#                      (the NAS has to keep root for this machine). Meant for the portal's host.
#   --yes              start syncing after the dry run without asking
#
# Running it again upgrades the agent and the module and keeps the configuration and token.
set -euo pipefail

SERVER=""
CA=""
TOKEN_FILE=""
KMOD=1
PROVISION=false
JOBS=0
YES=0

# Whether there is a terminal to ask on: /dev/tty can look readable and still not open when
# the script runs without a controlling terminal (ssh without -t, a pipe from automation).
have_tty() { { : </dev/tty; } 2>/dev/null; }

say() { printf '\033[1m==> %s\033[0m\n' "$*"; }
warn() { printf '\033[33m警告：%s\033[0m\n' "$*" >&2; }
die() { printf '\033[31m錯誤：%s\033[0m\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
	case $1 in
	--server) SERVER=${2:?--server needs a URL}; shift ;;
	--ca) CA=${2:?--ca needs a file}; shift ;;
	--token-file) TOKEN_FILE=${2:?--token-file needs a file}; shift ;;
	--no-kmod) KMOD=0 ;;
	--provision) PROVISION=true ;;
	--jobs) JOBS=1; KMOD=0; PROVISION=true ;;
	--yes) YES=1 ;;
	-h | --help) sed -n '2,21p' "$0" 2>/dev/null || true; exit 0 ;;
	*) die "不認得的參數 $1" ;;
	esac
	shift
done

[ "$(id -u)" = 0 ] || die "要用 root 執行（sudo bash -s -- ...）"
[ -n "$SERVER" ] || die "缺少 --server，例如 --server https://portal.example.edu"
SERVER=${SERVER%/}
case $SERVER in https://* | http://*) ;; *) die "--server 要以 https:// 開頭" ;; esac
[ "$(uname -m)" = x86_64 ] || die "目前只提供 x86_64 的 agent，這台是 $(uname -m)"
command -v systemctl >/dev/null || die "需要 systemd"
. /etc/os-release
if [ "$JOBS" = 1 ]; then
	: # only the static agent and a systemd unit: any distribution will do
elif [ "${ID:-}" != ubuntu ] || { [ "${VERSION_ID:-}" != 22.04 ] && [ "${VERSION_ID:-}" != 24.04 ]; }; then
	warn "這個腳本是給 Ubuntu 22.04 / 24.04 的，這台是 ${PRETTY_NAME:-未知}；繼續，但沒有測試過"
fi
if [ -n "$CA" ]; then
	[ -s "$CA" ] || die "找不到 CA 檔 $CA"
	grep -q 'BEGIN CERTIFICATE' "$CA" || die "$CA 不是 PEM 格式的憑證"
fi

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
fetch() { # fetch <path under the server> <output file>
	local args=(-fsS --retry 3 -o "$2")
	[ -n "$CA" ] && args+=(--cacert "$CA")
	curl "${args[@]}" "$SERVER$1" || die "下載 $SERVER$1 失敗"
}
verify() { # verify <name> <file>: against the server's SHA256SUMS
	local want
	want=$(awk -v n="$1" '$2 == n { print $1 }' "$WORK/SHA256SUMS")
	[ -n "$want" ] || die "portal 沒有提供 $1（管理員要把它放進 portal 的下載目錄）"
	echo "$want  $2" | sha256sum -c --quiet - || die "$1 的檢查碼不符"
}

say "連線到 $SERVER"
fetch /install/SHA256SUMS "$WORK/SHA256SUMS"

# ---- agent ---------------------------------------------------------------------------------
say "安裝 portal-agent"
fetch /install/files/portal-agent "$WORK/portal-agent"
verify portal-agent "$WORK/portal-agent"
install -m 0755 "$WORK/portal-agent" /usr/local/bin/portal-agent

install -d -m 0755 /etc/account-agent
CA_LINE="# ca_file = \"/etc/account-agent/ca.pem\""
if [ -n "$CA" ]; then
	# A second run may be pointed at the copy made by the first.
	[ "$(realpath "$CA")" = /etc/account-agent/ca.pem ] || install -m 0644 "$CA" /etc/account-agent/ca.pem
	CA_LINE="ca_file = \"/etc/account-agent/ca.pem\""
fi

if [ -n "$TOKEN_FILE" ]; then
	TOKEN=$(tr -d ' \t\r\n' <"$TOKEN_FILE")
elif [ -s /etc/account-agent/token ]; then
	TOKEN=""
	say "沿用既有的 token（/etc/account-agent/token）"
else
	have_tty || die "沒有終端機可以輸入 token；改用 --token-file"
	printf '貼上這台機器的 token（在 portal 的「機器 token」頁簽發，輸入時不會顯示）：' >/dev/tty
	IFS= read -rs TOKEN </dev/tty
	printf '\n' >/dev/tty
	TOKEN=$(printf '%s' "$TOKEN" | tr -d ' \t\r\n')
	[ -n "$TOKEN" ] || die "沒有輸入 token"
fi
if [ -n "${TOKEN:-}" ]; then
	(umask 077 && printf '%s\n' "$TOKEN" >/etc/account-agent/token)
	chown root:root /etc/account-agent/token
	chmod 0600 /etc/account-agent/token
fi

CONFIG=/etc/account-agent/config.toml
if [ -e "$CONFIG" ]; then
	say "沿用既有的設定檔 $CONFIG"
	grep -q "^server = \"$SERVER\"" "$CONFIG" || warn "$CONFIG 裡的 server 不是 $SERVER，請自己確認"
else
	say "寫入設定檔 $CONFIG"
	cat >"$CONFIG" <<EOF
# Account Portal agent (DESIGN §6.1). Written by the portal's install script; edit freely,
# running the script again keeps this file.
server = "$SERVER"
token_file = "/etc/account-agent/token"
$CA_LINE

# ssh keys go to /etc/ssh/authorized_keys.d/<username>; sshd is set up for it below.
authorized_keys_mode = "central"

# Refuse a snapshot with fewer users than this, so a wiped portal cannot wipe the node.
min_users_guard = 1

# Portal attribute → local groups to try, first one that exists. [] refuses the attribute here.
[host_groups]
docker = ["docker"]
sudo = ["sudo", "wheel"]

[storage]
# Create, correct and archive volume directories through this machine's NFS mounts. For the
# machine that does the portal's work (--jobs); a compute node only uses the volumes.
provision = $PROVISION
# Hand the volume list to the portal_nfs kernel module when it is loaded.
kmod = "auto"
EOF
	chmod 0644 "$CONFIG"
fi

# sshd reads the central key files as well as the user's own. Ubuntu's sshd_config includes
# sshd_config.d/*.conf first, so this line wins; it is written even before sshd is installed.
SSHD_DROPIN=/etc/ssh/sshd_config.d/account-portal.conf
if [ "$JOBS" = 0 ] && grep -q '^authorized_keys_mode = "central"' "$CONFIG"; then
	install -d -m 0755 /etc/ssh/authorized_keys.d /etc/ssh/sshd_config.d
	if [ ! -e "$SSHD_DROPIN" ]; then
		say "設定 sshd 讀取 /etc/ssh/authorized_keys.d"
		printf '# Account Portal: keys managed by portal-agent (DESIGN §6.1).\nAuthorizedKeysFile .ssh/authorized_keys /etc/ssh/authorized_keys.d/%%u\n' >"$SSHD_DROPIN"
		if ! command -v sshd >/dev/null; then
			warn "這台沒有裝 sshd（openssh-server）；設定已寫好，裝了之後就會生效"
		else
			# 24.04 starts sshd from a socket, so its runtime directory may not exist yet, and
			# `sshd -t` refuses to run without it.
			install -d -m 0755 /run/sshd
			if err=$(sshd -t 2>&1); then
				# A socket-activated sshd reads the file on the next connection; reload the rest.
				systemctl reload ssh 2>/dev/null || systemctl reload sshd 2>/dev/null || true
			else
				rm -f "$SSHD_DROPIN"
				warn "sshd 設定檢查沒過（$err），已還原；ssh key 要自己設定 AuthorizedKeysFile"
			fi
		fi
	fi
fi

# ---- kernel module -------------------------------------------------------------------------
KMOD_STATUS="沒有安裝（--no-kmod）"
if [ "$KMOD" = 1 ]; then
	say "安裝核心模組 portal_nfs（DKMS）"
	KREL=$(uname -r)
	export DEBIAN_FRONTEND=noninteractive
	apt-get -q update >"$WORK/apt.log" 2>&1 || warn "apt-get update 失敗，沿用現有的套件清單"
	if ! apt-get -q -y install dkms make "linux-headers-$KREL" >>"$WORK/apt.log" 2>&1; then
		tail -5 "$WORK/apt.log" >&2
		die "裝不了 dkms 或 linux-headers-$KREL；修好後重跑，或加 --no-kmod 先只裝 agent"
	fi
	# The compiler the kernel was built with, e.g. gcc-12 for 22.04's HWE kernel.
	KCC=$(sed -n 's/^CONFIG_CC_VERSION_TEXT="\([^ ]*\) .*/\1/p' "/lib/modules/$KREL/build/.config" 2>/dev/null || true)
	KCC_PKG=$(printf '%s' "$KCC" | sed -n 's/^.*\(gcc-[0-9][0-9]*\)$/\1/p')
	if [ -n "$KCC_PKG" ] && ! command -v "$KCC" >/dev/null; then
		apt-get -q -y install "$KCC_PKG" >>"$WORK/apt.log" 2>&1 || warn "裝不了 $KCC_PKG，改用預設的編譯器"
	fi

	fetch /install/files/portal_nfs.tar.gz "$WORK/portal_nfs.tar.gz"
	verify portal_nfs.tar.gz "$WORK/portal_nfs.tar.gz"
	mkdir "$WORK/src"
	tar -xzf "$WORK/portal_nfs.tar.gz" -C "$WORK/src"
	SRC=$(dirname "$(find "$WORK/src" -name dkms.conf | head -1)")
	[ -f "$SRC/dkms.conf" ] || die "portal_nfs.tar.gz 裡沒有 dkms.conf"
	NAME=$(sed -n 's/^PACKAGE_NAME="\(.*\)"/\1/p' "$SRC/dkms.conf")
	VER=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"/\1/p' "$SRC/dkms.conf")

	# One version at a time: older ones are removed, the same one is rebuilt from scratch.
	# dkms 2.8 (22.04) prints "name, version, kernel…", dkms 3 (24.04) "name/version, kernel…".
	for old in $(dkms status 2>/dev/null | sed -n "s|^$NAME[/,] *\([^,: ]*\).*|\1|p" | sort -u); do
		dkms remove "$NAME/$old" --all >/dev/null 2>&1 || true
	done
	rm -rf "/usr/src/$NAME-$VER"
	cp -r "$SRC" "/usr/src/$NAME-$VER"
	if dkms add "$NAME/$VER" >"$WORK/dkms.log" 2>&1 &&
		dkms build "$NAME/$VER" -k "$KREL" >>"$WORK/dkms.log" 2>&1 &&
		dkms install "$NAME/$VER" -k "$KREL" >>"$WORK/dkms.log" 2>&1; then
		modprobe -r portal_nfs 2>/dev/null || true
		if modprobe portal_nfs 2>"$WORK/modprobe.log" && [ -e /proc/fs/portal_nfs/nodes ]; then
			echo portal_nfs >/etc/modules-load.d/portal_nfs.conf
			KMOD_STATUS="已載入（$NAME $VER，核心 $KREL；換核心時 DKMS 會自動重編）"
		else
			KMOD_STATUS="編好了但載入失敗：$(cat "$WORK/modprobe.log")"
			KMOD=2
		fi
	else
		tail -20 "$WORK/dkms.log" >&2
		log=$(ls -t /var/lib/dkms/"$NAME"/"$VER"/build/make.log 2>/dev/null | head -1 || true)
		[ -n "$log" ] && tail -20 "$log" >&2
		KMOD_STATUS="編譯失敗（記錄在 /var/lib/dkms/$NAME/$VER/build/make.log）"
		KMOD=2
	fi
	[ "$KMOD" = 2 ] && warn "核心模組：$KMOD_STATUS。agent 照常安裝，沒有模組時它會略過這一步"
fi

# ---- systemd ---------------------------------------------------------------------------------
if [ "$JOBS" = 1 ]; then
	# The portal's work on the NAS, and nothing else: no account sync on this machine.
	# It mounts the portal's mount points itself, which takes the NFS mount helper.
	if ! command -v mount.nfs >/dev/null && [ ! -x /sbin/mount.nfs ] && [ ! -x /usr/sbin/mount.nfs ]; then
		if command -v apt-get >/dev/null; then
			say "安裝 nfs-common（掛載 NAS 用）"
			DEBIAN_FRONTEND=noninteractive apt-get install -y -qq nfs-common >/dev/null || warn "裝不了 nfs-common：請自己安裝，否則掛載點掛不起來"
		else
			warn "這台沒有 mount.nfs：請安裝 nfs-utils / nfs-common，否則掛載點掛不起來"
		fi
	fi
	say "確認連得到 portal，並處理正在等的工作"
	if ! /usr/local/bin/portal-agent jobs --once; then
		die "連不上 portal：看上面的訊息。常見原因是 token 打錯或已撤銷、連不到 portal、或 CA 不對。修好後重跑這個腳本即可"
	fi
	say "安裝並啟動 account-agent-jobs.service"
	fetch /install/account-agent-jobs.service "$WORK/account-agent-jobs.service"
	install -m 0644 "$WORK/account-agent-jobs.service" /etc/systemd/system/
	systemctl daemon-reload
	systemctl enable account-agent-jobs.service >/dev/null
	systemctl restart account-agent-jobs.service
	echo
	say "完成"
	echo "  agent：   /usr/local/bin/portal-agent（設定 $CONFIG）"
	echo "  工作：    account-agent-jobs.service（掛載 portal 列出的掛載點、建立存放區目錄、匯入舊資料夾、修正權限）"
	echo "  掛載：    /mnt/account-portal/<NAS 位址>/<路徑>；portal 的掛載點清單有變動時自動掛上，不會自動卸載"
	echo "  帳號同步：沒有啟用（--jobs 不同步帳號）"
	echo "  記錄：    journalctl -u account-agent-jobs.service"
	exit 0
fi

# ---- code-server-hub ---------------------------------------------------------------------------
# Containers get the GPUs the portal hands out (DESIGN §11.3): the agent writes
# /var/lib/account-agent/gpus.json, this policy reads it. One that is there is left alone.
HUB_STATUS="這台沒有 code-server-hub"
if [ -d /etc/code-server-hub ]; then
	if [ -e /etc/code-server-hub/conf_gpu.py ]; then
		HUB_STATUS="已有 /etc/code-server-hub/conf_gpu.py，沒有動它"
	else
		say "code-server-hub：容器的 GPU 改照 portal 的申請（/etc/code-server-hub/conf_gpu.py）"
		fetch /install/code-server-hub/conf_gpu.py "$WORK/conf_gpu.py"
		install -o root -g root -m 0644 "$WORK/conf_gpu.py" /etc/code-server-hub/conf_gpu.py
		HUB_STATUS="已安裝 /etc/code-server-hub/conf_gpu.py：容器的 GPU 照 portal 的申請"
	fi
fi

say "安裝 systemd 服務（portal 一有變動就同步，另有每 15 分鐘一次的保險）"
fetch /install/account-agent.service "$WORK/account-agent.service"
fetch /install/account-agent.timer "$WORK/account-agent.timer"
fetch /install/account-agent-follow.service "$WORK/account-agent-follow.service"
install -m 0644 "$WORK/account-agent.service" "$WORK/account-agent.timer" "$WORK/account-agent-follow.service" /etc/systemd/system/
systemctl daemon-reload

say "試跑一次（--dry-run，不會改任何東西）"
if ! /usr/local/bin/portal-agent sync --dry-run; then
	die "試跑失敗，什麼都沒改：看上面的 Error。常見原因：token 打錯或已撤銷、連不到 portal、CA 不對，或本機帳號／群組和 portal 同名（上面會一次列出全部）。修好後重跑這個腳本即可"
fi

START=$YES
# Run again on a machine that already syncs: an upgrade. It goes on syncing, with the new
# agent, and at once, which also hands a module that was just reloaded its list again.
if systemctl is-enabled --quiet account-agent-follow.service 2>/dev/null ||
	systemctl is-enabled --quiet account-agent.timer 2>/dev/null; then
	START=1
fi
if [ "$START" = 0 ] && have_tty; then
	printf '上面是這台機器第一次同步會做的變更。要開始同步嗎？[y/N] ' >/dev/tty
	read -r answer </dev/tty || answer=""
	case $answer in y | Y | yes | YES) START=1 ;; esac
fi
if [ "$START" = 1 ]; then
	systemctl enable --now account-agent.timer >/dev/null
	systemctl start account-agent.service || warn "第一次同步失敗：journalctl -u account-agent.service"
	systemctl enable account-agent-follow.service >/dev/null
	systemctl restart account-agent-follow.service
	SYNC_STATUS="已啟用：portal 一有變動約一秒內同步，另每 15 分鐘一次"
else
	SYNC_STATUS="還沒啟用；確認後執行 systemctl enable --now account-agent.timer account-agent-follow.service"
fi

echo
say "完成"
echo "  agent：   /usr/local/bin/portal-agent（設定 $CONFIG）"
echo "  同步：    $SYNC_STATUS"
echo "  核心模組：$KMOD_STATUS"
echo "  GPU：     $HUB_STATUS"
echo "  記錄：    journalctl -u account-agent.service -u account-agent-follow.service"
[ "$KMOD" = 2 ] && exit 3
exit 0
