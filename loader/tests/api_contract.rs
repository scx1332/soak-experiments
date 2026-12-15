//! The golemdb API behaviour the loader relies on, checked against the pinned
//! golemdb. A new golemdb rev that breaks one of these breaks the loader's
//! assumptions, not only this test.

use golemdb_api::{
    Api, ApiError, Budget, CellLimits, CellValue, CommitId, CountOp, Database, EqValue, Filter,
    Genesis, HashAlgorithm, OpenConfig, PricingConfig, PruningConfig, QueryOp, ReadTarget,
    RecordKey, RecordLimits, RecordOp, marker,
};
use golemdb_storage::MemoryStore;

const NO_CELLS: [&str; 0] = [];

fn genesis() -> Genesis {
    Genesis::new(
        HashAlgorithm::Keccak256,
        CellLimits {
            max_cell_name_len: 32,
            max_str_len: 64,
            max_bytes_len: 128,
        },
        RecordLimits {
            max_cells: 100,
            max_indexed_cells: 100,
        },
        0,
        None,
        PricingConfig::zero(),
    )
}

fn key(i: u32) -> RecordKey {
    let mut key = [0u8; 32];
    key[..4].copy_from_slice(&i.to_be_bytes());
    RecordKey(key)
}

fn expires(block: u64) -> Filter {
    Filter::Eq {
        field: golemdb_api::CellNameRef::raw(b"$expiresAt").into(),
        value: EqValue::of(marker::U64, block),
    }
}

/// Commits `count` records expiring at `block`, keys `first..first + count`.
fn create(db: &Database, first: u32, count: u32, block: u64) {
    let branch = db.begin().unwrap();
    for i in first..first + count {
        let op = RecordOp::create(key(i), Budget::Unlimited)
            .attribute("$expiresAt", CellValue::from_u64(block))
            .field("payload", CellValue::from_bytes(&[7; 16]));
        db.create(branch, op).into_result().unwrap();
    }
    db.commit(branch).unwrap();
}

fn page(db: &Database, block: u64, limit: u64, offset: u64) -> golemdb_api::QueryPage {
    let op = QueryOp::from_filter(expires(block), Budget::Unlimited)
        .only(NO_CELLS)
        .limit(limit)
        .offset(offset)
        .with_total();
    db.query(None, op).into_result().unwrap()
}

#[test]
fn commits_are_numbered_from_one_after_genesis() {
    let db = Database::open_memory(&genesis()).unwrap();
    assert_eq!(db.head().unwrap().get(), 0);
    let branch = db.begin().unwrap();
    assert_eq!(db.seal(branch).unwrap().commit_id.get(), 1);
    assert_eq!(db.commit(branch).unwrap().get(), 1);
    assert_eq!(db.head().unwrap().get(), 1);
}

#[test]
fn an_empty_projection_returns_keys_without_cells() {
    let db = Database::open_memory(&genesis()).unwrap();
    create(&db, 0, 3, 10);
    let page = page(&db, 10, 100, 0);
    assert_eq!(page.total_matched, Some(3));
    let mut keys: Vec<RecordKey> = page.records.iter().map(|r| r.key).collect();
    keys.sort_unstable_by_key(|k| k.0);
    assert_eq!(keys, [key(0), key(1), key(2)]);
    assert!(page.records.iter().all(|r| r.cells.is_empty()));
}

#[test]
fn queries_and_counts_see_only_committed_state() {
    let db = Database::open_memory(&genesis()).unwrap();
    create(&db, 0, 3, 10);
    let branch = db.begin().unwrap();
    db.delete(branch, RecordOp::delete(key(0), Budget::Unlimited))
        .into_result()
        .unwrap();
    let count = || {
        let op = CountOp::filter(expires(10), Budget::Unlimited);
        db.count(None, op).into_result().unwrap()
    };
    assert_eq!(page(&db, 10, 100, 0).total_matched, Some(3));
    assert_eq!(count(), 3);
    db.commit(branch).unwrap();
    assert_eq!(page(&db, 10, 100, 0).total_matched, Some(2));
    assert_eq!(count(), 2);
}

