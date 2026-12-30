//! Reading and writing immutable per-device bundles in the provider folder.
//!
//! Layout: `<base>/<slug>/manifest.json` and
//! `<base>/<slug>/devices/<device-id>/<seq:06>.bundle`, beside that device's
//! `device.json` and one `name-<unix ms>.json` per rename, where `base` is
//! `<provider_dir>/dotlore`, or an epoch directory `<provider_dir>/dotlore/e-<id>`
//! beside its `epoch.json` (see [`CloudTop`]). Settings snapshots live at
//! `<base>/_settings/<device-id>/<seq:06>.json`; `_settings` is never a slug,
//! since an underscore cannot appear in one, and follows the same write-once
//! rule. Password-wrapped keys of an encrypted epoch live at
//! `<base>/_keys/<seq:06>-<device-id>.json`, write-once too. Nothing here is
//! ever rewritten or deleted.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::crypt::{KeyWrap, Recipient};
use crate::project::{plain_name, stub_inner};

/// Per-device settings snapshots live here, beside the slug directories.
const SETTINGS_DIR: &str = "_settings";

/// Password-wrapped private keys of an encrypted epoch live here, beside the
/// slug directories; like `_settings`, never a slug.
const KEYS_DIR: &str = "_keys";

/// Per-device support markers (`<device-id>-f2.json`: this build joins
/// encrypted epochs) live here, beside the slug directories; never a slug.
const CLIENTS_DIR: &str = "_clients";

/// A key wrap is a few hundred bytes; anything past this is not one.
pub const MAX_KEY_WRAP_BYTES: u64 = 4 * 1024;

/// Per-slug metadata, written once by the device that creates the slug.
///
/// `display_name` and `is_agent` are write-once: the adding device records
/// the folder name and `Root::is_agent(home_dir)` so an unlinked row can be
/// grouped under AGENTS before any local path exists.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct Manifest {
    pub slug: String,
    pub display_name: String,
    pub is_agent: bool,
}

/// A slug directory plus the cleaned name and agent flag from its manifest.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SlugInfo {
    pub slug: String,
    pub display_name: String,
    pub is_agent: bool,
}

/// One device seen anywhere in the provider folder.
///
/// `projects` counts the slugs holding a directory for it; `last_seen` is the
/// newest bundle mtime (Unix seconds), `None` before its first publish.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub projects: usize,
    pub last_seen: Option<u64>,
}

/// What a device directory says about its name. `newest` is the newest
/// `name-*.json` stamp and whether it is still an iCloud stub, so a writer
/// can tell "not downloaded yet" from "unreadable for good". `readable` is
/// the newest name that parses, `device.json` counting as stamp 0.
struct NameScan {
    newest: Option<(u64, bool)>,
    readable: Option<(u64, String)>,
}

/// One published bundle file.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Bundle {
    pub device: String,
    pub seq: u64,
    pub path: PathBuf,
}

/// Which iCloud bundle stubs [`Cloud::list_bundles_requesting`] asks to
/// download.
pub enum StubRequest<'a> {
    /// Every stub.
    All,
    /// Only a stub whose seq is past `consumed[device]` (0 when absent),
    /// never one of `skip`'s: what a fetch takes once it materialises.
    Unconsumed {
        skip: Option<&'a str>,
        consumed: &'a BTreeMap<String, u64>,
    },
}

impl StubRequest<'_> {
    /// Whether the stub of `device`'s file `inner` is asked for.
    fn wants(&self, device: &str, inner: &str) -> bool {
        match self {
            StubRequest::All => true,
            StubRequest::Unconsumed { skip, consumed } => {
                *skip != Some(device)
                    && bundle_seq(inner)
                        .is_some_and(|seq| seq > consumed.get(device).copied().unwrap_or(0))
            }
        }
    }
}

/// One bundle name seen by [`Cloud::bundle_listing`]: a plain bundle file or
/// an iCloud stub of one.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ListedBundle {
    pub device: String,
    pub seq: u64,
    pub is_stub: bool,
}

/// What a slug directory holds, read from directory entries alone. `entries`
/// is sorted by `(device, seq, is_stub)` so two listings compare with `==`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Listing {
    pub manifest: bool,
    pub entries: Vec<ListedBundle>,
}

/// Whether this device's own files in the provider folder have left the Mac.
///
/// Only iCloud Drive answers the question; any other provider, or no files
/// yet, is `Unknown` rather than a claim either way. `Uploading` carries how
/// many files the provider still has to send.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", content = "detail")]
pub enum UploadState {
    Uploaded,
    Uploading(usize),
    Unknown,
}

#[derive(Serialize, Deserialize)]
struct DeviceFile {
    name: String,
}

/// What an epoch's `_keys` holds for one recipient, see
/// [`Cloud::newest_key_wrap`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum KeyLookup {
    /// No candidate wrap and no stub that could be one.
    None,
    /// The newest file is still an iCloud stub; it was asked to download.
    Stub,
    /// The newest candidate wrap and the name it was read from.
    Found {
        seq: u64,
        device: String,
        wrap: KeyWrap,
    },
}

/// The newest settings snapshot of one device, see [`Cloud::newest_settings`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SettingsRead {
    pub newest_is_stub: bool,
    pub readable: Option<Vec<u8>>,
}

/// The provider folder, rooted at `<provider_dir>/dotlore`, or at one epoch
/// directory `<provider_dir>/dotlore/e-<id>` inside it.
pub struct Cloud {
    pub base: PathBuf,
    gate: CloudGate,
}

/// The switch every cloud write checks first. Clones share one state, so the
/// engine can close the gate of every `Cloud` it handed out at once. Open by
/// default.
#[derive(Clone, Default, Debug)]
pub struct CloudGate {
    closed: Arc<AtomicBool>,
}

impl CloudGate {
    pub fn is_open(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    pub fn set_open(&self, open: bool) {
        self.closed.store(!open, Ordering::SeqCst);
    }

    fn check(&self) -> Result<()> {
        if self.is_open() {
            Ok(())
        } else {
            Err(anyhow::Error::new(CloudRefused))
        }
    }
}

/// A cloud write refused by a closed [`CloudGate`]. Callers tell it from a
/// real failure with `err.downcast_ref::<CloudRefused>()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CloudRefused;

impl fmt::Display for CloudRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cloud writes are paused")
    }
}

impl std::error::Error for CloudRefused {}

/// The `epoch.json` format a plain wipe writes: no recipient.
pub const EPOCH_FORMAT: u32 = 1;

/// The `epoch.json` format of an encrypted epoch: it names a recipient.
pub const EPOCH_FORMAT_ENCRYPTED: u32 = 2;

/// `epoch.json` is a few hundred bytes; anything past this is not one.
pub const MAX_EPOCH_BYTES: u64 = 64 * 1024;

/// `e-<id>/epoch.json`: written once, before anything else in the epoch
/// directory. Untrusted: [`CloudTop::read_epoch`] validates it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Epoch {
    pub id: String,
    pub format: u32,
    pub created_at: u64,
    pub created_by: String,
    pub recipient: Option<String>,
    pub slugs: Vec<String>,
}

/// What an epoch directory says about its `epoch.json`. A file that does not
/// parse or validate reads as `Absent`: it is not a usable epoch.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum EpochRead {
    Absent,
    Stub,
    Present(Epoch),
}

/// The top `<provider_dir>/dotlore`, which holds the epoch directories (and
/// the legacy layout). Not gated: only the engine's wipe and recovery write
/// here.
pub struct CloudTop {
    pub base: PathBuf,
}

/// An epoch id: exactly 16 lowercase ASCII letters or digits.
fn valid_epoch_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// The id of an epoch directory name `e-<id>`.
pub fn epoch_dir_id(name: &str) -> Option<&str> {
    name.strip_prefix("e-").filter(|id| valid_epoch_id(id))
}

impl CloudTop {
    /// `<base>/e-<id>`, for a valid id only.
    pub fn epoch_dir(&self, id: &str) -> Result<PathBuf> {
        if !valid_epoch_id(id) {
            bail!("invalid epoch id {id:?}");
        }
        Ok(self.base.join(format!("e-{id}")))
    }

