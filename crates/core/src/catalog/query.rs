//! The library query: one typed value describing "which photos, in what order, and
//! which slice of them", plus the SQL builder that answers it.
//!
//! The grid used to ask for photos through an eleven-argument positional tuple that had
//! to be spelled identically in TypeScript, in the Tauri command, and in
//! `Catalog::list_photos` — three places that could drift silently, because a positional
//! argument list carries no names across the IPC boundary. [`PhotoQuery`] is that tuple
//! given a name and a type (issue #10), originally on both sides of that boundary (the
//! TypeScript `PhotoQuery` in `src/modules/api.ts` was the same object, field for field).
//! The GPUI app builds it as a plain Rust value with no such boundary to cross, but the
//! same two guards below still hold for anything that does deserialize one (a persisted or
//! hand-built query):
//!
//! - `deny_unknown_fields` — a field TypeScript sends that Rust does not know is a
//!   deserialization *error*, not a silently dropped filter. A dropped filter shows up as
//!   "the grid ignored my selection"; an error names the field.
//! - the string-valued options are enums, not strings, so "sharpnesss_asc" fails at the
//!   boundary with a list of the valid values instead of quietly falling through to the
//!   default sort. `Catalog` can no longer even be handed an unknown filter.
//!
//! The window ([`PhotoWindow`]) is what makes the interface incremental. It is only
//! meaningful because the ordering is **total**: every sort ends in `p.id`, so no two rows
//! compare equal and "rows 500..1000" names the same rows on every call. See
//! [`Catalog::list_photos`].

use super::{dates, search, smart_albums, Catalog, Photo, Result};
use serde::{Deserialize, Serialize};

/// Which photos the library view wants, in what order, and (optionally) which slice.
///
/// Every field has a default, and the defaults spell "the whole library, oldest first",
/// so a caller states only what it is filtering on. This is the value that crosses the
/// IPC boundary; see the module docs for how it stays in step with TypeScript.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct PhotoQuery {
    /// Restrict to a tag *and its descendants* (the sidebar's tag scope).
    pub tag_id: Option<i64>,
    /// Restrict to an album's members — also switches the sort to the album's own order.
    pub album_id: Option<i64>,
    /// Restrict to one import batch.
    pub batch_id: Option<i64>,
    /// Evaluate a saved smart-album rule live (see `catalog/smart_albums.rs`).
    pub smart_album_id: Option<i64>,
    /// Restrict to exactly these photos (what "Find by pointing" hands to the grid). An empty
    /// list matches nothing. Ids of the catalog the query runs on.
    pub only: Option<std::sync::Arc<[i64]>>,
    /// Derived boolean facets, ANDed in (e.g. `has-gps`, `mobile`, `published:flickr`).
    pub facets: Vec<String>,
    /// The culling filter (rating / pick / edited state).
    pub culling_filter: CullingFilter,
    /// Where the bytes live (local copy / NAS-only).
    pub storage_tier: StorageTier,
    /// Exact camera model, from `distinct_photo_values("camera")`.
    pub camera: Option<String>,
    /// Exact lens, from `distinct_photo_values("lens")`.
    pub lens: Option<String>,
    /// Colour labels to keep, OR-combined. `""` is the No-label member. Empty = no filter.
    pub labels: Vec<String>,
    /// Words to find in the file name, caption, title, place names and tags; every one must be
    /// found (`catalog/search.rs`). Blank = no filter.
    pub search: String,
    /// Keep photos with at least this many stars. 0 = no filter.
    pub min_rating: i64,
    /// Keep photos taken from this day (`YYYY-MM-DD`) on. A photo with no capture time is on
    /// no day.
    pub date_from: Option<String>,
    /// Keep photos taken up to the end of this day.
    pub date_to: Option<String>,
    /// Sort order. Ignored when `album_id` is set (an album carries its own order).
    pub sort: PhotoSort,
    /// The slice to return. `None` = every matching row (what the grid asked for before
    /// this existed, and still the right answer for a small catalog or a bulk operation).
    pub window: Option<PhotoWindow>,
}

