#!/bin/sh
# Runs inside the guest started by run-vm.sh (busybox ash) or run-distro.sh (dash). Exports a
# tmpfs over NFS to localhost, lays out a storage the way the portal does, mounts it as v3,
# v4.1 and v4.2, and checks stock behaviour, behaviour with the module, and that unloading
# under load is clean.

# Overridden by run-distro.sh, where the suite runs in a full distribution.
SETPRIV=${SETPRIV:-setpriv-full}
KO=${KO:-/mods/portal_nfs.ko}
NODES=/proc/fs/portal_nfs/nodes

PASS=0
FAIL=0
ok() { PASS=$((PASS + 1)); echo "ok   $*"; }
bad() { FAIL=$((FAIL + 1)); echo "FAIL $*"; }

# yes NAME CMD...   the command must succeed
yes() { n=$1; shift; if "$@" >/tmp/out 2>&1; then ok "$n"; else bad "$n: $(head -c 200 /tmp/out)"; fi; }
# no NAME CMD...    the command must fail
no() { n=$1; shift; if "$@" >/tmp/out 2>&1; then bad "$n: unexpectedly succeeded"; else ok "$n"; fi; }
# eq NAME GOT WANT
eq() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: got '$2', want '$3'"; fi; }

# alice is in 42 groups. The kernel sorts them, so only 20001..20016 go out on the wire and
# 20050 and 20060 are among those the server never sees.
MANY=$(seq -s, 20001 20040),20050,20060
alice() { $SETPRIV --reuid 30001 --regid 30001 --groups "$MANY" -- "$@"; }
bob() { $SETPRIV --reuid 30003 --regid 30003 --groups "$MANY" -- "$@"; }
mallory() { $SETPRIV --reuid 30002 --regid 30002 --clear-groups -- "$@"; }
# A private project (21000) with two subgroups, data (21001) and code (21002). The portal puts
# whoever is in a subgroup in the project too: dan is in both, past the first 16. eve is in
# data only, as she would be without that.
dan() { $SETPRIV --reuid 30004 --regid 30004 --groups "$MANY,21000,21001" -- "$@"; }
eve() { $SETPRIV --reuid 30005 --regid 30005 --groups 21001 -- "$@"; }
# What the server has on disk, bypassing the client and its caches.
srv() { stat -c '%u:%g %a' "/srv/exp/$1" 2>&1; }
flush() { sync; echo 3 >/proc/sys/vm/drop_caches; }
param() { echo "$2" >/sys/module/portal_nfs/parameters/$1; }
stat_of() { awk -v k="$1" '$1 == k { print $2 }' /sys/module/portal_nfs/parameters/stats; }
centis() { awk '{ printf "%d", $1 * 100 }' /proc/uptime; }

# The list the agent writes for one storage: every managed directory with its full path on
# the server, one per line, in no particular order. $1 is the server address, $2 the storage.
nodes() {
	cat <<N
20001 rw ro $1:/srv/exp/$2/Dataset
20050 rw none $1:/srv/exp/$2/Dataset/Audio
20060 rw ro $1:/srv/exp/$2/Dataset/Video
20050 ro none $1:/srv/exp/$2/Dataset/Text
20050 rw none $1:/srv/exp/$2/Models
20001 rw none $1:/srv/exp/$2/Code
20060 rw rw $1:/srv/exp/$2/Other
21000 rw none $1:/srv/exp/$2/Proj
21001 rw none $1:/srv/exp/$2/Proj/data
21002 rw none $1:/srv/exp/$2/Proj/code
N
}
# Replaces the list in the module with the one on stdin, or with the lines given.
put() { { cat; echo commit; } | cat >$NODES; }
put_lines() { printf '%s\n' "$@" commit | cat >$NODES; }
load() { insmod "$KO" && nodes 127.0.0.1 $tag | put; }

