use super::*;
use crate::credential_manager::{cng_tests::storage_credentials, wrap_storage_domain_key};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{codecs::jpeg::JpegEncoder, ExtendedColorType, RgbImage};
use tempfile::TempDir;

pub(in crate::storage) fn seed(storage: &StorageState, count: usize) -> Vec<Vec<u8>> {
    let dir = storage.screenshot_dir.lock().unwrap().clone();
    std::fs::create_dir_all(&dir).unwrap();
    let mut rgb = RgbImage::new(192, 128);
    let mut x = 27u32;
    for v in rgb.as_mut() {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        *v = (x >> 24) as u8;
    }
    let mut jpg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpg, 65)
        .encode(rgb.as_raw(), 192, 128, ExtendedColorType::Rgb8)
        .unwrap();
    let mut all = Vec::new();
    for id in 1..=count {
        // A different legal JPEG comment preserves the same entropy-coded scan.
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xfe, 0, 3, id as u8];
        bytes.extend_from_slice(&jpg[2..]);
        let key = rand::random::<[u8; 32]>();
        let path = format!("screenshots/archive-test-{id}.jpg.enc");
        std::fs::write(
            storage.resolve_image_path(&path),
            encrypt_with_master_key(&key, &bytes).unwrap(),
        )
        .unwrap();
        let wrapped = wrap_storage_domain_key(&storage.credential_state, &key).unwrap();
        let guard = storage.db.lock().unwrap();
        guard.as_ref().unwrap().execute("INSERT INTO screenshots(id,image_path,image_hash,content_key_encrypted,width,height,status,created_at)
            VALUES(?1,?2,?3,?4,192,128,'committed','2024-01-01 00:00:00')",params![id as i64,path,format!("hash-{id}"),wrapped]).unwrap();
        all.push(bytes);
    }
    all
}

fn fixture() -> (TempDir, StorageState) {
    let dir = TempDir::new().unwrap();
    let storage = StorageState::new(dir.path().into(), storage_credentials(dir.path()));
    let conn = Connection::open_in_memory().unwrap();
    storage.init_tables(&conn).unwrap();
    *storage.db.lock().unwrap() = Some(conn);
    (dir, storage)
}

fn read(s: &StorageState, id: i64) -> Vec<u8> {
    STANDARD.decode(s.read_image_by_id(id).unwrap().0).unwrap()
}

