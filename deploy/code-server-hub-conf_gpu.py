# Which GPUs a user's container gets: what the Account Portal says (DESIGN §11.3).
#
# Put in /etc/code-server-hub/conf_gpu.py by the portal's node install script, which
# never overwrites one that is there. portal-agent keeps
# /var/lib/account-agent/gpus.json up to date: {"version": N, "users": {name: ["0", "3"]}},
# GPUs by their index on this node. It works requests that start or end out by itself,
# also while the portal cannot be reached.
#
# Users the portal does not list (local accounts) keep what they had: util/gpuuser.json,
# or every GPU. Locked users are listed with none.

import json
import os

STATE = "/var/lib/account-agent/gpus.json"
LEGACY = "/etc/code-server-hub/util/gpuuser.json"


def _portal():
    """{name: gpus} from the agent, or None when there is no file yet."""
    try:
        with open(STATE) as f:
            data = json.load(f)
        users = data["users"]
        return users if isinstance(users, dict) else None
    except (OSError, ValueError, KeyError, TypeError):
        return None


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
                    data = json.load(f)
                hub.snapshot(data["users"], data.get("version"))
                last = key
        except FileNotFoundError:
            pass
        except (OSError, ValueError, KeyError, TypeError) as e:
            hub.log("cannot read", STATE, e)
        hub.stopping.wait(2)


def restart_policy(change):
    # GPUs or mounts taken away (a request ended, an identity was removed): five minutes
    # to save a checkpoint. Additions wait for the next start of the container.
    if change.removed or change.mounts_removed:
        return 300
    return None