echo "== starting NFS server"
mkdir -p /srv/exp /var/lib/nfs/v4recovery /var/lib/nfs/rpc_pipefs /var/lib/nfs/sm
touch /var/lib/nfs/etab /var/lib/nfs/rmtab
# Every node keeps root, which is how the agent on a node can set a directory up.
O='rw,sync,no_subtree_check,no_root_squash,fsid=1,sec=sys'
echo "/srv/exp 127.0.0.1($O) ::1($O)" >/etc/exports
grep -q nas-by-name /etc/hosts 2>/dev/null || echo "127.0.0.1 nas-by-name" >>/etc/hosts
[ -e /etc/nsswitch.conf ] || echo "hosts: files" >/etc/nsswitch.conf
mount -t nfsd nfsd /proc/fs/nfsd
echo 10 >/proc/fs/nfsd/nfsv4gracetime
echo 10 >/proc/fs/nfsd/nfsv4leasetime
rpcbind
exportfs -a
rpc.nfsd 8
rpc.mountd
sleep 11 # let the NFSv4 grace period run out

# One storage: Dataset, Models, Code and Other at the top, Audio, Video and Text inside
# Dataset. Each run gets its own, so the runs do not see each other's files.
tree() {
	b=/srv/exp/$1
	mkdir -p $b/Dataset/Audio/legacy $b/Dataset/Video $b/Dataset/Text $b/Models $b/Code $b/Other \
		$b/Home/alice $b/Home/shared $b/plain
	chmod 755 $b $b/Home
	chown 0:20001 $b/Dataset;          chmod 2775 $b/Dataset
	chown 0:20050 $b/Dataset/Audio;    chmod 2770 $b/Dataset/Audio # members only, group beyond the 16
	chown 0:20060 $b/Dataset/Video;    chmod 2775 $b/Dataset/Video # others may read, group beyond the 16
	chown 30001:20050 $b/Dataset/Text; chmod 2750 $b/Dataset/Text  # the group may only read
	chown 0:20050 $b/Models;      chmod 2770 $b/Models
	chown 0:20001 $b/Code;             chmod 2770 $b/Code          # group within the 16
	chown 0:20060 $b/Other;            chmod 2777 $b/Other         # anybody may write
	# Left behind inside Audio with another group and mode, as old data would be.
	chown 0:20001 $b/Dataset/Audio/legacy; chmod 0777 $b/Dataset/Audio/legacy
	# Not listed: a home directory, a directory of a node's group, one of an unrelated group.
	chown 30001:30001 $b/Home/alice;   chmod 755 $b/Home/alice
	chown 0:20050 $b/Home/shared;      chmod 0770 $b/Home/shared
	chown 0:500 $b/plain;              chmod 0777 $b/plain
	# The project and its subgroups' volumes below it, each closed to everybody else.
	mkdir -p $b/Proj/data $b/Proj/code
	chown 0:21000 $b/Proj;             chmod 3770 $b/Proj
	chown 0:21001 $b/Proj/data;        chmod 2770 $b/Proj/data
	chown 0:21002 $b/Proj/code;        chmod 2770 $b/Proj/code
	echo data >$b/Proj/data/f;         chown 0:21001 $b/Proj/data/f; chmod 660 $b/Proj/data/f
}