#[test]
fn archive_probes_seek_paths_and_only_walk_the_pending_window() {
    let (_dir, s) = fixture();
    let guard = s.db.lock().unwrap();
    let conn = guard.as_ref().unwrap();
    for analyzed in [false, true] {
        if analyzed {
            conn.execute_batch("ANALYZE").unwrap();
        }
        for (query, index) in [
            (
                worker::SHARED_PATH_SQL,
                "idx_screenshots_live_image_path (image_path=?)",
            ),
            (worker::WINDOW_SQL, "idx_image_archive_pending"),
        ] {
            let mut plan = conn
                .prepare(&format!("EXPLAIN QUERY PLAN {query}"))
                .unwrap();
            let args = rusqlite::params_from_iter(std::iter::repeat_n(
                rusqlite::types::Null,
                plan.parameter_count(),
            ));
            let details = plan
                .query_map(args, |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .join("\n");
            assert!(details.contains(index), "{details}");
            assert!(!details.contains("TEMP B-TREE"), "{details}");
        }
    }
}

#[test]
fn session_count_includes_only_committed_smaller_images() {
    let (_dir, s) = fixture();
    seed(&s, 4);
    let raw = s.archive_source(1, false).unwrap().unwrap();
    let key = s.archive_key(&raw).unwrap();
    std::fs::write(
        s.resolve_image_path(&raw.path),
        encrypt_with_master_key(&key, b"tiny").unwrap(),
    )
    .unwrap();
    let missing = s.archive_source(2, false).unwrap().unwrap();
    std::fs::remove_file(s.resolve_image_path(&missing.path)).unwrap();
    let mut migration = Migration::default();
    let mut visits = 0;
    while migration.step(&s, s.db_generation()).unwrap() != 0 {
        visits += 1;
    }
    assert_eq!(visits, 4);
    assert_eq!(s.archive_source(1, false).unwrap().unwrap().path, raw.path);
    assert_eq!(
        s.archive_source(2, false).unwrap().unwrap().parent,
        Some(-1)
    );
    let published = [3, 4]
        .into_iter()
        .filter(|id| {
            let path = s.archive_source(*id, false).unwrap().unwrap().path;
            path.ends_with(FULL) || path.ends_with(PATCH)
        })
        .count() as u64;
    assert!(published > 0);
    assert_eq!(migration.optimized_images, published);
    let mut resumed = Migration::default();
    assert_eq!(resumed.step(&s, s.db_generation()).unwrap(), 0);
    assert_eq!(resumed.optimized_images, 0);
}

#[test]
fn persisted_dictionary_uses_the_same_bits_across_word_and_tail_boundaries() {
    let source = (0u8..33).map(|n| n.wrapping_mul(147)).collect::<Vec<_>>();
    for n in 1..=source.len() {
        let bytes = &source[..n];
        let mut expected = Vec::new();
        for shift in 1..8 {
            expected.extend(
                bytes
                    .windows(2)
                    .map(|p| (p[0] << shift) | (p[1] >> (8 - shift))),
            );
        }
        expected.extend_from_slice(bytes);
        assert_eq!(*codec::aligned(bytes).unwrap(), expected);
    }
}

#[test]
fn cached_base_ciphertext_avoids_file_reads_and_rechecks_authorization_and_versions() {
    let (_dir, storage) = fixture();
    seed(&storage, 1);
    storage.archive_window_for_test().unwrap();
    let base = storage.archive_source(1, false).unwrap().unwrap();
    let permit = storage
        .rewrite_budget
        .acquire(&storage.foreground_db_activity)
        .unwrap();
    let mut cached = None;
    let first = storage
        .archive_dictionary_cached(&base, &mut cached)
        .unwrap();
    let reads_after_first = permit.usage().io.read_bytes;
    assert!(reads_after_first > 0);
    assert!(cached.as_ref().unwrap().bytes.len() <= codec::MAX_ANCHOR + 28);
    let second = storage
        .archive_dictionary_cached(&base, &mut cached)
        .unwrap();
    assert_eq!(*second, *first);
    assert_eq!(permit.usage().io.read_bytes, reads_after_first);

    storage.credential_state.invalidate_session();
    assert!(storage
        .archive_dictionary_cached(&base, &mut cached)
        .is_err());
    storage.credential_state.update_auth_time();
    let pixels = RgbImage::new(192, 128);
    let mut png = std::io::Cursor::new(Vec::new());
    pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
    storage
        .save_edited_screenshot_image(1, "hash-1", storage.db_generation(), png.get_ref(), &pixels)
        .unwrap();
    assert!(storage
        .archive_dictionary_cached(&base, &mut cached)
        .is_err());
    assert!(cached.is_none());
}

#[test]
fn outside_legacy_paths_are_settled_without_repeated_encoding_or_retries() {
    let (dir, storage) = fixture();
    let original = seed(&storage, 1);
    let source = storage.archive_source(1, false).unwrap().unwrap();
    let outside = dir.path().join("outside.jpg.enc");
    std::fs::rename(storage.resolve_image_path(&source.path), &outside).unwrap();
    {
        let guard = storage.db.lock().unwrap();
        guard
            .as_ref()
            .unwrap()
            .execute(
                "UPDATE screenshots SET image_path=?1 WHERE id=1",
                [outside.to_string_lossy().as_ref()],
            )
            .unwrap();
    }
    let permit = storage
        .rewrite_budget
        .acquire(&storage.foreground_db_activity)
        .unwrap();
    let mut migration = Migration::default();
    assert_eq!(
        migration.step(&storage, storage.db_generation()).unwrap(),
        1
    );
    assert_eq!(
        permit.usage().io.read_bytes,
        0,
        "an unsupported file should not be read or encoded"
    );
    assert_eq!(
        migration.step(&storage, storage.db_generation()).unwrap(),
        0
    );
    assert_eq!(migration.optimized_images, 0);
    let current = storage.archive_source(1, false).unwrap().unwrap();
    assert_eq!(current.parent, Some(0));
    assert_eq!(current.path, outside.to_string_lossy().to_string());
    let retries: i64 = storage
        .db
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .query_row("SELECT count(*) FROM image_archive_retry", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(retries, 0);
    assert_eq!(read(&storage, 1), original[0]);
}

#[test]
fn cached_ciphertext_does_not_hide_changed_or_missing_base_files() {
    let (_dir, storage) = fixture();
    seed(&storage, 1);
    storage.archive_window_for_test().unwrap();
    let base = storage.archive_source(1, false).unwrap().unwrap();
    let path = storage.resolve_image_path(&base.path);
    let original = std::fs::read(&path).unwrap();
    let mut cached = None;
    storage
        .archive_dictionary_cached(&base, &mut cached)
        .unwrap();
    std::fs::write(&path, b"damaged base").unwrap();
    assert!(storage
        .archive_dictionary_cached(&base, &mut cached)
        .is_err());
    assert!(cached.is_none());
    std::fs::write(&path, original).unwrap();
    storage
        .archive_dictionary_cached(&base, &mut cached)
        .unwrap();
    assert!(cached.is_some());
    std::fs::remove_file(path).unwrap();
    assert!(storage
        .archive_dictionary_cached(&base, &mut cached)
        .is_err());
    assert!(cached.is_none());
}

#[test]
fn archiving_preserves_processing_revisions_and_completed_image_indexes() {
    use crate::storage::{
        DerivedEmbeddingWrite, DerivedIndexJobSpec, DerivedIndexJobStatus, DerivedIndexKind,
    };

    let (_dir, storage) = fixture();
    seed(&storage, 1);
    let spec = DerivedIndexJobSpec {
        index_kind: DerivedIndexKind::ClipImage,
        subject_key: "hash-1".into(),
        model_id: "model".into(),
        model_revision: "revision".into(),
        embedding_version: 1,
        source_fingerprint: "original-image".into(),
    };
    storage.upsert_derived_index_job(&spec).unwrap();
    let lease_token = storage.mark_derived_index_job_processing(&spec).unwrap();
    storage
        .commit_derived_embedding(&DerivedEmbeddingWrite {
            job: spec.clone(),
            lease_token,
            vector: vec![1.0, 0.0],
        })
        .unwrap();
    let revisions = storage
        .archive_scoring_source_revisions(storage.db_generation(), &[1])
        .unwrap();
    storage.archive_window_for_test().unwrap();
    assert_eq!(
        storage
            .archive_scoring_source_revisions(storage.db_generation(), &[1])
            .unwrap(),
        revisions
    );
    let current = storage
        .get_derived_index_job(DerivedIndexKind::ClipImage, "hash-1")
        .unwrap()
        .unwrap();
    assert_eq!(current.status, DerivedIndexJobStatus::Completed);
    assert_eq!(current.spec, spec);
    assert!(storage
        .get_query_visible_embedding(DerivedIndexKind::ClipImage, "hash-1")
        .unwrap()
        .is_some());
    assert!(!storage
        .has_ready_derived_index_jobs(DerivedIndexKind::ClipImage, 5)
        .unwrap());
}

#[test]
fn bounded_newer_base_detaches_only_live_survivors_and_preserves_legacy_paths() {
    let (_dir, s) = fixture();
    let images = seed(&s, 11);
    s.archive_window_for_test().unwrap();
    let root = s.archive_source(11, false).unwrap().unwrap();
    let n = |id| {
        s.db.lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM screenshots WHERE archive_base=?1 AND is_deleted=0",
                [id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(n(11), MAX_CHILDREN as i64);
    for id in 1..=11 {
        assert_eq!(read(&s, id), images[id as usize - 1]);
    }
    assert_eq!(
        STANDARD
            .decode(
                s.read_image("screenshots/archive-test-9.jpg.enc")
                    .unwrap()
                    .0
            )
            .unwrap(),
        images[8]
    );
    s.soft_delete_screenshots(&[11, 10]).unwrap();
    // Locked cleanup still drops the co-deleted leaf. The protected base
    // stays queued until its remaining live children can be materialized.
    s.credential_state.invalidate_session();
    assert_eq!(s.process_screenshot_delete_batch(32).unwrap(), 1);
    assert!(s.resolve_image_path(&root.path).exists());
    s.credential_state.update_auth_time();
    assert_eq!(s.process_screenshot_delete_batch(32).unwrap(), 1);
    assert!(!s.resolve_image_path(&root.path).exists());
    for id in 1..=9 {
        assert_eq!(read(&s, id), images[id as usize - 1]);
    }
    assert_eq!(n(11), 0);
    // Removing the remainder includes every member of the other star.
    s.soft_delete_screenshots(&(1..=9).collect::<Vec<_>>())
        .unwrap();
    s.credential_state.invalidate_session();
    assert_eq!(s.process_screenshot_delete_batch(32).unwrap(), 9);
}

#[test]
fn failed_redaction_keeps_old_base_and_retry_preserves_every_child() {
    let (_dir, s) = fixture();
    let original = seed(&s, 4);
    s.archive_window_for_test().unwrap();
    let child = s.archive_source(3, false).unwrap().unwrap();
    let root = s.archive_source(4, false).unwrap().unwrap();
    let path = s.resolve_image_path(&child.path);
    let encrypted = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"damaged archive").unwrap();
    let pixels = RgbImage::new(192, 128);
    let mut png = std::io::Cursor::new(Vec::new());
    pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let edit =
        || s.save_edited_screenshot_image(4, "hash-4", s.db_generation(), png.get_ref(), &pixels);
    assert!(edit().is_err());
    assert!(s.resolve_image_path(&root.path).exists());
    assert_eq!(read(&s, 4), original[3]);
    std::fs::write(&path, encrypted).unwrap();
    edit().unwrap();
    assert_eq!(read(&s, 4), *png.get_ref());
    assert!(!s.resolve_image_path(&root.path).exists());
    for id in 1..=3 {
        assert_eq!(read(&s, id), original[id as usize - 1]);
    }
    assert!(s.read_image_version(4, "hash-4").is_err());
}

#[test]
fn migration_prepared_before_redaction_cannot_recreate_retired_image_bytes() {
    let (_dir, s) = fixture();
    let original = seed(&s, 1);
    let old = s.archive_source(1, false).unwrap().unwrap();
    let key = s.archive_key(&old).unwrap();
    let pixels = RgbImage::new(192, 128);
    let mut png = std::io::Cursor::new(Vec::new());
    pixels.write_to(&mut png, image::ImageFormat::Png).unwrap();
    s.save_edited_screenshot_image(1, "hash-1", s.db_generation(), png.get_ref(), &pixels)
        .unwrap();
    let _writer = s.image_archive_writer.lock().unwrap();
    assert!(!s.publish_archive(&old, None, &original[0], &key).unwrap());
    for obsolete in family(&old.path) {
        assert!(!s.resolve_image_path(&obsolete).exists());
    }
    assert_eq!(read(&s, 1), *png.get_ref());
}
