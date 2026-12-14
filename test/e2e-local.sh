#!/bin/bash
# Server and agent against each other on this machine, in a throwaway directory: a copy of
# passwd / shadow / group stands in for /etc, a plain directory for the NAS, and a plain
# file for the kernel module's list. Nothing outside the directory is touched.
#
#   test/e2e-local.sh
#
# AGENT names another agent binary to test, for instance the static musl build.
#
# Needs root (the agent chowns the volume directories), curl and jq; openssl and python3
# for the TLS part. For the same run against real NFS and the real module, see
# test/e2e-vm.sh.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
WORK=$(mktemp -d)
PORT=${PORT:-18471}
API=http://127.0.0.1:$PORT/api/v1
PASS=0
FAIL=0
SERVER_PID=

cleanup() {
	umount "$WORK/automount/10.0.0.8/pool/DS" 2>/dev/null || true
	[ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null
	chmod -R u+rwx "$WORK" 2>/dev/null
	rm -rf "$WORK"
}
trap cleanup EXIT

ok() { PASS=$((PASS + 1)); echo "ok   $*"; }
bad() { FAIL=$((FAIL + 1)); echo "FAIL $*"; }
eq() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }
has() { if grep -qF -- "$3" "$2"; then ok "$1"; else bad "$1: '$3' not in $2"; fi; }
hasnt() { if grep -qF -- "$3" "$2"; then bad "$1: '$3' is in $2"; else ok "$1"; fi; }

[ "$(id -u)" = 0 ] || { echo "run as root"; exit 1; }
echo "== building"
(cd "$ROOT" && cargo build -q -p portal-server -p portal-agent)
BIN=$ROOT/target/debug
AGENT=${AGENT:-$BIN/portal-agent}

# api METHOD PATH [JSON]   as $TOKEN; prints the response body, fails on an HTTP error
api() {
	local method=$1 path=$2 body=${3:-}
	curl -sS --fail-with-body -X "$method" "$API$path" -H "Authorization: Bearer $TOKEN" \
		${body:+-H 'Content-Type: application/json' -d "$body"}
}
status() { curl -s -o /dev/null -w '%{http_code}' -X "$1" "$API$2" -H "Authorization: Bearer $TOKEN" ${3:+-H 'Content-Type: application/json' -d "$3"}; }
login() { curl -sS --fail-with-body -X POST "$API/auth/login" -H 'Content-Type: application/json' -d "{\"login\":\"$1\",\"password\":\"$2\"}" | jq -r .token; }

echo "== starting the server"
export PORTAL_DB=$WORK/portal.db PORTAL_LISTEN=127.0.0.1:$PORT
PORTAL_ADMIN_PASSWORD=root-password "$BIN/portal-server" admin root 2>/dev/null
"$BIN/portal-server" serve 2>"$WORK/server.log" &
SERVER_PID=$!
for _ in $(seq 50); do curl -s -o /dev/null "http://127.0.0.1:$PORT/healthz" && break; sleep 0.1; done
TOKEN=$(login root root-password)
ROOT_TOKEN=$TOKEN

