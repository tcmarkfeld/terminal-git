use std::fs;

use anyhow::{Context, Result, bail};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// What a key press asks of the app beyond changing the line's text.
#[derive(Clone, Copy, PartialEq)]
pub enum Edit {
    Typing,
    Exit,
    Up,
    Down,
    Split,
    JoinUp,
}

/// One line of a working-tree file, edited in place.
pub struct Editor {
    pub path: String,
    /// 1-based line number in the working file.
    pub line: u32,
    /// The line as stored on disk, tabs included, without its line ending.
    pub text: String,
    original: String,
    /// Caret position, in characters.
    pub col: usize,
}

impl Editor {
    /// Starts at `col`, or after the indentation when `None`.
    pub fn open(path: &str, line: u32, col: Option<usize>) -> Result<Self> {
        let lines = read(path)?;
        let text = lines.get(line as usize - 1).context("line is past the end of the file")?.0.clone();
        let indent = text.chars().take_while(|c| c.is_whitespace()).count();
        let col = col.unwrap_or(indent).min(text.chars().count());
        Ok(Editor { path: path.to_string(), line, original: text.clone(), text, col })
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Edit {
        let chars = self.text.chars().count();
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let cmd = key.modifiers.contains(KeyModifiers::SUPER);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Terminals send ⌥←/⌥→ as Alt+arrow or Esc b/f, and ⌘←/⌘→ as Super+arrow, Ctrl+A/E or Home/End.
        match key.code {
            KeyCode::Esc => return Edit::Exit,
            KeyCode::Up => return Edit::Up,
            KeyCode::Down => return Edit::Down,
            KeyCode::Enter => return Edit::Split,
            KeyCode::Backspace if self.col == 0 => return Edit::JoinUp,
            KeyCode::Left if alt => self.col = self.word_start(),
            KeyCode::Char('b') if alt => self.col = self.word_start(),
            KeyCode::Right if alt => self.col = self.word_end(),
            KeyCode::Char('f') if alt => self.col = self.word_end(),
            KeyCode::Left if cmd => self.col = 0,
            KeyCode::Char('a') if ctrl => self.col = 0,
            KeyCode::Right if cmd => self.col = chars,
            KeyCode::Char('e') if ctrl => self.col = chars,
            KeyCode::Backspace if alt => self.delete_back_to(self.word_start()),
            KeyCode::Char('w') if ctrl => self.delete_back_to(self.word_start()),
            // ⌘⌫ arrives as Ctrl+U in most terminals.
            KeyCode::Backspace if cmd => self.delete_back_to(0),
            KeyCode::Char('u') if ctrl => self.delete_back_to(0),
            KeyCode::Backspace => {
                self.col -= 1;
                self.text.remove(self.byte(self.col));
            }
            KeyCode::Delete if self.col < chars => {
                self.text.remove(self.byte(self.col));
            }
            KeyCode::Left => self.col = self.col.saturating_sub(1),
            KeyCode::Right => self.col = (self.col + 1).min(chars),
            KeyCode::Home => self.col = 0,
            KeyCode::End => self.col = chars,
            // Follow the line's own indentation style.
            KeyCode::Tab => self.insert(if self.text.starts_with('\t') { "\t" } else { "    " }),
            KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::SUPER) => {
                self.insert(c.encode_utf8(&mut [0; 4]))
            }
            _ => {}
        }
        Edit::Typing
    }

    /// Writes the line back if it changed.
    pub fn save(&self) -> Result<()> {
        if self.text == self.original {
            return Ok(());
        }
        modify(&self.path, |lines| {
            lines[self.line as usize - 1].0 = self.text.clone();
            Ok(())
        })
    }

    /// Splits at the caret, carrying the indentation onto the new line. Returns the new line's caret.
    pub fn split(&self) -> Result<usize> {
        let at = self.byte(self.col);
        let indent: String = self.text.chars().take_while(|c| c.is_whitespace()).collect();
        let rest = format!("{indent}{}", self.text[at..].trim_start());
        modify(&self.path, |lines| {
            let i = self.line as usize - 1;
            let ending = lines[i].1.clone();
            lines[i].0 = self.text[..at].to_string();
            // The last line may have no ending; the split one now needs one.
            if ending.is_empty() {
                lines[i].1 = "\n".to_string();
            }
            lines.insert(i + 1, (rest, ending));
            Ok(())
        })?;
        Ok(indent.chars().count())
    }

