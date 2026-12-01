//! Interactive fuzzy picker behind `shoka cd` / `shoka rm`.
//!
//! Replaces `inquire::Select`, which wrote every redraw to the
//! unbuffered stderr as dozens of tiny `WriteFile` calls — on Windows
//! each one is a console round trip, so filtering felt laggy at every
//! keystroke. Here a frame is composed in memory by ratatui and leaves
//! through one buffered write.
//!
//! The UI goes to **stderr** on the alternate screen, never stdout:
//! `shoka cd` run by hand (`$(shoka cd)`) captures stdout for the
//! resolved path, so stdout has to stay byte-clean.
//!
//! Matching is nucleo, the same scorer the dashboard uses: smart case,
//! whitespace-separated terms ANDed, ranked by score with the shelf
//! order as the tie-break.

use std::io::{self, BufWriter, IsTerminal};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use nucleo::pattern::{CaseMatching, Normalization, Pattern};
use nucleo::{Config, Matcher, Utf32Str};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState,
};
use ratatui::{Frame, Terminal};
use unicode_width::UnicodeWidthChar;

use crate::theme;

/// Widest the card grows; wider terminals get margins instead of a
/// stretched list that is hard to scan.
const MAX_CARD_WIDTH: u16 = 110;
/// Rows the card spends on chrome: two borders, the input line and
/// the divider under it.
const CHROME_ROWS: u16 = 4;
/// Cells in front of the query text: ` ❯ `.
const INPUT_PREFIX_WIDTH: u16 = 3;

/// One selectable row: a primary `label` plus an optional dimmed
/// `detail` shown to its right (the on-disk path when it differs from
/// the layout default).
pub(crate) struct Item {
    pub label: String,
    pub detail: Option<String>,
}

/// An [`Item`] with the string nucleo scores and the char length of
/// the label, so a match index can be mapped back to label vs detail.
struct Entry {
    label: String,
    detail: Option<String>,
    haystack: String,
    label_len: usize,
}

