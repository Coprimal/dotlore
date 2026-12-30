#!/usr/bin/env bash
#
# Build and test Dotlore for Linux from this Mac, in the VMPal Linux build VMs
# (Ubuntu 22.04, one per architecture).
#
#   scripts/linux-vm.sh test <aarch64|x86_64> [cargo test args]
#   scripts/linux-vm.sh release [aarch64|x86_64]...    both when none is named
#
# `test` runs the working tree (tracked files only: `git add` a new one first).
# `release` needs a clean tree: it builds the AppImage, .deb and .rpm of HEAD,
# signs them on this Mac and leaves them in the folder it prints, ready for
# DOTLORE_LINUX_ARTIFACTS (scripts/release-local.sh).
#
# The updater key never enters a VM: the build there runs without updater
# artifacts, and only `tauri signer sign`, here, sees the key. pnpm and node stay
# on this Mac too, so `dist` is built here and copied in.
#
# One Linux VM runs at a time, under ~/.vmpal-locks/linux.lock, shared with the
# other projects: held by another session, this exits 75 and touches nothing.
# With DOTLORE_LOCK_SESSION equal to the lock's session, that lock is used and
# left in place. Only a VM started here is stopped.
set -euo pipefail

registry="/Volumes/Thi2TB/vmpal-build/linux-vms.conf"
out_base="/Volumes/Thi2TB/vmpal-build/Dotlore"
lock="$HOME/.vmpal-locks/linux.lock"
updater_key="$HOME/.tauri/dotlore.key"
updater_service="dotlore-updater-signing"
vmpal=(/Applications/VMPal.app/Contents/Helpers/VMPalMachine.app/Contents/MacOS/VMPalMachine --cli)

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

fail() {
	echo "error: $*" >&2
	exit 1
}
usage() {
	sed -n '6,7s/^# *//p' "${BASH_SOURCE[0]}" >&2
	exit 2
}

[ $# -ge 1 ] || usage
mode="$1"
shift
arches=()
case "$mode" in
test)
	[ $# -ge 1 ] || usage
	arches=("$1")
	shift
	;;
release)
	arches=("$@")
	[ $# -gt 0 ] || arches=(aarch64 x86_64)
	set --
	;;
*) usage ;;
esac
for arch in "${arches[@]}"; do
	case "$arch" in aarch64 | x86_64) ;; *) usage ;; esac
done

command -v jq >/dev/null || fail "jq is required (brew install jq)"
[ -x "${vmpal[0]}" ] || fail "VMPal is not installed"
[ -f "$registry" ] || fail "no VM registry at $registry (is the SSD mounted?)"
tauri="$root/node_modules/.bin/tauri"
[ -x "$tauri" ] || fail "no Tauri CLI: run pnpm install"

version="$(python3 -c 'import tomllib;print(tomllib.load(open("src-tauri/Cargo.toml","rb"))["package"]["version"])')"
commit="$(git rev-parse HEAD)"
if [ "$mode" = release ]; then
	[ -z "$(git status --porcelain)" ] || fail "working tree is not clean: commit first, the bundles are built from HEAD"
	[ -s "$updater_key" ] || fail "no updater signing key at $updater_key"
	security find-generic-password -s "$updater_service" >/dev/null 2>&1 || fail "keychain item $updater_service not found"
fi

