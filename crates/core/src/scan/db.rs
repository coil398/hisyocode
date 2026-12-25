use super::*;

pub(crate) struct ScanDb {
    pub(super) conn: rusqlite::Connection,
    pub(super) _snapshot: Option<Arc<ScanDbSnapshot>>,
}

impl std::ops::Deref for ScanDb {
    type Target = rusqlite::Connection;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

pub(super) struct ScanDbSnapshot(pub(super) PathBuf);

impl Drop for ScanDbSnapshot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static SCAN_DB_CACHE: Mutex<ScanDbCache> = Mutex::new(ScanDbCache(VecDeque::new()));

fn scan_db_cache() -> Option<&'static Mutex<ScanDbCache>> {
    static CLEANUP_REGISTERED: OnceLock<bool> = OnceLock::new();
    // Rust statics do not run Drop. Release the cache on normal process exit too.
    extern "C" fn cleanup() {
        if let Ok(mut cache) = SCAN_DB_CACHE.try_lock() {
            cache.0.clear();
        }
    }
    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::ffi::c_int;
    }
    (*CLEANUP_REGISTERED.get_or_init(|| unsafe { atexit(cleanup) == 0 })).then_some(&SCAN_DB_CACHE)
}

pub(crate) fn open_scan_db(path: &Path) -> rusqlite::Result<ScanDb> {
    use rusqlite::{Connection, OpenFlags};
    if is_unc_scan_db(path) {
        static CLEANED_STALE: OnceLock<()> = OnceLock::new();
        CLEANED_STALE.get_or_init(|| clean_stale_scan_snapshots(&std::env::temp_dir(), crate::sys::pid_state));
        // UNC のロックを避け、チェックポイント前の WAL も手元で読む。
        let cache = scan_db_cache();
        let snapshot = match cache {
            Some(cache) => cache.lock().unwrap().snapshot(path),
            None => ScanDbCache::default().snapshot(path),
        }.map_err(|error| {
            rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
                Some(format!("SQLite の一時コピーを作れません: {error}")),
            )
        })?;
        return match Connection::open_with_flags(snapshot.0.join("scan.db"), OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(conn) => Ok(ScanDb { conn, _snapshot: Some(snapshot) }),
            Err(error) => {
                if let Some(cache) = cache {
                    cache.lock().unwrap().0.retain(|entry| !Arc::ptr_eq(&entry.snapshot, &snapshot));
                }
                Err(error)
            }
        };
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    Ok(ScanDb { conn, _snapshot: None })
}

pub(super) fn is_unc_scan_db(path: &Path) -> bool {
    let path = path.to_string_lossy();
    let network = path.strip_prefix(r"\\?\UNC\")
        .or_else(|| path.strip_prefix(r"\\"))
        .or_else(|| path.strip_prefix("//"));
    network.and_then(|path| path.split_once(['\\', '/']))
        .is_some_and(|(server, share)| !matches!(server, "" | "." | "?") && !share.is_empty())
}

pub(crate) fn wal_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push("-wal");
    name.into()
}

#[derive(PartialEq, Eq)]
pub(super) struct ScanDbFileStamp {
    pub(super) len: u64,
    pub(super) modified: SystemTime,
    #[cfg(windows)]
    pub(super) created: u64,
    #[cfg(unix)]
    pub(super) identity: (u64, u64, i64, i64),
}

impl ScanDbFileStamp {
    pub(super) fn read(path: &Path) -> std::io::Result<Self> {
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path)?;
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
            #[cfg(windows)]
            created: meta.creation_time(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }
}

#[derive(PartialEq, Eq)]
pub(super) struct ScanDbStamp {
    pub(super) db: ScanDbFileStamp,
    pub(super) wal: Option<ScanDbFileStamp>,
}

impl ScanDbStamp {
    pub(super) fn read(path: &Path) -> std::io::Result<Self> {
        let db = ScanDbFileStamp::read(path)?;
        let wal = match ScanDbFileStamp::read(&wal_path(path)) {
            Ok(stamp) => Some(stamp),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self { db, wal })
    }

    pub(super) fn bytes(&self) -> u64 {
        self.db.len.saturating_add(self.wal.as_ref().map_or(0, |wal| wal.len))
    }
}

pub(super) struct ScanDbCacheEntry {
    pub(super) path: PathBuf,
    pub(super) stamp: ScanDbStamp,
    pub(super) snapshot: Arc<ScanDbSnapshot>,
}

#[derive(Default)]
pub(super) struct ScanDbCache(pub(super) VecDeque<ScanDbCacheEntry>);

