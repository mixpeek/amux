use crate::term::BufWrite as _;

/// A line of history: what it takes to draw it, not a cell per column. A cell is
/// 32 bytes, so a 200-column line was 6.4 KB however short its text.
#[derive(Clone, Debug)]
pub struct Kept {
    /// The line with its colours, as `rows_formatted` gives it.
    pub bytes: Box<[u8]>,
    /// Columns up to its last character.
    pub width: u16,
    /// It goes on in the next line.
    pub wrapped: bool,
}

impl Kept {
    fn new(row: &crate::row::Row, cols: u16) -> Self {
        let (bytes, used) = row.line();
        let width = if row.wrapped() { cols } else { used };
        Self { bytes: bytes.into_boxed_slice(), width, wrapped: row.wrapped() }
    }
}

#[derive(Clone, Debug)]
pub struct Grid {
    size: Size,
    pos: Pos,
    saved_pos: Pos,
    rows: Vec<crate::row::Row>,
    scroll_top: u16,
    scroll_bottom: u16,
    origin_mode: bool,
    saved_origin_mode: bool,
    scrollback: std::collections::VecDeque<Kept>,
    scrollback_len: usize,
    scrollback_offset: usize,
    /// What a cleared or new cell looks like: nothing, on the current background.
    pub fill: crate::attrs::Attrs,
}

crate::state!(Grid { size, pos, saved_pos, rows, scroll_top, scroll_bottom, origin_mode, saved_origin_mode, scrollback, scrollback_len, scrollback_offset, fill });

impl Grid {
    /// Rows and cells number what the size says. The alternate screen has no rows
    /// until a program first uses it.
    pub(crate) fn fits(&self, blank: bool) -> bool {
        let rows = usize::from(self.size.rows);
        (self.rows.len() == rows || blank && self.rows.is_empty())
            && self.rows.iter().all(|r| r.cols() == self.size.cols)
            && self.scroll_top <= self.scroll_bottom && usize::from(self.scroll_bottom) < rows.max(1)
            && self.scrollback_offset <= self.scrollback.len()
    }

    pub fn new(size: Size, scrollback_len: usize) -> Self {
        Self {
            size,
            pos: Pos::default(),
            saved_pos: Pos::default(),
            rows: vec![],
            scroll_top: 0,
            scroll_bottom: size.rows - 1,
            origin_mode: false,
            saved_origin_mode: false,
            scrollback: std::collections::VecDeque::new(),
            scrollback_len,
            scrollback_offset: 0,
            fill: crate::attrs::Attrs::default(),
        }
    }

    pub fn allocate_rows(&mut self) {
        if self.rows.is_empty() {
            self.rows.extend(
                std::iter::repeat_with(|| {
                    crate::row::Row::new(self.size.cols)
                })
                .take(usize::from(self.size.rows)),
            );
        }
    }

    fn new_row(&self) -> crate::row::Row {
        let mut r = crate::row::Row::new(self.size.cols);
        if self.fill != crate::attrs::Attrs::default() {
            r.clear(self.fill);
        }
        r
    }

    fn blank_cell(&self) -> crate::Cell {
        let mut c = crate::Cell::new();
        c.clear(self.fill);
        c
    }

    fn keep(&mut self, row: &crate::row::Row) {
        if self.scrollback_len > 0 {
            if self.scrollback.len() >= self.scrollback_len {
                self.scrollback.pop_front();
            }
            self.scrollback.push_back(Kept::new(row, self.size.cols));
        }
    }

    /// Clear the screen, first moving what is on it into the history.
    pub fn clear_into_history(&mut self) {
        if self.scrollback_len > 0 {
            let used = self.rows.iter().rposition(|r| !r.is_blank()).map_or(0, |i| i + 1);
            for i in 0..used {
                let row = self.rows[i].clone();
                self.keep(&row);
            }
        }
        let fill = self.fill;
        for row in self.drawing_rows_mut() {
            row.clear(fill);
        }
    }

    pub fn clear_history(&mut self) {
        self.scrollback.clear();
    }