echo "== a team with users, groups, a storage and a volume"
ORG=$(api POST /orgs '{"name":"ntu"}' | jq .id)
TEAM=$(api POST /orgs/$ORG/teams '{"name":"nlplab","uid_ranges":[[5000,5999]],"gid_ranges":[[6500,6599]]}' | jq .id)
KEY='ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIE2eLocalTestKeyAAAAAAAAAAAAAAAAAAAAAAAAAAAA alice@laptop'
ALICE=$(api POST /teams/$TEAM/users '{"username":"alice","password":"alice-password","full_name":"Alice Wang","student_id":"5000","new_account":{"login":"alice"}}' | jq .id)
BOB=$(api POST /teams/$TEAM/users '{"username":"bob","password":"bob-password","shell":"/bin/zsh","student_id":"5001","new_account":{"login":"bob"}}' | jq .id)
api POST /teams/$TEAM/users/$ALICE/ssh-keys "{\"key\":\"$KEY\"}" >/dev/null
api PUT /teams/$TEAM/users/$ALICE/host-groups '{"host_groups":["docker","sudo"]}' >/dev/null
STORAGE=$(api POST /teams/$TEAM/storages '{"name":"nas07","nfs_host":"10.0.0.7","nfs_path":"/mnt/MainPool/Storage"}' | jq .id)
MACHINE=$(api POST /teams/$TEAM/tokens '{"name":"node01"}' | jq -r .token)
TOKEN=$(login alice alice-password)
GROUP=$(api POST /teams/$TEAM/groups '{"name":"llm-proj"}' | jq .id)
api PUT /groups/$GROUP/members '{"users":["alice","bob"]}' >/dev/null
# The admin lays out the partition and lets everybody create below it with the dataset
# template; alice then creates her project's volume there, and bob his own under preprocessed.
TOKEN=$ROOT_TOKEN
LAB=$(api POST /teams/$TEAM/groups '{"name":"lab-admin"}' | jq .id)
DATASET=$(api POST /storages/$STORAGE/volumes "{\"name\":\"Dataset\",\"group\":$LAB}" | jq '.[0].id')
api PATCH /volumes/$DATASET '{"child_policy":"everyone","child_template":"dataset"}' >/dev/null
TOKEN=$(login alice alice-password)
VOLS=$(api POST /volumes/$DATASET/children "{\"name\":\"imagenet\",\"group\":$GROUP}")
PRE=$(echo "$VOLS" | jq '.[2].id')
TOKEN=$(login bob bob-password)
KID=$(api POST /volumes/$PRE/children '{"name":"bob-224px"}' | jq '.[0].id')
TOKEN=$ROOT_TOKEN

echo "== a node"
NODE=$WORK/node
mkdir -p "$NODE"/{etc,state,nas} "$NODE/etc/account-agent"
cat >"$NODE/etc/passwd" <<P
root:x:0:0:root:/root:/bin/bash
localadmin:x:1000:1000:Local Admin:/home/localadmin:/bin/bash
nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin
P
printf 'root:*:19000:0:99999:7:::\nlocaladmin:$6$salt$hash:19500:0:99999:7:::\n' >"$NODE/etc/shadow"
printf 'root:x:0:\nsudo:x:27:localadmin\ndocker:x:998:\nlocaladmin:x:1000:\n' >"$NODE/etc/group"
printf 'root:*::\nsudo:*::localadmin\ndocker:!::\nlocaladmin:!::\n' >"$NODE/etc/gshadow"
chmod 640 "$NODE/etc/shadow" "$NODE/etc/gshadow"
echo "$MACHINE" >"$NODE/etc/account-agent/token"
chmod 600 "$NODE/etc/account-agent/token"
cp -a "$NODE/etc" "$NODE/etc.orig"
# The "NAS": mounted at $NODE/nas according to this mount table, with nothing in it yet.
echo "90 24 0:52 / $NODE/nas rw - nfs4 nas07:/mnt/MainPool/Storage rw,vers=4.2,addr=10.0.0.7" >"$NODE/mountinfo"
: >"$NODE/kmod-nodes"
cat >"$NODE/config.toml" <<C
server = "http://127.0.0.1:$PORT"
token_file = "$NODE/etc/account-agent/token"

[storage]
provision = true
require_nfs = false

[paths]
etc = "$NODE/etc"
state = "$NODE/state"
authorized_keys = "$NODE/etc/ssh/authorized_keys.d"
mountinfo = "$NODE/mountinfo"
kmod_nodes = "$NODE/kmod-nodes"
C
agent() { ACCOUNT_AGENT_CONFIG=${CONFIG:-$NODE/config.toml} "$AGENT" "$@" >"$WORK/agent.out" 2>&1; }
st() { stat -c '%u:%g %a' "$1" 2>&1; }