/// A half-open slice `[offset, offset + limit)` of the ordered result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PhotoWindow {
    /// How many ordered rows to skip.
    pub offset: usize,
    /// How many rows to return at most. `0` returns none (a legal, if useless, window).
    pub limit: usize,
}

impl PhotoWindow {
    pub fn new(offset: usize, limit: usize) -> Self {
        Self { offset, limit }
    }
}

/// One window of a query's result, with the size of the whole matching set.
///
/// `total` is what the grid needs to size its scrollbar and print "N photos" without
/// holding N rows: it is the count of the *matching* set, not of `photos`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PhotoPage {
    /// The rows in this window, in query order.
    pub photos: Vec<Photo>,
    /// Ordered position of `photos[0]` in the whole matching set.
    pub offset: usize,
    /// How many rows match the query in total (`>= offset + photos.len()`).
    pub total: usize,
}

/// The culling filter: which review state a photo must be in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CullingFilter {
    /// No culling restriction.
    #[default]
    All,
    /// `rating = 0` — never rated.
    Unrated,
    /// Flagged as a keeper.
    Pick,
    /// Flagged for deletion.
    Reject,
    /// Has an external editor's sidecar (darktable, RawTherapee, …).
    Edited,
}

/// Where a photo's bytes live, by volume kind (mirrors the grid's storage icons).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageTier {
    /// Any tier.
    #[default]
    All,
    /// Has a copy on a local volume.
    Local,
    /// Offloaded: no local copy, but a backup exists.
    Nas,
    /// No copy at home — the panel's "show me" for the at-risk count.
    AtRisk,
    /// A companion has moved on locally since it was carried home, so home holds an
    /// older edit than this machine does.
    Stale,
}

/// Sort order for the library view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PhotoSort {
    /// Oldest-first by capture time (falling back to file mtime).
    #[default]
    Date,
    /// Least-sharp first — suspect frames up front for culling. Unscored last.
    SharpnessAsc,
    /// Sharpest first. Unscored last.
    SharpnessDesc,
}

/// The photo columns every `row_to_photo` query selects, in that mapper's order.
/// `{alias}` is how the `photos` table is named in the surrounding statement, which must
/// also join [`face_join`] for the face columns.
pub(crate) fn photo_columns(alias: &str) -> String {
    format!(
        "{alias}.id, {alias}.uuid, {alias}.path, {alias}.rating, {alias}.color_label,
         {alias}.pick_state, {alias}.capture_time, {alias}.width, {alias}.height,
         {alias}.camera_model, {alias}.lens, {alias}.aperture, {alias}.shutter_speed,
         {alias}.iso, {alias}.external_editors, {alias}.thumbnail_path,
         -- includes-hidden: the stack badge counts derivatives the grid would not list
         -- on their own. Offline children still count — a stack of three showing as two
         -- because a disk is unplugged is a worse lie than counting it — but trashed ones
         -- do not, because that is a decision the user made about this photo rather than
         -- a fact about a disk.
         -- BETWEEN, not =: in a library without a single stack the statistics say that a
         -- value of idx_photos_stack matches every row (they are all NULL), and for = SQLite
         -- then reads all photos once per photo listed. For a range it seeks.
         (SELECT COUNT(*) FROM photos c
          WHERE c.stack_parent_id BETWEEN {alias}.id AND {alias}.id AND c.trashed_at IS NULL),
         {alias}.stack_parent_id, {alias}.metadata_ready, {alias}.sharpness,
         {alias}.sharpness_method, {alias}.burst_flag,
         (SELECT COUNT(*) FROM photo_versions pv WHERE pv.photo_id = {alias}.id),
         {FACE}.version_id || ':' || {FACE}.rev,
         -- The face's pin (#252): NULL = automatic, 0 = the original, else the version. A
         -- version pin whose version is gone reads as automatic, as `edits::refresh_face` does.
         CASE {FACE}.pin WHEN 2 THEN 0 WHEN 1 THEN {FACE}.version_id END",
        FACE = FACE_ALIAS,
    )
}

/// How [`face_join`] names `photo_cover`.
const FACE_ALIAS: &str = "photo_face";

