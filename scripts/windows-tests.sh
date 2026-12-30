#!/usr/bin/env bash
#
# Cross-build the Windows test executables on this Mac with cargo-xwin and run
# them in the Windows VM through the VMPal CLI. Nothing is built in the VM: only
# the test exes are copied in (Downloads, never Desktop).
#
#   scripts/windows-tests.sh <aarch64|x86_64> <lib|two_devices|all> [filter]
#
# Exits with the guest test run's status (`all`: non-zero if either fails).
# Refuses to run when the Windows VM is not running or busy; it never starts or
# takes over a VM.
#
# The VM is DOTLORE_WIN_VM (a VMPal VM id or exact name) when set, else the one
# VMPal VM (not a Remote computer) whose system is Windows.
set -euo pipefail

VMPAL_BIN="/Applications/VMPal.app/Contents/Helpers/VMPalMachine.app/Contents/MacOS/VMPalMachine"
GUEST_TIMEOUT="60m"

usage() {
  echo "usage: $0 <aarch64|x86_64> <lib|two_devices|all> [filter]" >&2
  exit 2
}

[ $# -ge 2 ] && [ $# -le 3 ] || usage
arch="$1"
suite="$2"
filter="${3:-}"
case "$arch" in aarch64 | x86_64) ;; *) usage ;; esac
case "$suite" in lib | two_devices | all) ;; *) usage ;; esac
target="$arch-pc-windows-msvc"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

command -v jq >/dev/null || { echo "jq is required (brew install jq)" >&2; exit 1; }
[ -x "$VMPAL_BIN" ] || { echo "VMPal CLI not found at $VMPAL_BIN" >&2; exit 1; }

vmpal() { "$VMPAL_BIN" --cli "$@"; }

# --- resolve the Windows VM: never a Remote computer (kind "computer") -------
list_json="$(vmpal list --json)" || { echo "vmpal list failed: $list_json" >&2; exit 1; }
if [ -n "${DOTLORE_WIN_VM:-}" ]; then
  matches="$(jq -c --arg v "$DOTLORE_WIN_VM" '[.vms[] | select(.id == $v or .name == $v)]' <<<"$list_json")"
  case "$(jq 'length' <<<"$matches")" in
  0)
    echo "DOTLORE_WIN_VM=$DOTLORE_WIN_VM matches no VMPal VM id or name" >&2
    exit 1
    ;;
  1) ;;
  *)
    echo "DOTLORE_WIN_VM=$DOTLORE_WIN_VM matches more than one VMPal entry; use the VM's id" >&2
    exit 1
    ;;
  esac
  if [ "$(jq -r '.[0].kind // ""' <<<"$matches")" = "computer" ]; then
    echo "DOTLORE_WIN_VM=$DOTLORE_WIN_VM is a Remote computer, not a VM; refusing to run tests there" >&2
    exit 1
  fi
else
  matches="$(jq -c '[.vms[] | select(.kind != "computer" and ((.system // "") | startswith("Windows")))]' <<<"$list_json")"
  if [ "$(jq 'length' <<<"$matches")" -ne 1 ]; then
    echo "expected exactly one Windows VM in VMPal, found $(jq 'length' <<<"$matches"); set DOTLORE_WIN_VM to its id or name" >&2
    exit 1
  fi
fi
VM_ID="$(jq -r '.[0].id' <<<"$matches")"
VM_NAME="$(jq -r '.[0].name' <<<"$matches")"

# --- VM preflight: never start or take over the VM -------------------------
status_rc=0
status_json="$(vmpal status "$VM_ID" --json)" || status_rc=$?
if [ "$status_rc" -ne 0 ] || ! jq -e . >/dev/null 2>&1 <<<"$status_json"; then
  echo "$VM_NAME is stopped or unreachable: $status_json" >&2
  exit 1
fi
field() { jq -r "$1" <<<"$status_json"; }
if [ "$(field '.state // "unknown"')" != "running" ] ||
  [ "$(field '.available // false')" != "true" ] ||
  [ "$(field '.vm.tools.connected // false')" != "true" ] ||
  [ "$(field '.executionAvailable // false')" != "true" ]; then
  echo "$VM_NAME is stopped or cannot run commands (state=$(field '.state // "unknown"'), available=$(field '.available // false'), tools connected=$(field '.vm.tools.connected // false'), executionAvailable=$(field '.executionAvailable // false'))" >&2
  exit 1
fi
if [ "$(field '.enabled // false')" != "true" ] || [ "$(field '.authorized // false')" != "true" ]; then
  echo "$VM_NAME: agent control is off (enabled=$(field '.enabled // false'), authorized=$(field '.authorized // false'))" >&2
  exit 1
fi
if [ "$(field '.controller // "unknown"')" != "free" ] || [ "$(field '.mask.state // "unknown"')" != "off" ]; then
  echo "$VM_NAME is busy (controller=$(field '.controller // "unknown"'), mask=$(field '.mask.state // "unknown"'))" >&2
  exit 1