echo "== dry run"
agent sync --dry-run && ok "a dry run succeeds" || bad "dry run: $(cat "$WORK/agent.out")"
has "it shows the new account" "$WORK/agent.out" 'passwd: +alice:x:5000:5000:Alice Wang:/home/alice:/bin/bash'
has "it shows the docker membership" "$WORK/agent.out" 'group: +docker:x:998:alice'
hasnt "it shows no hash" "$WORK/agent.out" '$y$'
has "it says what would happen to the volumes" "$WORK/agent.out" '5 would be created'
if diff -r "$NODE/etc" "$NODE/etc.orig" >/dev/null && [ -z "$(find "$NODE/nas" "$NODE/state" -mindepth 1)" ]; then
	ok "and changes nothing"
else
	bad "the dry run wrote something"
fi

echo "== first run"
agent sync && ok "the run succeeds" || bad "run: $(cat "$WORK/agent.out")"
has "passwd has alice" "$NODE/etc/passwd" 'alice:x:5000:5000:Alice Wang:/home/alice:/bin/bash'
has "passwd has bob with his shell" "$NODE/etc/passwd" 'bob:x:5001:5001::/home/bob:/bin/zsh'
eq "the local lines come first, unchanged" "$(head -3 "$NODE/etc/passwd")" "$(cat "$NODE/etc.orig/passwd")"
has "shadow has a yescrypt hash for alice" "$NODE/etc/shadow" 'alice:$y$'
eq "shadow kept its mode" "$(stat -c %a "$NODE/etc/shadow")" 640
has "the project group has its members" "$NODE/etc/group" 'llm-proj:x:6500:alice,bob'
has "docker got alice" "$NODE/etc/group" 'docker:x:998:alice'
has "sudo kept localadmin and got alice" "$NODE/etc/group" 'sudo:x:27:localadmin,alice'
has "gshadow follows" "$NODE/etc/gshadow" 'sudo:*::localadmin,alice'
eq "backups hold the previous files" "$(cat "$NODE/etc/passwd.bak")" "$(cat "$NODE/etc.orig/passwd")"
eq "alice's key is in place" "$(cat "$NODE/etc/ssh/authorized_keys.d/alice")" "$KEY"
eq "the partition belongs to the admins' group" "$(st "$NODE/nas/Dataset")" "0:6501 3775"
eq "the volume belongs to the project" "$(st "$NODE/nas/Dataset/imagenet")" "0:6500 3775"
eq "raw comes with the template" "$(st "$NODE/nas/Dataset/imagenet/raw")" "0:6500 2775"
eq "bob's sub-volume belongs to bob's group" "$(st "$NODE/nas/Dataset/imagenet/preprocessed/bob-224px")" "0:5001 2775"
has "the module's list has the volume" "$NODE/kmod-nodes" '6500 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/imagenet'
has "and the sub-volume" "$NODE/kmod-nodes" '5001 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/imagenet/preprocessed/bob-224px'
eq "the state is private" "$(stat -c %a "$NODE/state/state.json")" 600
hasnt "and holds no hash" "$NODE/state/state.json" '$y$'

echo "== nothing new"
cp -a "$NODE/etc" "$NODE/etc.1"
agent sync && ok "a second run succeeds" || bad "run: $(cat "$WORK/agent.out")"
has "accounts are up to date" "$WORK/agent.out" 'accounts: up to date'
diff -r "$NODE/etc" "$NODE/etc.1" >/dev/null && ok "no file changed" || bad "files changed without a new serial"

