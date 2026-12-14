// SPDX-License-Identifier: GPL-2.0
/*
 * portal_nfs - group-limit fix and per-directory group/permission rules for NFS clients.
 *
 * AUTH_SYS carries one primary gid and at most 16 supplementary gids, so a user in more
 * groups than that is refused by the server on directories of the groups that fall off the
 * list. This module is given a list of directories on the server ("nodes"), each with a
 * group and what the group and everybody else may do there. It wraps the VFS entry points
 * of the NFS client (v3 and v4 share them) and, for the duration of one call:
 *
 *   1. replaces the caller's fsgid with the gid of the object being operated on, if that gid
 *      is the group of a node and the caller really is a member (checked against the full
 *      local group list). The uid is never changed, so the server keeps enforcing
 *      everything else;
 *   2. below a node, makes new objects, chmod, chgrp and rename end up with the group and
 *      the group/other permission bits of the node. The node is the first listed directory
 *      going up from the object. Nothing is rewritten anywhere else;
 *   3. refuses with EPERM, to everyone including root, to rmdir a listed directory, to
 *      rename one, or to rename anything onto one. They are the portal's volumes, made and
 *      removed only from its own machine, which does not load this module. What is inside
 *      them, and the directories on the way to them, are not protected.
 *
 * Nothing is needed on the server. Anything the module does not recognise is passed through
 * untouched, so the failure mode is stock NFS behaviour.
 */
#define pr_fmt(fmt) KBUILD_MODNAME ": " fmt

#include <linux/cred.h>
#include <linux/ctype.h>
#include <linux/dcache.h>
#include <linux/delay.h>
#include <linux/fs.h>
#include <linux/ftrace.h>
#include <linux/hash.h>
#include <linux/hashtable.h>
#include <linux/in.h>
#include <linux/in6.h>
#include <linux/inet.h>
#include <linux/jhash.h>
#include <linux/kallsyms.h>
#include <linux/kprobes.h>
#include <linux/limits.h>
#include <linux/list.h>
#include <linux/log2.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/namei.h>
#include <linux/nfs_fs.h>
#include <linux/nfs_fs_sb.h>
#include <linux/overflow.h>
#include <linux/percpu.h>
#include <linux/proc_fs.h>
#include <linux/rcupdate.h>
#include <linux/seq_file.h>
#include <linux/slab.h>
#include <linux/socket.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <linux/uidgid.h>
#include <linux/version.h>
#include <linux/workqueue.h>

/*
 * From fs/nfs/internal.h, which is not installed: the path of a dentry the way the server
 * knows it, "host:/export/dir/name". The prototype has been this one since 3.4.
 */
#define PN_NFS_PATH_CANONICAL 1
extern char *nfs_path(char **p, struct dentry *dentry, char *buffer, ssize_t buflen, unsigned int flags);

/* ---- kernel version differences ------------------------------------------------------ */

#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
#define PN_IDMAP_P struct mnt_idmap *idmap,
#define PN_IDMAP_A idmap,
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 12, 0)
#define PN_IDMAP_P struct user_namespace *idmap,
#define PN_IDMAP_A idmap,
#else
#define PN_IDMAP_P
#define PN_IDMAP_A
#endif

/* For the SETATTR we issue ourselves from hooks that are not handed an idmap. */
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 3, 0)
#define PN_IDMAP_NOP &nop_mnt_idmap,
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 12, 0)
#define PN_IDMAP_NOP &init_user_ns,
#else
#define PN_IDMAP_NOP
#endif

/* ->mkdir returns the dentry since 6.15. */
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 15, 0)
#define PN_MKDIR_RET struct dentry *
#define PN_MKDIR_DENTRY
#else
#define PN_MKDIR_RET int
#endif

/* ->d_revalidate is handed the parent and the name since 6.14. */
#if LINUX_VERSION_CODE >= KERNEL_VERSION(6, 14, 0)
#define PN_REVAL_P struct inode *dir, const struct qstr *name, struct dentry *dentry, unsigned int flags
#define PN_REVAL_A dir, name, dentry, flags
#define PN_REVAL_GID(dentry) (dir->i_gid)
#else
#define PN_REVAL_P struct dentry *dentry, unsigned int flags
#define PN_REVAL_A dentry, flags
#define PN_REVAL_GID(dentry) pn_parent_gid(dentry)
#endif

#if LINUX_VERSION_CODE >= KERNEL_VERSION(5, 11, 0)
#define PN_FREGS struct ftrace_regs
#define PN_FL_RECURSION FTRACE_OPS_FL_RECURSION
#else
#define PN_FREGS struct pt_regs
#define PN_FL_RECURSION 0
#endif

#if defined(ftrace_regs_set_instruction_pointer) && defined(CONFIG_HAVE_DYNAMIC_FTRACE_WITH_ARGS)
#define pn_set_ip(fregs, ip) ftrace_regs_set_instruction_pointer(fregs, ip)
#elif LINUX_VERSION_CODE >= KERNEL_VERSION(5, 11, 0)
#define pn_set_ip(fregs, ip) ftrace_instruction_pointer_set(fregs, ip)
#else
#define pn_set_ip(regs, ip) ((regs)->ip = (ip))
#endif

#ifdef CONFIG_HAVE_DYNAMIC_FTRACE_WITH_ARGS
#define PN_FL_REGS 0
#else
#define PN_FL_REGS FTRACE_OPS_FL_SAVE_REGS
#endif

/* ---- configuration -------------------------------------------------------------------- */

static bool pn_enabled = true;
module_param_named(enabled, pn_enabled, bool, 0644);
MODULE_PARM_DESC(enabled, "Master switch; when off every call is passed through");

static bool pn_rewrite = true;
module_param_named(rewrite, pn_rewrite, bool, 0644);
MODULE_PARM_DESC(rewrite, "Apply the group and permission bits of the listed directories below them");

enum {
	PN_ST_OVERRIDE, /* calls that ran with a replaced fsgid */
	PN_ST_CRED_NEW, /* override creds built (cache misses) */
	PN_ST_RCU_RETRY, /* RCU-walk calls sent back to ref-walk */
	PN_ST_MODE, /* create/chmod/chgrp arguments rewritten */
	PN_ST_FIXUP, /* follow-up SETATTR after create or rename */
	PN_ST_FIXUP_ERR,
	PN_ST_LOOKUP, /* paths looked up in the node table */
	PN_ST_STEP, /* table entries examined for those */
	PN_ST_HIT, /* lookups that found a governing node */
	PN_ST_REFUSED, /* rmdir and rename of a listed directory refused */
	PN_ST_MAX
};
static const char *const pn_stat_names[PN_ST_MAX] = { "override",  "cred_new",	  "rcu_retry",
						      "mode_rewrite", "fixup",	  "fixup_err",
						      "node_lookup", "node_step", "node_hit",
						      "refused" };
static DEFINE_PER_CPU(unsigned long[PN_ST_MAX], pn_stats);
#define pn_count(which) this_cpu_inc(pn_stats[which])
#define pn_count_n(which, n) this_cpu_add(pn_stats[which], n)

static int pn_stats_get(char *buffer, const struct kernel_param *kp)
{
	int i, cpu, len = 0;

	for (i = 0; i < PN_ST_MAX; i++) {
		unsigned long sum = 0;

		for_each_possible_cpu(cpu)
			sum += per_cpu(pn_stats[i], cpu);
		len += scnprintf(buffer + len, PAGE_SIZE - len, "%s %lu\n", pn_stat_names[i], sum);
	}
	return len;
}

static const struct kernel_param_ops pn_stats_ops = { .get = pn_stats_get };
module_param_cb(stats, &pn_stats_ops, NULL, 0444);

/* ---- node table ----------------------------------------------------------------------- */

/*
 * The directories the module manages, named the way the server knows them: "address:/path".
 * They are kept as a tree of path components below one entry per server address, and every
 * entry of that tree sits in one hash table keyed by (parent, name).
 *
 * The node that governs an object is the first listed directory met when going up from it.
 * It is found the other way round: the tree is walked downwards next to the object's path,
 * remembering the last listed directory passed. The walk ends where the path leaves the
 * tree, so it costs one hash probe per component of the listed directories, however many
 * directories are listed.
 *
 * A table is immutable once it is visible; a new list replaces the whole table.
 */
