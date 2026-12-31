//! Container state store — one JSON file per container.
//!
//! Reuses the JSON *snapshot* pattern of the `kvstore` (Month 3): each container
//! is persisted in `root/<id>.json`, with atomic writes (temporary file +
//! `rename`).

use crate::{Error, Result};
use delonix_compute::Container;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::fs;
use std::marker::PhantomData;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Sequence to make the temporary file of [`Store::save`] unique PER
/// WRITER. The pid alone is not enough: the CRI server is multi-threaded
/// (`tokio::spawn_blocking`), so two threads of the SAME process could
/// collide on the same temp.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Exclusive file lock (`flock`) — sequences the **read-modify-write**
/// of a container BETWEEN PROCESSES. Same pattern as `delonix-sdn::infra`.
///
/// Why it is needed: this runtime is daemonless — N processes (`delonix` on the CLI,
/// the `delonix-cri` server that the kubelet calls, and this one is CONCURRENT by
/// design) mutate the same JSON. The atomic write (temp+`rename`) avoids
/// TORN files, but does not avoid the classic **lost update**: two readers
/// read the same state, both modify, both write — one of the changes
/// disappears silently (e.g.: a `RemoveContainer` undone by a concurrent
/// reconcile that rewrites the old record).
struct FileLock(fs::File);

impl FileLock {
    /// Acquires the lock (blocks until it gets it), or **fails**.
    ///
    /// It used to return `Option` and the callers proceeded without a lock when
    /// it was `None` — commented as "graceful degradation: better than refusing
    /// the operation". It is neither graceful nor a degradation: the callers are
    /// the two `update` methods, whose ENTIRE reason to exist is to make a
    /// read-modify-write safe between processes. Running one without the lock
    /// silently gives the caller the opposite of what the signature promises,
    /// and the failure it reintroduces is the lost update — which is invisible,
    /// unlike an error.
    ///
    /// And the degradation bought nothing. The lock file lives in the store
    /// directory, which is the same directory `write_atomic` creates its
    /// temporary in: if we cannot create a file there, the `save` two lines
    /// later cannot happen either. So the old path did not rescue an operation
    /// that would otherwise fail — it turned a clear error into a silent
    /// half-write.
    fn acquire(path: &Path) -> Result<FileLock> {
        let f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|e| {
                Error::Lock(format!(
                    "cannot open the lock file {}: {e} — refusing the \
                         read-modify-write rather than doing it unlocked, which \
                         would silently lose a concurrent write",
                    path.display()
                ))
            })?;
        // Bounded exclusive lock (shared `delonix_host::flock_exclusive`): a
        // bare `flock(LOCK_EX)` waits forever if a holder is stuck, and this is
        // the hot state lock — a stuck holder would hang every state op. Fail
        // closed at the deadline instead, which the `Err` path already demands.
        if !delonix_host::flock_exclusive(f.as_raw_fd()).unwrap_or(false) {
            return Err(Error::Lock(format!(
                "could not lock {} within the deadline — refusing the \
                 read-modify-write rather than hanging or doing it unlocked",
                path.display()
            )));
        }
        Ok(FileLock(f))
    }

    /// Like [`Self::acquire`] but NON-BLOCKING: `Ok(None)` when another holder
    /// has it right now, instead of waiting. Used by the orphan-lock GC, which
    /// must never delete a lock a `remove` is still finishing with.
    fn acquire_nb(path: &Path) -> Result<Option<FileLock>> {
        let f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(|e| {
                Error::Lock(format!("cannot open the lock file {}: {e}", path.display()))
            })?;
        // SAFETY: valid, open fd. LOCK_NB returns EWOULDBLOCK instead of blocking.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
                return Ok(None);
            }
            return Err(Error::Lock(format!(
                "flock(NB) on {} failed: {err}",
                path.display()
            )));
        }
        Ok(Some(FileLock(f)))
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: fd still open (we own the File until here). The File's `close`
        // would also release the flock; explicit so as not to depend on that.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// An exclusive, cross-process claim on a container NAME, held across a
/// check-then-create. The record store is keyed by **id** (`<id>.json`), so a
/// name is not a unique path on its own: without this, two `run --name X` racing
/// each generate a distinct id, each pass the name-uniqueness check, and each
/// write a record — leaving two records that share one name, after which
/// resolution by name is ambiguous. Dropping the guard releases the claim.
pub struct NameClaim(FileLock);

impl NameClaim {
    /// Lets the claim go before the guard is dropped: the record exists, so the
    /// name is taken by it and no longer needs the lock. A foreground `run` would
    /// otherwise hold it for the container's whole life, and every other name in
    /// the same shard would wait out the deadline and be refused.
    pub fn release(&self) {
        // SAFETY: fd owned by the guard, open for as long as it exists.
        unsafe { libc::flock(self.0 .0.as_raw_fd(), libc::LOCK_UN) };
    }

    /// Hands the claim to `cmd`'s process as well, and returns the descriptor
    /// number it arrives on ([`NameClaim::inherited`] takes it there). A `flock`
    /// belongs to the open file, which the two then share: either can release it.
    pub fn share_with(&self, cmd: &mut std::process::Command) -> i32 {
        use std::os::unix::process::CommandExt;
        let fd = self.0 .0.as_raw_fd();
        // SAFETY: one async-signal-safe `fcntl` in the forked child, on a
        // descriptor the guard keeps open until after the spawn.
        unsafe {
            cmd.pre_exec(move || match libc::fcntl(fd, libc::F_SETFD, 0) {
                -1 => Err(std::io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        fd
    }

    /// The claim a parent shared on descriptor `fd`. `None` when `fd` is not one
    /// of the name locks: the number comes from the environment.
    pub fn inherited(fd: i32) -> Option<NameClaim> {
        let target = fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;
        let name = target.file_name()?.to_str()?;
        if fd <= 2 || !name.starts_with(".names-") || !name.ends_with(".lock") {
            return None;
        }
        // SAFETY: open (the link above resolved), named as ours, and taken over by
        // nobody else in this process. Close-on-exec again, so the container this
        // process starts never holds it.
        let file = unsafe {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            <fs::File as std::os::fd::FromRawFd>::from_raw_fd(fd)
        };
        Some(NameClaim(FileLock(file)))
    }
}

/// An exclusive, cross-process lock on an arbitrary path, held for as long as the
/// guard lives (released on drop). The stack apply path uses it to serialise two
/// applies of the SAME stack, which would otherwise race on the per-resource
/// stores and lose updates the same way the record `update` methods guard against
/// (ADR-0088 A5). Backed by the same bounded `flock` the record stores use, so a
/// stuck holder fails at the deadline instead of hanging forever. The parent
/// directory is created if missing; an absent lock (no caller) changes nothing.
pub struct PathLock(#[allow(dead_code)] FileLock);

impl PathLock {
    /// Acquires an exclusive lock on `path` (creating the file and its parent
    /// directory), blocking up to the shared `flock` deadline, or failing closed.
    pub fn acquire(path: &Path) -> Result<PathLock> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                Error::Lock(format!(
                    "cannot create the lock directory {}: {e}",
                    parent.display()
                ))
            })?;
        }
        Ok(PathLock(FileLock::acquire(path)?))
    }
}

/// Size of the fixed pool of name-claim lock files (see [`Store::claim_name`]).
/// Bounds the name locks to this many 0-byte files for all time, instead of one
/// per distinct name ever used. 256 keeps same-shard collisions between live
/// names rare while the directory stays tiny.
const NAME_LOCK_SHARDS: u64 = 256;

/// Writes `bytes` to `path` so that a reader NEVER sees a half-written file and
/// a **crash** never leaves one behind: temp in the same directory → `fsync` the
/// temp → `rename` → `fsync` the directory.
///
/// BUG FIXED HERE. Every store in this workspace wrote state as temp +
/// `rename` and called it an "atomic write". That is only half true, and the
/// missing half is the one that matters after a power loss: `rename(2)` is
/// atomic with respect to concurrent *readers*, but it publishes a directory
/// entry that may point at a file whose CONTENT the kernel has not written out
/// yet. Nothing in the workspace called `fsync` — `grep -rn 'sync_all|fsync'`
/// over all nine crates returned exactly one hit, and it was the `SYS_fsync`
/// constant in the seccomp allowlist.
///
/// The consequence is not theoretical for a daemonless engine whose entire
/// notion of "what exists" lives in these JSON files. The worst case is
/// `delonix-sdn`'s IPAM lease registry: lose that file and every `id → ip`
/// lease goes with it, dropping the allocator back to the bare hash — which its
/// own module doc measures as colliding with ~50 % probability at ~300
/// containers, i.e. two containers on one IP, with the firewall and DNAT rules
/// indexed on the wrong one.
///
/// ext4's `data=ordered` heuristic (auto-flush on rename-over) hides this most
/// of the time on the common desktop case. It is a heuristic, not a guarantee,
/// and it is not the whole story on XFS/btrfs or on the network/replicated
/// storage this engine is deployed onto.
///
/// The directory `fsync` is best-effort: some filesystems reject `fsync` on a
/// directory fd, and failing the whole write over that would be worse than the
/// slightly weaker guarantee.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_atomic_mode(path, bytes, None)
}

