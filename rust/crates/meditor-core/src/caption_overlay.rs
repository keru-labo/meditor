//! Tracks subtitle intervals against the most recently presented video frame and indexes
//! caption intervals for O(log N + k) point and window queries.

use crate::project::Caption;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
struct IndexedInterval {
    row: usize,
    start_us: i64,
    end_us: i64,
}

/// Sorted max-end segment tree plus ID map over a project's caption slice.
///
/// Answers point queries (`active_rows_at`), window overlap queries (`overlapping_rows`,
/// `overlapping_page`), and ID lookups (`row_by_id`) without linear scans.
#[derive(Clone, Debug, Default)]
pub struct CaptionIntervalIndex {
    entries: Vec<IndexedInterval>,
    max_end: Vec<i64>,
    leaves: usize,
    is_naturally_sorted: bool,
    by_id: HashMap<String, usize>,
}

impl CaptionIntervalIndex {
    pub fn build(captions: &[Caption]) -> Self {
        let mut entries: Vec<IndexedInterval> = captions
            .iter()
            .enumerate()
            .map(|(row, caption)| IndexedInterval {
                row,
                start_us: caption.start_us,
                end_us: caption.end_us,
            })
            .collect();
        let is_naturally_sorted = entries
            .windows(2)
            .all(|pair| pair[0].start_us <= pair[1].start_us);
        if !is_naturally_sorted {
            entries.sort_by_key(|entry| (entry.start_us, entry.row));
        }
        let leaves = entries.len().max(1).next_power_of_two();
        let mut max_end = vec![i64::MIN; leaves * 2];
        for (index, entry) in entries.iter().enumerate() {
            max_end[leaves + index] = entry.end_us;
        }
        for node in (1..leaves).rev() {
            max_end[node] = max_end[node * 2].max(max_end[node * 2 + 1]);
        }
        let mut by_id = HashMap::with_capacity(captions.len());
        for (row, caption) in captions.iter().enumerate() {
            by_id.entry(caption.id.clone()).or_insert(row);
        }
        Self {
            entries,
            max_end,
            leaves,
            is_naturally_sorted,
            by_id,
        }
    }

    pub fn row_by_id(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    /// Returns original caption row indices active at `time_us` (`start_us <= time_us < end_us`),
    /// ordered by ascending original row index.
    pub fn active_rows_at(&self, time_us: i64) -> Vec<usize> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let limit = self
            .entries
            .partition_point(|entry| entry.start_us <= time_us);
        if limit == 0 {
            return Vec::new();
        }
        let mut matched_entries = Vec::new();
        visit_intervals(
            &self.max_end,
            1,
            0..self.leaves,
            limit,
            time_us,
            &mut matched_entries,
        );
        let mut rows: Vec<usize> = matched_entries
            .into_iter()
            .map(|entry_idx| self.entries[entry_idx].row)
            .collect();
        if !self.is_naturally_sorted {
            rows.sort_unstable();
        }
        rows
    }

    /// Returns original caption row indices overlapping `[range_start, range_end)`
    /// (`start_us < range_end && end_us > range_start`), ordered by ascending original row index.
    pub fn overlapping_rows(&self, range_start: i64, range_end: i64) -> Vec<usize> {
        if self.entries.is_empty() || range_start >= range_end {
            return Vec::new();
        }
        let limit = self
            .entries
            .partition_point(|entry| entry.start_us < range_end);
        if limit == 0 {
            return Vec::new();
        }
        let mut matched_entries = Vec::new();
        visit_intervals(
            &self.max_end,
            1,
            0..self.leaves,
            limit,
            range_start,
            &mut matched_entries,
        );
        let mut rows: Vec<usize> = matched_entries
            .into_iter()
            .map(|entry_idx| self.entries[entry_idx].row)
            .collect();
        if !self.is_naturally_sorted {
            rows.sort_unstable();
        }
        rows
    }