enum { PN_NONE, PN_RO, PN_RW };

struct pn_rule {
	kgid_t gid;
	u8 group; /* PN_RO or PN_RW */
	u8 other; /* PN_NONE, PN_RO or PN_RW */
};

struct pn_node {
	struct hlist_node hash;
	struct list_head listed; /* pn_table.listed, in the order written */
	const struct pn_node *parent; /* NULL for a server address */
	char *text; /* "address:/path" as written; listed nodes only */
	struct pn_rule rule;
	u32 key;
	bool is_listed;
	u16 len;
	char name[];
};

struct pn_table {
	struct hlist_head *buckets;
	unsigned int bits;
	unsigned int nnodes, nlisted;
	struct list_head listed;
	u32 *gids; /* open-addressed set of the gids in use; 0 is a free slot */
	u32 gid_mask;
};

#define PN_TAB_MIN_BITS 6
#define PN_NODES_MAX (1U << 20)

static struct pn_table __rcu *pn_tab;
static DEFINE_MUTEX(pn_tab_mutex); /* writers, and readers that sleep */

static u32 pn_node_key(const struct pn_node *parent, const void *name, unsigned int len)
{
	return jhash(name, len, hash_ptr(parent, 32));
}

static struct pn_node *pn_child(const struct pn_table *t, const struct pn_node *parent, const void *name,
				unsigned int len, unsigned int *steps)
{
	u32 key = pn_node_key(parent, name, len);
	struct pn_node *n;

	hlist_for_each_entry(n, &t->buckets[key & ((1U << t->bits) - 1)], hash) {
		if (steps)
			(*steps)++;
		if (n->key == key && n->parent == parent && n->len == len && !memcmp(n->name, name, len))
			return n;
	}
	return NULL;
}

static struct pn_table *pn_tab_alloc(void)
{
	struct pn_table *t = kzalloc(sizeof(*t), GFP_KERNEL);

	if (!t)
		return NULL;
	t->bits = PN_TAB_MIN_BITS;
	t->buckets = kvcalloc(1U << t->bits, sizeof(*t->buckets), GFP_KERNEL);
	if (!t->buckets) {
		kfree(t);
		return NULL;
	}
	INIT_LIST_HEAD(&t->listed);
	return t;
}

static void pn_tab_free(struct pn_table *t)
{
	struct hlist_node *tmp;
	struct pn_node *n;
	unsigned int i;

	if (!t)
		return;
	for (i = 0; i < 1U << t->bits; i++) {
		hlist_for_each_entry_safe(n, tmp, &t->buckets[i], hash) {
			kfree(n->text);
			kfree(n);
		}
		if (!(i & 1023))
			cond_resched();
	}
	kvfree(t->buckets);
	kvfree(t->gids);
	kfree(t);
}

/* As many buckets as entries keeps the chains short. Only while the table is private. */
static void pn_tab_grow(struct pn_table *t)
{
	unsigned int bits = t->bits + 1, i;
	struct hlist_head *buckets;
	struct hlist_node *tmp;
	struct pn_node *n;

	buckets = kvcalloc(1U << bits, sizeof(*buckets), GFP_KERNEL);
	if (!buckets)
		return; /* longer chains, still correct */
	for (i = 0; i < 1U << t->bits; i++) {
		hlist_for_each_entry_safe(n, tmp, &t->buckets[i], hash) {
			hlist_del(&n->hash);
			hlist_add_head(&n->hash, &buckets[n->key & ((1U << bits) - 1)]);
		}
	}
	kvfree(t->buckets);
	t->buckets = buckets;
	t->bits = bits;
}

/* The child @name of @parent, added if it is not there yet. */
static struct pn_node *pn_node_get(struct pn_table *t, const struct pn_node *parent, const void *name,
				   unsigned int len)
{
	struct pn_node *n = pn_child(t, parent, name, len, NULL);

	if (n)
		return n;
	if (t->nnodes >= PN_NODES_MAX)
		return ERR_PTR(-E2BIG);
	n = kzalloc(struct_size(n, name, len), GFP_KERNEL);
	if (!n)
		return ERR_PTR(-ENOMEM);
	n->parent = parent;
	n->key = pn_node_key(parent, name, len);
	n->len = len;
	memcpy(n->name, name, len);
	INIT_LIST_HEAD(&n->listed);
	hlist_add_head(&n->hash, &t->buckets[n->key & ((1U << t->bits) - 1)]);
	if (++t->nnodes > 1U << t->bits)
		pn_tab_grow(t);
	return n;
}

/* Server addresses are compared as 16 bytes, IPv4 in its IPv6-mapped form. */
static void pn_addr_v4(u8 key[16], const void *v4)
{
	memset(key, 0, 10);
	key[10] = 0xff;
	key[11] = 0xff;
	memcpy(key + 12, v4, 4);
}

static bool pn_addr_of(const struct sockaddr *sa, u8 key[16])
{
	switch (sa->sa_family) {
	case AF_INET:
		pn_addr_v4(key, &((const struct sockaddr_in *)sa)->sin_addr);
		return true;
	case AF_INET6:
		memcpy(key, &((const struct sockaddr_in6 *)sa)->sin6_addr, 16);
		return true;
	}
	return false;
}

/* "192.0.2.10:/path" or "[2001:db8::10]:/path": fills @key and returns the path, or NULL. */
static const char *pn_parse_addr(const char *spec, u8 key[16])
{
	const char *sep, *end;
	u8 v4[4];

	if (*spec == '[') {
		sep = strchr(spec, ']');
		if (!sep || sep[1] != ':' || !in6_pton(spec + 1, sep - spec - 1, key, -1, &end) || end != sep)
			return NULL;
		return sep + 2;
	}
	sep = strchr(spec, ':');
	if (!sep || !in4_pton(spec, sep - spec, v4, -1, &end) || end != sep)
		return NULL;
	pn_addr_v4(key, v4);
	return sep + 1;
}

static int pn_tab_add(struct pn_table *t, const struct pn_rule *rule, const char *spec, const char **why)
{
	const char *path;
	struct pn_node *n;
	u8 addr[16];

	path = pn_parse_addr(spec, addr);
	if (!path || *path != '/') {
		*why = "expected ADDRESS:/PATH with a numeric address";
		return -EINVAL;
	}
	n = pn_node_get(t, NULL, addr, sizeof(addr));
	while (!IS_ERR(n)) {
		unsigned int len;

		while (*path == '/')
			path++;
		if (!*path)
			break;
		len = strchrnul(path, '/') - path;
		if (len > NAME_MAX || (path[0] == '.' && (len == 1 || (len == 2 && path[1] == '.')))) {
			*why = "bad path component";
			return -EINVAL;
		}
		n = pn_node_get(t, n, path, len);
		path += len;
	}
	if (IS_ERR(n)) {
		*why = PTR_ERR(n) == -E2BIG ? "too many directories" : "out of memory";
		return PTR_ERR(n);
	}
	if (!n->parent) {
		*why = "the path must name a directory below /";
		return -EINVAL;
	}
	if (n->is_listed) {
		*why = "listed twice";
		return -EEXIST;
	}
	n->text = kstrdup(spec, GFP_KERNEL);
	if (!n->text) {
		*why = "out of memory";
		return -ENOMEM;
	}
	n->rule = *rule;
	n->is_listed = true;
	list_add_tail(&n->listed, &t->listed);
	t->nlisted++;
	return 0;
}

/* Last step before a table becomes visible: the set of gids it uses. */
static int pn_tab_seal(struct pn_table *t)
{
	unsigned long size = roundup_pow_of_two(2UL * t->nlisted + 2);
	struct pn_node *n;

	t->gids = kvcalloc(size, sizeof(*t->gids), GFP_KERNEL);
	if (!t->gids)
		return -ENOMEM;
	t->gid_mask = size - 1;
	list_for_each_entry(n, &t->listed, listed) {
		u32 g = __kgid_val(n->rule.gid), i = hash_32(g, 32) & t->gid_mask;

		while (t->gids[i] && t->gids[i] != g)
			i = (i + 1) & t->gid_mask;
		t->gids[i] = g;
	}
	return 0;
}