run() {
	tag=$1
	vers=$2
	M=/mnt/$tag
	A=$M/Dataset/Audio
	V=$M/Dataset/Video
	T=$M/Dataset/Text
	echo "== NFS $vers"
	tree $tag
	mkdir -p $M /mnt/$tag-in
	if ! mount.nfs 127.0.0.1:/srv/exp/$tag $M -o vers=$vers,nolock; then
		bad "$tag mount"
		return
	fi

	echo "# stock client"
	yes "$tag stock: group within the first 16 works" alice ls $M/Code
	no "$tag stock: directory of the 17th+ group is refused" alice ls $A
	no "$tag stock: cannot create there" alice touch $A/x
	yes "$tag stock: root may rename a listed directory" sh -c "mv $M/Models $M/Models.x && mv $M/Models.x $M/Models"

	echo "# with portal_nfs"
	yes "$tag load" load
	eq "$tag the list reads back as written" "$(cat $NODES)" "$(nodes 127.0.0.1 $tag)"
	yes "$tag list" alice ls $A
	yes "$tag create under umask 022" alice sh -c "umask 022; echo hi >$A/f"
	eq "$tag new file takes the group and bits of the node" "$(srv $tag/Dataset/Audio/f)" "30001:20050 660"
	eq "$tag read back" "$(alice cat $A/f 2>&1)" "hi"
	yes "$tag create under umask 077" alice sh -c "umask 077; echo hi >$A/f77"
	eq "$tag umask 077 does not narrow it" "$(srv $tag/Dataset/Audio/f77)" "30001:20050 660"
	yes "$tag exclusive create" alice sh -c "set -C; echo hi >$A/excl"
	eq "$tag exclusive create mode" "$(srv $tag/Dataset/Audio/excl)" "30001:20050 660"
	yes "$tag mkdir" alice mkdir $A/d
	eq "$tag new directory follows the node, setgid included" "$(srv $tag/Dataset/Audio/d)" "30001:20050 2770"
	yes "$tag create in the new directory" alice sh -c "echo deep >$A/d/g"
	eq "$tag nested file" "$(srv $tag/Dataset/Audio/d/g)" "30001:20050 660"
	yes "$tag mkfifo" alice mkfifo $A/fifo
	eq "$tag fifo mode" "$(srv $tag/Dataset/Audio/fifo)" "30001:20050 660"

	yes "$tag chmod 600" alice chmod 600 $A/f
	eq "$tag chmod cannot narrow group bits" "$(srv $tag/Dataset/Audio/f)" "30001:20050 660"
	yes "$tag chmod 700" alice chmod 700 $A/f
	eq "$tag execute follows the owner" "$(srv $tag/Dataset/Audio/f)" "30001:20050 770"
	yes "$tag chmod 777" alice chmod 777 $A/f
	eq "$tag chmod cannot widen other bits" "$(srv $tag/Dataset/Audio/f)" "30001:20050 770"
	yes "$tag chgrp to own group" alice chgrp 30001 $A/f
	eq "$tag chgrp is turned back to the group of the node" "$(srv $tag/Dataset/Audio/f)" "30001:20050 770"

	yes "$tag second member appends" bob sh -c "echo more >>$A/f77"
	eq "$tag first member sees it" "$(alice cat $A/f77 2>&1 | tr '\n' ' ')" "hi more "
	yes "$tag second member writes 2 MiB through the page cache" bob sh -c "dd if=/dev/zero bs=1024k count=2 >>$A/f77 2>/dev/null && sync"
	eq "$tag all of it reached the server" "$(stat -c %s /srv/exp/$tag/Dataset/Audio/f77)" "2097160"
	no "$tag non-owner cannot chmod" bob chmod 600 $A/f77

	yes "$tag create in a node that others may read" alice sh -c "echo t >$V/t"
	eq "$tag g=rw o=r" "$(srv $tag/Dataset/Video/t)" "30001:20060 664"
	yes "$tag mkdir there" alice mkdir $V/td
	eq "$tag directory mode there" "$(srv $tag/Dataset/Video/td)" "30001:20060 2775"
	yes "$tag rename between two nodes of 17th+ groups" alice mv $V/t $A/t
	eq "$tag moved file adopts the node it arrives in" "$(srv $tag/Dataset/Audio/t)" "30001:20050 660"
	yes "$tag rename within a directory" alice mv $A/t $A/t2
	yes "$tag rename a directory across" alice mv $V/td $A/td
	eq "$tag moved directory adopts the node it arrives in" "$(srv $tag/Dataset/Audio/td)" "30001:20050 2770"
	yes "$tag remove it" alice rmdir $A/td
	yes "$tag symlink" alice ln -s f $A/sl
	yes "$tag hard link" alice ln $A/f77 $A/hl
	yes "$tag unlink" alice rm $A/sl $A/hl $A/t2 $A/excl $A/fifo
	yes "$tag rmdir" alice sh -c "rm $A/d/g && rmdir $A/d"

	flush
	yes "$tag list after dropping caches" alice ls -l $A
	eq "$tag stat through the client agrees with the server" "$(alice stat -c '%u:%g %a' $A/f)" "30001:20050 770"

	echo "# the first listed directory upwards decides"
	yes "$tag mkdir three levels down" alice mkdir -p $A/a/b/c
	eq "$tag every level follows Audio" "$(srv $tag/Dataset/Audio/a) $(srv $tag/Dataset/Audio/a/b/c)" \
		"30001:20050 2770 30001:20050 2770"
	yes "$tag create at the bottom" alice sh -c "umask 077; echo deep >$A/a/b/c/f"
	eq "$tag a file three levels down follows Audio" "$(srv $tag/Dataset/Audio/a/b/c/f)" "30001:20050 660"
	yes "$tag create next to the inner nodes, in Dataset" alice sh -c "umask 077; echo d >$M/Dataset/top"
	eq "$tag it follows Dataset" "$(srv $tag/Dataset/top)" "30001:20001 664"
	yes "$tag mkdir in Dataset" alice mkdir $M/Dataset/misc
	yes "$tag create in it" alice sh -c "umask 077; echo m >$M/Dataset/misc/f"
	eq "$tag a directory that is not listed falls through to Dataset" \
		"$(srv $tag/Dataset/misc) $(srv $tag/Dataset/misc/f)" "30001:20001 2775 30001:20001 664"
	yes "$tag create in a directory left with another group and mode" alice sh -c "umask 022; echo l >$A/legacy/f"
	eq "$tag the node decides, not the directory above" "$(srv $tag/Dataset/Audio/legacy/f)" "30001:20050 660"

	echo "# a node the group may only read, a node anybody may write"
	yes "$tag its owner creates in the read-only node" alice sh -c "umask 022; echo t >$T/f"
	eq "$tag the group may read, others nothing" "$(srv $tag/Dataset/Text/f)" "30001:20050 640"
	yes "$tag mkdir there" alice mkdir $T/d
	eq "$tag directory in the read-only node" "$(srv $tag/Dataset/Text/d)" "30001:20050 2750"
	eq "$tag a member reads" "$(bob cat $T/f 2>&1)" "t"
	no "$tag a member cannot write" bob sh -c "echo x >>$T/f"
	no "$tag a member cannot create" bob touch $T/x
	yes "$tag chmod 666 by the owner" alice chmod 666 $T/f
	eq "$tag stays read-only for the group" "$(srv $tag/Dataset/Text/f)" "30001:20050 640"
	yes "$tag non-member creates where anybody may write" mallory sh -c "umask 077; echo o >$M/Other/f"
	eq "$tag group and bits of that node" "$(srv $tag/Other/f)" "30002:20060 666"

	echo "# outside the nodes"
	yes "$tag create in a home directory" alice sh -c "umask 077; echo k >$M/Home/alice/key"
	eq "$tag nothing is rewritten there" "$(srv $tag/Home/alice/key)" "30001:30001 600"
	yes "$tag chmod there" alice chmod 644 $M/Home/alice/key
	eq "$tag chmod is taken as asked" "$(srv $tag/Home/alice/key)" "30001:30001 644"
	yes "$tag directory of a node's group: the group reaches the server" alice sh -c "umask 022; echo s >$M/Home/shared/f"
	eq "$tag but the file keeps the caller's group and mode" "$(srv $tag/Home/shared/f)" "30001:30001 644"
	yes "$tag directory of an unrelated group" alice sh -c "umask 022; echo p >$M/plain/p"
	eq "$tag left alone" "$(srv $tag/plain/p)" "30001:30001 644"
	yes "$tag root makes a directory in a node" sh -c "umask 022; mkdir $A/byroot"
	eq "$tag root is not rewritten" "$(srv $tag/Dataset/Audio/byroot)" "0:20050 2755"
	rmdir $A/byroot

	echo "# the server still decides"
	no "$tag non-member cannot list" mallory ls $A
	no "$tag non-member cannot read a file" mallory cat $A/f
	yes "$tag non-member reads where others may" mallory ls $V
	no "$tag non-member cannot create there" mallory touch $V/x

	echo "# subgroups: each step down is checked against that directory's group (DESIGN §2.12)"
	yes "$tag a subgroup member, in the project too, reads the subgroup's volume" dan cat $M/Proj/data/f
	yes "$tag and creates there" dan sh -c "umask 077; echo n >$M/Proj/data/n"
	eq "$tag with the subgroup's group" "$(srv $tag/Proj/data/n)" "30004:21001 660"
	no "$tag not into the other subgroup's volume" dan ls $M/Proj/code
	no "$tag in the subgroup only, the project is in the way" eve cat $M/Proj/data/f
	dan sh -c "cd $M/Proj/data && sleep 2 && cat f" >/tmp/bg 2>&1 &
	pid=$!
	sleep 1
	flush
	if wait $pid; then ok "$tag a shell inside the subgroup's volume, after caches drop"; else bad "$tag a shell inside the subgroup's volume, after caches drop: $(head -c 200 /tmp/bg)"; fi

	echo "# a listed directory itself is not removed or renamed, by anyone"
	# Video is empty and Dataset, above it, writable for alice: only the module is in the way.
	refused=$(stat_of refused)
	eq "$tag Video is empty" "$(ls -A /srv/exp/$tag/Dataset/Video)" ""
	no "$tag root cannot rmdir a listed directory" rmdir $M/Models
	no "$tag a member cannot rmdir one" alice rmdir $V
	no "$tag root cannot rename one" mv $V $M/Dataset/Video.old
	no "$tag a member cannot rename one" alice mv $V $M/Dataset/Video.old
	yes "$tag a member makes a directory next to it" alice mkdir $M/Dataset/fresh
	no "$tag root cannot rename a directory onto one" mv -T $M/Dataset/fresh $V
	no "$tag a member cannot rename a directory onto one" alice mv -T $M/Dataset/fresh $V
	with_planned() { { nodes 127.0.0.1 $tag; echo "20001 rw ro 127.0.0.1:/srv/exp/$tag/Dataset/Planned"; } | put; }
	yes "$tag list a directory that is not there yet" with_planned
	no "$tag nothing can be renamed to its name" alice mv $M/Dataset/fresh $M/Dataset/Planned
	nodes 127.0.0.1 $tag | put
	eq "$tag back to the full list" "$(cat $NODES)" "$(nodes 127.0.0.1 $tag)"
	eq "$tag both are still there as they were" "$(srv $tag/Models) $(srv $tag/Dataset/Video)" "0:20050 2770 0:20060 2775"
	eq "$tag every refusal is counted" "$(($(stat_of refused) - refused))" "7"
	yes "$tag a directory that is not listed is renamed as usual" alice mv $M/Dataset/fresh $M/Dataset/fresh2
	yes "$tag and removed" alice rmdir $M/Dataset/fresh2
	yes "$tag a member renames a directory inside a listed one, named like another" \
		alice sh -c "mkdir $V/Audio && mv $V/Audio $V/Text"
	yes "$tag and removes it" alice rmdir $V/Text
	yes "$tag root does the same" sh -c "mkdir $V/Audio && mv $V/Audio $V/Text && rmdir $V/Text"

	echo "# switches"
	param rewrite 0
	yes "$tag rewrite=0: create" alice sh -c "umask 022; echo n >$A/norw"
	eq "$tag rewrite=0: only the group limit is lifted" "$(srv $tag/Dataset/Audio/norw)" "30001:20050 644"
	no "$tag rewrite=0: listed directories are still protected" rmdir $M/Models
	param rewrite 1
	param enabled 0
	flush
	no "$tag enabled=0: refused again" alice ls $A
	yes "$tag enabled=0: root may rename a listed directory" sh -c "mv $V $M/Dataset/Video.off && mv $M/Dataset/Video.off $V"
	param enabled 1
	yes "$tag enabled=1: works again" alice ls $A

	echo "# replacing the list"
	without_audio() { nodes 127.0.0.1 $tag | grep -v 'Audio$' | put; }
	full() { nodes 127.0.0.1 $tag | put; }
	nothing() { : | put; }
	yes "$tag a list without Audio" without_audio
	yes "$tag create in Audio" alice sh -c "umask 077; echo u >$A/up"
	eq "$tag the next listed directory upwards decides now" "$(srv $tag/Dataset/Audio/up)" "30001:20001 664"
	yes "$tag an empty list" nothing
	eq "$tag reads back empty" "$(cat $NODES)" ""
	flush
	no "$tag with nothing listed: refused again" alice ls $A
	yes "$tag the full list again" full
	yes "$tag works again" alice ls $A
	l="20001 rw ro 127.0.0.1:/srv/exp/$tag/Code"
	no "$tag refused: gid 0" put_lines "0 rw ro 127.0.0.1:/srv/exp/$tag/Code"
	no "$tag refused: others above the group" put_lines "20001 ro rw 127.0.0.1:/srv/exp/$tag/Code"
	no "$tag refused: a group that may do nothing" put_lines "20001 none none 127.0.0.1:/srv/exp/$tag/Code"
	no "$tag refused: a name instead of an address" put_lines "20001 rw ro nas-by-name:/srv/exp/$tag/Code"
	no "$tag refused: a path that is not absolute" put_lines "20001 rw ro 127.0.0.1:srv/exp/$tag/Code"
	no "$tag refused: a server without a directory" put_lines "20001 rw ro 127.0.0.1:/"
	no "$tag refused: the same directory twice" put_lines "$l" "$l/"
	no "$tag refused: a good line after a bad one" put_lines "bogus" "$l"
	yes "$tag lines without commit are taken" sh -c "echo '$l' | cat >$NODES"
	eq "$tag and none of that changed the list" "$(cat $NODES)" "$(nodes 127.0.0.1 $tag)"

	echo "# the path on the server decides, not where it is mounted"
	yes "$tag mount a directory below a node as well" mount.nfs 127.0.0.1:/srv/exp/$tag/Dataset/Audio/a /mnt/$tag-in -o vers=$vers,nolock
	yes "$tag create at the top of that mount" alice sh -c "umask 077; echo i >/mnt/$tag-in/in"
	eq "$tag Audio governs it" "$(srv $tag/Dataset/Audio/a/in)" "30001:20050 660"
	yes "$tag umount both" sh -c "umount /mnt/$tag-in && umount $M"
	yes "$tag mount that directory alone" mount.nfs 127.0.0.1:/srv/exp/$tag/Dataset/Audio/a /mnt/$tag-in -o vers=$vers,nolock
	yes "$tag create" alice sh -c "umask 077; echo j >/mnt/$tag-in/alone"
	eq "$tag Audio governs it without the storage mounted" "$(srv $tag/Dataset/Audio/a/alone)" "30001:20050 660"
	yes "$tag back to the storage" sh -c "umount /mnt/$tag-in && mount.nfs 127.0.0.1:/srv/exp/$tag $M -o vers=$vers,nolock"

	grep -E 'override|fixup|node_|refused' /sys/module/portal_nfs/parameters/stats | tr '\n' ' ' | sed 's/^/# stats: /'
	echo
	echo "# unload and reload under load"
	for i in 1 2 3 4 5 6; do
		(
			end=$(($(date +%s) + 12))
			while [ $(date +%s) -lt $end ]; do
				alice sh -c "mkdir -p $A/w$i && echo x >$A/w$i/a && mv $A/w$i/a $V/w$i-a &&
					cat $V/w$i-a && ls -l $A && rm $V/w$i-a" >/dev/null 2>&1
			done
		) &
	done
	cycles=0
	for i in 1 2 3 4 5; do
		sleep 1
		rmmod portal_nfs && cycles=$((cycles + 1))
		sleep 1
		load
	done
	wait
	eq "$tag unloaded and reloaded 5 times under load" "$cycles" "5"
	yes "$tag still works after the cycles" alice sh -c "echo z >$A/after && cat $A/after"

	yes "$tag unload" rmmod portal_nfs
	flush
	no "$tag after unload: stock behaviour is back" alice ls $A
	yes "$tag after unload: root may rmdir an empty listed directory" rmdir $M/Models
	yes "$tag umount" umount $M
}

