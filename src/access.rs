//! Who may connect to the service (RAL-13): the service's certificate and machines' tokens.
//!
//! Tokens are stored only as SHA-256 hashes. They're long and random, so a plain hash is enough,
//! and they're Rally's own, separate from Marshal's. A pair code holds a token, so treat it like a
//! password. See `docs/service.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const MACHINES_FILE: &str = "machines.json";
const CERT_FILE: &str = "cert.pem";
const KEY_FILE: &str = "key.pem";
const LOCK_FILE: &str = "machines.lock";
const PAIR_PREFIX: &str = "rally-pair:v1/";

/// A paired machine or read-only viewer, as stored on the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    token_sha256: String,
    pub read_only: bool,
    /// The dashboard's own pairing (RAL-284): it reads, ticks an inbox item off and answers one,
    /// and writes nothing else. Left out of the file when it isn't one, since a build from before
    /// RAL-284 refuses the whole file over a field it doesn't know.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub viewer: bool,
}

/// A connecting machine that presented a valid token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub credential: String,
    pub read_only: bool,
    /// The dashboard's own pairing (RAL-284).
    pub viewer: bool,
}

/// What a client needs to reach the service: its address, its pinned certificate and a token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pairing {
    pub address: String,
    pub fingerprint: String,
    pub token: String,
}

impl fmt::Debug for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing")
            .field("address", &self.address)
            .field("fingerprint", &self.fingerprint)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl Pairing {
    /// The code to run `rally pair` with on the machine being paired.
    pub fn code(&self) -> String {
        format!(
            "{PAIR_PREFIX}{}/{}/{}",
            self.address, self.fingerprint, self.token
        )
    }

    pub fn parse(code: &str) -> Result<Self, AccessError> {
        let bad = || AccessError::BadPairCode;
        let rest = code.trim().strip_prefix(PAIR_PREFIX).ok_or_else(bad)?;
        let mut parts = rest.split('/');
        let (Some(address), Some(fingerprint), Some(token), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        if address.is_empty() || fingerprint.len() != 64 || token.is_empty() {
            return Err(bad());
        }
        Ok(Self {
            address: address.to_owned(),
            fingerprint: fingerprint.to_owned(),
            token: token.to_owned(),
        })
    }
}

/// Why an access operation failed. No variant ever holds a token or key.
#[derive(Debug)]
pub enum AccessError {
    Io(PathBuf, std::io::Error),
    /// A file on the host can't be understood. Holds the path.
    BadFile(PathBuf),
    BadPairCode,
    AlreadyPaired(String),
    UnknownMachine(String),
    EmptyName,
    /// The name is one the ledger would refuse as a record's credential.
    BadName,
    /// The name Rally's own records carry.
    ReservedName,
    /// An address is empty, or has a character a pair code can't carry.
    BadAddress,
    Certificate(String),
    NoRandomness,
}

impl fmt::Display for AccessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(path, e) => write!(f, "{}: {e}", path.display()),
            Self::BadFile(path) => write!(f, "{} can't be read", path.display()),
            Self::BadPairCode => write!(f, "that isn't a valid pair code"),
            Self::AlreadyPaired(name) => write!(f, "{name} is already paired"),
            Self::UnknownMachine(name) => write!(f, "{name} isn't paired"),
            Self::EmptyName => write!(f, "the machine's name is empty"),
            Self::BadName => write!(
                f,
                "the machine's name must be at most 64 characters, with no control, invisible or \
                 direction characters, because each record carries it"
            ),
            Self::ReservedName => write!(
                f,
                "\"rally\" is the name on Rally's own records, so no machine can use it"
            ),
            Self::BadAddress => write!(f, "the address must be a host and port"),
            Self::Certificate(reason) => write!(f, "certificate error: {reason}"),
            Self::NoRandomness => write!(f, "can't get secure random bytes"),
        }
    }
}

impl std::error::Error for AccessError {}

/// The service's private state directory.
#[derive(Clone, Debug)]
pub struct StateDir(PathBuf);

impl StateDir {
    /// Opens the directory, creating it private to this account.
    pub fn open(path: &Path) -> Result<Self, AccessError> {
        // Only a directory made here is made private, so a mistaken path can't change an existing
        // directory such as a home directory. The secrets inside are private either way.
        if !path.exists() {
            std::fs::create_dir_all(path).map_err(|e| AccessError::Io(path.to_owned(), e))?;
            set_private_dir(path).map_err(|e| AccessError::Io(path.to_owned(), e))?;
        }
        Ok(Self(path.to_owned()))
    }

