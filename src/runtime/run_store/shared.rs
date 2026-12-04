//! Shared immutable transaction journal with disposable host-local SQLite views.

use rusqlite::{Connection, Transaction, TransactionBehavior, params_from_iter};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
};

use super::{RunStore, RunStoreError, attempts::invalid};
use crate::core::{
    canonical::{CanonicalValue, MAX_SAFE_INTEGER},
    durable::{DURABLE_RECORD_VERSION, DurableChange, DurableRecord, DurableRow},
};
use crate::runtime::publication::{self, PublicationError};

const JOURNAL: &str = "journal";
const WRITER_CLAIM: &str = ".shared-writer.active";

// BeeGFS advisory locks can be client-local. Its metadata server arbitrates
// mkdir across clients. A crash leaves the claim for an operator to clear once
// the previous coordinator has stopped.
#[derive(Debug)]
struct WriterClaim(PathBuf);

impl WriterClaim {
    fn acquire(root: &Path) -> Result<Self, RunStoreError> {
        let path = root.join(WRITER_CLAIM);
        match fs::create_dir(&path) {
            Ok(()) => Ok(Self(path)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(RunStoreError::SharedWriterClaimed(path))
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for WriterClaim {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.0);
    }
}

fn needs_writer_claim(root: &Path) -> io::Result<bool> {
    #[cfg(target_os = "linux")]
    {
        const BEEGFS_SUPER_MAGIC: u32 = 0x19830326;
        let directory = crate::runtime::platform_fs::open_directory(root)?;
        let kind = rustix::fs::fstatfs(&directory)
            .map_err(io::Error::from)?
            .f_type;
        Ok(kind as u32 == BEEGFS_SUPER_MAGIC)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = root;
        Ok(false)
    }
}

#[derive(Debug)]
pub(super) struct SharedJournal {
    directory: PathBuf,
    next: u64,
    previous: Option<String>,
    failed: bool,
    // Reconnected stores retain scratch and ownership.
    _scratch: tempfile::TempDir,
    coordinator: Arc<()>,
    writer_claim: Option<WriterClaim>,
    _writer: File,
}

pub(crate) fn is_shared(root: &Path) -> bool {
    fs::symlink_metadata(root.join(JOURNAL)).is_ok()
}

impl RunStore {
    /// Opens a shared run with exactly one coordinator and a fresh local view.
    /// Shared storage must support locking, file synchronization, directory
    /// synchronization on Unix, and atomic rename. BeeGFS also uses a durable
    /// writer claim to exclude other clients when advisory locks are local.
    pub fn open_shared(root: &Path) -> Result<Self, RunStoreError> {
        Self::open_shared_mode(root, true)
    }

    pub(super) fn open_shared_mode(root: &Path, create: bool) -> Result<Self, RunStoreError> {
        if !root.is_absolute()
            || !crate::runtime::platform_fs::is_real_directory(&fs::symlink_metadata(root)?)
        {
            return Err(RunStoreError::UnsafePath(root.to_owned()));
        }
        if root.join("run.sqlite3").exists() || crate::runtime::archive::is_collection(root) {
            return Err(invalid(
                "shared storage requires a new run, not an existing SQLite run or archive collection",
            ));
        }
        let root = fs::canonicalize(root)?;
        let writer = crate::runtime::platform_fs::open_regular(
            &root.join(".shared-writer.lock"),
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false),
        )?;
        match writer.try_lock() {
            Ok(()) => (),
            Err(std::fs::TryLockError::WouldBlock) => return Err(RunStoreError::Busy),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
        crate::runtime::durability::sync_all(&writer)?;
        let directory = root.join(JOURNAL);
        if create {
            match fs::create_dir(&directory) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error.into()),
            }
        }
        real_directory(&directory)?;
        let writer_claim = needs_writer_claim(&root)?
            .then(|| WriterClaim::acquire(&root))
            .transpose()?;
        crate::runtime::platform_fs::complete_namespace_change(&root)?;
        // A crashed publisher may have installed a complete record without
        // synchronizing its parent. Settle that namespace before reusing it.
        crate::runtime::platform_fs::complete_namespace_change(&directory)?;
        let scratch = tempfile::Builder::new()
            .prefix("metewand-coordination-")
            .tempdir()?;
        let mut store = Self::open_fresh(&fs::canonicalize(scratch.path())?)?;
        if store.root().starts_with(&root) {
            return Err(invalid(
                "shared runs require TMPDIR outside the durable run home",
            ));
        }
        let (next, previous) = replay(&directory, &mut store.connection)?;
        let mut journal = SharedJournal {
            directory,
            next,
            previous,
            failed: false,
            _scratch: scratch,
            coordinator: Arc::new(()),
            writer_claim,
            _writer: writer,
        };
        if journal.next == 0 {
            if !create {
                return Err(invalid("recovery requires an initialized shared run"));
            }
            // Only initialization infrastructure may precede the first commit.
            // Existing run data must never be detached from its lost history.
            for entry in fs::read_dir(&root)? {
                let name = entry?.file_name();
                if name == WRITER_CLAIM && journal.writer_claim.is_some() {
                    continue;
                }
                if name != JOURNAL && name != ".shared-writer.lock" {
                    return Err(invalid(
                        "populated shared run has no committed initialization record",
                    ));
                }
            }
            journal.publish(Vec::new())?;
        }
        install_capture(&store.connection)?;
        store.root = root;
        store.shared = Some(Arc::new(Mutex::new(journal)));
        Ok(store)
    }

