//! Small durable buffer for agent OCR additions. Each record is the same
//! 32-byte token HMAC as the base index, followed by a big-endian aligned
//! OCR row ID and a 64-bit membership mask for that group of rows.
//! Positive pages accumulate input. At rollover, sort them by token into
//! negative pages. Each new page folds one sorted page, keeping both
//! generations within PAGES. Dense ranges accumulate in bounded prefix
//! buckets before reaching the historical bitmaps. All moves commit with
//! the indexed markers, and readers merge exact hits from all three sources.
use super::*;
use std::collections::{BTreeMap, HashMap};

#[path = "buckets.rs"]
mod buckets;
use buckets::prefix_of;

const PAIRS: usize = 64;
const PAGES: i64 = 256;
const WIDTH: usize = 44;
const MAX_BUCKETS_PER_PAGE: usize = 8;
type Pair = [u8; WIDTH];
type Hash = [u8; 32];

// A covering index keeps all page filters in about 36 KiB. False positives
// only cause an extra page read. Always compare the entire HMAC on a hit.
fn positions(hash: &[u8]) -> [usize; 4] {
    std::array::from_fn(|i| u16::from_le_bytes([hash[2 * i], hash[2 * i + 1]]) as usize % 1024)
}

fn token(hash: &str) -> Option<Hash> {
    let mut bytes = [0; 32];
    hex::decode_to_slice(hash, &mut bytes).ok()?;
    Some(bytes)
}

fn mask(pair: &Pair) -> u64 {
    u64::from_le_bytes(pair[36..].try_into().unwrap())
}

fn merge_pairs(pairs: &mut Vec<Pair>) {
    pairs.sort_unstable();
    pairs.dedup_by(|a, b| {
        if a[..36] != b[..36] {
            return false;
        }
        let merged = mask(a) | mask(b);
        b[36..].copy_from_slice(&merged.to_le_bytes());
        true
    });
}

fn row_base(pair: &Pair) -> u32 {
    u32::from_be_bytes(pair[32..36].try_into().unwrap())
}

fn members(pair: &Pair) -> impl Iterator<Item = u32> {
    let base = row_base(pair);
    let mut bits = mask(pair);
    std::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let n = bits.trailing_zeros();
        bits &= bits - 1;
        Some(base | n)
    })
}

fn records(bytes: &[u8]) -> Result<&[Pair], String> {
    parse_records(bytes, PAIRS)
}

fn parse_records(bytes: &[u8], limit: usize) -> Result<&[Pair], String> {
    let (pairs, rest) = bytes.as_chunks::<WIDTH>();
    if !rest.is_empty()
        || pairs.is_empty()
        || pairs.len() > limit
        || pairs.iter().any(|p| p[35] & 63 != 0 || mask(p) == 0)
        || !pairs.is_sorted_by(|a, b| a[..36] <= b[..36])
    {
        return Err("Invalid recent blind posting page".into());
    }
    Ok(pairs)
}