/* @gid is the group of a listed directory. */
static bool pn_gid_managed(kgid_t gid)
{
	const struct pn_table *t;
	bool hit = false;
	u32 g, i;

	if (!gid_valid(gid))
		return false;
	g = __kgid_val(gid);
	if (!g)
		return false;
	rcu_read_lock();
	t = rcu_dereference(pn_tab);
	if (t) {
		/* At most half of the slots are taken, so a free one ends the probe. */
		for (i = hash_32(g, 32) & t->gid_mask; t->gids[i]; i = (i + 1) & t->gid_mask) {
			if (t->gids[i] == g) {
				hit = true;
				break;
			}
		}
	}
	rcu_read_unlock();
	return hit;
}

/* The caller may act with this gid as primary: it is managed and they are a member. */
static bool pn_member(kgid_t gid)
{
	return pn_gid_managed(gid) && in_group_p(gid);
}

/* ---- /proc/fs/portal_nfs/nodes -------------------------------------------------------- */

/*
 * Reading shows the table. Writing builds a new one, a line per directory:
 *
 *	GID ro|rw none|ro|rw ADDRESS:/PATH
 *
 * and a final line "commit" puts it in place of the current one. Nothing changes without
 * that line, so a writer that dies half way leaves the old table in force. A line that is
 * refused poisons the open file: what was written through it can no longer be committed.
 */
#define PN_WRITE_MAX (1U << 20)
#define PN_LINE_MAX (PATH_MAX + 128)

struct pn_build {
	struct pn_table *tab; /* not visible yet */
	char *carry; /* a line still waiting for its newline */
	size_t carry_len;
	unsigned int line;
	bool failed;
};

static const char *const pn_mode_names[] = { [PN_NONE] = "none", [PN_RO] = "ro", [PN_RW] = "rw" };

static int pn_nodes_show(struct seq_file *m, void *v)
{
	const struct pn_table *t;
	const struct pn_node *n;

	mutex_lock(&pn_tab_mutex);
	t = rcu_dereference_protected(pn_tab, lockdep_is_held(&pn_tab_mutex));
	if (t) {
		list_for_each_entry(n, &t->listed, listed)
			seq_printf(m, "%u %s %s %s\n", __kgid_val(n->rule.gid), pn_mode_names[n->rule.group],
				   pn_mode_names[n->rule.other], n->text);
	}
	mutex_unlock(&pn_tab_mutex);
	return 0;
}

static int pn_nodes_open(struct inode *inode, struct file *file)
{
	return single_open(file, pn_nodes_show, NULL);
}

static int pn_commit(struct pn_build *b)
{
	struct pn_table *new = b->tab, *old;
	int ret;

	if (new) {
		ret = pn_tab_seal(new);
		if (ret)
			return ret;
	}
	old = rcu_replace_pointer(pn_tab, new, lockdep_is_held(&pn_tab_mutex));
	b->tab = NULL;
	synchronize_rcu();
	pn_tab_free(old);
	return 0;
}

static char *pn_token(char **cur)
{
	char *tok = skip_spaces(*cur), *end = tok;

	while (*end && !isspace(*end))
		end++;
	if (*end)
		*end++ = '\0';
	*cur = end;
	return tok;
}

static int pn_mode_parse(const char *s, u8 lowest)
{
	int i;

	for (i = lowest; i < ARRAY_SIZE(pn_mode_names); i++)
		if (!strcmp(s, pn_mode_names[i]))
			return i;
	return -1;
}

static int pn_build_line(struct pn_build *b, char *line)
{
	const char *why = "expected: GID ro|rw none|ro|rw ADDRESS:/PATH";
	char *gid, *group, *other;
	struct pn_rule rule;
	int ret = -EINVAL, m;
	u32 g;

	line = strim(line);
	if (!*line || *line == '#')
		return 0;
	if (!strcmp(line, "commit"))
		return pn_commit(b);

	gid = pn_token(&line);
	group = pn_token(&line);
	other = pn_token(&line);
	line = skip_spaces(line);
	if (kstrtou32(gid, 10, &g) || !*line)
		goto bad;
	/* gid 0 is never managed: it would turn "member of root" into a wildcard. */
	if (g == 0 || g == (u32)-1) {
		why = "this gid cannot be managed";
		goto bad;
	}
	rule.gid = KGIDT_INIT(g);
	m = pn_mode_parse(group, PN_RO);
	if (m < 0)
		goto bad;
	rule.group = m;
	m = pn_mode_parse(other, PN_NONE);
	if (m < 0)
		goto bad;
	rule.other = m;
	/* POSIX looks at the group bits alone for members, so others cannot have more. */
	if (rule.other > rule.group) {
		why = "others cannot have more than the group";
		goto bad;
	}
	if (!b->tab) {
		b->tab = pn_tab_alloc();
		if (!b->tab)
			return -ENOMEM;
	}
	ret = pn_tab_add(b->tab, &rule, line, &why);
	if (!ret)
		return 0;
bad:
	pr_warn("nodes: line %u: %s\n", b->line, why);
	return ret;
}

static ssize_t pn_nodes_write(struct file *file, const char __user *ubuf, size_t count, loff_t *ppos)
{
	struct seq_file *m = file->private_data;
	char *buf = NULL, *cur, *end, *nl;
	struct pn_build *b;
	ssize_t ret;

	count = min_t(size_t, count, PN_WRITE_MAX);
	if (!count)
		return 0;
	mutex_lock(&pn_tab_mutex);
	b = m->private;
	if (!b) {
		b = kzalloc(sizeof(*b), GFP_KERNEL);
		ret = -ENOMEM;
		if (!b)
			goto unlock;
		m->private = b;
	}
	ret = -EINVAL;
	if (b->failed)
		goto unlock;

	ret = -ENOMEM;
	buf = kvmalloc(b->carry_len + count + 1, GFP_KERNEL);
	if (!buf)
		goto fail;
	if (b->carry_len)
		memcpy(buf, b->carry, b->carry_len);
	ret = -EFAULT;
	if (copy_from_user(buf + b->carry_len, ubuf, count))
		goto fail;
	end = buf + b->carry_len + count;
	*end = '\0';
	kfree(b->carry);
	b->carry = NULL;
	b->carry_len = 0;

	for (cur = buf; (nl = memchr(cur, '\n', end - cur)) != NULL; cur = nl + 1) {
		*nl = '\0';
		b->line++;
		ret = pn_build_line(b, cur);
		if (ret)
			goto fail;
	}
	if (cur < end) {
		ret = -EINVAL;
		if (end - cur > PN_LINE_MAX) {
			pr_warn("nodes: line %u is too long\n", b->line + 1);
			goto fail;
		}
		ret = -ENOMEM;
		b->carry = kmemdup(cur, end - cur, GFP_KERNEL);
		if (!b->carry)
			goto fail;
		b->carry_len = end - cur;
	}
	ret = count;
	goto unlock;
fail:
	b->failed = true;
	pn_tab_free(b->tab);
	b->tab = NULL;
unlock:
	mutex_unlock(&pn_tab_mutex);
	kvfree(buf);
	return ret;
}

static int pn_nodes_release(struct inode *inode, struct file *file)
{
	struct seq_file *m = file->private_data;
	struct pn_build *b = m->private;

	if (b) {
		pn_tab_free(b->tab);
		kfree(b->carry);
		kfree(b);
	}
	return single_release(inode, file);
}

#if LINUX_VERSION_CODE >= KERNEL_VERSION(5, 6, 0)
static const struct proc_ops pn_nodes_ops = {
	.proc_open = pn_nodes_open,
	.proc_read = seq_read,
	.proc_lseek = seq_lseek,
	.proc_write = pn_nodes_write,
	.proc_release = pn_nodes_release,
};
#else
static const struct file_operations pn_nodes_ops = {
	.owner = THIS_MODULE,
	.open = pn_nodes_open,
	.read = seq_read,
	.llseek = seq_lseek,
	.write = pn_nodes_write,
	.release = pn_nodes_release,
};
#endif

#define PN_PROC_DIR "fs/portal_nfs"

