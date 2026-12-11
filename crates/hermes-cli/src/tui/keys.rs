//! Key handling (upstream Ink `useInputHandlers.ts`, `prompts.tsx`): pure state transitions that
//! return an [`Effect`] for the I/O loop.

use super::composer::Composer;
use super::state::{App, Prompt};
use crate::history::FileHistory;
use crate::slash::{self, Completion};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Something the loop must do with the owner or the terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Plain prompt text.
    Submit(String),
    /// A `/command` line.
    Slash(String),
    Interrupt,
    /// `approval.respond` / `clarify.respond`; `steer` first for "tell Hermes what to do instead".
    Respond {
        kind: &'static str,
        prompt_id: String,
        answer: String,
        steer: Option<String>,
    },
    OpenSessions,
    Resume(String),
    OpenEditor,
    Redraw,
    Quit,
}

/// Composer, history and completion state.
pub struct Input {
    pub composer: Composer,
    pub completions: Vec<Completion>,
    pub comp_idx: usize,
    pub history: FileHistory,
    pub skills: Vec<String>,
    hist_idx: Option<usize>,
    draft: String,
    dismissed: bool,
}

impl Input {
    pub fn new(history: FileHistory, skills: Vec<String>) -> Self {
        Input {
            composer: Composer::default(),
            completions: Vec::new(),
            comp_idx: 0,
            history,
            skills,
            hist_idx: None,
            draft: String::new(),
            dismissed: false,
        }
    }

    /// Recompute the slash completion popup for the current line.
    pub fn refresh(&mut self) {
        let t = &self.composer.text;
        self.completions = if self.dismissed
            || !t.starts_with('/')
            || t.contains('\n')
            || self.composer.cursor != t.len()
        {
            Vec::new()
        } else {
            let mut c = slash::complete(t, &self.skills);
            if c.len() == 1 && apply(t, &c[0]) == *t {
                c.clear();
            }
            c
        };
        self.comp_idx = self.comp_idx.min(self.completions.len().saturating_sub(1));
    }

    fn edited(&mut self) {
        self.dismissed = false;
        self.hist_idx = None;
        self.comp_idx = 0;
        self.refresh();
    }

    fn history_prev(&mut self) {
        let h = self.history.entries();
        if h.is_empty() {
            return;
        }
        let idx = match self.hist_idx {
            None => {
                self.draft = self.composer.text.clone();
                h.len() - 1
            }
            Some(0) => return,
            Some(i) => i - 1,
        };
        self.hist_idx = Some(idx);
        self.composer.set(h[idx].clone());
        self.completions.clear();
    }

    fn history_next(&mut self) {
        let Some(i) = self.hist_idx else { return };
        let h = self.history.entries();
        if i + 1 < h.len() {
            self.hist_idx = Some(i + 1);
            self.composer.set(h[i + 1].clone());
        } else {
            self.hist_idx = None;
            let d = std::mem::take(&mut self.draft);
            self.composer.set(d);
        }
        self.completions.clear();
    }
}

/// `applyCompletion`: replace `line[replace_from..]`.
pub fn apply(line: &str, c: &Completion) -> String {
    let from = c.replace_from.min(line.len());
    format!("{}{}", &line[..from], c.text)
}

fn ctrl(k: &KeyEvent, ch: char) -> bool {
    k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char(ch)
}

fn plain_char(k: &KeyEvent) -> Option<char> {
    match k.code {
        KeyCode::Char(c)
            if !k
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    }
}

/// Backspace / printable char into a one-line text field; `true` when it was one of those.
fn edit_field(buf: &mut String, k: &KeyEvent) -> bool {
    if k.code == KeyCode::Backspace {
        buf.pop();
    } else if let Some(c) = plain_char(k) {
        buf.push(c);
    } else {
        return false;
    }
    true
}

/// Scroll the transcript by `delta` lines (positive = towards older output).
pub fn scroll(app: &mut App, delta: isize) {
    let max = app.max_scroll.get();
    app.scroll = app.scroll.saturating_add_signed(delta).min(max);
}

/// Handle one key. `page` is the transcript viewport height.
pub fn handle_key(app: &mut App, input: &mut Input, k: KeyEvent, page: usize) -> Option<Effect> {
    if k.kind == KeyEventKind::Release {
        return None;
    }
    let shift = k.modifiers.contains(KeyModifiers::SHIFT);
    let half = (page / 2).max(4) as isize;
    let delta = match k.code {
        KeyCode::PageUp => half,
        KeyCode::PageDown => -half,
        KeyCode::Up if shift => 1,
        KeyCode::Down if shift => -1,
        _ => 0,
    };
    if delta != 0 {
        scroll(app, delta);
        return None;
    }
    if app.sessions.is_some() {
        return sessions_key(app, k);
    }
    if !app.prompts.is_empty() {
        return prompt_key(app, k);
    }
    composer_key(app, input, k)
}

