use super::*;

fn legacy(conn: &Connection) {
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
        CREATE TABLE app_metadata(key TEXT PRIMARY KEY,value TEXT);
        CREATE TABLE blind_bitmap_index(token_hash TEXT PRIMARY KEY,postings_blob BLOB NOT NULL);
        CREATE TABLE marker(id INTEGER PRIMARY KEY,value TEXT);
        INSERT INTO marker VALUES(1,'before');",
    )
    .unwrap();
}

fn fixture() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    legacy(&conn);
    ensure_schema(&conn).unwrap();
    conn
}

#[test]
fn recap_postings_share_promotion_mutation_and_probe_without_touching_ocr() {
    let conn = fixture();
    ensure_recap_schema(&conn).unwrap();
    ensure_recap_schema(&conn).unwrap();
    let original = large();
    write(&conn, "shared-hash", &RoaringBitmap::from_iter([17]));
    let tx = conn.unchecked_transaction().unwrap();
    let recap = BlindIndex::recaps(&tx);
    let mut stats = MutationStats::default();
    recap.add("shared-hash", &original, &mut stats).unwrap();
    let posting = recap.probe(&["shared-hash".into()]).unwrap().postings;
    assert!(posting[0].chunked);
    assert_eq!(posting[0].cardinality, Some(original.len()));
    assert_eq!(
        recap.read("shared-hash", true).unwrap().unwrap().bitmap,
        original
    );
    // Clear every promoted chunk through the same mutation implementation.
    recap.remove("shared-hash", &original, &mut stats).unwrap();
    assert!(recap.read("shared-hash", true).unwrap().is_none());
    assert!(recap
        .probe(&["shared-hash".into()])
        .unwrap()
        .postings
        .is_empty());
    assert_eq!(
        BlindIndex::open(&tx)
            .unwrap()
            .read("shared-hash", false)
            .unwrap()
            .unwrap()
            .bitmap,
        RoaringBitmap::from_iter([17])
    );
    tx.commit().unwrap();
}

fn large() -> RoaringBitmap {
    (0..70_000).map(|n| n * 37).collect()
}

fn write(conn: &Connection, hash: &str, bitmap: &RoaringBitmap) {
    let tx = conn.unchecked_transaction().unwrap();
    BlindIndex::open(&tx)
        .unwrap()
        .replace(hash, bitmap, &mut MutationStats::default())
        .unwrap();
    tx.commit().unwrap();
}

fn assert_posting(conn: &Connection, hash: &str, expected: &RoaringBitmap, chunked: bool) {
    let store = BlindIndex::open(conn).unwrap();
    let result = store.read(hash, chunked).unwrap();
    if expected.is_empty() {
        assert!(result.is_none());
        assert!(store.probe(&[hash.into()]).unwrap().postings.is_empty());
    } else {
        assert!(result.unwrap().bitmap == *expected);
        let probes = store.probe(&[hash.into()]).unwrap().postings;
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].bytes, expected.serialized_size());
        assert_eq!(probes[0].chunked, chunked);
        if chunked {
            assert_eq!(probes[0].cardinality, Some(expected.len()));
        }
    }
}

#[test]
fn upgrade_is_idempotent_and_rejects_legacy_access() {
    let conn = Connection::open_in_memory().unwrap();
    legacy(&conn);
    let original = large();
    let encoded = encode(&original, &mut MutationStats::default()).unwrap();
    conn.execute(
        "INSERT INTO blind_bitmap_index VALUES(?1,?2)",
        params!["historical", encoded],
    )
    .unwrap();
    ensure_schema(&conn).unwrap();
    ensure_schema(&conn).unwrap();
    assert_posting(&conn, "historical", &original, false);
    conn.execute_batch("CREATE TABLE IF NOT EXISTS blind_bitmap_index(token_hash TEXT PRIMARY KEY,postings_blob BLOB NOT NULL)").unwrap();
    for sql in [
        "SELECT postings_blob FROM blind_bitmap_index WHERE token_hash='historical'",
        "SELECT token_hash,length(postings_blob) FROM blind_bitmap_index",
        "INSERT OR REPLACE INTO blind_bitmap_index VALUES('historical',X'00')",
        "UPDATE blind_bitmap_index SET postings_blob=X'00'",
        "DELETE FROM blind_bitmap_index",
    ] {
        assert!(
            conn.prepare(sql).is_err(),
            "legacy access must fail closed: {sql}"
        );
    }
    // Ordinary schema evolution and maintenance must still work with the guard view.
    conn.execute_batch("ALTER TABLE marker ADD COLUMN extra TEXT; VACUUM;")
        .unwrap();
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    assert_posting(&conn, "historical", &original, false);
}

