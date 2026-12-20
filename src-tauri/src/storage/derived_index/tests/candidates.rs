use super::*;

#[test]
fn clip_candidates_need_ocr_and_stop_once_a_ledger_row_exists() {
    // The scan is the SQL half of Python's `ocr_text.strip()` gate: an image
    // with no OCR row at all was never in this corpus, and an image that
    // already has a ledger row is not offered again.
    let (_temp, storage) = test_storage();
    {
        let guard = storage.db.lock().unwrap_or_else(|error| error.into_inner());
        let conn = guard.as_ref().unwrap();
        conn.execute(
            "INSERT INTO screenshots (id, image_path, image_hash, width, height, created_at)
                 VALUES (1, 'a', 'with-ocr', 1920, 1080, datetime('now'))",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO screenshots (id, image_path, image_hash, created_at)
                 VALUES (2, 'b', 'no-ocr', datetime('now'))",
            [],
        )
        .unwrap();
        // Older than the repair window: only a full backfill reaches it.
        conn.execute(
            "INSERT INTO screenshots (id, image_path, image_hash, width, height, created_at)
                 VALUES (3, 'c', 'old-with-ocr', 1920, 1080, datetime('now', '-30 days'))",
            [],
        )
        .unwrap();
        for id in [1, 3] {
            conn.execute(
                "INSERT INTO ocr_results (screenshot_id, text, text_hash)
                     VALUES (?1, 'hello', 'hash-of-hello-' || ?1)",
                params![id],
            )
            .unwrap();
        }
    }
    let all = storage.list_clip_image_index_candidates(None, 10).unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.contains(&"with-ocr".to_string()));
    assert!(all.contains(&"old-with-ocr".to_string()));

    // The bounded scan is the one the automatic repair pass uses. Its whole
    // purpose is to leave the old screenshot alone: before the step-7 copy
    // settles, an image with no ledger row is one the copy has not reached,
    // and re-encoding it costs hours to reproduce a vector Chroma holds.
    let recent = storage
        .list_clip_image_index_candidates(Some("-7 days"), 10)
        .unwrap();
    assert_eq!(recent, vec!["with-ocr".to_string()]);

    storage
        .upsert_derived_index_job(&job(DerivedIndexKind::ClipImage, "with-ocr"))
        .unwrap();
    assert!(storage
        .list_clip_image_index_candidates(Some("-7 days"), 10)
        .unwrap()
        .is_empty());
    // A ledger row removes a subject from the unbounded scan too, which is
    // what stops a settled migration's own rows from being offered back.
    assert_eq!(
        storage.list_clip_image_index_candidates(None, 10).unwrap(),
        vec!["old-with-ocr".to_string()]
    );
}

#[test]
fn backfill_work_counts_megapixels_and_assumes_a_size_for_rows_without_one() {
    let (_temp, storage) = test_storage();
    {
        let guard = storage.db.lock().unwrap_or_else(|error| error.into_inner());
        let conn = guard.as_ref().unwrap();
        conn.execute(
            "INSERT INTO screenshots (id, image_path, image_hash, width, height)
                 VALUES (1, 'a', 'uhd', 3840, 2160)",
            [],
        )
        .unwrap();
        // Written before the dimension columns existed.
        conn.execute(
            "INSERT INTO screenshots (id, image_path, image_hash) VALUES (2, 'b', 'unknown')",
            [],
        )
        .unwrap();
        for id in [1, 2] {
            conn.execute(
                "INSERT INTO ocr_results (screenshot_id, text, text_hash)
                     VALUES (?1, 'hello', 'hash-' || ?1)",
                params![id],
            )
            .unwrap();
        }
    }
    let work = storage.clip_image_backfill_work(2.0736).unwrap();
    assert_eq!(work.images, 2);
    // 8.2944 for the 4K row plus the assumed 1080p for the unsized one. A
    // count alone would have called these two images equal work; they are
    // not, by a factor of four.
    assert!((work.megapixels - (8.2944 + 2.0736)).abs() < 1e-6);

    storage
        .upsert_derived_index_job(&job(DerivedIndexKind::ClipImage, "uhd"))
        .unwrap();
    let work = storage.clip_image_backfill_work(2.0736).unwrap();
    assert_eq!(work.images, 1);
    assert!((work.megapixels - 2.0736).abs() < 1e-6);
}