    /// The certificate and key as PEM, created on first use, plus the certificate's fingerprint.
    pub fn certificate(&self) -> Result<(PathBuf, PathBuf, String), AccessError> {
        let _lock = self.lock()?;
        let cert = self.0.join(CERT_FILE);
        let key = self.0.join(KEY_FILE);
        // One without the other means something was lost. Replacing them would silently break every
        // machine's pin, so that's left for the operator to decide.
        if cert.exists() != key.exists() {
            return Err(AccessError::Certificate(format!(
                "only one of {CERT_FILE} and {KEY_FILE} exists in {}",
                self.0.display()
            )));
        }
        if !cert.exists() {
            let generated = rcgen::generate_simple_self_signed(vec!["rally".to_owned()])
                .map_err(|e| AccessError::Certificate(e.to_string()))?;
            write_private(&key, generated.signing_key.serialize_pem().as_bytes())?;
            write_private(&cert, generated.cert.pem().as_bytes())?;
        }
        let pem = std::fs::read_to_string(&cert).map_err(|e| AccessError::Io(cert.clone(), e))?;
        let fingerprint =
            fingerprint_of_pem(&pem).ok_or_else(|| AccessError::BadFile(cert.clone()))?;
        // An empty or damaged key would only fail when the service starts, after pair codes with
        // this fingerprint were handed out.
        let key_pem = std::fs::read(&key).map_err(|e| AccessError::Io(key.clone(), e))?;
        {
            use rustls::pki_types::PrivateKeyDer;
            use rustls::pki_types::pem::PemObject;
            let parsed = PrivateKeyDer::from_pem_slice(&key_pem)
                .map_err(|_| AccessError::BadFile(key.clone()))?;
            if parsed.secret_der().is_empty() {
                return Err(AccessError::BadFile(key.clone()));
            }
        }
        Ok((cert, key, fingerprint))
    }

    /// Adds a machine and returns its pair code's parts. The token isn't kept anywhere else.
    pub fn add_machine(
        &self,
        name: &str,
        address: &str,
        read_only: bool,
    ) -> Result<Pairing, AccessError> {
        self.pair(name, address, read_only, false)
    }

    /// Pairs the dashboard (RAL-284), which reads, ticks inbox items off and answers them, and
    /// writes nothing else.
    pub fn add_viewer(&self, name: &str, address: &str) -> Result<Pairing, AccessError> {
        self.pair(name, address, false, true)
    }

    fn pair(
        &self,
        name: &str,
        address: &str,
        read_only: bool,
        viewer: bool,
    ) -> Result<Pairing, AccessError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AccessError::EmptyName);
        }
        // The service puts this name on every record the machine writes, so a name the ledger
        // refuses would make every write fail.
        if !crate::record::is_clear_name(name) {
            return Err(AccessError::BadName);
        }
        // Rally's own records carry this credential (RAL-56).
        if crate::ledger::same_name(name, crate::store::RALLY_ITSELF) {
            return Err(AccessError::ReservedName);
        }
        if address.is_empty() || address.contains(|c: char| c == '/' || c.is_whitespace()) {
            return Err(AccessError::BadAddress);
        }
        let (_, _, fingerprint) = self.certificate()?;
        let _lock = self.lock()?;
        let mut machines = self.machines()?;
        if machines.contains_key(name) {
            return Err(AccessError::AlreadyPaired(name.to_owned()));
        }
        let token = random_token()?;
        machines.insert(
            name.to_owned(),
            Machine {
                token_sha256: sha256_hex(token.as_bytes()),
                read_only,
                viewer,
            },
        );
        self.save(&machines)?;
        Ok(Pairing {
            address: address.to_owned(),
            fingerprint,
            token,
        })
    }

    /// Removes a machine. The service reads this file for each request, so it applies at once.
    pub fn revoke(&self, name: &str) -> Result<(), AccessError> {
        let _lock = self.lock()?;
        let mut machines = self.machines()?;
        if machines.remove(name).is_none() {
            return Err(AccessError::UnknownMachine(name.to_owned()));
        }
        self.save(&machines)
    }

    /// Whether `name` is paired as the dashboard (RAL-284).
    pub fn is_viewer(&self, name: &str) -> Result<bool, AccessError> {
        Ok(self.machines()?.get(name).is_some_and(|m| m.viewer))
    }

    /// Finds who a token belongs to, comparing against every machine's hash.
    /// Whether `name` is paired, and if so whether it can't write a team's or the watchman's
    /// records (RAL-53): it only reads, or it's the dashboard's (RAL-284).
    pub fn paired(&self, name: &str) -> Result<Option<bool>, AccessError> {
        Ok(self
            .machines()?
            .get(name)
            .map(|machine| machine.read_only || machine.viewer))
    }

    pub fn identify(&self, token: &str) -> Result<Option<Identity>, AccessError> {
        let hash = sha256_hex(token.as_bytes());
        Ok(self
            .machines()?
            .into_iter()
            .find(|(_, machine)| machine.token_sha256 == hash)
            .map(|(credential, machine)| Identity {
                credential,
                read_only: machine.read_only,
                viewer: machine.viewer,
            }))
    }

    /// Holds off other changes, across processes, until the returned file is dropped.
    fn lock(&self) -> Result<std::fs::File, AccessError> {
        let path = self.0.join(LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| AccessError::Io(path.clone(), e))?;
        file.lock().map_err(|e| AccessError::Io(path, e))?;
        Ok(file)
    }

    fn machines(&self) -> Result<BTreeMap<String, Machine>, AccessError> {
        let path = self.0.join(MACHINES_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|_| AccessError::BadFile(path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(AccessError::Io(path, e)),
        }
    }

    fn save(&self, machines: &BTreeMap<String, Machine>) -> Result<(), AccessError> {
        let path = self.0.join(MACHINES_FILE);
        let temporary = self.0.join(format!("{MACHINES_FILE}.new"));
        let text = serde_json::to_string_pretty(machines).expect("machines have string keys");
        write_private(&temporary, text.as_bytes())?;
        std::fs::rename(&temporary, &path).map_err(|e| AccessError::Io(path.clone(), e))?;
        // Make the rename itself survive a crash.
        std::fs::File::open(&self.0)
            .and_then(|directory| directory.sync_all())
            .map_err(|e| AccessError::Io(path, e))
    }
}