impl From<Item> for Entry {
    fn from(item: Item) -> Self {
        let label_len = item.label.chars().count();
        let haystack = match &item.detail {
            Some(d) => format!("{} {d}", item.label),
            None => item.label.clone(),
        };
        Self {
            label: item.label,
            detail: item.detail,
            haystack,
            label_len,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Continue,
    /// Index into the original item list (not into the filtered one).
    Chosen(usize),
    Cancelled,
}

/// Pure picker state — everything except the terminal, so the key
/// handling and ranking are unit-testable.
struct State {
    entries: Vec<Entry>,
    matcher: Matcher,
    pattern: Pattern,
    query: Vec<char>,
    /// Caret position as a char index into `query`.
    caret: usize,
    /// Indices into `entries`, best match first.
    matches: Vec<usize>,
    /// Highlighted row, an index into `matches`.
    sel: usize,
    /// First visible row, an index into `matches`.
    offset: usize,
    /// List height of the last frame; paging and scrolling use it.
    rows: usize,
    /// Number of content characters skipped horizontally in every row.
    horizontal_offset: usize,
    row_width: usize,
}

impl State {
    fn new(items: Vec<Item>, rows: usize) -> Self {
        let entries: Vec<Entry> = items.into_iter().map(Entry::from).collect();
        let matches = (0..entries.len()).collect();
        Self {
            entries,
            matcher: Matcher::new(Config::DEFAULT.match_paths()),
            pattern: Pattern::parse("", CaseMatching::Smart, Normalization::Smart),
            query: Vec::new(),
            caret: 0,
            matches,
            sel: 0,
            offset: 0,
            rows: rows.max(1),
            horizontal_offset: 0,
            row_width: 0,
        }
    }

    fn query_string(&self) -> String {
        self.query.iter().collect()
    }

    /// Re-rank against the current query. Empty query = shelf order.
    fn refilter(&mut self) {
        let query = self.query_string();
        self.pattern = Pattern::parse(&query, CaseMatching::Smart, Normalization::Smart);
        if query.trim().is_empty() {
            self.matches = (0..self.entries.len()).collect();
        } else {
            let mut buf = Vec::new();
            let mut scored: Vec<(usize, u32)> = Vec::new();
            for (idx, entry) in self.entries.iter().enumerate() {
                buf.clear();
                let hay = Utf32Str::new(&entry.haystack, &mut buf);
                if let Some(score) = self.pattern.score(hay, &mut self.matcher) {
                    scored.push((idx, score));
                }
            }
            // Equal scores: the shorter label is the closer match (`shoka`
            // before `shoka-old`); the stable sort then keeps shelf order.
            let entries = &self.entries;
            scored.sort_by_key(|&(idx, score)| (std::cmp::Reverse(score), entries[idx].label_len));
            self.matches = scored.into_iter().map(|(idx, _)| idx).collect();
        }
        self.sel = 0;
        self.offset = 0;
        self.horizontal_offset = 0;
    }

    fn move_sel(&mut self, delta: isize, wrap: bool) {
        let len = self.matches.len();
        if len == 0 {
            return;
        }
        let target = self.sel as isize + delta;
        self.sel = if wrap {
            target.rem_euclid(len as isize) as usize
        } else {
            target.clamp(0, len as isize - 1) as usize
        };
        self.ensure_visible();
    }

    fn ensure_visible(&mut self) {
        if self.sel < self.offset {
            self.offset = self.sel;
        } else if self.sel >= self.offset + self.rows {
            self.offset = self.sel + 1 - self.rows;
        }
    }

    fn set_rows(&mut self, rows: usize) {
        self.rows = rows.max(1);
        self.ensure_visible();
    }

    fn insert(&mut self, c: char) {
        self.query.insert(self.caret, c);
        self.caret += 1;
        self.refilter();
    }

    fn delete_range(&mut self, from: usize, to: usize) {
        if from < to {
            self.query.drain(from..to);
            self.caret = from;
            self.refilter();
        }
    }

    /// Start of the word before the caret (readline `Ctrl-W` rules:
    /// skip trailing spaces, then the word).
    fn word_start(&self) -> usize {
        let mut i = self.caret;
        while i > 0 && self.query[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.query[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    fn pan_step(&self) -> usize {
        // Leave overlap even for double-width characters and the ellipses.
        (self.row_width.saturating_sub(4) / 2).max(1)
    }

    fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => return Outcome::Cancelled,
            KeyCode::Char('c') if ctrl && !alt => return Outcome::Cancelled,
            KeyCode::Enter => {
                return match self.matches.get(self.sel) {
                    Some(&idx) => Outcome::Chosen(idx),
                    None => Outcome::Continue,
                };
            }
            KeyCode::Up => self.move_sel(-1, true),
            KeyCode::Down => self.move_sel(1, true),
            KeyCode::Char('p' | 'k') if ctrl && !alt => self.move_sel(-1, true),
            KeyCode::Char('n' | 'j') if ctrl && !alt => self.move_sel(1, true),
            KeyCode::PageUp => self.move_sel(-(self.rows as isize), false),
            KeyCode::PageDown => self.move_sel(self.rows as isize, false),
            KeyCode::Left if alt => {
                self.horizontal_offset = self.horizontal_offset.saturating_sub(self.pan_step());
            }
            KeyCode::Right if alt => {
                let max = self
                    .matches
                    .iter()
                    .map(|&idx| {
                        let entry = &self.entries[idx];
                        entry.label_len + entry.detail.as_ref().map_or(0, |d| 2 + d.chars().count())
                    })
                    .max()
                    .unwrap_or(0);
                self.horizontal_offset =
                    (self.horizontal_offset + self.pan_step()).min(max.saturating_sub(1));
            }
            KeyCode::Left => self.caret = self.caret.saturating_sub(1),
            KeyCode::Right => self.caret = (self.caret + 1).min(self.query.len()),
            KeyCode::Home => self.caret = 0,
            KeyCode::End => self.caret = self.query.len(),
            KeyCode::Char('a') if ctrl && !alt => self.caret = 0,
            KeyCode::Char('e') if ctrl && !alt => self.caret = self.query.len(),
            KeyCode::Char('u') if ctrl && !alt => self.delete_range(0, self.caret),
            KeyCode::Char('w') if ctrl && !alt => self.delete_range(self.word_start(), self.caret),
            KeyCode::Backspace => {
                if self.caret > 0 {
                    self.delete_range(self.caret - 1, self.caret);
                }
            }
            KeyCode::Delete => {
                if self.caret < self.query.len() {
                    self.delete_range(self.caret, self.caret + 1);
                }
            }
            // Plain and shifted characters insert. Windows reports AltGr
            // as Ctrl+Alt, so that pair still counts as typing; any other
            // Ctrl/Alt combination is a shortcut we don't bind.
            KeyCode::Char(c) if !ctrl && !alt || ctrl && alt => self.insert(c),
            _ => {}
        }
        Outcome::Continue
    }
}

/// Show the picker and return the index of the chosen item, or `None`
/// when the user cancelled (Esc / Ctrl-C).
///
/// `page_size` is how many rows the list shows at once
/// (`[global.ui].cd_page_size`); the card shrinks to fit a short
/// terminal.
pub(crate) fn pick(prompt: &str, items: Vec<Item>, page_size: usize) -> Result<Option<usize>> {
    if items.is_empty() {
        bail!("nothing to pick — candidate list is empty");
    }
    if !io::stderr().is_terminal() {
        bail!("interactive selection needs a terminal — pass a repo hint instead");
    }

    let wanted_rows = page_size.max(1).min(items.len());
    let mut state = State::new(items, wanted_rows);

    let _guard = TerminalGuard::new()?;
    // A BufWriter turns each frame into a single console write; ratatui
    // flushes it once per draw.
    let backend = CrosstermBackend::new(BufWriter::with_capacity(32 * 1024, io::stderr()));
    let mut terminal = Terminal::new(backend).context("constructing ratatui terminal")?;

    loop {
        terminal
            .draw(|f| render(f, &mut state, prompt, wanted_rows))
            .map_err(|e| anyhow::anyhow!("drawing frame: {e}"))?;

        // Block for the first event, then drain whatever else is already
        // queued (fast typing, a paste) so it costs one redraw, not N.
        let mut next = Some(event::read().context("reading event")?);
        while let Some(ev) = next.take() {
            if let Event::Key(key) = ev
                && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
            {
                match state.handle_key(key) {
                    Outcome::Continue => {}
                    Outcome::Chosen(idx) => return Ok(Some(idx)),
                    Outcome::Cancelled => return Ok(None),
                }
            }
            if event::poll(Duration::ZERO).context("polling for event")? {
                next = Some(event::read().context("reading event")?);
            }
        }
    }
}

/// Alt-screen + raw-mode RAII guard, so a panic mid-picker still gives
/// the terminal back. No mouse capture here, so the teardown is the
/// plain reverse of setup (raw mode last — see `tui.rs`'s guard for why
/// the order matters on Windows).
struct TerminalGuard;

impl TerminalGuard {
    fn new() -> Result<Self> {
        enable_raw_mode().context("enabling terminal raw mode")?;
        if let Err(e) = execute!(io::stderr(), EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(e).context("entering alt screen");
        }
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stderr(), LeaveAlternateScreen, crossterm::cursor::Show);
        let _ = disable_raw_mode();
    }
}

fn render(f: &mut Frame, state: &mut State, prompt: &str, wanted_rows: usize) {
    let area = f.area();
    let card = card_rect(area, wanted_rows);

    f.render_widget(Clear, card);

    let total = state.entries.len();
    let shown = state.matches.len();
    let count_style = if shown == 0 {
        Style::default().fg(theme::RED)
    } else {
        Style::default().fg(theme::SUBTEXT)
    };
    let hint = |key: &'static str, what: &'static str| {
        [
            Span::styled(key, Style::default().fg(theme::LAVENDER)),
            Span::styled(format!(" {what}  "), Style::default().fg(theme::OVERLAY)),
        ]
    };
    let mut hints = vec![Span::raw(" ")];
    hints.extend(hint("↑↓", "move"));
    hints.extend(hint("alt+←→", "scroll"));
    hints.extend(hint("⏎", "select"));
    hints.extend(hint("esc", "cancel"));

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme::MAUVE))
        .style(Style::default().bg(theme::BASE))
        .title(Line::from(vec![
            Span::styled(" ◆ ", Style::default().fg(theme::MAUVE)),
            Span::styled(
                format!("{} ", prompt.trim_end_matches(':').trim_end()),
                Style::default()
                    .fg(theme::LAVENDER)
                    .add_modifier(Modifier::BOLD),
            ),
        ]))
        .title(Line::from(Span::styled(format!(" {shown}/{total} "), count_style)).right_aligned())
        .title_bottom(Line::from(hints));
    let inner = block.inner(card);
    f.render_widget(block, card);

