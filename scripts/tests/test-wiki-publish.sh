#!/usr/bin/env bash
# Guards the wiki publish path. scripts/publish-wiki.sh once aborted on every
# machine because its inline credential regex was syntactically invalid (issue
# #17), so the supported release step silently did nothing. CI runs this file:
# shell syntax, the token helper and the helper's failure mode are all checked.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
HELPER="$ROOT/scripts/gh_token.py"

bash -n "$ROOT/scripts/publish-wiki.sh"
echo "ok: publish-wiki.sh parses"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Compile to a temporary cfile so no __pycache__ appears in the checkout.
python3 -c 'import py_compile, sys; py_compile.compile(sys.argv[1], cfile=sys.argv[2], doraise=True)' \
  "$HELPER" "$WORK/helper.pyc"
echo "ok: gh_token.py compiles"

# $GITHUB_TOKEN wins outright.
[ "$(GITHUB_TOKEN=from-env python3 "$HELPER")" = "from-env" ]
echo "ok: token read from GITHUB_TOKEN"

# A python3-only PATH hides the gh CLI, and an empty HOME hides any credential
# file, so the fallback to $GIT_CREDENTIALS_FILE is exercised on its own.
TMPBIN="$WORK/bin"
mkdir -p "$TMPBIN"
ln -s "$(command -v python3)" "$TMPBIN/python3"
mkdir -p "$WORK/home"
printf '%s\n' 'https://user:tok123@github.com' > "$WORK/creds"
unset GITHUB_TOKEN GH_TOKEN
PATH="$TMPBIN" HOME="$WORK/home" GIT_CREDENTIALS_FILE="$WORK/creds" \
  python3 "$HELPER" > "$WORK/got"
grep -qx 'tok123' "$WORK/got"
echo "ok: token read from git-credentials file"

# With no source at all it must fail loudly, never raise.
if PATH="$TMPBIN" HOME="$WORK/home" GIT_CREDENTIALS_FILE="$WORK/absent" \
     python3 "$HELPER" > /dev/null 2>&1; then
  echo "FAIL: helper must exit non-zero when no credential is available" >&2
  exit 1
fi
echo "ok: helper fails cleanly without a credential"

echo "== wiki publish checks passed"
