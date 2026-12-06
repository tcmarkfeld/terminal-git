mod agent;
mod comment;
mod commit;
mod edit;
mod git;
mod help;
mod update;
mod view;

use std::{collections::HashSet, path::Path, sync::mpsc, time::Duration};

use anyhow::Result;
use notify::{RecursiveMode, Watcher};
use ratatui::{
    DefaultTerminal,
    crossterm::{
        event::{
            self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
            KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
            PushKeyboardEnhancementFlags,
        },
        execute,
        style::Print,
        terminal::{SetTitle, supports_keyboard_enhancement},
    },
    layout::{Position, Rect},
    widgets::ListState,
};
use two_face::re_exports::syntect::{highlighting::Theme, parsing::SyntaxSet};

use comment::CommentDialog;
use commit::{Action, CommitDialog};
use edit::{Edit, Editor};
use git::{FileDiff, Kind, Repo};
use view::Row;

const USAGE: &str = "\
tg: a fast, minimal git diff viewer

Usage:
  tg                 everything changed since HEAD, including untracked files
  tg <git diff args> e.g. `tg main...HEAD` or `tg --cached`
  tg update          update to the latest release
  tg help            show this help
  tg --version       print the version
";

/// Narrower than this (e.g. a phone), long lines wrap instead of scrolling sideways.
const WRAP_BELOW: u16 = 60;

pub struct Picker {
    query: String,
    matches: Vec<usize>,
    state: ListState,
    list_area: Rect,
}

pub struct App {
    repo: Repo,
    args: Vec<String>,
    files: Vec<FileDiff>,
    rows: Vec<Row>,
    /// Index into `rows` of each file's header.
    header_rows: Vec<usize>,
    /// Screen lines as (index into `rows`, wrapped segment); collapsed files contribute only their header.
    lines: Vec<(usize, usize)>,
    /// Index into `lines` of each file's header.
    file_rows: Vec<usize>,
    collapsed: HashSet<String>,
    body: Rect,
    scroll: usize,
    hscroll: usize,
    /// Code columns per screen line when wrapping, 0 when not.
    wrap: usize,
    height: usize,
    picker: Option<Picker>,
    commit: Option<CommitDialog>,
    comment: Option<CommentDialog>,
    /// Code rows picked for a comment, as (anchor, cursor) indices into `rows`; always within one file.
    selection: Option<(usize, usize)>,
    /// Shown in the footer until the next key press.
    notice: Option<String>,
    /// The shortcuts overlay is open.
    help: bool,
    /// Insert mode: the line being edited and the index of its row in `rows`.
    editor: Option<(usize, Editor)>,
    /// Where the footer's "⌥/ shortcuts" hint is drawn, so clicking it opens the overlay.
    help_hint: Rect,
    /// Runs after the next draw so the dialog can show progress first.
    pending: Option<Action>,
    /// Files changed on disk; reload once no popup is holding indices into `files`.
    stale: bool,
    syntaxes: SyntaxSet,
    theme: Theme,
}

impl App {
    /// Rebuilds only when the diff changed, keeping the current file at the same offset on screen.
    fn reload(&mut self) -> Result<()> {
        let files = git::load(&self.args)?;
        if files == self.files && !self.rows.is_empty() {
            return Ok(());
        }
        let anchor = (!self.files.is_empty()).then(|| {
            let file = self.current_file();
            // At the very top, scroll sits on the spacer above the first header.
            (self.files[file].path.clone(), self.scroll.saturating_sub(self.file_rows[file]))
        });
        self.files = files;
        self.selection = None;
        (self.rows, self.header_rows) = view::build_rows(&self.files, &self.syntaxes, &self.theme);
        self.layout();
        if let Some((path, offset)) = anchor
            && let Some(file) = self.files.iter().position(|f| f.path == path)
        {
            self.scroll = self.file_rows[file] + offset;
        }
        self.clamp_scroll();
        Ok(())
    }