fn sessions_key(app: &mut App, k: KeyEvent) -> Option<Effect> {
    let s = app.sessions.as_mut()?;
    if k.code == KeyCode::Esc || ctrl(&k, 'c') {
        app.sessions = None;
        return None;
    }
    let n = s.visible().len();
    match k.code {
        KeyCode::Up => s.selected = s.selected.saturating_sub(1),
        KeyCode::Down => s.selected = (s.selected + 1).min(n.saturating_sub(1)),
        KeyCode::Enter => {
            let id = s.visible().get(s.selected).map(|r| r.id.clone());
            app.sessions = None;
            return id.map(Effect::Resume);
        }
        _ => {
            if edit_field(&mut s.query, &k) {
                s.selected = 0;
            }
        }
    }
    None
}

fn prompt_key(app: &mut App, k: KeyEvent) -> Option<Effect> {
    if k.code == KeyCode::Tab && app.prompts.len() > 1 {
        app.prompts.rotate_left(1);
        return None;
    }
    match app.prompts.first_mut()? {
        Prompt::Approval(a) => {
            let respond = |a: &super::state::Approval, answer: &str, steer: Option<String>| {
                Some(Effect::Respond {
                    kind: "approval",
                    prompt_id: a.prompt_id.clone(),
                    answer: answer.into(),
                    steer,
                })
            };
            if let Some(buf) = a.telling.as_mut() {
                match k.code {
                    KeyCode::Esc => a.telling = None,
                    KeyCode::Enter => {
                        let t = buf.trim().to_string();
                        if t.is_empty() {
                            a.telling = None;
                        } else {
                            return respond(a, "deny", Some(t));
                        }
                    }
                    _ => {
                        edit_field(buf, &k);
                    }
                }
                return None;
            }
            if k.code == KeyCode::Esc || ctrl(&k, 'c') {
                return respond(a, "deny", None);
            }
            let choose = |a: &mut super::state::Approval, i: usize| {
                let choice = a.rows[i];
                if choice == "tell" {
                    a.selected = i;
                    a.telling = Some(String::new());
                    None
                } else {
                    respond(a, choice, None)
                }
            };
            match k.code {
                KeyCode::Enter => return choose(a, a.selected),
                KeyCode::Up => a.selected = a.selected.saturating_sub(1),
                KeyCode::Down => a.selected = (a.selected + 1).min(a.rows.len() - 1),
                KeyCode::Char('v' | 'V') => a.page += 1,
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let n = c.to_digit(10).unwrap_or(0) as usize;
                    if (1..=a.rows.len()).contains(&n) {
                        return choose(a, n - 1);
                    }
                }
                _ => {}
            }
            None
        }
        Prompt::Clarify(q) => {
            let answer = |q: &super::state::Clarify, v: String| {
                Some(Effect::Respond {
                    kind: "clarify",
                    prompt_id: q.prompt_id.clone(),
                    answer: v,
                    steer: None,
                })
            };
            // `lockPicked`: picked choices + extras as a JSON list, "" when nothing.
            let lock_picked = |q: &super::state::Clarify, extra: Option<String>| {
                let mut v = q.picked.clone();
                v.extend(
                    extra
                        .map(|e| e.trim().to_string())
                        .filter(|e| !e.is_empty()),
                );
                answer(
                    q,
                    if v.is_empty() {
                        String::new()
                    } else {
                        serde_json::to_string(&v).unwrap_or_default()
                    },
                )
            };
            if k.code == KeyCode::Esc {
                if q.typing.is_some() {
                    q.typing = None;
                    return None;
                }
                return answer(q, String::new());
            }
            if ctrl(&k, 'c') {
                return answer(q, String::new());
            }
            if let Some(buf) = q.typing.as_mut() {
                if k.code != KeyCode::Enter {
                    edit_field(buf, &k);
                    return None;
                }
                let v = buf.clone();
                return if q.multi {
                    lock_picked(q, Some(v))
                } else {
                    answer(q, v)
                };
            }
            if q.choices.is_empty() {
                // Open-ended question: any key starts typing.
                q.typing = Some(plain_char(&k).map(String::from).unwrap_or_default());
                return None;
            }
            let n = q.choices.len();
            match k.code {
                KeyCode::Up => q.selected = q.selected.saturating_sub(1),
                KeyCode::Down => q.selected = (q.selected + 1).min(n),
                KeyCode::Enter => {
                    if q.selected == n {
                        q.typing = Some(String::new());
                    } else if q.multi {
                        let extra = q.picked.is_empty().then(|| q.choices[q.selected].clone());
                        return lock_picked(q, extra);
                    } else {
                        return answer(q, q.choices[q.selected].clone());
                    }
                }
                KeyCode::Char(' ') if q.multi && q.selected < n => {
                    toggle(&mut q.picked, &q.choices[q.selected]);
                }
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let d = c.to_digit(10).unwrap_or(0) as usize;
                    if (1..=n).contains(&d) {
                        if q.multi {
                            let choice = q.choices[d - 1].clone();
                            toggle(&mut q.picked, &choice);
                        } else {
                            return answer(q, q.choices[d - 1].clone());
                        }
                    }
                }
                _ => {}
            }
            None
        }
    }
}

fn toggle(picked: &mut Vec<String>, choice: &str) {
    match picked.iter().position(|p| p == choice) {
        Some(i) => {
            picked.remove(i);
        }
        None => picked.push(choice.to_string()),
    }
}