    let [input_area, divider_area, list_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);

    // ── input line ─────────────────────────────────────────────
    let query: String = state.query_string();
    let input = if query.is_empty() {
        Line::from(vec![
            Span::styled(
                " ❯ ",
                Style::default()
                    .fg(theme::MAUVE)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "type to filter…",
                Style::default()
                    .fg(theme::OVERLAY)
                    .add_modifier(Modifier::ITALIC),
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                " ❯ ",
                Style::default()
                    .fg(theme::MAUVE)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(query, Style::default().fg(theme::TEXT)),
        ])
    };
    f.render_widget(Paragraph::new(input), input_area);

    let caret_x: u16 = state.query[..state.caret]
        .iter()
        .map(|c| c.width().unwrap_or(0) as u16)
        .sum();
    f.set_cursor_position((
        (input_area.x + INPUT_PREFIX_WIDTH + caret_x).min(input_area.right().saturating_sub(1)),
        input_area.y,
    ));

    // ── divider ────────────────────────────────────────────────
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "─".repeat(divider_area.width as usize),
            Style::default().fg(theme::SURFACE1),
        ))),
        divider_area,
    );

    // ── list ───────────────────────────────────────────────────
    state.set_rows(list_area.height as usize);
    // Keep the rightmost column free for the scrollbar so rows never
    // jump sideways when the list starts or stops scrolling.
    let row_width = list_area.width.saturating_sub(1) as usize;
    state.row_width = row_width;

    let lines: Vec<Line> = if state.matches.is_empty() {
        vec![Line::from(Span::styled(
            "  no matches",
            Style::default()
                .fg(theme::OVERLAY)
                .add_modifier(Modifier::ITALIC),
        ))]
    } else {
        let mut idx_buf: Vec<u32> = Vec::new();
        let mut char_buf: Vec<char> = Vec::new();
        state
            .matches
            .iter()
            .enumerate()
            .skip(state.offset)
            .take(state.rows)
            .map(|(row, &entry_idx)| {
                idx_buf.clear();
                let entry = &state.entries[entry_idx];
                if !query_is_blank(&state.query) {
                    char_buf.clear();
                    let hay = Utf32Str::new(&entry.haystack, &mut char_buf);
                    state.pattern.indices(hay, &mut state.matcher, &mut idx_buf);
                    idx_buf.sort_unstable();
                    idx_buf.dedup();
                }
                build_row(
                    entry,
                    &idx_buf,
                    row == state.sel,
                    row_width,
                    state.horizontal_offset,
                )
            })
            .collect()
    };
    f.render_widget(Paragraph::new(lines), list_area);

    if state.matches.len() > state.rows {
        let mut bar = ScrollbarState::new(state.matches.len().saturating_sub(state.rows))
            .position(state.offset);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(None)
                .thumb_symbol("┃")
                .thumb_style(Style::default().fg(theme::MAUVE)),
            list_area,
            &mut bar,
        );
    }
}