/// The SHA-256 of a certificate's DER bytes, in lower-case hex.
pub fn fingerprint_of_der(der: &[u8]) -> String {
    sha256_hex(der)
}

/// The fingerprint of the one certificate in `pem`, or `None` if it holds none. An empty file, or
/// text that isn't a certificate, has none, rather than the fingerprint of nothing.
fn fingerprint_of_pem(pem: &str) -> Option<String> {
    use rustls::pki_types::CertificateDer;
    use rustls::pki_types::pem::PemObject;
    let der = CertificateDer::from_pem_slice(pem.as_bytes()).ok()?;
    // A certificate is a DER sequence, so it starts with 0x30.
    if der.first() != Some(&0x30) {
        return None;
    }
    Some(fingerprint_of_der(&der))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn random_token() -> Result<String, AccessError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| AccessError::NoRandomness)?;
    Ok(hex::encode(bytes))
}

/// Writes a file readable and writable only by this account, replacing any contents. It's written
/// beside the file and renamed into place, so a reader sees the old words or the new ones, never
/// half (RAL-318). A symbolic link stays, and the file it leads to is the one replaced.
///
/// Where a rename can't do it, it's written in place as before: a file of another account's, which a
/// rename would take over; a folder that takes no new files; or a file mounted on its own. What isn't
/// a plain file is never replaced.
pub fn write_private(path: &Path, contents: &[u8]) -> Result<(), AccessError> {
    replace(path, contents, Mode::Private).map_err(|e| AccessError::Io(path.to_owned(), e))
}

/// [`write_private`] for a file that needn't be private, such as a person's own (RAL-321): it keeps the
/// permissions it has, and one that may not be written is refused. A new one gets the usual ones. A file
/// of another group's, or with another name (a hard link), is written in place too.
pub fn write_keeping(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    replace(path, contents, Mode::Kept)
}

/// Whose permissions a file that's written gets.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    /// 0600.
    Private,
    /// Its own.
    Kept,
}

fn replace(path: &Path, contents: &[u8], mode: Mode) -> std::io::Result<()> {
    let target = link_target(path)?;
    let existing = match std::fs::metadata(&target) {
        Ok(found) => Some(found),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    if mode == Mode::Kept && existing.is_some() {
        // A rename asks nothing of the file itself, so ask here whether it may be written.
        std::fs::OpenOptions::new().write(true).open(&target)?;
    }
    if existing.as_ref().is_none_or(std::fs::Metadata::is_file)
        && by_rename(&target, existing.as_ref(), contents, mode)?
    {
        return Ok(());
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true);
    write_whole(options, &target, contents, mode == Mode::Private, None)
}

/// Where `path` leads through symbolic links, whether or not anything is there yet.
fn link_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut at = path.to_owned();
    // As many as Linux follows; a loop is left for the open to refuse.
    for _ in 0..40 {
        match std::fs::symlink_metadata(&at) {
            Ok(found) if found.file_type().is_symlink() => {
                let to = std::fs::read_link(&at)?;
                at = at.parent().unwrap_or(Path::new("")).join(to);
            }
            _ => break,
        }
    }
    Ok(at)
}

