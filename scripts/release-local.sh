#!/usr/bin/env bash
#
# Release Dotlore from this Mac: build a signed + notarized universal bundle
# and the two Windows NSIS setup.exe files (x64, arm64; unsigned, updater-signed)
# through scripts/build.sh, check every artifact, push the tag, publish the
# GitHub release (draft, upload, publish), dispatch the website deploy and update the
# Homebrew cask in the tap Coprimal/homebrew-tap (scripts/publish-cask.sh).
# Nothing is tagged or published unless the build and every check pass.
# After the release, --clean-local sweeps this Mac's stale Cargo builds.
#
# Linux bundles cannot be built on a Mac. To ship them, run
# `scripts/linux-vm.sh release` first (it builds this commit in the Linux build
# VMs and signs here), and set DOTLORE_LINUX_ARTIFACTS to the folder it prints.
# Unset, the release has no Linux files.
#
# Secrets come from the login keychain and ~/.tauri, travel only as an env
# prefix on the scripts/build.sh call, and are never printed.
set -euo pipefail

repo="Coprimal/dotlore"
identity="Developer ID Application: Anh-Thi Dinh (86H6CNLN4C)"
api_key_id="Q76HXMGCWL"
key_path="$HOME/.appstoreconnect/private_keys/AuthKey_$api_key_id.p8"
updater_key="$HOME/.tauri/dotlore.key"
notary_service="dotlore-notary-issuer"
updater_service="dotlore-updater-signing"

usage() {
	cat <<EOF
Usage: scripts/release-local.sh --expect-version <X.Y.Z> [--dry-run | --build-only | --publish-only | --clean-local]

  --expect-version <v>  the version to release as tag v<v> (must match src-tauri/Cargo.toml)
  --dry-run             run the preflight checks only (no build, tag or publish)
  --build-only          build and check every artifact, no tag and no publish
  --publish-only        resume after the tag push: reuse the built artifacts and publish
  --clean-local         after the release is published: sweep Cargo builds unused for 7 days
  -h, --help            show this help

  DOTLORE_LINUX_ARTIFACTS=<absolute dir>  also release the Linux bundles in <dir>
                                          (set it again with --publish-only)
EOF
}

fail() {
	echo "error: $*" >&2
	exit 1
}

ver=""
mode="release"
while [ $# -gt 0 ]; do
	case "$1" in
		--expect-version)
			[ $# -ge 2 ] || fail "--expect-version requires a value"
			ver="$2"
			shift
			;;
		--dry-run | --build-only | --publish-only | --clean-local)
			[ "$mode" = "release" ] || fail "--dry-run, --build-only, --publish-only and --clean-local are mutually exclusive"
			mode="${1#--}"
			;;
		-h | --help)
			usage
			exit 0
			;;
		*)
			usage >&2
			fail "unknown argument: $1"
			;;
	esac
	shift
done

