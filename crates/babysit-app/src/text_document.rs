//! A selectable text as painted, read as one document (for UIKit's text
//! selection, see `ios_text_selection`): its characters, and where they are.

use std::ops::Range;

use gpui_kit::base::TextSelection;
use gpui_kit::{
    App, Bounds, EntityId, Pixels, Point, SharedString, TextLayout, Window, point, px, size,
};

/// A laid-out run of a text, as painted. The text and the layout are shared:
/// a clone copies no text.
#[derive(Clone)]
pub struct Run {
    pub text: SharedString,
    pub layout: TextLayout,
    /// The paragraph it is one piece of (text beside inline code).
    pub paragraph: Option<Bounds<Pixels>>,
}

/// A selectable text of the last frame.
pub struct Painted {
    pub id: EntityId,
    pub bounds: Bounds<Pixels>,
    /// The part of the window it shows in (its scroll container's).
    pub clip: Bounds<Pixels>,
    pub runs: Vec<Run>,
}

/// The selectable texts painted so far in this frame.
pub fn painted(window: &Window, cx: &App) -> Vec<Painted> {
    TextSelection::painted_texts(window, cx)
        .into_iter()
        .map(|t| Painted {
            id: t.id,
            bounds: t.bounds,
            clip: t.clip,
            runs: t
                .runs
                .iter()
                .map(|r| Run {
                    text: r.text().clone(),
                    layout: r.layout().clone(),
                    paragraph: r.paragraph_bounds(),
                })
                .collect(),
        })
        .collect()
}

impl Run {
    /// Where the character at the byte index `ix` starts. The layout places
    /// the first one of a wrapped row at the end of the row before it.
    fn place(&self, ix: usize) -> Option<Point<Pixels>> {
        let at = self.layout.position_for_index(ix)?;
        let next = self.text[ix..].chars().next().map(|c| ix + c.len_utf8());
        let next = next.and_then(|next| self.layout.position_for_index(next));
        Some(match next {
            Some(next) if next.y > at.y => point(self.layout.bounds().left(), next.y),
            _ => at,
        })
    }
}

struct Piece {
    /// Where its text starts in the document, in UTF-16 units.
    start: usize,
    len: usize,
    run: Run,
    /// Its row in [`Doc::rows`].
    row: usize,
}

/// A text as UIKit reads it: its runs joined, offsets in UTF-16 units and
/// points relative to the text's origin.
pub struct Doc {
    pub text: String,
    pub len: usize,
    origin: Point<Pixels>,
    pieces: Vec<Piece>,
    /// The top and bottom of each row of pieces: a table's cells side by
    /// side are one row, a paragraph is its own.
    rows: Vec<(Pixels, Pixels)>,
}

impl Doc {
    pub fn new(origin: Point<Pixels>, runs: Vec<Run>) -> Self {
        let mut text = String::new();
        let mut len = 0;
        let mut pieces: Vec<Piece> = Vec::new();
        let mut rows: Vec<(Pixels, Pixels)> = Vec::new();
        for run in runs {
            let b = run.layout.bounds();
            let same_row = rows
                .last()
                .is_some_and(|(top, bottom)| b.top() < *bottom && *top < b.bottom());
            match rows.last_mut() {
                Some(row) if same_row => *row = (row.0.min(b.top()), row.1.max(b.bottom())),
                _ => rows.push((b.top(), b.bottom())),
            }
            if let Some(last) = pieces.last() {
                let a = last.run.layout.bounds();
                let gap = if run.paragraph.is_some() && run.paragraph == last.run.paragraph {
                    ""
                } else if same_row && b.left() > a.right() {
                    // A table's cells.
                    "\t"
                } else {
                    "\n"
                };
                text.push_str(gap);
                len += gap.len();
            }
            let run_len = run.text.encode_utf16().count();
            text.push_str(&run.text);
            pieces.push(Piece {
                start: len,
                len: run_len,
                run,
                row: rows.len() - 1,
            });
            len += run_len;
        }
        Self {
            text,
            len,
            origin,
            pieces,
            rows,
        }
    }

    /// The line of the text (a paragraph, a line of code) around `offset`.
    pub fn paragraph(&self, offset: usize) -> Range<usize> {
        let at = byte_of(&self.text, offset);
        let start = self.text[..at].rfind('\n').map_or(0, |ix| ix + 1);
        let end = self.text[at..]
            .find('\n')
            .map_or(self.text.len(), |ix| at + ix);
        let units = |text: &str| text.encode_utf16().count();
        let from = units(&self.text[..start]);
        from..from + units(&self.text[start..end])
    }