/// Replaces `target` by a rename. False, with nothing changed, when that can't be done here.
fn by_rename(
    target: &Path,
    existing: Option<&std::fs::Metadata>,
    contents: &[u8],
    mode: Mode,
) -> std::io::Result<bool> {
    use std::io::ErrorKind::{PermissionDenied, ReadOnlyFilesystem, ResourceBusy};
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some(name) = target.file_name() else {
        return Ok(false);
    };
    // Two writers at once, in this program or another, each have their own.
    let mut beside = std::ffi::OsString::from(".");
    beside.push(name);
    beside.push(format!(
        ".{}-{}.new",
        std::process::id(),
        COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let beside = target.with_file_name(beside);
    // One left by a crash of an earlier process with this number.
    let _ = std::fs::remove_file(&beside);
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true);
    // Private while it's written, unless it's new and needn't be.
    let kept = existing.filter(|_| mode == Mode::Kept);
    let private = mode == Mode::Private || kept.is_some();
    let kept = kept.map(std::fs::Metadata::permissions);
    let done = write_whole(options, &beside, contents, private, kept).and_then(|()| {
        if !same_owner(&beside, existing, mode)? {
            return Ok(false);
        }
        std::fs::rename(&beside, target).map(|()| true)
    });
    if !matches!(done, Ok(true)) {
        let _ = std::fs::remove_file(&beside);
    }
    match done {
        Err(e)
            if matches!(
                e.kind(),
                PermissionDenied | ReadOnlyFilesystem | ResourceBusy
            ) =>
        {
            Ok(false)
        }
        done => done,
    }
}

/// Whether a rename changes nothing about whose file it is.
#[cfg(unix)]
fn same_owner(
    new: &Path,
    existing: Option<&std::fs::Metadata>,
    mode: Mode,
) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let new = std::fs::metadata(new)?;
    Ok(existing.is_none_or(|existing| {
        existing.uid() == new.uid()
            && (mode == Mode::Private || (existing.gid() == new.gid() && existing.nlink() == 1))
    }))
}

#[cfg(not(unix))]
fn same_owner(
    _new: &Path,
    _existing: Option<&std::fs::Metadata>,
    _mode: Mode,
) -> std::io::Result<bool> {
    Ok(true)
}

