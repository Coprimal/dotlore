#!/usr/bin/env bash
#
# Tests for scripts/latest_json.py: fake minisign-format .sig files in a temp
# dir, `build` then `check` must pass with all 5 platform keys, and a manifest
# missing windows-aarch64 must fail `check`. No network, no keys, no release.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
script="$root/scripts/latest_json.py"

fail() {
	echo "FAIL: $*" >&2
	exit 1
}

[ -f "$script" ] || fail "missing $script"

workdir=$(mktemp -d)
trap 'rm -rf "$workdir"' EXIT

# A .sig file holds the base64 of a minisign signature file, on one line.
fake_sig() {
	printf 'untrusted comment: signature from tauri secret key\nRUQfakesignature\ntrusted comment: timestamp:0\tfile:%s\nfakeglobalsignature\n' "$1" |
		base64 | tr -d '\n' >"$2"
}
fake_sig Dotlore.app.tar.gz "$workdir/darwin.sig"
fake_sig Dotlore_1.2.3_x64-setup.exe "$workdir/win-x64.sig"
fake_sig Dotlore_1.2.3_arm64-setup.exe "$workdir/win-arm64.sig"

python3 "$script" build 1.2.3 v1.2.3 Example/dotlore \
	"$workdir/darwin.sig" "$workdir/win-x64.sig" "$workdir/win-arm64.sig" >"$workdir/latest.json"

keys="$(python3 -c 'import json, sys; print(" ".join(sorted(json.load(open(sys.argv[1]))["platforms"])))' "$workdir/latest.json")"
want="darwin-aarch64 darwin-universal darwin-x86_64 windows-aarch64 windows-x86_64"
[ "$keys" = "$want" ] || fail "platform keys: got '$keys', want '$want'"

url="$(python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["platforms"]["windows-aarch64"]["url"])' "$workdir/latest.json")"
[ "$url" = "https://github.com/Example/dotlore/releases/download/v1.2.3/Dotlore_1.2.3_arm64-setup.exe" ] ||
	fail "windows-aarch64 url: got '$url'"

python3 "$script" check "$workdir/latest.json" 1.2.3 >"$workdir/check.out" 2>&1 ||
	fail "check rejected a complete manifest:"$'\n'"$(cat "$workdir/check.out")"
echo "ok: build + check pass with 5 platform keys ($keys)"

python3 -c '
import json, sys
m = json.load(open(sys.argv[1]))
del m["platforms"]["windows-aarch64"]
json.dump(m, open(sys.argv[2], "w"))
' "$workdir/latest.json" "$workdir/missing.json"

if python3 "$script" check "$workdir/missing.json" 1.2.3 >"$workdir/missing.out" 2>&1; then
	fail "check accepted a manifest without windows-aarch64"
fi
grep -q 'no windows-aarch64 entry' "$workdir/missing.out" ||
	fail "check failed for another reason:"$'\n'"$(cat "$workdir/missing.out")"
echo "ok: check exits non-zero without windows-aarch64 ($(cat "$workdir/missing.out"))"