static int pn_proc_init(void)
{
	if (!proc_mkdir(PN_PROC_DIR, NULL))
		return -ENOMEM;
	if (!proc_create(PN_PROC_DIR "/nodes", 0600, NULL, &pn_nodes_ops)) {
		remove_proc_subtree(PN_PROC_DIR, NULL);
		return -ENOMEM;
	}
	return 0;
}

static void pn_proc_exit(void)
{
	remove_proc_subtree(PN_PROC_DIR, NULL);
}

/* ---- override creds ------------------------------------------------------------------- */

/*
 * Derived creds are cached by the pointer of the cred they were cloned from. Each entry
 * holds a reference on that base cred, so the pointer cannot be recycled while the entry
 * lives. Lookups are lock-free because nfs_permission() and d_revalidate run in RCU walk.
 */
#define PN_CRED_BITS 8
#define PN_CRED_MAX 4096
#define PN_CRED_IDLE (30 * HZ)

struct pn_ent {
	struct hlist_node node;
	struct rcu_head rcu;
	const struct cred *base;
	const struct cred *over;
	kgid_t fsgid;
	kgid_t extra;
	unsigned long last;
};

static DEFINE_HASHTABLE(pn_creds, PN_CRED_BITS);
static DEFINE_SPINLOCK(pn_creds_lock);
static unsigned int pn_creds_n;

static u32 pn_cred_hash(const struct cred *base, kgid_t fsgid, kgid_t extra)
{
	return hash_ptr(base, 32) ^ hash_32(__kgid_val(fsgid), 32) ^ hash_32(__kgid_val(extra) + 1, 32);
}

static struct pn_ent *pn_cred_find(u32 key, const struct cred *base, kgid_t fsgid, kgid_t extra)
{
	struct pn_ent *e;

	hash_for_each_possible_rcu(pn_creds, e, node, key) {
		if (e->base == base && gid_eq(e->fsgid, fsgid) && gid_eq(e->extra, extra))
			return e;
	}
	return NULL;
}

/*
 * A clone of the current cred with fsgid replaced. With a valid @extra the supplementary
 * list is cut to 16 entries that are sure to contain it, since the wire format sends the
 * first 16 only (rename needs the groups of two directories at once).
 */
static const struct cred *pn_cred_make(kgid_t fsgid, kgid_t extra)
{
	struct cred *new = prepare_creds();

	if (!new)
		return NULL;
	new->fsgid = fsgid;
	if (gid_valid(extra)) {
		const struct group_info *old = new->group_info;
		struct group_info *gi;
		int i, n = 0;

		gi = groups_alloc(min_t(int, old->ngroups, 15) + 1);
		if (!gi) {
			abort_creds(new);
			return NULL;
		}
		gi->gid[n++] = extra;
		for (i = 0; i < old->ngroups && n < gi->ngroups; i++)
			if (!gid_eq(old->gid[i], extra))
				gi->gid[n++] = old->gid[i];
		gi->ngroups = n;
		groups_sort(gi);
		set_groups(new, gi);
		put_group_info(gi);
	}
	return new;
}

static void pn_ent_free(struct rcu_head *rcu)
{
	struct pn_ent *e = container_of(rcu, struct pn_ent, rcu);

	put_cred(e->base);
	put_cred(e->over);
	kfree(e);
}

/* Returns a referenced cred, or NULL (nothing cached and @may_sleep is false, or no memory). */
static const struct cred *pn_cred_get(kgid_t fsgid, kgid_t extra, bool may_sleep)
{
	const struct cred *base = current_cred(), *over = NULL;
	u32 key = pn_cred_hash(base, fsgid, extra);
	struct pn_ent *e, *dup;

	rcu_read_lock();
	e = pn_cred_find(key, base, fsgid, extra);
	if (e) {
		over = get_cred(e->over);
		if (e->last != jiffies)
			WRITE_ONCE(e->last, jiffies);
	}
	rcu_read_unlock();
	if (over || !may_sleep)
		return over;

	over = pn_cred_make(fsgid, extra);
	if (!over)
		return NULL;
	pn_count(PN_ST_CRED_NEW);
	e = kzalloc(sizeof(*e), GFP_KERNEL);
	if (!e)
		return over;
	e->base = get_cred(base);
	e->over = get_cred(over);
	e->fsgid = fsgid;
	e->extra = extra;
	e->last = jiffies;

	spin_lock(&pn_creds_lock);
	dup = pn_cred_find(key, base, fsgid, extra);
	if (!dup && pn_creds_n < PN_CRED_MAX) {
		hash_add_rcu(pn_creds, &e->node, key);
		pn_creds_n++;
		e = NULL;
	}
	spin_unlock(&pn_creds_lock);
	if (e) {
		/* Lost a race or the cache is full: use ours once without caching it. */
		put_cred(e->base);
		put_cred(e->over);
		kfree(e);
	}
	return over;
}

static void pn_cred_gc(bool all)
{
	struct hlist_node *tmp;
	struct pn_ent *e;
	int bkt;

	spin_lock(&pn_creds_lock);
	hash_for_each_safe(pn_creds, bkt, tmp, e, node) {
		if (all || time_after(jiffies, READ_ONCE(e->last) + PN_CRED_IDLE)) {
			hash_del_rcu(&e->node);
			pn_creds_n--;
			call_rcu(&e->rcu, pn_ent_free);
		}
	}
	spin_unlock(&pn_creds_lock);
}

static void pn_gc_work(struct work_struct *work);
static DECLARE_DELAYED_WORK(pn_gc, pn_gc_work);

static void pn_gc_work(struct work_struct *work)
{
	pn_cred_gc(false);
	schedule_delayed_work(&pn_gc, PN_CRED_IDLE);
}

struct pn_scope {
	const struct cred *over;
	const struct cred *old;
};

/*
 * Switch to @fsgid (and make sure @extra is on the wire) for the calls that follow.
 * Returns -ECHILD when that needs an allocation the caller's context cannot do; the VFS
 * then repeats the walk in a context that can.
 */
static int pn_enter2(struct pn_scope *s, kgid_t fsgid, kgid_t extra, bool may_sleep)
{
	s->over = NULL;
	if (gid_eq(fsgid, current_fsgid()) && !gid_valid(extra))
		return 0;
	s->over = pn_cred_get(fsgid, extra, may_sleep);
	if (!s->over) {
		if (may_sleep)
			return 0; /* out of memory: stock behaviour */
		pn_count(PN_ST_RCU_RETRY);
		return -ECHILD;
	}
	s->old = override_creds(s->over);
	pn_count(PN_ST_OVERRIDE);
	return 0;
}

/* Act with @gid as primary gid if the caller is a member of that managed group. */
static int pn_enter(struct pn_scope *s, kgid_t gid, bool may_sleep)
{
	s->over = NULL;
	if (!READ_ONCE(pn_enabled) || !pn_member(gid))
		return 0;
	return pn_enter2(s, gid, INVALID_GID, may_sleep);
}

static void pn_leave(struct pn_scope *s)
{
	if (s->over) {
		revert_creds(s->old);
		put_cred(s->over);
	}
}

/*
 * One call that the server checks against two objects: both directories of a rename, or a
 * parent (LOOKUP) and the child directory itself (GETATTR; on NFSv4 this may carry a
 * directory delegation request, which wants read access). One goes out as primary gid, the
 * other is guaranteed a place in the supplementary list.
 */
static int pn_enter_pair(struct pn_scope *s, kgid_t a, kgid_t b, bool may_sleep)
{
	s->over = NULL;
	if (!READ_ONCE(pn_enabled))
		return 0;
	if (!pn_member(a)) {
		a = b;
		b = INVALID_GID;
		if (!pn_member(a))
			return 0;
	}
	if (gid_eq(a, b) || !pn_member(b))
		b = INVALID_GID;
	return pn_enter2(s, a, b, may_sleep);
}

/*
 * NFS sends READDIR, and on current kernels everything done through an open file, with
 * file->f_cred. The VFS filled that in before any NFS code ran, so while the file is still
 * being opened, and private to the opener, it is replaced by the cred in effect.
 */
static void pn_file_cred(struct file *filp, const struct pn_scope *s)
{
	const struct cred *old = filp->f_cred;

	if (!s->over || old == s->over)
		return;
	filp->f_cred = get_cred(s->over);
	put_cred(old);
}

/* ---- rules ---------------------------------------------------------------------------- */

