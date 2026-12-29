#!/usr/bin/env python3
"""The updater manifest (latest.json) for scripts/release-local.sh.

  latest_json.py build <version> <tag> <repo> <darwin.sig> <win-x64.sig> <win-arm64.sig>
        [--linux-<arch> <appimage-url> <appimage.sig> <deb-url> <deb.sig> <rpm-url> <rpm.sig>]
      print latest.json to stdout; <arch> is x86_64 or aarch64, each at most
      once, and always with all three formats
  latest_json.py check <latest.json> <version>
      assert every platform key (Linux keys are optional, but an arch with any
      of them needs all three); exit non-zero on the first problem
  latest_json.py linux-sig <tauri.conf.json> <sigfile> <file-name>
      assert a .sig built on another machine was made with the key in
      tauri.conf.json, for a file of that name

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
# The updater tries "linux-<arch>-<bundle>" first and falls back to
# "linux-<arch>", which is the AppImage. Without the -deb and -rpm keys, those
# installs would download the AppImage and fail to install it.
# All absent from a release that had no Linux artifacts.
LINUX_ARCHES = ("x86_64", "aarch64")
# (key suffix, asset extension), in the order `build` takes its url/sig pairs.
LINUX_FORMATS = (("", "AppImage"), ("-deb", "deb"), ("-rpm", "rpm"))


def linux_keys(arch):
    """Manifest key -> the stable asset name its url must end with."""
    return {
        f"linux-{arch}{suffix}": f"Dotlore-linux-{arch}.{ext}"
        for suffix, ext in LINUX_FORMATS
    }


def read_sig(path):
    return open(path).read().strip()


def build(version, tag, repo, darwin_sig, win_x64_sig, win_arm64_sig, linux=None):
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
    linux_entries = {
        key: {"signature": read_sig(sig), "url": url}
        for arch, pairs in (linux or {}).items()
        for key, (url, sig) in zip(linux_keys(arch), pairs)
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
            **linux_entries,
        },
    }, indent=2))


def check(path, expected):
    manifest = json.load(open(path))
    if manifest.get("version") != expected:
        sys.exit(f"error: latest.json version {manifest.get('version')!r} != tag version {expected!r}")
    platforms = manifest.get("platforms") or {}
    linux = {}
    for arch in LINUX_ARCHES:
        keys = linux_keys(arch)
        if any(key in platforms for key in keys):
            linux.update(keys)
    for key in PLATFORMS + tuple(linux):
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
        if key in linux and not platform["url"].endswith("/" + linux[key]):
            sys.exit(f"error: latest.json {key} url does not end with /{linux[key]}: {platform['url']}")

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
    if linux:
        print(f"latest.json asserted: also {', '.join(linux)}.")


def linux_sig(conf, sig, name):
    # A minisign public key and signature both carry, on their second line,
    # base64 of: 2 algorithm bytes, the 8-byte key id, then the payload.
    def key_id(text):
        return base64.b64decode(text.splitlines()[1])[2:10]

    pubkey = json.load(open(conf))["plugins"]["updater"]["pubkey"]
    try:
        signature = base64.b64decode(read_sig(sig), validate=True).decode()
        same_key = key_id(signature) == key_id(base64.b64decode(pubkey).decode())
    except (ValueError, IndexError) as e:
        sys.exit(f"error: {sig} is not a Tauri updater signature ({e})")
    if not same_key:
        sys.exit(f"error: {sig} was signed with another key than plugins.updater.pubkey — every client would refuse the update.")
    trusted = [ln for ln in signature.splitlines() if ln.startswith("trusted comment:")]
    if not trusted or f"file:{name}" not in trusted[0].split("\t"):
        sys.exit(f"error: {sig} does not sign {name}: {trusted[0] if trusted else '(no trusted comment)'}")


def parse_linux(rest):
    """`--linux-<arch>` + three <url> <sigfile> pairs; each arch at most once."""
    linux = {}
    while rest:
        flag, values, rest = rest[0], rest[1:7], rest[7:]
        arch = flag[len("--linux-"):]
        if (not flag.startswith("--linux-") or arch not in LINUX_ARCHES or arch in linux
                or len(values) != 6 or any(v.startswith("--") for v in values)):
            sys.exit(__doc__)
        linux[arch] = list(zip(values[::2], values[1::2]))
    return linux


def main(argv):
    if len(argv) >= 8 and argv[1] == "build":
        build(*argv[2:8], linux=parse_linux(argv[8:]))
    elif len(argv) == 4 and argv[1] == "check":
        check(*argv[2:])
    elif len(argv) == 5 and argv[1] == "linux-sig":
        linux_sig(*argv[2:])
    else:
        sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv)