    /// Cursor, saved cursor and scroll region belong to the terminal, not to one
    /// of its two screens.
    pub fn take_place_of(&mut self, o: &Self) {
        self.set_pos_raw(o.pos);
        self.saved_pos = o.saved_pos;
        self.scroll_bottom = o.scroll_bottom.min(self.size.rows - 1);
        self.scroll_top = o.scroll_top.min(self.scroll_bottom);
        self.origin_mode = o.origin_mode;
        self.saved_origin_mode = o.saved_origin_mode;
        self.fill = o.fill;
    }

    fn unwrap_before(&mut self, row: u16) {
        if row > 0 {
            self.rows[usize::from(row) - 1].wrap(false);
        }
    }

    pub fn clear(&mut self) {
        self.pos = Pos::default();
        self.saved_pos = Pos::default();
        for row in self.drawing_rows_mut() {
            row.clear(crate::attrs::Attrs::default());
        }
        self.scroll_top = 0;
        self.scroll_bottom = self.size.rows - 1;
        self.origin_mode = false;
        self.saved_origin_mode = false;
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn set_size(&mut self, size: Size) {
        if size.cols != self.size.cols {
            for row in &mut self.rows {
                row.wrap(false);
            }
        }

        if self.scroll_bottom == self.size.rows - 1 {
            self.scroll_bottom = size.rows - 1;
        }

        self.size = size;
        for row in &mut self.rows {
            row.resize(size.cols, crate::Cell::new());
        }
        self.rows.resize(usize::from(size.rows), self.new_row());

        if self.scroll_bottom >= size.rows {
            self.scroll_bottom = size.rows - 1;
        }
        if self.scroll_bottom < self.scroll_top {
            self.scroll_top = 0;
        }

        self.row_clamp_top(false);
        self.row_clamp_bottom(false);
        self.col_clamp();

        if self.saved_pos.row > self.size.rows - 1 {
            self.saved_pos.row = self.size.rows - 1;
        }
        if self.saved_pos.col > self.size.cols - 1 {
            self.saved_pos.col = self.size.cols - 1;
        }
    }

    pub fn pos(&self) -> Pos {
        self.pos
    }

    pub fn set_pos(&mut self, mut pos: Pos) {
        if self.origin_mode {
            pos.row = pos.row.saturating_add(self.scroll_top);
        }
        self.pos = pos;
        self.row_clamp_top(self.origin_mode);
        self.row_clamp_bottom(self.origin_mode);
        self.col_clamp();
    }

    pub fn save_cursor(&mut self) {
        self.saved_pos = self.pos;
        self.saved_origin_mode = self.origin_mode;
    }

    pub fn restore_cursor(&mut self) {
        self.set_pos_raw(self.saved_pos);
        self.col_clamp();
        self.origin_mode = self.saved_origin_mode;
    }

    pub fn visible_rows(&self) -> impl Iterator<Item = &crate::row::Row> {
        self.rows.iter()
    }

    pub fn history(&self) -> &std::collections::VecDeque<Kept> {
        &self.scrollback
    }

    pub fn drawing_rows(&self) -> impl Iterator<Item = &crate::row::Row> {
        self.rows.iter()
    }

    pub fn drawing_rows_mut(
        &mut self,
    ) -> impl Iterator<Item = &mut crate::row::Row> {
        self.rows.iter_mut()
    }

    pub fn visible_row(&self, row: u16) -> Option<&crate::row::Row> {
        self.visible_rows().nth(usize::from(row))
    }

    pub fn drawing_row(&self, row: u16) -> Option<&crate::row::Row> {
        self.drawing_rows().nth(usize::from(row))
    }

    pub fn drawing_row_mut(
        &mut self,
        row: u16,
    ) -> Option<&mut crate::row::Row> {
        self.drawing_rows_mut().nth(usize::from(row))
    }

    pub fn current_row_mut(&mut self) -> &mut crate::row::Row {
        self.drawing_row_mut(self.pos.row)
            // we assume self.pos.row is always valid
            .unwrap()
    }

    pub fn visible_cell(&self, pos: Pos) -> Option<&crate::Cell> {
        self.visible_row(pos.row).and_then(|r| r.get(pos.col))
    }

    pub fn drawing_cell(&self, pos: Pos) -> Option<&crate::Cell> {
        self.drawing_row(pos.row).and_then(|r| r.get(pos.col))
    }

    pub fn drawing_cell_mut(&mut self, pos: Pos) -> Option<&mut crate::Cell> {
        self.drawing_row_mut(pos.row)
            .and_then(|r| r.get_mut(pos.col))
    }

    pub fn scrollback_len(&self) -> usize {
        self.scrollback_len
    }

    pub fn scrollback(&self) -> usize {
        self.scrollback_offset
    }

    pub fn set_scrollback(&mut self, _rows: usize) {
        self.scrollback_offset = 0;
    }

    pub fn write_contents(&self, contents: &mut String) {
        let mut wrapping = false;
        for row in self.visible_rows() {
            row.write_contents(contents, 0, self.size.cols, wrapping);
            if !row.wrapped() {
                contents.push('\n');
            }
            wrapping = row.wrapped();
        }

        while contents.ends_with('\n') {
            contents.truncate(contents.len() - 1);
        }
    }

    pub fn write_contents_formatted(
        &self,
        contents: &mut Vec<u8>,
    ) -> crate::attrs::Attrs {
        crate::term::ClearAttrs.write_buf(contents);
        crate::term::ClearScreen.write_buf(contents);

        let mut prev_attrs = crate::attrs::Attrs::default();
        let mut prev_pos = Pos::default();
        let mut wrapping = false;
        for (i, row) in self.visible_rows().enumerate() {
            // we limit the number of cols to a u16 (see Size), so
            // visible_rows() can never return more rows than will fit
            let i = i.try_into().unwrap();
            let (new_pos, new_attrs) = row.write_contents_formatted(
                contents,
                0,
                self.size.cols,
                i,
                wrapping,
                Some(prev_pos),
                Some(prev_attrs),
            );
            prev_pos = new_pos;
            prev_attrs = new_attrs;
            wrapping = row.wrapped();
        }

        self.write_cursor_position_formatted(
            contents,
            Some(prev_pos),
            Some(prev_attrs),
        );

        prev_attrs
    }

    pub fn write_contents_diff(
        &self,
        contents: &mut Vec<u8>,
        prev: &Self,
        mut prev_attrs: crate::attrs::Attrs,
    ) -> crate::attrs::Attrs {
        let mut prev_pos = prev.pos;
        let mut wrapping = false;
        let mut prev_wrapping = false;
        for (i, (row, prev_row)) in
            self.visible_rows().zip(prev.visible_rows()).enumerate()
        {
            // we limit the number of cols to a u16 (see Size), so
            // visible_rows() can never return more rows than will fit
            let i = i.try_into().unwrap();
            let (new_pos, new_attrs) = row.write_contents_diff(
                contents,
                prev_row,
                0,
                self.size.cols,
                i,
                wrapping,
                prev_wrapping,
                prev_pos,
                prev_attrs,
            );
            prev_pos = new_pos;
            prev_attrs = new_attrs;
            wrapping = row.wrapped();
            prev_wrapping = prev_row.wrapped();
        }

        self.write_cursor_position_formatted(
            contents,
            Some(prev_pos),
            Some(prev_attrs),
        );

        prev_attrs
    }

    pub fn write_cursor_position_formatted(
        &self,
        contents: &mut Vec<u8>,
        prev_pos: Option<Pos>,
        prev_attrs: Option<crate::attrs::Attrs>,
    ) {
        let prev_attrs = prev_attrs.unwrap_or_default();
        // writing a character to the last column of a row doesn't wrap the
        // cursor immediately - it waits until the next character is actually
        // drawn. it is only possible for the cursor to have this kind of
        // position after drawing a character though, so if we end in this
        // position, we need to redraw the character at the end of the row.
        if prev_pos != Some(self.pos) && self.pos.col >= self.size.cols {
            let mut pos = Pos {
                row: self.pos.row,
                col: self.size.cols - 1,
            };
            if self
                .drawing_cell(pos)
                // we assume self.pos.row is always valid, and self.size.cols
                // - 1 is always a valid column
                .unwrap()
                .is_wide_continuation()
            {
                pos.col = self.size.cols - 2;
            }
            let cell =
                // we assume self.pos.row is always valid, and self.size.cols
                // - 2 must be a valid column because self.size.cols - 1 is
                // always valid and we just checked that the cell at
                // self.size.cols - 1 is a wide continuation character, which
                // means that the first half of the wide character must be
                // before it
                self.drawing_cell(pos).unwrap();
            if cell.has_contents() {
                if let Some(prev_pos) = prev_pos {
                    crate::term::MoveFromTo::new(prev_pos, pos)
                        .write_buf(contents);
                } else {
                    crate::term::MoveTo::new(pos).write_buf(contents);
                }
                cell.attrs().write_escape_code_diff(contents, &prev_attrs);
                contents.extend(cell.contents().as_bytes());
                prev_attrs.write_escape_code_diff(contents, cell.attrs());
            } else {
                // if the cell doesn't have contents, we can't have gotten
                // here by drawing a character in the last column. this means
                // that as far as i'm aware, we have to have reached here from
                // a newline when we were already after the end of an earlier
                // row. in the case where we are already after the end of an
                // earlier row, we can just write a few newlines, otherwise we
                // also need to do the same as above to get ourselves to after
                // the end of a row.
                let mut found = false;
                for i in (0..self.pos.row).rev() {
                    pos.row = i;
                    pos.col = self.size.cols - 1;
                    if self
                        .drawing_cell(pos)
                        // i is always less than self.pos.row, which we assume
                        // to be always valid, so it must also be valid.
                        // self.size.cols - 1 is always a valid col.
                        .unwrap()
                        .is_wide_continuation()
                    {
                        pos.col = self.size.cols - 2;
                    }
                    let cell = self
                        .drawing_cell(pos)
                        // i is always less than self.pos.row, which we assume
                        // to be always valid, so it must also be valid.
                        // self.size.cols - 2 is valid because self.size.cols
                        // - 1 is always valid, and col gets set to
                        // self.size.cols - 2 when the cell at self.size.cols
                        // - 1 is a wide continuation character, meaning that
                        // the first half of the wide character must be before
                        // it
                        .unwrap();
                    if cell.has_contents() {
                        if let Some(prev_pos) = prev_pos {
                            if prev_pos.row != i
                                || prev_pos.col < self.size.cols
                            {
                                crate::term::MoveFromTo::new(prev_pos, pos)
                                    .write_buf(contents);
                                cell.attrs().write_escape_code_diff(
                                    contents,
                                    &prev_attrs,
                                );
                                contents.extend(cell.contents().as_bytes());
                                prev_attrs.write_escape_code_diff(
                                    contents,
                                    cell.attrs(),
                                );
                            }
                        } else {
                            crate::term::MoveTo::new(pos).write_buf(contents);
                            cell.attrs().write_escape_code_diff(
                                contents,
                                &prev_attrs,
                            );
                            contents.extend(cell.contents().as_bytes());
                            prev_attrs.write_escape_code_diff(
                                contents,
                                cell.attrs(),
                            );
                        }
                        contents.extend(
                            "\n".repeat(usize::from(self.pos.row - i))
                                .as_bytes(),
                        );
                        found = true;
                        break;
                    }
                }

                // this can happen if you get the cursor off the end of a row,
                // and then do something to clear the end of the current row
                // without moving the cursor (IL, DL, ED, EL, etc). we know
                // there can't be something in the last column because we
                // would have caught that above, so it should be safe to
                // overwrite it.
                if !found {
                    pos = Pos {
                        row: self.pos.row,
                        col: self.size.cols - 1,
                    };
                    if let Some(prev_pos) = prev_pos {
                        crate::term::MoveFromTo::new(prev_pos, pos)
                            .write_buf(contents);
                    } else {
                        crate::term::MoveTo::new(pos).write_buf(contents);
                    }
                    contents.push(b' ');
                    // we know that the cell has no contents, but it still may
                    // have drawing attributes (background color, etc)
                    let end_cell = self
                        .drawing_cell(pos)
                        // we assume self.pos.row is always valid, and
                        // self.size.cols - 1 is always a valid column
                        .unwrap();
                    end_cell
                        .attrs()
                        .write_escape_code_diff(contents, &prev_attrs);
                    crate::term::SaveCursor.write_buf(contents);
                    crate::term::Backspace.write_buf(contents);
                    crate::term::EraseChar::new(1).write_buf(contents);
                    crate::term::RestoreCursor.write_buf(contents);
                    prev_attrs
                        .write_escape_code_diff(contents, end_cell.attrs());
                }
            }
        } else if let Some(prev_pos) = prev_pos {
            crate::term::MoveFromTo::new(prev_pos, self.pos)
                .write_buf(contents);
        } else {
            crate::term::MoveTo::new(self.pos).write_buf(contents);
        }
    }

    pub fn erase_all(&mut self, attrs: crate::attrs::Attrs) {
        for row in self.drawing_rows_mut() {
            row.clear(attrs);
        }
    }

    pub fn erase_all_forward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        for row in self.drawing_rows_mut().skip(usize::from(pos.row) + 1) {
            row.clear(attrs);
        }
        if pos.col < self.size.cols {
            self.erase_row_forward(attrs);
        }
        if pos.row + 1 < self.size.rows {
            self.rows[usize::from(pos.row)].wrap(false);
        }
    }