    pub(super) fn publish_prepared_directory(
        &self,
        stage: &Path,
        destination: &Path,
    ) -> Result<(), PublicationError> {
        publication::publish_prepared_directory_with(stage, destination, |source, target| {
            let journal = self.lock_journal().map_err(io::Error::other)?;
            rename_directory(journal.as_deref(), source, target)
        })
    }

    pub(super) fn lock_journal(
        &self,
    ) -> Result<Option<MutexGuard<'_, SharedJournal>>, RunStoreError> {
        self.shared.as_deref().map(SharedJournal::lock).transpose()
    }

    pub(super) fn transaction(&mut self) -> Result<StoreTransaction<'_>, RunStoreError> {
        // Shared writers must wait for durable publication before opening a
        // SQLite write transaction. The filesystem can take longer than the
        // SQLite busy timeout even when every writer is in this process.
        let shared = self
            .shared
            .as_deref()
            .map(SharedJournal::lock)
            .transpose()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Ok(StoreTransaction { tx, shared })
    }
}

pub(super) struct StoreTransaction<'a> {
    tx: Transaction<'a>,
    shared: Option<MutexGuard<'a, SharedJournal>>,
}

impl<'a> Deref for StoreTransaction<'a> {
    type Target = Transaction<'a>;
    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

impl StoreTransaction<'_> {
    pub(super) fn coordinator(&self) -> Option<Weak<()>> {
        self.shared
            .as_ref()
            .map(|journal| Arc::downgrade(&journal.coordinator))
    }

    pub(super) fn rename_directory(&self, source: &Path, destination: &Path) -> io::Result<()> {
        rename_directory(self.shared.as_deref(), source, destination)
    }