    fn clamp_scroll(&mut self) {
        // Allow overscroll so the last file's header can reach the top.
        let last_file = self.file_rows.last().copied().unwrap_or(0);
        self.scroll = self.scroll.min(self.lines.len().saturating_sub(self.height).max(last_file));
    }

    fn layout(&mut self) {
        self.lines.clear();
        self.file_rows.clear();
        for i in 0..self.header_rows.len() {
            let header = self.header_rows[i];
            // Each header card is a spacer above, the header, and its bottom edge; collapsing keeps all three.
            let end = self.header_rows.get(i + 1).map_or(self.rows.len(), |&next| next - 1);
            self.push_line(header - 1);
            self.file_rows.push(self.lines.len());
            self.push_line(header);
            self.push_line(header + 1);
            if !self.collapsed.contains(&self.files[i].path) {
                (header + 2..end).for_each(|row| self.push_line(row));
            }
        }
    }

    fn push_line(&mut self, row: usize) {
        let segments = view::segments(&self.rows[row], self.wrap);
        self.lines.extend((0..segments).map(|segment| (row, segment)));
    }

    /// Re-wraps when the width crosses into or changes within wrapping mode, keeping the top row in place.
    fn set_width(&mut self, width: u16) {
        let gutter = view::num_width(&self.rows) + 4;
        let wrap = if width < WRAP_BELOW { (width as usize).saturating_sub(gutter).max(10) } else { 0 };
        if wrap == self.wrap {
            return;
        }
        let top = self.lines.get(self.scroll).map(|line| line.0);
        self.wrap = wrap;
        self.layout();
        self.scroll = top.and_then(|top| self.lines.iter().position(|line| line.0 == top)).unwrap_or(0);
    }

    /// Keeps the file's header at the same screen position.
    fn set_collapsed(&mut self, file: usize, collapsed: bool) {
        let Some(path) = self.files.get(file).map(|f| f.path.clone()) else { return };
        let offset = self.file_rows[file].saturating_sub(self.scroll);
        self.selection = None;
        if collapsed {
            self.collapsed.insert(path);
        } else {
            self.collapsed.remove(&path);
        }
        self.layout();
        self.scroll = self.file_rows[file].saturating_sub(offset);
        self.clamp_scroll();
    }

    fn scroll_by(&mut self, delta: isize) {
        self.scroll = self.scroll.saturating_add_signed(delta);
        self.clamp_scroll();
    }

    /// The file whose rows are at the top of the viewport.
    fn current_file(&self) -> usize {
        self.file_rows.partition_point(|&row| row <= self.scroll).saturating_sub(1)
    }

    fn jump_to_file(&mut self, file: usize) {
        if let Some(&row) = self.file_rows.get(file) {
            self.scroll = row;
            self.clamp_scroll();
        }
    }

    fn file_of_row(&self, row: usize) -> usize {
        self.header_rows.partition_point(|&header| header <= row).saturating_sub(1)
    }

    fn is_code(&self, row: usize) -> bool {
        matches!(self.rows[row], Row::Code { .. })
    }

    /// Starts a selection on the code line nearest the middle of the screen.
    fn start_selection(&mut self) {
        let middle = self.scroll + self.height / 2;
        // Skip the top line, which the pinned header may cover.
        let visible = self.scroll + 1..(self.scroll + self.height).min(self.lines.len());
        let nearest = visible.filter(|&i| self.is_code(self.lines[i].0)).min_by_key(|&i| i.abs_diff(middle));
        if let Some(i) = nearest {
            let row = self.lines[i].0;
            self.selection = Some((row, row));
        }
    }

    /// Moves the selection's end to `row`, or starts a new selection there when it is in another file.
    fn select_to(&mut self, row: usize, extend: bool) {
        self.selection = match self.selection {
            Some((anchor, _)) if extend && self.file_of_row(anchor) == self.file_of_row(row) => Some((anchor, row)),
            _ => Some((row, row)),
        };
    }