/*
 * Group and other bits as the node says; owner bits, setuid and sticky stay as requested.
 * A directory is searchable by whoever may read it and carries setgid, so that the group
 * also propagates for clients without this module. A non-directory only gets execute where
 * its owner has it, so data files do not turn executable.
 */
static umode_t pn_rule_mode(umode_t mode, const struct pn_rule *r, bool isdir)
{
	static const umode_t rwx[] = { [PN_NONE] = 0, [PN_RO] = 05, [PN_RW] = 07 };
	umode_t bits = (rwx[r->group] << 3) | rwx[r->other];

	mode &= ~(S_IRWXG | S_IRWXO);
	if (isdir)
		return mode | bits | S_ISGID;
	if (!(mode & S_IXUSR))
		bits &= ~(S_IXGRP | S_IXOTH);
	return mode | bits;
}

/*
 * nfs_path() expects a dentry that was reached from a mount, whose topmost ancestor holds
 * the device name. One obtained from a file handle has none, and nfs_path() warns.
 */
static bool pn_has_devname(struct dentry *dentry)
{
	struct dentry *parent;
	bool ret;

	rcu_read_lock();
	while ((parent = READ_ONCE(dentry->d_parent)) != dentry)
		dentry = parent;
	ret = READ_ONCE(dentry->d_fsdata) && !(READ_ONCE(dentry->d_flags) & DCACHE_NFSFS_RENAMED);
	rcu_read_unlock();
	return ret;
}

/*
 * The node of @dentry, which need not exist yet, found by walking the table next to its path
 * on the server. Without @exact that is the node that governs it: the first listed directory
 * going up from it, itself included. With @exact it is @dentry itself or nothing. Where the
 * export is mounted, and whether a directory inside it was mounted instead, makes no
 * difference. Copies the node's rule to @r. May sleep.
 */
static bool pn_find(struct dentry *dentry, bool exact, struct pn_rule *r)
{
	const struct nfs_server *server = NFS_SB(dentry->d_sb);
	const struct pn_node *n, *hit = NULL;
	const struct pn_table *t;
	unsigned int steps = 0;
	char *buf, *path, *p;
	u8 addr[16];
	bool known;

	if (!pn_addr_of((const struct sockaddr *)&server->nfs_client->cl_addr, addr))
		return false;
	/* Other servers cost one probe and no path. */
	rcu_read_lock();
	t = rcu_dereference(pn_tab);
	known = t && pn_child(t, NULL, addr, sizeof(addr), NULL);
	rcu_read_unlock();
	if (!known || !pn_has_devname(dentry))
		return false;

	buf = kmalloc(PATH_MAX, GFP_KERNEL);
	if (!buf)
		return false;
	path = nfs_path(&p, dentry, buf, PATH_MAX, PN_NFS_PATH_CANONICAL);
	if (IS_ERR(path))
		goto out;
	/* "host:/export/dir/name" or "[host]:/export/dir/name"; the address was matched above. */
	p = path;
	if (*p == '[')
		p = strchrnul(p, ']');
	p = strchr(p, ':');
	if (!p)
		goto out;
	p++;

	rcu_read_lock();
	t = rcu_dereference(pn_tab);
	n = t ? pn_child(t, NULL, addr, sizeof(addr), &steps) : NULL;
	while (n) {
		unsigned int len;

		while (*p == '/')
			p++;
		if (!*p)
			break;
		len = strchrnul(p, '/') - p;
		n = pn_child(t, n, p, len, &steps);
		if (n && n->is_listed)
			hit = n;
		p += len;
	}
	/* @n is still set only if the walk used up the path: then it is @dentry's own entry. */
	if (exact && hit != n)
		hit = NULL;
	if (hit)
		*r = hit->rule;
	rcu_read_unlock();
	pn_count(PN_ST_LOOKUP);
	pn_count_n(PN_ST_STEP, steps);
	if (hit)
		pn_count(PN_ST_HIT);
out:
	kfree(buf);
	return hit != NULL;
}

/* The node that governs @dentry, for the group and permission rules. May sleep. */
static bool pn_rule_of(struct dentry *dentry, struct pn_rule *r)
{
	if (!READ_ONCE(pn_enabled) || !READ_ONCE(pn_rewrite) || uid_eq(current_fsuid(), GLOBAL_ROOT_UID))
		return false;
	return pn_find(dentry, false, r);
}

/*
 * The listed directories themselves belong to the portal, which makes, renames and removes
 * them from a machine that does not load this module. Here nobody, root included, may
 * remove one, rename one, or rename something onto one. @dentry may be negative: a name that
 * is a listed directory is refused whether or not the directory is there. May sleep.
 */
static bool pn_refuse(struct dentry *dentry)
{
	struct pn_rule r;

	if (!READ_ONCE(pn_enabled) || !pn_find(dentry, true, &r))
		return false;
	pn_count(PN_ST_REFUSED);
	return true;
}

/*
 * Outside the nodes only the 16-group limit is lifted: @gid is put where the server will
 * see it and the primary gid stays what it was, so that nothing else changes.
 */
static int pn_enter_extra(struct pn_scope *s, kgid_t gid, bool may_sleep)
{
	s->over = NULL;
	if (!READ_ONCE(pn_enabled) || gid_eq(gid, current_fsgid()) || !pn_member(gid))
		return 0;
	return pn_enter2(s, current_fsgid(), gid, may_sleep);
}

/*
 * For the calls that make @dentry in @dir. Below a node the new object is to belong to the
 * node's group, so that goes out as primary gid, next to the group of the directory, which
 * is what the server checks write access against. Returns whether a node governs it.
 */
static bool pn_enter_new(struct pn_scope *s, struct pn_rule *r, const struct inode *dir, struct dentry *dentry)
{
	if (pn_rule_of(dentry, r)) {
		pn_enter_pair(s, r->gid, dir->i_gid, true);
		return true;
	}
	pn_enter_extra(s, dir->i_gid, true);
	return false;
}

static __maybe_unused kgid_t pn_parent_gid(struct dentry *dentry)
{
	kgid_t gid = INVALID_GID;
	struct inode *dir;

	rcu_read_lock();
	dir = d_inode_rcu(READ_ONCE(dentry->d_parent));
	if (dir)
		gid = dir->i_gid;
	rcu_read_unlock();
	return gid;
}

/* The gid of @dentry if it is a directory. Safe in RCU walk. */
static kgid_t pn_dir_gid(struct dentry *dentry)
{
	kgid_t gid = INVALID_GID;
	struct inode *inode;

	rcu_read_lock();
	inode = d_inode_rcu(dentry);
	if (inode && S_ISDIR(inode->i_mode))
		gid = inode->i_gid;
	rcu_read_unlock();
	return gid;
}

/* ---- wrappers -------------------------------------------------------------------------- */

/* Calls in flight, so that unloading can wait for them. */
static DEFINE_PER_CPU(long, pn_active);
#define PN_IN() this_cpu_inc(pn_active)
#define PN_OUT() this_cpu_dec(pn_active)

static int pn_nfs_permission(PN_IDMAP_P struct inode *inode, int mask);
static int pn_nfs_setattr(PN_IDMAP_P struct dentry *dentry, struct iattr *attr);
static struct dentry *pn_nfs_lookup(struct inode *dir, struct dentry *dentry, unsigned int flags);
static int pn_nfs_lookup_revalidate(PN_REVAL_P);
static int pn_nfs4_lookup_revalidate(PN_REVAL_P);
static int pn_nfs_atomic_open(struct inode *dir, struct dentry *dentry, struct file *file, unsigned int open_flags,
			      umode_t mode);
static int pn_nfs_atomic_open_v23(struct inode *dir, struct dentry *dentry, struct file *file,
				  unsigned int open_flags, umode_t mode);