    pub fn commit(mut self) -> Result<(), RunStoreError> {
        let Some(journal) = self.shared.as_mut() else {
            return Ok(self.tx.commit()?);
        };
        let texts = self.tx.prepare("SELECT collection,before_json,after_json FROM temp.durable_changes ORDER BY sequence")?
            .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?)))?
            .collect::<Result<Vec<_>,_>>()?;
        let changes = texts
            .into_iter()
            .map(|(collection, before, after)| {
                let parse = |s: Option<String>| -> Result<Option<DurableRow>, RunStoreError> {
                    s.map(|s| {
                        serde_json::from_str(&s)
                            .map_err(|_| invalid("invalid captured coordination record"))
                    })
                    .transpose()
                };
                Ok(DurableChange {
                    collection,
                    before: parse(before)?,
                    after: parse(after)?,
                })
            })
            .collect::<Result<Vec<_>, RunStoreError>>()?;
        // Check deferred constraints before publication makes this transaction
        // authoritative. The local commit may then fail without revoking it.
        if self.tx.prepare("PRAGMA foreign_key_check")?.exists([])? {
            return Err(invalid("coordination transaction violates foreign keys"));
        }
        self.tx.execute("DELETE FROM temp.durable_changes", [])?;
        if !changes.is_empty()
            && let Err(error) = journal.publish(changes)
        {
            journal.failed = true;
            return Err(error);
        }
        #[cfg(test)]
        crate::runtime::fault_injection::hit("shared.local_commit.before");
        if let Err(error) = self.tx.commit() {
            journal.failed = true;
            return Err(error.into());
        }
        #[cfg(test)]
        crate::runtime::fault_injection::hit("shared.local_commit.after");
        Ok(())
    }
}

fn rename_directory(
    _shared: Option<&SharedJournal>,
    source: &Path,
    destination: &Path,
) -> io::Result<()> {
    match publication::rename_no_replace(source, destination) {
        #[cfg(unix)]
        Err(error)
            if _shared.is_some_and(|journal| journal.writer_claim.is_some())
                && publication::no_replace_unsupported(&error) =>
        {
            rename_directory_under_lock(source, destination)
        }
        result => result,
    }
}

impl SharedJournal {
    fn lock(journal: &Mutex<Self>) -> Result<MutexGuard<'_, Self>, RunStoreError> {
        let journal = journal
            .lock()
            .map_err(|_| invalid("shared journal lock was poisoned"))?;
        if journal.failed {
            return Err(invalid(
                "shared publication failed; reopen the run to reconstruct local state",
            ));
        }
        Ok(journal)
    }

    fn publish(&mut self, changes: Vec<DurableChange>) -> Result<(), RunStoreError> {
        if self.next > MAX_SAFE_INTEGER {
            return Err(invalid("shared journal sequence exhausted"));
        }
        let record = DurableRecord {
            schema_version: DURABLE_RECORD_VERSION,
            sequence: self.next,
            previous_sha256: self.previous.clone(),
            changes,
        };
        let bytes =
            CanonicalValue::try_from(serde_json::to_value(record).expect("durable record"))?
                .to_canonical_bytes()?;
        let stage = publication::stage_synced_file(&self.directory, ".pending-", &bytes)?;
        let destination = self.directory.join(filename(self.next, &digest(&bytes)));
        #[cfg(test)]
        crate::runtime::fault_injection::hit("shared.publish.before");
        if self.writer_claim.is_some() {
            publication::publish_file_no_replace(&stage, &destination)?;
        } else {
            publication::rename_no_replace(&stage, &destination)?;
        }
        crate::runtime::platform_fs::complete_namespace_change(&self.directory)?;
        #[cfg(test)]
        crate::runtime::fault_injection::hit("shared.publish.after");
        self.previous = Some(digest(&bytes));
        self.next += 1;
        Ok(())
    }
}

#[cfg(unix)]
fn rename_directory_under_lock(source: &Path, destination: &Path) -> io::Result<()> {
    // symlink_metadata detects dangling symlinks as well as empty directories,
    // both of which ordinary rename may otherwise replace.
    match fs::symlink_metadata(destination) {
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error),
    }
    #[cfg(test)]
    crate::runtime::fault_injection::hit("rename.before");
    fs::rename(source, destination)?;
    #[cfg(test)]
    crate::runtime::fault_injection::hit("rename.after");
    Ok(())
}