#[test]
fn a_query_returns_at_most_100_records() {
    let db = Database::open_memory(&genesis()).unwrap();
    create(&db, 0, 150, 10);
    assert_eq!(page(&db, 10, 100, 0).records.len(), 100);
    let op = QueryOp::from_filter(expires(10), Budget::Unlimited).with_total();
    let unlimited = db.query(None, op).into_result().unwrap();
    assert_eq!(
        (unlimited.records.len(), unlimited.total_matched),
        (100, Some(150))
    );
    let op = QueryOp::from_filter(expires(10), Budget::Unlimited).limit(101);
    assert!(matches!(
        db.query(None, op).into_result(),
        Err(ApiError::LimitExceeded { max: 100, .. })
    ));
}

/// The purge reads each expiry block once per block; `purge_offset_paging`
/// reads further pages of the same committed list while deleting on the branch.
#[test]
fn offset_pages_a_committed_term_while_the_branch_deletes() {
    let db = Database::open_memory(&genesis()).unwrap();
    create(&db, 0, 250, 10);
    let branch = db.begin().unwrap();
    let mut seen = Vec::new();
    let mut offset = 0;
    loop {
        let page = page(&db, 10, 100, offset);
        // The total does not move while the branch deletes.
        assert_eq!(page.total_matched, Some(250));
        for record in &page.records {
            db.delete(branch, RecordOp::delete(record.key, Budget::Unlimited))
                .into_result()
                .unwrap();
            seen.push(record.key.0);
        }
        offset += page.records.len() as u64;
        if offset >= 250 {
            break;
        }
    }
    // A second read without an offset returns the records already deleted.
    assert_eq!(page(&db, 10, 100, 0).records[0].key.0, seen[0]);
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 250);
    db.commit(branch).unwrap();
    assert_eq!(page(&db, 10, 100, 0).total_matched, Some(0));
}

#[test]
fn a_failed_operation_leaves_the_branch_and_earlier_writes_intact() {
    let db = Database::open_memory(&genesis()).unwrap();
    create(&db, 0, 1, 10);
    let branch = db.begin().unwrap();
    let patch =
        RecordOp::patch(key(0), Budget::Unlimited).attribute("$expiresAt", CellValue::from_u64(20));
    db.patch(branch, patch).into_result().unwrap();
    let missing =
        RecordOp::patch(key(9), Budget::Unlimited).attribute("$expiresAt", CellValue::from_u64(30));
    assert!(matches!(
        db.patch(branch, missing).into_result(),
        Err(ApiError::NotFound)
    ));
    let missing = RecordOp::delete(key(9), Budget::Unlimited);
    assert!(matches!(
        db.delete(branch, missing).into_result(),
        Err(ApiError::NotFound)
    ));
    let duplicate = RecordOp::create(key(0), Budget::Unlimited);
    assert!(matches!(
        db.create(branch, duplicate).into_result(),
        Err(ApiError::AlreadyExists)
    ));
    assert_eq!(db.commit(branch).unwrap().get(), 2);
    assert_eq!(page(&db, 20, 100, 0).total_matched, Some(1));
    assert_eq!(page(&db, 10, 100, 0).total_matched, Some(0));
}

#[test]
fn history_is_readable_exactly_inside_the_pruning_window() {
    let config = OpenConfig::new(genesis()).with_pruning(PruningConfig::new(4));
    let db = Database::from_store(MemoryStore::new(), &config).unwrap();
    for block in 1..=12u64 {
        let branch = db.begin().unwrap();
        let op = RecordOp::create(key(block as u32), Budget::Unlimited)
            .field("block", CellValue::from_u64(block));
        db.create(branch, op).into_result().unwrap();
        db.commit(branch).unwrap();
    }
    let get = |commit: u64, record: u32| {
        let op = RecordOp::get(key(record), Budget::Unlimited).only(["block"]);
        db.get(ReadTarget::Commit(CommitId::new(commit)), op)
            .into_result()
    };
    // Record 8 exists from commit 8, the first readable one: head 12 − window 4.
    let inside = get(8, 8).unwrap();
    assert_eq!(inside.cells[b"block".as_slice()].as_u64(), Some(8));
    assert!(matches!(get(8, 9), Err(ApiError::NotFound)));
    assert!(matches!(
        get(7, 7),
        Err(ApiError::CommitOutsideHistory { earliest, .. }) if earliest.get() == 8
    ));
}