fn composer_key(app: &mut App, input: &mut Input, k: KeyEvent) -> Option<Effect> {
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    let c = &mut input.composer;
    if ctrl(&k, 'c') {
        if !c.is_empty() {
            c.clear();
            input.edited();
            return None;
        }
        return Some(if app.running {
            Effect::Interrupt
        } else {
            Effect::Quit
        });
    }
    if ctrl(&k, 'd') {
        if c.is_empty() {
            return Some(Effect::Quit);
        }
        c.delete();
        input.edited();
        return None;
    }
    if ctrl(&k, 'l') {
        return Some(Effect::Redraw);
    }
    if ctrl(&k, 'x') {
        return Some(Effect::OpenSessions);
    }
    if ctrl(&k, 'g') || (alt && k.code == KeyCode::Char('g')) {
        return Some(Effect::OpenEditor);
    }
    if ctrl(&k, 'r') || k.code == KeyCode::F(7) {
        app.show_dock = !app.show_dock;
        return None;
    }
    let newline = (k.code == KeyCode::Enter
        && k.modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT))
        || ctrl(&k, 'j');
    if newline {
        c.insert("\n");
        input.edited();
        return None;
    }
    match k.code {
        KeyCode::Enter => {
            if c.text.ends_with('\\') && c.cursor == c.text.len() {
                c.text.pop();
                c.cursor -= 1;
                c.insert("\n");
                input.edited();
                return None;
            }
            if c.text.trim().is_empty() {
                return None;
            }
            let text = c.take();
            input.history.push(&text);
            input.edited();
            app.scroll = 0;
            return Some(if text.starts_with('/') {
                Effect::Slash(text)
            } else {
                Effect::Submit(text)
            });
        }
        KeyCode::Tab => {
            if let Some(sel) = input.completions.get(input.comp_idx) {
                let t = apply(&c.text, sel);
                c.set(t);
                input.comp_idx = 0;
                input.refresh();
            }
            return None;
        }
        // Shift+Tab flips yolo without spending a turn (upstream `config.set yolo`; here the
        // shared `/yolo` handler).
        KeyCode::BackTab if input.completions.is_empty() => {
            return Some(Effect::Slash("/yolo".into()));
        }
        // ponytail: Esc Esc transcript rewind is not bound; `/rewind` covers it.
        KeyCode::Esc => {
            input.dismissed = true;
            input.completions.clear();
            return None;
        }
        KeyCode::Up if !input.completions.is_empty() && input.hist_idx.is_none() => {
            let n = input.completions.len();
            input.comp_idx = (input.comp_idx + n - 1) % n;
            return None;
        }
        KeyCode::Down if !input.completions.is_empty() && input.hist_idx.is_none() => {
            input.comp_idx = (input.comp_idx + 1) % input.completions.len();
            return None;
        }
        KeyCode::Up => {
            if !c.up() {
                input.history_prev();
            }
            return None;
        }
        KeyCode::Down => {
            if input.hist_idx.is_some() || !c.down() {
                input.history_next();
            }
            return None;
        }
        KeyCode::Left if alt || k.modifiers.contains(KeyModifiers::CONTROL) => c.word_left(),
        KeyCode::Right if alt || k.modifiers.contains(KeyModifiers::CONTROL) => c.word_right(),
        KeyCode::Left => c.left(),
        KeyCode::Right => c.right(),
        KeyCode::Home => c.home(),
        KeyCode::End => c.end(),
        KeyCode::Backspace if alt => c.delete_word(),
        KeyCode::Backspace => c.backspace(),
        KeyCode::Delete => c.delete(),
        KeyCode::Char('a') if ctrl(&k, 'a') => c.home(),
        KeyCode::Char('e') if ctrl(&k, 'e') => c.end(),
        KeyCode::Char('u') if ctrl(&k, 'u') => c.kill_to_start(),
        KeyCode::Char('k') if ctrl(&k, 'k') => c.kill_to_end(),
        KeyCode::Char('w') if ctrl(&k, 'w') => c.delete_word(),
        KeyCode::Char('b') if alt => c.word_left(),
        KeyCode::Char('f') if alt => c.word_right(),
        _ => {
            let ch = plain_char(&k)?;
            let mut b = [0u8; 4];
            c.insert(ch.encode_utf8(&mut b));
        }
    }
    input.edited();
    None
}

/// Bracketed paste: into the active text field.
// ponytail: large pastes are inserted verbatim (upstream collapses them to a file placeholder).
pub fn handle_paste(app: &mut App, input: &mut Input, text: &str) {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    if let Some(s) = app.sessions.as_mut() {
        s.query.push_str(text.lines().next().unwrap_or(""));
        return;
    }
    match app.prompts.first_mut() {
        Some(Prompt::Approval(a)) => {
            if let Some(b) = a.telling.as_mut() {
                b.push_str(&text);
            }
        }
        Some(Prompt::Clarify(q)) => q.typing.get_or_insert_with(String::new).push_str(&text),
        None => {
            input.composer.insert(&text);
            input.edited();
        }
    }
}