pub(super) fn install_capture(db: &Connection) -> Result<(), RunStoreError> {
    db.execute_batch("CREATE TEMP TABLE durable_changes (sequence INTEGER PRIMARY KEY, collection TEXT NOT NULL, before_json TEXT, after_json TEXT);")?;
    for (name, columns) in collections(db)? {
        let row = |prefix: &str| {
            let fields = columns
                .iter()
                .map(|c| format!("'{c}', CAST({prefix}.{c} AS TEXT)"))
                .collect::<Vec<_>>()
                .join(",");
            format!("json_object({fields})")
        };
        for (operation, before, after) in [
            ("INSERT", "NULL".to_owned(), row("NEW")),
            ("UPDATE", row("OLD"), row("NEW")),
            ("DELETE", row("OLD"), "NULL".to_owned()),
        ] {
            db.execute_batch(&format!("CREATE TEMP TRIGGER durable_{name}_{operation} AFTER {operation} ON main.{name} BEGIN INSERT INTO durable_changes(collection,before_json,after_json) VALUES ('{name}',{before},{after}); END;"))?;
        }
    }
    Ok(())
}

// Only tables in the exact supported coordination layout can be captured or
// replayed. Journal bytes never supply executable SQL or schema definitions.
fn collections(db: &Connection) -> Result<BTreeMap<String, Vec<String>>, RunStoreError> {
    let names = db.prepare("SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([], |r| r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
    names
        .into_iter()
        .map(|name| {
            let columns = db
                .prepare(&format!("PRAGMA table_info({name})"))?
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok((name, columns))
        })
        .collect()
}

/// Builds a private view for read-only inspection without touching shared files.
pub(super) fn read_shared(root: &Path, db: &mut Connection) -> Result<(), RunStoreError> {
    db.execute_batch(super::FRESH_RUN_STORE_SCHEMA_SQL)?;
    db.pragma_update(None, "foreign_keys", true)?;
    let (next, _) = replay(&root.join(JOURNAL), db)?;
    if next == 0 {
        return Err(invalid("shared run has no committed initialization record"));
    }
    Ok(())
}

fn replay(directory: &Path, db: &mut Connection) -> Result<(u64, Option<String>), RunStoreError> {
    real_directory(directory)?;
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|s| s.starts_with(".pending-")) {
            continue;
        }
        paths.push(entry.path());
    }
    paths.sort();
    let collections = collections(db)?
        .into_iter()
        .map(|(name, columns)| {
            let statements = ReplayCollection::new(db, &name, columns)?;
            Ok((name, statements))
        })
        .collect::<Result<BTreeMap<_, _>, RunStoreError>>()?;
    // Lifecycle triggers govern new execution. Replay checks before-images,
    // strict row constraints, and foreign keys at every original commit boundary.
    let triggers = db
        .prepare("SELECT name,sql FROM sqlite_schema WHERE type='trigger' ORDER BY name")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (name, _) in &triggers {
        db.execute_batch(&format!("DROP TRIGGER {name}"))?;
    }
    let mut previous = None;
    let mut next = 0;
    for path in paths {
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&format!("{next:020}-")))
        {
            return Err(invalid(
                "shared journal has a gap or unexpected committed entry",
            ));
        }
        let mut file =
            crate::runtime::platform_fs::open_regular(&path, OpenOptions::new().read(true))?;
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes)?;
        if path.file_name() != Some(std::ffi::OsStr::new(&filename(next, &digest(&bytes)))) {
            return Err(invalid(
                "shared record content hash differs from its filename",
            ));
        }
        let canonical = CanonicalValue::from_slice(&bytes)?;
        if canonical.to_canonical_bytes()? != bytes {
            return Err(invalid("shared record is not canonical JSON"));
        }
        let record: DurableRecord = serde_json::from_value(canonical.as_json().clone())
            .map_err(|_| invalid("invalid shared transaction record"))?;
        if record.schema_version != DURABLE_RECORD_VERSION {
            return Err(invalid("unsupported shared record version"));
        }
        if record.sequence != next
            || record.previous_sha256 != previous
            || (next == 0 && !record.changes.is_empty())
        {
            return Err(invalid(
                "shared journal sequence or predecessor hash differs",
            ));
        }
        let tx = db.transaction()?;
        tx.pragma_update(None, "defer_foreign_keys", true)?;
        for change in &record.changes {
            apply(&tx, &collections, change)?;
        }
        tx.commit()?;
        previous = Some(digest(&bytes));
        next += 1;
    }
    for (_, sql) in triggers {
        db.execute_batch(&sql)?;
    }
    super::durable::verify_schema(db)?;
    Ok((next, previous))
}