    pub fn erase_all_backward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        for row in self.drawing_rows_mut().take(usize::from(pos.row)) {
            row.clear(attrs);
        }

        self.erase_row_backward(attrs);
    }

    pub fn erase_row(&mut self, attrs: crate::attrs::Attrs) {
        self.current_row_mut().clear(attrs);
        self.unwrap_before(self.pos.row);
    }

    pub fn erase_row_forward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        if pos.col == 0 {
            return self.erase_row(attrs);
        }
        self.current_row_mut().blank(pos.col, u16::MAX, attrs);
    }

    pub fn erase_row_backward(&mut self, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        if pos.col >= self.size.cols - 1 {
            return self.erase_row(attrs);
        }
        self.current_row_mut().blank(0, pos.col + 1, attrs);
    }

    pub fn insert_cells(&mut self, count: u16) {
        let (cols, pos, blank) = (self.size.cols, self.pos, self.blank_cell());
        if pos.col < cols {
            self.current_row_mut().shift_right(pos.col, count.min(cols - pos.col), &blank);
        }
    }

    pub fn delete_cells(&mut self, count: u16) {
        let (cols, pos, blank) = (self.size.cols, self.pos, self.blank_cell());
        if pos.col < cols {
            self.current_row_mut().shift_left(pos.col, count.min(cols - pos.col), &blank);
        }
    }

    pub fn erase_cells(&mut self, count: u16, attrs: crate::attrs::Attrs) {
        let pos = self.pos;
        if pos.col == 0 && count >= self.size.cols {
            return self.erase_row(attrs);
        }
        if pos.col < self.size.cols {
            self.current_row_mut().blank(pos.col, pos.col.saturating_add(count), attrs);
        }
    }

    pub fn insert_lines(&mut self, count: u16) {
        let last = if self.in_scroll_region() { self.scroll_bottom } else { self.size.rows - 1 };
        for _ in 0..count.min(last + 1 - self.pos.row) {
            self.rows.remove(usize::from(last));
            self.rows.insert(usize::from(self.pos.row), self.new_row());
        }
        self.unwrap_before(self.pos.row);
    }

    pub fn delete_lines(&mut self, count: u16) {
        let last = if self.in_scroll_region() { self.scroll_bottom } else { self.size.rows - 1 };
        for _ in 0..count.min(last + 1 - self.pos.row) {
            self.rows.remove(usize::from(self.pos.row));
            self.rows.insert(usize::from(last), self.new_row());
        }
        self.unwrap_before(self.pos.row);
    }

    /// Lines that leave a scroll region are kept too: a program that scrolls above
    /// a fixed footer would lose what it scrolls away.
    pub fn scroll_up(&mut self, count: u16) {
        for _ in 0..count.min(self.scroll_bottom - self.scroll_top + 1) {
            let removed = self.rows.remove(usize::from(self.scroll_top));
            self.rows.insert(usize::from(self.scroll_bottom), self.new_row());
            self.keep(&removed);
        }
    }

    pub fn scroll_down(&mut self, count: u16) {
        for _ in 0..count.min(self.scroll_bottom - self.scroll_top + 1) {
            self.rows.remove(usize::from(self.scroll_bottom));
            self.rows.insert(usize::from(self.scroll_top), self.new_row());
        }
        if count > 0 {
            self.unwrap_before(self.scroll_top);
        }
    }

    pub fn set_scroll_region(&mut self, top: u16, bottom: u16) {
        let bottom = bottom.min(self.size().rows - 1);
        if top < bottom {
            self.scroll_top = top;
            self.scroll_bottom = bottom;
            self.pos = Pos { row: 0, col: 0 };
        }
    }

    fn in_scroll_region(&self) -> bool {
        self.pos.row >= self.scroll_top && self.pos.row <= self.scroll_bottom
    }


    pub fn set_origin_mode(&mut self, mode: bool) {
        self.origin_mode = mode;
        self.set_pos(Pos { row: 0, col: 0 });
    }

    pub fn row_inc_clamp(&mut self, count: u16) {
        let last = if self.pos.row <= self.scroll_bottom { self.scroll_bottom } else { self.size.rows - 1 };
        self.pos.row = self.pos.row.saturating_add(count).min(last);
        self.col_clamp();
    }

    /// A line feed. `scroll_up` only at the bottom of the region.
    pub fn row_inc_scroll(&mut self) {
        if self.pos.row == self.scroll_bottom {
            self.scroll_up(1);
        } else if self.pos.row < self.size.rows - 1 {
            self.pos.row += 1;
        }
    }

    pub fn row_dec_clamp(&mut self, count: u16) {
        let first = if self.pos.row >= self.scroll_top { self.scroll_top } else { 0 };
        self.pos.row = self.pos.row.saturating_sub(count).max(first);
        self.col_clamp();
    }

    pub fn row_dec_scroll(&mut self) {
        if self.pos.row == self.scroll_top {
            self.scroll_down(1);
        } else {
            self.pos.row = self.pos.row.saturating_sub(1);
        }
    }

    pub fn row_set(&mut self, i: u16) {
        self.pos.row = i;
        self.row_clamp();
    }

    pub fn col_inc(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_add(count);
    }

    pub fn col_inc_clamp(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_add(count);
        self.col_clamp();
    }

    pub fn col_dec(&mut self, count: u16) {
        self.pos.col = self.pos.col.saturating_sub(count);
    }

    pub fn col_tab(&mut self) {
        self.pos.col -= self.pos.col % 8;
        self.pos.col += 8;
        self.col_clamp();
    }

    /// The cursor as it is, past the last column included.
    pub fn set_pos_raw(&mut self, pos: Pos) {
        // It may be from before the terminal changed size.
        self.pos = Pos { row: pos.row.min(self.size.rows - 1), col: pos.col.min(self.size.cols) };
    }

    pub fn col_set(&mut self, i: u16) {
        self.pos.col = i;
        self.col_clamp();
    }

    pub fn col_wrap(&mut self) {
        self.current_row_mut().wrap(true);
        let fill = std::mem::take(&mut self.fill);
        self.row_inc_scroll();
        self.fill = fill;
        self.pos.col = 0;
    }

    fn row_clamp_top(&mut self, limit_to_scroll_region: bool) -> u16 {
        if limit_to_scroll_region && self.pos.row < self.scroll_top {
            let rows = self.scroll_top - self.pos.row;
            self.pos.row = self.scroll_top;
            rows
        } else {
            0
        }
    }

    fn row_clamp_bottom(&mut self, limit_to_scroll_region: bool) -> u16 {
        let bottom = if limit_to_scroll_region {
            self.scroll_bottom
        } else {
            self.size.rows - 1
        };
        if self.pos.row > bottom {
            let rows = self.pos.row - bottom;
            self.pos.row = bottom;
            rows
        } else {
            0
        }
    }

    fn row_clamp(&mut self) {
        if self.pos.row > self.size.rows - 1 {
            self.pos.row = self.size.rows - 1;
        }
    }

    fn col_clamp(&mut self) {
        if self.pos.col > self.size.cols - 1 {
            self.pos.col = self.size.cols - 1;
        }
    }
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Size {
    pub rows: u16,
    pub cols: u16,
}

#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct Pos {
    pub row: u16,
    pub col: u16,
}
