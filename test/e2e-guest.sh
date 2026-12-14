#!/bin/sh
# Runs inside the guest started by test/e2e-vm.sh (busybox ash, as root).
#
# One machine plays three parts: the portal, the NAS (an NFS export of /srv/exp) and a
# compute node that has mounted it and runs the agent against the real /etc.

API=http://127.0.0.1:8080/api/v1
NODES=/proc/fs/portal_nfs/nodes
PASS=0
FAIL=0
ok() { PASS=$((PASS + 1)); echo "ok   $*"; }
bad() { FAIL=$((FAIL + 1)); echo "FAIL $*"; }
yes() { n=$1; shift; if "$@" >/tmp/out 2>&1; then ok "$n"; else bad "$n: $(head -c 300 /tmp/out)"; fi; }
no() { n=$1; shift; if "$@" >/tmp/out 2>&1; then bad "$n: unexpectedly succeeded"; else ok "$n"; fi; }
eq() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }
has() { if grep -qF -- "$3" "$2"; then ok "$1"; else bad "$1: '$3' not in $2"; fi; }
hasnt() { if grep -qF -- "$3" "$2"; then bad "$1: '$3' is in $2"; else ok "$1"; fi; }

# api METHOD PATH [JSON], as $TOKEN
api() {
	if [ -n "${3:-}" ]; then
		curl -sS --fail-with-body -X "$1" "$API$2" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d "$3"
	else
		curl -sS --fail-with-body -X "$1" "$API$2" -H "Authorization: Bearer $TOKEN"
	fi
}
login() { curl -sS --fail-with-body -X POST "$API/auth/login" -H 'Content-Type: application/json' -d "{\"login\":\"$1\",\"password\":\"$2\"}" | jq -r .token; }
# as USER COMMAND: with the uid, gid and groups the node's own files give that user
as() { u=$1; shift; setpriv-full --reuid "$u" --regid "$u" --init-groups -- sh -c "$*"; }
# What the NAS has on disk, bypassing the client and its caches.
srv() { stat -c '%u:%g %a' "/srv/exp/Storage/$1" 2>&1; }
agent() { portal-agent sync "$@" >/tmp/agent.out 2>&1; }

echo "== starting the NAS"
mkdir -p /srv/exp/Storage /var/lib/nfs/v4recovery /var/lib/nfs/rpc_pipefs /var/lib/nfs/sm /mnt/storage /mnt/v3
chmod 755 /srv/exp /srv/exp/Storage
touch /var/lib/nfs/etab /var/lib/nfs/rmtab
# The export keeps root for the node: that is what lets the agent set directories up (§10.5).
echo '/srv/exp 127.0.0.1(rw,sync,no_subtree_check,no_root_squash,fsid=1,sec=sys)' >/etc/exports
printf 'passwd: files\ngroup: files\nhosts: files\n' >/etc/nsswitch.conf
mount -t nfsd nfsd /proc/fs/nfsd
echo 10 >/proc/fs/nfsd/nfsv4gracetime
echo 10 >/proc/fs/nfsd/nfsv4leasetime
rpcbind
exportfs -a
rpc.nfsd 8
rpc.mountd
sleep 11 # let the NFSv4 grace period run out
yes "the node mounts the storage over NFSv4.2" mount -t nfs -o vers=4.2 127.0.0.1:/srv/exp/Storage /mnt/storage
yes "and once more over NFSv3" mount -t nfs -o vers=3,nolock 127.0.0.1:/srv/exp/Storage /mnt/v3

echo "== starting the portal"
export PORTAL_DB=/tmp/portal.db PORTAL_LISTEN=127.0.0.1:8080
PORTAL_ADMIN_PASSWORD=root-password portal-server admin root
portal-server serve 2>/tmp/server.log &
for _ in $(seq 100); do curl -s -o /dev/null http://127.0.0.1:8080/healthz && break; sleep 0.1; done
TOKEN=$(login root root-password)
ROOT_TOKEN=$TOKEN

echo "== a team; alice is in 21 groups, the project is the last of them"
ORG=$(api POST /orgs '{"name":"ntu"}' | jq .id)
TEAM=$(api POST /orgs/$ORG/teams '{"name":"nlplab","uid_ranges":[[5000,5999]],"gid_ranges":[[6500,6599]]}' | jq .id)
KEY='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIE2eGuestTestKeyAAAAAAAAAAAAAAAAAAAAAAAAAAAA alice@laptop'
ALICE=$(api POST /teams/$TEAM/users '{"username":"alice","student_id":"5000","password":"alice-password","full_name":"Alice Wang","new_account":{"login":"alice"}}' | jq .id)
BOB=$(api POST /teams/$TEAM/users '{"username":"bob","student_id":"5001","password":"bob-password","new_account":{"login":"bob"}}' | jq .id)
api POST /teams/$TEAM/users '{"username":"carol","student_id":"5002"}' >/dev/null
api POST /teams/$TEAM/users/$ALICE/ssh-keys "{\"key\":\"$KEY\"}" >/dev/null
# Twenty groups first, so they get the lower gids: the kernel sorts a user's groups and
# NFS carries the first sixteen. The project, created after them, is never among those.
for n in $(seq -w 1 20); do
	G=$(api POST /teams/$TEAM/groups "{\"name\":\"course$n\"}" | jq .id)
	api PUT /groups/$G/members '{"users":["alice"]}' >/dev/null
