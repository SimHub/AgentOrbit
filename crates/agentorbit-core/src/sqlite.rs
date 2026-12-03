use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// Lightweight `stat()` fingerprint of a single file or directory (`mtime` + byte size).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileStamp {
    pub mtime_nanos: u128,
    pub len: u64,
}

/// Combined `stat()` fingerprint for a SQLite database and its optional `-wal` sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DbFileStamp {
    pub db: FileStamp,
    pub wal: Option<FileStamp>,
}

/// Returns a `stat()` fingerprint for `path` without opening or reading its contents.
pub fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some(FileStamp {
        mtime_nanos,
        len: meta.len(),
    })
}

/// Returns the `-wal` sidecar path for a SQLite database path.
pub fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push("-wal");
    PathBuf::from(os)
}

/// Returns a `stat()` fingerprint covering both the main `.db` file and its `-wal` file (if any).
pub fn db_file_stamp(db_path: &Path) -> Option<DbFileStamp> {
    let db = file_stamp(db_path)?;
    let wal = file_stamp(&wal_path_for(db_path));
    Some(DbFileStamp { db, wal })
}

/// Encodes a filesystem path for use in a SQLite `file:` URI.
/// Strips Windows extended-length verbatim prefixes (`\\?\` and `\\?\UNC\`)
/// returned by `std::fs::canonicalize` so SQLite URI parsing succeeds on Windows.
fn sqlite_uri_encode(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{unc}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    let mut encoded = String::with_capacity(normalized.len() + 16);
    for ch in normalized.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            '\\' => encoded.push('/'),
            other => encoded.push(other),
        }
    }
    encoded
}

/// Opens a SQLite database strictly read-only so AgentOrbit never mutates,
/// checkpoints, or creates `-wal`/`-shm` churn against live AI coding agents.
///
/// - When no non-empty `-wal` file exists, opens with `mode=ro&immutable=1`:
///   zero `-wal`/`-shm` opens, zero file locks, zero FSEvents side effects.
/// - When an active non-empty `-wal` file exists, opens with `mode=ro` plus
///   `PRAGMA query_only = ON` so live uncommitted WAL frames remain visible
///   without ever writing or checkpointing; falls back to `immutable=1` if
///   the directory is not writable for `-shm`.
pub fn open_readonly(path: &Path) -> Option<Connection> {
    if !path.is_file() {
        return None;
    }

    let wal_has_data = file_stamp(&wal_path_for(path))
        .map(|s| s.len > 0)
        .unwrap_or(false);

    let encoded = sqlite_uri_encode(path);
    let flags =
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let conn = if !wal_has_data {
        let uri = format!("file:{encoded}?mode=ro&immutable=1");
        Connection::open_with_flags(&uri, flags).ok()?
    } else {
        let uri_ro = format!("file:{encoded}?mode=ro");
        match Connection::open_with_flags(&uri_ro, flags) {
            Ok(c) => c,
            Err(_) => {
                let uri_imm = format!("file:{encoded}?mode=ro&immutable=1");
                Connection::open_with_flags(&uri_imm, flags).ok()?
            }
        }
    };

    let _ = conn.busy_timeout(Duration::from_millis(150));
    let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;");
    Some(conn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("agentorbit_sqlite_{name}_{nanos}.db"))
    }

    #[test]
    fn open_readonly_uses_immutable_when_no_wal_and_blocks_writes() {
        let db_path = temp_db_path("immutable");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, val TEXT)", [])
                .unwrap();
            conn.execute("INSERT INTO items VALUES (1, 'hello')", [])
                .unwrap();
        }

        let ro = open_readonly(&db_path).expect("should open read-only");
        let val: String = ro
            .query_row("SELECT val FROM items WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(val, "hello");
        assert!(ro
            .execute("INSERT INTO items VALUES (2, 'nope')", [])
            .is_err());

        // No -wal or -shm files should be created when reading a non-WAL db.
        assert!(!wal_path_for(&db_path).exists());
        let shm_path = PathBuf::from(format!("{}-shm", db_path.display()));
        assert!(!shm_path.exists());

        let _ = fs::remove_file(&db_path);
    }

    #[test]
    fn db_file_stamp_detects_wal_changes() {
        let db_path = temp_db_path("wal_stamp");
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute("CREATE TABLE t (x INTEGER)", []).unwrap();
        conn.execute("INSERT INTO t VALUES (1)", []).unwrap();

        let stamp1 = db_file_stamp(&db_path).expect("stamp1");
        conn.execute("INSERT INTO t VALUES (2)", []).unwrap();
        let stamp2 = db_file_stamp(&db_path).expect("stamp2");
        assert_ne!(stamp1, stamp2);

        let ro = open_readonly(&db_path).expect("read active WAL");
        let count: i64 = ro
            .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);

        drop(ro);
        drop(conn);
        let _ = fs::remove_file(&db_path);
        let _ = fs::remove_file(wal_path_for(&db_path));
        let _ = fs::remove_file(format!("{}-shm", db_path.display()));
    }

    #[test]
    fn sqlite_uri_encode_strips_windows_verbatim_prefix() {
        assert_eq!(
            sqlite_uri_encode(Path::new(r"\\?\C:\Users\dev\my db#1.sqlite")),
            "C:/Users/dev/my db%231.sqlite"
        );
        assert_eq!(
            sqlite_uri_encode(Path::new(r"\\?\UNC\server\share\state.db")),
            "//server/share/state.db"
        );
    }
}