#[test]
fn future_version_is_rejected_without_schema_mutation() {
    let conn = Connection::open_in_memory().unwrap();
    legacy(&conn);
    conn.execute("INSERT INTO app_metadata VALUES(?1,'99')", [FORMAT_KEY])
        .unwrap();
    assert!(check_supported_format(&conn).is_err());
    assert!(ensure_schema(&conn).is_err());
    assert!(matches!(object(&conn,"blind_bitmap_index").unwrap(),Some((kind,_)) if kind=="table"));
    assert!(object(&conn, "blind_bitmap_inline").unwrap().is_none());
}

#[test]
fn promotion_boundaries_duplicates_and_cross_shard_removal_preserve_sets() {
    let conn = fixture();
    let mut expected = large();
    // Seed a cold large inline posting, just like an upgraded database.
    conn.execute(
        "INSERT INTO blind_bitmap_inline VALUES(?1,?2)",
        params![
            "token",
            encode(&expected, &mut MutationStats::default()).unwrap()
        ],
    )
    .unwrap();
    let additions: RoaringBitmap = [SHARD_MASK, SHARD_MASK + 1, 3 << SHARD_BITS, u32::MAX]
        .into_iter()
        .collect();
    {
        let tx = conn.unchecked_transaction().unwrap();
        let store = BlindIndex::open(&tx).unwrap();
        store
            .add("token", &additions, &mut MutationStats::default())
            .unwrap();
        let changes = tx.total_changes();
        store
            .add("token", &additions, &mut MutationStats::default())
            .unwrap();
        assert_eq!(
            tx.total_changes(),
            changes,
            "duplicate addition must not write"
        );
        tx.commit().unwrap();
    }
    expected |= &additions;
    assert_posting(&conn, "token", &expected, true);
    // A stale inline hint must resolve to the promoted posting.
    assert!(
        BlindIndex::open(&conn)
            .unwrap()
            .read("token", false)
            .unwrap()
            .unwrap()
            .bitmap
            == expected
    );
    let removals: RoaringBitmap = (0..=SHARD_MASK).chain([u32::MAX]).collect();
    {
        let tx = conn.unchecked_transaction().unwrap();
        let store = BlindIndex::open(&tx).unwrap();
        store
            .remove("token", &removals, &mut MutationStats::default())
            .unwrap();
        let changes = tx.total_changes();
        store
            .remove("token", &removals, &mut MutationStats::default())
            .unwrap();
        assert_eq!(
            tx.total_changes(),
            changes,
            "duplicate removal must not write"
        );
        tx.commit().unwrap();
    }
    expected -= &removals;
    assert_posting(&conn, "token", &expected, true);
    write(&conn, "token", &RoaringBitmap::new());
    assert_posting(&conn, "token", &RoaringBitmap::new(), false);
    let recreated: RoaringBitmap = [7, 9].into_iter().collect();
    write(&conn, "token", &recreated);
    assert_posting(&conn, "token", &recreated, false);
    // A stale chunked hint must resolve to a newly recreated inline posting.
    assert!(
        BlindIndex::open(&conn)
            .unwrap()
            .read("token", true)
            .unwrap()
            .unwrap()
            .bitmap
            == recreated
    );
}