    fn move_cursor(&mut self, delta: isize) {
        let Some((anchor, cursor)) = self.selection else { return };
        let next = if delta > 0 {
            (cursor + 1..self.rows.len()).find(|&row| self.is_code(row))
        } else {
            (0..cursor).rev().find(|&row| self.is_code(row))
        };
        if let Some(row) = next.filter(|&row| self.file_of_row(row) == self.file_of_row(anchor)) {
            self.selection = Some((anchor, row));
            self.reveal(row);
        }
    }

    /// Scrolls just enough to show `row` below the pinned header.
    fn reveal(&mut self, row: usize) {
        let Some(line) = self.lines.iter().position(|line| line.0 == row) else { return };
        if line <= self.scroll {
            self.scroll = line.saturating_sub(1);
        } else if line >= self.scroll + self.height {
            self.scroll = line + 1 - self.height;
        }
    }

    /// The row showing `line` of the working file `path`, if it's in the diff.
    fn find_line(&self, path: &str, line: u32) -> Option<usize> {
        let file = self.files.iter().position(|f| f.path == path)?;
        let start = self.header_rows[file];
        let end = self.header_rows.get(file + 1).copied().unwrap_or(self.rows.len());
        (start..end).find(|&row| matches!(self.rows[row], Row::Code { kind, num, .. } if kind != Kind::Removed && num == line))
    }

    /// The working-file line number of the next editable row above or below `row`, in the same file.
    fn adjacent_line(&self, row: usize, down: bool) -> Option<u32> {
        let file = self.file_of_row(row);
        let editable = |r: &usize| self.file_of_row(*r) == file && matches!(self.rows[*r], Row::Code { kind, .. } if kind != Kind::Removed);
        let next = if down { (row + 1..self.rows.len()).find(editable) } else { (0..row).rev().find(editable) };
        next.and_then(|r| if let Row::Code { num, .. } = self.rows[r] { Some(num) } else { None })
    }

    /// Enters insert mode on the selected line, or the editable line nearest the middle of the screen.
    fn start_edit(&mut self) {
        // In a custom range like `tg main...HEAD`, the new side isn't the file on disk.
        if !self.args.is_empty() {
            self.notice = Some("✕ Editing works on the working tree only".into());
            return;
        }
        let editable = |row: usize| matches!(self.rows[row], Row::Code { kind, .. } if kind != Kind::Removed);
        let row = match self.selection {
            Some((_, cursor)) if editable(cursor) => Some(cursor),
            _ => {
                let middle = self.scroll + self.height / 2;
                let visible = self.scroll + 1..(self.scroll + self.height).min(self.lines.len());
                visible.filter(|&i| editable(self.lines[i].0)).min_by_key(|&i| i.abs_diff(middle)).map(|i| self.lines[i].0)
            }
        };
        let Some(row) = row else { return };
        let Row::Code { num, .. } = self.rows[row] else { return };
        let path = self.files[self.file_of_row(row)].path.clone();
        self.selection = None;
        self.open_editor(&path, num, None);
    }

    fn open_editor(&mut self, path: &str, line: u32, col: Option<usize>) {
        let Some(row) = self.find_line(path, line) else {
            self.notice = Some(format!("✓ Saved · line {line} is no longer in the diff"));
            return;
        };
        match Editor::open(path, line, col) {
            Ok(editor) => {
                self.editor = Some((row, editor));
                self.reveal(row);
            }
            Err(err) => self.notice = Some(format!("✕ {err}")),
        }
    }

