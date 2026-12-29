#!/usr/bin/env bash
#
# Tests for scripts/latest_json.py: fake minisign-format .sig files in a temp
# dir, `build` then `check` must pass with all 5 platform keys, and a manifest
# missing windows-aarch64 must fail `check`. The optional Linux keys and the
# `linux-sig` pairing check are covered the same way. No network, no keys, no
# release.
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

# --- Linux: optional keys ----------------------------------------------------
fake_sig Dotlore_1.2.3_amd64.AppImage "$workdir/linux-x64.sig"
fake_sig Dotlore_1.2.3_aarch64.AppImage "$workdir/linux-arm64.sig"
base="https://github.com/Example/dotlore/releases/download/v1.2.3"
five=("$workdir/darwin.sig" "$workdir/win-x64.sig" "$workdir/win-arm64.sig")

python3 "$script" build 1.2.3 v1.2.3 Example/dotlore "${five[@]}" \
	--linux-x86_64 "$base/Dotlore-linux-x86_64.AppImage" "$workdir/linux-x64.sig" \
	--linux-aarch64 "$base/Dotlore-linux-aarch64.AppImage" "$workdir/linux-arm64.sig" >"$workdir/linux.json"
python3 - "$workdir/latest.json" "$workdir/linux.json" "$workdir/linux-x64.sig" "$base" <<'EOF' || fail "linux entries are wrong"
import json, sys
plain, linux = (json.load(open(p))["platforms"] for p in sys.argv[1:3])
entry = linux.pop("linux-x86_64")
assert entry == {"signature": open(sys.argv[3]).read(), "url": sys.argv[4] + "/Dotlore-linux-x86_64.AppImage"}
assert linux.pop("linux-aarch64")["url"].endswith("/Dotlore-linux-aarch64.AppImage")
assert linux == plain, "the five other entries changed"
EOF
python3 "$script" check "$workdir/linux.json" 1.2.3 >"$workdir/linux.out" 2>&1 ||
	fail "check rejected a manifest with Linux keys:"$'\n'"$(cat "$workdir/linux.out")"
grep -q 'also linux-x86_64, linux-aarch64' "$workdir/linux.out" || fail "check did not report the Linux keys"

python3 "$script" build 1.2.3 v1.2.3 Example/dotlore "${five[@]}" \
	--linux-x86_64 "$base/Dotlore-linux-x86_64.AppImage" "$workdir/linux-x64.sig" >"$workdir/one.json"
python3 "$script" check "$workdir/one.json" 1.2.3 >/dev/null || fail "check rejected one Linux arch"
echo "ok: optional Linux keys build and check; the other five are unchanged"

# check_rejects <python statement on the linux-x86_64 entry e> <expected error>
check_rejects() {
	python3 -c '
import json, sys
m = json.load(open(sys.argv[1]))
e = m["platforms"]["linux-x86_64"]
exec(sys.argv[3])
json.dump(m, open(sys.argv[2], "w"))
' "$workdir/linux.json" "$workdir/bad.json" "$1"
	if python3 "$script" check "$workdir/bad.json" 1.2.3 >"$workdir/bad.out" 2>&1; then
		fail "check accepted a Linux entry after: $1"
	fi
	grep -q "$2" "$workdir/bad.out" || fail "check failed for another reason:"$'\n'"$(cat "$workdir/bad.out")"
}
check_rejects 'e["signature"] = ""' 'linux-x86_64 has an empty signature'
check_rejects 'e["signature"] = "@@"' 'linux-x86_64 signature is not valid base64'
check_rejects 'e["url"] = "http://example.com/x"' 'linux-x86_64 has no https url'
check_rejects 'e.clear()' 'no linux-x86_64 entry'
echo "ok: check validates a Linux key that is present"

if python3 "$script" build 1.2.3 v1.2.3 Example/dotlore "${five[@]}" \
	--linux-riscv64 "$base/x" "$workdir/linux-x64.sig" >/dev/null 2>&1; then
	fail "build accepted an unknown Linux arch"
fi
if python3 "$script" build 1.2.3 v1.2.3 Example/dotlore "${five[@]}" \
	--linux-x86_64 "$base/x" >/dev/null 2>&1; then
	fail "build accepted a Linux flag without a .sig"
fi
echo "ok: build rejects a malformed Linux flag"

# --- linux-sig: key id and signed file name ----------------------------------
# Real layout: line 2 is base64 of 2 algorithm bytes, 8 key-id bytes, payload.
python3 - "$workdir" <<'EOF'
import base64, json, sys
work = sys.argv[1]
def b64(data):
    return base64.b64encode(data).decode()
def minisign(key_id, rest):
    return b64(("untrusted comment: x\n" + b64(b"Ed" + key_id + b"0" * 32) + "\n" + rest).encode())
json.dump({"plugins": {"updater": {"pubkey": minisign(b"AAAAAAAA", "")}}}, open(work + "/conf.json", "w"))
for name, key_id in (("good", b"AAAAAAAA"), ("other-key", b"BBBBBBBB")):
    open(f"{work}/{name}.sig", "w").write(minisign(key_id, "trusted comment: timestamp:0\tfile:a.AppImage\nglobal\n"))
EOF
python3 "$script" linux-sig "$workdir/conf.json" "$workdir/good.sig" a.AppImage ||
	fail "linux-sig rejected a matching signature"
# linux_sig_rejects <sig> <file-name> <expected error>
linux_sig_rejects() {
	if python3 "$script" linux-sig "$workdir/conf.json" "$workdir/$1" "$2" >"$workdir/sig.out" 2>&1; then
		fail "linux-sig accepted $1 for $2"
	fi
	grep -q "$3" "$workdir/sig.out" || fail "linux-sig failed for another reason:"$'\n'"$(cat "$workdir/sig.out")"
}
linux_sig_rejects other-key.sig a.AppImage 'another key'
linux_sig_rejects good.sig b.AppImage 'does not sign b.AppImage'
printf 'not a signature' >"$workdir/junk.sig"
linux_sig_rejects junk.sig a.AppImage 'not a Tauri updater signature'
echo "ok: linux-sig pins the key and the file name"