#[test]
fn medium_ocr_terms_split_only_on_a_nearby_repeat() {
    let conn = fixture();
    let mut ids: RoaringBitmap = (0..2500).map(|n| n * 37).collect();
    assert!((HOT_PROMOTION_BYTES..APPEND_PROMOTION_BYTES).contains(&ids.serialized_size()));
    write(&conn, "medium", &ids);
    let start = SHARD_MASK + 1;
    for (id, split) in [(start, false), (start + 1024, false), (start + 1056, true)] {
        let tx = conn.unchecked_transaction().unwrap();
        BlindIndex::open(&tx)
            .unwrap()
            .add(
                "medium",
                &RoaringBitmap::from_iter([id]),
                &mut MutationStats::default(),
            )
            .unwrap();
        tx.commit().unwrap();
        ids.insert(id);
        assert_posting(&conn, "medium", &ids, split);
    }
}

#[test]
fn appending_to_a_hot_ocr_posting_only_rewrites_the_new_range() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("postings.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA key=\"x'{}'\"; PRAGMA journal_mode=WAL;
         PRAGMA synchronous=FULL; PRAGMA wal_autocheckpoint=0;",
        hex::encode([7u8; 32])
    ))
    .unwrap();
    legacy(&conn);
    ensure_schema(&conn).unwrap();
    // A medium historical term stays inline on import and on duplicate input.
    // Its next additions are in a different ID range.
    let mut ids: RoaringBitmap = (0..20_000).map(|n| n * 37).collect();
    let full_size = ids.serialized_size();
    assert!(full_size < PROMOTION_BYTES);
    write(&conn, "hot", &ids);
    let append = |id: u32, stats: &mut MutationStats| {
        let tx = conn.unchecked_transaction().unwrap();
        BlindIndex::open(&tx)
            .unwrap()
            .add("hot", &RoaringBitmap::from_iter([id]), stats)
            .unwrap();
        tx.commit().unwrap();
    };
    append(37, &mut MutationStats::default());
    assert_posting(&conn, "hot", &ids, false);
    let next = SHARD_MASK + 1;
    let mut spent = MutationStats {
        promoted_early: APPEND_PROMOTION_BUDGET,
        ..Default::default()
    };
    append(next, &mut spent);
    ids.insert(next);
    assert_posting(&conn, "hot", &ids, false);
    append(next + 1, &mut MutationStats::default());
    ids.insert(next + 1);
    assert_posting(&conn, "hot", &ids, true);

    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let mut stats = MutationStats::default();
    append(next + 2, &mut stats);
    ids.insert(next + 2);
    assert_posting(&conn, "hot", &ids, true);
    assert_eq!(stats.fragments_written, 1);
    assert!(stats.bytes_read + stats.bytes_written < 1024);
    let wal = std::fs::metadata(tmp.path().join("postings.db-wal"))
        .unwrap()
        .len();
    assert!(wal > 0 && wal < full_size as u64, "WAL grew by {wal} bytes");
    drop(conn);
    let reopened = Connection::open(&path).unwrap();
    reopened
        .execute_batch(&format!("PRAGMA key=\"x'{}'\";", hex::encode([7u8; 32])))
        .unwrap();
    assert_posting(&reopened, "hot", &ids, true);
}

#[test]
fn schema_errors_roll_back_and_namespace_conflicts_are_rejected() {
    let conn = Connection::open_in_memory().unwrap();
    legacy(&conn);
    write(&conn, "legacy", &large());
    conn.execute_batch(
        "CREATE TRIGGER blind_inline_excludes_chunks AFTER INSERT ON marker BEGIN SELECT 1; END",
    )
    .unwrap();
    assert!(ensure_schema(&conn).is_err());
    assert!(object(&conn, "blind_bitmap_inline").unwrap().is_none());
    assert!(object(&conn, "blind_bitmap_directory").unwrap().is_none());
    assert_posting(&conn, "legacy", &large(), false);
    conn.execute_batch("DROP TRIGGER blind_inline_excludes_chunks")
        .unwrap();
    ensure_schema(&conn).unwrap();
    write(&conn, "chunked", &large());
    assert!(conn
        .execute(
            "INSERT INTO blind_bitmap_inline VALUES('chunked',?1)",
            [encode(&large(), &mut MutationStats::default()).unwrap()]
        )
        .is_err());
    assert!(conn
        .execute_batch("INSERT INTO blind_bitmap_directory VALUES('legacy',2,1,0,1)")
        .is_err());
    assert_posting(&conn, "legacy", &large(), false);
    assert_posting(&conn, "chunked", &large(), true);
}