done
STORAGE=$(api POST /teams/$TEAM/storages '{"name":"nas","nfs_host":"127.0.0.1","nfs_path":"/srv/exp/Storage"}' | jq .id)
MACHINE=$(api POST /teams/$TEAM/tokens '{"name":"node01"}' | jq -r .token)
TOKEN=$(login alice alice-password)
PROJECT=$(api POST /teams/$TEAM/groups '{"name":"llm-proj"}')
GROUP=$(echo "$PROJECT" | jq .id)
eq "the project got the gid after the twenty others" "$(echo "$PROJECT" | jq .gid)" 6520
# The admin lays out the partition and lets everybody create below it with the dataset template.
ALICE_TOKEN=$TOKEN
TOKEN=$ROOT_TOKEN
LAB=$(api POST /teams/$TEAM/groups '{"name":"lab-admin"}' | jq .id)
DATASET=$(api POST /storages/$STORAGE/volumes "{\"name\":\"Dataset\",\"group\":$LAB}" | jq '.[0].id')
api PATCH /volumes/$DATASET '{"child_policy":"everyone","child_template":"dataset"}' >/dev/null
TOKEN=$ALICE_TOKEN
VOLS=$(api POST /volumes/$DATASET/children "{\"name\":\"imagenet\",\"group\":$GROUP}")
eq "alice created the volume in the portal" "$(echo "$VOLS" | jq -r '.[0].path')" Dataset/imagenet
PRE=$(echo "$VOLS" | jq '.[2].id')
TOKEN=$ROOT_TOKEN

echo "== the node, without the module"
mkdir -p /etc/account-agent /var/lib
echo 'root:*:19000:0:99999:7:::' >/etc/shadow
chmod 600 /etc/shadow
echo "$MACHINE" >/etc/account-agent/token
chmod 600 /etc/account-agent/token
# This one node also creates the volumes' directories; by default only the jobs machine does.
printf 'server = "http://127.0.0.1:8080"\ntoken_file = "/etc/account-agent/token"\n[storage]\nprovision = true\n' >/etc/account-agent/config.toml
cp /etc/passwd /tmp/passwd.before
yes "the agent runs" agent
has "it says the module is missing" /tmp/agent.out 'portal_nfs is not loaded'
eq "the accounts the node had are untouched" "$(head -n "$(wc -l </tmp/passwd.before)" /etc/passwd)" "$(cat /tmp/passwd.before)"
eq "alice exists on the node" "$(id -u alice 2>&1)" 5000
case " $(id -G alice) " in *" 6520 "*) ok "and is in the project's group" ;; *) bad "alice's groups: $(id -G alice)" ;; esac
eq "she has 22 groups" "$(id -G alice | wc -w)" 22
eq "her ssh key is in place" "$(cat /etc/ssh/authorized_keys.d/alice)" "$KEY"
eq "the agent made the partition on the NAS, for the admins' group" "$(srv Dataset)" "0:6521 3775"
eq "the volume, for the project's group, sticky because it has sub-volumes" "$(srv Dataset/imagenet)" "0:6520 3775"
eq "raw, from the template" "$(srv Dataset/imagenet/raw)" "0:6520 2775"
eq "and preprocessed" "$(srv Dataset/imagenet/preprocessed)" "0:6520 2775"
V=/mnt/storage/Dataset/imagenet
no "stock NFS refuses alice in her own project: its gid is the 21st" as alice "echo x >$V/stock"
yes "carol, who is not in it, may read" as carol "ls $V"
no "but not write" as carol "echo x >$V/carol"