fi

# --- cargo-xwin environment (plan README "cargo-xwin environment") ----------
DOTLORE_LLVM_BIN="$(brew --prefix llvm)/bin"
export DOTLORE_LLVM_BIN
export PATH="$root/scripts/xwin-shims:$DOTLORE_LLVM_BIN:$PATH"
export XWIN_CACHE_DIR=/Volumes/Thi2TB/cargo-target/xwin-cache
export XWIN_ACCEPT_LICENSE=1
export CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS="-C link-arg=/IGNORE:4099"
export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C link-arg=/IGNORE:4099"

tmp="$(mktemp -d)"
# Set once the copy into the guest starts; from then on every exit, `set -e`
# included, removes this run's staged folder and zip from the guest.
guest_dirty=0
cleanup() {
  if [ "$guest_dirty" -eq 1 ]; then
    echo "==> removing $stage_name and $stage_name.zip from $VM_NAME:Downloads"
    vmpal exec "$VM_ID" --cwd "$downloads" -- powershell.exe -NoProfile -NonInteractive -Command \
      "Remove-Item -LiteralPath '$stage_name','$stage_name.zip' -Recurse -Force -ErrorAction SilentlyContinue" || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT

# --- build ------------------------------------------------------------------
echo "==> cargo xwin test --no-run --target $target"
build_rc=0
cargo xwin test --manifest-path src-tauri/Cargo.toml --no-run --target "$target" \
  --message-format=json >"$tmp/build.json" || build_rc=$?
if [ "$build_rc" -ne 0 ]; then
  jq -R -r 'fromjson? | select(.reason == "compiler-message") | .message.rendered // empty' \
    "$tmp/build.json" >&2
  echo "cargo xwin test --no-run failed ($build_rc)" >&2
  exit "$build_rc"
fi

pick() {
  jq -R -r "fromjson? | select(.reason == \"compiler-artifact\" and .profile.test == true and .executable != null) | select($1) | .executable" \
    "$tmp/build.json" | tail -n 1
}
lib_exe="$(pick '.target.kind == ["lib"]')"
two_exe="$(pick '.target.name == "two_devices"')"

stage_name="dotlore-tests-$arch"
stage="$tmp/$stage_name"
mkdir "$stage"
suites=()
if [ "$suite" = lib ] || [ "$suite" = all ]; then
  [ -n "$lib_exe" ] || { echo "no lib test executable in the cargo output" >&2; exit 1; }
  cp "$lib_exe" "$stage/dotlore-lib.exe"
  suites+=(dotlore-lib.exe)
fi
if [ "$suite" = two_devices ] || [ "$suite" = all ]; then
  [ -n "$two_exe" ] || { echo "no two_devices test executable in the cargo output" >&2; exit 1; }
  cp "$two_exe" "$stage/two_devices.exe"
  suites+=(two_devices.exe)
fi
zip="$tmp/$stage_name.zip"
ditto -c -k --norsrc --noextattr --keepParent "$stage" "$zip"

# --- copy into the VM -------------------------------------------------------
# exec's --cwd must be an absolute Windows path: ask the guest for its home.
guest_home="$(vmpal exec "$VM_ID" -- cmd.exe /d /c 'echo %USERPROFILE%' | tr -d '\r\n')"
case "$guest_home" in [A-Za-z]:\\*) ;; *)
  echo "$VM_NAME: unexpected USERPROFILE: $guest_home" >&2
  exit 1
  ;;
esac
downloads="$guest_home\\Downloads"
echo "==> cleaning $downloads\\dotlore-tests* in $VM_NAME"
vmpal exec "$VM_ID" --cwd "$downloads" -- powershell.exe -NoProfile -NonInteractive -Command \
  'Remove-Item -Path dotlore-tests* -Recurse -Force -ErrorAction SilentlyContinue'
echo "==> copying $stage_name.zip to $VM_NAME:Downloads"
guest_dirty=1
vmpal cp "$zip" "$VM_ID:Downloads"
vmpal exec "$VM_ID" --cwd "$downloads" -- tar.exe -xf "$stage_name.zip"

# --- run --------------------------------------------------------------------
status=0
for exe in "${suites[@]}"; do
  echo "==> $VM_NAME: $exe ${filter:+$filter }--test-threads=1"
  rc=0
  vmpal exec "$VM_ID" --cwd "$downloads\\$stage_name" --timeout "$GUEST_TIMEOUT" -- \
    cmd.exe /d /c ".\\$exe" ${filter:+"$filter"} --test-threads=1 || rc=$?
  echo "==> $exe exited with $rc"
  [ "$rc" -eq 0 ] || status="$rc"
done

# The EXIT trap removes the staged folder and its zip from the guest.
exit "$status"
