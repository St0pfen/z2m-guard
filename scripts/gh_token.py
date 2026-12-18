#!/usr/bin/env python3
"""Resolve a GitHub token for scripts/publish-wiki.sh.

Precedence: $GITHUB_TOKEN, then the gh CLI, then a git-credentials file
($GIT_CREDENTIALS_FILE, default ~/.git-credentials). Exits non-zero with a
clear message when no source yields a token, instead of raising, and never
prints anything but the token itself on stdout.
"""
import os
import re
import subprocess
import sys


def from_env():
    return os.environ.get("GITHUB_TOKEN", "").strip() or None


def from_gh_cli():
    try:
        proc = subprocess.run(
            ["gh", "auth", "token"], capture_output=True, text=True, timeout=10
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return proc.stdout.strip() if proc.returncode == 0 and proc.stdout.strip() else None


def from_credentials_file():
    path = os.environ.get("GIT_CREDENTIALS_FILE") or os.path.expanduser(
        "~/.git-credentials"
    )
    try:
        with open(path, encoding="utf-8") as fh:
            text = fh.read()
    except OSError:
        return None
    # Lines look like https://<user>:<token>@github.com, or https://<token>@...
    m = re.search(r"https://([^/@\s]+)@", text)
    if not m:
        return None
    userinfo = m.group(1)
    return userinfo.split(":", 1)[1] if ":" in userinfo else userinfo


def resolve():
    for source in (from_env, from_gh_cli, from_credentials_file):
        tok = source()
        if tok:
            return tok
    return None


def main():
    tok = resolve()
    if not tok:
        print(
            "no GitHub credential found: set GITHUB_TOKEN, run `gh auth login`, "
            "or provide a git-credentials file (GIT_CREDENTIALS_FILE overrides "
            "the ~/.git-credentials path).",
            file=sys.stderr,
        )
        return 1
    print(tok)
    return 0


if __name__ == "__main__":
    sys.exit(main())