    /// Sorted names of the `e-<id>` directories. One holding a
    /// `manifest.json` (plain or an iCloud stub) is a legacy project of that
    /// name, never an epoch. Symlinks are not followed.
    pub fn epoch_dirs(&self) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(&self.base)
            .map(|es| {
                es.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| epoch_dir_id(n).is_some())
                    .filter(|n| {
                        let dir = self.base.join(n);
                        !dir.join("manifest.json").exists()
                            && !dir.join(".manifest.json.icloud").exists()
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    /// The `epoch.json` of `e-<id>`. A plain file wins over a stub beside it;
    /// a stub alone is asked to download.
    pub fn read_epoch(&self, id: &str) -> EpochRead {
        let Ok(dir) = self.epoch_dir(id) else {
            return EpochRead::Absent;
        };
        let path = dir.join("epoch.json");
        if path.exists() {
            return match read_epoch_file(&path).filter(|e| valid_epoch(e, id)) {
                Some(e) => EpochRead::Present(e),
                None => EpochRead::Absent,
            };
        }
        if dir.join(".epoch.json.icloud").exists() {
            download_stub(&path);
            return EpochRead::Stub;
        }
        EpochRead::Absent
    }

    /// Writes `e-<id>/epoch.json` once; an existing file is kept as it is.
    pub fn write_epoch_once(&self, e: &Epoch) -> Result<()> {
        let path = self.epoch_dir(&e.id)?.join("epoch.json");
        write_once(&path, &serde_json::to_vec(e)?)
    }
}

/// At most one byte past the cap is read, so a huge planted file is never
/// read in full.
fn read_epoch_file(path: &Path) -> Option<Epoch> {
    let mut bytes = Vec::new();
    open_cloud_file(path)
        .ok()?
        .take(MAX_EPOCH_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_EPOCH_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// The directory name is the only trustworthy id; every slug must be one a
/// staging repo accepts. A plain epoch names no recipient and an encrypted
/// one a well-formed recipient. A newer `format` is not rejected here: the
/// engine decides what an unknown format means.
fn valid_epoch(e: &Epoch, dir_id: &str) -> bool {
    let recipient_ok = match e.format {
        EPOCH_FORMAT => e.recipient.is_none(),
        EPOCH_FORMAT_ENCRYPTED => e
            .recipient
            .as_deref()
            .is_some_and(|r| Recipient::parse(r).is_ok()),
        _ => true,
    };
    e.id == dir_id
        && recipient_ok
        && valid_device(&e.created_by)
        && e.slugs.iter().all(|s| crate::repo::valid_slug(s))
}

/// The seq of a bundle name: exactly six ASCII digits plus `.bundle`.
fn bundle_seq(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".bundle")?;
    if stem.len() != 6 || !stem.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    stem.parse().ok()
}

/// Device ids come out of cloud directory names and go into ref names.
pub(crate) fn valid_device(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn checked(base: &Path, name: &str) -> Result<PathBuf> {
    if !plain_name(name) {
        bail!("unsafe cloud path component {name:?}");
    }
    Ok(base.join(name))
}

impl Cloud {
    pub fn new(base: PathBuf, gate: CloudGate) -> Self {
        Cloud { base, gate }
    }

    /// A `Cloud` with a gate of its own that is open.
    pub fn new_open(base: PathBuf) -> Self {
        Cloud::new(base, CloudGate::default())
    }

    pub fn gate(&self) -> &CloudGate {
        &self.gate
    }

    pub fn slug_dir(&self, slug: &str) -> Result<PathBuf> {
        checked(&self.base, slug)
    }

    /// Subdirectories of `base` that hold a `manifest.json`, sorted by slug.
    ///
    /// Each row carries the directory name, the manifest's `display_name`
    /// after `clean_name`, and `is_agent`. An unreadable manifest falls back
    /// to the slug as the display name and `is_agent: false`. Listing reads
    /// once with no retry: a cold Google Drive mount must not pay ~0.4 s
    /// per slug.
    ///
    /// A directory name was written by another device, and every caller
    /// displays it. A name with a control character is dropped rather than
    /// stripped — stripping would show a slug that exists nowhere, and such a
    /// slug can never be linked anyway (`Repo::open` accepts `[a-z0-9-]` only).
    /// This sits with the other things `list_slugs` already skips silently:
    /// no manifest, non-UTF-8.
    pub fn list_slugs(&self) -> Vec<SlugInfo> {
        let mut out = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.base) {
            for e in entries.flatten() {
                if e.path().join("manifest.json").is_file() {
                    if let Some(name) = listed_name(&e.file_name()) {
                        out.push(self.slug_info(name));
                    }
                }
            }
        }
        out.sort_by(|a, b| a.slug.cmp(&b.slug));
        out
    }

    fn slug_info(&self, slug: &str) -> SlugInfo {
        match self.read_manifest_once(slug) {
            Some(m) => SlugInfo {
                slug: slug.to_string(),
                display_name: clean_name(&m.display_name),
                is_agent: m.is_agent,
            },
            None => SlugInfo {
                slug: slug.to_string(),
                display_name: clean_name(slug),
                is_agent: false,
            },
        }
    }

    /// A manifest whose `slug` disagrees with the directory it was read from
    /// is rejected: the directory name is the only trustworthy one.
    pub fn read_manifest(&self, slug: &str) -> Option<Manifest> {
        let path = self.slug_dir(slug).ok()?.join("manifest.json");
        read_json_retry::<Manifest>(&path).filter(|m| m.slug == slug)
    }

    /// Single attempt. Listing uses this so a cold mount does not sleep
    /// 2×200 ms per slug; `read_manifest` keeps the retry for fetch paths.
    fn read_manifest_once(&self, slug: &str) -> Option<Manifest> {
        let path = self.slug_dir(slug).ok()?.join("manifest.json");
        read_json_once::<Manifest>(&path).filter(|m| m.slug == slug)
    }

    /// No-op when the manifest already exists.
    pub fn write_manifest_once(&self, m: &Manifest) -> Result<()> {
        self.gate.check()?;
        let path = self.slug_dir(&m.slug)?.join("manifest.json");
        write_once(&path, &serde_json::to_vec(m)?)
    }

    /// Every visible bundle, sorted by `(device, seq)`.
    ///
    /// Only regular files named exactly six ASCII digits plus `.bundle`
    /// count. iCloud dataless stubs (`.<name>.icloud`) are skipped and not
    /// downloaded; [`Cloud::list_bundles_requesting`] asks for them.
    pub fn list_bundles(&self, slug: &str) -> Vec<Bundle> {
        self.scan_bundles(slug, None).0
    }

    /// [`Cloud::list_bundles`], plus a best-effort download of the stubs
    /// `request` names. They stay skipped for this pass.
    pub fn list_bundles_requesting(&self, slug: &str, request: StubRequest) -> Vec<Bundle> {
        let (bundles, stubs) = self.scan_bundles(slug, Some(&request));
        for stub in stubs {
            download_stub(&stub);
        }
        bundles
    }

    /// The bundles, and the materialised paths of the stubs `request` names.
    fn scan_bundles(
        &self,
        slug: &str,
        request: Option<&StubRequest>,
    ) -> (Vec<Bundle>, Vec<PathBuf>) {
        let mut out = Vec::new();
        let mut stubs = Vec::new();
        let devices = match self.slug_dir(slug) {
            Ok(d) => d.join("devices"),
            Err(_) => return (out, stubs),
        };
        let dev_dirs = match fs::read_dir(&devices) {
            Ok(d) => d,
            Err(_) => return (out, stubs),
        };
        for dev in dev_dirs.flatten() {
            let dev_dir = dev.path();
            if !dev_dir.is_dir() {
                continue;
            }
            let device = match dev.file_name().to_str() {
                Some(d) => d.to_string(),
                None => continue,
            };
            let files = match fs::read_dir(&dev_dir) {
                Ok(f) => f,
                Err(_) => continue,
            };
            for f in files.flatten() {
                let name = match f.file_name().into_string() {
                    Ok(n) => n,
                    Err(_) => continue,
                };
                if let Some(inner) = stub_inner(&name) {
                    // `"...icloud"` yields `"."` and `"....icloud"` yields
                    // `".."`; every constructed cloud path goes through the
                    // same guard.
                    if plain_name(inner) && request.is_some_and(|r| r.wants(&device, inner)) {
                        stubs.push(dev_dir.join(inner));
                    }
                    continue;
                }
                // Regular files only, by the entry's own type (no follow): a
                // FIFO would hang `git`, a symlink would point it at any
                // local path.
                if !f.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                if let Some(seq) = bundle_seq(&name) {
                    out.push(Bundle {
                        device: device.clone(),
                        seq,
                        path: f.path(),
                    });
                }
            }
        }
        out.sort_by(|a, b| a.device.cmp(&b.device).then(a.seq.cmp(&b.seq)));
        stubs.sort();
        (out, stubs)
    }

    /// Every bundle name under `slug`, iCloud stubs included, plus whether
    /// the manifest is there. Directory entries only: no stat, no file read
    /// and no download, so an idle poll can compare it for free. A stubbed
    /// `manifest.json` counts as present, as a stubbed bundle does in
    /// `has_bundles`: evicted is still in the cloud. Device directories whose
    /// name is not a valid device id are skipped, as `fetch_bundles` does.
    pub fn bundle_listing(&self, slug: &str) -> Listing {
        let mut listing = Listing {
            manifest: false,
            entries: Vec::new(),
        };
        let Ok(slug_dir) = self.slug_dir(slug) else {
            return listing;
        };
        if let Ok(entries) = fs::read_dir(&slug_dir) {
            listing.manifest = entries.flatten().any(|e| {
                let name = e.file_name();
                let name = name.to_str().unwrap_or_default();
                stub_inner(name).unwrap_or(name) == "manifest.json"
            });
        }
        let Ok(dev_dirs) = fs::read_dir(slug_dir.join("devices")) else {
            return listing;
        };
        for dev in dev_dirs.flatten() {
            let Some(device) = dev.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !valid_device(&device) {
                continue;
            }
            // A plain file fails here, so no stat is needed to skip it.
            let Ok(files) = fs::read_dir(dev.path()) else {
                continue;
            };
            for f in files.flatten() {
                let Ok(name) = f.file_name().into_string() else {
                    continue;
                };
                let (bare, is_stub) = match stub_inner(&name) {
                    Some(inner) => (inner, true),
                    None => (name.as_str(), false),
                };
                if let Some(seq) = bundle_seq(bare) {
                    listing.entries.push(ListedBundle {
                        device: device.clone(),
                        seq,
                        is_stub,
                    });
                }
            }
        }
        listing
            .entries
            .sort_by(|a, b| (&a.device, a.seq, a.is_stub).cmp(&(&b.device, b.seq, b.is_stub)));
        listing
    }

    /// Highest visible seq for `device`, 0 when none. A floor only: the
    /// device's own counter lives in local state.
    pub fn max_seq(&self, slug: &str, device: &str) -> u64 {
        self.list_bundles(slug)
            .iter()
            .filter(|b| b.device == device)
            .map(|b| b.seq)
            .max()
            .unwrap_or(0)
    }

    /// Whether `device` has any bundle for `slug`, iCloud stubs included: an
    /// evicted bundle is still in the cloud, a wiped one is not. Only a
    /// missing directory or an empty listing is "none"; any other read error
    /// is returned, since the caller republishes everything on `false`.
    pub fn has_bundles(&self, slug: &str, device: &str) -> Result<bool> {
        let dir = checked(&self.slug_dir(slug)?.join("devices"), device)?;
        let files = match fs::read_dir(&dir) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e).with_context(|| format!("listing {}", dir.display())),
        };
        Ok(files.flatten().any(|f| {
            let Ok(name) = f.file_name().into_string() else {
                return false;
            };
            let name = name
                .strip_prefix('.')
                .and_then(|n| n.strip_suffix(".icloud"))
                .unwrap_or(&name);
            name.strip_suffix(".bundle")
                .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit()))
        }))
    }

    /// Install `src` as `<seq:06>.bundle` without ever replacing an existing
    /// final bundle. A byte-identical final name is an idempotent retry.
    pub fn publish_bundle(&self, slug: &str, device: &str, seq: u64, src: &Path) -> Result<()> {
        self.gate.check()?;
        // Past six digits the name no longer matches what `list_bundles`
        // accepts: the bundle would be published but invisible everywhere.
        if seq >= 1_000_000 {
            bail!("bundle seq {seq} exceeds the six-digit name format");
        }
        let dir = checked(&self.slug_dir(slug)?.join("devices"), device)?;
        fs::create_dir_all(&dir)?;
        let name = format!("{seq:06}.bundle");
        let fin = dir.join(&name);
        let tmp = dir.join(tmp_name(&name));

        let res = (|| -> Result<()> {
            let mut r = File::open(src)?;
            // The bundle carries every tracked file, API keys included, into a
            // folder the provider shares; never leave it at the umask default.
            // `create_new` matches `mirror::write_atomic`: O_EXCL refuses to
            // follow a symlink pre-planted at the temp path. `tmp_name` carries
            // pid+nanos, so an AlreadyExists here is never our own leftover and
            // is left to propagate rather than retried. Elsewhere there are
            // no mode bits: the default per-user ACLs apply.
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let mut w = opts.open(&tmp)?;
            io::copy(&mut r, &mut w)?;
            w.sync_all()?;
            drop(w);
            // hard_link never replaces an existing destination. Where the
            // file system has no hard links (a Windows VM share), the
            // no-replace rename installs it instead; it refuses an existing
            // destination too, and never falls back to an overwriting rename.
            let installed = match fs::hard_link(&tmp, &fin) {
                Err(e) if !fin.exists() && link_unsupported(&e) => {
                    match rename_no_replace(&tmp, &fin) {
                        Err(r) if r.kind() != io::ErrorKind::AlreadyExists => {
                            return Err(anyhow::Error::new(e).context(format!(
                                "installing {}: hard_link unsupported, no-replace rename failed: {r}",
                                fin.display()
                            )));
                        }
                        r => r,
                    }
                }
                r => r,
            };
            match installed {
                Ok(()) => Ok(()),
                Err(_) if fin.exists() => {
                    if fs::read(&tmp)? == fs::read(&fin)? {
                        Ok(())
                    } else {
                        bail!(
                            "bundle {} already exists with different bytes",
                            fin.display()
                        )
                    }
                }
                Err(e) => Err(e.into()),
            }
        })();

        let _ = fs::remove_file(&tmp);
        res
    }