/// Writes `bytes` to a NEW file in the system temp directory that a hostile
/// local user can neither pre-create, redirect, nor read. Returns its path; the
/// caller owns it and should delete it when done.
///
/// `std::env::temp_dir()` is world-writable, so `fs::write` to a name another
/// local user can guess is a real vulnerability, not a style issue:
///
/// * `fs::write` FOLLOWS SYMLINKS, so a pre-planted symlink redirects the write
///   to any file the writing process can reach — and some of these callers run
///   as root.
/// * It creates at the ambient umask (0644 on a default install), so the
///   contents are readable while they exist.
/// * If the attacker creates the file first, THEY own it, and in a sticky `/tmp`
///   we cannot unlink it — they can then rewrite it between our write and
///   whatever reads it back. That last one is why this matters most for
///   `delonix-sdn`'s BPF object: the file is handed to `bpftool prog loadall`,
///   so winning that race means an unprivileged user gets their own BPF program
///   loaded into the kernel by a privileged process.
///
/// `O_EXCL` (via `create_new`) is what closes all three: it refuses to open an
/// existing path and does not follow symlinks, so a pre-planted anything makes
/// us fail rather than obey. On collision we simply try the next name; the mode
/// is set at creation, never widened-then-narrowed.
///
/// The same shape an earlier audit fixed in `ensure_libvirt_network`; these
/// callers had been left behind, which is exactly why it lives here now instead
/// of being written out a fourth time.
pub fn write_private_temp(prefix: &str, bytes: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = std::env::temp_dir();
    let mut last_err: Option<std::io::Error> = None;
    for _ in 0..64 {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let path = dir.join(format!(".{prefix}.{}.{seq}.{nanos}", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true) // O_EXCL: refuses an existing path, ignores symlinks
            .mode(0o600)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(bytes)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                last_err = Some(e);
                continue; // taken (or squatted) — just pick another name
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(last_err
        .unwrap_or_else(|| std::io::Error::other("could not create a private temp file"))
        .into())
}

/// [`write_atomic`] with an explicit file mode, set **atomically at creation**.
///
/// For anything secret this is the only correct form. The alternative —
/// `fs::write` then `set_permissions` — creates the file under the ambient
/// umask and narrows it afterwards, leaving a window in which another local
/// user can open it. That is exactly the residual TOCTOU an earlier audit found
/// in the kubeconfig path and closed with `OpenOptions::mode`; the secret store
/// had the same shape and had not been converted.
pub fn write_atomic_mode(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    delonix_host::write_atomic_mode(path, bytes, mode).map_err(Error::from)
}

/// Sanitizes a key/id into a safe file name (`a-z0-9._-`,
/// preserving uppercase). Blocks path traversal (`../`, `/etc/passwd`,
/// separators) by mapping any character outside that allowlist to `-`.
/// Shared by [`Store`] and [`JsonStore`] — **every** id/key coming from outside
/// (e.g.: a `Path<String>` of an HTTP handler) must pass through
/// here before entering a `PathBuf::join`.
pub(crate) fn safe_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Just the fields a lookup by prefix/name needs to DECIDE. `serde` walks past
/// everything else in the JSON without allocating it.
///
/// A `Container` carries mounts, env, labels, ports, firewall rules and more;
/// building all of that for every record just to compare two strings is most of
/// the cost of a lookup, and it is thrown away for every record but one. See
/// [`Store::load`].
#[derive(serde::Deserialize, Clone)]
struct Ident {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default = "delonix_model::records::default_namespace")]
    namespace: String,
    #[serde(default)]
    created_unix: u64,
}

/// The state store, rooted in a directory.
/// The `*.json` records in `dir` that cannot be read or decoded as `T`.
///
/// `list` skips them in silence on purpose — a read-only enumeration must keep
/// working with one bad file — but a DESTRUCTIVE decision built on that list
/// treats the skipped record as absent: `system prune` reaped the directory and
/// writable layer of a container whose record a rolled-back binary could not
/// parse, and `system boot enable` removed its boot unit (2026-12-02 production
/// review, H6). Whoever is about to delete what the list does NOT name asks
/// this first, and refuses while it is not empty.
fn unreadable_in<T: DeserializeOwned>(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") || !path.is_file() {
            continue;
        }
        let ok = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<T>(&b).ok())
            .is_some();
        if !ok {
            out.push(path);
        }
    }
    out.sort();
    out
}

pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Opens (creating) the store in the `root` directory.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    /// `$DELONIX_ROOT/containers`, or — **rootless** (without privileges) — the user's
    /// store (`$XDG_DATA_HOME/delonix` or `~/.local/share/delonix`), or
    /// `/var/lib/delonix/containers` when root. Consistent with
    /// `ImageStore::default_root` so rootless `run` works without `sudo`.
    pub fn default_root() -> PathBuf {
        if let Some(root) = std::env::var_os("DELONIX_ROOT") {
            return PathBuf::from(root).join("containers");
        }
        // `geteuid() == 0` is NOT the same as "real host root": inside a nested
        // user namespace (delonix run under `unshare --user`, or inside another
        // rootless runner) euid is 0 but `/var/lib/delonix` is not writable.
        // `is_rootless()` answers the real question, as it already does in
        // `delonix-linux` (`write_userns_maps`) and `delonix-sdn` (`runtime_dir`).
        if delonix_node::is_rootless() {
            let base = std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
                .unwrap_or_else(|| PathBuf::from("."));
            return base.join("delonix").join("containers");
        }
        PathBuf::from("/var/lib/delonix/containers")
    }

    /// The base directory (`$DELONIX_ROOT`) — the parent of `containers`. Used by
    /// subsystems that live alongside (e.g.: [`crate::SecretStore`] in `<base>/secrets`).
    pub fn base(&self) -> PathBuf {
        self.root
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| self.root.clone())
    }

    fn path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{}.json", safe_key(id)))
    }

    /// Decodes a record and gates it against a NEWER on-disk format than this
    /// build understands ([`delonix_compute::RECORD_FORMAT`]) — the fail-closed
    /// DOWNGRADE guard. A binary rolled back over state a newer one wrote refuses
    /// that record (as a conflict) instead of silently dropping or misreading the
    /// fields it cannot represent, the same rule the backup archive applies on
    /// restore. `list` stays lenient on purpose: a read-only enumeration must not
    /// hide a container, only ACTING on one (every `load`) is gated.
    fn decode(bytes: &[u8]) -> Result<Container> {
        let c: Container = serde_json::from_slice(bytes)?;
        if c.record_format > delonix_compute::RECORD_FORMAT {
            return Err(Error::Engine(delonix_model::Error::Conflict(format!(
                "container record '{}' was written in format {}, but this delonix handles up to \
                 {} — operate it with the version that wrote it, or recreate the container",
                c.id,
                c.record_format,
                delonix_compute::RECORD_FORMAT
            ))));
        }
        Ok(c)
    }

    /// Lock file of a container (see [`FileLock`]). It lives alongside the
    /// state and is NEVER deleted — deleting it would open a window in which two
    /// processes lock different inodes and both enter the critical section.
    fn lock_path(&self, id: &str) -> PathBuf {
        self.root.join(format!(".{}.lock", safe_key(id)))
    }

    /// Acquires the cross-process claim on a container `name` (see [`NameClaim`]),
    /// blocking until it is ours. Hold it across a check-then-create so two
    /// racing creates of the same name serialise: the first wins, the second
    /// sees the name taken.
    ///
    /// The name is hashed into a FIXED pool of [`NAME_LOCK_SHARDS`] lock files
    /// (`.names-<shard>.lock`) rather than one file per name. A per-name file
    /// would accumulate one 0-byte entry per distinct name EVER used — unbounded
    /// on a long-lived node, and a cost every `list()` pays (it `read_dir`s the
    /// whole directory). The pool bounds the lock files for all time: the same
    /// name always maps to the same shard, so the mutual exclusion a claim needs
    /// holds; two different names share a shard only on a hash collision, which
    /// merely serialises those two — never a correctness problem. Nothing is ever
    /// deleted, so the lock-deletion race the per-id locks warn about never
    /// arises here.
    pub fn claim_name(&self, name: &str) -> Result<NameClaim> {
        // FNV-1a over the raw name (deterministic, no RNG/clock): a stable shard
        // for a given name across processes and runs.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in name.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let shard = h % NAME_LOCK_SHARDS;
        Ok(NameClaim(FileLock::acquire(
            &self.root.join(format!(".names-{shard:03}.lock")),
        )?))
    }

    /// Reclaims the per-container lock files (`.{id}.lock`) whose container no
    /// longer has a record. A container id is a unique random 16-hex that is
    /// NEVER reused, so once `<id>.json` is gone nothing can target that id and
    /// its lock file is dead weight — but these accumulate forever (one per
    /// container EVER created), bloating the directory every [`Self::list`]
    /// scans. Returns how many it pruned.
    ///
    /// Deleting a lock file is otherwise the hazard the per-id locks are
    /// documented to avoid, so this only removes one it can take with a
    /// NON-BLOCKING lock: a held lock (a `remove` finishing between its record
    /// delete and its own lock drop) is skipped this pass. The fixed name-claim
    /// pool (`.names-*.lock`) is never pruned. Safe to call concurrently and
    /// from any process; a natural fit for `system prune`.
    pub fn gc_orphan_id_locks(&self) -> Result<usize> {
        let mut pruned = 0usize;
        let Ok(rd) = fs::read_dir(&self.root) else {
            return Ok(0);
        };
        for entry in rd.flatten() {
            let fname = entry.file_name();
            let Some(fname) = fname.to_str() else {
                continue;
            };
            // Exactly `.{16 hex}.lock` — the per-id container lock, nothing else
            // (the `.names-NNN.lock` pool and any legacy `.name-*.lock` are not
            // 16 hex, so they are left alone).
            let Some(stem) = fname
                .strip_prefix('.')
                .and_then(|s| s.strip_suffix(".lock"))
            else {
                continue;
            };
            if stem.len() != 16 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if self.path(stem).exists() {
                continue; // a live record still owns this lock
            }
            let path = entry.path();
            // Only delete one no one holds right now; the dead id is never
            // reused, so no opener will expect this inode after we unlink.
            if let Ok(Some(_held)) = FileLock::acquire_nb(&path) {
                if fs::remove_file(&path).is_ok() {
                    pruned += 1;
                }
            }
        }
        Ok(pruned)
    }

    /// Persists a container (atomic write).
    ///
    /// The temporary is unique **per writer** (pid + sequence): with a
    /// fixed name (`.<id>.tmp`), two processes writing the SAME container would write
    /// over each other in the same file and the `rename` would publish an
    /// interleaved JSON — the atomicity of the `rename` saves nothing if the temp's
    /// content already comes corrupted.
    pub fn save(&self, c: &Container) -> Result<()> {
        write_atomic(&self.path(&c.id), &serde_json::to_vec_pretty(c)?)
    }

    /// **Safe read-modify-write** of a container: locks (`flock`), re-reads the
    /// state ALREADY under the lock, applies `f` and writes — all as one critical
    /// section between processes.
    ///
    /// Use this (and not `load` + mutate + `save`) whenever the change depends
    /// on the CURRENT state. The naive pattern loses writes when the CRI (which is
    /// concurrent) and the CLI touch the same container at the same time.
    ///
    /// `f` returns `false` to abort the write (nothing changes). The container
    /// returned is the final state (or the one read, if it aborted).
    pub fn update<F>(&self, id_or_name: &str, f: F) -> Result<Container>
    where
        F: FnOnce(&mut Container) -> bool,
    {
        // Resolve the REAL id first (accepts prefix/name), to always lock
        // the same lock file regardless of how it was referenced.
        let id = self.load(id_or_name)?.id;
        let _lock = FileLock::acquire(&self.lock_path(&id))?;
        // Re-read UNDER the lock: between the resolve and the `flock` another process may have
        // written; using the value read before would reintroduce the lost update.
        let mut c = self.load(&id)?;
        if !f(&mut c) {
            return Ok(c);
        }
        self.save(&c)?;
        Ok(c)
    }

    /// Loads a container by exact id, id prefix, or name.
    ///
    /// Cost note: an exact id is a single `stat`+read. A prefix or a NAME
    /// cannot be resolved from the filename (files are keyed by id), so those
    /// still scan the directory — but they now parse only [`Ident`] per record
    /// instead of constructing a whole `Container`, and only the winner is
    /// fully deserialized. On a host with the 49 containers this engine has
    /// really run, every name-based command was paying full construction 49
    /// times; `Store::update` paid it twice per call.
    ///
    /// Deliberately NOT fixed here: the directory walk itself. Making a name
    /// lookup O(1) needs a name→id index, i.e. a second piece of persistent
    /// state to keep in sync with the records — in a daemonless engine where N
    /// processes mutate the store concurrently, a stale or divergent index is a
    /// worse failure than a linear scan. The ordering semantics are unchanged:
    /// newest first, first match wins.
    /// Also accepts the qualified `<namespace>/<name>` form, and REFUSES a bare
    /// name that exists in several namespaces.
    ///
    /// Names became unique per (namespace, name) rather than globally
    /// (ADR-0011 §3), which is what lets two tenants both own `db`. That made
    /// the old "newest match wins" tie-break unsafe for NAMES: `ingress deny db`
    /// or an `apply` touching `db` would silently pick a tenant. Prefix-of-id
    /// ambiguity keeps the historical tie-break — it is a typo to fix, not two
    /// legitimate owners.
    pub fn load(&self, id_or_name: &str) -> Result<Container> {
        let exact = self.path(id_or_name);
        if exact.exists() {
            return Self::decode(&fs::read(exact)?);
        }
        let qualified = id_or_name.split_once('/');
        let mut hits: Vec<Ident> = Vec::new();
        let mut named: Vec<Ident> = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else { continue };
            let Ok(idt) = serde_json::from_slice::<Ident>(&bytes) else {
                continue;
            };
            match qualified {
                Some((ns, name)) => {
                    if idt.namespace == ns && idt.name == name {
                        named.push(idt);
                    }
                }
                None => {
                    if idt.name == id_or_name {
                        named.push(idt.clone());
                    }
                    if idt.id.starts_with(id_or_name) {
                        hits.push(idt);
                    }
                }
            }
        }
        // An exact name wins over an id prefix, as it always has — but only when
        // it names ONE container.
        if named.len() > 1 {
            let mut opts: Vec<String> = named
                .iter()
                .map(|i| format!("{}/{}", i.namespace, i.name))
                .collect();
            opts.sort();
            return Err(Error::AmbiguousContainer {
                name: id_or_name.to_string(),
                options: opts.join(", "),
            });
        }
        if let Some(hit) = named.first() {
            return Self::decode(&fs::read(self.path(&hit.id))?);
        }
        if qualified.is_some() {
            return Err(Error::NoSuchContainer(id_or_name.to_string()));
        }
        // Same tie-break as before (`list()` sorts newest-first and the old loop
        // returned the first match), so an ambiguous prefix keeps resolving to
        // exactly the container it used to.
        hits.sort_by_key(|i| std::cmp::Reverse(i.created_unix));
        match hits.first() {
            Some(hit) => Self::decode(&fs::read(self.path(&hit.id))?),
            None => Err(Error::NoSuchContainer(id_or_name.to_string())),
        }
    }

    /// The container records that exist but cannot be read or decoded — what
    /// [`Self::list`] skips. See `unreadable_in`.
    pub fn unreadable(&self) -> Vec<PathBuf> {
        unreadable_in::<Container>(&self.root)
    }

    /// Lists all containers, from most recent to oldest.
    pub fn list(&self) -> Result<Vec<Container>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(c) = serde_json::from_slice::<Container>(&bytes) {
                        out.push(c);
                    }
                }
            }
        }
        out.sort_by_key(|c| std::cmp::Reverse(c.created_unix));
        Ok(out)
    }

    /// Removes the state file of a container.
    pub fn remove(&self, id: &str) -> Result<()> {
        let p = self.path(id);
        if !p.exists() {
            return Err(Error::NoSuchContainer(id.to_string()));
        }
        fs::remove_file(p)?;
        Ok(())
    }

    /// Removes a container's record unless `keep` says otherwise, deciding on the
    /// record re-read UNDER its lock — the lock [`Store::update`] and every
    /// publish of an incarnation take. Returns `None` once removed, or the record
    /// as found when `keep` kept it.
    ///
    /// `rm -f` decides on a record it read before signalling and waiting; a
    /// `start` can publish a new incarnation in that interval, and a bare
    /// [`Store::remove`] then deletes the record of a process that is running.
    pub fn remove_unless<F>(&self, id: &str, keep: F) -> Result<Option<Container>>
    where
        F: FnOnce(&Container) -> bool,
    {
        let id = self.load(id)?.id;
        let _lock = FileLock::acquire(&self.lock_path(&id))?;
        let cur = self.load(&id)?;
        if keep(&cur) {
            return Ok(Some(cur));
        }
        self.remove(&id)?;
        Ok(None)
    }
}

