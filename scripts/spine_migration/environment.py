import os


def isolated_env(root):
    for name in ("home", "codex", "tmp", "config", "data", "cache", "state"):
        (root / name).mkdir(parents=True, exist_ok=True)
    env = {
        "HOME": str(root / "home"),
        "USERPROFILE": str(root / "home"),
        "APPDATA": str(root / "home"),
        "LOCALAPPDATA": str(root / "home"),
        "CODEX_HOME": str(root / "codex"),
        "TMPDIR": str(root / "tmp"),
        "TMP": str(root / "tmp"),
        "TEMP": str(root / "tmp"),
        "XDG_CONFIG_HOME": str(root / "config"),
        "XDG_DATA_HOME": str(root / "data"),
        "XDG_CACHE_HOME": str(root / "cache"),
        "XDG_STATE_HOME": str(root / "state"),
        "PATH": os.defpath,
        "TZ": "UTC",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_TERMINAL_PROMPT": "0",
        "CODEX_APP_SERVER_DISABLE_MANAGED_CONFIG": "1",
        "CODEX_INTERNAL_APP_SERVER_REMOTE_CONTROL_DISABLED": "1",
    }
    if os.name == "nt":
        env["SYSTEMROOT"] = os.environ["SYSTEMROOT"]
    else:
        env["SHELL"] = "/bin/sh"
    return env