[ -n "$ver" ] || {
	usage >&2
	fail "--expect-version is required"
}
[[ "$ver" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "--expect-version must be X.Y.Z (got $ver)"
tag="v$ver"

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"

export GH_REPO="$repo"
# Only the App Store Connect API key path may notarize; an ambient Apple ID or
# certificate would make Tauri pick another path or run its own keychain import.
unset APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD
# scripts/build.sh takes its Windows route whenever DOTLORE_TARGET is set; the
# macOS build must never be skipped by one left in this shell.
unset DOTLORE_TARGET

# After a release: once $tag is GitHub's latest stable release, its builds are no
# longer needed (a --publish-only rerun refuses a published release, and the cask
# step needs no local file). cargo sweep drops the Cargo builds unused for 7 days,
# on the SSD target dir that .cargo/config.toml names; it leaves the bundles alone.
if [ "$mode" = "clean-local" ]; then
	state="$(gh release view "$tag" --json isDraft,isPrerelease -q '"\(.isDraft) \(.isPrerelease)"' 2>/dev/null || true)"
	[ "$state" = "false false" ] || fail "release $tag is not published as a stable release yet: publish it first (its builds may still be needed)"
	latest="$(gh release view --json tagName -q .tagName 2>/dev/null || true)"
	[ "$latest" = "$tag" ] || fail "GitHub's latest release is ${latest:-unknown}, not $tag"
	unset CARGO_TARGET_DIR
	target_dir="$(cargo metadata --no-deps --format-version 1 --manifest-path "$root/src-tauri/Cargo.toml" |
		python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
	if [ -d "$target_dir" ]; then
		before="$(du -sh "$target_dir" | cut -f1)"
		cargo sweep --time 7 "$root/src-tauri"
		echo "Cargo target dir $target_dir: $before → $(du -sh "$target_dir" | cut -f1)"
	else
		echo "Cargo target dir $target_dir is not mounted: skipped"
	fi
	exit 0
fi

tmp="$(mktemp -d)"
tag_pushed=0
cleanup() {
	local status=$?
	rm -rf "$tmp"
	if [ "$status" -ne 0 ] && [ "$tag_pushed" -eq 1 ]; then
		echo "tag $tag is pushed; never delete it. Resume: pnpm release --expect-version $ver --publish-only" >&2
		if [ -n "${DOTLORE_LINUX_ARTIFACTS:-}" ]; then
			echo "keep DOTLORE_LINUX_ARTIFACTS=$DOTLORE_LINUX_ARTIFACTS set for the resume, or it publishes without Linux" >&2
		fi
	fi
}
trap cleanup EXIT

echo "==> preflight for $tag ($mode)"

# --- every mode -----------------------------------------------------------------
gh auth status >/dev/null 2>&1 || fail "gh is not authenticated. Run: gh auth login"
case "$(git remote get-url origin)" in
	*"$repo"*) ;;
	*) fail "origin is not $repo" ;;
esac
if [ "$mode" != "build-only" ]; then
	# The last step (scripts/publish-cask.sh) commits to the Homebrew tap: check push rights before building.
	TAP_REPO="${TAP_REPO:-Coprimal/homebrew-tap}"
	export TAP_REPO
	[[ "$(gh api "repos/$TAP_REPO" --jq .permissions.push 2>/dev/null)" == "true" ]] ||
		fail "gh has no push rights on the Homebrew tap $TAP_REPO (set TAP_REPO, or use an account that can push)"
	[ -x scripts/publish-cask.sh ] || fail "scripts/publish-cask.sh is missing or not executable"
fi

# src-tauri/Cargo.toml [package] version is the single source of truth.
cargo_ver="$(python3 -c 'import tomllib;print(tomllib.load(open("src-tauri/Cargo.toml","rb"))["package"]["version"])')"
[ "$cargo_ver" = "$ver" ] ||
	fail "src-tauri/Cargo.toml version is $cargo_ver, expected $ver. Bump the version files (/cf-ship does this) first"

# Literal string comparison, not a regex: awk processes backslash escapes in -v
# assignments, so an escaped "1\.0\.0" would arrive as "1.0.0" with wildcard dots.
# The body is written to a file for --notes-file and never printed.
[ -f CHANGELOG.md ] || fail "CHANGELOG.md not found"
awk -v v="$ver" '
	function is_version_heading(line, ver,   rest, nxt) {
		if (substr(line, 1, 3) != "## ") return 0
		rest = substr(line, 4)
		if (substr(rest, 1, 1) == "v") rest = substr(rest, 2)
		if (substr(rest, 1, length(ver)) != ver) return 0
		nxt = substr(rest, length(ver) + 1, 1)
		return (nxt == "" || nxt == " " || nxt == "(")
	}
	is_version_heading($0, v) { found = 1; next }
	found && substr($0, 1, 3) == "## " { exit }
	found { print }
' CHANGELOG.md >"$tmp/notes.md"
grep -q '[^[:space:]]' "$tmp/notes.md" || fail "CHANGELOG.md has no non-empty '## $tag' section"