fn query_is_blank(query: &[char]) -> bool {
    query.iter().all(|c| c.is_whitespace())
}

/// Card rectangle: centered, capped width, height sized for
/// `wanted_rows` list rows and clamped to the terminal.
fn card_rect(area: Rect, wanted_rows: usize) -> Rect {
    let width = area.width.min(MAX_CARD_WIDTH);
    let height = (wanted_rows as u16)
        .saturating_add(CHROME_ROWS)
        .min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// Render one list row into exactly `width` cells (when selected, the
/// highlight background runs the full width).
///
/// `hits` are the sorted, deduplicated char indices nucleo matched in
/// the entry's haystack (`label`, one space, `detail`).
fn build_row(
    entry: &Entry,
    hits: &[u32],
    selected: bool,
    width: usize,
    horizontal_offset: usize,
) -> Line<'static> {
    let bg = selected.then_some(theme::SURFACE0);
    let styled = |fg, bold: bool| {
        let mut s = Style::default().fg(fg);
        if let Some(bg) = bg {
            s = s.bg(bg);
        }
        if bold {
            s = s.add_modifier(Modifier::BOLD);
        }
        s
    };
    let label_style = styled(
        if selected {
            theme::TEXT
        } else {
            theme::SUBTEXT
        },
        selected,
    );
    let detail_style = styled(
        if selected {
            theme::SUBTEXT
        } else {
            theme::OVERLAY
        },
        false,
    );
    let hit_style = styled(theme::PEACH, true);
    let is_hit = |i: usize| hits.binary_search(&(i as u32)).is_ok();

    let mut cells: Vec<(char, Style)> = Vec::new();
    cells.push((if selected { '▌' } else { ' ' }, styled(theme::MAUVE, true)));
    cells.push((' ', label_style));
    for (i, c) in entry.label.chars().enumerate() {
        cells.push((c, if is_hit(i) { hit_style } else { label_style }));
    }
    if let Some(detail) = &entry.detail {
        cells.push((' ', label_style));
        cells.push((' ', label_style));
        let base = entry.label_len + 1;
        for (j, c) in detail.chars().enumerate() {
            cells.push((
                c,
                if is_hit(base + j) {
                    hit_style
                } else {
                    detail_style
                },
            ));
        }
    }
    if horizontal_offset > 0 {
        let end = (2 + horizontal_offset).min(cells.len());
        cells.splice(2..end, [('…', detail_style)]);
    }

    // Clip to the width, ending in an ellipsis when something was cut.
    let mut used = 0usize;
    let mut kept: Vec<(char, Style)> = Vec::with_capacity(cells.len());
    let mut clipped = false;
    for (c, style) in cells {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            clipped = true;
            break;
        }
        used += w;
        kept.push((c, style));
    }
    if clipped {
        while used + 1 > width {
            match kept.pop() {
                Some((c, _)) => used -= c.width().unwrap_or(0),
                None => break,
            }
        }
        if width > 0 {
            kept.push(('…', detail_style));
            used += 1;
        }
    }
    if bg.is_some() {
        while used < width {
            kept.push((' ', label_style));
            used += 1;
        }
    }

    // Merge same-style neighbours into spans.
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_style: Option<Style> = None;
    for (c, style) in kept {
        if run_style != Some(style) {
            if let Some(s) = run_style {
                spans.push(Span::styled(std::mem::take(&mut run), s));
            }
            run_style = Some(style);
        }
        run.push(c);
    }
    if let Some(s) = run_style {
        spans.push(Span::styled(run, s));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn items(labels: &[&str]) -> Vec<Item> {
        labels
            .iter()
            .map(|l| Item {
                label: (*l).to_string(),
                detail: None,
            })
            .collect()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn type_str(state: &mut State, s: &str) {
        for c in s.chars() {
            state.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn labels(state: &State) -> Vec<&str> {
        state
            .matches
            .iter()
            .map(|&i| state.entries[i].label.as_str())
            .collect()
    }

    #[test]
    fn filtering_drops_non_matches_and_ranks_the_exact_name_first() {
        let mut state = State::new(
            items(&[
                "github.com/yukimemi/renri",
                "github.com/yukimemi/shoka-old",
                "github.com/yukimemi/shoka",
            ]),
            5,
        );
        type_str(&mut state, "shoka");
        let got = labels(&state);
        assert!(!got.contains(&"github.com/yukimemi/renri"), "{got:?}");
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(got[0], "github.com/yukimemi/shoka", "{got:?}");
    }

    #[test]
    fn empty_query_keeps_shelf_order_and_backspace_restores_it() {
        let all = ["b/zeta", "a/alpha", "c/gamma"];
        let mut state = State::new(items(&all), 5);
        assert_eq!(labels(&state), all);
        type_str(&mut state, "alp");
        assert_eq!(labels(&state), ["a/alpha"]);
        for _ in 0..3 {
            state.handle_key(key(KeyCode::Backspace));
        }
        assert_eq!(labels(&state), all);
    }

    #[test]
    fn enter_returns_the_original_index_not_the_filtered_one() {
        let mut state = State::new(items(&["x/one", "x/two", "x/three"]), 5);
        type_str(&mut state, "three");
        assert_eq!(state.handle_key(key(KeyCode::Enter)), Outcome::Chosen(2));
    }

    #[test]
    fn enter_with_no_matches_does_nothing() {
        let mut state = State::new(items(&["x/one"]), 5);
        type_str(&mut state, "zzzz");
        assert!(state.matches.is_empty());
        assert_eq!(state.handle_key(key(KeyCode::Enter)), Outcome::Continue);
    }

    #[test]
    fn escape_and_ctrl_c_cancel() {
        let mut state = State::new(items(&["x/one"]), 5);
        assert_eq!(state.handle_key(key(KeyCode::Esc)), Outcome::Cancelled);
        assert_eq!(state.handle_key(ctrl('c')), Outcome::Cancelled);
    }

    #[test]
    fn cursor_wraps_and_the_window_follows_it() {
        let labels: Vec<String> = (0..10).map(|i| format!("o/r{i}")).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mut state = State::new(items(&refs), 3);

        for _ in 0..4 {
            state.handle_key(key(KeyCode::Down));
        }
        assert_eq!((state.sel, state.offset), (4, 2));

        // Up from the top wraps to the last row and scrolls to it.
        let mut state = State::new(items(&refs), 3);
        state.handle_key(key(KeyCode::Up));
        assert_eq!((state.sel, state.offset), (9, 7));
        state.handle_key(key(KeyCode::Down));
        assert_eq!((state.sel, state.offset), (0, 0));
    }

    #[test]
    fn page_keys_move_by_the_window_and_stop_at_the_ends() {
        let labels: Vec<String> = (0..10).map(|i| format!("o/r{i}")).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mut state = State::new(items(&refs), 4);
        state.handle_key(key(KeyCode::PageDown));
        assert_eq!(state.sel, 4);
        state.handle_key(key(KeyCode::PageDown));
        state.handle_key(key(KeyCode::PageDown));
        assert_eq!(state.sel, 9, "page-down clamps instead of wrapping");
        state.handle_key(key(KeyCode::PageUp));
        assert_eq!(state.sel, 5);
    }

    #[test]
    fn narrowing_the_filter_resets_the_highlight_to_the_top() {
        let mut state = State::new(items(&["a/aa", "a/ab", "a/ac"]), 5);
        state.handle_key(key(KeyCode::Down));
        state.handle_key(key(KeyCode::Down));
        assert_eq!(state.sel, 2);
        type_str(&mut state, "a");
        assert_eq!(state.sel, 0);
    }

    #[test]
    fn caret_editing_inserts_and_deletes_at_the_caret() {
        let mut state = State::new(items(&["x/one"]), 5);
        type_str(&mut state, "ac");
        state.handle_key(key(KeyCode::Left));
        state.handle_key(key(KeyCode::Char('b')));
        assert_eq!(state.query_string(), "abc");
        state.handle_key(key(KeyCode::Delete));
        assert_eq!(state.query_string(), "ab");
        state.handle_key(key(KeyCode::Home));
        state.handle_key(key(KeyCode::Delete));
        assert_eq!(state.query_string(), "b");
        state.handle_key(key(KeyCode::End));
        state.handle_key(ctrl('u'));
        assert_eq!(state.query_string(), "");
    }

    #[test]
    fn ctrl_w_deletes_the_previous_word() {
        let mut state = State::new(items(&["x/one"]), 5);
        type_str(&mut state, "foo bar  ");
        state.handle_key(ctrl('w'));
        assert_eq!(state.query_string(), "foo ");
    }

    #[test]
    fn altgr_characters_type_but_other_ctrl_chords_do_not() {
        let mut state = State::new(items(&["x/one"]), 5);
        // Windows reports AltGr as Ctrl+Alt.
        state.handle_key(KeyEvent::new(
            KeyCode::Char('@'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ));
        assert_eq!(state.query_string(), "@");
        state.handle_key(ctrl('x'));
        assert_eq!(state.query_string(), "@");
    }

    #[test]
    fn multi_word_queries_must_all_match() {
        let mut state = State::new(
            items(&["github.com/yukimemi/shoka", "github.com/other/shoka"]),
            5,
        );
        type_str(&mut state, "yuki shoka");
        assert_eq!(labels(&state), ["github.com/yukimemi/shoka"]);
    }

    fn plain(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn display_width(line: &Line) -> usize {
        plain(line).chars().map(|c| c.width().unwrap_or(0)).sum()
    }

    #[test]
    fn rows_fill_exactly_the_width_and_clip_with_an_ellipsis() {
        let entry = Entry::from(Item {
            label: "github.com/yukimemi/とても長いリポジトリ名".into(),
            detail: Some(r"~\src\github.com\yukimemi\とても長いリポジトリ名".into()),
        });
        for width in [10usize, 25, 40, 61] {
            let line = build_row(&entry, &[], true, width, 0);
            assert_eq!(display_width(&line), width, "selected row at {width}");
            let line = build_row(&entry, &[], false, width, 0);
            assert!(display_width(&line) <= width, "plain row at {width}");
        }
        let clipped = build_row(&entry, &[], false, 30, 0);
        assert!(plain(&clipped).ends_with('…'), "{:?}", plain(&clipped));
    }

    #[test]
    fn matched_chars_get_the_highlight_style_on_label_and_detail() {
        let entry = Entry::from(Item {
            label: "ab".into(),
            detail: Some("cd".into()),
        });
        // haystack = "ab cd": index 0 → 'a', index 3 → 'c'.
        let line = build_row(&entry, &[0, 3], false, 20, 0);
        let highlighted: String = line
            .spans
            .iter()
            .filter(|s| s.style.fg == Some(theme::PEACH))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(highlighted, "ac");
    }

    fn buffer_text(backend: &TestBackend) -> String {
        let buf = backend.buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn render_shows_title_count_query_and_the_selected_row() {
        let mut state = State::new(
            items(&["github.com/yukimemi/shoka", "github.com/yukimemi/renri"]),
            5,
        );
        type_str(&mut state, "renri");
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|f| render(f, &mut state, "cd to:", 2))
            .unwrap();
        let text = buffer_text(terminal.backend());
        assert!(text.contains("cd to"), "{text}");
        assert!(text.contains("1/2"), "match count: {text}");
        assert!(text.contains("❯ renri"), "query line: {text}");
        assert!(text.contains("▌ github.com/yukimemi/renri"), "{text}");
        assert!(
            !text.contains("yukimemi/shoka"),
            "filtered row leaked: {text}"
        );
    }

    #[test]
    fn horizontal_scroll_reveals_distinct_long_checkout_paths() {
        let prefix = format!("C:/{}", "common/".repeat(24));
        let mut state = State::new(
            ["checkout-one", "checkout-two"]
                .into_iter()
                .map(|suffix| Item {
                    label: "github.com/owner/repo".into(),
                    detail: Some(format!("{prefix}{suffix}")),
                })
                .collect(),
            2,
        );
        let mut terminal = Terminal::new(TestBackend::new(120, 12)).unwrap();
        terminal
            .draw(|f| render(f, &mut state, "cd to:", 2))
            .unwrap();
        assert!(!buffer_text(terminal.backend()).contains("checkout-one"));
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::ALT);
        for _ in 0..3 {
            state.handle_key(right);
        }
        terminal
            .draw(|f| render(f, &mut state, "cd to:", 2))
            .unwrap();
        let text = buffer_text(terminal.backend());
        assert!(text.contains("checkout-one"), "{text}");
        assert!(text.contains("checkout-two"), "{text}");
        state.handle_key(key(KeyCode::Down));
        assert_eq!(state.handle_key(key(KeyCode::Enter)), Outcome::Chosen(1));
        let left = KeyEvent::new(KeyCode::Left, KeyModifiers::ALT);
        for _ in 0..3 {
            state.handle_key(left);
        }
        terminal
            .draw(|f| render(f, &mut state, "cd to:", 2))
            .unwrap();
        assert!(buffer_text(terminal.backend()).contains("github.com/owner/repo"));
    }

    #[test]
    fn render_survives_a_tiny_terminal() {
        let labels: Vec<String> = (0..30).map(|i| format!("o/r{i}")).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mut state = State::new(items(&refs), 15);
        for (w, h) in [(80u16, 3u16), (10, 6), (1, 1), (120, 40)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|f| render(f, &mut state, "cd to:", 15))
                .unwrap();
        }
    }
}