run v3 3
run v41 4.1
run v42 4.2

# The server is matched by the address the client is connected to, whatever it was called
# on the mount command line. One mount at a time: NFSv4.1 and later notice that two
# addresses are the same server and keep using the connection of the first mount.
echo "== by name and over IPv6"
tag=x
tree x
mkdir -p /mnt/name /mnt/v6
only_v4() { nodes 127.0.0.1 x | put; }
only_v6() { nodes "[::1]" x | put; }
yes "x load" sh -c "insmod $KO"
yes "x list the storage under its IPv4 address" only_v4
yes "x mount by host name" mount.nfs nas-by-name:/srv/exp/x /mnt/name -o vers=4.2
yes "x create" alice sh -c "umask 077; echo n >/mnt/name/Dataset/Audio/byname"
eq "x the address behind the name is what counts" "$(srv x/Dataset/Audio/byname)" "30001:20050 660"
yes "x umount, mount over IPv6" sh -c "umount /mnt/name && mount.nfs '[::1]:/srv/exp/x' /mnt/v6 -o vers=4.2"
yes "x create" alice sh -c "umask 022; echo u >/mnt/v6/Dataset/Audio/unlisted"
eq "x a server address that is not listed is not rewritten" "$(srv x/Dataset/Audio/unlisted)" "30001:20050 644"
yes "x list it under its IPv6 address" only_v6
eq "x which reads back" "$(head -1 $NODES)" "20001 rw ro [::1]:/srv/exp/x/Dataset"
yes "x create" alice sh -c "umask 077; echo s >/mnt/v6/Dataset/Audio/bysix"
eq "x an IPv6 address matches" "$(srv x/Dataset/Audio/bysix)" "30001:20050 660"
yes "x back to IPv4" sh -c "umount /mnt/v6 && mount.nfs 127.0.0.1:/srv/exp/x /mnt/name -o vers=4.2"
yes "x and its list" only_v4