# --- Linux artifacts (opt-in) -----------------------------------------------------
# Built elsewhere, so checked before anything is built here, and copied into $tmp
# under their release names: a change in the folder during the long Mac build
# cannot reach the release. An arch is shipped whole or not at all.
linux_assets=()
linux_manifest=()
if [ -n "${DOTLORE_LINUX_ARTIFACTS:-}" ]; then
	linux_dir="$DOTLORE_LINUX_ARTIFACTS"
	case "$linux_dir" in /*) ;; *) fail "DOTLORE_LINUX_ARTIFACTS must be an absolute path" ;; esac
	[ -d "$linux_dir" ] || fail "DOTLORE_LINUX_ARTIFACTS is not a directory: $linux_dir"
	# scripts/linux-vm.sh records the commit it built: bundles of an older one
	# with the same version must not ship.
	if [ -f "$linux_dir/commit" ] && [ "$(<"$linux_dir/commit")" != "$(git rev-parse HEAD)" ]; then
		fail "the bundles in $linux_dir are not from HEAD. Run: scripts/linux-vm.sh release"
	fi
	known=" "
	for arch in x86_64 aarch64; do
		# The bundler's own names; the arch spelling differs per package format.
		case "$arch" in
			x86_64) appimage="Dotlore_${ver}_amd64.AppImage" deb="Dotlore_${ver}_amd64.deb" ;;
			aarch64) appimage="Dotlore_${ver}_aarch64.AppImage" deb="Dotlore_${ver}_arm64.deb" ;;
		esac
		rpm="Dotlore-${ver}-1.$arch.rpm"
		known="$known$appimage $deb $rpm "
		[ -e "$linux_dir/$appimage" ] || [ -e "$linux_dir/$deb" ] || [ -e "$linux_dir/$rpm" ] || continue
		for f in "$appimage" "$appimage.sig" "$deb" "$deb.sig" "$rpm" "$rpm.sig"; do
			[ -s "$linux_dir/$f" ] || fail "missing or empty Linux artifact: $linux_dir/$f"
		done
		stable="Dotlore-linux-$arch"
		linux_manifest+=("--linux-$arch")
		# The order latest_json.py expects: AppImage, deb, rpm.
		for f in "$appimage" "$deb" "$rpm"; do
			python3 scripts/latest_json.py linux-sig src-tauri/tauri.conf.json "$linux_dir/$f.sig" "$f"
			name="$stable.${f##*.}"
			cp "$linux_dir/$f" "$tmp/$name"
			cp "$linux_dir/$f.sig" "$tmp/$name.sig"
			linux_assets+=("$tmp/$name" "$tmp/$name.sig")
			linux_manifest+=("https://github.com/$repo/releases/download/$tag/$name" "$tmp/$name.sig")
		done
	done
	# A package of another version, or a renamed one, must not be skipped in silence.
	for f in "$linux_dir"/*.AppImage "$linux_dir"/*.deb "$linux_dir"/*.rpm; do
		[ -e "$f" ] || continue
		case "$known" in
			*" $(basename "$f") "*) ;;
			*) fail "unexpected file in DOTLORE_LINUX_ARTIFACTS (not a $ver bundle): $f" ;;
		esac
	done
	[ "${#linux_assets[@]}" -gt 0 ] || fail "no $ver Linux bundles in $linux_dir"
fi

# --- repository state -------------------------------------------------------------
if [ "$mode" = "release" ] || [ "$mode" = "dry-run" ]; then
	[ "$(git rev-parse --abbrev-ref HEAD)" = "main" ] || fail "must release from main"
	[ -z "$(git status --porcelain)" ] || fail "working tree is not clean"
	git fetch -q origin
	release_sha="$(git rev-parse HEAD)"
	[ "$release_sha" = "$(git rev-parse origin/main)" ] || fail "HEAD is not origin/main; push or pull first"
	git rev-parse -q --verify "refs/tags/$tag" >/dev/null && fail "tag $tag already exists locally"
	if git ls-remote --exit-code --tags origin "refs/tags/$tag" >/dev/null; then
		fail "tag $tag already exists on origin"
	fi
fi

if [ "$mode" = "publish-only" ]; then
	[ -z "$(git status --porcelain)" ] || fail "working tree is not clean"
	# Lightweight tags have no peeled ^{} entry, so fall back to the tag itself.
	remote_sha="$(git ls-remote origin "refs/tags/$tag^{}" | cut -f1)"
	[ -n "$remote_sha" ] || remote_sha="$(git ls-remote origin "refs/tags/$tag" | cut -f1)"
	[ -n "$remote_sha" ] || fail "tag $tag is not on origin; release without --publish-only"
	[ "$remote_sha" = "$(git rev-parse HEAD)" ] || fail "tag $tag on origin is not HEAD; check out $tag first"
	# A published release is never touched: clients may already have its latest.json.
	if [ "$(gh release view "$tag" --json isDraft -q .isDraft 2>/dev/null || echo none)" = "false" ]; then
		fail "release $tag is already published. If the website is stale, run: gh workflow run pages.yml --ref main"
	fi
	tag_pushed=1
fi

# --- build setup ------------------------------------------------------------------
if [ "$mode" != "publish-only" ]; then
	# Fail, not warn: scripts/build.sh degrades to a single-arch bundle.
	installed="$(rustup target list --installed)"
	for t in aarch64-apple-darwin x86_64-apple-darwin aarch64-pc-windows-msvc x86_64-pc-windows-msvc; do
		grep -qx "$t" <<<"$installed" || fail "rust target $t is not installed. Run once: rustup target add $t"
	done
	# The Windows route of scripts/build.sh (see CONTRIBUTING "Windows builds").
	cargo xwin --version >/dev/null 2>&1 || fail "cargo-xwin is not installed. Run once: cargo install --locked cargo-xwin"
	command -v makensis >/dev/null 2>&1 || fail "makensis is not installed. Run once: brew install nsis"
	# `brew --prefix llvm` prints the path even when llvm is missing, and the
	# xwin clang shim would only fail after the macOS build and notarization.
	[ -x "$(brew --prefix llvm 2>/dev/null)/bin/clang" ] || fail "llvm is not installed. Run once: brew install llvm"
	identities="$(security find-identity -v -p codesigning)"
	grep -qF "$identity" <<<"$identities" || fail "signing identity not in the login keychain: $identity"
	[ -s "$key_path" ] ||
		fail "no App Store Connect key at $key_path. Run once: install -d -m 700 \"$(dirname "$key_path")\" && install -m 600 <path to AuthKey_$api_key_id.p8> \"$key_path\""
	[ -s "$updater_key" ] || fail "no updater signing key at $updater_key. Restore it from your backup; it can never be regenerated"
	for svc in "$notary_service" "$updater_service"; do
		security find-generic-password -s "$svc" >/dev/null 2>&1 ||
			fail "keychain item $svc not found. Run once: security add-generic-password -a \"\$USER\" -s $svc -w"
	done
	# notarytool echoes an invalid --issuer back in its error, so check the shape
	# here, before the build, without ever printing the value.
	[[ "$(security find-generic-password -s "$notary_service" -w)" =~ ^[0-9A-Fa-f]{8}(-[0-9A-Fa-f]{4}){3}-[0-9A-Fa-f]{12}$ ]] ||
		fail "keychain item $notary_service does not hold an App Store Connect Issuer ID (a UUID). Replace it: security add-generic-password -U -a \"\$USER\" -s $notary_service -w"
fi

if [ "$mode" = "dry-run" ]; then
	echo "dry run: preflight passed for $tag"
	exit 0
fi

# --- build ------------------------------------------------------------------------
if [ "$mode" != "publish-only" ]; then
	echo "==> building $tag"
	pnpm install --frozen-lockfile
	# Plain assignments, so set -e catches a failed read.
	issuer="$(security find-generic-password -s "$notary_service" -w)"
	updater_pw="$(security find-generic-password -s "$updater_service" -w)"
	updater_key_text="$(<"$updater_key")"
	APPLE_SIGNING_IDENTITY="$identity" \
		APPLE_API_KEY="$api_key_id" \
		APPLE_API_ISSUER="$issuer" \
		APPLE_API_KEY_PATH="$key_path" \
		TAURI_SIGNING_PRIVATE_KEY="$updater_key_text" \
		TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$updater_pw" \
		bash scripts/build.sh
	# Judged by exit status only: makensis prints "warning 5202" on every Mac
	# build, so no output line may be read as a failure.
	for t in x86_64-pc-windows-msvc aarch64-pc-windows-msvc; do
		echo "==> building $tag for $t"
		DOTLORE_TARGET="$t" \
			TAURI_SIGNING_PRIVATE_KEY="$updater_key_text" \
			TAURI_SIGNING_PRIVATE_KEY_PASSWORD="$updater_pw" \
			bash scripts/build.sh
	done
	unset issuer updater_pw updater_key_text
fi

# --- artifact checks --------------------------------------------------------------
echo "==> checking the artifacts"
# Same resolution as scripts/build.sh: Cargo's config decides the target dir.
unset CARGO_TARGET_DIR
target_dir="$(cargo metadata --no-deps --format-version 1 --manifest-path "$root/src-tauri/Cargo.toml" |
	python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
bundle="$target_dir/universal-apple-darwin/release/bundle"
app="$bundle/macos/Dotlore.app"
[ -d "$app" ] || fail "no bundle at $app"

app_ver="$(plutil -extract CFBundleShortVersionString raw -o - "$app/Contents/Info.plist")"
[ "$app_ver" = "$ver" ] || fail "$app is version $app_ver, expected $ver"

archs="$(lipo -archs "$app/Contents/MacOS/dotlore")"
for arch in x86_64 arm64; do
	grep -qw "$arch" <<<"$archs" || fail "not a universal binary (archs: $archs); the $arch slice is missing"
done

sign_info="$(codesign -dv --verbose=2 "$app" 2>&1)" || fail "codesign cannot read the signature of $app"
grep -qxF "Authority=$identity" <<<"$sign_info" || fail "$app is not signed by $identity"
xcrun stapler validate "$app" || fail "$app has no valid stapled notarization ticket"
gatekeeper="$(spctl --assess --type execute -vv "$app" 2>&1)" || fail "Gatekeeper rejects $app: $gatekeeper"
grep -qF "Notarized Developer ID" <<<"$gatekeeper" || fail "$app is not notarized: $gatekeeper"

for f in "$app.tar.gz" "$app.tar.gz.sig"; do
	[ -s "$f" ] || fail "missing or empty updater artifact: $f (is bundle.createUpdaterArtifacts still true?)"
	# The target dir persists between builds, so an old tarball would still pass -s.
	[ "$f" -nt "$app/Contents/Info.plist" ] || fail "$f is older than $app; it is from an earlier build (is bundle.createUpdaterArtifacts still true?)"
done

shopt -s nullglob
dmgs=("$bundle"/dmg/*.dmg)
shopt -u nullglob
[ "${#dmgs[@]}" -eq 1 ] || fail "expected exactly one dmg in $bundle/dmg, found ${#dmgs[@]}"
dmg="${dmgs[0]}"
[[ "$(basename "$dmg")" == *"_${ver}_"* ]] || fail "$dmg does not carry version $ver"

# The Windows setup.exe files. scripts/build.sh clears each nsis folder before
# it builds, so exactly one versioned setup.exe and its .sig must be there.
windows_setup() {
	local triple="$1" arch="$2" dir setups
	dir="$target_dir/$triple/release/bundle/nsis"
	shopt -s nullglob
	setups=("$dir"/*-setup.exe)
	shopt -u nullglob
	[ "${#setups[@]}" -eq 1 ] || fail "expected exactly one setup.exe in $dir, found ${#setups[@]}"
	[ "${setups[0]}" = "$dir/Dotlore_${ver}_${arch}-setup.exe" ] ||
		fail "${setups[0]} is not Dotlore_${ver}_${arch}-setup.exe"
	[ -s "${setups[0]}" ] || fail "${setups[0]} is empty"
	[ -s "${setups[0]}.sig" ] || fail "missing or empty updater signature: ${setups[0]}.sig"
	echo "${setups[0]}"
}
win_x64="$(windows_setup x86_64-pc-windows-msvc x64)"
win_arm64="$(windows_setup aarch64-pc-windows-msvc arm64)"

# The updater manifest. Version and tag come from --expect-version, which the
# Cargo.toml check above already matched.
python3 scripts/latest_json.py build "$ver" "$tag" "$repo" \
	"$app.tar.gz.sig" "$win_x64.sig" "$win_arm64.sig" \
	${linux_manifest[@]+"${linux_manifest[@]}"} >"$tmp/latest.json"
python3 scripts/latest_json.py check "$tmp/latest.json" "$ver"

if [ "$mode" = "build-only" ]; then
	cp "$tmp/latest.json" "$bundle/latest.json"
	cat "$bundle/latest.json"
	echo "build only: every check passed for $tag"
	for f in "$app" "$app.tar.gz" "$app.tar.gz.sig" "$dmg" "$win_x64" "$win_x64.sig" "$win_arm64" "$win_arm64.sig" "$bundle/latest.json"; do
		echo "artifact: $f"
	done
	# Their copies in $tmp go away with this run.
	if [ -n "${DOTLORE_LINUX_ARTIFACTS:-}" ]; then
		echo "Linux bundles checked in $DOTLORE_LINUX_ARTIFACTS"
	fi
	exit 0
fi

# --- tag --------------------------------------------------------------------------
if [ "$mode" = "release" ]; then
	[ "$(git rev-parse HEAD)" = "$release_sha" ] && [ -z "$(git status --porcelain)" ] ||
		fail "source changed during the build; nothing was published"
	git fetch -q origin
	[ "$(git rev-parse origin/main)" = "$release_sha" ] || fail "origin/main moved during the build; nothing was published"
	if git ls-remote --exit-code --tags origin "refs/tags/$tag" >/dev/null; then
		fail "tag $tag appeared on origin during the build; nothing was published"
	fi
	echo "==> tagging $tag at $release_sha"
	git tag "$tag" "$release_sha"
	git push origin "refs/tags/$tag"
	tag_pushed=1
fi

# --- publish ----------------------------------------------------------------------
# Draft first, upload, publish last: the release is never visible half-uploaded,
# so latest.json never lands before the tarball it points at.
echo "==> publishing $tag"
# A leftover DRAFT from an earlier failed run is cleared. The tag is never
# deleted: --cleanup-tag is deliberately not passed.
if [ "$(gh release view "$tag" --json isDraft -q .isDraft 2>/dev/null || echo none)" = "true" ]; then
	echo "deleting a leftover draft release of $tag"
	gh release delete "$tag" --yes
fi
gh release create "$tag" --draft --verify-tag --title "Dotlore v$ver" --notes-file "$tmp/notes.md"
# The version-less aliases the website's Download buttons link.
cp "$dmg" "$tmp/Dotlore-universal.dmg"
cp "$win_x64" "$tmp/Dotlore-windows-x64-setup.exe"
cp "$win_arm64" "$tmp/Dotlore-windows-arm64-setup.exe"
gh release upload "$tag" "$dmg" "$tmp/Dotlore-universal.dmg" "$app.tar.gz" "$app.tar.gz.sig" \
	"$win_x64" "$win_x64.sig" "$tmp/Dotlore-windows-x64-setup.exe" \
	"$win_arm64" "$win_arm64.sig" "$tmp/Dotlore-windows-arm64-setup.exe" \
	"$tmp/latest.json" \
	${linux_assets[@]+"${linux_assets[@]}"}
gh release edit "$tag" --draft=false

# /releases/latest serves neither drafts nor prereleases.
state="$(gh release view "$tag" --json isDraft,isPrerelease -q '"\(.isDraft) \(.isPrerelease)"')"
[ "$state" = "false false" ] || fail "release $tag is not a published stable release (isDraft isPrerelease: $state)"
latest="$(gh release view --json tagName -q .tagName)"
[ "$latest" = "$tag" ] || fail "GitHub's latest release is $latest, not $tag; clients would not see the update"

gh workflow run pages.yml --ref main ||
	echo "warning: could not dispatch the website deploy. Run: gh workflow run pages.yml --ref main" >&2

# The release is complete: a failure below must not print the --publish-only resume hint.
tag_pushed=0
echo "==> homebrew cask"
scripts/publish-cask.sh "$ver" ||
	fail "release $tag is published, but the Homebrew cask was not updated. Run: GH_REPO=$repo TAP_REPO=$TAP_REPO scripts/publish-cask.sh $ver"

echo "release: $(gh release view "$tag" --json url -q .url)"