echo "== following the portal: a change arrives at once"
ACCOUNT_AGENT_CONFIG=$NODE/config.toml "$AGENT" follow >"$WORK/follow.out" 2>&1 &
FOLLOW=$!
sleep 1
CAROL=$(api POST /teams/$TEAM/users '{"username":"carol","password":"carol-password","student_id":"5002"}' | jq .id)
for _ in $(seq 50); do grep -q '^carol:' "$NODE/etc/passwd" && break; sleep 0.1; done
has "carol is there within seconds" "$NODE/etc/passwd" 'carol:x:5002:5002'
# The log line comes once the files are written.
for _ in $(seq 30); do grep -q "accounts: serial" "$WORK/follow.out" && break; sleep 0.1; done
kill $FOLLOW 2>/dev/null || true; wait $FOLLOW 2>/dev/null || true
grep -q "accounts: serial" "$WORK/follow.out" && ok "follow ran a sync" || bad "follow: $(head -c 300 "$WORK/follow.out")"
# The rest of the script counts on alice and bob alone.
api DELETE /teams/$TEAM/users/$CAROL >/dev/null
agent sync && ok "carol is gone again" || bad "run: $(cat "$WORK/agent.out")"

echo "== over TLS, with a certificate from a private CA"
if command -v openssl >/dev/null && command -v python3 >/dev/null; then
	T=$WORK/tls
	mkdir -p "$T"
	TLS_PORT=$((PORT + 1))
	ec() { openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes "$@" 2>/dev/null; }
	ec -x509 -days 2 -subj '/CN=Portal Test CA' -keyout "$T/ca.key" -out "$T/ca.pem"
	ec -subj '/CN=localhost' -keyout "$T/server.key" -out "$T/server.csr"
	openssl x509 -req -in "$T/server.csr" -CA "$T/ca.pem" -CAkey "$T/ca.key" -CAcreateserial -days 2 \
		-extfile <(echo 'subjectAltName=DNS:localhost') -out "$T/server.pem" 2>/dev/null
	# A TLS front for the portal, the way a reverse proxy stands in front of it in production.
	cat >"$T/front.py" <<'PY'