static int pn_nfs_create(PN_IDMAP_P struct inode *dir, struct dentry *dentry, umode_t mode, bool excl);
static PN_MKDIR_RET pn_nfs_mkdir(PN_IDMAP_P struct inode *dir, struct dentry *dentry, umode_t mode);
static int pn_nfs_mknod(PN_IDMAP_P struct inode *dir, struct dentry *dentry, umode_t mode, dev_t rdev);
static int pn_nfs_symlink(PN_IDMAP_P struct inode *dir, struct dentry *dentry, const char *symname);
static int pn_nfs_link(struct dentry *old_dentry, struct inode *dir, struct dentry *dentry);
static int pn_nfs_unlink(struct inode *dir, struct dentry *dentry);
static int pn_nfs_rmdir(struct inode *dir, struct dentry *dentry);
static int pn_nfs_rename(PN_IDMAP_P struct inode *old_dir, struct dentry *old_dentry, struct inode *new_dir,
			 struct dentry *new_dentry, unsigned int flags);
static struct nfs_open_context *pn_alloc_nfs_open_context(struct dentry *dentry, fmode_t f_mode,
							   struct file *filp);
static int pn_nfs_opendir(struct inode *inode, struct file *filp);
static int pn_nfs_readdir(struct file *file, struct dir_context *ctx);
static int pn_nfs_weak_revalidate(struct dentry *dentry, unsigned int flags);
static int pn_nfs_getattr(PN_IDMAP_P const struct path *path, struct kstat *stat, u32 request_mask,
			  unsigned int query_flags);

/* The declarations in <linux/nfs_fs.h> catch a signature change at build time. */
static typeof(&nfs_permission) orig_nfs_permission;
static typeof(&nfs_setattr) orig_nfs_setattr;
static typeof(&alloc_nfs_open_context) orig_alloc_nfs_open_context;
static typeof(&pn_nfs_lookup) orig_nfs_lookup;
static typeof(&pn_nfs_lookup_revalidate) orig_nfs_lookup_revalidate;
static typeof(&pn_nfs4_lookup_revalidate) orig_nfs4_lookup_revalidate;
static typeof(&pn_nfs_atomic_open) orig_nfs_atomic_open;
static typeof(&pn_nfs_atomic_open_v23) orig_nfs_atomic_open_v23;
static typeof(&pn_nfs_create) orig_nfs_create;
static typeof(&pn_nfs_mkdir) orig_nfs_mkdir;
static typeof(&pn_nfs_mknod) orig_nfs_mknod;
static typeof(&pn_nfs_symlink) orig_nfs_symlink;
static typeof(&pn_nfs_link) orig_nfs_link;
static typeof(&pn_nfs_unlink) orig_nfs_unlink;
static typeof(&pn_nfs_rmdir) orig_nfs_rmdir;
static typeof(&pn_nfs_rename) orig_nfs_rename;
static typeof(&pn_nfs_opendir) orig_nfs_opendir;
static typeof(&pn_nfs_readdir) orig_nfs_readdir;
static typeof(&pn_nfs_weak_revalidate) orig_nfs_weak_revalidate;
static typeof(&nfs_getattr) orig_nfs_getattr;

static int pn_nfs_permission(PN_IDMAP_P struct inode *inode, int mask)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	ret = pn_enter(&s, inode->i_gid, !(mask & MAY_NOT_BLOCK));
	if (!ret) {
		ret = orig_nfs_permission(PN_IDMAP_A inode, mask);
		pn_leave(&s);
	}
	PN_OUT();
	return ret;
}

/*
 * Bring @dentry in line with the node that governs it by a SETATTR of our own. Used where
 * rewriting the arguments is not enough: the client or the server applied a umask after us,
 * the directory handed down another group, or the object was moved in from elsewhere.
 * @locked: the caller holds i_rwsem.
 */
static void pn_fixup(PN_IDMAP_P const struct pn_rule *r, struct dentry *dentry, bool locked)
{
	struct inode *inode = d_inode(dentry);
	struct iattr attr = {};
	struct pn_scope s;
	umode_t want;
	int ret;

	if (!inode || S_ISLNK(inode->i_mode))
		return;
	want = pn_rule_mode(inode->i_mode, r, S_ISDIR(inode->i_mode));
	if (want != inode->i_mode) {
		attr.ia_valid |= ATTR_MODE;
		attr.ia_mode = want;
	}
	/* The server only lets the owner hand a file to a group they are in. */
	if (!gid_eq(inode->i_gid, r->gid) && in_group_p(r->gid)) {
		attr.ia_valid |= ATTR_GID;
		attr.ia_gid = r->gid;
	}
	if (!attr.ia_valid)
		return;
	attr.ia_valid |= ATTR_CTIME;

	pn_enter_pair(&s, r->gid, inode->i_gid, true);
	if (!locked)
		inode_lock(inode);
	ret = orig_nfs_setattr(PN_IDMAP_A dentry, &attr);
	if (!locked)
		inode_unlock(inode);
	pn_leave(&s);
	pn_count(ret ? PN_ST_FIXUP_ERR : PN_ST_FIXUP);
}

static int pn_nfs_setattr(PN_IDMAP_P struct dentry *dentry, struct iattr *attr)
{
	struct inode *inode = d_inode(dentry);
	kgid_t gid = inode->i_gid;
	struct pn_scope s;
	struct pn_rule r;
	int ret;

	PN_IN();
	/* chmod and chgrp below a node end up with what the node says, whatever was asked. */
	if ((attr->ia_valid & (ATTR_MODE | ATTR_GID)) && !S_ISLNK(inode->i_mode) && pn_rule_of(dentry, &r)) {
		if (attr->ia_valid & ATTR_MODE)
			attr->ia_mode = pn_rule_mode((attr->ia_mode & S_IALLUGO) | (inode->i_mode & S_IFMT), &r,
						     S_ISDIR(inode->i_mode));
		if (attr->ia_valid & ATTR_GID) {
			attr->ia_gid = r.gid;
			gid = r.gid;
		}
		pn_count(PN_ST_MODE);
	}
	/* A chmod by someone the server does not see in the file's group would drop setgid. */
	pn_enter_pair(&s, gid, inode->i_gid, true);
	ret = orig_nfs_setattr(PN_IDMAP_A dentry, attr);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

static struct dentry *pn_nfs_lookup(struct inode *dir, struct dentry *dentry, unsigned int flags)
{
	struct dentry *ret;
	struct pn_scope s;

	PN_IN();
	pn_enter(&s, dir->i_gid, true);
	ret = orig_nfs_lookup(dir, dentry, flags);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

static int pn_nfs_lookup_revalidate(PN_REVAL_P)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	ret = pn_enter_pair(&s, PN_REVAL_GID(dentry), pn_dir_gid(dentry), !(flags & LOOKUP_RCU));
	if (!ret) {
		ret = orig_nfs_lookup_revalidate(PN_REVAL_A);
		pn_leave(&s);
	}
	PN_OUT();
	return ret;
}

static int pn_nfs4_lookup_revalidate(PN_REVAL_P)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	ret = pn_enter_pair(&s, PN_REVAL_GID(dentry), pn_dir_gid(dentry), !(flags & LOOKUP_RCU));
	if (!ret) {
		ret = orig_nfs4_lookup_revalidate(PN_REVAL_A);
		pn_leave(&s);
	}
	PN_OUT();
	return ret;
}

static int pn_do_atomic_open(typeof(&pn_nfs_atomic_open) orig, struct inode *dir, struct dentry *dentry,
			     struct file *file, unsigned int open_flags, umode_t mode)
{
	bool ruled = false;
	struct pn_scope s;
	struct pn_rule r;
	int ret;

	if (open_flags & O_CREAT) {
		ruled = pn_enter_new(&s, &r, dir, dentry);
		if (ruled) {
			mode = pn_rule_mode(mode, &r, false);
			pn_count(PN_ST_MODE);
		}
	} else {
		pn_enter(&s, dir->i_gid, true);
	}
	/* The open context is allocated in there with our cred already current, so here. */
	pn_file_cred(file, &s);
	ret = orig(dir, dentry, file, open_flags, mode);
	pn_leave(&s);
	if (!ret && ruled && (file->f_mode & FMODE_CREATED))
		pn_fixup(PN_IDMAP_NOP &r, (file->f_mode & FMODE_OPENED) ? file->f_path.dentry : dentry, false);
	return ret;
}

static int pn_nfs_atomic_open(struct inode *dir, struct dentry *dentry, struct file *file, unsigned int open_flags,
			      umode_t mode)
{
	int ret;

	PN_IN();
	ret = pn_do_atomic_open(orig_nfs_atomic_open, dir, dentry, file, open_flags, mode);
	PN_OUT();
	return ret;
}

