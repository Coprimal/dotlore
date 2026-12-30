#!/usr/bin/env bash
#
# Release-build Dotlore via `tauri build`. On a Mac: Dotlore.app and its dmg (a
# universal build still produces one desktop executable under Contents/MacOS),
# or, with DOTLORE_TARGET, a Windows NSIS installer. On Linux: the AppImage,
# .deb and .rpm for this machine's own architecture.
#
# This is a build script, not app code: the "no shell, ever" invariant is about
# what the engine runs at runtime. Everything the app itself executes goes
# through std::process::Command with an argv array.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

# --- Linux route --------------------------------------------------------------
# A Linux host builds for itself only: the Windows cross route below needs the
# Mac's Homebrew toolchain, and there is no cross build to another Linux arch.
if [ "$(uname -s)" = "Linux" ]; then
	if [ -n "${DOTLORE_TARGET:-}" ]; then
		echo "error: DOTLORE_TARGET is not supported on Linux (got '$DOTLORE_TARGET'): unset it to build for this machine; the Windows installers are built on a Mac" >&2
		exit 1
	fi

	tauri="$root/node_modules/.bin/tauri"
	if [ ! -x "$tauri" ]; then
		if command -v cargo-tauri >/dev/null 2>&1; then
			tauri="$(command -v cargo-tauri)"
		else
			echo "error: no Tauri CLI found — run pnpm install at the repo root" >&2
			exit 1
		fi
	fi

	# Which bundles to report on, and where they will land. The arguments go to
	# `tauri build` untouched; they are only read here. --bundles takes a comma
	# list or several words.
	kinds=""
	profile=release
	triple=""
	reading=""
	for arg in "$@"; do
		case "$arg" in
		--) break ;;
		-b | --bundles) reading=bundles ;;
		--bundles=*) kinds="$kinds ${arg#*=}" reading="" ;;
		-t | --target) reading=target ;;
		--target=*) triple="${arg#*=}" reading="" ;;
		-d | --debug) profile=debug reading="" ;;
		--no-bundle) kinds=none reading="" ;;
		-*) reading="" ;;
		*)
			case "$reading" in
			bundles) kinds="$kinds $arg" ;;
			target) triple="$arg" reading="" ;;
			esac
			;;
		esac
	done
	kinds="${kinds//,/ }"
	[ -n "$kinds" ] || kinds="appimage deb rpm"

	# Same target-dir lookup as the macOS route below.
	unset CARGO_TARGET_DIR
	target_dir="$(cargo metadata --no-deps --format-version 1 --manifest-path "$root/src-tauri/Cargo.toml" |
		python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
	# Not `-d`: a never-built checkout has no target directory yet.
	case "$target_dir" in /?*) ;; *)
		echo "error: cargo metadata gave no usable target directory: '${target_dir}'" >&2
		exit 1
		;;
	esac
	bundle_dir="$target_dir/${triple:+$triple/}$profile/bundle"

	# The bundler never clears these folders: a package or .sig left by an
	# earlier run would pass the checks below even if this build produced
	# nothing, and after a version bump the old one would sit next to the new.
	rm -rf "$bundle_dir/appimage" "$bundle_dir/deb" "$bundle_dir/rpm"

	# The AppImage tools (linuxdeploy, appimagetool) are AppImages themselves
	# and only mount with FUSE 2 (libfuse.so.2), which containers and current
	# distros often lack even where /dev/fuse exists. Unpack-and-run works
	# everywhere, so it is the default; an exported value still wins.
	export APPIMAGE_EXTRACT_AND_RUN="${APPIMAGE_EXTRACT_AND_RUN:-1}"

	# Three repairs the bundler has no setting for, so the image is unpacked and
	# packed again with the plugin the bundler downloaded:
	# - libwayland goes. linuxdeploy bundles the build machine's copy, older than
	#   what a newer host's Mesa needs: on Ubuntu 26.04 (Wayland) the web process
	#   dies with EGL_BAD_PARAMETER and the window stays blank.
	# - The bundled xdg-open drops the variables the AppImage sets for itself.
	#   With them the host programs it starts load the image's old libraries and
	#   fail, so no folder or link opens.
	# - AppRun starts through /bin/bash and drops LD_LIBRARY_PATH. The restart
	#   after an update passes on the old image's, and with its libraries the
	#   `env` of Ubuntu 26.04 (linked to libsystemd) fails: the app never reopens.
	# Repacking voids the signature: a signed image is signed again.
	repair_appimage() {
		local image="$1" work
		# Only `signer sign` below needs the key.
		local no_key=(env -u TAURI_SIGNING_PRIVATE_KEY -u TAURI_SIGNING_PRIVATE_KEY_PASSWORD)
		work="$(mktemp -d "$bundle_dir/appimage/repack.XXXXXX")"
		# A copy without the AppImage mark (bytes 8-10 of the ELF header) unpacks
		# itself just the same, also where the kernel hands x86_64 programs to an
		# emulator that knows them by their header.
		cp "$image" "$work/in.AppImage"
		printf '\0\0\0' | dd of="$work/in.AppImage" bs=1 seek=8 conv=notrunc status=none
		(cd "$work" && "${no_key[@]}" ./in.AppImage --appimage-extract >/dev/null)
		rm "$work/in.AppImage"
		rm -f "$work"/squashfs-root/usr/lib/libwayland-*
		sed -i '1a unset LD_LIBRARY_PATH PYTHONHOME PYTHONPATH PERLLIB QT_PLUGIN_PATH GST_PLUGIN_SYSTEM_PATH GST_PLUGIN_SYSTEM_PATH_1_0 GTK_PATH GTK_EXE_PREFIX GTK_DATA_PREFIX GTK_IM_MODULE_FILE GTK_THEME GDK_BACKEND GDK_PIXBUF_MODULE_FILE GIO_EXTRA_MODULES APPDIR APPIMAGE' \
			"$work/squashfs-root/usr/bin/xdg-open"
		sed -i '1c #!/bin/bash\nunset LD_LIBRARY_PATH' "$work/squashfs-root/AppRun"
		chmod -R a+rX "$work/squashfs-root"
		OUTPUT="$work/out.AppImage" ARCH="$(uname -m)" "${no_key[@]}" \
			"${XDG_CACHE_HOME:-$HOME/.cache}/tauri/linuxdeploy-plugin-appimage.AppImage" \
			--appdir "$work/squashfs-root"
		mv "$work/out.AppImage" "$image"
		rm -rf "$work"
		[ -e "$image.sig" ] || return 0
		rm "$image.sig"
		# `tauri build` also takes a path in TAURI_SIGNING_PRIVATE_KEY; `signer
		# sign` reads that variable as the key itself.
		if [ -f "${TAURI_SIGNING_PRIVATE_KEY:-}" ]; then
			TAURI_SIGNING_PRIVATE_KEY_PATH="$TAURI_SIGNING_PRIVATE_KEY" \
				env -u TAURI_SIGNING_PRIVATE_KEY "$tauri" signer sign "$image" >/dev/null
		else
			"$tauri" signer sign "$image" >/dev/null
		fi
	}

	# The status is kept, not left to set -e: without the updater key the CLI
	# writes the bundles and then fails at signing, and the paths of what it did
	# write are still worth printing.
	status=0
	(
		cd "$root/src-tauri" && "$tauri" build "$@"
	) || status=$?

	for kind in $kinds; do
		case "$kind" in
		appimage) suffix=AppImage ;;
		deb | rpm) suffix="$kind" ;;
		*) continue ;;
		esac
		# Without nullglob an unmatched pattern stays literal, so "one entry
		# that is a file" is the exactly-one check.
		found=("$bundle_dir/$kind"/*."$suffix")
		if [ "${#found[@]}" -ne 1 ] || [ ! -f "${found[0]}" ]; then
			# After a failed build the CLI's own error is the one to read.
			if [ "$status" -eq 0 ]; then
				echo "error: expected exactly one *.$suffix in $bundle_dir/$kind, found: ${found[*]}" >&2
				exit 1
			fi
			echo "note: not produced: $bundle_dir/$kind/*.$suffix" >&2
			continue
		fi
		if [ "$kind" = appimage ]; then
			repair_appimage "${found[0]}"
		fi
		echo "built ${found[0]}"
		# Only the AppImage signature is expected: it is what the updater
		# downloads. Another one is listed if the CLI wrote it.
		if [ -s "${found[0]}.sig" ]; then
			echo "built ${found[0]}.sig"
		elif [ "$kind" = appimage ]; then
			echo "note: not produced: ${found[0]}.sig (is TAURI_SIGNING_PRIVATE_KEY exported?)" >&2
		fi
	done
	exit "$status"
fi

# --- Windows route ----------------------------------------------------------
# DOTLORE_TARGET=<x86_64|aarch64>-pc-windows-msvc cross-builds the NSIS
# setup.exe on this Mac with cargo-xwin instead of the macOS bundle below.
# Unset or empty keeps the macOS route. Checked before anything runs, so a
# typo builds nothing rather than silently falling back to a macOS bundle.
#
# The updater key (TAURI_SIGNING_PRIVATE_KEY / _PASSWORD) comes from the
# caller's environment, as on macOS: this script never reads or prints it.
if [ -n "${DOTLORE_TARGET:-}" ]; then
	case "$DOTLORE_TARGET" in
	x86_64-pc-windows-msvc | aarch64-pc-windows-msvc) ;;
	*)
		echo "error: DOTLORE_TARGET must be x86_64-pc-windows-msvc or aarch64-pc-windows-msvc, not '$DOTLORE_TARGET'" >&2
		exit 1
		;;
	esac

	# cargo-xwin environment, the same as scripts/windows-tests.sh. ring builds
	# with plain clang on aarch64-pc-windows-msvc and chokes on cargo-xwin's
	# clang-cl "/imsvc" flags, which scripts/xwin-shims/clang rewrites; the shim
	# runs the real clang from DOTLORE_LLVM_BIN. LNK4099 (no PDBs for the CRT) is
	# the only linker warning suppressed.
	DOTLORE_LLVM_BIN="$(brew --prefix llvm)/bin"
	export DOTLORE_LLVM_BIN
	export PATH="$root/scripts/xwin-shims:$DOTLORE_LLVM_BIN:$PATH"
	export XWIN_CACHE_DIR=/Volumes/Thi2TB/cargo-target/xwin-cache
	export XWIN_ACCEPT_LICENSE=1
	export CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS="-C link-arg=/IGNORE:4099"
	export CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C link-arg=/IGNORE:4099"

	# Called directly, not through scripts/tauri.sh: that forwards `build` back
	# here. beforeBuildCommand still builds the UI.
	tauri="$root/node_modules/.bin/tauri"
	if [ ! -x "$tauri" ]; then
		echo "error: no Tauri CLI at $tauri — run pnpm install at the repo root" >&2
		exit 1
	fi

	# Same target-dir lookup as the macOS route below.
	unset CARGO_TARGET_DIR
	target_dir="$(cargo metadata --no-deps --format-version 1 --manifest-path "$root/src-tauri/Cargo.toml" |
		python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
	# Not `-d`: a never-built checkout has no target directory yet.
	case "$target_dir" in /?*) ;; *)
		echo "error: cargo metadata gave no usable target directory: '${target_dir}'" >&2
		exit 1
		;;
	esac

	# The bundler never clears this folder. A setup.exe and .sig left by an
	# earlier run would pass the checks below even if this build signed nothing,
	# and after a version bump the old setup.exe would sit next to the new one.
	nsis_dir="$target_dir/$DOTLORE_TARGET/release/bundle/nsis"
	rm -rf "$nsis_dir"

	(
		cd "$root/src-tauri"
		"$tauri" build --runner cargo-xwin --target "$DOTLORE_TARGET" --bundles nsis
	)

	# Without nullglob an unmatched pattern stays literal, so "one entry that is
	# a file" is the exactly-one check.
	setups=("$nsis_dir"/*-setup.exe)
	if [ "${#setups[@]}" -ne 1 ] || [ ! -f "${setups[0]}" ]; then
		echo "error: expected exactly one *-setup.exe in $nsis_dir, found: ${setups[*]}" >&2
		exit 1
	fi
	setup="${setups[0]}"
	if [ ! -s "$setup.sig" ]; then
		echo "error: no updater signature $setup.sig — is TAURI_SIGNING_PRIVATE_KEY exported?" >&2
		exit 1
	fi
	echo "built $setup"
	echo "built $setup.sig"
	exit 0
fi

want=(aarch64-apple-darwin x86_64-apple-darwin)

# --- targets ----------------------------------------------------------------
# A missing target degrades to a single-arch build with a warning. Failing the
# whole release because one Mac only ever runs one architecture is not useful.
# No rustup at all — a Homebrew toolchain, say — degrades the same way instead
# of dying on a bare "command not found": rustc knows its own host triple, and
# cargo can build for that one without rustup's help.
if command -v rustup >/dev/null 2>&1; then
	installed="$(rustup target list --installed)"
else
	echo "warning: rustup not found — only this Mac's own target is available" >&2
	installed="$(rustc -vV | sed -n 's/^host: //p')"
fi
have=()
n=0
for t in "${want[@]}"; do
	if grep -qx "$t" <<<"$installed"; then
		have+=("$t")
		n=$((n + 1))
	else
		echo "warning: target $t is not installed — 'rustup target add $t' to include it" >&2
	fi
done
if [ "$n" -eq 0 ]; then
	echo "error: no macOS target installed" >&2
	exit 1
fi
if [ "$n" -lt "${#want[@]}" ]; then
	echo "warning: the bundle will NOT be universal (${have[*]} only)" >&2
fi

# --- tauri -------------------------------------------------------------------
# Invoke the Tauri CLI from src-tauri. It resolves tauri.conf.json and
# beforeBuildCommand relative to that directory, where `pnpm ui:build` walks up
# to the root package.
#
# Prefer the @tauri-apps/cli binary scripts/tauri.sh already uses, so a fresh
# clone builds after `pnpm install` alone and CI spends no time on
# `cargo install tauri-cli`. A cargo-tauri already on PATH still works.
tauri="$root/node_modules/.bin/tauri"
if [ ! -x "$tauri" ]; then
	if command -v cargo-tauri >/dev/null 2>&1; then
		tauri="$(command -v cargo-tauri)"
	else
		echo "error: no Tauri CLI found — run pnpm install at the repo root" >&2
		exit 1
	fi
fi

tauri_args=(build)
# universal-apple-darwin hard-fails if a slice is missing. One target: omit
# --target entirely so the CLI builds the host triple.
if [ "$n" -eq "${#want[@]}" ]; then
	tauri_args+=(--target universal-apple-darwin)
fi

# tauri.macos.conf.json pins bundle.macOS.signingIdentity to "-" so a local build
# produces an ad-hoc-signed, runnable bundle without a Developer ID. A real
# release overrides it here rather than relying on whether the
# APPLE_SIGNING_IDENTITY environment variable outranks the config value: that
# precedence is undocumented, and getting it wrong ships an ad-hoc bundle that
# looks fine in CI and is blocked by Gatekeeper on every user's Mac. An explicit
# --config leaves nothing to resolve. python3 builds the JSON so an identity
# containing a quote cannot produce a malformed override.
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
	tauri_args+=(--config "$(python3 -c '
import json, os
print(json.dumps({"bundle": {"macOS": {"signingIdentity": os.environ["APPLE_SIGNING_IDENTITY"]}}}))
')")
fi

# Extra arguments go to `tauri build` as they are. A local test build uses
# `pnpm build --bundles app`: it skips the DMG, whose script drives Finder
# (opens and resizes the mounted volume's window) on every build.
tauri_args+=("$@")

# The target dir comes from Cargo's config: a repo-root .cargo/config.toml
# (gitignored, e.g. an external SSD) or else src-tauri/target. An
# inherited CARGO_TARGET_DIR would override that config, so drop it, then ask
# Cargo where the bundle will land.
unset CARGO_TARGET_DIR
target_dir="$(cargo metadata --no-deps --format-version 1 --manifest-path "$root/src-tauri/Cargo.toml" |
	python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"

(
	cd "$root/src-tauri"
	"$tauri" "${tauri_args[@]}"
)

# A universal build lands under <target>/universal-apple-darwin/...;
# the documented path is <target>/release/bundle/. Mirror the WHOLE
# bundle directory, not just Dotlore.app: with createUpdaterArtifacts the
# bundler also emits macos/Dotlore.app.tar.gz and its .sig, and the dmg target
# emits dmg/*.dmg. Mirroring only the .app stranded all three in the universal
# directory, where the release pipeline does not look for them.
bundle_release="$target_dir/release/bundle"
app_release="$bundle_release/macos/Dotlore.app"
if [ "$n" -eq "${#want[@]}" ]; then
	bundle_universal="$target_dir/universal-apple-darwin/release/bundle"
	if [ ! -d "$bundle_universal/macos/Dotlore.app" ]; then
		echo "error: expected $bundle_universal/macos/Dotlore.app after a universal tauri build" >&2
		exit 1
	fi
	# Replaced wholesale so a single-arch build's leftovers cannot survive next
	# to universal ones and be picked up by a later glob.
	rm -rf "$bundle_release"
	mkdir -p "$(dirname "$bundle_release")"
	ditto "$bundle_universal" "$bundle_release"
fi

if [ ! -d "$app_release" ]; then
	echo "error: bundle not created at $app_release" >&2
	exit 1
fi

# Info.plist names CFBundleIconName, so on macOS 26 the Dock draws the icon out
# of Contents/Resources/Assets.car and falls back to icon.icns — inside the
# system's grey backdrop — when it is missing. The file gets there through
# bundle.resources in tauri.macos.conf.json, a copy that fails silently if the key is
# ever renamed or the source deleted. Asserted here because the result is a
# green release whose icon only looks wrong once it is on a user's Dock.
if [ ! -s "$app_release/Contents/Resources/Assets.car" ]; then
	echo "error: no Contents/Resources/Assets.car in the bundle — check bundle.resources in src-tauri/tauri.macos.conf.json and that src-tauri/icons/Assets.car exists (scripts/icon.sh rebuilds it)" >&2
	exit 1
fi

# The other half. src-tauri/Info.plist is merged by filename convention, with no
# entry in tauri.conf.json to keep it honest, so a CLI that stops honouring that
# convention drops CFBundleIconName and the Dock falls back to icon.icns —
# plated — with the Assets.car sitting right there, unread and unasserted.
if [ "$(plutil -extract CFBundleIconName raw -o - "$app_release/Contents/Info.plist" 2>/dev/null)" != "Icon" ]; then
	echo "error: CFBundleIconName is not \"Icon\" in the built Info.plist — is src-tauri/Info.plist still merged by the Tauri CLI?" >&2
	exit 1
fi

echo "built $app_release"
lipo -info "$app_release/Contents/MacOS/dotlore" || true

# Named, not globbed, so a missing updater artifact is visible here rather than
# at the point the release pipeline tries to upload it.
for extra in "$bundle_release"/dmg/*.dmg "$app_release.tar.gz" "$app_release.tar.gz.sig"; do
	if [ -e "$extra" ]; then
		echo "built $extra"
	else
		echo "note: not produced: $extra" >&2
	fi
done