    fn settings_device_dir(&self, device_id: &str) -> Result<PathBuf> {
        checked(&self.base.join(SETTINGS_DIR), device_id)
    }

    /// Highest settings seq for `device_id`, iCloud stubs included; 0 when
    /// none.
    pub fn settings_max_seq(&self, device_id: &str) -> u64 {
        self.settings_device_dir(device_id)
            .map(|dir| settings_seqs(&dir))
            .unwrap_or_default()
            .iter()
            .map(|&(seq, _)| seq)
            .max()
            .unwrap_or(0)
    }

    /// Writes `bytes` as `_settings/<device_id>/<seq:06>.json` once; an
    /// existing file of that name is kept as it is.
    pub fn publish_settings(&self, device_id: &str, seq: u64, bytes: &[u8]) -> Result<()> {
        self.gate.check()?;
        // Past six digits the name no longer matches what `settings_seqs`
        // accepts: the snapshot would be published but invisible everywhere.
        if seq >= 1_000_000 {
            bail!("settings seq {seq} exceeds the six-digit name format");
        }
        let dir = self.settings_device_dir(device_id)?;
        write_once(&dir.join(format!("{seq:06}.json")), bytes)
    }

    /// The newest snapshot of `device_id` that `settings::parse` accepts,
    /// falling back past unparseable or oversized files. `newest_is_stub`
    /// says the highest seq is only an iCloud stub; it is asked to download.
    pub fn newest_settings(&self, device_id: &str) -> SettingsRead {
        let mut read = SettingsRead {
            newest_is_stub: false,
            readable: None,
        };
        let Ok(dir) = self.settings_device_dir(device_id) else {
            return read;
        };
        let mut seqs = settings_seqs(&dir);
        // Descending seq, a plain file before a stub of the same seq.
        seqs.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        if let Some(&(seq, true)) = seqs.first() {
            read.newest_is_stub = true;
            download_stub(&dir.join(format!("{seq:06}.json")));
        }
        read.readable = seqs
            .iter()
            .filter(|&&(_, stub)| !stub)
            .find_map(|&(seq, _)| read_snapshot(&dir.join(format!("{seq:06}.json"))));
        read
    }

    /// Sorted device ids with a directory under `_settings`: exactly 32
    /// lowercase hex chars, as `Config` mints them.
    pub fn settings_devices(&self) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(self.base.join(SETTINGS_DIR))
            .map(|es| {
                es.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|id| {
                        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort();
        out
    }

    /// Writes `wrap` as `_keys/<seq:06>-<device_id>.json` once; an existing
    /// file of that name, or its iCloud stub (asked to download), is kept as
    /// it is, so a caller never reuses a `(seq, device)` pair for other bytes.
    pub fn write_key_wrap(&self, device_id: &str, seq: u64, wrap: &KeyWrap) -> Result<()> {
        self.gate.check()?;
        // Past six digits the name no longer matches what `key_wrap_names`
        // accepts: the wrap would be published but invisible everywhere.
        if seq >= 1_000_000 {
            bail!("key wrap seq {seq} exceeds the six-digit name format");
        }
        if !valid_device(device_id) {
            bail!("invalid device id {device_id:?}");
        }
        let name = format!("{seq:06}-{device_id}.json");
        let dir = self.base.join(KEYS_DIR);
        let path = checked(&dir, &name)?;
        if !path.exists() && dir.join(format!(".{name}.icloud")).exists() {
            download_stub(&path);
            return Ok(());
        }
        write_once(&path, &serde_json::to_vec(wrap)?)
    }

    /// The newest wrap in `_keys` for `recipient` in epoch `epoch_id`:
    /// highest seq, then smallest device id. Only a wrap naming that epoch
    /// and the recipient's fingerprint is a candidate; an unreadable,
    /// oversized or unparseable file is skipped. A stub that outranks every
    /// candidate wins as [`KeyLookup::Stub`] (it may be a newer password's
    /// wrap, so an older one is not offered meanwhile) and is asked to
    /// download.
    pub fn newest_key_wrap(&self, epoch_id: &str, recipient: &Recipient) -> KeyLookup {
        let dir = self.base.join(KEYS_DIR);
        let fp: String = crate::crypt::fingerprint(recipient)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut names = key_wrap_names(&dir);
        // Descending seq, ascending device, a plain file before its stub.
        names.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        for (seq, device, stub) in names {
            let path = dir.join(format!("{seq:06}-{device}.json"));
            if stub {
                if path.exists() {
                    continue;
                }
                download_stub(&path);
                return KeyLookup::Stub;
            }
            if let Some(wrap) =
                read_key_wrap(&path).filter(|w| w.epoch_id == epoch_id && w.fingerprint == fp)
            {
                return KeyLookup::Found { seq, device, wrap };
            }
        }
        KeyLookup::None
    }

    /// Highest seq in `_keys`, iCloud stubs and non-candidate files
    /// included; 0 when none. A new wrap takes the next one, so it never
    /// reuses a `(seq, device)` name.
    pub fn key_wrap_max_seq(&self) -> u64 {
        key_wrap_names(&self.base.join(KEYS_DIR))
            .iter()
            .map(|&(seq, _, _)| seq)
            .max()
            .unwrap_or(0)
    }

    /// `_clients/<device_id>-f2.json`: says `device_id` runs a build that
    /// joins encrypted epochs. Written once; an existing file or its iCloud
    /// stub is kept as it is.
    pub fn write_client_marker(&self, device_id: &str) -> Result<()> {
        self.gate.check()?;
        if !valid_device(device_id) {
            bail!("invalid device id {device_id:?}");
        }
        if self.has_client_marker(device_id) {
            return Ok(());
        }
        let path = checked(&self.base.join(CLIENTS_DIR), &client_marker_name(device_id))?;
        write_once(&path, b"{\"format\":2}")
    }

    /// Whether `device_id` left its support marker here (a plain file or its
    /// iCloud stub). Never downloads.
    pub fn has_client_marker(&self, device_id: &str) -> bool {
        if !valid_device(device_id) {
            return false;
        }
        let dir = self.base.join(CLIENTS_DIR);
        let name = client_marker_name(device_id);
        dir.join(&name).exists() || dir.join(format!(".{name}.icloud")).exists()
    }

    /// Records `name` for `device_id` under `slug`. The first name goes to
    /// `device.json`; a rename adds `name-<unix ms>.json` beside it, since no
    /// cloud file is ever rewritten. A no-op when the newest name already
    /// matches, or while that newest file is not readable yet.
    pub fn write_device_name(&self, slug: &str, device_id: &str, name: &str) -> Result<()> {
        self.gate.check()?;
        let dir = checked(&self.slug_dir(slug)?.join("devices"), device_id)?;
        let body = serde_json::to_vec(&DeviceFile {
            name: name.to_string(),
        })?;
        let first = dir.join("device.json");
        if !first.exists() {
            if !dir.join(".device.json.icloud").exists() {
                return write_once(&first, &body);
            }
            download_stub(&first);
            return Ok(());
        }
        let scan = scan_names(&dir);
        // A stub is on its way down; write after it lands, not before.
        // A plain file that does not parse never will, so it is skipped.
        if scan.newest.is_some_and(|(_, stub)| stub) {
            return Ok(());
        }
        let newest = scan.newest.map_or(0, |(s, _)| s);
        if let Some((stamp, current)) = &scan.readable {
            if *stamp == newest && *current == clean_name(name) {
                return Ok(());
            }
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let next = now.max(newest.saturating_add(1));
        write_once(&dir.join(format!("name-{next}.json")), &body)
    }

    pub fn device_name(&self, slug: &str, device_id: &str) -> Option<String> {
        let dir = checked(&self.slug_dir(slug).ok()?.join("devices"), device_id).ok()?;
        match scan_names(&dir).readable {
            Some((_, name)) => Some(name),
            None => {
                read_json_retry::<DeviceFile>(&dir.join("device.json")).map(|d| clean_name(&d.name))
            }
        }
    }

    /// Every device with a directory under any listed slug, sorted by id.
    /// The name is the newest one across all slugs, the first 8 id chars
    /// when none is readable. Reads directories only, never downloads a
    /// bundle stub.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        let mut by_id: HashMap<String, (DeviceInfo, Option<u64>)> = HashMap::new();
        for info in self.list_slugs() {
            let Ok(slug_dir) = self.slug_dir(&info.slug) else {
                continue;
            };
            let Ok(entries) = fs::read_dir(slug_dir.join("devices")) else {
                continue;
            };
            for e in entries.flatten() {
                if !e.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Ok(id) = e.file_name().into_string() else {
                    continue;
                };
                // `Config` only ever mints 32 hex chars. Anything else is not
                // a device, and its name would reach the UI unfiltered.
                if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    continue;
                }
                let dir = e.path();
                let named = scan_names(&dir).readable;
                let seen = newest_bundle_secs(&dir);
                let (row, stamp) = by_id.entry(id.clone()).or_insert_with(|| {
                    (
                        DeviceInfo {
                            name: id.get(..8).unwrap_or(&id).to_string(),
                            id,
                            projects: 0,
                            last_seen: None,
                        },
                        None,
                    )
                });
                row.projects += 1;
                row.last_seen = row.last_seen.max(seen);
                if let Some((s, name)) = named {
                    if stamp.is_none_or(|old| s > old) {
                        *stamp = Some(s);
                        row.name = name;
                    }
                }
            }
        }
        let mut out: Vec<DeviceInfo> = by_id.into_values().map(|(d, _)| d).collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// Device id → newest readable name, for every device dir.
    pub fn device_names(&self, slug: &str) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let devices = match self.slug_dir(slug) {
            Ok(d) => d.join("devices"),
            Err(_) => return out,
        };
        if let Ok(entries) = fs::read_dir(&devices) {
            for e in entries.flatten() {
                let id = match e.file_name().into_string() {
                    Ok(i) => i,
                    Err(_) => continue,
                };
                if let Some((_, name)) = scan_names(&e.path()).readable {
                    out.insert(id, name);
                }
            }
        }
        out
    }

    /// Upload state of `device`'s files for `slugs`: each `manifest.json` and
    /// every file directly in `devices/<device>/`.
    ///
    /// Reads the directories itself rather than going through `list_bundles`,
    /// which skips stubs, and never asks for a download — a status poll must
    /// not pull files back down. A `.<name>.icloud` stub is an evicted file,
    /// and iCloud only evicts what it has uploaded, so it counts as uploaded
    /// without asking `probe`. `*.part` temp files are mid-publish and never
    /// reach the provider under that name. Missing directories are skipped.
    pub fn upload_state(
        &self,
        slugs: &[String],
        device: &str,
        probe: impl Fn(&Path) -> Option<bool>,
    ) -> UploadState {
        let mut answers = Vec::new();
        for slug in slugs {
            let Ok(slug_dir) = self.slug_dir(slug) else {
                continue;
            };
            let manifest = slug_dir.join("manifest.json");
            if manifest.is_file() {
                answers.push(probe(&manifest));
            } else if slug_dir.join(".manifest.json.icloud").is_file() {
                answers.push(Some(true));
            }
            let Ok(dev_dir) = checked(&slug_dir.join("devices"), device) else {
                continue;
            };
            let Ok(files) = fs::read_dir(&dev_dir) else {
                continue;
            };
            for f in files.flatten() {
                if !f.file_type().is_ok_and(|t| t.is_file()) {
                    continue;
                }
                let Ok(name) = f.file_name().into_string() else {
                    continue;
                };
                if name.ends_with(".part") {
                    continue;
                }
                if name.starts_with('.') && name.ends_with(".icloud") {
                    answers.push(Some(true));
                } else {
                    answers.push(probe(&f.path()));
                }
            }
        }
        let pending = answers.iter().filter(|a| **a == Some(false)).count();
        if pending > 0 {
            UploadState::Uploading(pending)
        } else if answers.iter().any(Option::is_some) {
            UploadState::Uploaded
        } else {
            UploadState::Unknown
        }
    }
}

/// A slug directory name [`Cloud::list_slugs`] lists: another device's
/// bytes, shown as-is, so a name that is not UTF-8 or holds a control
/// character is never listed.
fn listed_name(name: &std::ffi::OsStr) -> Option<&str> {
    name.to_str().filter(|n| !n.chars().any(char::is_control))
}

/// A device name or a manifest `display_name` comes from another device, so
/// it is as untrusted as any other cloud byte, and every renderer prints it
/// as one field of one line. Filtering here rather than in each renderer is
/// why a control character cannot forge or hide a `conflicts` row.
pub fn clean_name(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() && !is_bidi_control(*c))
        .take(64)
        .collect()
}

