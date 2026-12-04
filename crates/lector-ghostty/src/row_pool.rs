#![forbid(unsafe_code)]

use crate::Error;
use crate::ffi;
use crate::handles::{cell_query, normalize_style};
use crate::snapshot::{CellSnapshot, ColorSnapshot, StyleSnapshot};
use std::{borrow::Cow, sync::Arc};

/// Decoded viewport rows. Each entry pairs a row's raw cell values (and, for
/// a styled row, every cell's normalized style) with the cells decoded from
/// them; together these fully determine the cells of a row without grapheme
/// clusters or hyperlinks. Lookups compare that content, never positions, so
/// an entry is a correct pair wherever it sits; entries are updated in place
/// as rows are read, and the worst outcome of an overwritten entry is a missed
/// reuse. Keys live in flat buffers so steady-state refreshes allocate
/// nothing here.
#[derive(Default)]
pub(crate) struct PlainRowPool {
    cols: usize,
    raw: Vec<ffi::Cell>,
    /// Per-cell styles, meaningful only for styled entries.
    styles: Vec<StyleSnapshot>,
    cells: Vec<Option<PoolCells>>,
    /// Reused buffer for the styles of the row being read.
    pub(crate) scratch_styles: Vec<StyleSnapshot>,
    /// Offset of the most recent match, probed first so a scroll usually
    /// matches on its first comparison.
    probe_offset: isize,
}

impl PlainRowPool {
    /// Keeps entries when the geometry is unchanged and empties the pool
    /// otherwise.
    pub(crate) fn prepare(&mut self, rows: usize, cols: usize) {
        if self.cols == cols && self.cells.len() == rows {
            return;
        }
        self.cols = cols;
        self.raw.clear();
        self.raw.resize(rows.saturating_mul(cols), 0);
        self.styles.clear();
        self.styles
            .resize(rows.saturating_mul(cols), StyleSnapshot::default());
        self.cells.clear();
        self.cells.resize(rows, None);
        self.probe_offset = 0;
    }

    fn range(&self, row: usize) -> std::ops::Range<usize> {
        row * self.cols..(row + 1) * self.cols
    }

    /// Whether a plain entry with exactly these raw cells is stored here.
    #[inline(always)]
    fn plain_matches(&self, row: usize, raw: &[ffi::Cell]) -> bool {
        matches!(self.cells.get(row), Some(Some(entry)) if !entry.styled)
            && self.raw[self.range(row)] == *raw
    }

    /// Whether a styled entry with exactly these raw cells and styles is
    /// stored here.
    #[inline(always)]
    fn styled_matches(&self, row: usize, raw: &[ffi::Cell], styles: &[StyleSnapshot]) -> bool {
        matches!(self.cells.get(row), Some(Some(entry)) if entry.styled)
            && self.raw[self.range(row)] == *raw
            && self.styles[self.range(row)] == *styles
    }

    #[inline(always)]
    fn find_by(
        &mut self,
        row: usize,
        matches: impl Fn(&Self, usize) -> bool,
    ) -> Option<Arc<Vec<CellSnapshot>>> {
        let probe = row
            .checked_add_signed(self.probe_offset)
            .filter(|&index| matches(self, index));
        let index = match probe {
            Some(index) => index,
            None => {
                let index = (0..self.cells.len()).find(|&index| matches(self, index))?;
                self.probe_offset = index as isize - row as isize;
                index
            }
        };
        self.cells[index]
            .as_ref()
            .map(|entry| Arc::clone(&entry.cells))
    }

    pub(crate) fn find_plain(
        &mut self,
        row: usize,
        raw: &[ffi::Cell],
    ) -> Option<Arc<Vec<CellSnapshot>>> {
        self.find_by(row, |pool, index| pool.plain_matches(index, raw))
    }

    pub(crate) fn find_styled(
        &mut self,
        row: usize,
        raw: &[ffi::Cell],
        styles: &[StyleSnapshot],
    ) -> Option<Arc<Vec<CellSnapshot>>> {
        self.find_by(row, |pool, index| pool.styled_matches(index, raw, styles))
    }

    /// A plain entry stored at a position, whatever its content.
    pub(crate) fn plain_entry(&self, row: usize) -> Option<(&[ffi::Cell], &[CellSnapshot])> {
        let entry = self.cells.get(row)?.as_ref()?;
        (!entry.styled).then(|| (&self.raw[self.range(row)], entry.cells.as_slice()))
    }

