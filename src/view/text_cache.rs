use super::View;
use crate::ext::ScreenExt;
use std::ops::Range;

/// Text and physical-row hashes share one validity bit and retain their buffers
/// across invalidation. Full-grid and history-inclusive documents remain lazy
/// and independent, as do the current and finalized snapshots.
#[derive(Default)]
pub(super) struct TextCache {
    pub(super) text: String,
    pub(super) row_hashes: Vec<u64>,
    pub(super) links: Vec<Range<usize>>,
    pub(super) valid: bool,
}

impl TextCache {
    pub(super) fn invalidate(&mut self) {
        self.valid = false;
        self.row_hashes.clear();
        self.links.clear();
    }

    pub(super) fn refresh(&mut self, write: impl FnOnce(&mut String, &mut Vec<Range<usize>>)) {
        if self.valid {
            return;
        }
        write(&mut self.text, &mut self.links);
        compute_row_hashes(&self.text, &mut self.row_hashes);
        self.valid = true;
    }

    pub(super) fn finalize_from(&mut self, current: &Self) {
        if current.valid {
            self.text.clone_from(&current.text);
            self.row_hashes.clone_from(&current.row_hashes);
            self.valid = true;
        } else {
            self.invalidate();
        }
    }
}

#[derive(Default)]
pub(super) struct TextCachePair {
    pub(super) current: TextCache,
    pub(super) previous: TextCache,
}

impl TextCachePair {
    pub(super) fn comparison(&self, evicted_rows: usize) -> (&str, &str, &[u64], &[u64]) {
        debug_assert!(self.current.valid);
        debug_assert!(self.previous.valid);
        let evicted_rows = evicted_rows.min(self.previous.row_hashes.len());
        let previous_byte_offset = row_byte_offset(&self.previous.text, evicted_rows);
        (
            &self.previous.text[previous_byte_offset..],
            &self.current.text,
            &self.previous.row_hashes[evicted_rows..],
            &self.current.row_hashes,
        )
    }
}

#[derive(Default)]
pub(super) struct TextCaches {
    pub(super) full: TextCachePair,
    pub(super) document: TextCachePair,
}

impl TextCaches {
    pub(super) fn invalidate_current(&mut self) {
        self.full.current.invalidate();
        self.document.current.invalidate();
    }

    pub(super) fn invalidate_previous(&mut self) {
        self.full.previous.invalidate();
        self.document.previous.invalidate();
    }

    pub(super) fn finalize(&mut self) {
        self.full.previous.finalize_from(&self.full.current);
        self.document.previous.finalize_from(&self.document.current);
    }
}

impl View {
    pub(super) fn invalidate_visible_cache(&mut self) {
        self.text_caches.invalidate_current();
    }

    /// Returns the entire line at the specified row.
    pub fn line(&self, row: u16) -> String {
        self.screen().contents_between(row, 0, row, self.size().1)
    }

    /// Returns the word at the specified coordinates.
    pub fn word(&self, row: u16, col: u16) -> String {
        let start = self.screen().find_word_start(row, col);
        let end = self.screen().find_word_end(row, col);
        self.screen().contents_between(row, start, row, end + 1)
    }

    /// Returns the character at the specified coordinates.
    pub fn character(&self, row: u16, col: u16) -> String {
        self.screen().contents_between(row, col, row, col + 1)
    }

    pub(crate) fn line_with_links(&self, row: u16) -> (String, Vec<Range<usize>>) {
        self.screen()
            .contents_with_links(row, 0, row, self.size().1)
    }

    pub(crate) fn word_with_links(&self, row: u16, col: u16) -> (String, Vec<Range<usize>>) {
        let screen = self.screen();
        let start = screen.find_word_start(row, col);
        let end = screen.find_word_end(row, col);
        screen.contents_with_links(row, start, row, end + 1)
    }

    pub(crate) fn character_with_links(&self, row: u16, col: u16) -> (String, Vec<Range<usize>>) {
        self.screen().contents_with_links(row, col, row, col + 1)
    }

    /// Returns the contents of the full screen, including blank lines.
    pub fn contents_full(&self) -> String {
        self.screen().contents_full()
    }