/// Opens `path` as `options` say, `private` before anything is in it, writes all of `contents`, and
/// then gives it the permissions it's to keep, if any.
fn write_whole(
    mut options: std::fs::OpenOptions,
    path: &Path,
    contents: &[u8],
    private: bool,
    kept: Option<std::fs::Permissions>,
) -> std::io::Result<()> {
    options.write(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(contents)?;
    if let Some(kept) = kept {
        file.set_permissions(kept)?;
    }
    file.sync_all()
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> (tempfile::TempDir, StateDir) {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::open(&dir.path().join("state")).unwrap();
        (dir, state)
    }

    /// The names in a folder, so that a file left behind shows.
    #[cfg(unix)]
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_file_being_rewritten_is_never_seen_empty_or_half_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("digest.json");
        let words = ["a".repeat(200_000), "b".repeat(100_000)];
        write_private(&path, words[0].as_bytes()).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            let writers: Vec<_> = words
                .iter()
                .map(|text| {
                    s.spawn(|| (0..100).try_for_each(|_| write_private(&path, text.as_bytes())))
                })
                .collect();
            let reader = s.spawn(|| {
                let mut torn = Vec::new();
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    let seen = std::fs::read_to_string(&path).unwrap();
                    if !words.contains(&seen) {
                        torn.push(seen.len());
                    }
                }
                torn
            });
            let wrote: Vec<_> = writers.into_iter().map(|w| w.join().unwrap()).collect();
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert_eq!(reader.join().unwrap(), Vec::<usize>::new());
            assert!(wrote.iter().all(Result::is_ok), "{wrote:?}");
        });
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_rewritten_file_is_private_and_a_link_to_it_stays_a_link() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let (real, links) = (dir.path().join("real"), dir.path().join("links"));
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&links).unwrap();
        let file = real.join("key");
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        symlink("../real/key", links.join("one")).unwrap();
        symlink("one", links.join("two")).unwrap();
        symlink("../real/later", links.join("later")).unwrap();

        write_private(&links.join("two"), b"new").unwrap();
        write_private(&links.join("later"), b"first").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(real.join("later")).unwrap(),
            "first"
        );
        for name in ["key", "later"] {
            let mode = std::fs::metadata(real.join(name)).unwrap().permissions();
            assert_eq!(mode.mode() & 0o777, 0o600, "{name}");
        }
        for name in ["one", "two", "later"] {
            let found = links.join(name).symlink_metadata().unwrap();
            assert!(found.file_type().is_symlink(), "{name}");
        }
        assert_eq!(names(&real), ["key", "later"]);
        assert_eq!(names(&links), ["later", "one", "two"]);

        // A loop is refused, not followed for ever.
        symlink("round", links.join("round")).unwrap();
        assert!(write_private(&links.join("round"), b"x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_a_rename_cant_replace_is_still_written() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // What isn't a plain file is refused, not replaced.
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        assert!(write_private(&dir.path().join("folder"), b"x").is_err());
        assert_eq!(names(dir.path()), ["folder"]);

        // A folder that takes no new files. (Root may write there anyway, by the rename.)
        let shut = dir.path().join("shut");
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(shut.join("state"), "old and longer").unwrap();
        let mode = |mode| {
            std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o500);
        let wrote = write_private(&shut.join("state"), b"new");
        mode(0o700);
        wrote.unwrap();
        assert_eq!(std::fs::read_to_string(shut.join("state")).unwrap(), "new");
        assert_eq!(names(&shut), ["state"]);
    }

    #[test]
    fn a_token_identifies_its_machine_and_only_a_hash_is_stored() {
        let (dir, state) = state();
        let pairing = state.add_machine("a1", "10.0.0.1:6300", false).unwrap();
        let stored = std::fs::read_to_string(dir.path().join("state/machines.json")).unwrap();
        assert!(!stored.contains(&pairing.token));
        assert_eq!(
            state.identify(&pairing.token).unwrap(),
            Some(Identity {
                credential: "a1".into(),
                read_only: false,
                viewer: false
            })
        );
        assert_eq!(state.identify("wrong").unwrap(), None);
    }

    #[test]
    fn revoking_a_machine_stops_its_token() {
        let (_dir, state) = state();
        let pairing = state.add_machine("a1", "x:1", false).unwrap();
        state.revoke("a1").unwrap();
        assert_eq!(state.identify(&pairing.token).unwrap(), None);
        assert!(matches!(
            state.revoke("a1"),
            Err(AccessError::UnknownMachine(_))
        ));
    }

    #[test]
    fn refuses_a_duplicate_or_empty_name() {
        let (_dir, state) = state();
        state.add_machine("a1", "x:1", false).unwrap();
        assert!(matches!(
            state.add_machine("a1", "x:1", false),
            Err(AccessError::AlreadyPaired(_))
        ));
        assert!(matches!(
            state.add_machine(" ", "x:1", false),
            Err(AccessError::EmptyName)
        ));
    }

    #[test]
    fn refuses_a_name_the_ledger_would_refuse_as_a_credential() {
        let (_dir, state) = state();
        for name in [
            "x".repeat(65),
            "a\tb".to_owned(),
            "a\u{85}b".to_owned(),
            "a\u{200b}b".to_owned(),
            "a\u{202e}b".to_owned(),
        ] {
            assert!(
                matches!(
                    state.add_machine(&name, "x:1", false),
                    Err(AccessError::BadName)
                ),
                "{name:?} was accepted"
            );
        }
        assert!(state.add_machine(&"x".repeat(64), "x:1", false).is_ok());
    }

    #[test]
    fn an_empty_or_damaged_certificate_or_key_is_refused() {
        let real = {
            let (_dir, state) = state();
            state.certificate().unwrap();
            (
                std::fs::read_to_string(state.0.join(CERT_FILE)).unwrap(),
                std::fs::read_to_string(state.0.join(KEY_FILE)).unwrap(),
            )
        };
        let not_der = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        for (cert, key) in [
            ("", real.1.as_str()),
            (not_der, real.1.as_str()),
            ("just text\n", real.1.as_str()),
            (real.0.as_str(), ""),
            (
                real.0.as_str(),
                "-----BEGIN PRIVATE KEY-----\n-----END PRIVATE KEY-----\n",
            ),
        ] {
            let (_dir, state) = state();
            write_private(&state.0.join(CERT_FILE), cert.as_bytes()).unwrap();
            write_private(&state.0.join(KEY_FILE), key.as_bytes()).unwrap();
            assert!(
                state.certificate().is_err(),
                "cert {:?}, key {:?} were accepted",
                cert.get(..20),
                key.get(..20)
            );
        }
    }

    #[test]
    fn the_certificate_stays_the_same_across_uses() {
        let (_dir, state) = state();
        let (_, _, first) = state.certificate().unwrap();
        let (_, _, second) = state.certificate().unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn a_pair_code_round_trips_and_bad_ones_are_refused() {
        let pairing = Pairing {
            address: "192.0.2.1:6300".into(),
            fingerprint: "a".repeat(64),
            token: "secret".into(),
        };
        assert_eq!(Pairing::parse(&pairing.code()).unwrap(), pairing);
        for bad in [
            "",
            "nonsense",
            "rally-pair:v1/a/b",
            "rally-pair:v1/a/short/token",
            "rally-pair:v2/a/b/c",
        ] {
            assert!(matches!(Pairing::parse(bad), Err(AccessError::BadPairCode)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn secrets_and_the_state_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, state) = state();
        state.add_machine("a1", "x:1", false).unwrap();
        let mode = |name: &str| {
            let path = dir.path().join("state").join(name);
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode(""), 0o700);
        assert_eq!(mode("key.pem"), 0o600);
        assert_eq!(mode("machines.json"), 0o600);
    }

    #[test]
    fn losing_the_key_is_an_error_rather_than_a_silent_new_certificate() {
        let (dir, state) = state();
        let (_, _, first) = state.certificate().unwrap();
        std::fs::remove_file(dir.path().join("state/key.pem")).unwrap();
        assert!(matches!(
            state.certificate(),
            Err(AccessError::Certificate(_))
        ));
        let cert = std::fs::read_to_string(dir.path().join("state/cert.pem")).unwrap();
        assert_eq!(fingerprint_of_pem(&cert).unwrap(), first);
    }

    #[cfg(unix)]
    #[test]
    fn an_existing_directory_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing");
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        StateDir::open(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[test]
    fn concurrent_changes_to_machines_are_not_lost() {
        let (dir, state) = state();
        state.certificate().unwrap();
        let path = dir.path().join("state");
        let workers: Vec<_> = (0..12)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let state = StateDir::open(&path).unwrap();
                    state.add_machine(&format!("m{i}"), "x:1", false).unwrap()
                })
            })
            .collect();
        let pairings: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        for pairing in pairings {
            assert!(state.identify(&pairing.token).unwrap().is_some());
        }
    }

    #[test]
    fn a_revoke_survives_a_concurrent_add() {
        let (dir, state) = state();
        state.certificate().unwrap();
        let path = dir.path().join("state");
        for round in 0..20 {
            let victim = format!("victim{round}");
            let pairing = state.add_machine(&victim, "x:1", false).unwrap();
            let adder = {
                let path = path.clone();
                std::thread::spawn(move || {
                    let state = StateDir::open(&path).unwrap();
                    state
                        .add_machine(&format!("new{round}"), "x:1", false)
                        .unwrap();
                })
            };
            state.revoke(&victim).unwrap();
            adder.join().unwrap();
            assert_eq!(
                state.identify(&pairing.token).unwrap(),
                None,
                "round {round}"
            );
        }
    }

    #[test]
    fn refuses_an_address_a_pair_code_cannot_carry() {
        let (_dir, state) = state();
        for address in ["", " ", "a/b:1", "a b:1"] {
            assert!(
                matches!(
                    state.add_machine("a1", address, false),
                    Err(AccessError::BadAddress)
                ),
                "{address:?}"
            );
        }
        assert_eq!(state.identify("x").unwrap(), None);
    }

    #[test]
    fn debug_output_never_shows_a_token() {
        let pairing = Pairing {
            address: "x:1".into(),
            fingerprint: "a".repeat(64),
            token: "supersecret".into(),
        };
        assert!(!format!("{pairing:?}").contains("supersecret"));
    }

    #[test]
    fn errors_never_show_a_token() {
        let code = "rally-pair:v1/a/too-short/supersecret";
        let error = Pairing::parse(code).unwrap_err().to_string();
        assert!(!error.contains("supersecret"));
    }
}