tmp="$(mktemp -d)"
lock_taken=0
started=""
stop_vm() {
	[ -n "$started" ] || return 0
	"${vmpal[@]}" stop "$started" >/dev/null || {
		echo "warning: could not stop VM $started; shut it down by hand" >&2
		return 1
	}
	started=""
}
cleanup() {
	local status=$?
	rm -rf "$tmp"
	stop_vm || true
	[ "$lock_taken" -eq 0 ] || rm -f "$lock"
	exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- lock -------------------------------------------------------------------------
lock_started="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
lock_text() {
	printf 'project=dotlore\nsession=linux-vm.sh %s\nstarted=%s\npurpose=%s\nvm=%s\nstarted_vm=%s\n' \
		"$$" "$lock_started" "$mode ${arches[*]}" "$1" "$started"
}
mkdir -p "$(dirname "$lock")"
if (set -C && lock_text "" >"$lock") 2>/dev/null; then
	lock_taken=1
elif [ -z "${DOTLORE_LOCK_SESSION:-}" ] || [ "$(sed -n 's/^session=//p' "$lock")" != "$DOTLORE_LOCK_SESSION" ]; then
	echo "error: the Linux VMs are in use ($lock):" >&2
	sed 's/^/  /' "$lock" >&2
	exit 75
fi

# --- sources ----------------------------------------------------------------------
echo "==> building the frontend"
bash scripts/ui-build.sh >"$tmp/ui.log" 2>&1 || {
	cat "$tmp/ui.log" >&2
	fail "the frontend build failed"
}
# Tracked files only, so nothing ignored or private is copied.
git ls-files -z | while IFS= read -r -d '' f; do
	[ ! -e "$f" ] || printf '%s\0' "$f"
done >"$tmp/files"
COPYFILE_DISABLE=1 tar --no-xattrs --null -czf "$tmp/src.tgz" -T "$tmp/files" dist

# --- in the VM --------------------------------------------------------------------
vm=""
as_root() { "${vmpal[@]}" exec "$vm" --timeout 6h -- bash -c "$1"; }
# As the build account: root ignores file modes, which some tests rely on.
as_builder() {
	as_root "exec setpriv --reuid=builder --regid=builder --init-groups env HOME=/home/builder \
RUSTUP_HOME=/build/Dotlore/rustup CARGO_HOME=/build/Dotlore/cargo XDG_CACHE_HOME=/build/Dotlore/cache \
CARGO_BUILD_JOBS=4 PATH=/build/Dotlore/cargo/bin:/usr/local/bin:/usr/bin:/bin \
bash -c $(printf %q "set -euo pipefail; $1")"
}
vm_field() { jq -r --arg id "$1" ".vms[] | select(.id == \$id) | .$2" <<<"$vm_list"; }

prepare_vm() {
	local role state
	case "$1" in aarch64) role=build-arm64 ;; x86_64) role=build-amd64 ;; esac
	vm="$(sed -n "s/^$role=//p" "$registry")"
	[[ "$vm" =~ ^[A-F0-9-]{36}$ ]] || fail "$registry has no usable $role= line"
	vm_list="$("${vmpal[@]}" list --json)"
	state="$(jq -r --arg id "$vm" '.vms[] | select(.guest == "linux" and .id != $id and .state != "stopped") | .name' <<<"$vm_list")"
	[ -z "$state" ] || fail "another Linux VM is running: $state"
	state="$(vm_field "$vm" state)"
	case "$state" in
	running) ;;
	stopped)
		# Set before the start, so a failed one is still shut down.
		started="$vm"
		"${vmpal[@]}" start "$vm" >/dev/null
		;;
	*) fail "the $1 build VM is ${state:-missing}" ;;
	esac
	[ "$lock_taken" -eq 0 ] || lock_text "$(vm_field "$vm" name)" >"$lock"
	"${vmpal[@]}" wait "$vm" --until ready >/dev/null

	echo "==> preparing the $1 build VM"
	as_root '
		set -euo pipefail
		id builder >/dev/null 2>&1 || useradd -m builder
		need="build-essential pkg-config ca-certificates curl file git libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libdbus-1-dev libssl-dev libxdo-dev xdg-utils dbus"
		if ! dpkg -s $need >/dev/null 2>&1; then
			apt-get update -q >/dev/null
			DEBIAN_FRONTEND=noninteractive apt-get install -qy $need >/dev/null
		fi
		install -d -o builder -g builder /build/Dotlore /build/Dotlore/{incoming,cargo,rustup,cache}'
	"${vmpal[@]}" cp "$tmp/src.tgz" "$vm:/build/Dotlore/incoming/" >/dev/null
	# The toolchain and Tauri CLI versions of this Mac, installed once each.
	as_builder "rust=$(rustc -V | cut -d' ' -f2) cli=$("$tauri" -V | cut -d' ' -f2)"'
		cd /build/Dotlore
		rm -rf src
		mkdir src
		tar -xzf incoming/src.tgz -C src
		printf "[build]\ntarget-dir = \"/build/Dotlore/target\"\n" >cargo/config.toml
		[ -x cargo/bin/rustup ] ||
			curl --proto "=https" -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --no-modify-path --default-toolchain none
		rustup toolchain list | grep -q "^$rust-" || rustup toolchain install "$rust" --profile minimal
		rustup default "$rust" 2>/dev/null
		[ "$(cargo-tauri -V 2>/dev/null || true)" = "tauri-cli $cli" ] ||
			cargo install tauri-cli --version "$cli" --locked --force'
}