#[test]
fn clip_orphan_scan_reclaims_a_row_the_delete_triggers_never_saw() {
    // `screenshots.image_hash` is UNIQUE and the capture path skips a hash
    // it already holds, so an image maps to exactly one screenshot. When
    // that screenshot is soft-deleted through the ordinary path the trigger
    // removes the derived rows inside the deleting transaction.
    //
    // The scan exists for rows that arrived some other way: a database
    // written before those triggers, or a step-7 import that committed for a
    // screenshot deleted after the snapshot was taken. Both are modelled
    // here by writing the ledger row directly, after the delete, which is
    // the one thing `upsert_derived_index_job` refuses to do.
    let (_temp, storage) = test_storage();
    {
        let guard = storage.db.lock().unwrap_or_else(|error| error.into_inner());
        guard
            .as_ref()
            .unwrap()
            .execute(
                "INSERT INTO screenshots (id, image_path, image_hash) VALUES (1, 'a', 'only')",
                [],
            )
            .unwrap();
    }
    storage
        .upsert_derived_index_job(&job(DerivedIndexKind::ClipImage, "only"))
        .unwrap();
    {
        let guard = storage.db.lock().unwrap_or_else(|error| error.into_inner());
        let conn = guard.as_ref().unwrap();
        conn.execute("UPDATE screenshots SET is_deleted = 1 WHERE id = 1", [])
            .unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM derived_index_jobs WHERE index_kind = 'clip_image'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0, "the delete trigger owns the ordinary path");

        conn.execute(
                "INSERT INTO derived_index_jobs (index_kind, subject_key, status, model_id,                  model_revision, embedding_version, source_fingerprint)                  VALUES ('clip_image', 'only', 'completed', 'm', 'r', 1, 'f')",
                [],
            )
            .unwrap();
    }
    assert_eq!(
        storage.reap_orphaned_clip_image_batch(10).unwrap(),
        (1, false)
    );
    let guard = storage.db.lock().unwrap();
    let jobs: i64 = guard
        .as_ref()
        .unwrap()
        .query_row("SELECT count(*) FROM derived_index_jobs", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(jobs, 0);
}