/// `Store` already IS a `Container`-only record store — this just gives the rest of
/// the workspace the port's name for it (ADR-0044 D6) instead of the concrete type,
/// so an adapter can depend on `delonix-model` for it instead of `delonix-state`.
/// Thin wrappers over the methods above; no new behavior, no format change.
///
/// `id` is ignored in `set`: `Store::save` derives the path from `value.id` itself,
/// and the two are always the same value at every real call site (the caller reads
/// `value.id` to get `id` in the first place). A mismatched pair would be a caller
/// bug this wrapper cannot detect any better than `Store::save` already could.
impl delonix_model::ports::StateRepository<Container> for Store {
    fn get(&self, id: &str) -> delonix_model::Result<Container> {
        self.load(id).map_err(Into::into)
    }

    fn list(&self) -> delonix_model::Result<Vec<Container>> {
        Store::list(self).map_err(Into::into)
    }

    fn set(&self, _id: &str, value: &Container) -> delonix_model::Result<()> {
        self.save(value).map_err(Into::into)
    }

    fn update<F>(&self, id: &str, f: F) -> delonix_model::Result<Container>
    where
        F: FnOnce(&mut Container) -> bool,
    {
        Store::update(self, id, f).map_err(Into::into)
    }

    fn remove(&self, id: &str) -> delonix_model::Result<()> {
        Store::remove(self, id).map_err(Into::into)
    }

    fn remove_unless<F>(&self, id: &str, keep: F) -> delonix_model::Result<Option<Container>>
    where
        F: FnOnce(&Container) -> bool,
    {
        Store::remove_unless(self, id, keep).map_err(Into::into)
    }
}

/// The current schema version for versioned [`JsonStore`] records (VMs,
/// tunnels, gateways, object-storage, system-containers, network-zones). Bump it
/// in the same commit that changes the on-disk shape of any of those records, so
/// a binary rolled back over the newer state refuses it (via [`JsonStore::load`])
/// instead of silently dropping the new fields.
pub const JSON_RECORD_FORMAT: u32 = 1;

/// Generic typed store — one JSON file per item, indexed by a key
/// (name). Reuses the same atomic pattern (temp + `rename`) as [`Store`],
/// for types that are not `Container`: VMs ([`crate::Vm`]) and the applied
/// manifests (desired state of the `reconcile` daemon).
pub struct JsonStore<T> {
    root: PathBuf,
    /// The record format THIS build writes for `T`. `0` means "unversioned" —
    /// the historical behaviour, kept for `JsonStore<u64>`/`<String>` and any
    /// store that has not opted in: no field is injected and no downgrade gate
    /// runs. A value `> 0` turns on the fail-closed DOWNGRADE guard (see
    /// [`JsonStore::load`]), the same protection `Store<Container>` has in
    /// [`Store::decode`] — without it a rolled-back binary silently dropped the
    /// fields a newer one wrote to a VM/tunnel/gateway record and rewrote the
    /// file without them on the next `save`.
    format: u32,
    _t: PhantomData<T>,
}