/* NFSv2/v3 create through here since 6.10; older kernels do not have it. */
static int pn_nfs_atomic_open_v23(struct inode *dir, struct dentry *dentry, struct file *file,
				  unsigned int open_flags, umode_t mode)
{
	int ret;

	PN_IN();
	ret = pn_do_atomic_open(orig_nfs_atomic_open_v23, dir, dentry, file, open_flags, mode);
	PN_OUT();
	return ret;
}

static int pn_nfs_create(PN_IDMAP_P struct inode *dir, struct dentry *dentry, umode_t mode, bool excl)
{
	struct pn_scope s;
	struct pn_rule r;
	bool ruled;
	int ret;

	PN_IN();
	ruled = pn_enter_new(&s, &r, dir, dentry);
	if (ruled) {
		mode = pn_rule_mode(mode, &r, false);
		pn_count(PN_ST_MODE);
	}
	ret = orig_nfs_create(PN_IDMAP_A dir, dentry, mode, excl);
	pn_leave(&s);
	if (!ret && ruled)
		pn_fixup(PN_IDMAP_A &r, dentry, false);
	PN_OUT();
	return ret;
}

static PN_MKDIR_RET pn_nfs_mkdir(PN_IDMAP_P struct inode *dir, struct dentry *dentry, umode_t mode)
{
	PN_MKDIR_RET ret;
	struct pn_scope s;
	struct pn_rule r;
	bool ruled;

	PN_IN();
	ruled = pn_enter_new(&s, &r, dir, dentry);
	if (ruled) {
		mode = pn_rule_mode(mode, &r, true);
		pn_count(PN_ST_MODE);
	}
	ret = orig_nfs_mkdir(PN_IDMAP_A dir, dentry, mode);
	pn_leave(&s);
#ifdef PN_MKDIR_DENTRY
	if (ruled && !IS_ERR(ret))
		pn_fixup(PN_IDMAP_A &r, ret ? ret : dentry, false);
#else
	if (ruled && !ret)
		pn_fixup(PN_IDMAP_A &r, dentry, false);
#endif
	PN_OUT();
	return ret;
}

static int pn_nfs_mknod(PN_IDMAP_P struct inode *dir, struct dentry *dentry, umode_t mode, dev_t rdev)
{
	struct pn_scope s;
	struct pn_rule r;
	bool ruled;
	int ret;

	PN_IN();
	ruled = pn_enter_new(&s, &r, dir, dentry);
	if (ruled) {
		mode = pn_rule_mode(mode, &r, false);
		pn_count(PN_ST_MODE);
	}
	ret = orig_nfs_mknod(PN_IDMAP_A dir, dentry, mode, rdev);
	pn_leave(&s);
	if (!ret && ruled)
		pn_fixup(PN_IDMAP_A &r, dentry, false);
	PN_OUT();
	return ret;
}

static int pn_nfs_symlink(PN_IDMAP_P struct inode *dir, struct dentry *dentry, const char *symname)
{
	struct pn_scope s;
	struct pn_rule r;
	int ret;

	PN_IN();
	pn_enter_new(&s, &r, dir, dentry);
	ret = orig_nfs_symlink(PN_IDMAP_A dir, dentry, symname);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

static int pn_nfs_link(struct dentry *old_dentry, struct inode *dir, struct dentry *dentry)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	pn_enter(&s, dir->i_gid, true);
	ret = orig_nfs_link(old_dentry, dir, dentry);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

static int pn_nfs_unlink(struct inode *dir, struct dentry *dentry)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	pn_enter(&s, dir->i_gid, true);
	ret = orig_nfs_unlink(dir, dentry);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

static int pn_nfs_rmdir(struct inode *dir, struct dentry *dentry)
{
	struct pn_scope s;
	int ret = -EPERM;

	PN_IN();
	if (!pn_refuse(dentry)) {
		pn_enter(&s, dir->i_gid, true);
		ret = orig_nfs_rmdir(dir, dentry);
		pn_leave(&s);
	}
	PN_OUT();
	return ret;
}

static int pn_nfs_rename(PN_IDMAP_P struct inode *old_dir, struct dentry *old_dentry, struct inode *new_dir,
			 struct dentry *new_dentry, unsigned int flags)
{
	struct pn_scope s;
	struct pn_rule r;
	bool ruled;
	int ret;

	PN_IN();
	/* Neither side may be a listed directory, so that covers RENAME_EXCHANGE too. */
	if (pn_refuse(old_dentry) || pn_refuse(new_dentry)) {
		PN_OUT();
		return -EPERM;
	}
	/* The node of where it is going, looked up while that name is still the new dentry's. */
	ruled = old_dir != new_dir && !(flags & RENAME_EXCHANGE) && pn_rule_of(new_dentry, &r);
	/* The server checks write access to both directories with one credential. */
	pn_enter_pair(&s, new_dir->i_gid, old_dir->i_gid, true);
	ret = orig_nfs_rename(PN_IDMAP_A old_dir, old_dentry, new_dir, new_dentry, flags);
	pn_leave(&s);
	/*
	 * Moved in from another directory: adopt the node there. Only the moved object itself;
	 * the contents of a moved directory keep what they had. The VFS holds i_rwsem of a
	 * non-directory source; whether it does for a directory depends on the kernel, so
	 * only take it if nobody has it.
	 */
	if (!ret && ruled && d_inode(old_dentry))
		pn_fixup(PN_IDMAP_A &r, old_dentry, inode_is_locked(d_inode(old_dentry)));
	PN_OUT();
	return ret;
}

/*
 * The open context keeps the cred for everything done through the file later on: READ,
 * WRITE, COMMIT, locks, and on NFSv4 the OPEN itself. Depending on the kernel it is taken
 * from current or from file->f_cred, so both are switched. A file that does not exist yet
 * is being made by nfs_atomic_open() or nfs_create(), whose wrappers have settled the cred
 * already; switching again here would undo their choice of primary gid.
 */
static struct nfs_open_context *pn_alloc_nfs_open_context(struct dentry *dentry, fmode_t f_mode,
							   struct file *filp)
{
	struct inode *inode = d_inode(dentry);
	struct nfs_open_context *ctx;
	struct pn_scope s;

	PN_IN();
	s.over = NULL;
	if (inode)
		pn_enter(&s, inode->i_gid, true);
	if (filp)
		pn_file_cred(filp, &s);
	ctx = orig_alloc_nfs_open_context(dentry, f_mode, filp);
	pn_leave(&s);
	PN_OUT();
	return ctx;
}

/* Older kernels copy the cred for READDIR from current in here; newer ones use f_cred. */
static int pn_nfs_opendir(struct inode *inode, struct file *filp)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	pn_enter(&s, inode->i_gid, true);
	ret = orig_nfs_opendir(inode, filp);
	if (!ret)
		pn_file_cred(filp, &s);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

/*
 * The three below revalidate a directory with a GETATTR of their own. That needs no
 * permission by itself, but NFSv4 clients that ask for a directory delegation in the same
 * request are refused the whole of it unless the caller may read the directory.
 */
static int pn_nfs_readdir(struct file *file, struct dir_context *ctx)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	pn_enter(&s, file_inode(file)->i_gid, true);
	ret = orig_nfs_readdir(file, ctx);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

static int pn_nfs_weak_revalidate(struct dentry *dentry, unsigned int flags)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	ret = pn_enter(&s, pn_dir_gid(dentry), !(flags & LOOKUP_RCU));
	if (!ret) {
		ret = orig_nfs_weak_revalidate(dentry, flags);
		pn_leave(&s);
	}
	PN_OUT();
	return ret;
}

static int pn_nfs_getattr(PN_IDMAP_P const struct path *path, struct kstat *stat, u32 request_mask,
			  unsigned int query_flags)
{
	struct pn_scope s;
	int ret;

	PN_IN();
	pn_enter(&s, pn_dir_gid(path->dentry), true);
	ret = orig_nfs_getattr(PN_IDMAP_A path, stat, request_mask, query_flags);
	pn_leave(&s);
	PN_OUT();
	return ret;
}

/* ---- hooking --------------------------------------------------------------------------- */