/// The join [`photo_columns`] reads the face from: one lookup of `photo_cover` by its
/// primary key per row, for both the token and the pin (#252 review L4).
pub(crate) fn face_join(alias: &str) -> String {
    format!("LEFT JOIN photo_cover {FACE_ALIAS} ON {FACE_ALIAS}.photo_id = {alias}.id")
}

/// The FROM/JOIN/WHERE half of a query — everything the row select and the count share.
struct QuerySql {
    /// `photos p` plus whatever joins the filters need.
    from: String,
    /// ANDed predicates.
    wheres: Vec<String>,
    binds: Vec<Box<dyn rusqlite::ToSql>>,
}

impl Catalog {
    /// The photos matching `query`, in the query's order, restricted to its window.
    ///
    /// Ordering is **total**, which is what makes a window mean anything: `ORDER BY`
    /// always ends in `p.id`, the primary key. Without it two rows can compare equal —
    /// `photos.path` is UNIQUE but the sort compares it `COLLATE NOCASE`, so `A.jpg` and
    /// `a.jpg` tie; album `position` and a `NULL` sharpness tie outright — and SQLite is
    /// free to return tied rows in any order, which would let one photo appear in two
    /// windows while another appears in none.
    ///
    /// Stacked derivatives (a camera JPEG under its RAW) and missing photos are excluded;
    /// derivatives are reached through the master's Stack section.
    pub fn list_photos(&self, query: &PhotoQuery) -> Result<Vec<Photo>> {
        let (sql, binds) = self.list_photos_sql(query)?;
        let params: Vec<&dyn rusqlite::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params.as_slice(), super::row_to_photo)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The exact statement (and its bound parameters) `list_photos` runs.
    ///
    /// Extracted so a test can `EXPLAIN QUERY PLAN` the *real* query rather than a
    /// hand-copied approximation of it. That distinction matters here: the plan this
    /// query gets depends on `order_by`'s expression matching `idx_photos_sort_date`
    /// exactly, and a paraphrase in a test would keep passing after the two drifted apart.
    pub(crate) fn list_photos_sql(
        &self,
        query: &PhotoQuery,
    ) -> Result<(String, Vec<Box<dyn rusqlite::ToSql>>)> {
        let parts = self.build_query(query)?;
        let mut sql = format!(
            "SELECT DISTINCT {cols} FROM {from} {face} WHERE {wheres}{order}",
            cols = photo_columns("p"),
            from = parts.from,
            face = face_join("p"),
            wheres = parts.wheres.join(" AND "),
            order = order_by(query),
        );
        let mut binds = parts.binds;
        if let Some(window) = query.window {
            sql.push_str(" LIMIT ? OFFSET ?");
            binds.push(Box::new(window.limit as i64));
            binds.push(Box::new(window.offset as i64));
        }
        Ok((sql, binds))
    }

    /// How many photos match `query`, ignoring its window. One aggregate over the same
    /// filters — it never builds a `Photo`, so it costs a fraction of listing them.
    pub fn count_photos(&self, query: &PhotoQuery) -> Result<usize> {
        let parts = self.build_query(query)?;
        let sql = format!(
            "SELECT COUNT(DISTINCT p.id) FROM {from} WHERE {wheres}",
            from = parts.from,
            wheres = parts.wheres.join(" AND "),
        );
        let params: Vec<&dyn rusqlite::ToSql> = parts.binds.iter().map(|b| b.as_ref()).collect();
        let count: i64 = self.conn.query_row(&sql, params.as_slice(), |r| r.get(0))?;
        Ok(count as usize)
    }