impl<T: Serialize + DeserializeOwned> JsonStore<T> {
    /// Opens (creating) the store in the `root` directory, UNVERSIONED (no
    /// downgrade guard). Prefer [`JsonStore::open_with_format`] for persisted
    /// product records (VMs, tunnels, gateways, …).
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        Self::open_with_format(root, 0)
    }

    /// Like [`JsonStore::open`] but records `format` as the schema version this
    /// build writes, turning on the fail-closed downgrade guard: a record whose
    /// stored `record_format` is NEWER than `format` is refused on `load`
    /// (operate it with the version that wrote it) instead of being silently
    /// truncated on the next save.
    pub fn open_with_format(root: impl Into<PathBuf>, format: u32) -> Result<Self> {
        let root = root.into();
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            format,
            _t: PhantomData,
        })
    }

    fn path(&self, key: &str) -> PathBuf {
        self.root.join(format!("{}.json", safe_key(key)))
    }

    /// Lock file of an item (see [`FileLock`]). Same convention as
    /// [`Store::lock_path`] — never deleted, to avoid a window where two
    /// processes lock different inodes and both enter the critical section.
    fn lock_path(&self, key: &str) -> PathBuf {
        self.root.join(format!(".{}.lock", safe_key(key)))
    }

    /// **Safe read-modify-write** of an item: locks (`flock`), re-reads the
    /// state ALREADY under the lock, applies `f` and writes — same pattern as
    /// [`Store::update`], generalized to any `JsonStore<T>`.
    ///
    /// Use this (and not `load` + mutate + `save`) whenever the change depends
    /// on the CURRENT state and more than one process may touch the same key
    /// concurrently — e.g. `delonix-vm`'s `status()` (background metrics
    /// refresh) racing a CLI `vm start`/`stop`/`create` on the same VM.
    ///
    /// `f` returns `false` to abort the write (nothing changes). The item
    /// returned is the final state (or the one read, if it aborted).
    pub fn update<F>(&self, key: &str, f: F) -> Result<T>
    where
        F: FnOnce(&mut T) -> bool,
    {
        let _lock = FileLock::acquire(&self.lock_path(key))?;
        // Re-read UNDER the lock: between any earlier read and the `flock`
        // another process may have written; using a stale value would
        // reintroduce the lost update this exists to prevent.
        let mut v = self.load(key)?;
        if !f(&mut v) {
            return Ok(v);
        }
        self.save(key, &v)?;
        Ok(v)
    }

    /// Persists an item under `key` (atomic write). When the store is versioned
    /// (`format > 0`) a `record_format` field is stamped into the JSON object so
    /// a later `load` by an older build can refuse it — the write side of the
    /// downgrade guard. `T` need not carry the field: it is injected at the JSON
    /// layer and ignored by `T`'s deserializer on the way back.
    pub fn save(&self, key: &str, value: &T) -> Result<()> {
        let bytes = if self.format > 0 {
            let mut v = serde_json::to_value(value)?;
            if let serde_json::Value::Object(map) = &mut v {
                map.insert(
                    "record_format".to_string(),
                    serde_json::Value::from(self.format),
                );
            }
            serde_json::to_vec_pretty(&v)?
        } else {
            serde_json::to_vec_pretty(value)?
        };
        write_atomic(&self.path(key), &bytes)
    }

    /// Loads an item by exact key. On a versioned store (`format > 0`) this is
    /// the fail-closed DOWNGRADE guard: a record stamped with a `record_format`
    /// NEWER than this build understands is refused (as a conflict) instead of
    /// being silently misread and later rewritten without the fields it could not
    /// represent — the same rule [`Store::decode`] applies to containers.
    pub fn load(&self, key: &str) -> Result<T> {
        let p = self.path(key);
        if !p.exists() {
            return Err(Error::NoSuchRecord(key.to_string()));
        }
        let bytes = fs::read(p)?;
        if self.format > 0 {
            let v: serde_json::Value = serde_json::from_slice(&bytes)?;
            let stored = v
                .get("record_format")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            if stored > self.format {
                return Err(Error::Engine(delonix_model::Error::Conflict(format!(
                    "record '{key}' was written in format {stored}, but this delonix handles up \
                     to {} — operate it with the version that wrote it, or recreate it",
                    self.format
                ))));
            }
            return Ok(serde_json::from_value(v)?);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// `true` if an item with this key exists.
    pub fn exists(&self, key: &str) -> bool {
        self.path(key).exists()
    }

    /// The records that exist but cannot be read or decoded as `T` — what
    /// [`Self::list`] skips. See `unreadable_in`.
    pub fn unreadable(&self) -> Vec<PathBuf> {
        unreadable_in::<T>(&self.root)
    }

    /// Lists all items (filesystem order).
    pub fn list(&self) -> Result<Vec<T>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Ok(bytes) = fs::read(&path) {
                    if let Ok(v) = serde_json::from_slice::<T>(&bytes) {
                        out.push(v);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Removes the item of a key (idempotent: absence is not an error).
    pub fn remove(&self, key: &str) -> Result<()> {
        let p = self.path(key);
        if p.exists() {
            fs::remove_file(p)?;
        }
        Ok(())
    }
}

/// Same wrapping as `impl StateRepository<Container> for Store` above, generalized to
/// any `JsonStore<T>` (e.g. `JsonStore<Vm>`). `id` is ignored in `set` for the same
/// reason: `JsonStore::save` takes the key explicitly, and every real caller already
/// derives it from `value` before calling — a mismatch here is a caller bug this
/// wrapper cannot catch any better than `save` itself could.
///
/// `remove`'s idempotence (absence is not an error) is `JsonStore`'s own behavior,
/// unlike `Store::remove` above — deliberately not unified, since `delonix-vm` already
/// depends on it.
impl<T: Serialize + DeserializeOwned> delonix_model::ports::StateRepository<T> for JsonStore<T> {
    fn get(&self, id: &str) -> delonix_model::Result<T> {
        self.load(id).map_err(Into::into)
    }

    fn list(&self) -> delonix_model::Result<Vec<T>> {
        JsonStore::list(self).map_err(Into::into)
    }

    fn set(&self, id: &str, value: &T) -> delonix_model::Result<()> {
        self.save(id, value).map_err(Into::into)
    }

    fn update<F>(&self, id: &str, f: F) -> delonix_model::Result<T>
    where
        F: FnOnce(&mut T) -> bool,
    {
        JsonStore::update(self, id, f).map_err(Into::into)
    }

    fn remove(&self, id: &str) -> delonix_model::Result<()> {
        JsonStore::remove(self, id).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    /// H6: a record `list` skips is named by `unreadable`, so a destructive
    /// sweep can refuse instead of treating it as absent.
    #[test]
    fn a_record_list_skips_is_named_by_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let st = Store::open(dir.path()).unwrap();
        let mut c = Container::new("abc".into(), "n".into(), "img".into(), vec![], "64m".into());
        c.id = "abc".into();
        st.save(&c).unwrap();
        assert!(st.unreadable().is_empty());
        std::fs::write(dir.path().join("broken.json"), b"{ not json").unwrap();
        assert_eq!(st.list().unwrap().len(), 1, "list stays tolerant");
        assert_eq!(st.unreadable(), vec![dir.path().join("broken.json")]);
    }

    use super::*;
    use delonix_compute::Container;

    /// `PathLock` creates its parent directory, is exclusive while held (a second
    /// non-blocking lock on the same path cannot be taken), and releases on drop
    /// so the next acquire succeeds. This is the serialisation `stack apply`
    /// relies on (ADR-0088 A5).
    #[test]
    fn path_lock_is_exclusive_while_held_and_frees_on_drop() {
        let tmp = tempfile::tempdir().unwrap();
        // A nested path whose parent does not exist yet — acquire must create it.
        let path = tmp.path().join("stacks").join("loja").join("apply.lock");
        let guard = PathLock::acquire(&path).unwrap();
        assert!(
            path.exists(),
            "the lock file (and its parent) must be created"
        );

        // While held, a second non-blocking exclusive flock on the same file
        // must be refused.
        let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
        // SAFETY: `flock` takes an open fd and two int flags; `f` is owned and
        // stays alive for the whole call, so the fd is valid for its duration.
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(
            rc, -1,
            "a second lock must not be grantable while one is held"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EWOULDBLOCK)
        );
        drop(f);

        // After the guard drops, the path is free to lock again.
        drop(guard);
        let _again = PathLock::acquire(&path).unwrap();
    }

    #[test]
    fn store_round_trip_and_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let mut c = Container::new(
            "aaaa1111bbbb2222".to_string(),
            "web".to_string(),
            "/tmp/rootfs".to_string(),
            vec!["/bin/sh".to_string()],
            "64M".to_string(),
        );
        c.pid = Some(4242);
        c.status = delonix_model::records::Status::Running;
        store.save(&c).unwrap();

        assert_eq!(store.load("aaaa1111bbbb2222").unwrap().pid, Some(4242));
        assert_eq!(store.load("aaaa1111").unwrap().name, "web");
        assert_eq!(store.load("web").unwrap().id, "aaaa1111bbbb2222");

        assert_eq!(store.list().unwrap().len(), 1);
        store.remove("aaaa1111bbbb2222").unwrap();
        assert!(store.load("web").is_err());
    }

    /// A fresh root and the guard that removes it when the test ends, also
    /// when an assert fails.
    fn tmp_dir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        (tmp, root)
    }

    /// REGRESSION: `update` must REFUSE when it cannot take the lock, never do
    /// the read-modify-write unlocked.
    ///
    /// `acquire` used to return `Option` and both `update` methods carried on
    /// when it was `None`, commented as graceful degradation. What it actually
    /// produced was a lost update — invisible, unlike an error.
    ///
    /// The lock is made un-takeable by putting a DIRECTORY where the lock file
    /// goes: opening it for writing gives `EISDIR`. It is the one way to
    /// reproduce the failure without root and without a full filesystem.
    #[test]
    fn update_refuses_when_the_lock_cannot_be_taken() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        let c = Container::new(
            "abc123".into(),
            "web".into(),
            "img".into(),
            vec!["sh".into()],
            "64m".into(),
        );
        store.save(&c).unwrap();
        // The lock file's own path, occupied by a directory.
        fs::create_dir_all(root.join(".abc123.lock")).unwrap();

        let err = store
            .update("abc123", |c| {
                c.name = "changed".into();
                true
            })
            .expect_err("update must refuse without the lock");
        assert!(
            err.to_string().contains("lock"),
            "the error must name the lock: {err}"
        );
        // And the refusal is total: nothing was written.
        assert_eq!(store.load("abc123").unwrap().name, "web");
    }

    /// REGRESSION: a reader must NEVER observe a partially-written file.
    ///
    /// This is the half of `write_atomic`'s contract a unit test can actually
    /// prove. A bare `fs::write` TRUNCATES the target and then fills it, so a
    /// concurrent reader lands in that window and gets a short/empty file —
    /// which, for every store in this workspace, deserializes to nothing and
    /// makes the resource disappear from `ls`/`inspect` while its data stays on
    /// disk. Replacing `write_atomic`'s body with `fs::write(path, bytes)`
    /// makes this test fail.
    ///
    /// **What this test does NOT prove**: crash durability. The `fsync` of the
    /// temp and of the directory cannot be exercised without power-cycling the
    /// machine — see the live `strace` validation recorded in the session notes
    /// for evidence that `fsync(tmp)` really does precede `rename()`.
    #[test]
    fn write_atomic_never_lets_a_reader_see_a_partial_file() {
        let (_tmp, root) = tmp_dir();
        let target = root.join("state.json");

        // Two payloads of very different sizes: a truncating writer leaves the
        // file at every length in between, so a torn read is easy to catch.
        let big = vec![b'a'; 512 * 1024];
        let small = vec![b'b'; 4 * 1024];
        write_atomic(&target, &big).unwrap();

        let stop = std::sync::atomic::AtomicBool::new(false);
        let torn = std::sync::atomic::AtomicUsize::new(0);

        std::thread::scope(|sc| {
            sc.spawn(|| {
                for i in 0..200 {
                    let payload = if i % 2 == 0 { &big } else { &small };
                    write_atomic(&target, payload).unwrap();
                }
                stop.store(true, Ordering::SeqCst);
            });
            for _ in 0..3 {
                sc.spawn(|| {
                    while !stop.load(Ordering::SeqCst) {
                        if let Ok(seen) = fs::read(&target) {
                            // Every published version is one of the two whole
                            // payloads, all-'a' or all-'b'. Anything else is a
                            // read that caught a truncation in progress.
                            let ok = (seen.len() == big.len() && seen.iter().all(|&b| b == b'a'))
                                || (seen.len() == small.len() && seen.iter().all(|&b| b == b'b'));
                            if !ok {
                                torn.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                });
            }
        });

        assert_eq!(
            torn.load(Ordering::SeqCst),
            0,
            "a reader caught the file mid-write"
        );
        // And no garbage left behind: only the target, no surviving `.tmp`.
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "state.json")
            .collect();
        assert!(leftovers.is_empty(), "orphan temp files: {leftovers:?}");
    }

    /// `load` by prefix/name must keep EXACTLY the previous semantics after it
    /// stopped building a whole `Container` per record: exact id, id prefix,
    /// name, and — the one easy to break without noticing — the tie-break by
    /// MOST RECENT when a prefix matches several.
    #[test]
    fn load_resolves_id_exact_prefix_and_name_with_tie_break_by_most_recent() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();

        let mut old = Container::new(
            "abcdef111111".into(),
            "antigo".into(),
            "img".into(),
            vec!["x".into()],
            "max".into(),
        );
        old.created_unix = 1_000;
        store.save(&old).unwrap();

        let mut new = Container::new(
            "abcdef999999".into(),
            "recente".into(),
            "img".into(),
            vec!["x".into()],
            "max".into(),
        );
        new.created_unix = 2_000;
        store.save(&new).unwrap();

        // exact id
        assert_eq!(store.load("abcdef111111").unwrap().name, "antigo");
        // name
        assert_eq!(store.load("recente").unwrap().id, "abcdef999999");
        // unambiguous prefix
        assert_eq!(store.load("abcdef9").unwrap().name, "recente");
        // AMBIGUOUS prefix → the most recent wins (long-standing behaviour)
        assert_eq!(
            store.load("abcdef").unwrap().id,
            "abcdef999999",
            "an ambiguous prefix must keep resolving to the most recent"
        );
        // the returned object comes back COMPLETE, not just the index fields
        let full = store.load("recente").unwrap();
        assert_eq!(full.image, "img");
        assert_eq!(full.command, vec!["x".to_string()]);
        // nonexistent
        assert!(store.load("nao-existe").is_err_and(|e| e.is_not_found()));
    }

    /// REGRESSION (security audit): a temp file in `/tmp` must not be
    /// hijackable by another local user.
    ///
    /// The case that motivated it: `delonix-sdn::bpf` wrote the BPF object to
    /// the FIXED path `/tmp/delonix_flow.bpf.o` with `fs::write`, and that file
    /// is then loaded into the kernel by a process with `CAP_BPF`/root. Whoever
    /// pre-created the path OWNED it (in a sticky `/tmp` we cannot even unlink
    /// it) and could swap its contents before `bpftool` read it.
    ///
    /// What this test proves is the property that closes it: with the path
    /// already occupied — including by a SYMLINK, which is the redirection
    /// vector — the write never touches it. A NEW file is always born, and the
    /// symlink's victim stays intact.
    #[test]
    fn write_private_temp_does_not_write_to_a_hijacked_path() {
        use std::os::unix::fs::PermissionsExt;

        // Removed when the test ends, also when an assert fails; this test
        // used to be the one here that never removed its folder.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // The "system file" the attacker wants us to overwrite.
        let victim = root.join("ficheiro-importante");
        fs::write(&victim, b"conteudo-original").unwrap();

        // You cannot plant a symlink at the name the function WILL choose (it
        // is unique by design — and that is the other half of the defence).
        // What is proven here is the primitive it relies on, with the symlink
        // already in place: `create_new` refuses an existing path and does not
        // follow it.
        let squatted = root.join("squatted");
        std::os::unix::fs::symlink(&victim, &squatted).unwrap();
        let r = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&squatted);
        assert!(
            r.is_err(),
            "create_new must refuse an already-existing path (including a symlink)"
        );
        assert_eq!(
            fs::read(&victim).unwrap(),
            b"conteudo-original",
            "the symlink's victim was written — the redirection was not blocked"
        );

        // And the happy path: a new file, mode 0600 from creation, and each
        // call returns a DIFFERENT path (otherwise the 2nd invocation would be
        // a predictable target again).
        let a = write_private_temp("dlx-test-priv", b"aaa").unwrap();
        let b = write_private_temp("dlx-test-priv", b"bbb").unwrap();
        assert_ne!(a, b, "two consecutive stages must not share the name");
        assert_eq!(fs::read(&a).unwrap(), b"aaa");
        assert_eq!(fs::read(&b).unwrap(), b"bbb");
        for p in [&a, &b] {
            let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                mode, 0o600,
                "private temp was born with the wrong mode: {mode:o}"
            );
            let _ = fs::remove_file(p);
        }
    }

    /// REGRESSION: a secret file must be born ALREADY with the restricted mode.
    ///
    /// `fs::write` + `set_permissions` creates it under the umask and only then
    /// tightens it — a window in which another local user can open it. It is
    /// the same residual TOCTOU the kubeconfig path closed with
    /// `OpenOptions::mode`, and that the secret vault still had.
    #[test]
    fn write_atomic_mode_creates_the_file_already_restricted() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, root) = tmp_dir();
        let target = root.join("segredo.json");

        write_atomic_mode(&target, b"selado", Some(0o600)).unwrap();
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "the secret was born with the wrong mode: {mode:o}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"selado");

        // With no explicit mode, the old behaviour (umask) stays — not a change
        // for anyone who did not ask for one.
        let plain = root.join("normal.json");
        write_atomic(&plain, b"x").unwrap();
        assert!(plain.exists());

        // And neither of the two left any temp behind.
        let leftovers: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "orphan temp files: {leftovers:?}");
    }

    #[test]
    fn safe_key_neutralizes_path_traversal() {
        // `.` is an allowed character (legitimate ids/names have dots), but `/`
        // is ALWAYS replaced — so "../" never survives as a separator:
        // the result is always ONE SINGLE file name component, even if it
        // contains ".." like a substring. `PathBuf::join` only interprets ".."
        // as traversal when it is a whole component (delimited by `/`);
        // within a single component without `/`, it is just harmless text.
        assert_eq!(safe_key("../../etc/passwd"), "..-..-etc-passwd");
        assert_eq!(safe_key("a/../../b"), "a-..-..-b");
        assert!(!safe_key("../../../root/.ssh/authorized_keys").contains('/'));
        // normal ids (hex/uuid) pass through intact — no behavior regression.
        assert_eq!(safe_key("a1b2c3d4e5f6"), "a1b2c3d4e5f6");
        assert_eq!(safe_key("my-container_v1.2"), "my-container_v1.2");
    }

    #[test]
    fn store_path_traversal_never_writes_outside_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("delonix-store-test-VICTIM");
        let store = Store::open(&root).unwrap();

        // a malicious "id" coming from an unvalidated HTTP handler.
        let evil_id = format!(
            "../{}/pwned",
            outside.file_name().unwrap().to_str().unwrap()
        );
        let c = Container::new(
            evil_id.clone(),
            "x".into(),
            "img".into(),
            vec![],
            "256M".into(),
        );
        store.save(&c).unwrap();

        // the file MUST stay inside `root` — never in `outside`.
        assert!(
            !outside.exists(),
            "save with a malicious id wrote OUTSIDE the Store root"
        );
        let entries: Vec<_> = fs::read_dir(&root).unwrap().flatten().collect();
        assert_eq!(
            entries.len(),
            1,
            "there must be exactly 1 file inside the sanitized root"
        );
        assert!(
            entries[0]
                .path()
                .to_string_lossy()
                .starts_with(root.to_string_lossy().as_ref()),
            "file written outside the expected root"
        );

        // load/remove with the SAME malicious id still resolve to inside
        // the root (consistency: save/load/remove sanitize the same way).
        let loaded = store.load(&evil_id).unwrap();
        assert_eq!(
            loaded.id, evil_id,
            "the persisted content stays correct (only the on-disk PATH is sanitized)"
        );
        store.remove(&evil_id).unwrap();
        assert_eq!(fs::read_dir(&root).unwrap().flatten().count(), 0);
    }

    /// REGRESSION (downgrade guard): a versioned [`JsonStore`] stamps
    /// `record_format` on save and REFUSES on load a record written in a newer
    /// format — the protection `Store<Container>` had but VMs/tunnels/gateways
    /// lacked, so a rolled-back binary silently dropped their new fields. An
    /// UNVERSIONED store (`format == 0`) keeps the historical behaviour: no stamp,
    /// no gate.
    #[test]
    fn jsonstore_versioned_refuses_a_newer_record_and_stamps_the_format() {
        use serde::{Deserialize, Serialize};
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Rec {
            name: String,
            n: u32,
        }
        let (_tmp, root) = tmp_dir();
        let rec = Rec {
            name: "x".into(),
            n: 1,
        };

        // A newer build (format 2) writes the record; the file carries the stamp.
        let newer: JsonStore<Rec> = JsonStore::open_with_format(&root, 2).unwrap();
        newer.save("r", &rec).unwrap();
        let raw = fs::read_to_string(root.join("r.json")).unwrap();
        assert!(
            raw.contains("\"record_format\""),
            "save must stamp the format"
        );

        // An older build (format 1) REFUSES it instead of truncating it.
        let older: JsonStore<Rec> = JsonStore::open_with_format(&root, 1).unwrap();
        assert!(
            matches!(older.load("r"), Err(Error::Engine(_))),
            "a newer record must be refused as a conflict on an older build"
        );

        // The same (or newer) build loads it and ignores the injected field.
        assert_eq!(newer.load("r").unwrap(), rec);

        // An UNVERSIONED store neither stamps nor gates — legacy behaviour intact.
        let plain: JsonStore<Rec> = JsonStore::open(&root).unwrap();
        assert_eq!(plain.load("r").unwrap(), rec);
    }

    /// REGRESSION (concurrency): [`JsonStore::update`] (added to close the same
    /// gap `delonix-vm`'s `status()` had — see `update_concurrent_does_not_lose_writes`
    /// above for the `Store<Container>` sibling this mirrors) must sequence
    /// read-modify-write between threads exactly the same way — N concurrent
    /// increments through a bare `load`+mutate+`save` would lose writes;
    /// through `update`, the final count must be exactly N.
    #[test]
    fn jsonstore_update_concurrent_does_not_lose_writes() {
        let (_tmp, root) = tmp_dir();
        let store: JsonStore<u64> = JsonStore::open(&root).unwrap();
        store.save("counter", &0u64).unwrap();

        const N: usize = 24;
        std::thread::scope(|sc| {
            for _ in 0..N {
                let root = root.clone();
                sc.spawn(move || {
                    let st: JsonStore<u64> = JsonStore::open(&root).unwrap();
                    st.update("counter", |n| {
                        let cur = *n;
                        // Explicit race window between the read and the write:
                        // without a lock, guarantees the lost update.
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        *n = cur + 1;
                        true
                    })
                    .unwrap();
                });
            }
        });

        let got = store.load("counter").unwrap();
        assert_eq!(got, N as u64, "lost writes: {got} of {N}");
    }

    /// `update` on a key that doesn't exist yet propagates `NotFound`
    /// (it re-reads under the lock via `load`, it doesn't create).
    #[test]
    fn jsonstore_update_of_a_nonexistent_key_gives_not_found() {
        let (_tmp, root) = tmp_dir();
        let store: JsonStore<u64> = JsonStore::open(&root).unwrap();
        let err = store.update("ghost", |n| {
            *n += 1;
            true
        });
        assert!(err.is_err_and(|e| e.is_not_found()));
    }

    /// `f` returning `false` aborts the write — the file on disk must stay
    /// untouched (same contract as `Store::update`).
    #[test]
    fn jsonstore_update_aborts_without_writing_when_f_returns_false() {
        let (_tmp, root) = tmp_dir();
        let store: JsonStore<u64> = JsonStore::open(&root).unwrap();
        store.save("k", &10u64).unwrap();
        let v = store
            .update("k", |n| {
                *n = 999;
                false
            })
            .unwrap();
        assert_eq!(v, 999, "the returned value reflects the in-memory mutation");
        assert_eq!(
            store.load("k").unwrap(),
            10,
            "but nothing was persisted, because f returned false"
        );
    }

    #[test]
    fn jsonstore_path_traversal_also_neutralized() {
        let (_tmp, root) = tmp_dir();
        let store: JsonStore<String> = JsonStore::open(&root).unwrap();
        let evil_key = "../../../tmp/pwned-jsonstore";
        store.save(evil_key, &"conteudo".to_string()).unwrap();

        let entries: Vec<_> = fs::read_dir(&root).unwrap().flatten().collect();
        assert_eq!(
            entries.len(),
            1,
            "JsonStore must also keep everything inside the root"
        );
        assert!(store.load(evil_key).is_ok());
    }

    /// REGRESSION (ADR-0011 §3): once names are unique per NAMESPACE rather
    /// than globally, two tenants may legitimately both own `db`. The old
    /// "newest match wins" tie-break would then hand `ingress deny db` — or any
    /// `apply` naming it — whichever was created last, i.e. silently pick a
    /// tenant. It must refuse and name both instead.
    #[test]
    fn a_name_in_two_namespaces_is_refused_not_guessed() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        let mk = |id: &str, ns: &str| {
            let mut c = Container::new(
                id.to_string(),
                "db".to_string(),
                "alpine".into(),
                vec!["sh".into()],
                "0".into(),
            );
            c.namespace = ns.to_string();
            c
        };
        store.save(&mk("aaa1", "teamA")).unwrap();
        store.save(&mk("bbb2", "teamB")).unwrap();

        let err = store.load("db").unwrap_err().to_string();
        assert!(
            err.contains("teamA/db") && err.contains("teamB/db"),
            "{err}"
        );
        // The qualified form is exact, in both directions.
        assert_eq!(store.load("teamA/db").unwrap().id, "aaa1");
        assert_eq!(store.load("teamB/db").unwrap().id, "bbb2");
        // The id keeps working, and a qualified miss is NotFound, not ambiguity.
        assert_eq!(store.load("bbb2").unwrap().namespace, "teamB");
        assert!(store.load("teamC/db").is_err_and(|e| e.is_not_found()));
    }

    /// The other half of the contract: a name that is unique on the node — every
    /// node not using namespaces — must resolve exactly as it always did.
    #[test]
    fn a_unique_name_still_resolves_as_always() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        let mut c = Container::new(
            "aaa1".into(),
            "web".into(),
            "alpine".into(),
            vec!["sh".into()],
            "0".into(),
        );
        c.namespace = "teamA".into();
        store.save(&c).unwrap();
        assert_eq!(store.load("web").unwrap().id, "aaa1");
        assert_eq!(store.load("teamA/web").unwrap().id, "aaa1");
        assert!(store.load("nope").is_err_and(|e| e.is_not_found()));
    }

    /// REGRESSION (concurrency): `update` sequences read-modify-write between
    /// threads. Without the `flock`, N concurrent increments are lost (lost
    /// update) and the final total comes out < N. With the lock, it must be exactly N.
    #[test]
    fn update_concurrent_does_not_lose_writes() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        let mut c = Container::new(
            "race1".into(),
            "race1".into(),
            "img".into(),
            vec!["x".into()],
            "max".into(),
        );
        c.labels.insert("n".into(), "0".into());
        store.save(&c).unwrap();

        const N: usize = 24;
        std::thread::scope(|sc| {
            for _ in 0..N {
                let root = root.clone();
                sc.spawn(move || {
                    let st = Store::open(&root).unwrap();
                    st.update("race1", |c| {
                        let n: u64 = c.labels.get("n").unwrap().parse().unwrap();
                        // Explicit race window between the read and the write:
                        // without a lock, guarantees the lost update.
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        c.labels.insert("n".into(), (n + 1).to_string());
                        true
                    })
                    .unwrap();
                });
            }
        });

        let got: usize = store
            .load("race1")
            .unwrap()
            .labels
            .get("n")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(got, N, "lost writes: {got} of {N}");
    }

    /// REGRESSION (P2-1): `claim_name` gives mutual exclusion on a container
    /// NAME across threads/processes. The record store is keyed by id, so two
    /// `run --name X` racing would otherwise each pass the name check and write
    /// a record sharing the name. With the claim held across the critical
    /// section, at most ONE holder of a given name exists at a time.
    #[test]
    fn claim_name_serialises_same_name_across_threads() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (_tmp, root) = tmp_dir();
        let inside = AtomicUsize::new(0);
        let max_seen = AtomicUsize::new(0);
        const N: usize = 16;
        std::thread::scope(|sc| {
            for _ in 0..N {
                let (root, inside, max_seen) = (root.clone(), &inside, &max_seen);
                sc.spawn(move || {
                    let st = Store::open(&root).unwrap();
                    let _claim = st.claim_name("web").unwrap();
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    max_seen.fetch_max(now, Ordering::SeqCst);
                    // A window a competing holder of the SAME name would overlap.
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    inside.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        assert_eq!(
            max_seen.load(Ordering::SeqCst),
            1,
            "two threads held the 'web' name claim at the same time"
        );
    }

    /// REGRESSION (S15-1): the name claim uses a BOUNDED pool of lock files, not
    /// one per name. Many distinct names produce at most [`NAME_LOCK_SHARDS`]
    /// `.names-*.lock` files, and the same name always lands on the same shard.
    #[test]
    fn a_released_claim_frees_its_name_while_the_guard_lives() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let path = |st: &Store| {
            fs::read_dir(&st.root)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| p.to_string_lossy().contains(".names-"))
                .unwrap()
        };
        let claim = store.claim_name("default.web").unwrap();
        let lock = path(&store);
        assert!(FileLock::acquire_nb(&lock).unwrap().is_none());
        claim.release();
        assert!(FileLock::acquire_nb(&lock).unwrap().is_some());
        drop(claim);
    }

    #[test]
    fn an_inherited_claim_is_only_ever_a_name_lock() {
        let f = tempfile::NamedTempFile::new().unwrap();
        assert!(NameClaim::inherited(f.as_raw_fd()).is_none());
        assert!(NameClaim::inherited(0).is_none());
        assert!(NameClaim::inherited(9999).is_none());
    }

    #[test]
    fn claim_name_lock_files_are_bounded_by_a_fixed_pool() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        for i in 0..2000 {
            let _c = store.claim_name(&format!("workload-{i}")).unwrap();
        }
        let files = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".names-"))
            .count();
        assert!(
            files <= NAME_LOCK_SHARDS as usize,
            "name-lock files must be bounded by the pool: {files} > {NAME_LOCK_SHARDS}"
        );
        // Same name -> same shard: a second claim adds no new file.
        let before = files;
        let _c = store.claim_name("workload-0").unwrap();
        let after = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".names-"))
            .count();
        assert_eq!(
            after, before,
            "re-claiming a name must not create a new shard file"
        );
    }

    /// REGRESSION (S15-1): `gc_orphan_id_locks` reclaims the `.{id}.lock` of a
    /// container with no record (the id is never reused, so it is dead weight),
    /// keeps the lock of a live container, and never touches the name-claim pool
    /// or a legacy per-name lock.
    #[test]
    fn gc_orphan_id_locks_prunes_dead_and_keeps_the_rest() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        // A live container and its lock.
        let c = Container::new(
            "aaaa1111aaaa1111".into(),
            "live".into(),
            "img".into(),
            vec!["x".into()],
            "64M".into(),
        );
        store.save(&c).unwrap();
        std::fs::write(root.join(".aaaa1111aaaa1111.lock"), b"").unwrap();
        // An orphan id-lock (no record), plus files the GC must NOT touch.
        std::fs::write(root.join(".bbbb2222bbbb2222.lock"), b"").unwrap();
        std::fs::write(root.join(".names-042.lock"), b"").unwrap();
        std::fs::write(root.join(".name-web.lock"), b"").unwrap();

        let pruned = store.gc_orphan_id_locks().unwrap();
        assert_eq!(pruned, 1, "exactly the orphan id-lock");
        assert!(
            root.join(".aaaa1111aaaa1111.lock").exists(),
            "a live container's lock is kept"
        );
        assert!(
            !root.join(".bbbb2222bbbb2222.lock").exists(),
            "the orphan id-lock is reclaimed"
        );
        assert!(
            root.join(".names-042.lock").exists(),
            "the name pool is untouched"
        );
        assert!(
            root.join(".name-web.lock").exists(),
            "a legacy name lock is untouched"
        );
    }

    /// REGRESSION (P3): the DOWNGRADE guard. A record stamped with a format
    /// NEWER than this build understands is REFUSED on load (by id and by name);
    /// the current format loads; a legacy record with no stamp (format 0) is
    /// still understood, so an upgrade never orphans existing containers.
    #[test]
    fn load_refuses_a_record_written_by_a_newer_format() {
        use delonix_compute::RECORD_FORMAT;
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();

        // Current format: stamped by `new`, loads fine.
        let ok = Container::new(
            "aaaa1111aaaa1111".into(),
            "ok".into(),
            "img".into(),
            vec!["x".into()],
            "64M".into(),
        );
        assert_eq!(ok.record_format, RECORD_FORMAT);
        store.save(&ok).unwrap();
        assert_eq!(store.load("ok").unwrap().id, "aaaa1111aaaa1111");

        // A record from a NEWER engine: refused, by name and by id.
        let mut future = ok.clone();
        future.id = "bbbb2222bbbb2222".into();
        future.name = "future".into();
        future.record_format = RECORD_FORMAT + 1;
        store.save(&future).unwrap();
        let err = store.load("future").unwrap_err();
        assert!(
            err.to_string().contains("written in format"),
            "the downgrade guard must name the mismatch: {err}"
        );
        assert!(store.load("bbbb2222bbbb2222").is_err(), "refused by id too");

        // A LEGACY record with no stamp (an older engine wrote it) → 0, understood.
        let raw = std::fs::read(root.join("aaaa1111aaaa1111.json")).unwrap();
        let mut v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("record_format");
        obj.insert("id".into(), serde_json::json!("cccc3333cccc3333"));
        obj.insert("name".into(), serde_json::json!("legacy"));
        std::fs::write(
            root.join("cccc3333cccc3333.json"),
            serde_json::to_vec(&v).unwrap(),
        )
        .unwrap();
        assert_eq!(store.load("legacy").unwrap().record_format, 0);
    }

    /// A store with no lock at all, used only to prove (by reversion) that
    /// `state_repository_update_through_the_port_does_not_lose_writes`'s guarantee
    /// comes from `Store::update`'s `flock`, not from the `StateRepository` trait
    /// shape — the same proof-by-removal the concurrency test above already applies to
    /// the concrete method; this proves the same guarantee survives being reached
    /// through the port.
    struct UnlockedContainerRepository(Store);

    impl delonix_model::ports::StateRepository<Container> for UnlockedContainerRepository {
        fn get(&self, id: &str) -> delonix_model::Result<Container> {
            self.0.load(id).map_err(Into::into)
        }
        fn list(&self) -> delonix_model::Result<Vec<Container>> {
            Store::list(&self.0).map_err(Into::into)
        }
        fn set(&self, _id: &str, value: &Container) -> delonix_model::Result<()> {
            self.0.save(value).map_err(Into::into)
        }
        fn update<F>(&self, id: &str, f: F) -> delonix_model::Result<Container>
        where
            F: FnOnce(&mut Container) -> bool,
        {
            // No `FileLock` here, unlike `Store::update` — read, mutate, write,
            // with the exact same race window the real port closes.
            let mut c = self.0.load(id)?;
            if !f(&mut c) {
                return Ok(c);
            }
            self.0.save(&c)?;
            Ok(c)
        }
        fn remove(&self, id: &str) -> delonix_model::Result<()> {
            Store::remove(&self.0, id).map_err(Into::into)
        }
    }

    /// Drives `N` threads each incrementing a counter by one through `repo`'s
    /// `StateRepository::update`, generic over the port — never the concrete
    /// `Store`/`JsonStore` method — with an explicit race window (the same 2ms
    /// sleep between read and write as the existing concurrency test above).
    fn stress_update_through_the_port<R>(open: impl Fn() -> R, id: &str, n: usize)
    where
        R: delonix_model::ports::StateRepository<Container> + Send,
    {
        std::thread::scope(|sc| {
            for _ in 0..n {
                let repo = open();
                let id = id.to_string();
                sc.spawn(move || {
                    delonix_model::ports::StateRepository::update(&repo, &id, |c| {
                        let count: u64 = c.labels.get("n").unwrap().parse().unwrap();
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        c.labels.insert("n".into(), (count + 1).to_string());
                        true
                    })
                    .unwrap();
                });
            }
        });
    }

    /// The port itself preserves the flock guarantee (ADR-0044 D6) — dispatched
    /// generically through `StateRepository<Container>`, not by calling
    /// `Store::update` directly the way the test above does.
    #[test]
    fn state_repository_update_through_the_port_does_not_lose_writes() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        let mut c = Container::new(
            "race-port".into(),
            "race-port".into(),
            "img".into(),
            vec!["x".into()],
            "max".into(),
        );
        c.labels.insert("n".into(), "0".into());
        store.save(&c).unwrap();

        const N: usize = 24;
        stress_update_through_the_port(|| Store::open(&root).unwrap(), "race-port", N);

        let got: usize = store
            .load("race-port")
            .unwrap()
            .labels
            .get("n")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(got, N, "lost writes through the port: {got} of {N}");
    }

    /// REVERSION PROOF: the same stress, through a `StateRepository` impl with no
    /// lock, loses writes — confirming the guarantee above comes from `Store`'s
    /// `flock`, not from anything the trait shape itself provides.
    #[test]
    fn state_repository_without_the_underlying_lock_loses_writes() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        let mut c = Container::new(
            "race-unlocked".into(),
            "race-unlocked".into(),
            "img".into(),
            vec!["x".into()],
            "max".into(),
        );
        c.labels.insert("n".into(), "0".into());
        store.save(&c).unwrap();

        const N: usize = 24;
        stress_update_through_the_port(
            || UnlockedContainerRepository(Store::open(&root).unwrap()),
            "race-unlocked",
            N,
        );

        let got: usize = store
            .load("race-unlocked")
            .unwrap()
            .labels
            .get("n")
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            got < N,
            "expected lost writes without a lock, got all {got} of {N} \
             — the reversion proof no longer proves anything"
        );
    }

    /// REGRESSION: the `save` temporary must be unique per writer. With a
    /// fixed name (`.<id>.tmp`), concurrent writes of the SAME container
    /// interleaved in the temp and the `rename` published corrupted JSON.
    #[test]
    fn save_concurrent_never_publishes_corrupted_json() {
        let (_tmp, root) = tmp_dir();
        let store = Store::open(&root).unwrap();
        let base = Container::new(
            "race2".into(),
            "race2".into(),
            "img".into(),
            vec!["x".into()],
            "max".into(),
        );
        store.save(&base).unwrap();

        std::thread::scope(|sc| {
            for i in 0..16 {
                let root = root.clone();
                sc.spawn(move || {
                    let st = Store::open(&root).unwrap();
                    let mut c = Container::new(
                        "race2".into(),
                        format!("name-{}", "a".repeat(i * 7)), // different sizes = visible interleaving
                        "img".into(),
                        vec!["x".into()],
                        "max".into(),
                    );
                    c.labels.insert("k".into(), "v".repeat(i * 11));
                    st.save(&c).unwrap();
                    // Each read must ALWAYS see a valid JSON.
                    st.load("race2")
                        .expect("corrupted JSON published by the rename");
                });
            }
        });

        store
            .load("race2")
            .expect("the final state must be valid JSON");
    }
}