    /// Handles a key in insert mode. Changes that touch more than the current line's text are
    /// written to disk right away, then the diff is reloaded and the caret found again.
    fn edit_key(&mut self, key: KeyEvent) {
        let Some((row, mut editor)) = self.editor.take() else { return };
        let step = editor.on_key(key);
        let next = match step {
            Edit::Typing => {
                self.editor = Some((row, editor));
                return;
            }
            Edit::Exit => editor.save().map(|()| None),
            Edit::Up | Edit::Down => match self.adjacent_line(row, step == Edit::Down) {
                Some(line) => editor.save().map(|()| Some((line, editor.col))),
                None => {
                    self.editor = Some((row, editor));
                    return;
                }
            },
            Edit::Split => editor.save().and_then(|()| editor.split()).map(|col| Some((editor.line + 1, col))),
            Edit::JoinUp if editor.line == 1 => {
                self.editor = Some((row, editor));
                return;
            }
            Edit::JoinUp => editor.save().and_then(|()| editor.join_up()).map(|col| Some((editor.line - 1, col))),
        };
        match next {
            Err(err) => self.notice = Some(format!("✕ {err}")),
            Ok(next) => {
                // A failed reload (say, mid-rebase) leaves the old diff up; the watcher retries.
                self.reload().ok();
                match next {
                    Some((line, col)) => self.open_editor(&editor.path, line, Some(col)),
                    None => self.notice = Some(format!("✓ Saved {}", editor.path)),
                }
            }
        }
    }

    fn open_comment(&mut self) {
        let Some((anchor, cursor)) = self.selection else { return };
        let (start, end) = (anchor.min(cursor), anchor.max(cursor));
        let mut excerpt = Vec::new();
        let (mut new_nums, mut old_nums) = (Vec::new(), Vec::new());
        for row in &self.rows[start..=end] {
            match row {
                Row::Code { kind, num, spans, .. } => {
                    let marker = match kind {
                        Kind::Added => '+',
                        Kind::Removed => '-',
                        Kind::Context => ' ',
                    };
                    excerpt.push(format!("{marker}{}", spans.iter().map(|(_, text)| text.as_str()).collect::<String>()));
                    if *kind == Kind::Removed { &mut old_nums } else { &mut new_nums }.push(*num);
                }
                Row::Gap { .. } => excerpt.push("…".into()),
                _ => {}
            }
        }
        let range = |nums: &[u32]| match (nums.first(), nums.last()) {
            (Some(first), Some(last)) if first != last => format!("lines {first}-{last}"),
            (Some(line), _) => format!("line {line}"),
            _ => String::new(),
        };
        let path = &self.files[self.file_of_row(start)].path;
        // Only deleted lines selected: their numbers are from the old file.
        let target = if new_nums.is_empty() {
            format!("{path} {} (removed)", range(&old_nums))
        } else {
            format!("{path} {}", range(&new_nums))
        };
        self.comment = Some(CommentDialog::new(target, excerpt));
    }

    fn open_picker(&mut self) {
        let mut picker = Picker { query: String::new(), matches: Vec::new(), state: ListState::default(), list_area: Rect::default() };
        picker.matches = (0..self.files.len()).collect();
        picker.state.select(Some(self.current_file()));
        self.picker = Some(picker);
    }

    fn filter_picker(&mut self) {
        let Some(picker) = self.picker.as_mut() else { return };
        let query = picker.query.to_lowercase();
        picker.matches = (0..self.files.len()).filter(|&i| fuzzy_match(&self.files[i].path.to_lowercase(), &query)).collect();
        picker.state.select(if picker.matches.is_empty() { None } else { Some(0) });
        self.preview_selection();
    }

    fn move_selection(&mut self, delta: isize) {
        let Some(picker) = self.picker.as_mut() else { return };
        let Some(selected) = picker.state.selected() else { return };
        let last = picker.matches.len().saturating_sub(1);
        picker.state.select(Some(selected.saturating_add_signed(delta).min(last)));
        self.preview_selection();
    }

    /// The diff behind the popup follows the selection.
    fn preview_selection(&mut self) {
        let Some(picker) = &self.picker else { return };
        if let Some(&file) = picker.state.selected().and_then(|i| picker.matches.get(i)) {
            self.jump_to_file(file);
        }
    }