echo "== the node, with the module"
yes "the module loads" insmod /mods/portal_nfs.ko
eq "its list starts empty" "$(cat $NODES)" ""
yes "the agent runs" agent
has "and hands the list over" /tmp/agent.out 'portal_nfs: list replaced, 3 directories'
has "the volume is in the module" $NODES '6520 rw ro 127.0.0.1:/srv/exp/Storage/Dataset/imagenet'
has "raw too" $NODES '6520 ro ro 127.0.0.1:/srv/exp/Storage/Dataset/imagenet/raw'
yes "alice writes in her project" as alice "echo x >$V/data.bin"
eq "the file has the project's group, group may write, others may read" "$(srv Dataset/imagenet/data.bin)" "5000:6520 664"
yes "a directory" as alice "umask 077; mkdir $V/run1"
eq "follows the volume whatever her umask" "$(srv Dataset/imagenet/run1)" "5000:6520 2775"
yes "chmod 600 on a file" as alice "chmod 600 $V/data.bin"
eq "leaves the group and others where the volume puts them" "$(srv Dataset/imagenet/data.bin)" "5000:6520 664"
yes "the same through the NFSv3 mount" as alice "echo x >/mnt/v3/Dataset/imagenet/v3.bin"
eq "with the same result" "$(srv Dataset/imagenet/v3.bin)" "5000:6520 664"
no "raw is read-only for members" as alice "echo x >$V/raw/x"
no "carol still cannot write" as carol "echo x >$V/carol"
yes "and can still read" as carol "cat $V/data.bin"
yes "another run finds nothing to do" agent
has "accounts unchanged" /tmp/agent.out 'accounts: up to date'
hasnt "list unchanged" /tmp/agent.out 'list replaced'

echo "== a sub-volume anybody may ask for"
TOKEN=$(login bob bob-password)
KID=$(api POST /volumes/$PRE/children '{"name":"bob-224px"}' | jq '.[0].id')
TOKEN=$ROOT_TOKEN
yes "the agent runs" agent
eq "bob's directory, for bob's own group" "$(srv Dataset/imagenet/preprocessed/bob-224px)" "0:5001 2775"
eq "its parent became sticky" "$(srv Dataset/imagenet/preprocessed)" "0:6520 3755"
has "it is in the module" $NODES '5001 rw ro 127.0.0.1:/srv/exp/Storage/Dataset/imagenet/preprocessed/bob-224px'
yes "bob writes there" as bob "echo x >$V/preprocessed/bob-224px/out.npy"
eq "under his own group" "$(srv Dataset/imagenet/preprocessed/bob-224px/out.npy)" "5001:5001 664"
yes "alice reads it" as alice "cat $V/preprocessed/bob-224px/out.npy"
no "and cannot write into it" as alice "echo x >$V/preprocessed/bob-224px/alice"
no "bob cannot write next to it" as bob "echo x >$V/preprocessed/bob"

echo "== the module is reloaded, as after a reboot"
yes "unload" rmmod portal_nfs
yes "load" insmod /mods/portal_nfs.ko
no "until the agent runs, alice is locked out again" as alice "echo x >$V/after-reload"
yes "the agent runs" agent
has "the portal had nothing new" /tmp/agent.out 'accounts: up to date'
has "but the list is put back" /tmp/agent.out 'list replaced, 4 directories'
yes "and alice is back" as alice "echo x >$V/after-reload"

echo "== archiving and locking"
api DELETE /volumes/$KID >/dev/null
api PATCH /teams/$TEAM/users/$ALICE '{"locked":true}' >/dev/null
yes "the agent runs" agent
eq "the archived sub-volume is locked on the NAS" "$(srv Dataset/imagenet/preprocessed/bob-224px)" "0:0 0"
eq "with bob's file still in it" "$(cat /srv/exp/Storage/Dataset/imagenet/preprocessed/bob-224px/out.npy)" x
no "bob cannot get in any more" as bob "ls $V/preprocessed/bob-224px"
hasnt "it left the module's list" $NODES bob-224px
grep -q '^alice:!\$y\$.*:7::1:$' /etc/shadow && ok "a locked user is locked and expired in shadow" || bad "shadow: $(grep ^alice /etc/shadow | cut -c1-12)…"
[ ! -e /etc/ssh/authorized_keys.d/alice ] && ok "and has no ssh keys" || bad "a locked user still has keys"

echo "== a revoked token"
ID=$(api GET /teams/$TEAM/tokens | jq '.[0].id')
api DELETE /teams/$TEAM/tokens/$ID >/dev/null
cp /etc/passwd /tmp/passwd.last
no "the agent stops" agent
has "and says why" /tmp/agent.out 'does not accept this machine'
eq "passwd is as it was" "$(cat /etc/passwd)" "$(cat /tmp/passwd.last)"
has "the module keeps its list" $NODES '6520 rw ro 127.0.0.1:/srv/exp/Storage/Dataset/imagenet'

echo "== kernel log"
if dmesg | grep -E 'BUG|WARNING|Oops|rcu.*stall|general protection|refcount_t|use-after-free|Call Trace' >/tmp/klog; then
	bad "the kernel complained: $(head -3 /tmp/klog)"
else
	ok "no kernel warnings"
fi
grep -q 'internal error' /tmp/server.log && bad "the portal logged an internal error: $(cat /tmp/server.log)" || ok "the portal logged no internal error"
umount /mnt/storage /mnt/v3 2>/dev/null
rmmod portal_nfs 2>/dev/null
if [ $FAIL -eq 0 ]; then echo "RESULT: PASS ($PASS checks)"; else echo "RESULT: FAIL ($FAIL of $((PASS + FAIL)) checks)"; fi
