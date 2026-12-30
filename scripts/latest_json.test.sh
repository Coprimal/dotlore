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
fake_sig Dotlore_1.2.3_amd64.deb "$workdir/linux-x64-deb.sig"
fake_sig Dotlore-1.2.3-1.x86_64.rpm "$workdir/linux-x64-rpm.sig"
fake_sig Dotlore_1.2.3_aarch64.AppImage "$workdir/linux-arm64.sig"
fake_sig Dotlore_1.2.3_arm64.deb "$workdir/linux-arm64-deb.sig"
fake_sig Dotlore-1.2.3-1.aarch64.rpm "$workdir/linux-arm64-rpm.sig"
base="https://github.com/Example/dotlore/releases/download/v1.2.3"
five=("$workdir/darwin.sig" "$workdir/win-x64.sig" "$workdir/win-arm64.sig")

x64=(--linux-x86_64
	"$base/Dotlore-linux-x86_64.AppImage" "$workdir/linux-x64.sig"
	"$base/Dotlore-linux-x86_64.deb" "$workdir/linux-x64-deb.sig"
	"$base/Dotlore-linux-x86_64.rpm" "$workdir/linux-x64-rpm.sig")
arm64=(--linux-aarch64
	"$base/Dotlore-linux-aarch64.AppImage" "$workdir/linux-arm64.sig"
	"$base/Dotlore-linux-aarch64.deb" "$workdir/linux-arm64-deb.sig"
	"$base/Dotlore-linux-aarch64.rpm" "$workdir/linux-arm64-rpm.sig")

python3 "$script" build 1.2.3 v1.2.3 Example/dotlore "${five[@]}" \
	"${x64[@]}" "${arm64[@]}" >"$workdir/linux.json"
python3 - "$workdir/latest.json" "$workdir/linux.json" "$workdir" "$base" <<'EOF' || fail "linux entries are wrong"
import json, sys
plain, linux = (json.load(open(p))["platforms"] for p in sys.argv[1:3])
work, base = sys.argv[3:5]
for arch, sig in (("x86_64", "linux-x64"), ("aarch64", "linux-arm64")):
    for key, ext, part in (("", "AppImage", ""), ("-deb", "deb", "-deb"), ("-rpm", "rpm", "-rpm")):
        assert linux.pop(f"linux-{arch}{key}") == {
            "signature": open(f"{work}/{sig}{part}.sig").read(),
            "url": f"{base}/Dotlore-linux-{arch}.{ext}",
        }, f"linux-{arch}{key}"
assert linux == plain, "the five other entries changed"
EOF
python3 "$script" check "$workdir/linux.json" 1.2.3 >"$workdir/linux.out" 2>&1 ||
	fail "check rejected a manifest with Linux keys:"$'\n'"$(cat "$workdir/linux.out")"
grep -q 'also linux-x86_64, linux-x86_64-deb, linux-x86_64-rpm, linux-aarch64, linux-aarch64-deb, linux-aarch64-rpm\.' "$workdir/linux.out" ||
	fail "check did not report the Linux keys"

python3 "$script" build 1.2.3 v1.2.3 Example/dotlore "${five[@]}" "${x64[@]}" >"$workdir/one.json"
python3 "$script" check "$workdir/one.json" 1.2.3 >/dev/null || fail "check rejected one Linux arch"
echo "ok: optional Linux keys build and check; the other five are unchanged"

# check_rejects <python statement on platforms p and key k> <expected error>
# Run for each of the three x86_64 keys; @K@ in the error is the key.
check_rejects() {
	for key in linux-x86_64 linux-x86_64-deb linux-x86_64-rpm; do
		python3 -c '
import json, sys
m = json.load(open(sys.argv[1]))
p, k = m["platforms"], sys.argv[4]
exec(sys.argv[3])
json.dump(m, open(sys.argv[2], "w"))
' "$workdir/linux.json" "$workdir/bad.json" "$1" "$key"
		if python3 "$script" check "$workdir/bad.json" 1.2.3 >"$workdir/bad.out" 2>&1; then
			fail "check accepted $key after: $1"
		fi
		grep -q "${2//@K@/$key}" "$workdir/bad.out" ||
			fail "check failed for another reason:"$'\n'"$(cat "$workdir/bad.out")"
	done
}
check_rejects 'p[k]["signature"] = ""' '@K@ has an empty signature'
check_rejects 'p[k]["signature"] = "@@"' '@K@ signature is not valid base64'
check_rejects 'p[k]["url"] = "http://example.com/x"' '@K@ has no https url'
check_rejects 'p[k]["url"] = "https://example.com/x"' '@K@ url does not end with'
check_rejects 'p[k].clear()' 'no @K@ entry'
check_rejects 'del p[k]' 'no @K@ entry'
echo "ok: check requires and validates all three keys of a Linux arch"

# build_rejects <reason> <linux args...>
build_rejects() {
	reason="$1"
	shift
	if python3 "$script" build 1.2.3 v1.2.3 Example/dotlore "${five[@]}" "$@" >/dev/null 2>&1; then
		fail "build accepted $reason"
	fi
}
build_rejects "an unknown Linux arch" --linux-riscv64 "${x64[@]:1}"
build_rejects "an arch with only the AppImage" "${x64[@]:0:3}"
build_rejects "an arch without its last .sig" "${x64[@]:0:6}"
build_rejects "a short group before another arch" "${x64[@]:0:5}" "${arm64[@]}"
build_rejects "an arch twice" "${x64[@]}" "${x64[@]}"
echo "ok: build rejects a partial or malformed Linux group"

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