    /// Returns `(page_rows, has_more)` for captions overlapping `[range_start, range_end)`.
    /// When the underlying captions are sorted by `start_us` (the normal invariant), traversal
    /// stops as soon as `offset + limit + 1` matches are found.
    pub fn overlapping_page(
        &self,
        range_start: i64,
        range_end: i64,
        offset: usize,
        limit: usize,
    ) -> (Vec<usize>, bool) {
        if self.entries.is_empty() || range_start >= range_end || limit == 0 {
            return (Vec::new(), false);
        }
        let upper = self
            .entries
            .partition_point(|entry| entry.start_us < range_end);
        if upper == 0 {
            return (Vec::new(), false);
        }
        if !self.is_naturally_sorted {
            let all = self.overlapping_rows(range_start, range_end);
            let total = all.len();
            let page_end = offset.saturating_add(limit).min(total);
            let page = if offset < total {
                all[offset..page_end].to_vec()
            } else {
                Vec::new()
            };
            return (page, page_end < total);
        }
        let mut page = Vec::with_capacity(limit.min(upper));
        let mut seen = 0usize;
        let mut has_more = false;
        visit_intervals_paged(
            &self.max_end,
            1,
            0..self.leaves,
            upper,
            range_start,
            offset,
            limit,
            &mut seen,
            &mut page,
            &mut has_more,
        );
        (page, has_more)
    }
}

#[allow(clippy::too_many_arguments)]
fn visit_intervals_paged(
    max_end: &[i64],
    node: usize,
    rows: std::ops::Range<usize>,
    limit_idx: usize,
    range_start: i64,
    offset: usize,
    page_limit: usize,
    seen: &mut usize,
    page: &mut Vec<usize>,
    has_more: &mut bool,
) {
    if *has_more || rows.start >= limit_idx || max_end[node] <= range_start {
        return;
    }
    if rows.len() == 1 {
        if *seen < offset {
            *seen += 1;
        } else if page.len() < page_limit {
            page.push(rows.start);
            *seen += 1;
        } else {
            *has_more = true;
        }
        return;
    }

    let middle = rows.start + rows.len() / 2;
    visit_intervals_paged(
        max_end,
        node * 2,
        rows.start..middle,
        limit_idx,
        range_start,
        offset,
        page_limit,
        seen,
        page,
        has_more,
    );
    if !*has_more {
        visit_intervals_paged(
            max_end,
            node * 2 + 1,
            middle..rows.end,
            limit_idx,
            range_start,
            offset,
            page_limit,
            seen,
            page,
            has_more,
        );
    }
}

#[derive(Default)]
pub struct CaptionOverlay {
    max_end: Vec<i64>,
    leaves: usize,
    frame_time: Option<i64>,
    active: Vec<usize>,
    scratch: Vec<usize>,
}

impl CaptionOverlay {
    pub fn rebuild(&mut self, captions: &[Caption]) -> String {
        // The project reader and SRT importer keep rows in stable start-time order.
        self.leaves = captions.len().next_power_of_two();
        self.max_end = vec![i64::MIN; self.leaves * 2];
        for (index, caption) in captions.iter().enumerate() {
            self.max_end[self.leaves + index] = caption.end_us;
        }
        for node in (1..self.leaves).rev() {
            self.max_end[node] = self.max_end[node * 2].max(self.max_end[node * 2 + 1]);
        }
        self.find_active(captions);
        std::mem::swap(&mut self.active, &mut self.scratch);
        caption_text(captions, &self.active)
    }

    pub fn clear_frame(&mut self) {
        self.frame_time = None;
        self.active.clear();
    }

    pub fn present(&mut self, captions: &[Caption], timeline_us: i64) -> Option<String> {
        if self.frame_time == Some(timeline_us) {
            return None;
        }
        self.frame_time = Some(timeline_us);
        self.find_active(captions);
        if self.active == self.scratch {
            return None;
        }
        std::mem::swap(&mut self.active, &mut self.scratch);
        Some(caption_text(captions, &self.active))
    }

    pub fn edit(&self, captions: &[Caption], row: usize) -> Option<String> {
        self.active
            .binary_search(&row)
            .ok()
            .map(|_| caption_text(captions, &self.active))
    }

    fn find_active(&mut self, captions: &[Caption]) {
        self.scratch.clear();
        let Some(time) = self.frame_time else { return };
        let limit = captions.partition_point(|caption| caption.start_us <= time);
        if limit > 0 {
            visit_intervals(
                &self.max_end,
                1,
                0..self.leaves,
                limit,
                time,
                &mut self.scratch,
            );
        }
    }
}

fn visit_intervals(
    max_end: &[i64],
    node: usize,
    rows: std::ops::Range<usize>,
    limit: usize,
    time: i64,
    active: &mut Vec<usize>,
) {
    if rows.start >= limit || max_end[node] <= time {
        return;
    }
    if rows.len() == 1 {
        active.push(rows.start);
        return;
    }

    let middle = rows.start + rows.len() / 2;
    visit_intervals(max_end, node * 2, rows.start..middle, limit, time, active);
    visit_intervals(max_end, node * 2 + 1, middle..rows.end, limit, time, active);
}