impl ScanDbCache {
    pub(super) fn snapshot(&mut self, path: &Path) -> std::io::Result<Arc<ScanDbSnapshot>> {
        const MAX_ENTRIES: usize = 16;
        const MAX_BYTES: u64 = 512 * 1024 * 1024;

        let Ok(canonical) = path.canonicalize() else {
            return copy_scan_db(path, ScanDbStamp::read(path)?).map(|(_, snapshot)| Arc::new(snapshot));
        };
        let stamp = ScanDbStamp::read(&canonical)?;
        if let Some(index) = self.0.iter().position(|entry| entry.path == canonical) {
            let entry = self.0.remove(index).unwrap();
            if entry.stamp == stamp {
                let snapshot = Arc::clone(&entry.snapshot);
                self.0.push_back(entry);
                return Ok(snapshot);
            }
        }

        let started = Instant::now();
        let (stamp, snapshot) = copy_scan_db(&canonical, stamp)?;
        let bytes = stamp.bytes();
        crate::dlog::kv("scan.db-snapshot", &[
            ("bytes", &bytes.to_string()),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        let snapshot = Arc::new(snapshot);
        if bytes <= MAX_BYTES {
            while self.0.len() >= MAX_ENTRIES
                || self.0.iter().map(|entry| entry.stamp.bytes()).sum::<u64>() > MAX_BYTES - bytes
            {
                self.0.pop_front();
            }
            self.0.push_back(ScanDbCacheEntry { path: canonical, stamp, snapshot: Arc::clone(&snapshot) });
        }
        Ok(snapshot)
    }
}

pub(super) fn clean_stale_scan_snapshots(temp: &Path, mut pid_state: impl FnMut(u32) -> PidState) {
    let entries = match fs::read_dir(temp) {
        Ok(entries) => entries,
        Err(error) => {
            crate::dlog::err("scan.db-snapshot.cleanup", &error.to_string());
            return;
        }
    };
    let current = std::process::id();
    let mut states = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((pid, serial)) = name.strip_prefix("hisyocode-scan-")
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        let (Ok(pid), Ok(serial)) = (pid.parse::<u32>(), serial.parse::<u64>()) else { continue };
        if pid != 0 && pid != current && name == format!("hisyocode-scan-{pid}-{serial}")
            && entry.file_type().is_ok_and(|kind| kind.is_dir())
            && *states.entry(pid).or_insert_with(|| pid_state(pid)) == PidState::Dead
        {
            if let Err(error) = fs::remove_dir_all(entry.path()) {
                crate::dlog::err("scan.db-snapshot.cleanup", &format!("pid={pid} {error}"));
            }
        }
    }
}

pub(super) fn copy_scan_db(path: &Path, mut before: ScanDbStamp) -> std::io::Result<(ScanDbStamp, ScanDbSnapshot)> {
    use std::io::{Error, ErrorKind};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let temp = std::env::temp_dir();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    let dir = loop {
        let serial = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = temp.join(format!("hisyocode-scan-{}-{serial}", std::process::id()));
        match builder.create(&dir) {
            Ok(()) => break dir,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let snapshot = ScanDbSnapshot(dir);
    let target = snapshot.0.join("scan.db");
    let source_wal = wal_path(path);
    let target_wal = wal_path(&target);
    let copy = |from: &Path, to: &Path| -> std::io::Result<u64> {
        let mut source = fs::File::open(from)?;
        std::io::copy(&mut source, &mut fs::File::create(to)?)
    };
    for _ in 0..2 {
        copy(path, &target)?;
        if before.wal.is_some() {
            match copy(&source_wal, &target_wal) {
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    before = ScanDbStamp::read(path)?;
                    continue;
                }
                Err(error) => return Err(error),
            }
        } else if target_wal.exists() {
            fs::remove_file(&target_wal)?;
        }
        let after = ScanDbStamp::read(path)?;
        if before == after {
            return Ok((after, snapshot));
        }
        before = after;
    }
    Err(Error::new(ErrorKind::WouldBlock, "コピー中に SQLite が更新されました"))
}

fn col_idx(cols: &[String], names: &[&str]) -> Option<usize> {
    cols.iter()
        .position(|c| names.iter().any(|n| c.eq_ignore_ascii_case(n)))
}

pub(super) fn sql_str(row: &rusqlite::Row<'_>, cols: &[String], names: &[&str]) -> Option<String> {
    let i = col_idx(cols, names)?;
    row.get::<_, Option<String>>(i).ok().flatten().filter(|s| !s.is_empty())
}

pub(super) fn sql_i64(row: &rusqlite::Row<'_>, cols: &[String], names: &[&str]) -> Option<i64> {
    let i = col_idx(cols, names)?;
    row.get::<_, Option<i64>>(i).ok().flatten()
}

pub(super) fn sql_time(row: &rusqlite::Row<'_>, cols: &[String], names: &[&str]) -> Option<u64> {
    if let Some(n) = sql_i64(row, cols, names) {
        let u = n.max(0) as u64;
        return Some(if u < 1_000_000_000_000 { u * 1000 } else { u });
    }
    sql_str(row, cols, names).and_then(|s| datetime_ms(&s))
}