    /// One window plus the size of the whole matching set — what the grid command returns.
    ///
    /// The count is only queried when the window itself cannot answer it. An unwindowed
    /// call already holds every row. A window that came back *short* (fewer rows than it
    /// asked for) has reached the end of the result, so `offset + len` is the total —
    /// unless it came back empty from a non-zero offset, which says nothing about where
    /// the result actually ends (it may lie anywhere at or before `offset`).
    pub fn photo_page(&self, query: &PhotoQuery) -> Result<PhotoPage> {
        let photos = self.list_photos(query)?;
        let (offset, total) = match query.window {
            None => (0, photos.len()),
            Some(window)
                if photos.len() < window.limit && (window.offset == 0 || !photos.is_empty()) =>
            {
                (window.offset, window.offset + photos.len())
            }
            Some(window) => (window.offset, self.count_photos(query)?),
        };
        Ok(PhotoPage {
            photos,
            offset,
            total,
        })
    }

    /// Translate a [`PhotoQuery`]'s filters into FROM/WHERE fragments + bound parameters.
    /// Every value reaching SQL is bound; the only interpolated text is from fixed
    /// allowlists (the enums above and `facet_predicate_owned`).
    fn build_query(&self, query: &PhotoQuery) -> Result<QuerySql> {
        let mut from = String::from("photos_visible p");
        // Stacked derivatives (e.g. a camera JPEG under its RAW) are hidden from the
        // main grid; they're reached via the master's Stack section in the inspector.
        let mut wheres = vec!["p.stack_parent_id IS NULL".to_string()];
        let mut bind: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();

        if let Some(tid) = query.tag_id {
            let ids = self.descendant_tag_ids(tid)?;
            let placeholders = super::sqlite_param_placeholders(ids.len());
            from.push_str(" JOIN photo_tags pt ON pt.photo_id = p.id");
            wheres.push(format!("pt.tag_id IN ({placeholders})"));
            for id in ids {
                bind.push(Box::new(id));
            }
        }

        if let Some(aid) = query.album_id {
            from.push_str(" JOIN album_photos ap ON ap.photo_id = p.id");
            wheres.push("ap.album_id = ?".to_string());
            bind.push(Box::new(aid));
        }

        if let Some(bid) = query.batch_id {
            wheres.push("p.import_batch_id = ?".to_string());
            bind.push(Box::new(bid));
        }

        // One bound value however many ids: a list of parameters would hit SQLite's limit.
        if let Some(ids) = &query.only {
            wheres.push("p.id IN (SELECT value FROM json_each(?))".to_string());
            bind.push(Box::new(format!("{ids:?}")));
        }

        // Smart album: a saved RULE evaluated LIVE. Load its rule_json, translate it to
        // WHERE fragments (over the same `p` alias) + bound parameters, and AND them in.
        // The translator is the single source of truth for the field/op allowlist; every
        // value it yields is already a bound parameter (see catalog/smart_albums.rs).
        if let Some(sid) = query.smart_album_id {
            let rule_json = self.smart_album_rule_json(sid)?;
            let (rule_wheres, rule_binds) = smart_albums::rule_to_sql(&rule_json)?;
            for w in rule_wheres {
                wheres.push(w);
            }
            for b in rule_binds {
                bind.push(b);
            }
        }

        // Derived facets (internal, never exported): each is a boolean predicate, ANDed
        // in. Most are computed from photos columns (no binds); the dynamic
        // "published:<platform>" facets take the platform as a bound parameter; the `soft`
        // facet uses a dynamic threshold from settings (via facet_predicate_owned).
        for facet in &query.facets {
            if let Some(platform) = facet.strip_prefix("published:") {
                wheres.push(
                    "EXISTS (SELECT 1 FROM publications pub \
                     WHERE pub.photo_id = p.id AND pub.platform = ?)"
                        .to_string(),
                );
                bind.push(Box::new(platform.to_string()));
            } else {
                wheres.push(self.facet_predicate_owned(facet)?);
            }
        }

        match query.culling_filter {
            CullingFilter::All => {}
            CullingFilter::Unrated => wheres.push("p.rating = 0".into()),
            CullingFilter::Pick => wheres.push("p.pick_state = 'pick'".into()),
            CullingFilter::Reject => wheres.push("p.pick_state = 'reject'".into()),
            CullingFilter::Edited => wheres.push("p.external_editors != ''".into()),
        }

        // Storage tier: where the photo's bytes live (by volume kind, matching the grid's
        // status icons). "local" = has a copy on a local volume (recent, on-disk photos);
        // "nas" = NAS-only, i.e. offloaded — no local copy but a backup exists.
        match query.storage_tier {
            StorageTier::All => {}
            StorageTier::Local => wheres.push(
                "EXISTS (SELECT 1 FROM photo_locations l JOIN volumes v ON v.id = l.volume_id \
                 WHERE l.photo_id = p.id AND v.kind = 'local')"
                    .into(),
            ),
            StorageTier::Nas => wheres.push(
                "NOT EXISTS (SELECT 1 FROM photo_locations l JOIN volumes v ON v.id = l.volume_id \
                   WHERE l.photo_id = p.id AND v.kind = 'local') \
                 AND EXISTS (SELECT 1 FROM photo_locations l JOIN volumes v ON v.id = l.volume_id \
                   WHERE l.photo_id = p.id AND v.kind = 'backup')"
                    .into(),
            ),
            // The safety axis, shared with `library_safety_summary` through the same
            // fragments so the panel's count and the list it shows you cannot disagree.
            StorageTier::AtRisk => wheres.push(format!(
                "{any} AND NOT {home}",
                any = super::safety::ANY_COPY_EXISTS,
                home = super::safety::HOME_COPY_EXISTS,
            )),
            StorageTier::Stale => wheres.push(
                "EXISTS (SELECT 1 FROM photo_location_companions c \
                   JOIN photo_locations l ON l.id = c.location_id \
                   WHERE l.photo_id = p.id AND c.source_mtime_seen IS NOT NULL \
                     AND c.source_mtime_seen > c.carried_mtime)"
                    .into(),
            ),
        }

        // Camera / lens exact-match filters (values come from distinct_photo_values, bound).
        if let Some(cam) = &query.camera {
            wheres.push("p.camera_model = ?".to_string());
            bind.push(Box::new(cam.clone()));
        }
        if let Some(l) = &query.lens {
            wheres.push("p.lens = ?".to_string());
            bind.push(Box::new(l.clone()));
        }

        // Colour labels, OR-combined within the filter (a photo has one label, so a
        // multi-select is a set-membership test). "" is a valid member: the No-label
        // option. NOCASE matches the smart-album text predicate's behaviour.
        if !query.labels.is_empty() {
            let placeholders = super::sqlite_param_placeholders(query.labels.len());
            wheres.push(format!("p.color_label COLLATE NOCASE IN ({placeholders})"));
            for label in &query.labels {
                bind.push(Box::new(label.clone()));
            }
        }

        let (mut cheap, mut cheap_binds): (Vec<String>, Vec<Box<dyn rusqlite::ToSql>>) = Default::default();
        if query.min_rating > 0 {
            cheap.push("p.rating >= ?".to_string());
            cheap_binds.push(Box::new(query.min_rating));
        }
        dates::capture_range(query.date_from.as_deref(), query.date_to.as_deref(), &mut cheap, &mut cheap_binds)?;
        if search::is_search(&query.search) {
            search::matching(&query.search, (cheap, cheap_binds), &mut wheres, &mut bind);
        } else {
            wheres.extend(cheap);
            bind.extend(cheap_binds);
        }

        Ok(QuerySql {
            from,
            wheres,
            binds: bind,
        })
    }
}