    /// Writes the contents of the full screen, including blank lines, into `out`.
    pub fn contents_full_into(&self, out: &mut String) {
        self.screen().contents_full_into(out);
    }

    pub fn full_contents_cached(&mut self) -> (&str, &str, &[u64], &[u64]) {
        self.prepare_full_contents_cache();
        self.full_contents_from_cache()
    }

    pub(crate) fn prepare_full_contents_cache(&mut self) {
        self.ensure_cached_full();
        self.ensure_cached_prev_full();
    }

    pub(crate) fn full_contents_from_cache(&self) -> (&str, &str, &[u64], &[u64]) {
        self.text_caches.full.comparison(0)
    }

    pub(crate) fn full_contents_if_cached(&self) -> Option<(&str, &str, &[u64], &[u64])> {
        (self.text_caches.full.current.valid && self.text_caches.full.previous.valid)
            .then(|| self.full_contents_from_cache())
    }

    /// Returns the previous and current complete review documents: retained
    /// history followed by the visible grid. The accompanying hashes use the
    /// same physical-row coordinates as the strings.
    pub(crate) fn prepare_document_contents_cache(&mut self) {
        self.ensure_cached_document();
        self.ensure_cached_prev_document();
    }

    pub(crate) fn document_contents_cached(&self) -> (&str, &str, &[u64], &[u64]) {
        // Align the two retained documents by absolute history row. When the
        // history cap evicts a prefix, comparing the raw strings could mistake
        // a repeated new tail for unchanged text. Removing that known-deleted
        // prefix preserves row identity even when every row has equal text.
        let evicted_rows = self
            .screen()
            .history_origin
            .saturating_sub(self.prev_screen.history_origin);
        self.text_caches.document.comparison(evicted_rows)
    }

    #[cfg(test)]
    pub(crate) fn document_contents_cache_is_prepared_for_test(&self) -> bool {
        self.text_caches.document.current.valid || self.text_caches.document.previous.valid
    }

    pub(crate) fn current_contents_link_spans(&self, document: bool) -> &[Range<usize>] {
        let cache = if document {
            &self.text_caches.document
        } else {
            &self.text_caches.full
        };
        debug_assert!(cache.current.valid);
        &cache.current.links
    }

    fn ensure_cached_full(&mut self) {
        if self.text_caches.full.current.valid {
            return;
        }
        // Move the retained buffers out while borrowing the accessible screen;
        // this does not clone the snapshot or allocate replacement buffers.
        let mut cache = std::mem::take(&mut self.text_caches.full.current);
        let screen = self.presentation.screen(&self.engine);
        cache.refresh(|out, links| screen.physical_contents_with_links_into(false, out, links));
        self.text_caches.full.current = cache;
    }

    fn ensure_cached_prev_full(&mut self) {
        self.text_caches
            .full
            .previous
            .refresh(|out, _| self.prev_screen.contents_full_into(out));
    }

    fn ensure_cached_document(&mut self) {
        if self.text_caches.document.current.valid {
            return;
        }
        let use_committed = self.presentation.uses_committed_snapshot();
        let mut cache = std::mem::take(&mut self.text_caches.document.current);
        cache.refresh(|out, links| {
            if use_committed {
                self.presentation
                    .committed_snapshot
                    .physical_contents_with_links_into(true, out, links);
            } else {
                self.engine
                    .snapshot_with_history()
                    .physical_contents_with_links_into(true, out, links);
            }
        });
        self.text_caches.document.current = cache;
    }

    fn ensure_cached_prev_document(&mut self) {
        self.text_caches
            .document
            .previous
            .refresh(|out, _| self.prev_screen.document_contents_into(out));
    }
}

fn row_byte_offset(contents: &str, row: usize) -> usize {
    if row == 0 {
        return 0;
    }
    contents
        .match_indices('\n')
        .nth(row - 1)
        .map_or(contents.len(), |(offset, _)| offset + 1)
}

pub(super) fn compute_row_hashes(source: &str, out: &mut Vec<u64>) {
    out.clear();
    for line in source.split_terminator('\n') {
        out.push(fnv1a_64(line.as_bytes()));
    }
}

pub(super) fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
