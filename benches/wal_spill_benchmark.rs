//! A write transaction that spills the same pages to the WAL many times.
//!
//! When the page cache is full, the pager writes dirty pages to the WAL: it
//! spills them. A DELETE that changes an index in random order changes a page
//! again after the page spilled, so the same page spills many times. These
//! benchmarks show the cost of such a transaction and of the WAL that it
//! leaves:
//!
//!   - delete_with_repeated_spills : `DELETE FROM t WHERE id % 2 = 0`,
//!     including the commit, with a page cache of 200 pages.
//!   - open_after_repeated_spills  : opening a copy of the database and of the
//!     WAL that this DELETE left, and one point query. WAL recovery reads and
//!     checks each frame of the WAL.
//!
//! The table has an INTEGER PRIMARY KEY and an index on a text column whose
//! order is not the order of the rowids. The table and the index have about
//! 500 pages each. Each measurement uses a new WAL database on `MemoryIO`,
//! made from a copy of prepared files. The setup is not measured.
//!
//! Run:  cargo bench -p turso_benches --bench wal_spill_benchmark

use divan::{black_box, Bencher};
use mimalloc::MiMalloc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use turso_core::{
    Buffer, Completion, ConnectOpts, Connection, Database, MemoryIO, OpenFlags, SessionRole,
    Statement, StepResult, IO,
};
use turso_sqlite::SqliteDialect;

#[global_allocator]
static ALLOC: MiMalloc = MiMalloc;

#[cfg(not(feature = "codspeed"))]
fn main() {
    divan::Divan::default().sample_count(20).main();
}

#[cfg(feature = "codspeed")]
fn main() {
    divan::main();
}

/// Number of rows in `t`.
const ROWS: i64 = 20_000;
/// The smallest page cache that `PRAGMA cache_size` accepts, in pages.
const CACHE_PAGES: i64 = 200;
const PAGE_SIZE: usize = 4096;
const WAL_HEADER_SIZE: usize = 32;
const WAL_FRAME_HEADER_SIZE: usize = 24;

/// Each database gets its own file name, because a file name that is open
/// already gives the open Database again.
static NEXT_DB: AtomicUsize = AtomicUsize::new(0);

#[turso_macros::divan_bench_single_call]
fn delete_with_repeated_spills(bencher: Bencher) {
    // Make sure that the DELETE does what the benchmark says before measuring.
    let mut fixture = DeleteFixture::new();
    drain(&fixture.db, &mut fixture.delete);
    assert_eq!(
        query_i64(&fixture.db, &fixture.conn, "SELECT count(*) FROM t"),
        ROWS / 2
    );
    // The DELETE changed more pages than the cache holds, so it spilled.
    let wal_frames = frame_count(&fixture.files.read_wal());
    assert!(
        wal_frames > CACHE_PAGES as usize,
        "the DELETE wrote {wal_frames} frames"
    );

    bencher
        .with_inputs(DeleteFixture::new)
        .bench_local_values(|mut fixture| {
            drain(black_box(&fixture.db), black_box(&mut fixture.delete));
            fixture
        });
}

#[turso_macros::divan_bench_single_call]
fn open_after_repeated_spills(bencher: Bencher) {
    let image = &*SPILLED_IMAGE;
    // Make sure that WAL recovery accepts the DELETE before measuring.
    let (db, conn) = MemoryFiles::new(&image.db, &image.wal).open();
    assert_eq!(query_i64(&db, &conn, "SELECT count(*) FROM t"), ROWS / 2);

    bencher
        .with_inputs(|| MemoryFiles::new(&image.db, &image.wal))
        .bench_local_values(|files| {
            let (db, conn) = files.open();
            black_box(query_i64(&db, &conn, "SELECT id FROM t WHERE id = 1"));
            (files, db, conn)
        });
}

/// A database whose DELETE is prepared.
struct DeleteFixture {
    files: MemoryFiles,
    db: Arc<Database>,
    conn: Arc<Connection>,
    delete: Statement,
}

impl DeleteFixture {
    fn new() -> Self {
        let files = MemoryFiles::new(&SEEDED_DB, &[]);
        let (db, conn) = files.open();
        execute(&db, &conn, "PRAGMA synchronous = OFF");
        execute(&db, &conn, "PRAGMA wal_autocheckpoint = 0");
        execute(&db, &conn, &format!("PRAGMA cache_size = {CACHE_PAGES}"));
        let delete = conn.prepare("DELETE FROM t WHERE id % 2 = 0").unwrap();
        Self {
            files,
            db,
            conn,
            delete,
        }
    }
}

/// The database file with `ROWS` rows in `t` and every page checkpointed, so
/// that the WAL is empty.
static SEEDED_DB: LazyLock<Vec<u8>> = LazyLock::new(|| {
    let files = MemoryFiles::new(&[], &[]);
    let (db, conn) = files.open();
    let mode = query_string(&db, &conn, "PRAGMA journal_mode = WAL");
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    execute(&db, &conn, "PRAGMA synchronous = OFF");
    execute(
        &db,
        &conn,
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT NOT NULL)",
    );
    execute(&db, &conn, "CREATE INDEX t_v ON t(v)");
    // `(id * 7919) % ROWS` puts the keys of the index in an order that is not
    // the order of the rowids. The suffix makes each key about 100 bytes long,
    // so that the index has many pages.
    execute(
        &db,
        &conn,
        &format!(
            "INSERT INTO t SELECT value, printf('%08d', (value * 7919) % {ROWS}) || '{}' \
             FROM generate_series(1, {ROWS})",
            "x".repeat(92)
        ),
    );
    query_i64(&db, &conn, "PRAGMA wal_checkpoint(TRUNCATE)");
    assert!(files.read_wal().is_empty());
    files.read_db()
});