    /// Returns false when the app should quit.
    fn on_key(&mut self, key: KeyEvent) -> Result<bool> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let cmd = key.modifiers.contains(KeyModifiers::SUPER);
        self.notice = None;
        if self.editor.is_some() {
            if matches!(key.code, KeyCode::Char('c') if ctrl) {
                return Ok(false);
            }
            self.edit_key(key);
            return Ok(true);
        }
        if self.help {
            if matches!(key.code, KeyCode::Char('c') if ctrl) {
                return Ok(false);
            }
            self.help = false;
            return Ok(true);
        }
        if let Some(dialog) = self.comment.as_mut() {
            match key.code {
                KeyCode::Esc => self.comment = None,
                KeyCode::Char('c') if ctrl => return Ok(false),
                _ => {
                    if dialog.on_key(key)
                        && let Some(sent) = dialog.send()
                    {
                        self.notice = Some(format!("✓ {sent}"));
                        self.comment = None;
                        self.selection = None;
                    }
                }
            }
            return Ok(true);
        }
        let toggles_commit = matches!(key.code, KeyCode::Char('/')) && (ctrl || cmd)
            || ctrl && matches!(key.code, KeyCode::Char('7' | '_'));
        // Committing only makes sense for the working tree, not a custom `git diff` range.
        if toggles_commit && self.args.is_empty() {
            self.picker = None;
            self.commit = match self.commit {
                Some(_) => None,
                None => Some(CommitDialog::new(self.files.len())),
            };
            return Ok(true);
        }
        if (ctrl || cmd) && key.code == KeyCode::Char('o') {
            self.commit = None;
            if self.picker.take().is_none() {
                self.open_picker();
            }
            return Ok(true);
        }
        if let Some(dialog) = self.commit.as_mut() {
            match key.code {
                KeyCode::Esc => self.commit = None,
                KeyCode::Char('c') if ctrl => return Ok(false),
                _ => self.pending = dialog.on_key(key),
            }
            return Ok(true);
        }
        if let Some(picker) = self.picker.as_mut() {
            match key.code {
                KeyCode::Esc => self.picker = None,
                KeyCode::Enter => self.picker = None,
                KeyCode::Up => self.move_selection(-1),
                KeyCode::Down | KeyCode::Tab => self.move_selection(1),
                KeyCode::Char('k') if ctrl => self.move_selection(-1),
                KeyCode::Char('n' | 'j') if ctrl => self.move_selection(1),
                KeyCode::PageUp => self.move_selection(-10),
                KeyCode::PageDown => self.move_selection(10),
                KeyCode::Char('c') if ctrl => return Ok(false),
                KeyCode::Backspace => {
                    picker.query.pop();
                    self.filter_picker();
                }
                KeyCode::Char(c) if !ctrl && !cmd => {
                    picker.query.push(c);
                    self.filter_picker();
                }
                _ => {}
            }
            return Ok(true);
        }

        // ⌥/ types ÷ on a Mac unless the terminal sends Option as Alt; `?` works anywhere.
        if matches!(key.code, KeyCode::Char('÷' | '?')) || key.code == KeyCode::Char('/') && key.modifiers.contains(KeyModifiers::ALT) {
            self.help = true;
            return Ok(true);
        }
        if self.selection.is_some() {
            let handled = match key.code {
                KeyCode::Esc => {
                    self.selection = None;
                    true
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.move_cursor(1);
                    true
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.move_cursor(-1);
                    true
                }
                KeyCode::Char('c') | KeyCode::Enter => {
                    self.open_comment();
                    true
                }
                // Everything else (scrolling, file jumps) works as usual.
                _ => false,
            };
            if handled {
                return Ok(true);
            }
        }