/// Collapse `s` to one line of at most `max` characters, `…` appended when
/// cut: C0/C1 controls and the bidi controls are dropped, and every run of
/// whitespace (a line break, U+2028/U+2029 included) becomes one space. A
/// legibility guard for text quoted from another device, not a spoofing
/// filter: other format characters, homoglyphs and right-to-left script
/// survive.
pub fn bounded_line(s: &str, max: usize) -> String {
    let printable: String = s
        .chars()
        .filter(|c| (!c.is_control() || c.is_whitespace()) && !is_bidi_control(*c))
        .collect();
    let flat = printable.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max).collect();
    format!("{head}…")
}

/// [`bounded_line`] without the collapse: each whitespace character becomes
/// one space, never trimmed or merged with its neighbours, for text that
/// quotes a file name whose spaces are part of it (a trailing space can be
/// the very reason a name cannot exist on Windows).
pub fn one_line(s: &str, max: usize) -> String {
    let flat: String = s
        .chars()
        .filter(|c| (!c.is_control() || c.is_whitespace()) && !is_bidi_control(*c))
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max).collect();
    format!("{head}…")
}

/// The bidi controls, which `char::is_control` misses: that one is category
/// Cc, and these are Cf. A U+202E anywhere in a name or a path reverses the
/// rendered remainder of the line it is printed on, which is enough to make
/// one row read as another — the same forgery the Cc filter exists to stop.
///
/// Deliberately only the bidi ones. U+200C/U+200D (ZWNJ, ZWJ) are Cf too and
/// are left alone: they are ordinary text in Persian and the glue inside an
/// emoji sequence, and dropping them would mangle a legitimate device name.
pub fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Ask iCloud to materialise a dataless file. Best effort, errors ignored.
/// macOS only (`brctl`); elsewhere a no-op.
pub fn download_stub(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("brctl")
        .arg("download")
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(not(target_os = "macos"))]
    let _ = path;
}

/// The stamp in `name-<digits>.json`, also inside an iCloud stub name.
fn name_stamp(file: &str) -> Option<(u64, bool)> {
    let (inner, stub) = match file
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(".icloud"))
    {
        Some(inner) => (inner, true),
        None => (file, false),
    };
    let digits = inner.strip_prefix("name-")?.strip_suffix(".json")?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits.parse().ok()?, stub))
}

/// Every `NNNNNN.json` seq in a settings dir, with whether it is an iCloud
/// stub (`.NNNNNN.json.icloud`).
fn settings_seqs(dir: &Path) -> Vec<(u64, bool)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let (inner, stub) = match file
                .strip_prefix('.')
                .and_then(|n| n.strip_suffix(".icloud"))
            {
                Some(inner) => (inner, true),
                None => (file.as_str(), false),
            };
            let digits = inner.strip_suffix(".json")?;
            if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some((digits.parse().ok()?, stub))
        })
        .collect()
}

fn client_marker_name(device_id: &str) -> String {
    format!("{device_id}-f2.json")
}

/// Every `<seq:06>-<device>.json` in a `_keys` dir, with whether it is an
/// iCloud stub (`.<name>.icloud`).
fn key_wrap_names(dir: &Path) -> Vec<(u64, String, bool)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().into_string().ok()?;
            let (inner, stub) = match file
                .strip_prefix('.')
                .and_then(|n| n.strip_suffix(".icloud"))
            {
                Some(inner) => (inner, true),
                None => (file.as_str(), false),
            };
            let (digits, device) = inner.strip_suffix(".json")?.split_once('-')?;
            if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            if !valid_device(device) {
                return None;
            }
            Some((digits.parse().ok()?, device.to_string(), stub))
        })
        .collect()
}

/// A wrap file that parses, read up to one byte past
/// [`MAX_KEY_WRAP_BYTES`], so a huge planted file is never read in full.
fn read_key_wrap(path: &Path) -> Option<KeyWrap> {
    let mut bytes = Vec::new();
    open_cloud_file(path)
        .ok()?
        .take(MAX_KEY_WRAP_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_KEY_WRAP_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// The bytes of a snapshot file `settings::parse` accepts. Reads at most one
/// byte past the cap, so a huge planted file is never read in full.
fn read_snapshot(path: &Path) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    open_cloud_file(path)
        .ok()?
        .take(crate::settings::MAX_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    crate::settings::parse(&bytes).map(|_| bytes)
}

/// Newest name file in a device dir, falling back to `device.json` (stamp 0).
/// A newest file that is still a stub is asked to download.
fn scan_names(dir: &Path) -> NameScan {
    let mut stamps: Vec<(u64, bool)> = fs::read_dir(dir)
        .map(|es| {
            es.flatten()
                .filter_map(|e| name_stamp(e.file_name().to_str()?))
                .collect()
        })
        .unwrap_or_default();
    stamps.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    if let Some(&(s, true)) = stamps.first() {
        download_stub(&dir.join(format!("name-{s}.json")));
    }
    let newest = stamps.first().copied();
    let readable = stamps
        .iter()
        .filter(|&&(_, stub)| !stub)
        .find_map(|&(s, _)| {
            read_json_once::<DeviceFile>(&dir.join(format!("name-{s}.json")))
                .map(|d| (s, clean_name(&d.name)))
        })
        .or_else(|| {
            read_json_once::<DeviceFile>(&dir.join("device.json")).map(|d| (0, clean_name(&d.name)))
        });
    NameScan { newest, readable }
}

/// Newest mtime, in Unix seconds, of a bundle (or its iCloud stub) in `dir`.
fn newest_bundle_secs(dir: &Path) -> Option<u64> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| {
            let Ok(name) = e.file_name().into_string() else {
                return false;
            };
            let name = name
                .strip_prefix('.')
                .and_then(|n| n.strip_suffix(".icloud"))
                .unwrap_or(&name);
            name.strip_suffix(".bundle")
                .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_digit()))
        })
        .filter_map(|e| e.metadata().ok()?.modified().ok())
        .filter_map(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .max()
}

/// Unique, plain (non-dot) temporary name in the destination directory.
fn tmp_name(final_name: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{final_name}.{}.{}.part", std::process::id(), nanos)
}

/// `hard_link` failed because the file system has no hard links, not because
/// of the destination: Windows `ERROR_INVALID_FUNCTION` (1) and
/// `ERROR_NOT_SUPPORTED` (50, a WinFsp VM share); macOS `EPERM`, `ENOTSUP`
/// and `EOPNOTSUPP`; Linux `EPERM`, `ENOSYS` (a FUSE mount without `link`)
/// and `EOPNOTSUPP`.
fn link_unsupported(e: &io::Error) -> bool {
    #[cfg(windows)]
    const UNSUPPORTED: [i32; 2] = [1, 50];
    #[cfg(target_os = "macos")]
    const UNSUPPORTED: [i32; 3] = [1, 45, 102];
    #[cfg(target_os = "linux")]
    const UNSUPPORTED: [i32; 3] = [1, 38, 95];
    e.raw_os_error().is_some_and(|c| UNSUPPORTED.contains(&c))
}

/// Rename `from` to `to` only if `to` does not exist: an existing `to` is an
/// `AlreadyExists` error and is left untouched.
#[cfg(target_os = "macos")]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    const RENAME_EXCL: c_uint = 0x0000_0004;
    extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: c_uint) -> c_int;
    }
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated C strings that outlive the call.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Rename `from` to `to` only if `to` does not exist: `MoveFileExW` without
/// `MOVEFILE_REPLACE_EXISTING` fails with `ERROR_ALREADY_EXISTS`, which std
/// reports as `AlreadyExists`, and leaves `to` untouched.
#[cfg(windows)]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    let wide = |p: &Path| -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() };
    let (from, to) = (wide(from), wide(to));
    // SAFETY: both are NUL-terminated UTF-16 strings that outlive the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Rename `from` to `to` only if `to` does not exist: an existing `to` is an
/// `AlreadyExists` error and is left untouched. A file system that does not
/// know `RENAME_NOREPLACE` (NFS, many FUSE mounts) gets [`link_then_remove`].
#[cfg(target_os = "linux")]
fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_uint};
    use std::os::unix::ffi::OsStrExt;

    const AT_FDCWD: c_int = -100;
    const RENAME_NOREPLACE: c_uint = 1;
    const EINVAL: i32 = 22;
    const ENOSYS: i32 = 38;
    const EOPNOTSUPP: i32 = 95;
    extern "C" {
        fn renameat2(
            from_dir: c_int,
            from: *const c_char,
            to_dir: c_int,
            to: *const c_char,
            flags: c_uint,
        ) -> c_int;
    }
    let c_from = CString::new(from.as_os_str().as_bytes())?;
    let c_to = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both are NUL-terminated C strings that outlive the call.
    let rc = unsafe {
        renameat2(
            AT_FDCWD,
            c_from.as_ptr(),
            AT_FDCWD,
            c_to.as_ptr(),
            RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(EINVAL | ENOSYS | EOPNOTSUPP) => link_then_remove(from, to),
        _ => Err(e),
    }
}

