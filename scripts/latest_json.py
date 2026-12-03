#!/usr/bin/env python3
"""The updater manifest (latest.json) for scripts/release-local.sh.

  latest_json.py build <version> <tag> <repo> <darwin.sig> <win-x64.sig> <win-arm64.sig>
      print latest.json to stdout
  latest_json.py check <latest.json> <version>
      assert every platform key; exit non-zero on the first problem

Tested by scripts/latest_json.test.sh. No network, no keys.
"""
import base64
import datetime
import json
import sys

# The updater looks up "{target}-{arch}", so every key must be present.
# darwin-universal is harmless and is what newer clients prefer.
PLATFORMS = (
    "darwin-aarch64",
    "darwin-x86_64",
    "darwin-universal",
    "windows-x86_64",
    "windows-aarch64",
)


def read_sig(path):
    return open(path).read().strip()


def build(version, tag, repo, darwin_sig, win_x64_sig, win_arm64_sig):
    base = f"https://github.com/{repo}/releases/download/{tag}"
    # One universal tarball serves all three darwin keys.
    darwin = {"signature": read_sig(darwin_sig), "url": f"{base}/Dotlore.app.tar.gz"}
    win_x64 = {
        "signature": read_sig(win_x64_sig),
        "url": f"{base}/Dotlore_{version}_x64-setup.exe",
    }
    win_arm64 = {
        "signature": read_sig(win_arm64_sig),
        "url": f"{base}/Dotlore_{version}_arm64-setup.exe",
    }
    print(json.dumps({
        "version": version,
        "pub_date": datetime.datetime.now(datetime.timezone.utc)
            .replace(microsecond=0).isoformat().replace("+00:00", "Z"),
        "platforms": {
            "darwin-aarch64": darwin,
            "darwin-x86_64": darwin,
            "darwin-universal": darwin,
            "windows-x86_64": win_x64,
            "windows-aarch64": win_arm64,
        },
    }, indent=2))


def check(path, expected):
    manifest = json.load(open(path))
    if manifest.get("version") != expected:
        sys.exit(f"error: latest.json version {manifest.get('version')!r} != tag version {expected!r}")
    platforms = manifest.get("platforms") or {}
    for key in PLATFORMS:
        platform = platforms.get(key)
        if not platform:
            sys.exit(f"error: latest.json has no {key} entry — the updater would never resolve an update for it.")
        signature = platform.get("signature", "").strip()
        if not signature:
            sys.exit(f"error: latest.json {key} has an empty signature — every client would silently refuse the update.")
        # The client base64-decodes this string and parses the result as a
        # minisign signature file. Putting the raw file in instead of its
        # base64 is the shape mistake that still LOOKS like a signature in
        # the manifest, and it fails on every client, not in CI.
        try:
            decoded = base64.b64decode(signature, validate=True).decode()
        except Exception as e:
            sys.exit(f"error: latest.json {key} signature is not valid base64 ({e}) — it must be the .sig file's contents verbatim.")
        if not decoded.lstrip().startswith("untrusted comment:"):
            sys.exit(f"error: latest.json {key} signature does not decode to a minisign signature file.")
        if not platform.get("url", "").startswith("https://"):
            sys.exit(f"error: latest.json {key} has no https url.")

    # Informational, never fatal. plugins.updater.requireSignedVersion is
    # left unset (defaults false) until this line proves the bundler stamps
    # a version into the signature's trusted comment on this toolchain.
    # Turning it on without that would strand every install, exactly the way
    # a wrong pubkey would. Read this in the first release's log, then decide.
    trusted = base64.b64decode(platforms["darwin-aarch64"]["signature"]).decode()
    stamped = [ln for ln in trusted.splitlines() if ln.startswith("trusted comment:")]
    print(f"trusted comment: {stamped[0] if stamped else '(none)'}")
    print("requireSignedVersion is safe to enable"
          if stamped and "version:" in stamped[0]
          else "requireSignedVersion must stay off — no version: in the trusted comment")

    print(f"latest.json asserted: all {len(PLATFORMS)} platform keys present, signatures decode as minisign.")


def main(argv):
    if len(argv) == 8 and argv[1] == "build":
        build(*argv[2:])
    elif len(argv) == 4 and argv[1] == "check":
        check(*argv[2:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