    /// A styled entry stored at a position, whatever its content.
    pub(crate) fn styled_entry(&self, row: usize) -> Option<StyledEntry<'_>> {
        let entry = self.cells.get(row)?.as_ref()?;
        let range = self.range(row);
        entry.styled.then(|| StyledEntry {
            raw: &self.raw[range.clone()],
            styles: &self.styles[range],
            cells: entry.cells.as_slice(),
        })
    }

    pub(crate) fn set(
        &mut self,
        row: usize,
        raw: &[ffi::Cell],
        styles: Option<&[StyleSnapshot]>,
        cells: Arc<Vec<CellSnapshot>>,
    ) {
        if raw.len() != self.cols
            || styles.is_some_and(|styles| styles.len() != self.cols)
            || row >= self.cells.len()
        {
            self.clear(row);
            return;
        }
        let range = self.range(row);
        self.raw[range.clone()].copy_from_slice(raw);
        if let Some(styles) = styles {
            self.styles[range].clone_from_slice(styles);
        }
        self.cells[row] = Some(PoolCells {
            cells,
            styled: styles.is_some(),
        });
    }

    /// Forgets a row read by the general reader, so the pool never keeps a
    /// replaced row's cells alive.
    pub(crate) fn clear(&mut self, row: usize) {
        if let Some(entry) = self.cells.get_mut(row) {
            *entry = None;
        }
    }
}

/// An entry's decoded cells and whether its key includes styles.
#[derive(Clone)]
struct PoolCells {
    cells: Arc<Vec<CellSnapshot>>,
    styled: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct StyledEntry<'a> {
    raw: &'a [ffi::Cell],
    styles: &'a [StyleSnapshot],
    cells: &'a [CellSnapshot],
}

/// Decodes a row whose flags rule out styling, grapheme clusters, and
/// hyperlinks. `donor` is another plain row's raw cells and their decoded
/// cells; a column whose raw value matches the donor's reuses its decoded
/// cell. Returns `None` for any value the general reader must handle.
pub(crate) fn decode_plain_cells(
    raw: &[ffi::Cell],
    donor: Option<(&[ffi::Cell], &[CellSnapshot])>,
) -> Result<Option<Vec<CellSnapshot>>, Error> {
    let default_style = normalize_style(ffi::Style::init())?;
    let mut cells: Vec<CellSnapshot> = Vec::with_capacity(raw.len());
    let mut previous: Option<ffi::Cell> = None;
    for (col, &cell) in raw.iter().enumerate() {
        if previous == Some(cell)
            && let Some(last) = cells.last()
        {
            let repeated = last.clone();
            cells.push(repeated);
            continue;
        }
        if let Some((donor_raw, donor_cells)) = donor
            && donor_raw.get(col) == Some(&cell)
            && let Some(donated) = donor_cells.get(col)
        {
            previous = Some(cell);
            cells.push(donated.clone());
            continue;
        }
        let Some(decoded) = decode_plain_cell(cell, &default_style)? else {
            return Ok(None);
        };
        previous = Some(cell);
        cells.push(decoded);
    }
    Ok(Some(cells))
}

/// Decodes a styled row whose flags rule out grapheme clusters and hyperlinks
/// from its raw cells and their normalized styles. A column whose raw value
/// and style match the previous column or the donor's reuses that cell.
pub(crate) fn decode_styled_cells(
    raw: &[ffi::Cell],
    styles: &[StyleSnapshot],
    donor: Option<StyledEntry<'_>>,
) -> Result<Option<Vec<CellSnapshot>>, Error> {
    let mut cells: Vec<CellSnapshot> = Vec::with_capacity(raw.len());
    for (col, (&cell, style)) in raw.iter().zip(styles).enumerate() {
        if col > 0
            && raw[col - 1] == cell
            && styles[col - 1] == *style
            && let Some(last) = cells.last()
        {
            let repeated = last.clone();
            cells.push(repeated);
            continue;
        }
        if let Some(donor) = donor
            && donor.raw.get(col) == Some(&cell)
            && donor.styles.get(col) == Some(style)
            && let Some(donated) = donor.cells.get(col)
        {
            cells.push(donated.clone());
            continue;
        }
        let Some(decoded) = decode_plain_cell(cell, style)? else {
            return Ok(None);
        };
        cells.push(decoded);
    }
    Ok(Some(cells))
}