/// The ORDER BY clause for a query — always ending in `p.id` so the order is total.
///
/// Albums are explicitly ordered collections: honour their member order when viewing one.
/// Otherwise sort by "date taken", oldest first. Prefer the EXIF capture time; when it's
/// missing (e.g. iPhone HEICs / files stripped of EXIF) fall back to the file's
/// modification time (mtime_ns, always recorded on scan) so those photos slot into the
/// timeline chronologically instead of piling up at the end. capture_time is local-clock
/// ISO ("YYYY-MM-DDTHH:MM:SS"); mtime is true unix seconds — the small tz skew at the
/// EXIF/no-EXIF boundary is acceptable for sort.
fn order_by(query: &PhotoQuery) -> &'static str {
    if query.album_id.is_some() {
        return " ORDER BY ap.position, p.path COLLATE NOCASE, p.id";
    }
    match query.sort {
        // Sharpness sorts: unscored photos (NULL) always sort last so the ordering makes
        // sense in both directions and newly-indexed photos don't jump around.
        PhotoSort::SharpnessAsc => {
            " ORDER BY CASE WHEN p.sharpness IS NULL THEN 1 ELSE 0 END, \
             p.sharpness ASC, p.path COLLATE NOCASE, p.id"
        }
        PhotoSort::SharpnessDesc => {
            " ORDER BY CASE WHEN p.sharpness IS NULL THEN 1 ELSE 0 END, \
             p.sharpness DESC, p.path COLLATE NOCASE, p.id"
        }
        // A search: the photos found, then sorted. The `+` keeps SQLite from walking the whole
        // library in date order to pick them out.
        PhotoSort::Date if search::is_search(&query.search) => {
            " ORDER BY +COALESCE(CAST(strftime('%s', p.capture_time) AS INTEGER), \
             p.mtime_ns / 1000000000), p.path COLLATE NOCASE, p.id"
        }
        PhotoSort::Date => {
            " ORDER BY COALESCE(CAST(strftime('%s', p.capture_time) AS INTEGER), \
             p.mtime_ns / 1000000000), p.path COLLATE NOCASE, p.id"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_catalog(tag: &str) -> (Catalog, crate::test_support::TestSubPath) {
        let dir = crate::test_support::TestTmpDir::new(&format!("query-{tag}"));
        let root = dir.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let catalog = Catalog::open(&dir.join("test.chairphoto"), &root).unwrap();
        (catalog, dir.into_subpath("photos"))
    }

    #[test]
    fn only_restricts_to_the_listed_photos_and_keeps_the_order() {
        let (catalog, root) = temp_catalog("only");
        let ids: Vec<i64> = (0..4)
            .map(|i| {
                let path = root.join(format!("p{i}.jpg"));
                std::fs::write(&path, b"x").unwrap();
                catalog.upsert_photo(&path, None, i, 1).unwrap().id
            })
            .collect();
        let listed = |only: Vec<i64>| -> Vec<i64> {
            let query = PhotoQuery { only: Some(only.into()), ..Default::default() };
            catalog.list_photos(&query).unwrap().iter().map(|p| p.id).collect()
        };
        assert_eq!(listed(vec![ids[2], ids[0], 9999]).len(), 2);
        assert!(!listed(vec![ids[2], ids[0]]).contains(&ids[1]));
        assert!(listed(vec![]).is_empty(), "no ids: no photos, not every photo");
        assert_eq!(listed((0..100_000).collect()).len(), 4, "a long list is one parameter");
    }

    /// `EXPLAIN QUERY PLAN` for a statement, one row per line. `EXPLAIN` carries the same
    /// parameter slots as the statement it explains, so the real binds must be passed
    /// through — rusqlite rejects a count mismatch.
    fn plan_of(catalog: &Catalog, sql: &str, binds: &[Box<dyn rusqlite::ToSql>]) -> String {
        let params: Vec<&dyn rusqlite::ToSql> = binds.iter().map(|b| b.as_ref()).collect();
        let mut stmt = catalog
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        let rows: Vec<String> = stmt
            .query_map(params.as_slice(), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows.join("\n")
    }

    /// The library grid's default ordering must be served by `idx_photos_sort_date`, not
    /// by sorting the whole matching set in a temp B-tree.
    ///
    /// This is a **plan** assertion rather than a timing one on purpose: on an empty test
    /// catalog every plan is instant, so a timing test would pass no matter what SQLite
    /// chose. On the owner's 165k-photo catalog the difference this guards is 176 ms
    /// versus 0.59 ms, because the temp-B-tree plan sorts all 144,242 matching rows to
    /// return a 200-row window.
    ///
    /// What makes this fragile enough to be worth pinning: SQLite matches an index on an
    /// expression by comparing parsed expressions, so `order_by`'s Date arm and
    /// `idx_photos_sort_date` in `schema::SCHEMA_SQL` must stay identical. Edit one
    /// without the other and the query keeps returning exactly the right rows — it just
    /// silently goes back to being ~300x slower, which no correctness test would notice.
    #[test]
    fn the_default_library_ordering_is_served_by_an_index_not_a_temp_btree() {
        let (cat, _root) = temp_catalog("sort-plan");
        // The catalog must hold enough rows for the planner to care. On an empty table
        // every strategy costs nothing, and SQLite happily picks the temp-B-tree sort —
        // so an unpopulated version of this test fails for a reason that says nothing
        // about the index. Populate, then refresh statistics, exactly as a finished scan
        // does (`phase_b_enrich` calls `Catalog::optimize`).
        cat.conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 5000)
                 INSERT INTO photos
                   (uuid, path, mtime_ns, size, extension, capture_time, created_at, updated_at)
                 SELECT 'u'||i, 'p'||i||'.arw', i * 1000000000, 1, 'arw',
                        CASE WHEN i % 4 = 0 THEN NULL
                             ELSE '2026-01-01T00:00:' || printf('%02d', i % 60) END,
                        0, 0
                 FROM n;",
            )
            .unwrap();
        cat.optimize();

        let query = PhotoQuery {
            window: Some(PhotoWindow::new(0, 200)),
            ..PhotoQuery::default()
        };
        assert_eq!(query.sort, PhotoSort::Date, "guarding the default sort");

        let (sql, binds) = cat.list_photos_sql(&query).unwrap();
        let plan = plan_of(&cat, &sql, &binds);

        assert!(
            !plan.contains("USE TEMP B-TREE FOR ORDER BY"),
            "the default library ordering fell back to a full temp-B-tree sort — \
             `order_by`'s Date arm and `idx_photos_sort_date` (catalog/schema.rs) have \
             drifted apart, or the index is missing. Plan was:\n{plan}"
        );
        assert!(
            plan.contains("idx_photos_sort_date"),
            "expected the ordering to be served by idx_photos_sort_date. Plan was:\n{plan}"
        );
        // These 5,000 photos hold no stack: without a hint the badge's count scanned them all
        // for each row; listing 168,000 photos had not finished after nine minutes.
        assert!(!plan.contains("SCAN c"), "the stack badge's count scans the table. Plan was:\n{plan}");
    }

    /// The index has to exist on catalogs that predate it, not only on freshly created
    /// ones. It lives in `SCHEMA_SQL`, which `migrate_locked` replays on every open, so
    /// reopening is the upgrade path — this asserts that actually holds.
    #[test]
    fn the_sort_index_appears_on_an_existing_catalog_when_it_is_reopened() {
        let dir = crate::test_support::TestTmpDir::new("query-sort-upgrade");
        let root = dir.join("photos");
        std::fs::create_dir_all(&root).unwrap();
        let path = dir.join("test.chairphoto");

        // Simulate a pre-index catalog: open once, then drop the index behind the app's
        // back, exactly as an older ChairPhoto would have left it.
        {
            let cat = Catalog::open(&path, &root).unwrap();
            cat.conn
                .execute_batch("DROP INDEX IF EXISTS idx_photos_sort_date;")
                .unwrap();
            let count: i64 = cat
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_photos_sort_date'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "precondition: the index is gone before reopening");
        }

        let cat = Catalog::open(&path, &root).unwrap();
        let count: i64 = cat
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_photos_sort_date'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "reopening an existing catalog must create idx_photos_sort_date — otherwise \
             every catalog created before this change keeps the slow plan forever"
        );
    }

    /// `Catalog::optimize` must actually populate `sqlite_stat1`, not merely return
    /// without error.
    ///
    /// The distinction is the whole point: `optimize` swallows errors by contract, so
    /// "it ran" proves nothing. An earlier draft of this test ran `ANALYZE` itself before
    /// calling `optimize`, which made it pass against an implementation that did nothing —
    /// and it did pass, while the real planner statistics stayed empty. Assert the
    /// observable effect, with no help.
    #[test]
    fn optimize_populates_planner_statistics() {
        let (cat, _root) = temp_catalog("optimize");
        // ANALYZE records nothing for an empty table, so give it rows to sample.
        // A recursive CTE rather than `generate_series` — the bundled SQLite this crate
        // links is built without that extension.
        cat.conn
            .execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i < 500)
                 INSERT INTO photos (uuid, path, mtime_ns, size, extension, created_at, updated_at)
                 SELECT 'u'||i, 'p'||i||'.arw', i, 1, 'arw', 0, 0 FROM n;",
            )
            .unwrap();
        cat.optimize();

        let has_stats: i64 = cat
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='sqlite_stat1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(has_stats, 1, "expected ANALYZE to have created sqlite_stat1");

        // And the catalog still answers queries afterwards.
        let n = cat.count_photos(&PhotoQuery::default()).unwrap();
        assert_eq!(n, 500);
    }

    #[test]
    fn query_defaults_to_the_whole_library_oldest_first() {
        let query: PhotoQuery = serde_json::from_value(json!({})).unwrap();
        assert_eq!(query, PhotoQuery::default());
        assert_eq!(query.culling_filter, CullingFilter::All);
        assert_eq!(query.storage_tier, StorageTier::All);
        assert_eq!(query.sort, PhotoSort::Date);
        assert!(query.window.is_none());
    }

    #[test]
    fn query_deserializes_the_camel_case_the_frontend_sends() {
        let query: PhotoQuery = serde_json::from_value(json!({
            "tagId": 7,
            "smartAlbumId": 3,
            "cullingFilter": "unrated",
            "storageTier": "nas",
            "sort": "sharpness_asc",
            "labels": ["Red", ""],
            "window": { "offset": 500, "limit": 250 },
        }))
        .unwrap();
        assert_eq!(query.tag_id, Some(7));
        assert_eq!(query.smart_album_id, Some(3));
        assert_eq!(query.culling_filter, CullingFilter::Unrated);
        assert_eq!(query.storage_tier, StorageTier::Nas);
        assert_eq!(query.sort, PhotoSort::SharpnessAsc);
        assert_eq!(query.labels, vec!["Red".to_string(), String::new()]);
        assert_eq!(query.window, Some(PhotoWindow::new(500, 250)));
    }

    // The typed boundary is only worth having if it *rejects*. These three are what the
    // old positional string tuple let through: a typo'd sort silently fell back to "date",
    // and an unknown filter/tier only failed once it reached the SQL builder.
    #[test]
    fn a_misspelled_sort_is_rejected_at_the_boundary() {
        let err = serde_json::from_value::<PhotoQuery>(json!({ "sort": "sharpnesss_asc" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("sharpness_asc"), "{err}");
    }

    #[test]
    fn an_unknown_filter_or_tier_is_rejected_at_the_boundary() {
        assert!(serde_json::from_value::<PhotoQuery>(json!({ "cullingFilter": "bogus" })).is_err());
        assert!(serde_json::from_value::<PhotoQuery>(json!({ "storageTier": "cloud" })).is_err());
    }

    /// The drift alarm: a field TypeScript sends that Rust does not know must fail loudly.
    /// Accepted silently, a renamed filter would just stop being applied.
    #[test]
    fn an_unknown_field_is_rejected_rather_than_ignored() {
        let err = serde_json::from_value::<PhotoQuery>(json!({ "colorLabel": "Red" }))
            .unwrap_err()
            .to_string();
        assert!(err.contains("colorLabel"), "{err}");
    }

    #[test]
    fn every_sort_ends_in_the_primary_key_so_the_order_is_total() {
        let sorts = [
            PhotoSort::Date,
            PhotoSort::SharpnessAsc,
            PhotoSort::SharpnessDesc,
        ];
        for sort in sorts {
            let clause = order_by(&PhotoQuery {
                sort,
                ..Default::default()
            });
            assert!(clause.trim_end().ends_with("p.id"), "{sort:?}: {clause}");
        }
        let album = order_by(&PhotoQuery {
            album_id: Some(1),
            ..Default::default()
        });
        assert!(album.trim_end().ends_with("p.id"), "{album}");
        assert!(album.contains("ap.position"), "{album}");
    }
}