        let page = self.height.max(2) as isize;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(false),
            KeyCode::Char('c') if ctrl => return Ok(false),
            KeyCode::Char('d') if ctrl => self.scroll_by(page / 2),
            KeyCode::Char('u') if ctrl => self.scroll_by(-page / 2),
            KeyCode::Char('f') if ctrl => self.scroll_by(page - 2),
            KeyCode::Char('b') if ctrl => self.scroll_by(-(page - 2)),
            KeyCode::Char('d') => self.scroll_by(page / 2),
            KeyCode::Char('u') => self.scroll_by(-page / 2),
            KeyCode::Char(' ') | KeyCode::PageDown => self.scroll_by(page - 2),
            KeyCode::Char('b') | KeyCode::PageUp => self.scroll_by(-(page - 2)),
            KeyCode::Char('g') | KeyCode::Home => self.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => self.scroll = usize::MAX,
            KeyCode::Char('j' | ']') | KeyCode::Down => self.jump_to_file(self.current_file() + 1),
            KeyCode::Char('k' | '[') | KeyCode::Up => {
                let file = self.current_file();
                // From mid-file, go to the top of the current file first.
                let target = if self.file_rows[file] < self.scroll { file } else { file.saturating_sub(1) };
                self.jump_to_file(target);
            }
            KeyCode::Char('h') | KeyCode::Left => self.hscroll = self.hscroll.saturating_sub(4),
            KeyCode::Char('l') | KeyCode::Right => self.hscroll += 4,
            KeyCode::Char('0') => self.hscroll = 0,
            KeyCode::Char('f') => self.open_picker(),
            KeyCode::Char('m') => self.set_collapsed(self.current_file(), true),
            KeyCode::Char('o') => self.set_collapsed(self.current_file(), false),
            KeyCode::Char('r') => self.reload()?,
            KeyCode::Char('v') => self.start_selection(),
            KeyCode::Char('i') => self.start_edit(),
            _ => {}
        }
        self.clamp_scroll();
        Ok(true)
    }

    fn perform(&mut self, action: Action) -> Result<()> {
        let Some(dialog) = self.commit.as_mut() else { return Ok(()) };
        dialog.run(action, &self.files, &self.repo.branch);
        self.reload()?;
        if let Some(dialog) = self.commit.as_mut() {
            dialog.reset_files(self.files.len());
        }
        Ok(())
    }

    fn on_mouse(&mut self, mouse: MouseEvent) {
        // Mid-edit, clicks would start a selection or collapse a file; only scrolling goes through.
        if self.editor.is_some() && matches!(mouse.kind, MouseEventKind::Down(_) | MouseEventKind::Drag(_)) {
            return;
        }
        let click = mouse.kind == MouseEventKind::Down(MouseButton::Left);
        if self.help {
            self.help = !click;
            return;
        }
        if click && self.help_hint.contains(Position::new(mouse.column, mouse.row)) {
            self.help = true;
            return;
        }
        if let Some(dialog) = self.comment.as_mut() {
            dialog.on_mouse(mouse);
            return;
        }
        if let Some(dialog) = self.commit.as_mut() {
            self.pending = dialog.on_mouse(mouse);
            return;
        }
        let pos = Position::new(mouse.column, mouse.row);
        if let Some(picker) = self.picker.as_mut() {
            match mouse.kind {
                MouseEventKind::ScrollDown => self.move_selection(1),
                MouseEventKind::ScrollUp => self.move_selection(-1),
                MouseEventKind::Down(MouseButton::Left) if picker.list_area.contains(pos) => {
                    let index = picker.state.offset() + (mouse.row - picker.list_area.y) as usize;
                    if index < picker.matches.len() {
                        if picker.state.selected() == Some(index) {
                            self.picker = None;
                        } else {
                            picker.state.select(Some(index));
                            self.preview_selection();
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll_by(3),
            MouseEventKind::ScrollUp => self.scroll_by(-3),
            MouseEventKind::ScrollRight => self.hscroll += 4,
            MouseEventKind::ScrollLeft => self.hscroll = self.hscroll.saturating_sub(4),
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) if self.body.contains(pos) => {
                let line = self.scroll + (mouse.row - self.body.y) as usize;
                let drag = matches!(mouse.kind, MouseEventKind::Drag(_));
                // The top line is always a header: either the real one or the current file's pinned one.
                let header = if mouse.row == self.body.y {
                    Some(self.current_file())
                } else {
                    self.file_rows.iter().position(|&row| row == line)
                };
                if let Some(file) = header.filter(|_| !self.files.is_empty()) {
                    if !drag {
                        self.set_collapsed(file, !self.collapsed.contains(&self.files[file].path));
                    }
                } else if let Some(row) = self.lines.get(line).map(|line| line.0).filter(|&row| self.is_code(row)) {
                    self.select_to(row, drag || mouse.modifiers.contains(KeyModifiers::SHIFT));
                }
            }
            _ => {}
        }
    }
}

/// Characters of `query` appear in order in `text`.
fn fuzzy_match(text: &str, query: &str) -> bool {
    let mut chars = text.chars();
    query.chars().all(|q| q == ' ' || chars.any(|c| c == q))
}

fn run(terminal: &mut DefaultTerminal, app: &mut App, changes: &mpsc::Receiver<()>) -> Result<()> {
    loop {
        terminal.draw(|frame| view::draw(frame, app))?;
        if let Some(action) = app.pending.take() {
            app.perform(action)?;
            continue;
        }
        // Drain bursts of file events into one reload.
        if changes.try_iter().count() > 0 {
            app.stale = true;
        }
        // Popups, a selection, and insert mode hold indices into the current rows; reload once they're done.
        let busy = app.picker.is_some() || app.commit.is_some() || app.comment.is_some() || app.selection.is_some() || app.editor.is_some();
        if app.stale && !busy {
            app.stale = false;
            // A transient git failure (e.g. mid-rebase) shouldn't kill the viewer; the next change retries.
            app.reload().ok();
        }
        if !event::poll(Duration::from_millis(250))? {
            continue;
        }
        match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                if !app.on_key(key)? {
                    return Ok(());
                }
            }
            Event::Mouse(mouse) => app.on_mouse(mouse),
            _ => {}
        }
    }
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Anything else goes to `git diff`; a branch named help is still reachable as `tg refs/heads/help`.
    match args.first().map(String::as_str) {
        Some("help" | "--help" | "-h") => {
            println!("{USAGE}\n{}", help::text());
            return Ok(());
        }
        Some("version" | "--version" | "-V") => {
            println!("tg {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("update") => return update::run(),
        _ => {}
    }
    let repo = git::open()?;
    let mut app = App {
        repo,
        args,
        files: Vec::new(),
        rows: Vec::new(),
        header_rows: Vec::new(),
        lines: Vec::new(),
        file_rows: Vec::new(),
        collapsed: HashSet::new(),
        body: Rect::default(),
        scroll: 0,
        hscroll: 0,
        wrap: 0,
        height: 0,
        picker: None,
        commit: None,
        comment: None,
        selection: None,
        notice: None,
        help: false,
        editor: None,
        help_hint: Rect::default(),
        pending: None,
        stale: false,
        syntaxes: two_face::syntax::extra_newlines(),
        theme: view::theme(),
    };
    app.reload()?;

    // Live updates: any change in the repo (working tree or .git) marks the diff stale.
    // Without a watcher (e.g. inotify limits on a huge repo) tg still works; `r` reloads by hand.
    let (tx, changes) = mpsc::channel();
    let _watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok() {
            tx.send(()).ok();
        }
    })
    .and_then(|mut watcher| watcher.watch(Path::new("."), RecursiveMode::Recursive).map(|()| watcher))
    .ok();

    let mut terminal = ratatui::init();
    // Needed for the terminal to report Cmd (SUPER) and Ctrl+/ distinctly.
    let enhanced = supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        execute!(std::io::stdout(), PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES))?;
    }
    // Save the current title (XTWINOPS push) so quitting restores it.
    let title = format!("tg · {} ({})", app.repo.name, app.repo.branch);
    execute!(std::io::stdout(), Print("\x1b[22;0t"), SetTitle(title), EnableMouseCapture)?;
    let result = run(&mut terminal, &mut app, &changes);
    execute!(std::io::stdout(), DisableMouseCapture, Print("\x1b[23;0t"))?;
    if enhanced {
        execute!(std::io::stdout(), PopKeyboardEnhancementFlags)?;
    }
    ratatui::restore();
    result
}
