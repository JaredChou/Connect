//! Local, opt-in host chat. The game retains the desktop focus and the
//! remote input stream. The preedit and its suggestions are drawn on the
//! same capture-excluded HWND as the conversation, never a system popup.
use super::*;
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    collections::VecDeque,
    ffi::c_void,
    sync::{Arc, Mutex},
};
#[path = "host_keys.rs"]
mod local;
#[cfg(test)]
pub(super) use local::test_press;

pub(super) const LOCAL_EDIT: u32 = WM_APP + 31;
pub(super) const LOOKUP_DONE: u32 = WM_APP + 32;
pub(super) const PAGE: usize = 4;
const LIMIT: usize = 48;
const SLOTS: usize = PAGE * 4;

pub(super) fn game_window() -> HWND {
    let window = unsafe { GetForegroundWindow() };
    // The off-screen test desktop doesn't have an interactive foreground.
    // Only in tests, use its explicitly activated local game stand-in.
    #[cfg(test)]
    if window.is_null() {
        return unsafe { GetActiveWindow() };
    }
    window
}

unsafe extern "C" {
    fn cv_pinyin_open() -> *mut c_void;
    fn cv_pinyin_close(handle: *mut c_void);
    fn cv_pinyin_lookup(
        handle: *mut c_void,
        input: *const u16,
        len: u32,
        out: *mut u16,
        stride: u32,
        capacity: u32,
    ) -> u32;
}
struct Dictionary(*mut c_void);
impl Dictionary {
    fn open() -> Self {
        Self(unsafe { cv_pinyin_open() })
    }
    fn lookup(&self, text: &str) -> Vec<String> {
        const WORD: usize = 64;
        let mut out = [[0u16; WORD]; SLOTS];
        if self.0.is_null() || text.is_empty() || text.len() > LIMIT || !text.is_ascii() {
            return vec![];
        }
        let input: Vec<_> = text.encode_utf16().collect();
        let n = unsafe {
            cv_pinyin_lookup(
                self.0,
                input.as_ptr(),
                input.len() as u32,
                out.as_mut_ptr().cast(),
                WORD as u32,
                SLOTS as u32,
            )
        };
        out.iter()
            .take(n as usize)
            .filter_map(|chars| {
                let end = chars.iter().position(|&c| c == 0)?;
                String::from_utf16(&chars[..end]).ok()
            })
            .filter(|w| !w.is_empty())
            .collect()
    }
}
impl Drop for Dictionary {
    fn drop(&mut self) {
        unsafe { cv_pinyin_close(self.0) }
    }
}
// Mailboxes have one replaceable entry. Looking up a long phrase can't
// block a keystroke, enqueue an unbounded backlog, or post any text in a
// window message. Closing the panel discards both mailboxes.
type Slot<T> = Arc<Mutex<Option<T>>>;
struct Lookup {
    signal: Sender<()>,
    request: Slot<String>,
    ready: Slot<(String, Vec<String>)>,
}
impl Lookup {
    fn new(hwnd: HWND) -> Option<Self> {
        let (signal, rx) = bounded(1);
        let request: Slot<String> = Default::default();
        let ready: Slot<(String, Vec<String>)> = Default::default();
        let (input, result, id) = (request.clone(), ready.clone(), hwnd as isize);
        std::thread::Builder::new()
            .name("Connect Pinyin".into())
            .spawn(move || {
                let dictionary = Dictionary::open();
                while rx.recv().is_ok() {
                    let Some(spelling) = input.lock().unwrap().take() else {
                        continue;
                    };
                    let candidates = dictionary.lookup(&spelling);
                    if Arc::strong_count(&result) == 1 {
                        break;
                    }
                    *result.lock().unwrap() = Some((spelling, candidates));
                    unsafe {
                        PostMessageW(id as HWND, LOOKUP_DONE, 0, 0);
                    }
                }
            })
            .ok()?;
        Some(Self {
            signal,
            request,
            ready,
        })
    }
    fn request(&self, spelling: &str) -> bool {
        *self.request.lock().unwrap() = Some(spelling.to_owned());
        !matches!(
            self.signal.try_send(()),
            Err(crossbeam_channel::TrySendError::Disconnected(_))
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    Char(char),
    Space,
    Enter,
    Back,
    Del,
    Left,
    Right,
    Home,
    End,
    Prev,
    Next,
    Escape,
    Disconnect,
    Toggle,
    Select(usize),
    SelectAll,
    Paste,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    Update,
    Lookup,
    Wait,
    Send,
    Close,
}
#[derive(Default)]
pub(crate) struct Draft {
    pub text: String,
    pub caret: usize, // UTF-8 boundary
    pub spelling: String,
    pub words: Vec<String>,
    pub page: usize,
    pub english: bool,
    pub selected: bool,
    pub paused: bool,
    pub pending: bool,
    delayed: VecDeque<Key>,
}
impl Draft {
    pub(super) fn writing(&self) -> bool {
        !self.text.is_empty() || !self.spelling.is_empty()
    }
    fn cancel(&mut self) {
        self.spelling.clear();
        self.words.clear();
        self.page = 0;
        self.pending = false;
    }
    fn replace_selection(&mut self) -> bool {
        if !std::mem::take(&mut self.selected) {
            return false;
        }
        self.text.clear();
        self.caret = 0;
        true
    }
    fn insert(&mut self, s: &str) {
        self.replace_selection();
        let left = MAX_MESSAGE.saturating_sub(self.text.chars().count());
        let n = s.char_indices().nth(left).map_or(s.len(), |(n, _)| n);
        self.text.insert_str(self.caret, &s[..n]);
        self.caret += n;
    }
    fn commit(&mut self, index: usize) {
        let item = self
            .words
            .get(self.page + index)
            .unwrap_or(&self.spelling)
            .clone();
        self.cancel();
        self.insert(&item);
    }
    pub(super) fn dismiss(&mut self) {
        // Keep the draft for this session but never replay a deferred
        // Enter after the panel has closed or another client has connected.
        self.delayed.clear();
        self.paused = false;
        self.pending = false;
        self.selected = false;
    }
    fn lookup(&mut self) -> Effect {
        self.page = 0;
        self.words.clear();
        self.pending = !self.spelling.is_empty();
        if self.pending {
            Effect::Lookup
        } else {
            Effect::Update
        }
    }
    fn answer(&mut self, spelling: &str, words: Vec<String>) -> bool {
        if !self.pending || spelling != self.spelling {
            return false;
        }
        self.words = words;
        self.page = 0;
        self.pending = false;
        true
    }
    fn apply(&mut self, key: Key) -> Effect {
        use Key::*;
        let composing = !self.spelling.is_empty();
        let letter = matches!(key, Char('a'..='z')) && !self.english;
        if key == Escape {
            self.delayed.clear();
            if composing {
                self.cancel();
                return Effect::Update;
            }
            return Effect::Close;
        }
        if self.pending && !(self.delayed.is_empty() && (letter || key == Back)) {
            if self.delayed.len() < 64 {
                self.delayed.push_back(key);
            }
            return Effect::Wait;
        }
        match key {
            Toggle => {
                if composing {
                    self.commit(0)
                }
                self.english = !self.english;
            }
            Enter if !composing => return Effect::Send,
            Enter | Space if composing => self.commit(0),
            Select(i) if composing && i < PAGE && self.page + i < self.words.len() => {
                self.commit(i)
            }
            Char(d @ '1'..='4') if composing => {
                let index = d as usize - '1' as usize;
                if self.page + index < self.words.len() {
                    self.commit(index);
                }
            }
            Prev | Left | Char('-') if composing => self.page = self.page.saturating_sub(PAGE),
            Next | Right | Char('=') if composing => {
                if self.page + PAGE < self.words.len() {
                    self.page += PAGE;
                }
            }
            Char(c) if letter || (composing && c == '\'') => {
                if self.spelling.len() < LIMIT {
                    self.spelling.push(c);
                    return self.lookup();
                }
            }
            Char(c) => {
                if composing {
                    self.commit(0);
                }
                let c = if self.english {
                    c
                } else {
                    match c {
                        ',' => '，',
                        '.' => '。',
                        '?' => '？',
                        '!' => '！',
                        ';' => '；',
                        ':' => '：',
                        _ => c,
                    }
                };
                self.insert(c.encode_utf8(&mut [0; 4]));
            }
            Space => self.insert(" "),
            Back if composing => {
                self.spelling.pop();
                return self.lookup();
            }
            Back | Del if self.replace_selection() => {}
            Back if self.caret > 0 => {
                let prev = self.text[..self.caret]
                    .char_indices()
                    .next_back()
                    .unwrap()
                    .0;
                self.text.drain(prev..self.caret);
                self.caret = prev;
            }
            Del if self.caret < self.text.len() => {
                self.text.remove(self.caret);
            }
            SelectAll => {
                self.cancel();
                self.selected = !self.text.is_empty();
            }
            Left | Right | Home | End => {
                self.selected = false;
                self.caret = match key {
                    Home => 0,
                    End => self.text.len(),
                    Left => self.text[..self.caret]
                        .char_indices()
                        .next_back()
                        .map_or(0, |(n, _)| n),
                    _ => {
                        self.caret
                            + self.text[self.caret..]
                                .chars()
                                .next()
                                .map_or(0, char::len_utf8)
                    }
                }
            }
            _ => {}
        }
        Effect::Update
    }
}

pub(super) struct HostEdit {
    scope: local::Scope,
    keys: Receiver<Key>,
    lookup: Option<Lookup>,
}
impl HostEdit {
    pub(super) fn open(root: HWND, chat: HWND, anchor: HWND) -> Result<Self> {
        let (tx, keys) = bounded(64);
        Ok(Self {
            scope: local::Scope::open(root, chat, anchor, tx)?,
            keys,
            lookup: None,
        })
    }
}
impl Ui {
    pub(super) fn sync_host_edit(&mut self) {
        let Some(edit) = &mut self.host_edit else {
            return;
        };
        let paused = !edit.scope.current();
        if self.view.chat.draft.paused != paused {
            self.view.chat.draft.paused = paused;
            if paused {
                self.view.chat.draft.delayed.clear();
                self.stop_typing();
            }
            invalidate(self.windows.chat);
        }
    }
    pub(super) fn close_host_edit(&mut self) {
        self.host_edit = None;
        self.view.chat.draft.dismiss();
    }
    pub(super) fn host_lookup(&mut self) {
        let Some(edit) = &mut self.host_edit else {
            return;
        };
        if edit.lookup.is_none() {
            edit.lookup = Lookup::new(self.windows.main);
        }
        let d = &mut self.view.chat.draft;
        if !edit.lookup.as_ref().is_some_and(|l| l.request(&d.spelling)) {
            d.pending = false;
        }
    }
    pub(super) fn host_key(&mut self, k: Key) {
        if !self.view.host()
            || !self.view.active()
            || !self.view.chat.chatting()
            || self
                .host_edit
                .as_ref()
                .is_none_or(|edit| !edit.scope.current())
        {
            return;
        }
        if k == Key::Disconnect {
            super::shortcut::claim_escape();
            self.popup(Popup::Disconnect);
            return;
        }
        let effect = self.view.chat.draft.apply(k);
        match effect {
            Effect::Lookup => self.host_lookup(),
            Effect::Wait => return,
            Effect::Close => {
                self.popup(Popup::Chat);
                return;
            }
            Effect::Send => {
                self.send_chat(super::actions::SendSource::Key {
                    enter: k == Key::Enter,
                    modifier: false,
                });
                return;
            }
            Effect::Update if k == Key::Paste => {
                if let Some(text) = local::paste(self.windows.main) {
                    let d = &mut self.view.chat.draft;
                    if !d.spelling.is_empty() {
                        d.commit(0);
                    }
                    d.insert(&text);
                }
            }
            Effect::Update => {}
        }
        self.edited(self.view.chat.draft.writing());
        invalidate(self.windows.chat);
    }
    pub(super) fn edit_message(&mut self, message: u32) {
        self.sync_host_edit();
        if message == LOCAL_EDIT {
            while let Some(k) = self
                .host_edit
                .as_ref()
                .and_then(|edit| edit.keys.try_recv().ok())
            {
                self.host_key(k);
            }
            return;
        }
        let Some((spelling, words)) = self
            .host_edit
            .as_ref()
            .and_then(|edit| edit.lookup.as_ref())
            .and_then(|l| l.ready.lock().unwrap().take())
        else {
            return;
        };
        if !self.view.chat.draft.answer(&spelling, words) {
            return;
        }
        while !self.view.chat.draft.pending {
            let Some(k) = self.view.chat.draft.delayed.pop_front() else {
                break;
            };
            self.host_key(k);
        }
        invalidate(self.windows.chat);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Key::*;
    #[test]
    fn replace_stale_lookups_and_cancel_delayed_send() {
        let mut d = Draft::default();
        for c in "nihao".chars() {
            assert_eq!(d.apply(Char(c)), Effect::Lookup);
        }
        assert_eq!(d.apply(Space), Effect::Wait);
        assert_eq!(d.apply(Enter), Effect::Wait);
        assert!(!d.answer("ni", vec!["你".into()]));
        assert_eq!(d.delayed.len(), 2);
        d.dismiss();
        assert!(!d.answer("nihao", vec!["你好".into()]));
        assert!(d.delayed.is_empty() && d.text.is_empty());
        assert_eq!(d.spelling, "nihao");
        assert_eq!(d.lookup(), Effect::Lookup);
        assert!(d.answer("nihao", vec!["你好".into()]));
        assert_eq!(d.apply(Enter), Effect::Update);
        assert_eq!(d.text, "你好");
        assert_eq!(d.apply(Enter), Effect::Send);
    }
    #[test]
    fn phrase_pages_shortcuts_and_no_dictionary() {
        let mut d = Draft::default();
        d.apply(Char('a'));
        assert!(
            d.answer(
                "a",
                ["啊", "阿", "吖", "嗄", "呵", "腌"]
                    .map(String::from)
                    .to_vec()
            )
        );
        d.apply(Char('='));
        d.apply(Char('2'));
        d.apply(Char(','));
        d.apply(Char('x'));
        assert!(d.answer("x", vec![]));
        d.apply(Toggle);
        d.apply(Char('g'));
        d.apply(Char('g'));
        assert_eq!(d.text, "腌，xgg");
        assert_eq!(d.apply(Escape), Effect::Close);
    }
    #[test]
    fn utf8_caret_deletion_and_paste_limits() {
        let mut d = Draft::default();
        d.insert("玩🎮游戏");
        d.apply(Home);
        d.apply(Right);
        d.apply(Del);
        d.apply(End);
        d.apply(Back);
        d.apply(Left);
        d.insert("个");
        assert_eq!(d.text, "玩个游");
        d.apply(SelectAll);
        d.insert(&"试".repeat(MAX_MESSAGE + 2));
        assert_eq!(d.caret, MAX_MESSAGE * 3);
        assert_eq!(d.text.chars().count(), MAX_MESSAGE);
        d.apply(SelectAll);
        d.apply(Back);
        assert!(!d.writing());
        assert_eq!(d.caret, 0);
    }
}
