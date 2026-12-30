//! Telegram's apps cut a long text into messages of up to 4,096 characters and
//! send them right after each other. An agent has to get them as one: else it
//! answers each piece, and the last, short one looks like something typed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use teloxide::types::ChatId;

/// Telegram's own limit, in UTF-16 units.
const FULL: usize = 4096;
/// The apps like to cut at a line or a space, so a piece can be a lot shorter.
const LONG: usize = 2_000;
/// So long after a long piece another one may still come.
pub(crate) const WAIT: Duration = Duration::from_millis(1_500);

#[derive(Debug, PartialEq)]
pub(crate) enum Next {
    /// All of it.
    Done(String),
    /// Wait for [`WAIT`], then [`Pastes::end`] with this number.
    More(u64),
}

struct Paste {
    text: String,
    /// The last piece was cut where Telegram has to, maybe within a word.
    full: bool,
    number: u64,
}

/// Unfinished texts, by chat.
#[derive(Clone, Default)]
pub(crate) struct Pastes(Arc<Mutex<(u64, HashMap<ChatId, Paste>)>>);

impl Pastes {
    /// The owner typed or pasted this.
    pub fn add(&self, chat: ChatId, piece: &str) -> Next {
        let mut state = self.0.lock().expect("lock");
        let (number, open) = &mut *state;
        let length = piece.encode_utf16().count();
        let text = match open.remove(&chat) {
            Some(p) if p.full => p.text + piece,
            Some(p) => format!("{}\n{piece}", p.text),
            None => piece.to_string(),
        };
        if length < LONG {
            return Next::Done(text);
        }
        *number += 1;
        open.insert(chat, Paste { text, full: length >= FULL, number: *number });
        Next::More(*number)
    }

    /// Nothing came after the piece with this number: all of the text. `None`
    /// if something did.
    pub fn end(&self, chat: ChatId, number: u64) -> Option<String> {
        let mut state = self.0.lock().expect("lock");
        state.1.get(&chat).filter(|p| p.number == number)?;
        state.1.remove(&chat).map(|p| p.text)
    }

    /// What there is so far. Something else came, or it isn't wanted any more.
    pub fn take(&self, chat: ChatId) -> Option<String> {
        self.0.lock().expect("lock").1.remove(&chat).map(|p| p.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: ChatId = ChatId(1);

    #[test]
    fn short_messages_do_not_wait() {
        let p = Pastes::default();
        assert_eq!(p.add(ME, "hello"), Next::Done("hello".into()));
        assert_eq!(p.add(ME, "again"), Next::Done("again".into()));
    }

    #[test]
    fn pieces_become_one_text() {
        let p = Pastes::default();
        let (cut, early) = ("a".repeat(FULL), "b".repeat(3_000));
        let Next::More(first) = p.add(ME, &cut) else { panic!() };
        // Another chat has nothing to do with it.
        assert_eq!(p.add(ChatId(2), "hi"), Next::Done("hi".into()));
        let Next::More(second) = p.add(ME, &early) else { panic!() };
        assert_eq!(p.end(ME, first), None, "more came");
        assert_eq!(p.add(ME, "end"), Next::Done(format!("{cut}{early}\nend")));
        assert_eq!(p.end(ME, second), None, "it is done");
    }

    #[test]
    fn a_long_message_by_itself_is_all_there_is() {
        let p = Pastes::default();
        // 2,048 emojis are as long as Telegram allows.
        let text = "🙂".repeat(FULL / 2);
        let Next::More(n) = p.add(ME, &text) else { panic!() };
        assert_eq!(p.end(ME, n), Some(text.clone()));
        assert_eq!(p.end(ME, n), None);
        p.add(ME, &text);
        assert_eq!(p.take(ME), Some(text));
        assert_eq!(p.add(ME, "new"), Next::Done("new".into()));
    }
}