/// Decodes one cell from its raw value and its normalized style, for a row
/// without grapheme clusters or hyperlinks.
fn decode_plain_cell(
    cell: ffi::Cell,
    cell_style: &StyleSnapshot,
) -> Result<Option<CellSnapshot>, Error> {
    let (width, continuation) = match cell_query::<ffi::CellWide>(cell, ffi::CELL_DATA_WIDE)? {
        ffi::CELL_WIDE_NARROW => (1, false),
        ffi::CELL_WIDE_WIDE => (2, false),
        ffi::CELL_WIDE_SPACER_TAIL | ffi::CELL_WIDE_SPACER_HEAD => (0, true),
        _ => return Err(Error::InvalidValue),
    };
    let mut style = cell_style.clone();
    let grapheme = match cell_query::<ffi::CellContentTag>(cell, ffi::CELL_DATA_CONTENT_TAG)? {
        ffi::CELL_CONTENT_CODEPOINT => {
            let codepoint = cell_query::<u32>(cell, ffi::CELL_DATA_CODEPOINT)?;
            if codepoint == 0 {
                Cow::Borrowed("")
            } else {
                let Some(character) = char::from_u32(codepoint) else {
                    return Ok(None);
                };
                let mut buffer = [0; 4];
                compact_utf8_grapheme(character.encode_utf8(&mut buffer).as_bytes())?
            }
        }
        ffi::CELL_CONTENT_BG_COLOR_PALETTE => {
            style.background =
                ColorSnapshot::Indexed(cell_query(cell, ffi::CELL_DATA_COLOR_PALETTE)?);
            Cow::Borrowed("")
        }
        ffi::CELL_CONTENT_BG_COLOR_RGB => {
            let rgb = cell_query::<ffi::ColorRgb>(cell, ffi::CELL_DATA_COLOR_RGB)?;
            style.background = ColorSnapshot::Rgb(rgb.r, rgb.g, rgb.b);
            Cow::Borrowed("")
        }
        // A grapheme cell contradicts the row flag; defer to the general reader.
        ffi::CELL_CONTENT_CODEPOINT_GRAPHEME => return Ok(None),
        _ => return Err(Error::InvalidValue),
    };
    Ok(Some(CellSnapshot {
        grapheme,
        width,
        continuation,
        style,
        hyperlink: None,
    }))
}

pub(crate) fn compact_utf8_grapheme(bytes: &[u8]) -> Result<Cow<'static, str>, Error> {
    if bytes.is_empty() {
        return Ok(Cow::Borrowed(""));
    }
    if let [byte] = bytes
        && let Some(grapheme) = borrowed_printable_ascii(*byte)
    {
        return Ok(Cow::Borrowed(grapheme));
    }
    std::str::from_utf8(bytes)
        .map(|grapheme| Cow::Owned(grapheme.to_owned()))
        .map_err(|_| Error::InvalidUtf8)
}

pub(crate) fn grapheme_from_codepoints(codepoints: &[u32]) -> Result<Cow<'static, str>, Error> {
    if codepoints.is_empty() {
        return Ok(Cow::Borrowed(""));
    }
    if let [codepoint] = codepoints
        && let Ok(byte) = u8::try_from(*codepoint)
        && let Some(grapheme) = borrowed_printable_ascii(byte)
    {
        return Ok(Cow::Borrowed(grapheme));
    }
    let mut grapheme = String::with_capacity(codepoints.len().saturating_mul(4));
    for &codepoint in codepoints {
        grapheme.push(char::from_u32(codepoint).ok_or(Error::InvalidValue)?);
    }
    Ok(Cow::Owned(grapheme))
}

fn borrowed_printable_ascii(byte: u8) -> Option<&'static str> {
    static PRINTABLE_ASCII: &[u8] =
        b" !\"#$%&'()*+,-./0123456789:;<=>?@ABCDEFGHIJKLMNOPQRSTUVWXYZ[\\]^_`abcdefghijklmnopqrstuvwxyz{|}~";
    let index = usize::from(byte.checked_sub(b' ')?);
    let bytes = PRINTABLE_ASCII.get(index..=index)?;
    // Every byte in this static table is printable ASCII and therefore UTF-8.
    std::str::from_utf8(bytes).ok()
}