struct pn_hook {
	const char *name;
	unsigned long wrapper;
	unsigned long *orig;
	bool optional;
	bool installed;
	unsigned long __percpu *hits;
	struct ftrace_ops ops;
};

#define PN_HOOK(sym, opt)                                                                 \
	{                                                                                 \
		.name = #sym, .wrapper = (unsigned long)pn_##sym, .orig = (unsigned long *)&orig_##sym, \
		.optional = opt                                                           \
	}

static struct pn_hook pn_hooks[] = {
	PN_HOOK(nfs_permission, false),
	PN_HOOK(nfs_setattr, false),
	PN_HOOK(nfs_lookup, false),
	PN_HOOK(nfs_lookup_revalidate, false),
	PN_HOOK(nfs4_lookup_revalidate, true), /* absent without CONFIG_NFS_V4 */
	PN_HOOK(nfs_atomic_open, false),
	PN_HOOK(nfs_atomic_open_v23, true), /* 6.10 and later */
	PN_HOOK(nfs_create, false),
	PN_HOOK(nfs_mkdir, false),
	PN_HOOK(nfs_mknod, false),
	PN_HOOK(nfs_symlink, false),
	PN_HOOK(nfs_link, false),
	PN_HOOK(nfs_unlink, false),
	PN_HOOK(nfs_rmdir, false),
	PN_HOOK(nfs_rename, false),
	PN_HOOK(alloc_nfs_open_context, false),
	PN_HOOK(nfs_opendir, false),
	PN_HOOK(nfs_readdir, false),
	PN_HOOK(nfs_weak_revalidate, false),
	PN_HOOK(nfs_getattr, false),
};

/*
 * Address of a function in nfs.ko, static ones included. A kprobe is registered just to
 * have the kernel resolve the name; it may land past an ENDBR, which sprint_symbol() undoes.
 */
static unsigned long pn_resolve(const char *name)
{
	char buf[KSYM_SYMBOL_LEN], qualified[64];
	struct kprobe kp = {};
	unsigned long addr, off;
	char *plus;

	snprintf(qualified, sizeof(qualified), "nfs:%s", name);
	kp.symbol_name = qualified;
	if (register_kprobe(&kp) < 0) {
		memset(&kp, 0, sizeof(kp));
		kp.symbol_name = name; /* NFS built into the kernel */
		if (register_kprobe(&kp) < 0)
			return 0;
	}
	addr = (unsigned long)kp.addr;
	unregister_kprobe(&kp);

	sprint_symbol(buf, addr);
	plus = strchr(buf, '+');
	if (plus && sscanf(plus, "+%lx/", &off) == 1)
		addr -= off;
	return addr;
}

/*
 * Runs at the first instruction of the wrapped function and sends the call to the wrapper
 * instead, unless it is the wrapper itself calling the original. That test relies on the
 * wrappers never tail-calling, hence -fno-optimize-sibling-calls in Kbuild.
 */
static void notrace pn_thunk(unsigned long ip, unsigned long parent_ip, struct ftrace_ops *ops, PN_FREGS *fregs)
{
	struct pn_hook *h = container_of(ops, struct pn_hook, ops);

	if (!within_module(parent_ip, THIS_MODULE)) {
		this_cpu_inc(*h->hits);
		pn_set_ip(fregs, h->wrapper);
	}
}

static int pn_hooks_get(char *buffer, const struct kernel_param *kp);
static const struct kernel_param_ops pn_hooks_ops = { .get = pn_hooks_get };
module_param_cb(hooks, &pn_hooks_ops, NULL, 0444);

static void pn_unhook_all(void)
{
	int i;

	for (i = ARRAY_SIZE(pn_hooks) - 1; i >= 0; i--) {
		struct pn_hook *h = &pn_hooks[i];

		if (!h->installed)
			continue;
		unregister_ftrace_function(&h->ops);
		ftrace_set_filter_ip(&h->ops, *h->orig, 1, 0);
		h->installed = false;
	}
}

static int pn_hook_all(void)
{
	int i, ret;

	/* Resolve everything first: a half-hooked NFS client would be worse than none. */
	for (i = 0; i < ARRAY_SIZE(pn_hooks); i++) {
		struct pn_hook *h = &pn_hooks[i];

		if (!h->hits)
			h->hits = alloc_percpu(unsigned long);
		if (!h->hits)
			return -ENOMEM;
		*h->orig = pn_resolve(h->name);
		if (!*h->orig && !h->optional) {
			pr_err("cannot find %s in the NFS client\n", h->name);
			return -ENOENT;
		}
	}
	for (i = 0; i < ARRAY_SIZE(pn_hooks); i++) {
		struct pn_hook *h = &pn_hooks[i];

		if (!*h->orig)
			continue;
		h->ops.func = pn_thunk;
		h->ops.flags = PN_FL_REGS | PN_FL_RECURSION | FTRACE_OPS_FL_IPMODIFY;
		ret = ftrace_set_filter_ip(&h->ops, *h->orig, 0, 0);
		if (!ret)
			ret = register_ftrace_function(&h->ops);
		if (ret) {
			pr_err("cannot hook %s: %d\n", h->name, ret);
			pn_unhook_all();
			return ret;
		}
		h->installed = true;
	}
	return 0;
}

/* One line per hook: name, whether it is installed, calls redirected so far. */
static int pn_hooks_get(char *buffer, const struct kernel_param *kp)
{
	int i, cpu, len = 0;

	for (i = 0; i < ARRAY_SIZE(pn_hooks); i++) {
		struct pn_hook *h = &pn_hooks[i];
		unsigned long sum = 0;

		for_each_possible_cpu(cpu)
			sum += h->hits ? *per_cpu_ptr(h->hits, cpu) : 0;
		len += scnprintf(buffer + len, PAGE_SIZE - len, "%s %s %lu\n", h->name,
				 h->installed ? "on" : "off", sum);
	}
	return len;
}

static void pn_free_hits(void)
{
	int i;

	for (i = 0; i < ARRAY_SIZE(pn_hooks); i++) {
		free_percpu(pn_hooks[i].hits);
		pn_hooks[i].hits = NULL;
	}
}

static long pn_active_sum(void)
{
	long sum = 0;
	int cpu;

	for_each_possible_cpu(cpu)
		sum += per_cpu(pn_active, cpu);
	return sum;
}

static int __init pn_init(void)
{
	int ret = pn_proc_init();

	if (ret)
		return ret;
	ret = pn_hook_all();
	if (ret) {
		pn_proc_exit();
		pn_free_hits();
		return ret;
	}
	/*
	 * Some of the functions are exported, so the name lookup can be checked against the
	 * linker. Referencing them also makes this module depend on nfs.ko, which keeps the
	 * code we hooked from being unloaded underneath us.
	 */
	if (orig_nfs_permission != nfs_permission || orig_nfs_setattr != nfs_setattr ||
	    orig_nfs_getattr != nfs_getattr || orig_alloc_nfs_open_context != alloc_nfs_open_context) {
		pr_err("symbol lookup does not match the exported NFS functions\n");
		pn_unhook_all();
		pn_proc_exit();
		pn_free_hits();
		return -ENOEXEC;
	}
	schedule_delayed_work(&pn_gc, PN_CRED_IDLE);
	pr_info("loaded\n");
	return 0;
}

static void __exit pn_exit(void)
{
	/* No new table from here on; open files are closed for their writers. */
	pn_proc_exit();
	pn_unhook_all();
	/*
	 * A task may still be inside a wrapper, asleep in an RPC. Tasks-RCU covers the few
	 * instructions before the counter goes up and after it comes down.
	 */
	synchronize_rcu_tasks();
	while (pn_active_sum() > 0)
		msleep(50);
	synchronize_rcu_tasks();

	cancel_delayed_work_sync(&pn_gc);
	pn_cred_gc(true);
	rcu_barrier();
	pn_free_hits();
	pn_tab_free(rcu_dereference_protected(pn_tab, 1));
	pr_info("unloaded\n");
}

module_init(pn_init);
module_exit(pn_exit);

MODULE_LICENSE("GPL");
MODULE_DESCRIPTION("Group-limit fix and per-directory group and permission rules for NFS clients");
MODULE_VERSION("0.3.0");
