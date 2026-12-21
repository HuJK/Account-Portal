# Which GPUs a user's container gets: what the Account Portal says (DESIGN §11.3).
#
# Put in /etc/code-server-hub/conf_gpu.py by the portal's node install script, which
# never overwrites one that is there. portal-agent keeps /var/lib/account-agent/gpus.json
# up to date:
#   {"version": N, "users": {name: ["0", "3"]}, "gpus": [{"index": 0, "uuid": "GPU-…"}, …]}
# It works requests that start or end out by itself, also while the portal cannot be
# reached.
#
# GPUs are named the way this node's NVIDIA CDI spec names them: by index (newer
# nvidia-ctk), else by UUID (older ones). So a node where everybody may use every GPU gives
# exactly what "all" gives.
#
# Users the portal does not list (local accounts) keep what they had: util/gpuuser.json,
# or every GPU. Locked users are listed with none.

import json
import os

STATE = "/var/lib/account-agent/gpus.json"
LEGACY = "/etc/code-server-hub/util/gpuuser.json"
NVIDIA = "/var/lib/code-server-hub/nvidia-cdi.json"


def _cdi_names():
    """Device names of the node's NVIDIA CDI spec, None when it cannot be read."""
    try:
        with open(NVIDIA) as f:
            return {d.get("name") for d in json.load(f).get("devices", [])}
    except (OSError, ValueError, AttributeError):
        return None


def _portal():
    """{name: [gpu, …]} from the agent, named as the CDI spec does; None without a file."""
    try:
        with open(STATE) as f:
            data = json.load(f)
        users = data["users"]
        if not isinstance(users, dict):
            return None
    except (OSError, ValueError, KeyError, TypeError):
        return None
    names = _cdi_names()
    uuid = {str(g.get("index")): g.get("uuid") for g in data.get("gpus") or []}

    def name(index):
        if names is None or index in names:
            return index
        u = uuid.get(index)
        return u if u in names else index

    return {u: [name(str(g)) for g in gpus] for u, gpus in users.items()}


def _legacy(user):
    try:
        with open(LEGACY) as f:
            data = json.load(f)
        return data[user.name] if user.name in data else data.get("*", "all")
    except (OSError, ValueError):
        return "all"


def get_gpus(user):
    users = _portal()
    if users is not None and user.name in users:
        return users[user.name]
    if users is None and user.mirror_gpus is not None:
        return user.mirror_gpus
    return _legacy(user)


def watch_gpus(hub):
    """Hands the file to cshub-policy-watch whenever the agent rewrites it."""
    last = None
    while not hub.stopping.is_set():
        try:
            st = os.stat(STATE)
            key = (st.st_ino, st.st_mtime_ns)
            if key != last:
                with open(STATE) as f:
                    version = json.load(f).get("version")
                users = _portal()
                if users is not None:
                    hub.snapshot(users, version)
                last = key
        except FileNotFoundError:
            pass
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as e:
            hub.log("cannot read", STATE, e)
        hub.stopping.wait(2)


def restart_policy(change):
    # A group taken away (the user left a project, or was taken out): right away. The
    # container maps the group ids its user had when it started, so its root could still
    # reach the group's files until it restarts (DESIGN §2.4).
    #
    # Any change of GPUs, more or fewer, a group joined, and mounts taken away: the
    # container restarts after five minutes, time to save a checkpoint (the hub tells the
    # user). A container only sees the GPUs and groups it started with, so what is given
    # while it runs would otherwise wait, unseen, for its next start. Joining a group is the
    # user's own yes, and the page says the container restarts. Not for a user's very first
    # allocation.
    #
    # Hubs before the group tracking have no gids_* on the change.
    if getattr(change, "gids_removed", None):
        return 0
    if ((change.added or getattr(change, "gids_added", None)) and not change.first) \
            or change.removed or change.mounts_removed:
        return 300
    return None