    /// Appends this line to the one above. Returns the caret on the joined line.
    pub fn join_up(&self) -> Result<usize> {
        let mut col = 0;
        modify(&self.path, |lines| {
            let i = self.line as usize - 1;
            if i == 0 {
                bail!("no line above to join");
            }
            let (_, ending) = lines.remove(i);
            col = lines[i - 1].0.chars().count();
            lines[i - 1].0.push_str(&self.text);
            lines[i - 1].1 = ending;
            Ok(())
        })?;
        Ok(col)
    }

    /// Start of the word before the caret, skipping any spaces or punctuation first.
    fn word_start(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.col;
        while i > 0 && !is_word(chars[i - 1]) {
            i -= 1;
        }
        while i > 0 && is_word(chars[i - 1]) {
            i -= 1;
        }
        i
    }

    /// End of the word after the caret, skipping any spaces or punctuation first.
    fn word_end(&self) -> usize {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.col;
        while i < chars.len() && !is_word(chars[i]) {
            i += 1;
        }
        while i < chars.len() && is_word(chars[i]) {
            i += 1;
        }
        i
    }

    fn delete_back_to(&mut self, col: usize) {
        let (from, to) = (self.byte(col), self.byte(self.col));
        self.text.replace_range(from..to, "");
        self.col = col;
    }

    fn byte(&self, col: usize) -> usize {
        self.text.char_indices().nth(col).map_or(self.text.len(), |(i, _)| i)
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.byte(self.col), text);
        self.col += text.chars().count();
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// A file as (line, line ending) pairs, so writing it back keeps `\n` vs `\r\n` exactly.
fn read(path: &str) -> Result<Vec<(String, String)>> {
    let content = fs::read_to_string(path).with_context(|| format!("couldn't read {path}"))?;
    Ok(content
        .split_inclusive('\n')
        .map(|line| {
            let body = line.trim_end_matches('\n').trim_end_matches('\r');
            (body.to_string(), line[body.len()..].to_string())
        })
        .collect())
}

/// Re-reads the file right before changing it, so edits made elsewhere in the meantime survive.
fn modify(path: &str, change: impl FnOnce(&mut Vec<(String, String)>) -> Result<()>) -> Result<()> {
    let mut lines = read(path)?;
    change(&mut lines)?;
    let content: String = lines.iter().flat_map(|(line, ending)| [line.as_str(), ending.as_str()]).collect();
    fs::write(path, content).with_context(|| format!("couldn't write {path}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(content: &str) -> String {
        let path = std::env::temp_dir().join(format!("tg-edit-{}-{}", std::process::id(), content.len()));
        fs::write(&path, content).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn edits_keep_tabs_and_line_endings() {
        let path = temp("one\r\n\tfn two() {}\r\nthree");
        let mut editor = Editor::open(&path, 2, None).unwrap();
        assert_eq!(editor.col, 1);
        editor.insert("pub ");
        editor.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\r\n\tpub fn two() {}\r\nthree");

        let editor = Editor::open(&path, 3, Some(2)).unwrap();
        assert_eq!(editor.split().unwrap(), 0);
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\r\n\tpub fn two() {}\r\nth\nree");

        let editor = Editor::open(&path, 4, Some(0)).unwrap();
        assert_eq!(editor.join_up().unwrap(), 2);
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\r\n\tpub fn two() {}\r\nthree");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn moves_and_deletes_by_word() {
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        let mut editor = Editor { path: String::new(), line: 1, text: "let x = foo_bar(1);".into(), original: String::new(), col: 19 };
        editor.on_key(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(editor.col, 16);
        editor.on_key(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(editor.col, 8);
        editor.on_key(key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(editor.col, 15);
        editor.on_key(key(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!((editor.text.as_str(), editor.col), ("let x = (1);", 8));
        editor.on_key(key(KeyCode::Right, KeyModifiers::SUPER));
        assert_eq!(editor.col, 12);
        editor.on_key(key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(editor.col, 0);
    }
}