/// The database file and the WAL that the DELETE of
/// `delete_with_repeated_spills` leaves, before any checkpoint.
static SPILLED_IMAGE: LazyLock<Image> = LazyLock::new(|| {
    let mut fixture = DeleteFixture::new();
    drain(&fixture.db, &mut fixture.delete);
    Image {
        db: fixture.files.read_db(),
        wal: fixture.files.read_wal(),
    }
});

struct Image {
    db: Vec<u8>,
    wal: Vec<u8>,
}

/// A database file and its WAL on a new `MemoryIO`.
struct MemoryFiles {
    io: Arc<MemoryIO>,
    path: String,
}

impl MemoryFiles {
    fn new(db: &[u8], wal: &[u8]) -> Self {
        #[allow(clippy::arc_with_non_send_sync)]
        let io = Arc::new(MemoryIO::new());
        let path = format!("wal-spill-{}.db", NEXT_DB.fetch_add(1, Ordering::Relaxed));
        let files = Self { io, path };
        files.write(&files.path, db);
        files.write(&files.wal_path(), wal);
        files
    }

    fn open(&self) -> (Arc<Database>, Arc<Connection>) {
        let db = Database::open_file(self.io.clone(), &self.path, Arc::new(SqliteDialect)).unwrap();
        let conn = db
            .connect(ConnectOpts::new(SessionRole::Superuser))
            .unwrap();
        (db, conn)
    }

    fn wal_path(&self) -> String {
        format!("{}-wal", self.path)
    }

    fn read_db(&self) -> Vec<u8> {
        self.read(&self.path)
    }

    fn read_wal(&self) -> Vec<u8> {
        self.read(&self.wal_path())
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let file = self.io.open_file(path, OpenFlags::Create, false).unwrap();
        let buf = Arc::new(Buffer::new(bytes.to_vec()));
        let c = file.pwrite(0, buf, Completion::new_write(|_| {})).unwrap();
        self.io.wait_for_completion(c).unwrap();
    }

    fn read(&self, path: &str) -> Vec<u8> {
        let Ok(file) = self.io.open_file(path, OpenFlags::None, false) else {
            return Vec::new();
        };
        let len = file.size().unwrap() as usize;
        if len == 0 {
            return Vec::new();
        }
        let buf = Arc::new(Buffer::new_temporary(len));
        let c = file
            .pread(0, Completion::new_read(buf.clone(), |_| None))
            .unwrap();
        self.io.wait_for_completion(c).unwrap();
        buf.as_slice().to_vec()
    }
}

fn frame_count(wal: &[u8]) -> usize {
    wal.len().saturating_sub(WAL_HEADER_SIZE) / (WAL_FRAME_HEADER_SIZE + PAGE_SIZE)
}

fn query_i64(db: &Database, conn: &Arc<Connection>, sql: &str) -> i64 {
    let mut stmt = conn.prepare(sql).unwrap();
    let mut result = None;
    loop {
        match stmt.step().unwrap() {
            StepResult::Row => {
                result = Some(stmt.row().unwrap().get::<i64>(0).unwrap());
            }
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => db.io.step().unwrap(),
            StepResult::Done => break,
            StepResult::Interrupt | StepResult::Busy => unreachable!(),
        }
    }
    result.unwrap_or_else(|| panic!("expected one integer row from {sql}"))
}

fn query_string(db: &Database, conn: &Arc<Connection>, sql: &str) -> String {
    let mut stmt = conn.prepare(sql).unwrap();
    let mut result = None;
    loop {
        match stmt.step().unwrap() {
            StepResult::Row => {
                result = Some(stmt.row().unwrap().get::<String>(0).unwrap());
            }
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => db.io.step().unwrap(),
            StepResult::Done => break,
            StepResult::Interrupt | StepResult::Busy => unreachable!(),
        }
    }
    result.unwrap_or_else(|| panic!("expected one text row from {sql}"))
}

fn execute(db: &Database, conn: &Arc<Connection>, sql: &str) {
    let mut stmt = conn.prepare(sql).unwrap();
    drain(db, &mut stmt);
}

/// Steps `stmt` to completion and resets it for reuse.
fn drain(db: &Database, stmt: &mut Statement) {
    loop {
        match stmt.step().unwrap() {
            StepResult::Row => {
                black_box(stmt.row());
            }
            StepResult::IO | StepResult::Yield | StepResult::Sleep { .. } => db.io.step().unwrap(),
            StepResult::Done => break,
            StepResult::Interrupt | StepResult::Busy => unreachable!(),
        }
    }
    stmt.reset().unwrap();
}
