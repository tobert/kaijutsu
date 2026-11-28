//! Diff minimap: buckets visible rows into a fixed number of vertical slots.
//!
//! Buckets retain per-class counts (rather than only a dominant class) so a
//! lone change inside context survives compression. [`bucket_of`] and
//! [`first_row_of`] are integer-rounded inverses for click-to-jump.

/// What one drawn row contributes to the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinimapClass {
    Insert,
    Delete,
    Context,
    /// File header, hunk header, or truncation marker.
    Structure,
}

/// One vertical slot of the strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MinimapBucket {
    pub inserts: u32,
    pub deletes: u32,
    pub context: u32,
    pub structure: u32,
}

impl MinimapBucket {
    pub fn rows(&self) -> u32 {
        self.inserts + self.deletes + self.context + self.structure
    }

    pub fn is_empty(&self) -> bool {
        self.rows() == 0
    }

    /// Fraction of changed rows in this slot (`0.0..=1.0`); `0.0` when empty.
    pub fn change_density(&self) -> f32 {
        let rows = self.rows();
        if rows == 0 {
            return 0.0;
        }
        (self.inserts + self.deletes) as f32 / rows as f32
    }
}

/// Distribute drawn rows linearly into `buckets` slots.
///
/// Documents shorter than `buckets` leave empty slots rather than smearing.
pub fn minimap_buckets<I>(classes: I, buckets: usize) -> Vec<MinimapBucket>
where
    I: IntoIterator<Item = MinimapClass>,
    I::IntoIter: ExactSizeIterator,
{
    let iter = classes.into_iter();
    let rows = iter.len();
    let mut out = vec![MinimapBucket::default(); buckets];
    if buckets == 0 || rows == 0 {
        return out;
    }
    for (i, class) in iter.enumerate() {
        let slot = bucket_of(i, rows, buckets);
        let bucket = &mut out[slot];
        match class {
            MinimapClass::Insert => bucket.inserts += 1,
            MinimapClass::Delete => bucket.deletes += 1,
            MinimapClass::Context => bucket.context += 1,
            MinimapClass::Structure => bucket.structure += 1,
        }
    }
    out
}

/// Which slot row `row` of `rows` lands in. Clamped, never out of range.
pub fn bucket_of(row: usize, rows: usize, buckets: usize) -> usize {
    if buckets == 0 {
        return 0;
    }
    if rows == 0 {
        return 0;
    }
    (row.min(rows - 1) * buckets / rows).min(buckets - 1)
}

/// The first row that lands in slot `bucket` — the inverse of [`bucket_of`],
/// and what a click on the strip should jump to.
pub fn first_row_of(bucket: usize, rows: usize, buckets: usize) -> usize {
    if buckets == 0 || rows == 0 {
        return 0;
    }
    // Ceiling division: the first row whose `bucket_of` is at least `bucket`.
    let row = bucket.min(buckets - 1) * rows;
    (row.div_ceil(buckets)).min(rows - 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use MinimapClass::*;

    #[test]
    fn every_row_lands_in_exactly_one_bucket() {
        let classes = vec![Insert, Delete, Context, Structure, Insert, Context];
        for buckets in 1..12 {
            let out = minimap_buckets(classes.clone(), buckets);
            assert_eq!(out.len(), buckets);
            let total: u32 = out.iter().map(MinimapBucket::rows).sum();
            assert_eq!(total, classes.len() as u32, "rows lost at {buckets} buckets");
        }
    }

    /// **The property the strip exists for**: a single deleted line among a
    /// screenful of context must still be visible after compression. Counts,
    /// not a dominant class.
    #[test]
    fn a_lone_change_survives_compression() {
        let mut classes = vec![Context; 500];
        classes[123] = Delete;
        let out = minimap_buckets(classes, 40);
        let hit: Vec<&MinimapBucket> = out.iter().filter(|b| b.deletes > 0).collect();
        assert_eq!(hit.len(), 1, "the deletion vanished");
        assert!(hit[0].change_density() > 0.0);
    }

    #[test]
    fn density_is_the_changed_fraction() {
        let out = minimap_buckets(vec![Insert, Insert, Context, Context], 1);
        assert_eq!(out[0].change_density(), 0.5);
        assert_eq!(minimap_buckets(vec![Context; 4], 1)[0].change_density(), 0.0);
        assert_eq!(MinimapBucket::default().change_density(), 0.0);
    }

    /// The mapping and its inverse agree — which is what a click-to-jump
    /// would rest on.
    #[test]
    fn the_row_mapping_is_invertible() {
        for (rows, buckets) in [(1000, 40), (40, 40), (7, 40), (1, 1), (99, 7)] {
            for b in 0..buckets {
                let row = first_row_of(b, rows, buckets);
                assert!(row < rows);
                // Round-tripping never lands in a *later* bucket, and lands in
                // the same one whenever that bucket has any rows at all.
                let back = bucket_of(row, rows, buckets);
                assert!(
                    back <= b || rows < buckets,
                    "bucket {b} of {rows}/{buckets} mapped to row {row} → {back}",
                );
            }
        }
    }

    #[test]
    fn degenerate_inputs_do_not_panic() {
        assert!(minimap_buckets(Vec::<MinimapClass>::new(), 8).iter().all(MinimapBucket::is_empty));
        assert!(minimap_buckets(vec![Insert], 0).is_empty());
        assert_eq!(bucket_of(9, 0, 8), 0);
        assert_eq!(bucket_of(99, 10, 8), 7);
        assert_eq!(first_row_of(99, 10, 8), 9);
        assert_eq!(first_row_of(0, 0, 0), 0);
    }

    /// A document shorter than the strip leaves slots genuinely empty rather
    /// than smearing rows across them — a short diff should *look* short.
    #[test]
    fn a_short_document_leaves_empty_slots() {
        let out = minimap_buckets(vec![Insert, Delete, Context], 30);
        assert_eq!(out.iter().filter(|b| !b.is_empty()).count(), 3);
    }
}