#[test]
fn clip_orphan_pages_pass_live_prefixes_and_retry_a_failed_page() {
    let (_temp, storage) = test_storage();
    let sql = |sql: &str| {
        storage
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    };
    sql(
        "INSERT INTO screenshots (image_path, image_hash) VALUES ('a','a'),('b','b'),('c','c');
         INSERT INTO derived_index_jobs
            (index_kind,subject_key,status,model_id,model_revision,embedding_version,source_fingerprint)
         VALUES ('clip_image','a','completed','m','r',1,'f'),
                ('clip_image','b','completed','m','r',1,'f'),
                ('clip_image','j','completed','m','r',1,'f'),
                ('clip_image','z','completed','m','r',1,'f');
         INSERT INTO derived_embeddings
            (index_kind,subject_key,dimensions,vector_f32,model_id,model_revision,embedding_version,source_fingerprint)
         VALUES ('clip_image','c',1,X'0000803F','m','r',1,'f'),
                ('clip_image','v',1,X'0000803F','m','r',1,'f'),
                ('clip_image','z',1,X'0000803F','m','r',1,'f'),
                ('semantic_text','z',1,X'0000803F','m','r',1,'f');
         CREATE TRIGGER reject_orphan_delete BEFORE DELETE ON derived_embeddings
         WHEN OLD.index_kind='clip_image' AND OLD.subject_key='v'
         BEGIN SELECT RAISE(ABORT, 'injected'); END;",
    );

    assert_eq!(
        storage.reap_orphaned_clip_image_batch(1).unwrap(),
        (0, true)
    );
    assert!(storage.reap_orphaned_clip_image_batch(1).is_err());
    sql("DROP TRIGGER reject_orphan_delete;");
    assert_eq!(
        storage.reap_orphaned_clip_image_batch(1).unwrap(),
        (1, true)
    );
    assert_eq!(
        storage.reap_orphaned_clip_image_batch(1).unwrap(),
        (2, true)
    );
    assert_eq!(
        storage.reap_orphaned_clip_image_batch(1).unwrap(),
        (0, false)
    );

    let guard = storage.db.lock().unwrap();
    let conn = guard.as_ref().unwrap();
    let remaining = |table: &str| -> String {
        conn.query_row(
            &format!(
                "SELECT group_concat(subject_key, ',') FROM (
                    SELECT subject_key FROM {table}
                    WHERE index_kind = 'clip_image' ORDER BY subject_key
                 )"
            ),
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(remaining("derived_index_jobs"), "a,b");
    assert_eq!(remaining("derived_embeddings"), "c");
    let ann_epoch: i64 = conn
        .query_row(
            "SELECT change_epoch FROM derived_ann_changes
             WHERE index_kind = 'clip_image' AND subject_key = 'z'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(ann_epoch, 2);
}

#[test]
fn only_jobs_a_worker_could_actually_pick_up_are_claimable() {
    let (_temp, storage) = test_storage();

    // Never started.
    let pending = job(DerivedIndexKind::SemanticText, "1");
    ensure_active_subject(&storage, &pending);
    storage.upsert_derived_index_job(&pending).unwrap();

    // Already leased by someone else.
    let processing = job(DerivedIndexKind::SemanticText, "2");
    queue_and_claim(&storage, &processing);

    // Failed with the budget intact and the backoff elapsed.
    let retryable = job(DerivedIndexKind::SemanticText, "3");
    let lease = queue_and_claim(&storage, &retryable);
    storage
        .mark_derived_index_job_failed(&retryable, &lease, "embed_failed", "boom", None)
        .unwrap();

    // Failed with the backoff still running.
    let backing_off = job(DerivedIndexKind::SemanticText, "4");
    let lease = queue_and_claim(&storage, &backing_off);
    storage
        .mark_derived_index_job_failed(
            &backing_off,
            &lease,
            "embed_failed",
            "boom",
            Some("9999-12-31 23:59:59"),
        )
        .unwrap();

    let claimable = storage
        .claimable_derived_index_jobs(DerivedIndexKind::SemanticText, 5, 100)
        .unwrap();
    let subjects: Vec<&str> = claimable
        .iter()
        .map(|record| record.spec.subject_key.as_str())
        .collect();
    assert_eq!(subjects, vec!["1", "3"]);

    // A spent retry budget stops the job being claimable: nothing picks it
    // up again on its own, which is what the diagnostic calls stalled.
    let starved: Vec<String> = storage
        .claimable_derived_index_jobs(DerivedIndexKind::SemanticText, 1, 100)
        .unwrap()
        .into_iter()
        .map(|record| record.spec.subject_key)
        .collect();
    assert_eq!(starved, vec!["1".to_string()]);

    let backlog = storage
        .derived_index_backlog(DerivedIndexKind::SemanticText, 1)
        .unwrap();
    // Only the never-started job is still claimable at a budget of one; both
    // failures have spent it, and a spent budget is what `exhausted` counts.
    // The leased job is neither: someone is holding it right now.
    assert_eq!(backlog.claimable, 1);
    assert_eq!(backlog.ready, 1);
    assert_eq!(backlog.exhausted, 2);
    assert!(backlog.oldest_claimable_age_secs.is_some());

    // With the real budget the retryable failure is claimable again, and so
    // is the one still inside its backoff: this figure is queue depth, not
    // what a worker could lease this instant. Nothing is stalled.
    let generous = storage
        .derived_index_backlog(DerivedIndexKind::SemanticText, 5)
        .unwrap();
    assert_eq!(generous.claimable, 3);
    assert_eq!(generous.ready, 2);
    assert_eq!(
        storage
            .ready_index_job_count(DerivedIndexKind::SemanticText)
            .unwrap(),
        generous.ready
    );
    assert_eq!(generous.exhausted, 0);

    // A different index kind must not leak into either number.
    let clip = storage
        .derived_index_backlog(DerivedIndexKind::ClipImage, 5)
        .unwrap();
    assert_eq!(clip, DerivedIndexBacklog::default());
}

#[test]
fn claimable_jobs_keep_global_order_and_limit_across_retry_and_pending_states() {
    let (_temp, storage) = test_storage();
    for (subject, status, updated, attempts, retry) in [
        ("1", "pending", "2026-01-02 00:00:00", 0, None),
        ("2", "failed", "2026-01-01 00:00:00", 1, None),
        ("3", "waiting_for_auth", "2026-01-01 00:00:00", 0, None),
        ("4", "failed", "2025-01-01 00:00:00", 5, None),
        (
            "5",
            "pending",
            "2024-01-01 00:00:00",
            0,
            Some("9999-12-31 23:59:59"),
        ),
    ] {
        let spec = job(DerivedIndexKind::SemanticText, subject);
        ensure_active_subject(&storage, &spec);
        storage.upsert_derived_index_job(&spec).unwrap();
        let guard = storage.db.lock().unwrap();
        guard
            .as_ref()
            .unwrap()
            .execute(
                "UPDATE derived_index_jobs SET status=?2,updated_at=?3,attempts=?4,next_retry_at=?5
             WHERE index_kind='semantic_text' AND subject_key=?1",
                params![subject, status, updated, attempts, retry],
            )
            .unwrap();
    }
    let subjects = |limit| {
        storage
            .claimable_derived_index_jobs(DerivedIndexKind::SemanticText, 5, limit)
            .unwrap()
            .into_iter()
            .map(|record| record.spec.subject_key)
            .collect::<Vec<_>>()
    };
    assert_eq!(subjects(2), ["2", "3"]);
    assert_eq!(subjects(100), ["2", "3", "1"]);
}

#[test]
fn a_one_job_claim_does_not_sort_or_scan_a_large_ready_queue() {
    use rusqlite::StatementStatus;

    let (_temp, storage) = test_storage();
    let guard = storage.db.lock().unwrap();
    let conn = guard.as_ref().unwrap();
    conn.execute_batch(
        "WITH RECURSIVE n(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM n WHERE id<10000)
         INSERT INTO derived_index_jobs
            (index_kind,subject_key,status,model_id,model_revision,embedding_version,source_fingerprint,updated_at)
         SELECT 'semantic_text',printf('%05d',id),'pending','m','r',1,'f','2026-01-01 00:00:00' FROM n;",
    )
    .unwrap();
    let mut statement = conn.prepare(&claimable_jobs_sql()).unwrap();
    let subjects = statement
        .query_map(params!["semantic_text", 5, 1], |row| {
            row.get::<_, String>(0)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(subjects, ["00001"]);
    assert_eq!(statement.get_status(StatementStatus::Sort), 0);
    assert_eq!(statement.get_status(StatementStatus::FullscanStep), 0);
    let steps = statement.get_status(StatementStatus::VmStep);
    assert!(steps < 200, "a LIMIT 1 claim took {steps} VM steps");
}

#[test]
fn the_ready_probe_respects_backoff_retry_budget_and_index_kind() {
    let (_temp, storage) = test_storage();
    {
        let guard = storage.db.lock().unwrap();
        guard.as_ref().unwrap().execute_batch(
            "INSERT INTO derived_index_jobs
                (index_kind,subject_key,status,model_id,model_revision,embedding_version,source_fingerprint,attempts,next_retry_at)
             VALUES ('semantic_text','1','failed','m','r',1,'f',5,NULL),
                    ('semantic_text','2','pending','m','r',1,'f',0,'9999-12-31 23:59:59'),
                    ('semantic_text','3','waiting_for_auth','m','r',1,'f',0,'9999-12-31 23:59:59'),
                    ('semantic_text','4','processing','m','r',1,'f',0,NULL),
                    ('clip_image','other','pending','m','r',1,'f',0,NULL);",
        ).unwrap();
    }
    let assert_ready = |expected| {
        assert_eq!(
            storage
                .has_ready_derived_index_jobs(DerivedIndexKind::SemanticText, 5)
                .unwrap(),
            expected,
        );
        assert_eq!(
            storage
                .derived_index_backlog(DerivedIndexKind::SemanticText, 5)
                .unwrap()
                .ready
                > 0,
            expected,
        );
    };
    assert_ready(false);
    assert!(storage
        .has_ready_derived_index_jobs(DerivedIndexKind::ClipImage, 5)
        .unwrap());
    {
        let guard = storage.db.lock().unwrap();
        guard.as_ref().unwrap().execute(
            "UPDATE derived_index_jobs SET next_retry_at=NULL WHERE index_kind='semantic_text' AND subject_key='3'",
            [],
        ).unwrap();
    }
    assert_ready(true);
    {
        let guard = storage.db.lock().unwrap();
        guard.as_ref().unwrap().execute_batch(
            "UPDATE derived_index_jobs SET status='completed' WHERE index_kind='semantic_text' AND subject_key='3';
             UPDATE derived_index_jobs SET attempts=4 WHERE index_kind='semantic_text' AND subject_key='1';",
        ).unwrap();
    }
    assert_ready(true);
    {
        let guard = storage.db.lock().unwrap();
        guard.as_ref().unwrap().execute(
            "UPDATE derived_index_jobs SET next_retry_at='9999-12-31 23:59:59' WHERE index_kind='semantic_text' AND subject_key='1'",
            [],
        ).unwrap();
    }
    assert_ready(false);
}

#[test]
fn index_candidates_are_screenshots_with_text_no_ledger_row_and_inside_retention() {
    let (_temp, storage) = test_storage();
    for id in [10, 11, 12, 13] {
        insert_screenshot_with_ocr(&storage, id);
    }
    // 11 already has a ledger row, 12 aged out, 13 was deleted.
    let queued = job(DerivedIndexKind::SemanticText, "11");
    storage.upsert_derived_index_job(&queued).unwrap();
    backdate_screenshot(&storage, 12, "-40 days");
    {
        let guard = storage.db.lock().unwrap_or_else(|error| error.into_inner());
        guard
            .as_ref()
            .unwrap()
            .execute("UPDATE screenshots SET is_deleted = 1 WHERE id = 13", [])
            .unwrap();
    }
    // A screenshot with no OCR row at all is not part of the corpus.
    {
        let guard = storage.db.lock().unwrap_or_else(|error| error.into_inner());
        guard
                .as_ref()
                .unwrap()
                .execute(
                    "INSERT INTO screenshots (id, image_path, image_hash) VALUES (14, '14.enc', 'hash-14')",
                    [],
                )
                .unwrap();
    }

    let candidates = storage
        .list_semantic_text_index_candidates("-30 days", 100)
        .unwrap();
    assert_eq!(candidates, vec![10]);
}

#[test]
fn automatic_repair_advances_across_empty_pages_and_resumes_without_skipping_ties() {
    let (_temp, storage) = test_storage();
    let kind = DerivedIndexKind::ClipImage;
    let execute = |sql: &str| {
        storage
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .execute_batch(sql)
            .unwrap()
    };
    // One timestamp spans many pages. Only a very old row and an undated
    // legacy import are missing from the ledger.
    execute("WITH RECURSIVE rows(id) AS (VALUES(1) UNION ALL SELECT id+1 FROM rows WHERE id<2304)
             INSERT INTO screenshots(id,image_path,image_hash,created_at)
                SELECT id,id||'.enc','h'||id,datetime('now','-30 days') FROM rows;
             INSERT INTO screenshots(id,image_path,image_hash,created_at) VALUES (2305,'null','undated',NULL);
             INSERT INTO ocr_results(screenshot_id,text_hash) SELECT id,'text'||id FROM screenshots;
             INSERT INTO derived_index_jobs(index_kind,subject_key,status,model_id,model_revision,embedding_version,source_fingerprint)
             SELECT 'clip_image',image_hash,'completed','m','r',1,'f' FROM screenshots WHERE id NOT IN (1,2305);");
    // Progress calls can accumulate across executions of a cached statement.
    // Measure the delta of each page, including all its component seeks.
    let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = ticks.clone();
    storage
        .db
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .progress_handler(
            1000,
            Some(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
    let next = || {
        use std::sync::atomic::Ordering;
        let start = ticks.load(Ordering::Relaxed);
        let page = storage
            .automatic_repair_page(kind, None, false)
            .unwrap()
            .unwrap();
        let cost = ticks.load(Ordering::Relaxed) - start;
        assert!(cost < 15, "a tied page took {cost} thousand VM steps");
        page
    };
    let writes = || storage.db.lock().unwrap().as_ref().unwrap().total_changes();
    let start = writes();
    for _ in 0..16 {
        let page = next();
        assert!(page.hashes.is_empty());
        storage.finish_repair_page(&page).unwrap();
    }
    assert_eq!(
        writes() - start,
        1,
        "do not journal a checkpoint for each page"
    );
    *storage.index_repair.lock().unwrap() = Default::default();
    let cursor = next();
    assert!(cursor.hashes.is_empty());
    storage.finish_repair_page(&cursor).unwrap();
    let candidate = next();
    assert_eq!(candidate.hashes, ["h1"]);
    assert_eq!(
        next().hashes,
        ["h1"],
        "interruptions must replay the unfinished page"
    );
    storage.finish_repair_page(&candidate).unwrap();
    let legacy = next();
    assert_eq!(legacy.hashes, ["undated"]);
    storage.finish_repair_page(&legacy).unwrap();
    let end = writes();
    for _ in 0..30 {
        assert!(storage
            .automatic_repair_page(kind, None, false)
            .unwrap()
            .is_none());
    }
    assert_eq!(writes(), end);
    assert_eq!(
        storage.list_clip_image_index_candidates(None, 10).unwrap(),
        ["h1", "undated"]
    );
    execute(
        "INSERT INTO screenshots(id,image_path,image_hash)VALUES(2306,'new','new');
             INSERT INTO ocr_results(screenshot_id,text_hash)VALUES(2306,'new');",
    );
    *storage.index_repair.lock().unwrap() = Default::default();
    let fresh = next();
    assert_eq!(fresh.hashes, ["new"]);
    storage
        .publish_missing_jobs(&fresh, &[(&job(kind, "new"), true)], "empty", "no text")
        .unwrap();
    storage.finish_repair_page(&fresh).unwrap();
    assert!(storage
        .automatic_repair_page(kind, None, false)
        .unwrap()
        .is_none());
    assert!(storage
        .automatic_repair_page(kind, Some("-7 days"), false)
        .unwrap()
        .unwrap()
        .hashes
        .is_empty());
    // Publication from a prior database must not advance another database.
    let stale = next();
    storage.bump_db_generation();
    execute("DELETE FROM app_metadata WHERE key='clip_repair_cursor_v1'");
    let end = writes();
    storage.finish_repair_page(&stale).unwrap();
    assert_eq!(writes(), end);
    let _reader = storage.foreground_db_read().unwrap();
    assert!(storage
        .automatic_repair_page(kind, None, false)
        .unwrap()
        .is_none());
}

#[test]
fn automatic_retry_probe_skips_exhausted_and_future_jobs() {
    let (_temp, storage) = test_storage();
    let guard = storage.db.lock().unwrap();
    let conn = guard.as_ref().unwrap();
    conn.execute_batch("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10000)
        INSERT INTO derived_index_jobs(index_kind,subject_key,status,attempts,next_retry_at,model_id,model_revision,embedding_version,source_fingerprint)
        SELECT 'clip_image',printf('%05d',i),CASE WHEN i%3=0 THEN 'pending' ELSE 'failed' END,
          CASE WHEN i%3=1 THEN 5 ELSE 1 END, CASE WHEN i%3!=1 THEN '9999-12-31 00:00:00' END,'m','r',1,'f' FROM n;").unwrap();
    let mut stmt = conn.prepare(&ready_jobs_sql(5)).unwrap();
    let ready: bool = stmt
        .query_row(params!["clip_image", 5], |row| row.get(0))
        .unwrap();
    assert!(!ready);
    assert!(stmt.get_status(rusqlite::StatementStatus::VmStep) < 250);
    drop(stmt);
    let mut count = conn.prepare(&ready_range_sql(true)).unwrap();
    assert_eq!(
        count
            .query_row(params!["clip_image", 5], |row| row.get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert!(count.get_status(rusqlite::StatementStatus::VmStep) < 250);
    drop(count);
    drop(guard);
    let backlog = storage
        .derived_index_backlog(DerivedIndexKind::ClipImage, 5)
        .unwrap();
    assert_eq!(
        (backlog.ready, backlog.claimable, backlog.exhausted),
        (0, 6666, 3334)
    );
    let extended = storage
        .derived_index_backlog(DerivedIndexKind::ClipImage, 6)
        .unwrap();
    assert_eq!(
        (extended.ready, extended.claimable, extended.exhausted),
        (3334, 10000, 0)
    );
    assert!(storage
        .has_ready_derived_index_jobs(DerivedIndexKind::ClipImage, 6)
        .unwrap());
    storage
        .reset_derived_index_retries(DerivedIndexKind::ClipImage)
        .unwrap();
    assert!(storage
        .has_ready_derived_index_jobs(DerivedIndexKind::ClipImage, 5)
        .unwrap());
}

#[test]
fn publishing_a_repair_page_preserves_concurrent_leases_and_deletions() {
    let (_temp, storage) = test_storage();
    let kind = DerivedIndexKind::ClipImage;
    let specs = ["queued", "empty", "busy", "deleted", "edited"].map(|hash| job(kind, hash));
    for spec in &specs {
        ensure_active_subject(&storage, spec);
    }
    let execute = |sql: &str| {
        storage
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .execute_batch(sql)
            .unwrap()
    };
    execute(
        "INSERT INTO ocr_results(screenshot_id,text_hash) SELECT id,'text'||id FROM screenshots",
    );
    let page = storage
        .automatic_repair_page(kind, None, false)
        .unwrap()
        .unwrap();
    let token = queue_and_claim(&storage, &specs[2]);
    execute("UPDATE screenshots SET is_deleted=1 WHERE image_hash='deleted';
        INSERT INTO ocr_results(screenshot_id,text_hash) SELECT id,'changed' FROM screenshots WHERE image_hash='edited'");
    let jobs = [
        (&specs[0], true),
        (&specs[1], false),
        (&specs[2], false),
        (&specs[3], true),
        (&specs[4], false),
    ];
    let publish = || storage.publish_missing_jobs(&page, &jobs, "no_text", "no text");
    assert_eq!(publish().unwrap(), (1, 1));
    let writes = || storage.db.lock().unwrap().as_ref().unwrap().total_changes();
    let before = writes();
    assert_eq!(publish().unwrap(), (0, 0));
    assert_eq!(writes(), before);
    storage
        .mark_derived_index_job_failed(&specs[2], &token, "failure", "after repair", None)
        .unwrap();
    assert!(storage
        .get_derived_index_job(kind, "deleted")
        .unwrap()
        .is_none());
    assert!(storage
        .get_derived_index_job(kind, "edited")
        .unwrap()
        .is_none());
    storage.bump_db_generation();
    assert!(publish().is_err());
}
