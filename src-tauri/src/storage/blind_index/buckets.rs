use super::*;

const BUCKET_PAIRS: usize = 256;

// Sorted pages are already adjacent in HMAC order. Combine neighbouring
// generations by the leading 9 bits of the digest before updating a multi-page
// historical bitmap. At most 512 * 256 * 44 = 5.5 MiB of additional records.
// A lookup uses one integer primary-key seek per distinct prefix.
pub(super) fn prefix_of(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]]) >> 7
}

fn bucket_records(prefix: u16, bytes: &[u8]) -> Result<&[Pair], String> {
    let pairs = parse_records(bytes, BUCKET_PAIRS)?;
    if prefix_of(&pairs[0]) != prefix || prefix_of(&pairs[pairs.len() - 1]) != prefix {
        return Err("Misplaced blind posting bucket".into());
    }
    Ok(pairs)
}

impl BlindIndex<'_> {
    pub(super) fn enable_buckets(&mut self) -> Result<(), String> {
        if self.recent == RecentLayout::Buckets {
            return Ok(());
        }
        self.conn
            .execute_batch(
                "CREATE TABLE blind_bitmap_buckets(
                prefix INTEGER PRIMARY KEY CHECK(prefix BETWEEN 0 AND 511),
                first_row INTEGER NOT NULL, last_row INTEGER NOT NULL,
                pairs BLOB NOT NULL CHECK(length(pairs) BETWEEN 44 AND 11264 AND length(pairs)%44=0)
             );
             CREATE INDEX blind_bucket_bounds ON blind_bitmap_buckets(last_row,first_row);
             DROP VIEW blind_bitmap_index;
             CREATE VIEW blind_bitmap_index AS
                SELECT token_hash, carbonpaper_blind_index_v4_required() AS postings_blob
                FROM blind_bitmap_inline
                UNION ALL
                SELECT token_hash, carbonpaper_blind_index_v4_required() AS postings_blob
                FROM blind_bitmap_directory;",
            )
            .map_err(|e| error("create posting buckets", e))?;
        if self
            .conn
            .execute(
                "UPDATE app_metadata SET value=?1 WHERE key=?2 AND value=?3",
                params![BUCKET_VERSION, FORMAT_KEY, RECENT_VERSION],
            )
            .map_err(|e| error("publish posting buckets", e))?
            != 1
        {
            return Err("Missing prior blind index format".into());
        }
        self.recent = RecentLayout::Buckets;
        Ok(())
    }

    pub(super) fn write_bucket(&self, prefix: u16, pairs: &[Pair]) -> Result<(), String> {
        if pairs.is_empty() {
            self.conn
                .execute("DELETE FROM blind_bitmap_buckets WHERE prefix=?1", [prefix])
                .map_err(|e| error("delete empty bucket", e))?;
            return Ok(());
        }
        let (first, last) = pairs
            .iter()
            .map(row_base)
            .fold((u32::MAX, 0u32), |(lo, hi), row| {
                (lo.min(row), hi.max(row | 63))
            });
        self.conn
            .prepare_cached(
                "INSERT INTO blind_bitmap_buckets(prefix,first_row,last_row,pairs)
                 VALUES(?1,?2,?3,?4)
                 ON CONFLICT(prefix) DO UPDATE SET first_row=excluded.first_row,
                    last_row=excluded.last_row,pairs=excluded.pairs",
            )
            .and_then(|mut stmt| stmt.execute(params![prefix, first, last, pairs.as_flattened()]))
            .map_err(|e| error("write posting bucket", e))?;
        Ok(())
    }

    pub(super) fn publish_pairs(
        &self,
        pairs: &[Pair],
        stats: &mut MutationStats,
    ) -> Result<(), String> {
        for group in pairs.chunk_by(|a, b| a[..32] == b[..32]) {
            let ids = group.iter().flat_map(members).collect();
            self.add(&hex::encode(&group[0][..32]), &ids, stats)?;
        }
        Ok(())
    }

    pub(super) fn merge_bucket(
        &self,
        input: &[Pair],
        stats: &mut MutationStats,
    ) -> Result<(), String> {
        let prefix = prefix_of(&input[0]);
        let bytes: Option<Vec<u8>> = self
            .conn
            .prepare_cached("SELECT pairs FROM blind_bitmap_buckets WHERE prefix=?1")
            .and_then(|mut st| st.query_row([prefix], |r| r.get(0)).optional())
            .map_err(|e| error("load posting bucket", e))?;
        let mut pairs = input.to_vec();
        if let Some(bytes) = bytes {
            pairs.extend_from_slice(bucket_records(prefix, &bytes)?);
            merge_pairs(&mut pairs);
        }
        if pairs.len() > BUCKET_PAIRS {
            // A single bitmap update can free several aligned groups. Prefer
            // those terms to one-off matches, but cap the preference so very
            // common terms have time to accumulate between updates. Break
            // ties by age. No more than 64 historical terms per page.
            let mut groups = pairs
                .chunk_by(|a, b| a[..32] == b[..32])
                .collect::<Vec<_>>();
            groups.sort_unstable_by_key(|g| (std::cmp::Reverse(g.len().min(4)), row_base(&g[0])));
            let mut n = pairs.len();
            let mut retained = Vec::with_capacity(BUCKET_PAIRS);
            for group in groups {
                if n > BUCKET_PAIRS {
                    self.publish_pairs(group, stats)?;
                    n -= group.len();
                } else {
                    retained.extend_from_slice(group);
                }
            }
            retained.sort_unstable();
            pairs = retained;
        }
        self.write_bucket(prefix, &pairs)
    }

    pub(super) fn visit_buckets(
        &self,
        prefixes: &[u16],
        mut visit: impl FnMut(u16, &[Pair]) -> Result<(), String>,
    ) -> Result<(), String> {
        if prefixes.is_empty() {
            return Ok(());
        }
        let args = vec!["?"; prefixes.len()].join(",");
        let mut stmt = self
            .conn
            .prepare_cached(&format!(
                "SELECT prefix,pairs FROM blind_bitmap_buckets WHERE prefix IN ({args})"
            ))
            .map_err(|e| error("prepare bucket lookup", e))?;
        let mut rows = stmt
            .query(rusqlite::params_from_iter(prefixes))
            .map_err(|e| error("query buckets", e))?;
        while let Some(row) = rows.next().map_err(|e| error("next posting bucket", e))? {
            let prefix = row.get(0).map_err(|e| error("read bucket prefix", e))?;
            let bytes = row
                .get_ref(1)
                .map_err(|e| error("read posting bucket", e))?
                .as_blob()
                .map_err(|e| error("posting bucket type", e))?;
            visit(prefix, bucket_records(prefix, bytes)?)?;
        }
        Ok(())
    }

    pub(super) fn drain_buckets(&self) -> Result<(), String> {
        loop {
            let mut stmt = self
                .conn
                .prepare_cached("SELECT prefix FROM blind_bitmap_buckets ORDER BY prefix LIMIT 2")
                .map_err(|e| error("find buckets to drain", e))?;
            let prefixes = stmt
                .query_map([], |r| r.get::<_, u16>(0))
                .and_then(|rs| rs.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(|e| error("select buckets to drain", e))?;
            if prefixes.is_empty() {
                break;
            }
            let tx = self
                .conn
                .unchecked_transaction()
                .map_err(|e| error("start bucket drain", e))?;
            let mut stats = MutationStats::default();
            self.visit_buckets(&prefixes, |_, pairs| self.publish_pairs(pairs, &mut stats))?;
            for prefix in prefixes {
                self.write_bucket(prefix, &[])?;
            }
            tx.commit().map_err(|e| error("commit bucket drain", e))?;
        }
        Ok(())
    }
}