impl BlindIndex<'_> {
    // Only publish v3 on the first buffered addition. Replacing the guard
    // also rejects old read-only clients that never check app_metadata.
    fn enable_recent(&mut self) -> Result<(), String> {
        if self.recent.has_pages() {
            return Ok(());
        }
        self.conn
            .execute_batch(
                "CREATE TABLE blind_bitmap_recent(
                id INTEGER PRIMARY KEY CHECK(id!=0 AND id BETWEEN -256 AND 256),
                pairs BLOB NOT NULL CHECK(length(pairs) BETWEEN 44 AND 2816 AND length(pairs)%44=0),
                filter BLOB NOT NULL CHECK(length(filter)=128)
             );
             CREATE INDEX blind_recent_filter ON blind_bitmap_recent(id,filter);
             DROP VIEW blind_bitmap_index;
             CREATE VIEW blind_bitmap_index AS
                SELECT token_hash, carbonpaper_blind_index_v3_required() AS postings_blob
                FROM blind_bitmap_inline
                UNION ALL
                SELECT token_hash, carbonpaper_blind_index_v3_required() AS postings_blob
                FROM blind_bitmap_directory;",
            )
            .map_err(|e| error("create recent postings", e))?;
        let changed = self
            .conn
            .execute(
                "UPDATE app_metadata SET value=?1 WHERE key=?2 AND value=?3",
                params![RECENT_VERSION, FORMAT_KEY, FORMAT_VERSION],
            )
            .map_err(|e| error("publish recent postings", e))?;
        if changed != 1 {
            return Err("Missing prior blind index format".into());
        }
        self.recent = RecentLayout::Pages;
        Ok(())
    }

    fn visit_pages(
        &self,
        mut visit: impl FnMut(i64, &[Pair]) -> Result<(), String>,
    ) -> Result<(), String> {
        if !self.recent.has_pages() {
            return Ok(());
        }
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id,pairs FROM blind_bitmap_recent")
            .map_err(|e| error("prepare recent postings", e))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| error("query recent postings", e))?;
        while let Some(row) = rows.next().map_err(|e| error("next recent posting", e))? {
            let number = row.get(0).map_err(|e| error("recent page number", e))?;
            let blob = row
                .get_ref(1)
                .map_err(|e| error("recent page payload", e))?
                .as_blob()
                .map_err(|e| error("recent page type", e))?;
            visit(number, records(blob)?)?;
        }
        Ok(())
    }

    fn write_page(&self, page: i64, pairs: &[Pair]) -> Result<(), String> {
        let mut filter = [0u8; 128];
        for pair in pairs {
            for bit in positions(pair) {
                filter[bit / 8] |= 1 << (bit % 8);
            }
        }
        self.conn
            .prepare_cached(
                "INSERT INTO blind_bitmap_recent(id,pairs,filter) VALUES(?1,?2,?3)
                ON CONFLICT(id) DO UPDATE SET pairs=excluded.pairs, filter=excluded.filter",
            )
            .and_then(|mut s| s.execute(params![page, pairs.as_flattened(), filter.as_slice()]))
            .map_err(|e| error("append recent page", e))?;
        Ok(())
    }

    fn rotate(&self) -> Result<(), String> {
        let mut all = Vec::with_capacity(PAIRS * PAGES as usize);
        self.visit_pages(|page, pairs| {
            if page < 0 {
                return Err("Previous blind index fold is incomplete".into());
            }
            all.extend_from_slice(pairs);
            Ok(())
        })?;
        merge_pairs(&mut all);
        self.conn
            .execute("DELETE FROM blind_bitmap_recent", [])
            .map_err(|e| error("rotate recent pages", e))?;
        for (i, pairs) in all.chunks(PAIRS).enumerate() {
            self.write_page(-1 - i as i64, pairs)?;
        }
        Ok(())
    }

    fn fold_page(
        &mut self,
        number: i64,
        stats: &mut MutationStats,
        drain: bool,
    ) -> Result<(), String> {
        let bytes: Vec<u8> = self
            .conn
            .prepare_cached("SELECT pairs FROM blind_bitmap_recent WHERE id=?1")
            .and_then(|mut s| s.query_row([number], |r| r.get(0)))
            .map_err(|e| error("read page to fold", e))?;
        let page = records(&bytes)?;
        // A sparse page can hit dozens of unrelated buckets. Bound that
        // fan-out and leave a v3 archive on v3 during exclusive repair.
        let by_prefix = || page.chunk_by(|a, b| prefix_of(a) == prefix_of(b));
        if (drain && self.recent != RecentLayout::Buckets)
            || by_prefix().nth(MAX_BUCKETS_PER_PAGE).is_some()
        {
            self.publish_pairs(page, stats)?;
        } else {
            self.enable_buckets()?;
            for input in by_prefix() {
                self.merge_bucket(input, stats)?;
            }
        }
        self.conn
            .execute("DELETE FROM blind_bitmap_recent WHERE id=?1", [number])
            .map_err(|e| error("finish recent fold", e))?;
        Ok(())
    }

    fn oldest(&self) -> Result<Option<i64>, String> {
        self.conn
            .query_row("SELECT min(id) FROM blind_bitmap_recent", [], |r| r.get(0))
            .map_err(|e| error("oldest recent page", e))
    }

    pub(crate) fn append_recent(
        mut self,
        tokens: BTreeMap<String, RoaringBitmap>,
        active: &RoaringBitmap,
    ) -> Result<(), String> {
        self.require_transaction()?;
        let mut stats = MutationStats::default();
        // Bound the number of *pairs* folded under the archive mutex. A
        // single long OCR line needs one mask per term, so it can use both
        // pages without exceeding the existing two-page transaction budget.
        let buffered = if !self.v2 || self.recap {
            0
        } else {
            match active
                .min()
                .zip(active.max())
                .map(|(lo, hi)| hi / 64 - lo / 64)
            {
                Some(0) => 2 * PAIRS,
                Some(1) => PAIRS,
                _ => 0,
            }
        };
        let mut pairs = Vec::<Pair>::with_capacity(tokens.len().min(buffered));
        for (i, (hash, ids)) in tokens.into_iter().enumerate() {
            let ids = ids & active;
            if ids.is_empty() {
                continue;
            }
            if i >= buffered {
                self.add(&hash, &ids, &mut stats)?;
                continue;
            }
            let digest = token(&hash).ok_or("Invalid OCR posting hash")?;
            let mut input = ids.iter().peekable();
            while let Some(n) = input.next() {
                let base = n & !63;
                let mut bits = 1u64 << (n & 63);
                while let Some(next) = input.next_if(|next| *next & !63 == base) {
                    bits |= 1u64 << (next & 63);
                }
                let mut pair = [0; WIDTH];
                pair[..32].copy_from_slice(&digest);
                pair[32..36].copy_from_slice(&base.to_be_bytes());
                pair[36..].copy_from_slice(&bits.to_le_bytes());
                pairs.push(pair);
            }
        }
        if pairs.is_empty() {
            return Ok(());
        }
        self.enable_recent()?;
        // A subtitle with a few terms should not evict a full page of up to
        // 64 historical postings. Fill the newest page when the input would
        // otherwise need an additional partial page.
        let tail = self
            .conn
            .prepare_cached(
                "SELECT id,pairs FROM blind_bitmap_recent WHERE id>0 ORDER BY id DESC LIMIT 1",
            )
            .and_then(|mut stmt| {
                stmt.query_row([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))
                    .optional()
            })
            .map_err(|e| error("read recent tail", e))?;
        let mut last = 0;
        if let Some((id, bytes)) = tail {
            last = id;
            let previous = records(&bytes)?;
            if (previous.len() + pairs.len()).div_ceil(PAIRS) == pairs.len().div_ceil(PAIRS) {
                pairs.extend_from_slice(previous);
                merge_pairs(&mut pairs);
                let used = pairs.len().min(PAIRS);
                self.write_page(last, &pairs[..used])?;
                pairs.drain(..used);
            }
        }
        for block in pairs.chunks(PAIRS) {
            if last == PAGES {
                self.rotate()?;
                last = 0;
            }
            if let Some(number) = self.oldest()?.filter(|n| *n < 0) {
                self.fold_page(number, &mut stats, false)?;
            }
            last += 1;
            self.write_page(last, block)?;
        }
        Ok(())
    }

    // Called only by exclusive maintenance. Reuse this drained handle for
    // the subsequent full scan to avoid polling the empty buffer per term.
    pub(crate) fn drain_recent(mut self) -> Result<Self, String> {
        if self.recent.has_pages() {
            while let Some(number) = self.oldest()? {
                let tx = self
                    .conn
                    .unchecked_transaction()
                    .map_err(|e| error("start recent drain", e))?;
                if number > 0 {
                    self.rotate()?;
                } else {
                    // Amortize FULL sync while keeping each repair step
                    // smaller than the ordinary 500-term repair batch.
                    let mut stats = MutationStats::default();
                    self.fold_page(number, &mut stats, true)?;
                    for _ in 1..4 {
                        let Some(next) = self.oldest()?.filter(|n| *n < 0) else {
                            break;
                        };
                        self.fold_page(next, &mut stats, true)?;
                    }
                }
                tx.commit().map_err(|e| error("commit recent drain", e))?;
            }
            if self.recent == RecentLayout::Buckets {
                self.drain_buckets()?;
            }
        }
        self.recent = RecentLayout::Disabled;
        Ok(self)
    }

    pub(crate) fn forget_recent_rows(&self, rows: &[i64]) -> Result<(), String> {
        self.require_transaction()?;
        if !self.recent.has_pages() {
            return Ok(());
        }
        // Compare one mask per aligned group, even when many of its 64
        // members are present. A hit rewrites only the affected pages.
        let mut removed = BTreeMap::<u32, u64>::new();
        for id in rows.iter().filter_map(|&id| u32::try_from(id).ok()) {
            *removed.entry(id & !63).or_default() |= 1 << (id & 63);
        }
        let Some((&first, _)) = removed.first_key_value() else {
            return Ok(());
        };
        let last = *removed.last_key_value().unwrap().0 | 63;
        let deleted = |pair: &Pair| {
            let base = row_base(pair);
            if base < first || base > last {
                return 0;
            }
            removed.get(&base).copied().unwrap_or_default()
        };
        let mut dirty = Vec::new();
        let filter = |pairs: &[Pair]| {
            let start = pairs.iter().position(|p| mask(p) & deleted(p) != 0)?;
            let mut keep = Vec::with_capacity(pairs.len());
            keep.extend_from_slice(&pairs[..start]);
            for mut pair in pairs[start..].iter().copied() {
                let bits = mask(&pair) & !deleted(&pair);
                if bits != 0 {
                    pair[36..].copy_from_slice(&bits.to_le_bytes());
                    keep.push(pair);
                }
            }
            Some(keep)
        };
        if self.recent == RecentLayout::Buckets {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT prefix FROM blind_bitmap_buckets INDEXED BY blind_bucket_bounds
                     WHERE last_row >= ?1 AND first_row <= ?2",
                )
                .map_err(|e| error("prepare bucket cleanup", e))?;
            let prefixes = stmt
                .query_map(params![first, last], |r| r.get::<_, u16>(0))
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(|e| error("find affected buckets", e))?;
            for batch in prefixes.chunks(16) {
                let mut changed = Vec::new();
                self.visit_buckets(batch, |prefix, pairs| {
                    if let Some(keep) = filter(pairs) {
                        changed.push((prefix, keep));
                    }
                    Ok(())
                })?;
                for (prefix, keep) in changed {
                    self.write_bucket(prefix, &keep)?;
                }
            }
        }
        self.visit_pages(|number, pairs| {
            if let Some(keep) = filter(pairs) {
                dirty.push((number, keep));
            }
            Ok(())
        })?;
        for (number, keep) in dirty {
            if keep.is_empty() {
                self.conn
                    .execute("DELETE FROM blind_bitmap_recent WHERE id=?1", [number])
                    .map_err(|e| error("purge recent rows", e))?;
            } else {
                self.write_page(number, &keep)?;
            }
        }
        Ok(())
    }

    fn visit_matches(
        &self,
        keys: &HashMap<Hash, &str>,
        mut visit: impl FnMut(&[Pair]) -> Result<(), String>,
    ) -> Result<usize, String> {
        if keys.len() > 64 {
            self.visit_pages(|_, pairs| visit(pairs))?;
            return Ok(1);
        }
        let wanted: Vec<_> = keys.keys().map(|k| positions(k)).collect();
        let mut query = self
            .conn
            .prepare_cached(
                "SELECT id,filter FROM blind_bitmap_recent INDEXED BY blind_recent_filter",
            )
            .map_err(|e| error("prepare recent filters", e))?;
        let mut pages = Vec::<i64>::new();
        let mut rows = query
            .query([])
            .map_err(|e| error("query recent filters", e))?;
        while let Some(row) = rows.next().map_err(|e| error("read recent filters", e))? {
            let filter = row
                .get_ref(1)
                .map_err(|e| error("read filter", e))?
                .as_blob()
                .map_err(|e| error("filter type", e))?;
            if filter.len() != 128 {
                return Err("Invalid recent filter".into());
            }
            if wanted.iter().any(|bits| {
                bits.iter()
                    .all(|&bit| filter[bit / 8] & (1 << (bit % 8)) != 0)
            }) {
                pages.push(row.get(0).map_err(|e| error("recent filter ID", e))?);
            }
        }
        if pages.is_empty() {
            return Ok(1);
        }
        let args = vec!["?"; pages.len()].join(",");
        let mut query = self
            .conn
            .prepare(&format!(
                "SELECT pairs FROM blind_bitmap_recent WHERE id IN ({args})"
            ))
            .map_err(|e| error("prepare recent matches", e))?;
        let mut rows = query
            .query(rusqlite::params_from_iter(pages))
            .map_err(|e| error("query recent matches", e))?;
        while let Some(row) = rows.next().map_err(|e| error("read recent match", e))? {
            let pairs = row
                .get_ref(0)
                .map_err(|e| error("read recent match payload", e))?
                .as_blob()
                .map_err(|e| error("recent match type", e))?;
            visit(records(pairs)?)?;
        }
        Ok(2)
    }

    fn matches(
        &self,
        hashes: &[String],
    ) -> Result<(HashMap<String, RoaringBitmap>, usize), String> {
        let mut found = HashMap::<String, RoaringBitmap>::new();
        if self.recent == RecentLayout::Disabled || hashes.is_empty() {
            return Ok((found, 0));
        }
        let keys: HashMap<Hash, &str> = hashes
            .iter()
            .filter_map(|s| Some((token(s)?, s.as_str())))
            .collect();
        if keys.is_empty() {
            return Ok((found, 0));
        }
        // An older handle may span the first append or the first fold on
        // another connection. Resolve v2/v3 inside the pinned read snapshot.
        let mut statements = 0;
        let refreshed;
        let index = if self.recent == RecentLayout::Buckets {
            self
        } else {
            refreshed = Self::open(self.conn)?;
            statements += 1;
            if !refreshed.recent.has_pages() {
                return Ok((found, statements));
            }
            &refreshed
        };
        let mut collect = |pairs: &[Pair]| -> Result<(), String> {
            let mut record = |hash: &str, p: &Pair| {
                if let Some(ids) = found.get_mut(hash) {
                    ids.extend(members(p));
                } else {
                    found.insert(hash.into(), RoaringBitmap::from_iter(members(p)));
                }
            };
            if keys.len() <= 8 {
                for (key, hash) in &keys {
                    let i = pairs.partition_point(|p| p[..32] < key[..]);
                    for p in pairs[i..].iter().take_while(|p| p[..32] == key[..]) {
                        record(hash, p);
                    }
                }
            } else {
                for p in pairs {
                    if let Some(hash) = keys.get(&p[..32]) {
                        record(hash, p);
                    }
                }
            }
            Ok(())
        };
        statements += index.visit_matches(&keys, &mut collect)?;
        if index.recent == RecentLayout::Buckets {
            let mut prefixes = keys.keys().map(|key| prefix_of(key)).collect::<Vec<_>>();
            prefixes.sort_unstable();
            prefixes.dedup();
            index.visit_buckets(&prefixes, |_, pairs| collect(pairs))?;
            statements += 1;
        }
        Ok((found, statements))
    }

    pub fn read_probed(
        &self,
        hash: &str,
        hint: bool,
        recent: Option<&RoaringBitmap>,
    ) -> Result<Option<Posting>, String> {
        let base = self.read_base(hash, hint)?;
        let Some(recent) = recent else {
            return Ok(base);
        };
        let mut posting = base.unwrap_or_else(|| Posting {
            bitmap: RoaringBitmap::new(),
            bytes: 0,
            fragments: 0,
        });
        posting.bitmap |= recent;
        posting.bytes = posting.bitmap.serialized_size();
        posting.fragments += 1;
        Ok(Some(posting))
    }

    pub fn read(&self, hash: &str, hint: bool) -> Result<Option<Posting>, String> {
        if self.recent == RecentLayout::Disabled {
            return self.read_base(hash, hint);
        }
        let _snapshot = self.recent_snapshot()?;
        let (hits, _) = self.matches(&[hash.to_string()])?;
        self.read_probed(hash, hint, hits.get(hash))
    }

    // Only the shards touched by recent IDs can change the serialized size.
    // Leave the rest on disk, even for high-frequency terms spanning years.
    pub(super) fn merged_metrics(
        &self,
        hash: &str,
        ids: &RoaringBitmap,
    ) -> Result<(Metrics, usize), String> {
        let mut stats = MutationStats::default();
        let mut totals = self
            .directory(hash, &mut stats)?
            .ok_or("Missing blind index directory")?;
        let mut statements = 1;
        for (shard, delta) in split(ids) {
            let mut merged = delta;
            if let Some(bytes) = self.shard_blob(hash, shard)? {
                let old = decode_chunk(&bytes, shard)?;
                totals = totals.adjust(metrics_for(&bytes, &old)?, -1)?;
                merged |= old;
            }
            let bytes = encode(&merged, &mut stats)?;
            totals = totals.adjust(metrics_for(&bytes, &merged)?, 1)?;
            statements += 1;
        }
        Ok((totals, statements))
    }

    pub fn probe(&self, hashes: &[String]) -> Result<ProbeBatch, String> {
        let _snapshot = self.recent_snapshot()?;
        let (mut hits, statements) = self.matches(hashes)?;
        let mut result = self.probe_base(hashes)?;
        result.statements += statements;
        for base in &mut result.postings {
            if let Some(ids) = hits.remove(&base.hash) {
                if base.chunked {
                    let (totals, statements) = self.merged_metrics(&base.hash, &ids)?;
                    base.bytes = totals.serialized_bytes()?;
                    base.cardinality = Some(totals.cardinality as u64);
                    result.statements += statements;
                } else {
                    let bytes = self
                        .flat_blob(&base.hash, &mut MutationStats::default())?
                        .ok_or("Missing inline posting")?;
                    let merged = decode(&bytes)? | &ids;
                    base.bytes = merged.serialized_size();
                    base.cardinality = Some(merged.len());
                    result.statements += 1;
                }
                base.recent = Some(ids);
            }
        }
        for (hash, ids) in hits {
            result.postings.push(Probe {
                hash,
                bytes: ids.serialized_size(),
                cardinality: Some(ids.len()),
                chunked: false,
                recent: Some(ids),
            });
        }
        Ok(result)
    }

    fn recent_snapshot(&self) -> Result<Option<rusqlite::Transaction<'_>>, String> {
        if self.recent != RecentLayout::Disabled && self.conn.is_autocommit() {
            return self
                .conn
                .unchecked_transaction()
                .map(Some)
                .map_err(|e| error("pin recent snapshot", e));
        }
        Ok(None)
    }

    pub fn cardinalities(&self, hashes: &[String]) -> Result<Vec<(String, u64)>, String> {
        let _snapshot = self.recent_snapshot()?;
        let (mut hits, _) = self.matches(hashes)?;
        let mut result = self.base_cardinalities(hashes, &mut hits)?;
        result.extend(hits.into_iter().map(|(h, b)| (h, b.len())));
        Ok(result)
    }
}

impl Metrics {
    fn serialized_bytes(self) -> Result<usize, String> {
        let containers = usize::try_from(self.containers).map_err(|_| "Invalid container count")?;
        if containers > 65536 || self.runs > self.containers {
            return Err("Invalid recent metrics".into());
        }
        let header = if self.runs == 0 {
            8 + 8 * containers
        } else {
            4 + containers.div_ceil(8)
                + 4 * containers
                + if containers >= 4 { 4 * containers } else { 0 }
        };
        usize::try_from(self.payload)
            .ok()
            .and_then(|payload| payload.checked_add(header))
            .ok_or_else(|| "Invalid recent payload".into())
    }
}