/// [`rename_no_replace`] in two steps: a hard link never replaces an existing
/// `to`. Where links fail too, the error stands. A plain rename would
/// overwrite, so it is never tried.
#[cfg(target_os = "linux")]
fn link_then_remove(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    fs::remove_file(from)
}

fn write_once(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("no parent directory for {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("bad file name for {}", path.display()))?;
    fs::create_dir_all(dir)?;
    let tmp = dir.join(tmp_name(name));
    let res = (|| -> Result<()> {
        fs::write(&tmp, bytes)?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

/// Cap on a cloud `manifest.json`, `device.json` or `name-*.json`.
const MAX_JSON_BYTES: u64 = 64 * 1024;

#[cfg(unix)]
use crate::nofollow::{O_NOFOLLOW, O_NONBLOCK};

/// A cloud file opened for reading: never through a symlink, and never
/// blocking on a FIFO or device (open with `O_NONBLOCK`, which is cleared
/// once it is known to be a regular file). Anything else is an error.
/// Windows has no FIFO in a folder; a link at the name is refused there.
fn open_cloud_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    #[cfg(windows)]
    let f = crate::nofollow::open_file_nofollow(path)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    #[cfg(unix)]
    crate::nofollow::set_blocking(&f)?;
    Ok(f)
}

/// A JSON file that parses, opened by [`open_cloud_file`] and read up to
/// one byte past [`MAX_JSON_BYTES`], so a huge planted file is never read
/// in full.
fn read_json_once<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let mut bytes = Vec::new();
    open_cloud_file(path)
        .ok()?
        .take(MAX_JSON_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_JSON_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// Three attempts 200 ms apart: Google Drive streams files in, so a read can
/// fail or return a partial (unparseable) file for a moment.
fn read_json_retry<T: DeserializeOwned>(path: &Path) -> Option<T> {
    for i in 0..3 {
        if let Some(v) = read_json_once(path) {
            return Some(v);
        }
        if i < 2 {
            thread::sleep(Duration::from_millis(200));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tempfile::TempDir;

    fn cloud(td: &TempDir) -> Cloud {
        Cloud::new_open(td.path().join("dotlore"))
    }

    fn src_file(td: &TempDir, name: &str, body: &str) -> PathBuf {
        let p = td.path().join(name);
        fs::write(&p, body).unwrap();
        p
    }

    fn dir_names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn publish_two_bundles_in_order_without_leftovers() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");
        let b = src_file(&td, "b.bundle", "two");

        c.publish_bundle("proj-claude", "dev1", 1, &a).unwrap();
        c.publish_bundle("proj-claude", "dev1", 2, &b).unwrap();

        let bundles = c.list_bundles("proj-claude");
        assert_eq!(
            bundles.iter().map(|x| x.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(bundles.iter().all(|x| x.device == "dev1"));
        assert_eq!(fs::read(&bundles[1].path).unwrap(), b"two");

        let dev_dir = c
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join("dev1");
        assert_eq!(dir_names(&dev_dir), vec!["000001.bundle", "000002.bundle"]);
        assert_eq!(c.max_seq("proj-claude", "dev1"), 2);
    }

    #[test]
    fn republishing_identical_bytes_is_an_idempotent_retry() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");

        c.publish_bundle("s", "dev1", 1, &a).unwrap();
        c.publish_bundle("s", "dev1", 1, &a).unwrap();

        let dev_dir = c.slug_dir("s").unwrap().join("devices").join("dev1");
        assert_eq!(dir_names(&dev_dir), vec!["000001.bundle"]);
    }

    #[test]
    fn republishing_different_bytes_is_an_error_and_keeps_the_original() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");
        let b = src_file(&td, "b.bundle", "two");

        c.publish_bundle("s", "dev1", 1, &a).unwrap();
        assert!(c.publish_bundle("s", "dev1", 1, &b).is_err());

        let fin = c.slug_dir("s").unwrap().join("devices/dev1/000001.bundle");
        assert_eq!(fs::read(&fin).unwrap(), b"one");
    }

    /// The bundle holds every tracked file's bytes and lands in a folder the
    /// provider shares; 0644 there would expose `settings.json` API keys.
    #[cfg(unix)]
    #[test]
    fn a_published_bundle_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");
        c.publish_bundle("s", "dev1", 1, &a).unwrap();

        let fin = c.slug_dir("s").unwrap().join("devices/dev1/000001.bundle");
        assert_eq!(
            fs::metadata(&fin).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_seq_past_six_digits_is_refused() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");

        c.publish_bundle("s", "dev1", 999_999, &a).unwrap();
        assert!(c.publish_bundle("s", "dev1", 1_000_000, &a).is_err());

        let dev_dir = c.slug_dir("s").unwrap().join("devices").join("dev1");
        assert_eq!(dir_names(&dev_dir), vec!["999999.bundle"]);
        assert_eq!(c.max_seq("s", "dev1"), 999_999);
    }

    #[test]
    fn traversal_components_are_rejected() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");

        assert!(c.slug_dir("../escape").is_err());
        assert!(c.slug_dir("").is_err());
        assert!(c.slug_dir("/etc").is_err());
        assert!(c.publish_bundle("s", "../dev", 1, &a).is_err());
        assert!(c.write_device_name("s", "..", "x").is_err());

        // A manifest that lies about its own slug is not trusted.
        c.write_manifest_once(&Manifest {
            slug: "s".into(),
            display_name: "s".into(),
            is_agent: false,
        })
        .unwrap();
        fs::write(
            c.slug_dir("s").unwrap().join("manifest.json"),
            br#"{"slug":"other","display_name":"other","is_agent":false}"#,
        )
        .unwrap();
        assert_eq!(c.read_manifest("s"), None);
    }

    #[test]
    fn icloud_stub_is_skipped() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");
        c.publish_bundle("s", "dev1", 1, &a).unwrap();

        let dev_dir = c.slug_dir("s").unwrap().join("devices").join("dev1");
        fs::write(dev_dir.join(".000002.bundle.icloud"), "").unwrap();

        let bundles = c.list_bundles("s");
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].seq, 1);
        assert_eq!(c.max_seq("s", "dev1"), 1);
    }

    /// A cloud writer can plant a FIFO or a symlink under a bundle name:
    /// `git bundle verify` would hang on the one and read whatever local
    /// path the other points at. Only regular files are listed, and the
    /// listing opens nothing.
    #[cfg(unix)]
    #[test]
    fn only_regular_files_are_listed_as_bundles() {
        use std::ffi::CString;
        use std::os::raw::{c_char, c_int};
        use std::os::unix::ffi::OsStrExt;

        // `mode_t` is `u16` on macOS, `u32` on Linux.
        #[cfg(target_os = "macos")]
        type ModeT = u16;
        #[cfg(target_os = "linux")]
        type ModeT = u32;
        extern "C" {
            fn mkfifo(path: *const c_char, mode: ModeT) -> c_int;
        }

        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");
        c.publish_bundle("s", "dev1", 1, &a).unwrap();
        let dev_dir = c.slug_dir("s").unwrap().join("devices").join("dev1");
        std::os::unix::fs::symlink(dev_dir.join("000001.bundle"), dev_dir.join("000002.bundle"))
            .unwrap();
        let fifo = dev_dir.join("000003.bundle");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let seqs: Vec<u64> = c.list_bundles("s").iter().map(|b| b.seq).collect();
        assert_eq!(seqs, vec![1]);
    }

    #[test]
    fn bundle_listing_reports_stubs_and_bundles_without_downloading() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = src_file(&td, "a.bundle", "one");
        c.publish_bundle("s", "dev1", 1, &a).unwrap();
        let dev_dir = c.slug_dir("s").unwrap().join("devices").join("dev1");
        fs::write(dev_dir.join(".000002.bundle.icloud"), "").unwrap();
        assert!(!c.bundle_listing("s").manifest);

        c.write_manifest_once(&Manifest {
            slug: "s".into(),
            display_name: "s".into(),
            is_agent: false,
        })
        .unwrap();

        // A peer with one consumed stub (2) and one unconsumed stub (3).
        let peer_dir = c.slug_dir("s").unwrap().join("devices").join("dev2");
        fs::create_dir_all(&peer_dir).unwrap();
        fs::write(peer_dir.join(".000002.bundle.icloud"), "").unwrap();
        fs::write(peer_dir.join(".000003.bundle.icloud"), "").unwrap();

        let entry = |device: &str, seq, is_stub| ListedBundle {
            device: device.into(),
            seq,
            is_stub,
        };
        assert_eq!(
            c.bundle_listing("s"),
            Listing {
                manifest: true,
                entries: vec![
                    entry("dev1", 1, false),
                    entry("dev1", 2, true),
                    entry("dev2", 2, true),
                    entry("dev2", 3, true),
                ],
            }
        );

        // As dev1: its own stub and the consumed peer stub are listed but
        // never requested; only the unconsumed peer stub is.
        let consumed = BTreeMap::from([("dev2".to_string(), 2)]);
        let request = StubRequest::Unconsumed {
            skip: Some("dev1"),
            consumed: &consumed,
        };
        let (bundles, requested) = c.scan_bundles("s", Some(&request));
        assert_eq!(bundles.iter().map(|b| b.seq).collect::<Vec<_>>(), vec![1]);
        assert_eq!(requested, vec![peer_dir.join("000003.bundle")]);
        assert!(c.scan_bundles("s", None).1.is_empty());
    }

    #[test]
    fn write_manifest_once_keeps_first_content() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let first = Manifest {
            slug: "s".into(),
            display_name: "First".into(),
            is_agent: false,
        };
        c.write_manifest_once(&first).unwrap();
        c.write_manifest_once(&Manifest {
            slug: "s".into(),
            display_name: "Second".into(),
            is_agent: false,
        })
        .unwrap();

        assert_eq!(c.read_manifest("s"), Some(first));
    }

    /// Windows: the link is a file symlink (Developer Mode).
    #[test]
    fn an_oversized_or_symlinked_manifest_reads_as_none() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let manifest = |slug: &str, display_name: String| Manifest {
            slug: slug.into(),
            display_name,
            is_agent: false,
        };
        let plant = |slug: &str| {
            let dir = c.slug_dir(slug).unwrap();
            fs::create_dir_all(&dir).unwrap();
            dir.join("manifest.json")
        };

        let normal = manifest("n", "Normal".into());
        c.write_manifest_once(&normal).unwrap();
        assert_eq!(c.read_manifest("n"), Some(normal));

        let huge = serde_json::to_vec(&manifest("h", "x".repeat(70 * 1024))).unwrap();
        fs::write(plant("h"), huge).unwrap();
        assert!(c.read_manifest("h").is_none());

        let outside = td.path().join("outside.json");
        fs::write(
            &outside,
            serde_json::to_vec(&manifest("l", "L".into())).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, plant("l")).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&outside, plant("l")).unwrap();
        assert!(c.read_manifest("l").is_none());
    }

    #[test]
    fn list_slugs_ignores_dirs_without_manifest() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        c.write_manifest_once(&Manifest {
            slug: "beta".into(),
            display_name: "Beta".into(),
            is_agent: false,
        })
        .unwrap();
        fs::create_dir_all(c.slug_dir("alpha").unwrap()).unwrap();

        assert_eq!(
            c.list_slugs(),
            vec![SlugInfo {
                slug: "beta".into(),
                display_name: "Beta".into(),
                is_agent: false,
            }]
        );
    }

    /// A slug directory name is another device's bytes, and the app lists
    /// that name as-is.
    #[test]
    fn a_slug_name_with_control_characters_is_not_listed() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let bad = ["\u{1b}]0;evil\u{7}", "two\rlines"];
        for slug in std::iter::once("good").chain(bad) {
            let made = c.write_manifest_once(&Manifest {
                slug: slug.into(),
                display_name: slug.into(),
                is_agent: false,
            });
            // NTFS cannot hold a control character in a name (os error
            // 123): there only the filter itself can be shown.
            if cfg!(unix) || slug == "good" {
                made.unwrap();
            }
        }

        // On unix the directories exist — `plain_name` allows an ESC — so
        // this is the listing dropping them, not the write failing.
        assert_eq!(dir_names(&c.base).len(), if cfg!(unix) { 3 } else { 1 });
        for slug in bad {
            assert_eq!(listed_name(std::ffi::OsStr::new(slug)), None, "{slug:?}");
        }
        assert_eq!(listed_name(std::ffi::OsStr::new("good")), Some("good"));
        assert_eq!(
            c.list_slugs(),
            vec![SlugInfo {
                slug: "good".into(),
                display_name: "good".into(),
                is_agent: false,
            }]
        );
    }

    #[test]
    fn list_slugs_reports_display_names_and_does_not_retry_an_unreadable_manifest() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        c.write_manifest_once(&Manifest {
            slug: "notes".into(),
            display_name: "My Notes".into(),
            is_agent: true,
        })
        .unwrap();

        let broken = c.slug_dir("broken").unwrap();
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("manifest.json"), b"{not json").unwrap();

        let started = Instant::now();
        let got = c.list_slugs();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "listing retried on unreadable JSON: {:?}",
            started.elapsed()
        );
        assert_eq!(
            got,
            vec![
                SlugInfo {
                    slug: "broken".into(),
                    display_name: "broken".into(),
                    is_agent: false,
                },
                SlugInfo {
                    slug: "notes".into(),
                    display_name: "My Notes".into(),
                    is_agent: true,
                },
            ]
        );
    }

    /// `list_slugs` drops Cc in the directory name, but bidi (Cf) still
    /// reaches this fallback. The label the sidebar prints must go through
    /// `clean_name` even when the manifest is unreadable.
    #[test]
    fn list_slugs_cleans_a_fallback_display_name_from_the_directory() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let dirty = format!("notes\u{202e}{}", "X".repeat(80));
        let dir = c.base.join(&dirty);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), b"{not json").unwrap();

        let got = c.list_slugs();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].slug, dirty);
        assert_eq!(got[0].display_name, clean_name(&dirty));
        assert!(!got[0].display_name.contains('\u{202e}'));
        assert!(got[0].display_name.chars().count() <= 64);
    }

    #[test]
    fn device_names_maps_id_to_name_and_is_not_a_bundle() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        c.write_device_name("s", id, "Thi's MacBook Pro").unwrap();

        assert_eq!(c.device_name("s", id).as_deref(), Some("Thi's MacBook Pro"));
        assert_eq!(
            c.device_names("s").get(id).map(String::as_str),
            Some("Thi's MacBook Pro")
        );
        assert!(c.list_bundles("s").is_empty());
    }

    #[test]
    fn a_rename_adds_a_name_file_and_the_newest_one_wins() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        c.write_device_name("s", id, "Old Mac").unwrap();
        let dev_dir = c.slug_dir("s").unwrap().join("devices").join(id);
        let original = fs::read(dev_dir.join("device.json")).unwrap();

        c.write_device_name("s", id, "New Mac").unwrap();
        c.write_device_name("s", id, "Newer Mac").unwrap();

        assert_eq!(c.device_name("s", id).as_deref(), Some("Newer Mac"));
        assert_eq!(
            c.device_names("s").get(id).map(String::as_str),
            Some("Newer Mac")
        );
        assert_eq!(fs::read(dev_dir.join("device.json")).unwrap(), original);
        assert_eq!(dir_names(&dev_dir).len(), 3, "{:?}", dir_names(&dev_dir));
        assert!(c.list_bundles("s").is_empty());
        assert!(!c.has_bundles("s", id).unwrap());
    }

    #[test]
    fn writing_the_current_name_again_adds_no_file() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        c.write_device_name("s", id, "Mac").unwrap();
        c.write_device_name("s", id, "Other").unwrap();
        c.write_device_name("s", id, "Other").unwrap();

        let dev_dir = c.slug_dir("s").unwrap().join("devices").join(id);
        assert_eq!(dir_names(&dev_dir).len(), 2, "{:?}", dir_names(&dev_dir));
    }

    fn device_dir(c: &Cloud, slug: &str, id: &str) -> PathBuf {
        let dir = c.slug_dir(slug).unwrap().join("devices").join(id);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn devices_skips_a_directory_that_is_not_a_device_id() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        c.write_manifest_once(&Manifest {
            slug: "s".into(),
            display_name: "s".into(),
            is_agent: false,
        })
        .unwrap();
        let good = "c".repeat(32);
        c.write_device_name("s", &good, "Mac C").unwrap();
        device_dir(&c, "s", "\u{202e}gnp.exe");
        device_dir(&c, "s", "short");
        device_dir(&c, "s", &"G".repeat(32));

        let got = c.devices();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].id, good);
    }

    #[test]
    fn a_stubbed_device_json_is_neither_replaced_nor_renamed_over() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        let dir = device_dir(&c, "s", id);
        fs::write(dir.join(".device.json.icloud"), b"").unwrap();

        c.write_device_name("s", id, "Mac").unwrap();

        assert_eq!(dir_names(&dir), vec![".device.json.icloud"]);
    }

    #[test]
    fn a_rename_waits_while_the_newest_name_file_is_a_stub() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        c.write_device_name("s", id, "Old").unwrap();
        let dir = device_dir(&c, "s", id);
        fs::write(dir.join(".name-5.json.icloud"), b"").unwrap();

        c.write_device_name("s", id, "New").unwrap();

        assert_eq!(dir_names(&dir), vec![".name-5.json.icloud", "device.json"]);
        assert_eq!(c.device_name("s", id).as_deref(), Some("Old"));
    }

    #[test]
    fn a_newest_name_file_that_never_parses_does_not_block_a_rename() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        c.write_device_name("s", id, "Old").unwrap();
        let dir = device_dir(&c, "s", id);
        fs::write(dir.join("name-5.json"), b"{").unwrap();

        c.write_device_name("s", id, "New").unwrap();

        assert_eq!(c.device_name("s", id).as_deref(), Some("New"));
        assert_eq!(dir_names(&dir).len(), 3, "{:?}", dir_names(&dir));
    }

    #[test]
    fn name_stamp_reads_plain_and_stub_names_only() {
        assert_eq!(name_stamp("name-42.json"), Some((42, false)));
        assert_eq!(name_stamp(".name-42.json.icloud"), Some((42, true)));
        for bad in [
            "name-.json",
            "name-1a.json",
            "name-42.json.part",
            "device.json",
            "name-42",
        ] {
            assert_eq!(name_stamp(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_planted_maximum_stamp_does_not_overflow() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        c.write_device_name("s", id, "Old").unwrap();
        let dir = device_dir(&c, "s", id);
        fs::write(
            dir.join(format!("name-{}.json", u64::MAX)),
            br#"{"name":"Planted"}"#,
        )
        .unwrap();

        assert!(c.write_device_name("s", id, "Mine").is_ok());
    }

    #[test]
    fn devices_merges_every_slug_and_takes_the_newest_name() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let a = "a".repeat(32);
        let b = "b".repeat(32);
        for slug in ["s1", "s2"] {
            c.write_manifest_once(&Manifest {
                slug: slug.into(),
                display_name: slug.into(),
                is_agent: false,
            })
            .unwrap();
        }
        let bundle = src_file(&td, "x.bundle", "x");
        c.write_device_name("s1", &a, "Mac A").unwrap();
        c.publish_bundle("s1", &a, 1, &bundle).unwrap();
        c.write_device_name("s2", &a, "Mac A").unwrap();
        c.write_device_name("s2", &a, "Mac A renamed").unwrap();
        c.write_device_name("s2", &b, "Mac B").unwrap();

        let got = c.devices();
        assert_eq!(got.len(), 2, "{got:?}");
        let da = got.iter().find(|d| d.id == a).unwrap();
        assert_eq!(da.name, "Mac A renamed");
        assert_eq!(da.projects, 2);
        assert!(da.last_seen.is_some());
        let db = got.iter().find(|d| d.id == b).unwrap();
        assert_eq!(db.name, "Mac B");
        assert_eq!(db.projects, 1);
        assert_eq!(db.last_seen, None);
    }

    /// The name is printed by `conflicts`, by `show` and (Phase 5) by the UI.
    /// An escape sequence there could repaint or hide a row, and an unbounded
    /// one could push the real rows off screen.
    #[test]
    fn a_device_name_is_stripped_of_control_characters_and_capped() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "0123456789abcdef0123456789abcdef";
        let evil = format!("\u{1b}[31mEvil\u{202e}\r\n{}", "x".repeat(100));
        c.write_device_name("s", id, &evil).unwrap();

        let got = c.device_name("s", id).unwrap();
        assert!(
            !got.chars().any(char::is_control),
            "control character survived: {got:?}"
        );
        assert!(
            !got.chars().any(is_bidi_control),
            "bidi override survived: {got:?}"
        );
        assert_eq!(got.chars().count(), 64, "name was not capped: {got:?}");
        assert!(got.starts_with("[31mEvil"), "{got:?}");
        assert_eq!(c.device_names("s").get(id), Some(&got));
    }

    /// A display name is another device's bytes and the sidebar prints it.
    /// Same payloads as the device-name guard: OSC/bidi must not survive,
    /// and an unbounded name must not push the real rows off screen.
    #[test]
    fn a_manifest_display_name_is_stripped_of_control_characters_and_capped() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let evil = format!("\u{1b}[31mEvil\u{202e}\r\n{}", "x".repeat(100));
        c.write_manifest_once(&Manifest {
            slug: "s".into(),
            display_name: evil,
            is_agent: false,
        })
        .unwrap();

        let listed = c.list_slugs();
        assert_eq!(listed.len(), 1);
        let got = &listed[0].display_name;
        assert!(
            !got.chars().any(char::is_control),
            "control character survived: {got:?}"
        );
        assert!(
            !got.chars().any(is_bidi_control),
            "bidi override survived: {got:?}"
        );
        assert_eq!(got.chars().count(), 64, "name was not capped: {got:?}");
        assert!(got.starts_with("[31mEvil"), "{got:?}");
        assert_eq!(listed[0].slug, "s");
    }

    /// A probe that answers per file name and records every path it was asked.
    fn probe_by_name<'a>(
        answers: &'a [(&'a str, Option<bool>)],
        asked: &'a std::cell::RefCell<Vec<String>>,
    ) -> impl Fn(&Path) -> Option<bool> + 'a {
        move |p: &Path| {
            let name = p.file_name().unwrap().to_str().unwrap().to_string();
            asked.borrow_mut().push(name.clone());
            answers
                .iter()
                .find(|(n, _)| *n == name)
                .and_then(|(_, a)| *a)
        }
    }

    fn two_bundles(c: &Cloud, td: &TempDir) {
        let a = src_file(td, "a.bundle", "one");
        c.publish_bundle("s", "dev1", 1, &a).unwrap();
        c.publish_bundle("s", "dev1", 2, &a).unwrap();
    }

    fn slugs() -> Vec<String> {
        vec!["s".to_string()]
    }

    #[test]
    fn one_file_not_uploaded_is_uploading_one() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        two_bundles(&c, &td);
        let asked = Default::default();
        let answers = [
            ("000001.bundle", Some(true)),
            ("000002.bundle", Some(false)),
        ];
        let got = c.upload_state(&slugs(), "dev1", probe_by_name(&answers, &asked));
        assert_eq!(got, UploadState::Uploading(1));
    }

    #[test]
    fn every_file_uploaded_is_uploaded() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        two_bundles(&c, &td);
        assert_eq!(
            c.upload_state(&slugs(), "dev1", |_| Some(true)),
            UploadState::Uploaded
        );
    }

    #[test]
    fn no_answer_for_any_file_is_unknown() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        two_bundles(&c, &td);
        assert_eq!(
            c.upload_state(&slugs(), "dev1", |_| None),
            UploadState::Unknown
        );
        // Nothing published at all is no evidence either way.
        assert_eq!(
            c.upload_state(&["missing".to_string()], "dev1", |_| Some(false)),
            UploadState::Unknown
        );
    }

    #[test]
    fn an_evicted_stub_counts_as_uploaded_without_probing() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let dev_dir = c.slug_dir("s").unwrap().join("devices/dev1");
        fs::create_dir_all(&dev_dir).unwrap();
        fs::write(dev_dir.join(".000002.bundle.icloud"), "").unwrap();
        let asked = Default::default();
        let got = c.upload_state(&slugs(), "dev1", probe_by_name(&[], &asked));
        assert_eq!(got, UploadState::Uploaded);
        assert!(asked.borrow().is_empty(), "probed: {:?}", asked.borrow());
    }

    #[test]
    fn temp_part_files_are_skipped() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        two_bundles(&c, &td);
        let dev_dir = c.slug_dir("s").unwrap().join("devices/dev1");
        fs::write(dev_dir.join(tmp_name("000003.bundle")), "x").unwrap();
        let asked = Default::default();
        let answers = [("000001.bundle", Some(true)), ("000002.bundle", Some(true))];
        let got = c.upload_state(&slugs(), "dev1", probe_by_name(&answers, &asked));
        assert_eq!(got, UploadState::Uploaded);
        assert!(!asked.borrow().iter().any(|n| n.ends_with(".part")));
    }

    #[test]
    fn other_devices_files_are_ignored() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        two_bundles(&c, &td);
        let a = src_file(&td, "b.bundle", "two");
        c.publish_bundle("s", "dev2", 7, &a).unwrap();
        let asked = Default::default();
        let answers = [("000007.bundle", Some(false))];
        let got = c.upload_state(&slugs(), "dev1", probe_by_name(&answers, &asked));
        assert_eq!(got, UploadState::Unknown);
        assert!(!asked.borrow().iter().any(|n| n == "000007.bundle"));
    }

    #[test]
    fn the_manifest_is_included() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        two_bundles(&c, &td);
        c.write_manifest_once(&Manifest {
            slug: "s".into(),
            display_name: "s".into(),
            is_agent: false,
        })
        .unwrap();
        let asked = Default::default();
        let answers = [
            ("000001.bundle", Some(true)),
            ("000002.bundle", Some(true)),
            ("manifest.json", Some(false)),
        ];
        let got = c.upload_state(&slugs(), "dev1", probe_by_name(&answers, &asked));
        assert_eq!(got, UploadState::Uploading(1));
    }

    /// A tempdir is not in iCloud Drive, so the real probe has no answer.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_real_probe_has_no_answer_outside_icloud() {
        let td = TempDir::new().unwrap();
        let f = src_file(&td, "plain", "x");
        assert_eq!(crate::upload_mac::is_uploaded(&f), None);
    }

    fn settings_dir(c: &Cloud, id: &str) -> PathBuf {
        let dir = c.base.join(SETTINGS_DIR).join(id);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn snapshot_bytes(gen: u64) -> Vec<u8> {
        format!(r#"{{"fields":{{"max_file_mb":{{"gen":{gen},"value":5}}}}}}"#).into_bytes()
    }

    #[test]
    fn settings_live_under_an_underscore_dir_that_is_never_a_slug() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "a".repeat(32);
        c.publish_settings(&id, 1, &snapshot_bytes(1)).unwrap();

        assert!(c
            .base
            .join("_settings")
            .join(&id)
            .join("000001.json")
            .is_file());
        assert_eq!(c.list_slugs(), vec![]);
        assert_eq!(c.devices(), vec![]);
        assert!(c.list_bundles("_settings").is_empty());
        assert!(c.device_names("_settings").is_empty());
    }

    #[test]
    fn publish_settings_is_write_once_and_sequenced() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "a".repeat(32);
        c.publish_settings(&id, 1, &snapshot_bytes(1)).unwrap();
        c.publish_settings(&id, 1, &snapshot_bytes(9)).unwrap();
        c.publish_settings(&id, 2, &snapshot_bytes(2)).unwrap();

        let dir = c.base.join(SETTINGS_DIR).join(&id);
        assert_eq!(dir_names(&dir), vec!["000001.json", "000002.json"]);
        assert_eq!(
            fs::read(dir.join("000001.json")).unwrap(),
            snapshot_bytes(1)
        );
        assert_eq!(c.settings_max_seq(&id), 2);
        let read = c.newest_settings(&id);
        assert!(!read.newest_is_stub);
        assert_eq!(read.readable, Some(snapshot_bytes(2)));
        assert!(c.publish_settings("../x", 1, b"{}").is_err());
    }

    #[test]
    fn newest_settings_skips_a_stub_and_reports_it() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "a".repeat(32);
        c.publish_settings(&id, 1, &snapshot_bytes(1)).unwrap();
        fs::write(settings_dir(&c, &id).join(".000002.json.icloud"), "").unwrap();

        let read = c.newest_settings(&id);
        assert!(read.newest_is_stub);
        assert_eq!(read.readable, Some(snapshot_bytes(1)));
    }

    #[test]
    fn newest_settings_falls_back_past_an_unparseable_file() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "a".repeat(32);
        c.publish_settings(&id, 1, &snapshot_bytes(1)).unwrap();
        c.publish_settings(&id, 2, b"not json").unwrap();
        let huge = vec![b' '; crate::settings::MAX_SNAPSHOT_BYTES + 1];
        c.publish_settings(&id, 3, &huge).unwrap();

        let read = c.newest_settings(&id);
        assert!(!read.newest_is_stub);
        assert_eq!(read.readable, Some(snapshot_bytes(1)));
        assert_eq!(c.newest_settings(&"b".repeat(32)).readable, None);
    }

    #[test]
    fn settings_max_seq_counts_stubs() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "a".repeat(32);
        assert_eq!(c.settings_max_seq(&id), 0);
        let dir = settings_dir(&c, &id);
        fs::write(dir.join("000003.json"), snapshot_bytes(1)).unwrap();
        fs::write(dir.join(".000007.json.icloud"), "").unwrap();
        fs::write(dir.join("0000009.json"), "").unwrap();
        fs::write(dir.join("000011.bundle"), "").unwrap();
        fs::write(dir.join("000012.json.1.2.part"), "").unwrap();

        assert_eq!(c.settings_max_seq(&id), 7);
    }

    #[test]
    fn settings_devices_skips_non_device_dirs() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        assert_eq!(c.settings_devices(), Vec::<String>::new());
        let a = "a".repeat(32);
        let b = "0123456789abcdef0123456789abcdef".to_string();
        settings_dir(&c, &a);
        settings_dir(&c, &b);
        settings_dir(&c, &"A".repeat(32));
        settings_dir(&c, "short");
        settings_dir(&c, &"g".repeat(32));
        fs::write(c.base.join(SETTINGS_DIR).join("c".repeat(32)), "").unwrap();

        assert_eq!(c.settings_devices(), vec![b, a]);
    }

    #[test]
    fn a_settings_seq_past_six_digits_is_refused() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let id = "a".repeat(32);
        c.publish_settings(&id, 999_999, &snapshot_bytes(1))
            .unwrap();
        assert!(c
            .publish_settings(&id, 1_000_000, &snapshot_bytes(2))
            .is_err());

        let dir = c.base.join(SETTINGS_DIR).join(&id);
        assert_eq!(dir_names(&dir), vec!["999999.json"]);
        assert_eq!(c.settings_max_seq(&id), 999_999);
    }

    fn top(td: &TempDir) -> CloudTop {
        CloudTop {
            base: td.path().join("dotlore"),
        }
    }

    fn epoch(id: &str, created_at: u64) -> Epoch {
        Epoch {
            id: id.to_string(),
            format: 1,
            created_at,
            created_by: "a".repeat(32),
            recipient: None,
            slugs: vec!["proj-claude".to_string()],
        }
    }

    const ID: &str = "0123456789abcdef";

    #[test]
    fn epoch_json_is_written_once() {
        let td = TempDir::new().unwrap();
        let t = top(&td);
        t.write_epoch_once(&epoch(ID, 10)).unwrap();
        t.write_epoch_once(&epoch(ID, 99)).unwrap();

        assert_eq!(t.read_epoch(ID), EpochRead::Present(epoch(ID, 10)));
        let raw: serde_json::Value =
            serde_json::from_slice(&fs::read(t.base.join(format!("e-{ID}/epoch.json"))).unwrap())
                .unwrap();
        assert_eq!(raw["recipient"], serde_json::Value::Null);
        assert_eq!(t.epoch_dirs(), vec![format!("e-{ID}")]);
    }

    #[test]
    fn a_stubbed_epoch_json_reads_as_stub() {
        let td = TempDir::new().unwrap();
        let t = top(&td);
        let dir = t.base.join(format!("e-{ID}"));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(t.read_epoch(ID), EpochRead::Absent);

        fs::write(dir.join(".epoch.json.icloud"), "").unwrap();
        assert_eq!(t.read_epoch(ID), EpochRead::Stub);
    }

    /// A FIFO planted at a cloud JSON path reads as absent: its open must
    /// not block (under the engine lock). Read on a thread so a blocking
    /// open fails the test instead of hanging it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_at_a_cloud_json_path_reads_as_absent_without_blocking() {
        use std::ffi::CString;
        use std::os::raw::{c_char, c_int};
        use std::os::unix::ffi::OsStrExt;
        use std::sync::mpsc;

        // `mode_t` is `u16` on macOS, `u32` on Linux.
        #[cfg(target_os = "macos")]
        type ModeT = u16;
        #[cfg(target_os = "linux")]
        type ModeT = u32;
        extern "C" {
            fn mkfifo(path: *const c_char, mode: ModeT) -> c_int;
        }

        let td = TempDir::new().unwrap();
        let t = top(&td);
        let dir = t.base.join(format!("e-{ID}"));
        fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("epoch.json");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let (tx, rx) = mpsc::channel();
        let base = t.base.clone();
        thread::spawn(move || {
            let _ = tx.send(CloudTop { base }.read_epoch(ID));
        });
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(got) => assert_eq!(got, EpochRead::Absent),
            Err(_) => {
                // Unblock a read stuck opening the FIFO so the process exits.
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(O_NONBLOCK)
                    .open(&fifo);
                panic!("reading the epoch blocked on the FIFO");
            }
        }
    }

    #[test]
    fn an_untrusted_epoch_json_is_rejected() {
        let td = TempDir::new().unwrap();
        let t = top(&td);
        let dir = t.base.join(format!("e-{ID}"));
        fs::create_dir_all(&dir).unwrap();
        let put = |e: &Epoch, pad: usize| {
            let mut bytes = serde_json::to_vec(e).unwrap();
            bytes.extend(vec![b' '; pad]);
            fs::write(dir.join("epoch.json"), bytes).unwrap();
        };

        // A newer format still reads: the engine decides what to do with it.
        let mut newer = epoch(ID, 1);
        newer.format = 3;
        put(&newer, 0);
        assert_eq!(t.read_epoch(ID), EpochRead::Present(newer));

        let mut bad_slug = epoch(ID, 1);
        bad_slug.slugs = vec!["../x".to_string()];
        for (e, pad) in [
            (epoch("fedcba9876543210", 1), 0),
            (epoch(ID, 1), MAX_EPOCH_BYTES as usize),
            (bad_slug, 0),
        ] {
            put(&e, pad);
            assert_eq!(t.read_epoch(ID), EpochRead::Absent, "{e:?} pad {pad}");
        }
        assert_eq!(t.read_epoch("../x"), EpochRead::Absent);
    }

    /// A plain epoch names no recipient and an encrypted one a well-formed
    /// recipient; anything else reads like a directory still in flight.
    #[test]
    fn an_epoch_recipient_must_match_its_format() {
        let td = TempDir::new().unwrap();
        let t = top(&td);
        let dir = t.base.join(format!("e-{ID}"));
        fs::create_dir_all(&dir).unwrap();
        let read = |format: u32, recipient: Option<String>| {
            let e = Epoch {
                format,
                recipient,
                ..epoch(ID, 1)
            };
            let _ = fs::remove_file(dir.join("epoch.json"));
            t.write_epoch_once(&e).unwrap();
            t.read_epoch(ID)
        };
        let good = crate::crypt::generate().unwrap().recipient().to_hex();

        assert!(matches!(
            read(EPOCH_FORMAT_ENCRYPTED, Some(good.clone())),
            EpochRead::Present(_)
        ));
        assert!(matches!(read(EPOCH_FORMAT, None), EpochRead::Present(_)));
        for (format, recipient) in [
            (EPOCH_FORMAT_ENCRYPTED, None),
            (EPOCH_FORMAT_ENCRYPTED, Some(good.to_uppercase())),
            (EPOCH_FORMAT_ENCRYPTED, Some(good[..62].to_string())),
            (EPOCH_FORMAT_ENCRYPTED, Some(format!("{good}00"))),
            (EPOCH_FORMAT, Some(good.clone())),
        ] {
            assert_eq!(
                read(format, recipient.clone()),
                EpochRead::Absent,
                "format {format} recipient {recipient:?}"
            );
        }
    }

    fn key_wrap(epoch_id: &str, fingerprint: &str) -> KeyWrap {
        KeyWrap {
            epoch_id: epoch_id.to_string(),
            fingerprint: fingerprint.to_string(),
            kdf: crate::crypt::KdfParams::DEFAULT,
            salt: "00".repeat(16),
            nonce: "00".repeat(12),
            sealed: "00".repeat(48),
        }
    }

    fn fp_hex(r: &Recipient) -> String {
        crate::crypt::fingerprint(r)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    #[test]
    fn a_key_wrap_is_written_once() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let r = crate::crypt::generate().unwrap().recipient();
        let id = "a".repeat(32);
        let first = key_wrap(ID, &fp_hex(&r));
        c.write_key_wrap(&id, 1, &first).unwrap();

        let mut other = first.clone();
        other.salt = "11".repeat(16);
        c.write_key_wrap(&id, 1, &other).unwrap();

        let keys = c.base.join("_keys");
        assert_eq!(dir_names(&keys), vec![format!("000001-{id}.json")]);
        assert_eq!(
            c.newest_key_wrap(ID, &r),
            KeyLookup::Found {
                seq: 1,
                device: id.clone(),
                wrap: first
            }
        );
        assert!(c.write_key_wrap("../x", 2, &other).is_err());
        assert!(c.write_key_wrap(&id, 1_000_000, &other).is_err());
        let stub = format!(".000002-{id}.json.icloud");
        fs::write(keys.join(&stub), "").unwrap();
        c.write_key_wrap(&id, 2, &other).unwrap();
        assert_eq!(
            dir_names(&keys),
            vec![stub, format!("000001-{id}.json")],
            "a wrap was written beside a stub of its name"
        );
    }

    /// Highest seq, then smallest device id, among the wraps of this epoch
    /// and recipient; a newer stub holds back an older readable wrap.
    #[test]
    fn the_newest_matching_key_wrap_is_chosen() {
        let td = TempDir::new().unwrap();
        let c = cloud(&td);
        let r = crate::crypt::generate().unwrap().recipient();
        let other = crate::crypt::generate().unwrap().recipient();
        let (a, b) = ("a".repeat(32), "b".repeat(32));
        let keys = c.base.join("_keys");
        assert_eq!(c.newest_key_wrap(ID, &r), KeyLookup::None);

        let mine = key_wrap(ID, &fp_hex(&r));
        c.write_key_wrap(&b, 2, &mine).unwrap();
        c.write_key_wrap(&a, 2, &mine).unwrap();
        c.write_key_wrap(&a, 1, &mine).unwrap();
        c.write_key_wrap(&a, 3, &key_wrap("fedcba9876543210", &fp_hex(&r)))
            .unwrap();
        c.write_key_wrap(&b, 3, &key_wrap(ID, &fp_hex(&other)))
            .unwrap();
        // Oversized: valid JSON padded past the cap.
        let mut big = serde_json::to_vec(&mine).unwrap();
        big.extend(vec![b' '; MAX_KEY_WRAP_BYTES as usize]);
        fs::write(keys.join(format!("000004-{a}.json")), big).unwrap();
        fs::write(keys.join(format!("000005-{a}.json")), "{not json").unwrap();
        fs::write(keys.join("000009-not_a_device.json"), "").unwrap();

        assert_eq!(
            c.newest_key_wrap(ID, &r),
            KeyLookup::Found {
                seq: 2,
                device: a.clone(),
                wrap: mine.clone()
            }
        );
        assert!(matches!(
            c.newest_key_wrap(ID, &other),
            KeyLookup::Found { seq: 3, device, .. } if device == b
        ));
        let stranger = crate::crypt::generate().unwrap().recipient();
        assert_eq!(c.newest_key_wrap(ID, &stranger), KeyLookup::None);

        fs::write(keys.join(format!(".000006-{b}.json.icloud")), "").unwrap();
        assert_eq!(c.newest_key_wrap(ID, &r), KeyLookup::Stub);
    }

    #[test]
    fn epoch_dirs_skip_legacy_projects_and_other_names() {
        let td = TempDir::new().unwrap();
        let t = top(&td);
        let other = "abcdefabcdef0000";
        let legacy = "0000aaaabbbbcccc";
        for name in [
            format!("e-{ID}"),
            format!("e-{other}"),
            format!("e-{legacy}"),
            "e-0123456789ABCDEF".to_string(),
            "e-short".to_string(),
            "proj-claude".to_string(),
        ] {
            fs::create_dir_all(t.base.join(name)).unwrap();
        }
        fs::write(t.base.join(format!("e-{legacy}/manifest.json")), "{}").unwrap();
        fs::write(t.base.join("e-1111222233334444"), "").unwrap();

        assert_eq!(
            t.epoch_dirs(),
            vec![format!("e-{ID}"), format!("e-{other}")]
        );
    }

    #[test]
    fn a_closed_gate_refuses_every_cloud_write() {
        let td = TempDir::new().unwrap();
        let gate = CloudGate::default();
        let c = Cloud::new(td.path().join("dotlore"), gate.clone());
        let src = src_file(&td, "a.bundle", "one");
        let id = "a".repeat(32);
        gate.set_open(false);

        let refused = |r: Result<()>| {
            assert!(r.unwrap_err().downcast_ref::<CloudRefused>().is_some());
        };
        refused(c.publish_bundle("s", &id, 1, &src));
        refused(c.write_manifest_once(&Manifest {
            slug: "s".to_string(),
            display_name: "s".to_string(),
            is_agent: false,
        }));
        refused(c.write_device_name("s", &id, "Mac"));
        refused(c.publish_settings(&id, 1, &snapshot_bytes(1)));
        refused(c.write_key_wrap(&id, 1, &key_wrap(ID, "00")));
        assert!(!c.base.exists(), "a refused write left files behind");

        gate.set_open(true);
        c.publish_bundle("s", &id, 1, &src).unwrap();
        assert_eq!(c.max_seq("s", &id), 1);
    }

    /// The fallback `publish_bundle` takes where `hard_link` is unsupported
    /// (a Windows VM share): it must never replace a published bundle.
    #[test]
    fn no_replace_rename_refuses_an_existing_target_and_installs_a_fresh_one() {
        check_no_replace(rename_no_replace);
    }

    /// The same promise where the file system rejects `RENAME_NOREPLACE`.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_link_fallback_refuses_an_existing_target_and_installs_a_fresh_one() {
        check_no_replace(link_then_remove);
    }

    fn check_no_replace(rename: fn(&Path, &Path) -> io::Result<()>) {
        let td = TempDir::new().unwrap();
        let src = src_file(&td, "src.part", "new");
        let taken = src_file(&td, "000001.bundle", "published");

        let err = rename(&src, &taken).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(fs::read(&taken).unwrap(), b"published");
        assert!(src.exists(), "a refused rename consumed the source");

        let fresh = td.path().join("000002.bundle");
        rename(&src, &fresh).unwrap();
        assert_eq!(fs::read(&fresh).unwrap(), b"new");
        assert!(!src.exists(), "the source survived the rename");
    }
}