import http.server, ssl, sys, urllib.error, urllib.request
upstream = "http://127.0.0.1:" + sys.argv[2]
class Front(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        keep = {k: v for k, v in self.headers.items() if k.lower() in ("authorization", "if-none-match")}
        try:
            r = urllib.request.urlopen(urllib.request.Request(upstream + self.path, headers=keep))
            code, headers, body = r.status, r.headers, r.read()
        except urllib.error.HTTPError as e:
            code, headers, body = e.code, e.headers, e.read()
        self.send_response(code)
        for k in ("ETag", "Content-Type"):
            if headers.get(k):
                self.send_header(k, headers[k])
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
server = http.server.HTTPServer(("127.0.0.1", int(sys.argv[1])), Front)
context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
context.load_cert_chain(sys.argv[3], sys.argv[4])
server.socket = context.wrap_socket(server.socket, server_side=True)
server.serve_forever()
PY
	python3 "$T/front.py" $TLS_PORT $PORT "$T/server.pem" "$T/server.key" &
	FRONT_PID=$!
	for _ in $(seq 50); do curl -s -o /dev/null --cacert "$T/ca.pem" "https://localhost:$TLS_PORT/healthz" && break; sleep 0.1; done
	sed "s#^server = .*#server = \"https://localhost:$TLS_PORT\"#" "$NODE/config.toml" >"$T/no-ca.toml"
	{ echo "ca_file = \"$T/ca.pem\""; cat "$T/no-ca.toml"; } >"$T/with-ca.toml"
	CONFIG=$T/with-ca.toml agent sync && ok "the agent trusts the CA it is given" || bad "TLS run: $(cat "$WORK/agent.out")"
	has "and gets its answer" "$WORK/agent.out" 'accounts: up to date'
	CONFIG=$T/no-ca.toml agent sync && bad "a certificate from an unknown CA was accepted" || ok "without it, the certificate is refused"
	sed 's#https://localhost#https://127.0.0.1#' "$T/with-ca.toml" >"$T/wrong-name.toml"
	CONFIG=$T/wrong-name.toml agent sync && bad "a certificate for another name was accepted" || ok "and so is a certificate for another name"
	kill $FRONT_PID 2>/dev/null
else
	echo "# openssl or python3 missing: TLS not tested"
fi

echo "== somebody edits a managed line"
sed -i 's#^alice:x:5000:5000:.*#alice:x:5000:5000:pwned:/root:/bin/bash#' "$NODE/etc/passwd"
sed -i 's#^llm-proj:x:6500:.*#llm-proj:x:6500:alice,bob,mallory#' "$NODE/etc/group"
agent sync && ok "the run succeeds" || bad "run: $(cat "$WORK/agent.out")"
has "the agent notices" "$WORK/agent.out" 'changed locally'
has "and puts the line back" "$NODE/etc/passwd" 'alice:x:5000:5000:Alice Wang:/home/alice:/bin/bash'
hasnt "the edit is gone" "$NODE/etc/passwd" 'pwned'
hasnt "from the group too" "$NODE/etc/group" 'mallory'

echo "== a portal user's name turns up with uid 0"
cp -a "$NODE/etc" "$NODE/etc.forged"
sed -i 's#^alice:x:5000:5000:.*#alice:x:0:0:pwned:/root:/bin/bash#' "$NODE/etc/passwd"
cp "$NODE/etc/passwd" "$WORK/forged"
agent sync && bad "the run went on" || ok "the run stops: a line below 1000 is never the agent's to remove"
has "it names the account" "$WORK/agent.out" 'the local account alice (uid 0) is outside the managed ranges'
eq "and leaves the file for a person to look at" "$(cat "$NODE/etc/passwd")" "$(cat "$WORK/forged")"
cp "$NODE/etc.forged/passwd" "$NODE/etc/passwd"
agent sync && ok "once it is cleared up, runs succeed again" || bad "run: $(cat "$WORK/agent.out")"

echo "== the portal's own machine: directories at once, an old folder moved in, permissions repaired"
# It mounts a directory that holds both the storage and the old data, and only runs `jobs`.
DS=$WORK/ds
mkdir -p "$DS/Managed" "$DS/old/proj/sub"
echo wav >"$DS/old/proj/sub/a.wav"
printf '#!/bin/sh\n' >"$DS/old/proj/run.sh"
chown -R 5000:4000 "$DS/old/proj" && chmod 700 "$DS/old/proj/sub" && chmod 600 "$DS/old/proj/sub/a.wav" && chmod 755 "$DS/old/proj/run.sh"
# Nothing is mounted there yet: the portal lists the share as a mount point and the worker
# mounts it itself. `mount -t nfs` is stood in for by a bind mount that also writes the line
# the kernel would show.
: >"$WORK/worker.mountinfo"
AUTOMOUNT=$WORK/automount
cat >"$WORK/fake-mount" <<M
#!/bin/sh
# mount -t nfs -o OPTIONS ADDRESS:/PATH DIRECTORY
[ "\$5" = "10.0.0.8:/pool/DS" ] || { echo "mount.nfs: access denied by server while mounting \$5" >&2; exit 32; }
mount --bind "$DS" "\$6" || exit 32
echo "92 24 0:54 / \$6 rw - nfs4 \$5 rw,vers=4.2,addr=10.0.0.8" >>"$WORK/worker.mountinfo"
M
chmod +x "$WORK/fake-mount"
sed -e "s|^mountinfo = .*|mountinfo = \"$WORK/worker.mountinfo\"|" \
	-e "s|^require_nfs = false|require_nfs = false\nmount_command = \"$WORK/fake-mount\"\nmount_dir = \"$AUTOMOUNT\"|" \
	"$NODE/config.toml" >"$WORK/worker.toml"
api POST /teams/$TEAM/mounts '{"nfs_host":"10.0.0.8","nfs_path":"/pool/DS"}' >/dev/null
api POST /teams/$TEAM/mounts '{"nfs_host":"10.0.0.9","nfs_path":"/not/shared"}' >/dev/null
NAS8=$(api POST /teams/$TEAM/storages '{"name":"nas08","nfs_host":"10.0.0.8","nfs_path":"/pool/DS/Managed"}' | jq .id)
PROJ=$(api POST /storages/$NAS8/volumes "{\"name\":\"Proj\",\"group\":$GROUP}" | jq '.[0].id')
CONFIG=$WORK/worker.toml agent jobs --once && ok "the worker runs" || bad "jobs: $(cat "$WORK/agent.out")"
has "it mounted the share the portal lists" "$WORK/agent.out" "mounted 10.0.0.8:/pool/DS on $AUTOMOUNT/10.0.0.8/pool/DS"
eq "the share is there" "$(ls "$AUTOMOUNT/10.0.0.8/pool/DS")" "$(ls "$DS")"
has "a share the NAS refuses is reported and does not stop the rest" "$WORK/agent.out" 'mount 10.0.0.9:/not/shared'
eq "it made the new volume's directory without a sync" "$(st "$DS/Managed/Proj")" "0:6500 2775"
hasnt "and left the accounts of this machine alone" "$WORK/agent.out" 'accounts:'
api POST /volumes/$PROJ/jobs '{"kind":"import","source":"/pool/DS/old/proj"}' >/dev/null
CONFIG=$WORK/worker.toml agent jobs --once && ok "the import runs" || bad "jobs: $(cat "$WORK/agent.out")"
hasnt "what is mounted is not mounted again" "$WORK/agent.out" 'mounted 10.0.0.8'
eq "the old folder's contents are in the volume" "$(cat "$DS/Managed/Proj/sub/a.wav" 2>&1)" wav
eq "the old folder is empty" "$(ls -A "$DS/old/proj")" ""
eq "what was moved still has its old group and mode" "$(st "$DS/Managed/Proj/sub/a.wav")" "5000:4000 600"
eq "the portal says the import is done" "$(api GET /volumes/$PROJ/jobs | jq -r '.jobs[0] | "\(.kind) \(.status) \(.changed)"')" "import done 2"
api POST /volumes/$PROJ/jobs '{"kind":"repair"}' >/dev/null
eq "a second job has to wait for the first" "$(curl -s -o /dev/null -w '%{http_code}' -X POST "$API/volumes/$PROJ/jobs" -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' -d '{"kind":"repair"}')" 409
CONFIG=$WORK/worker.toml agent jobs --once && ok "the repair runs" || bad "jobs: $(cat "$WORK/agent.out")"
eq "a file got the volume's group, readable by others, owner kept" "$(st "$DS/Managed/Proj/sub/a.wav")" "5000:6500 664"
eq "a directory got setgid" "$(st "$DS/Managed/Proj/sub")" "5000:6500 2775"
eq "a script stays executable" "$(st "$DS/Managed/Proj/run.sh")" "5000:6500 775"
eq "the portal says the repair is done" "$(api GET /volumes/$PROJ/jobs | jq -r '.jobs[0] | "\(.kind) \(.status) \(.scanned) \(.changed)"')" "repair done 3 3"
api POST /volumes/$PROJ/jobs '{"kind":"import","source":"/pool/DS/old/nothing"}' >/dev/null
CONFIG=$WORK/worker.toml agent jobs --once
eq "an old folder that is not there is reported, not guessed" "$(api GET /volumes/$PROJ/jobs | jq -r '.jobs[0].status')" failed

echo "== a new user gets a home"
mkdir -p "$DS/Home" "$WORK/skel/.config"
printf '# from the template\n' >"$WORK/skel/.bashrc"
printf 'x=1\n' >"$WORK/skel/.config/app.conf"
api PATCH /teams/$TEAM "{\"home_nfs\":\"10.0.0.8:/pool/DS/Home\",\"home_skel\":\"$WORK/skel\",\"home_mode\":\"0770\"}" >/dev/null
mkdir -p "$DS/Home/alice" && echo mine >"$DS/Home/alice/notes"
ERIN=$(api POST /teams/$TEAM/users '{"username":"erin","password":"erin-password","student_id":"5003"}' | jq .id)
api POST /teams/$TEAM/users/$ALICE/home >/dev/null
CONFIG=$WORK/worker.toml agent jobs --once && ok "the worker runs" || bad "jobs: $(cat "$WORK/agent.out")"
eq "erin's home is erin's, with the team's mode" "$(st "$DS/Home/erin")" "5003:5003 770"
eq "with the template in it" "$(cat "$DS/Home/erin/.bashrc")" "# from the template"
eq "also below" "$(st "$DS/Home/erin/.config/app.conf" | cut -d' ' -f1)" "5003:5003"
eq "alice's, which was there, is left alone" "$(cat "$DS/Home/alice/notes"; ls -A "$DS/Home/alice" | wc -l)" "mine
1"
eq "the portal knows" "$(api GET /teams/$TEAM/users/$ERIN | jq -r .home_state)/$(api GET /teams/$TEAM/users/$ALICE | jq -r .home_state)" "done/done"
api DELETE /teams/$TEAM/users/$ERIN >/dev/null
api PATCH /teams/$TEAM '{"home_nfs":null}' >/dev/null

echo "== changes on the portal"
api PATCH /teams/$TEAM/users/$ALICE '{"locked":true}' >/dev/null
api PUT /teams/$TEAM/users/$ALICE/host-groups '{"host_groups":[]}' >/dev/null
api PUT /groups/$GROUP/members '{"users":["alice"]}' >/dev/null
echo data >"$NODE/nas/Dataset/imagenet/preprocessed/bob-224px/model.bin"
api DELETE /volumes/$KID >/dev/null
# The worker reaches the node's storage too, the way the portal's own machine does.
grep -q 'nas07:' "$WORK/worker.mountinfo" || cat "$NODE/mountinfo" >>"$WORK/worker.mountinfo"
# Archiving is the portal's machine's: into the storage's trash.
CONFIG=$WORK/worker.toml agent jobs --once && ok "the worker archives" || bad "jobs: $(cat "$WORK/agent.out")"
has "the archive went well" "$WORK/agent.out" 'archive Dataset/imagenet/preprocessed/bob-224px'
hasnt "nothing failed" "$WORK/agent.out" 'not done'
chown 5001:5001 "$NODE/nas/Dataset/imagenet/raw" && chmod 777 "$NODE/nas/Dataset/imagenet/raw"
: >"$NODE/kmod-nodes" # as after a reboot: the module starts empty
agent sync && ok "the run succeeds" || bad "run: $(cat "$WORK/agent.out")"
has "a locked account is locked and expired" "$NODE/etc/shadow" 'alice:!$y$'
grep -q '^alice:.*:7::1:$' "$NODE/etc/shadow" && ok "with the expiry date set" || bad "no expiry: $(grep ^alice "$NODE/etc/shadow")"
[ ! -e "$NODE/etc/ssh/authorized_keys.d/alice" ] && ok "and has no keys" || bad "a locked user still has keys"
has "docker lost alice" "$NODE/etc/group" 'docker:x:998:'
hasnt "docker lost alice (2)" "$NODE/etc/group" 'docker:x:998:alice'
has "sudo kept the local admin" "$NODE/etc/group" 'sudo:x:27:localadmin'
has "bob left the project" "$NODE/etc/group" 'llm-proj:x:6500:alice'
[ ! -e "$NODE/nas/Dataset/imagenet/preprocessed/bob-224px" ] && ok "the archived sub-volume left its place" || bad "bob-224px is still there"
eq "it is in the trash, for root only" "$(st "$NODE/nas/.trash/$KID-bob-224px")" "0:0 700"
eq "the trash is root's" "$(st "$NODE/nas/.trash")" "0:0 700"
eq "with its data still there" "$(cat "$NODE/nas/.trash/$KID-bob-224px/model.bin")" data
[ "$(api GET /volumes/$KID | jq .trash_bytes)" -gt 0 ] && ok "and it was measured" || bad "not measured: $(api GET /volumes/$KID | jq .trash_bytes)"
eq "a directory somebody chowned is corrected" "$(st "$NODE/nas/Dataset/imagenet/raw")" "0:6500 2775"
has "the module's list is back" "$NODE/kmod-nodes" '6500 rw ro 10.0.0.7:/mnt/MainPool/Storage/Dataset/imagenet'
hasnt "without the archived sub-volume" "$NODE/kmod-nodes" 'bob-224px'

echo "== renaming, restoring"
api POST /volumes/$KID/restore '{"name":"bob-v2"}' >/dev/null
api POST /volumes/$PRE/rename '{"name":"processed"}' >/dev/null
CONFIG=$WORK/worker.toml agent jobs --once && ok "the worker restores" || bad "jobs: $(cat "$WORK/agent.out")"
CONFIG=$WORK/worker.toml agent jobs --once && ok "and renames" || bad "jobs: $(cat "$WORK/agent.out")"
agent sync && ok "the node follows" || bad "run: $(cat "$WORK/agent.out")"
eq "the volume is back under its new name, in the renamed one" "$(cat "$NODE/nas/Dataset/imagenet/processed/bob-v2/model.bin")" data
eq "with its group and modes again" "$(st "$NODE/nas/Dataset/imagenet/processed/bob-v2")" "0:5001 2775"
has "the module's list follows" "$NODE/kmod-nodes" '10.0.0.7:/mnt/MainPool/Storage/Dataset/imagenet/processed/bob-v2'
hasnt "nothing of the old names" "$NODE/kmod-nodes" 'preprocessed'
# bob is deleted below: back into the trash with it.
api DELETE /volumes/$KID >/dev/null
CONFIG=$WORK/worker.toml agent jobs --once && ok "archived again" || bad "jobs: $(cat "$WORK/agent.out")"
# The module replaces its whole list; this stand-in file would keep the tail of a longer one.
: >"$NODE/kmod-nodes"

echo "== a user is deleted"
api DELETE /teams/$TEAM/users/$BOB >/dev/null
agent sync && ok "the run succeeds" || bad "run: $(cat "$WORK/agent.out")"
hasnt "bob is gone from passwd" "$NODE/etc/passwd" 'bob:'
hasnt "from shadow" "$NODE/etc/shadow" 'bob:'
hasnt "and from group" "$NODE/etc/group" 'bob'
has "the local accounts are all still there" "$NODE/etc/passwd" 'localadmin:x:1000:1000:Local Admin:/home/localadmin:/bin/bash'
eq "root's line never changed" "$(head -1 "$NODE/etc/passwd")" 'root:x:0:0:root:/root:/bin/bash'

echo "== a server that lost its users"
cp -a "$NODE/etc" "$NODE/etc.2"
api DELETE /teams/$TEAM/users/$ALICE >/dev/null 2>&1 || true # refused or not, see below
if [ "$(status GET /teams/$TEAM/users/$ALICE)" = 404 ]; then
	agent sync && bad "an empty snapshot was applied" || ok "min_users_guard refuses a snapshot without users"
	has "it says why" "$WORK/agent.out" 'min_users_guard'
	diff -r "$NODE/etc" "$NODE/etc.2" >/dev/null && ok "and no file changed" || bad "files changed"
else
	ok "alice cannot be deleted while she owns volumes (skipping the empty-snapshot check)"
fi

echo "== a revoked token"
ID=$(api GET /teams/$TEAM/tokens | jq '.[0].id')
api DELETE /teams/$TEAM/tokens/$ID >/dev/null
cp -a "$NODE/etc" "$NODE/etc.3"
agent sync && bad "a revoked token still works" || ok "the run fails"
has "it says the token is not accepted" "$WORK/agent.out" 'does not accept this machine'
diff -r "$NODE/etc" "$NODE/etc.3" >/dev/null && ok "and no file changed" || bad "files changed"

grep -q 'internal error' "$WORK/server.log" && bad "the server logged an internal error: $(cat "$WORK/server.log")" || ok "the server logged no internal error"
echo
echo "RESULT: $([ $FAIL = 0 ] && echo PASS || echo FAIL)  $PASS passed, $FAIL failed"
[ $FAIL = 0 ]