    pub fn slice(&self, range: Range<usize>) -> String {
        self.text[byte_of(&self.text, range.start)..byte_of(&self.text, range.end)].to_owned()
    }

    /// A rect of the window, relative to the text.
    fn rect(&self, left: Pixels, top: Pixels, right: Pixels, height: Pixels) -> Bounds<Pixels> {
        Bounds::new(
            point(left, top) - self.origin,
            size((right - left).max(px(0.)), height),
        )
    }

    pub fn caret(&self, offset: usize) -> Option<Bounds<Pixels>> {
        let piece = self
            .pieces
            .iter()
            .rfind(|p| p.start <= offset)
            .or(self.pieces.first())?;
        let at = byte_of(
            &piece.run.text,
            offset.saturating_sub(piece.start).min(piece.len),
        );
        let p = piece.run.place(at)?;
        Some(self.rect(p.x, p.y, p.x + px(2.), piece.run.layout.line_height()))
    }

    /// One rect per visual row of `range`; a row that goes on to the next
    /// one reaches the text's right edge, as UIKit's own text views show.
    pub fn rects(&self, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        let mut rects = Vec::new();
        for piece in &self.pieces {
            let start = range.start.max(piece.start);
            let end = range.end.min(piece.start + piece.len);
            if start >= end {
                continue;
            }
            let text = &piece.run.text;
            let (start, end) = (
                byte_of(text, start - piece.start),
                byte_of(text, end - piece.start),
            );
            let layout = &piece.run.layout;
            let (Some(a), Some(b)) = (piece.run.place(start), layout.position_for_index(end))
            else {
                continue;
            };
            let (bounds, height) = (layout.bounds(), layout.line_height());
            if height <= px(0.) {
                continue;
            }
            let rows = (f32::from(b.y - a.y) / f32::from(height)).round() as usize;
            for row in 0..=rows {
                let left = if row == 0 { a.x } else { bounds.left() };
                let right = if row == rows { b.x } else { bounds.right() };
                if right > left {
                    rects.push(self.rect(left, a.y + height * row as f32, right, height));
                }
            }
        }
        rects
    }

    /// The place between characters nearest to `at` (in the view).
    pub fn offset_at(&self, at: Point<Pixels>) -> usize {
        self.locate(at, true)
    }

    /// Where the character under `at` starts.
    pub fn character_at(&self, at: Point<Pixels>) -> usize {
        self.locate(at, false)
    }

    fn locate(&self, at: Point<Pixels>, nearest: bool) -> usize {
        let at = self.origin + at;
        let out =
            |v: Pixels, low: Pixels, high: Pixels| f32::from((low - v).max(v - high).max(px(0.)));
        // The row first, then the column in it.
        let away = |p: &Piece| {
            let (b, (top, bottom)) = (p.run.layout.bounds(), self.rows[p.row]);
            (
                out(at.y, top, bottom),
                out(at.x, b.left(), b.right()),
                out(at.y, b.top(), b.bottom()),
            )
        };
        let Some(piece) = self.pieces.iter().min_by(|a, b| {
            away(a)
                .partial_cmp(&away(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        }) else {
            return 0;
        };
        let (text, layout) = (&piece.run.text, &piece.run.layout);
        let bounds = layout.bounds();
        let inside = point(at.x, at.y.max(bounds.top()).min(bounds.bottom() - px(0.5)));
        let ix = match layout.index_for_position(inside) {
            Ok(ix) | Err(ix) => floor_char(text, ix.min(text.len())),
        };
        // The far half of a character is the place after it.
        let next = text[ix..].chars().next().map_or(ix, |c| ix + c.len_utf8());
        let ix = match (piece.run.place(ix), layout.position_for_index(next)) {
            (Some(a), Some(b)) if nearest && a.y == b.y && at.x > a.x + (b.x - a.x) / 2. => next,
            _ => ix,
        };
        piece.start + text[..ix].encode_utf16().count()
    }
}

/// The byte index of the UTF-16 `offset` in `text`.
fn byte_of(text: &str, offset: usize) -> usize {
    let mut units = 0;
    for (ix, c) in text.char_indices() {
        if units >= offset {
            return ix;
        }
        units += c.len_utf16();
    }
    text.len()
}

fn floor_char(text: &str, mut ix: usize) -> usize {
    while !text.is_char_boundary(ix) {
        ix -= 1;
    }
    ix
}

#[cfg(test)]
thread_local! {
    /// What a test window painted last.
    pub static PAINTED: std::cell::RefCell<Vec<Painted>> = const { std::cell::RefCell::new(Vec::new()) };
}