fn caption_text(captions: &[Caption], active: &[usize]) -> String {
    let mut text = String::new();
    for &row in active {
        let cue = &captions[row];
        if cue.text.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&cue.text);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start_us: i64, end_us: i64, speaker: &str, text: &str) -> Caption {
        Caption {
            id: format!("{start_us}:{end_us}:{text}"),
            start_us,
            end_us,
            speaker: speaker.to_owned(),
            text: text.to_owned(),
        }
    }

    #[test]
    fn displays_overlapping_cues_and_excludes_ends_in_both_directions() {
        let cues = [
            cue(0, 20, "話者A", "first\nline"),
            cue(10, 30, "", "overlap"),
            cue(20, 25, "話者B", "A: replacement"),
            cue(20, 25, "話者C", ""),
        ];
        let mut overlay = CaptionOverlay::default();
        assert_eq!(overlay.rebuild(&cues), "");
        assert_eq!(overlay.present(&cues, 0).unwrap(), "first\nline");
        assert_eq!(overlay.present(&cues, 9), None);
        assert_eq!(overlay.present(&cues, 10).unwrap(), "first\nline\noverlap");
        assert_eq!(
            overlay.present(&cues, 20).unwrap(),
            "overlap\nA: replacement"
        );
        assert_eq!(overlay.present(&cues, 25).unwrap(), "overlap");
        assert_eq!(overlay.present(&cues, 30).unwrap(), "");
        assert_eq!(overlay.present(&cues, 10).unwrap(), "first\nline\noverlap");
    }

    #[test]
    fn retains_long_intervals_and_refreshes_active_edits_and_replacements() {
        let mut cues = vec![cue(0, 25_000, "", "long")];
        cues.extend((1..10_000).map(|start| cue(start, start + 1, "", "one frame")));
        let mut overlay = CaptionOverlay::default();
        overlay.rebuild(&cues);
        assert_eq!(overlay.present(&cues, 10_001).unwrap(), "long");
        assert_eq!(overlay.edit(&cues, 9_999), None);
        cues[0].text = "edited".into();
        assert_eq!(overlay.edit(&cues, 0).unwrap(), "edited");
        assert_eq!(overlay.rebuild(&[cue(0, 20_000, "", "new")]), "new");
        overlay.clear_frame();
        assert_eq!(overlay.rebuild(&[cue(0, 20_000, "", "new")]), "");
    }

    #[test]
    fn interval_index_handles_10k_cues_paging_long_spans_and_unsorted_inputs() {
        let mut cues = Vec::with_capacity(10_001);
        cues.push(cue(0, 5_000_000, "A", "long"));
        for i in 0..10_000i64 {
            cues.push(cue(i * 1_000, i * 1_000 + 800, "B", &format!("c{i}")));
        }
        let index = CaptionIntervalIndex::build(&cues);
        assert_eq!(index.row_by_id("0:5000000:long"), Some(0));
        assert_eq!(index.row_by_id("9999000:9999800:c9999"), Some(10_000));
        assert_eq!(index.row_by_id("missing"), None);

        // Long span (row 0) must still appear in windows deep into the timeline.
        let active = index.active_rows_at(4_000_500);
        assert_eq!(active, vec![0, 4_001]);

        // Paged window over the full 10k captions returns exact slice and has_more.
        let (page0, more0) = index.overlapping_page(0, 20_000_000, 0, 50);
        assert_eq!(page0.len(), 50);
        assert_eq!(page0[0], 0);
        assert_eq!(page0[49], 49);
        assert!(more0);

        let (tail, more_tail) = index.overlapping_page(9_990_000, 10_000_000, 0, 50);
        assert_eq!(tail, (9_991..=10_000).collect::<Vec<_>>());
        assert!(!more_tail);

        // Unsorted input still preserves original row ordering on queries.
        let unsorted = [
            cue(500, 600, "", "late"),
            cue(100, 700, "", "early-long"),
            cue(200, 300, "", "mid"),
        ];
        let unsorted_idx = CaptionIntervalIndex::build(&unsorted);
        assert_eq!(unsorted_idx.active_rows_at(550), vec![0, 1]);
        assert_eq!(
            unsorted_idx.overlapping_page(0, 1_000, 1, 2),
            (vec![1, 2], false)
        );
    }
}