if [ "$mode" = test ]; then
	prepare_vm "${arches[0]}"
	echo "==> cargo test (${arches[0]})"
	# Rosetta's posix_spawn reports success for a program that is missing, which
	# is what this test is about; a real x86_64 kernel returns ENOENT.
	if [ "${arches[0]}" = x86_64 ]; then
		case " $* " in *" -- "*) ;; *) set -- "$@" -- ;; esac
		set -- "$@" --skip a_vanished_binary_falls_back_to_path_git
	fi
	args=""
	[ $# -eq 0 ] || args="$(printf '%q ' "$@")"
	as_builder "cd /build/Dotlore/src && cargo test --locked --manifest-path src-tauri/Cargo.toml $args"
	exit 0
fi

# --- release ----------------------------------------------------------------------
out="$out_base/v$version"
mkdir -p "$out"
# The folder holds the bundles of one commit; release-local.sh checks it.
if [ "$(cat "$out/commit" 2>/dev/null || true)" != "$commit" ]; then
	rm -f "$out"/*.AppImage "$out"/*.deb "$out"/*.rpm "$out"/*.sig
	echo "$commit" >"$out/commit"
fi

for arch in "${arches[@]}"; do
	prepare_vm "$arch"
	echo "==> building the $arch bundles"
	# Rosetta runs no file with the AppImage mark (bytes 8-10 of the ELF header).
	# The bundler clears it in linuxdeploy, but not in this plugin of it, which
	# it downloads (unpinned) only when it is missing. So put a pinned, checked
	# release there with the mark cleared; the hash is of the file as published.
	[ "$arch" != x86_64 ] || as_builder 'mkdir -p /build/Dotlore/cache/tauri && cd /build/Dotlore/cache/tauri
		plugin=linuxdeploy-plugin-appimage.AppImage
		release=1-alpha-20250213-1
		sum=992d502a248e14ab185448ddf6f6e7d25558cb84d4623c354c3af350c25fccb3
		pinned="../$plugin.$release"
		if ! echo "$sum  $pinned" | sha256sum --check --status 2>/dev/null; then
			curl --proto "=https" -fsSLo "$pinned" "https://github.com/linuxdeploy/linuxdeploy-plugin-appimage/releases/download/$release/linuxdeploy-plugin-appimage-x86_64.AppImage"
			echo "$sum  $pinned" | sha256sum --check --quiet
		fi
		cp "$pinned" "$plugin"
		chmod +x "$plugin"
		printf "\0\0\0" | dd of="$plugin" bs=1 seek=8 conv=notrunc status=none'
	as_builder 'cd /build/Dotlore/src
		bash scripts/build.sh --config "{\"build\":{\"beforeBuildCommand\":\"\"},\"bundle\":{\"createUpdaterArtifacts\":false}}"'
	names="$(as_builder 'cd /build/Dotlore/target/release/bundle && ls appimage/*.AppImage deb/*.deb rpm/*.rpm' | tr -d '\r')"
	[ "$(grep -c . <<<"$names")" -eq 3 ] || fail "expected three $arch bundles, got: $names"
	while IFS= read -r f; do
		name="$(basename "$f")"
		rm -f "$out/$name" "$out/$name.sig"
		"${vmpal[@]}" cp "$vm:/build/Dotlore/target/release/bundle/$f" "$out/$name" </dev/null >/dev/null
		# Plain assignment, so set -e catches a failed read. The key and password
		# go only into the signer's environment.
		pw="$(security find-generic-password -s "$updater_service" -w)"
		TAURI_SIGNING_PRIVATE_KEY="$(<"$updater_key")" TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$pw" \
			"$tauri" signer sign "$out/$name" </dev/null >/dev/null
		unset pw
		python3 scripts/latest_json.py linux-sig src-tauri/tauri.conf.json "$out/$name.sig" "$name"
		echo "signed $out/$name"
	done <<<"$names"
	stop_vm
done

echo "Linux bundles of $version (${commit:0:8}): DOTLORE_LINUX_ARTIFACTS=$out"