#[test]
fn run_container_metadata_matches_canonical_serialization() {
    let conn = fixture();
    write(&conn, "runs", &large());
    let mut runs = RoaringBitmap::new();
    runs.insert_range(0..70_000);
    runs.insert_range((2 << SHARD_BITS)..(2 << SHARD_BITS) + 70_000);
    runs.optimize();
    write(&conn, "runs", &runs);
    assert_posting(&conn, "runs", &runs, true);
    let tx = conn.unchecked_transaction().unwrap();
    let additions: RoaringBitmap = [100_000, (2 << SHARD_BITS) + 100_000].into_iter().collect();
    BlindIndex::open(&tx)
        .unwrap()
        .add("runs", &additions, &mut MutationStats::default())
        .unwrap();
    tx.commit().unwrap();
    runs |= additions;
    assert_posting(&conn, "runs", &runs, true);
}

#[test]
fn corrupt_posting_rolls_back_markers_and_prior_promotion() {
    let conn = fixture();
    let original = large();
    conn.execute(
        "INSERT INTO blind_bitmap_inline VALUES('cold',?1)",
        [encode(&original, &mut MutationStats::default()).unwrap()],
    )
    .unwrap();
    conn.execute_batch("INSERT INTO blind_bitmap_inline VALUES('corrupt',X'0102')")
        .unwrap();
    let result = (|| -> Result<(), String> {
        let tx = conn.unchecked_transaction().unwrap();
        tx.execute("UPDATE marker SET value='after' WHERE id=1", [])
            .unwrap();
        let store = BlindIndex::open(&tx)?;
        let ids: RoaringBitmap = [u32::MAX].into_iter().collect();
        store.add("cold", &ids, &mut MutationStats::default())?;
        store.add("corrupt", &ids, &mut MutationStats::default())?;
        tx.commit().map_err(|e| e.to_string())
    })();
    assert!(result.is_err());
    assert_posting(&conn, "cold", &original, false);
    let marker: String = conn
        .query_row("SELECT value FROM marker WHERE id=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(marker, "before");
}

#[test]
fn chunk_range_corruption_is_rejected_and_probe_batches_are_bounded() {
    let conn = fixture();
    write(&conn, "chunked", &large());
    conn.execute(
        "UPDATE blind_bitmap_chunks SET postings_blob=?1 WHERE token_hash='chunked' AND shard_id=0",
        [encode(
            &[u32::MAX].into_iter().collect(),
            &mut MutationStats::default(),
        )
        .unwrap()],
    )
    .unwrap();
    assert!(BlindIndex::open(&conn)
        .unwrap()
        .read("chunked", true)
        .is_err());
    write(&conn, "chunked", &RoaringBitmap::new());
    let tx = conn.unchecked_transaction().unwrap();
    let store = BlindIndex::open(&tx).unwrap();
    let keys: Vec<String> = (0..1001).map(|n| format!("synthetic-{n:04}")).collect();
    for hash in &keys {
        store
            .add(
                hash,
                &[1, 2].into_iter().collect(),
                &mut MutationStats::default(),
            )
            .unwrap();
    }
    tx.commit().unwrap();
    let store = BlindIndex::open(&conn).unwrap();
    let probes = store.probe(&keys).unwrap();
    assert_eq!(probes.postings.len(), keys.len());
    assert_eq!(probes.statements, 3);
    let frequencies = store.cardinalities(&keys).unwrap();
    assert_eq!(frequencies.len(), keys.len());
    assert!(frequencies.iter().all(|(_, count)| *count == 2));
    assert_eq!(store.count_after("").unwrap(), 1001);
    assert_eq!(
        store.tokens_after("synthetic-0998", 500).unwrap(),
        vec!["synthetic-0999", "synthetic-1000"]
    );
}

#[test]
fn recent_ocr_is_atomic_and_searchable_before_during_and_after_folding() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("recent.db");
    let open = || {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(&format!(
            "PRAGMA key=\"x'{}'\"; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;",
            hex::encode([11; 32])
        ))
        .unwrap();
        c
    };
    let conn = open();
    legacy(&conn);
    ensure_schema(&conn).unwrap();
    let hashes = vec!["01".repeat(32), "02".repeat(32), "ff".repeat(32)];
    let mut expected = [
        large(),
        RoaringBitmap::from_iter([12, 47]),
        RoaringBitmap::new(),
    ];
    for (hash, bitmap) in hashes.iter().zip(&expected) {
        write(&conn, hash, bitmap);
    }
    let append = |conn: &Connection, n: u32| {
        // Interleave enough other terms to leave a partially folded
        // generation after crossing the limit.
        let input = hashes
            .iter()
            .map(|hash| (hash.clone(), RoaringBitmap::from_iter([n, 42])))
            .chain((0..48u8).map(|i| (hex::encode([i + 4; 32]), RoaringBitmap::from_iter([n]))))
            .collect();
        BlindIndex::open(conn)
            .unwrap()
            .append_recent(input, &RoaringBitmap::from_iter([n]))
            .unwrap();
    };
    let check = |c: &Connection, want: &[RoaringBitmap]| {
        let index = BlindIndex::open(c).unwrap();
        let mut got = index.probe(&hashes).unwrap().postings;
        got.sort_by(|a, b| a.hash.cmp(&b.hash));
        let frequencies: std::collections::BTreeMap<_, _> =
            index.cardinalities(&hashes).unwrap().into_iter().collect();
        assert_eq!(got.len(), 3);
        for ((hash, ids), probe) in hashes.iter().zip(want).zip(got) {
            assert_eq!(*hash, probe.hash);
            assert_eq!(frequencies[hash], ids.len());
            assert_eq!(probe.bytes, ids.serialized_size());
            let merged = index
                .read_probed(hash, probe.chunked, probe.recent.as_ref())
                .unwrap()
                .unwrap();
            assert_eq!(merged.bitmap, *ids);
        }
    };
    {
        let tx = conn.unchecked_transaction().unwrap();
        append(&tx, 1234);
        tx.rollback().unwrap();
    }
    assert!(object(&conn, "blind_bitmap_recent").unwrap().is_none());
    let start = 4 << SHARD_BITS;
    let tx = conn.unchecked_transaction().unwrap();
    for i in 0..256 {
        append(&tx, start + i);
        for ids in &mut expected {
            ids.insert(start + i);
        }
    }
    tx.commit().unwrap();
    drop(conn);
    let conn = open();
    ensure_schema(&conn).unwrap();
    check(&conn, &expected);
    let guard = object(&conn, "blind_bitmap_index").unwrap().unwrap().1;
    assert!(!guard.contains(LEGACY_GUARD) && guard.contains(RECENT_GUARD));
    {
        let tx = conn.unchecked_transaction().unwrap();
        append(&tx, u32::MAX);
        tx.rollback().unwrap();
    }
    check(&conn, &expected);
    let tx = conn.unchecked_transaction().unwrap();
    append(&tx, u32::MAX);
    append(&tx, start);
    tx.commit().unwrap();
    assert!(conn
        .query_row(
            "SELECT min(id)<0 AND max(id)>0 AND count(*)<=256 FROM blind_bitmap_recent",
            [],
            |r| r.get::<_, bool>(0)
        )
        .unwrap());
    for ids in &mut expected {
        ids.insert(u32::MAX);
    }
    check(&conn, &expected);
    let tx = conn.unchecked_transaction().unwrap();
    let index = BlindIndex::open(&tx).unwrap();
    let deleted = RoaringBitmap::from_iter([start, start + 32, u32::MAX]);
    index
        .forget_recent_rows(&deleted.iter().map(i64::from).collect::<Vec<_>>())
        .unwrap();
    for (h, ids) in hashes.iter().zip(&mut expected) {
        index
            .remove(h, &deleted, &mut MutationStats::default())
            .unwrap();
        *ids -= &deleted;
    }
    tx.commit().unwrap();
    check(&conn, &expected);
    BlindIndex::open(&conn).unwrap().drain_recent().unwrap();
    check(&conn, &expected);
    assert_eq!(
        conn.query_row("SELECT count(*) FROM blind_bitmap_recent", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn long_line_buffers_two_pages_and_commits_remaining_postings_atomically() {
    let conn = fixture();
    let hashes: Vec<_> = (0..145).map(|i| format!("{i:064x}")).collect();
    let append = |conn: &Connection, id| {
        let ids = RoaringBitmap::from_iter([id]);
        BlindIndex::open(conn)
            .unwrap()
            .append_recent(
                hashes.iter().map(|h| (h.clone(), ids.clone())).collect(),
                &ids,
            )
            .unwrap();
    };
    let tx = conn.unchecked_transaction().unwrap();
    append(&tx, 63);
    tx.commit().unwrap();
    let (pages, inline) = conn
        .query_row(
            "SELECT count(*), (SELECT count(*) FROM blind_bitmap_inline) FROM blind_bitmap_recent",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .unwrap();
    assert_eq!((pages, inline), (2, 17));
    let tx = conn.unchecked_transaction().unwrap();
    append(&tx, 64);
    tx.rollback().unwrap();
    let check = |expected: &RoaringBitmap| {
        let index = BlindIndex::open(&conn).unwrap();
        let probes = index.probe(&hashes).unwrap();
        assert_eq!(probes.postings.len(), hashes.len());
        for p in probes.postings {
            assert_eq!(
                &index
                    .read_probed(&p.hash, p.chunked, p.recent.as_ref())
                    .unwrap()
                    .unwrap()
                    .bitmap,
                expected
            );
        }
    };
    check(&RoaringBitmap::from_iter([63]));
    let tx = conn.unchecked_transaction().unwrap();
    append(&tx, 64);
    tx.commit().unwrap();
    BlindIndex::open(&conn).unwrap().drain_recent().unwrap();
    check(&RoaringBitmap::from_iter([63, 64]));
}

#[test]
fn compacted_prefixes_merge_with_recent_and_base_postings_through_eviction_and_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("buckets.db");
    let open = || {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(&format!(
            "PRAGMA key=\"x'{}'\"; PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;",
            hex::encode([12; 32])
        ))
        .unwrap();
        c
    };
    let conn = open();
    legacy(&conn);
    ensure_schema(&conn).unwrap();
    // All terms share a prefix, including an absent term. After sorting,
    // each term occupies four full pages of aligned IDs.
    let hashes: Vec<_> = (0..64).map(|n| format!("ff80{n:060x}")).collect();
    let missing = format!("ff80{:060x}", 64);
    let append = |c: &Connection, n: u32| {
        let ids = RoaringBitmap::from_iter([n, n + 63]);
        BlindIndex::open(c)
            .unwrap()
            .append_recent(
                hashes.iter().map(|h| (h.clone(), ids.clone())).collect(),
                &ids,
            )
            .unwrap();
    };
    let reader = open();
    let initial = BlindIndex::open(&reader).unwrap();
    assert_eq!(initial.recent, RecentLayout::Empty);
    let tx = conn.unchecked_transaction().unwrap();
    for i in 0..256 {
        append(&tx, 64 * i);
    }
    tx.commit().unwrap();
    assert_eq!(initial.cardinalities(&hashes[..1]).unwrap()[0].1, 512);
    let old = BlindIndex::open(&reader).unwrap();
    assert_eq!(old.recent, RecentLayout::Pages);
    // Five folds exceed the bucket limit and publish one whole term.
    let tx = conn.unchecked_transaction().unwrap();
    for i in 256..261 {
        append(&tx, 64 * i);
    }
    tx.commit().unwrap();
    let mut expected: RoaringBitmap = (0..261).flat_map(|n| [64 * n, 64 * n + 63]).collect();
    for hash in &hashes[62..] {
        assert_eq!(initial.read(hash, false).unwrap().unwrap().bitmap, expected);
        assert_eq!(old.read(hash, false).unwrap().unwrap().bitmap, expected);
    }
    drop(reader);
    drop(conn);
    let conn = open();
    ensure_schema(&conn).unwrap();
    let index = BlindIndex::open(&conn).unwrap();
    assert_eq!(index.recent, RecentLayout::Buckets);
    assert!(index.read(&missing, false).unwrap().is_none());
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM blind_bitmap_inline", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    // Clear a full group and individual bits from the three posting sources.
    let removed = RoaringBitmap::from_iter([0, 64, 127, 255 * 64, 260 * 64]);
    let remove = |tx: &Connection| {
        let index = BlindIndex::open(tx).unwrap();
        index
            .forget_recent_rows(&removed.iter().map(i64::from).collect::<Vec<_>>())
            .unwrap();
        for hash in &hashes {
            index
                .remove(hash, &removed, &mut MutationStats::default())
                .unwrap();
        }
    };
    let tx = conn.unchecked_transaction().unwrap();
    remove(&tx);
    tx.rollback().unwrap();
    assert_eq!(
        index.read(&hashes[62], false).unwrap().unwrap().bitmap,
        expected
    );
    let tx = conn.unchecked_transaction().unwrap();
    remove(&tx);
    tx.commit().unwrap();
    expected -= &removed;
    let check = || {
        let index = BlindIndex::open(&conn).unwrap();
        let probes = index.probe(&hashes).unwrap();
        assert_eq!(probes.postings.len(), hashes.len());
        let counts = index.cardinalities(&hashes).unwrap();
        assert_eq!(counts.len(), hashes.len());
        assert!(counts.iter().all(|(_, n)| *n == expected.len()));
        for p in probes.postings {
            assert_eq!(
                index
                    .read_probed(&p.hash, p.chunked, p.recent.as_ref())
                    .unwrap()
                    .unwrap()
                    .bitmap,
                expected
            );
        }
    };
    check();
    index.drain_recent().unwrap();
    check();
    assert_eq!(
        conn.query_row("SELECT count(*) FROM blind_bitmap_buckets", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    conn.execute_batch("DROP INDEX blind_bucket_bounds")
        .unwrap();
    assert!(ensure_schema(&conn).is_err());
}

#[test]
fn encrypted_snapshot_reopens_with_equivalent_postings() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("source.db");
    let copy = temp.path().join("copy.db");
    let key = [7u8; 32];
    let original = large();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA key=\"x'{}'\"; PRAGMA temp_store=MEMORY;",
            hex::encode(key)
        ))
        .unwrap();
        legacy(&conn);
        ensure_schema(&conn).unwrap();
        write(&conn, "large", &original);
        conn.execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
    }
    let restored = Connection::open(copy).unwrap();
    restored
        .execute_batch(&format!(
            "PRAGMA key=\"x'{}'\"; PRAGMA temp_store=MEMORY;",
            hex::encode(key)
        ))
        .unwrap();
    ensure_schema(&restored).unwrap();
    assert_posting(&restored, "large", &original, true);
    assert!(restored
        .prepare("SELECT * FROM blind_bitmap_index")
        .is_err());
}

#[test]
fn crash_recovery_preserves_format_and_posting_transaction_boundaries() {
    for operation in ["schema", "posting", "recent", "buckets"] {
        for committed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("crash.db");
            {
                let conn = Connection::open(&path).unwrap();
                legacy(&conn);
                conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL")
                    .unwrap();
                if operation != "schema" {
                    ensure_schema(&conn).unwrap();
                    conn.execute(
                        "INSERT INTO blind_bitmap_inline VALUES('cold',?1)",
                        [encode(&large(), &mut MutationStats::default()).unwrap()],
                    )
                    .unwrap();
                }
            }
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact"])
                .arg(format!(
                    "{}::crash_child",
                    module_path!().split_once("::").unwrap().1
                ))
                .env("CARBONPAPER_BLIND_CRASH_DB", &path)
                .env("CARBONPAPER_BLIND_CRASH_OP", operation)
                .env(
                    "CARBONPAPER_BLIND_CRASH_COMMIT",
                    if committed { "1" } else { "0" },
                )
                .output()
                .unwrap();
            assert_eq!(
                output.status.code(),
                Some(86),
                "child: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let conn = Connection::open(&path).unwrap();
            if operation == "schema" {
                let kind = object(&conn, "blind_bitmap_index").unwrap().unwrap().0;
                assert_eq!(kind, if committed { "view" } else { "table" });
                ensure_schema(&conn).unwrap();
            } else {
                let mut expected = large();
                if committed {
                    expected.insert(u32::MAX);
                }
                if operation == "buckets" {
                    ensure_schema(&conn).unwrap();
                    let index = BlindIndex::open(&conn).unwrap();
                    assert_eq!(
                        index.recent,
                        if committed {
                            RecentLayout::Buckets
                        } else {
                            RecentLayout::Empty
                        }
                    );
                    let hit = index.read(&"a1".repeat(32), false).unwrap();
                    assert_eq!(
                        hit.map(|p| p.bitmap),
                        committed.then(|| (0..257).map(|i| i * 64).collect())
                    );
                    assert_posting(&conn, "cold", &large(), false);
                } else if operation == "recent" {
                    ensure_schema(&conn).unwrap();
                    let index = BlindIndex::open(&conn).unwrap();
                    assert_eq!(
                        index.recent,
                        if committed {
                            RecentLayout::Pages
                        } else {
                            RecentLayout::Empty
                        }
                    );
                    let hit = index.read(&"a1".repeat(32), false).unwrap();
                    assert_eq!(
                        hit.map(|posting| posting.bitmap),
                        committed.then(|| RoaringBitmap::from_iter([0, 1, 63, 64, u32::MAX]))
                    );
                    assert_posting(&conn, "cold", &large(), false);
                } else {
                    assert_posting(&conn, "cold", &expected, committed);
                }
                let marker: String = conn
                    .query_row("SELECT value FROM marker WHERE id=1", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(marker, if committed { "after" } else { "before" });
            }
            let integrity: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(integrity, "ok");
        }
    }
}

#[test]
#[ignore = "only invoked by the crash-recovery parent with a synthetic database"]
fn crash_child() {
    let path = std::env::var("CARBONPAPER_BLIND_CRASH_DB").expect("parent-owned fixture");
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL;PRAGMA synchronous=FULL")
        .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    let operation = std::env::var("CARBONPAPER_BLIND_CRASH_OP").unwrap();
    if operation == "schema" {
        ensure_schema(&tx).unwrap();
    } else if operation == "buckets" {
        tx.execute("UPDATE marker SET value='after' WHERE id=1", [])
            .unwrap();
        // Different 64-row groups keep the page full through rotation.
        for i in 0..257 {
            let ids = RoaringBitmap::from_iter([64 * i]);
            let input = (0..64)
                .map(|n| {
                    let mut key = [0xa1; 32];
                    key[31] -= n;
                    (hex::encode(key), ids.clone())
                })
                .collect();
            BlindIndex::open(&tx)
                .unwrap()
                .append_recent(input, &ids)
                .unwrap();
        }
    } else if operation == "recent" {
        tx.execute("UPDATE marker SET value='after' WHERE id=1", [])
            .unwrap();
        let index = BlindIndex::open(&tx).unwrap();
        let ids = RoaringBitmap::from_iter([0, 1, 63, 64]);
        index
            .append_recent([("a1".repeat(32), ids.clone())].into(), &ids)
            .unwrap();
        let ids = RoaringBitmap::from_iter([u32::MAX]);
        BlindIndex::open(&tx)
            .unwrap()
            .append_recent([("a1".repeat(32), ids.clone())].into(), &ids)
            .unwrap();
    } else {
        tx.execute("UPDATE marker SET value='after' WHERE id=1", [])
            .unwrap();
        BlindIndex::open(&tx)
            .unwrap()
            .add(
                "cold",
                &[u32::MAX].into_iter().collect(),
                &mut MutationStats::default(),
            )
            .unwrap();
    }
    if std::env::var("CARBONPAPER_BLIND_CRASH_COMMIT").unwrap() == "1" {
        tx.commit().unwrap();
    }
    std::process::exit(86);
}