# Finding the node must not depend on how many directories are listed.
echo "== a long list"
EXTRA=100000
SHORT=$(nodes 127.0.0.1 x | wc -l | tr -d ' ')
long() {
	{
		awk -v n=$EXTRA 'BEGIN { for (i = 0; i < n; i++)
			printf "%d rw ro 127.0.0.1:/srv/exp/far/g%d/d%d\n", 21000 + i % 5000, i % 400, i }'
		nodes 127.0.0.1 x
	} | put
}
# creates 300 files named $1NNN in Audio and sets STEPS (table entries examined per lookup)
# and TOOK (centiseconds)
measure() {
	l0=$(stat_of node_lookup); s0=$(stat_of node_step); t0=$(centis)
	alice sh -c "umask 077; i=0; while [ \$i -lt 300 ]; do : >/mnt/name/Dataset/Audio/$1\$i; i=\$((i + 1)); done"
	t1=$(centis); l1=$(stat_of node_lookup); s1=$(stat_of node_step)
	STEPS=$(((s1 - s0) / (l1 - l0 + 1)))
	TOOK=$((t1 - t0))
}
measure short
short_steps=$STEPS; short_took=$TOOK
t0=$(centis)
yes "x a list of $((EXTRA + SHORT)) directories" long
t1=$(centis)
eq "x all of them read back" "$(wc -l <$NODES | tr -d ' ')" "$((EXTRA + SHORT))"
measure long
eq "x 300 files made under each list" "$(ls /srv/exp/x/Dataset/Audio | grep -c -E '^(short|long)[0-9]+$')" "600"
eq "x files still follow Audio" "$(alice sh -c "umask 077; echo b >/mnt/name/Dataset/Audio/big" 2>&1; srv x/Dataset/Audio/big)" "30001:20050 660"
if [ "$STEPS" -le $((short_steps + 8)) ]; then
	ok "x table entries examined per lookup: $short_steps with $SHORT directories, $STEPS with $((EXTRA + SHORT))"
else
	bad "x table entries examined per lookup: $short_steps with $SHORT directories, $STEPS with $((EXTRA + SHORT))"
fi
echo "# loading the long list took $((t1 - t0))0 ms; 300 creates took ${short_took}0 ms with $SHORT directories, ${TOOK}0 ms with $((EXTRA + SHORT))"
umount /mnt/name
yes "x unload with the long list" rmmod portal_nfs

echo "== kernel log"
if dmesg | grep -E 'BUG|WARNING|Oops|rcu.*stall|general protection|refcount_t|use-after-free|Call Trace' >/tmp/klog; then
	bad "kernel log is clean: $(head -5 /tmp/klog)"
	dmesg | tail -60
else
	ok "kernel log is clean"
fi
dmesg | grep 'portal_nfs: \(loaded\|unloaded\)' | tail -2 | sed 's/^/# /'

if [ $FAIL -eq 0 ]; then echo "RESULT: PASS ($PASS checks)"; else echo "RESULT: FAIL ($FAIL of $((PASS + FAIL)) checks)"; fi