struct ReplayCollection {
    columns: Vec<String>,
    delete: String,
    insert: String,
    verify: String,
}

impl ReplayCollection {
    fn new(db: &Connection, table: &str, columns: Vec<String>) -> Result<Self, RunStoreError> {
        let keys = db
            .prepare("SELECT cid FROM pragma_table_info(?) WHERE pk > 0 ORDER BY pk")?
            .query_map([table], |row| row.get::<_, u32>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if keys.is_empty() {
            return Err(invalid("shared collection has no primary key"));
        }

        // Bare key columns let SQLite seek the primary key. Compare every
        // persisted field as text to catch affinity conversions and mismatches,
        // including changes to the key's original spelling.
        let predicate = keys
            .iter()
            .map(|&i| format!("{} IS ?{}", columns[i as usize], i + 1))
            .chain(
                columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| format!("CAST({c} AS TEXT) IS ?{}", i + 1)),
            )
            .collect::<Vec<_>>()
            .join(" AND ");
        let placeholders = (1..=columns.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(",");
        Ok(Self {
            delete: format!("DELETE FROM {table} WHERE {predicate}"),
            insert: format!(
                "INSERT INTO {table} ({}) VALUES ({placeholders})",
                columns.join(",")
            ),
            verify: format!("SELECT 1 FROM {table} WHERE {predicate}"),
            columns,
        })
    }
}

fn apply(
    tx: &Transaction<'_>,
    collections: &BTreeMap<String, ReplayCollection>,
    change: &DurableChange,
) -> Result<(), RunStoreError> {
    let collection = collections
        .get(&change.collection)
        .ok_or_else(|| invalid("unknown shared record collection"))?;
    let columns = &collection.columns;
    let validate = |row: &DurableRow| {
        row.len() == columns.len() && columns.iter().all(|c| row.contains_key(c))
    };
    if change.before.as_ref().is_some_and(|r| !validate(r))
        || change.after.as_ref().is_some_and(|r| !validate(r))
        || (change.before.is_none() && change.after.is_none())
    {
        return Err(invalid(
            "shared row fields differ from the versioned contract",
        ));
    }
    if let Some(before) = &change.before {
        let count = tx
            .prepare_cached(&collection.delete)?
            .execute(params_from_iter(columns.iter().map(|c| &before[c])))?;
        if count != 1 {
            return Err(invalid(
                "shared record before-image differs from committed state",
            ));
        }
    }
    if let Some(after) = &change.after {
        tx.prepare_cached(&collection.insert)?
            .execute(params_from_iter(columns.iter().map(|c| &after[c])))?;
        let exact = tx
            .prepare_cached(&collection.verify)?
            .exists(params_from_iter(columns.iter().map(|c| &after[c])))?;
        if !exact {
            return Err(invalid(
                "shared record after-image changes under storage normalization",
            ));
        }
    }
    Ok(())
}

fn real_directory(path: &Path) -> Result<(), RunStoreError> {
    if !crate::runtime::platform_fs::is_real_directory(&fs::symlink_metadata(path)?) {
        return Err(RunStoreError::UnsafePath(path.to_owned()));
    }
    Ok(())
}

fn filename(sequence: u64, digest: &str) -> String {
    format!("{sequence:020}-{digest}.json")
}
fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests;
