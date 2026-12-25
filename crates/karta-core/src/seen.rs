//! Web addresses an agent did not make up.
//!
//! An address can carry data: `evil.com/?d=<your notes>`. So a tool opens one
//! without a question only if it appeared, exactly, in what the owner typed, in
//! a search result or on a public page. Files, commands, teammates and memory
//! don't count: an agent could write an address there and read it back.
//!
//! Also whether a conversation contains outside text at all. That decides how
//! memories and scheduled tasks are labelled, and which facts can be forgotten.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use url::Url;

/// Per conversation; the oldest are forgotten first.
const MAX: usize = 5_000;

#[derive(Default)]
pub struct Seen(Mutex<HashMap<String, Arc<Mutex<Conversation>>>>);

#[derive(Default)]
struct Conversation {
    known: HashSet<String>,
    order: VecDeque<String>,
    /// Where outside text last came from.
    outside: Option<String>,
}

/// The part after `#` never leaves the browser.
fn plain(url: &Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    url.into()
}

impl Seen {
    fn at(&self, conversation: &str) -> Arc<Mutex<Conversation>> {
        self.0.lock().expect("not poisoned").entry(conversation.to_string()).or_default().clone()
    }

    fn find(&self, conversation: &str) -> Option<Arc<Mutex<Conversation>>> {
        self.0.lock().expect("not poisoned").get(conversation).cloned()
    }

    /// For one turn: the same conversation, but [`Seen::forget`] doesn't reach
    /// it, because a turn that is still running still has the old text.
    pub fn held(&self, conversation: &str) -> Arc<Seen> {
        let one = HashMap::from([(conversation.to_string(), self.at(conversation))]);
        Arc::new(Seen(Mutex::new(one)))
    }

    pub fn add(&self, conversation: &str, urls: impl IntoIterator<Item = Url>) {
        let c = self.at(conversation);
        let mut c = c.lock().expect("not poisoned");
        for url in urls.into_iter().filter(|u| matches!(u.scheme(), "http" | "https")) {
            let url = plain(&url);
            if c.known.insert(url.clone()) {
                c.order.push_back(url);
            }
            if c.order.len() > MAX {
                let old = c.order.pop_front().expect("not empty");
                c.known.remove(&old);
            }
        }
    }

    pub fn has(&self, conversation: &str, url: &Url) -> bool {
        self.find(conversation).is_some_and(|c| c.lock().expect("not poisoned").known.contains(&plain(url)))
    }

    /// Text that someone else wrote is in this conversation, until a reset.
    pub fn mark_outside(&self, conversation: &str, from: &str) {
        self.at(conversation).lock().expect("not poisoned").outside = Some(from.to_string());
    }

    pub fn outside(&self, conversation: &str) -> Option<String> {
        self.find(conversation)?.lock().expect("not poisoned").outside.clone()
    }

    pub fn forget(&self, conversation: &str) {
        self.0.lock().expect("not poisoned").remove(conversation);
    }
}

/// Addresses written out in a text. With `bare`, also ones without `https://`,
/// the way people type them.
pub fn urls_in(text: &str, bare: bool) -> Vec<Url> {
    let ends = |c: char| {
        c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`' | '|' | '\\' | '^' | '{' | '}')
    };
    let mut out = Vec::new();
    for word in text.split(ends) {
        let start = word.find("https://").or_else(|| word.find("http://"));
        let word = match start {
            Some(i) => &word[i..],
            None => word.trim_start_matches(['(', '[']),
        };
        // Sentences and Markdown links end in these. An address may too, so keep both.
        let short = word.trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '*', '_']);
        for w in [word, short] {
            if start.is_some() {
                out.extend(Url::parse(w));
            } else if bare && looks_like_a_site(w) {
                out.extend(Url::parse(&format!("https://{w}")));
                out.extend(Url::parse(&format!("http://{w}")));
            }
        }
    }
    out
}

fn looks_like_a_site(w: &str) -> bool {
    let host = w.split(['/', '?', '#', ':']).next().unwrap_or_default();
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() > 1
        && !w.contains('@')
        && labels.iter().all(|l| !l.is_empty() && l.chars().all(|c| c.is_alphanumeric() || c == '-'))
        && labels.last().is_some_and(|l| l.len() > 1 && !l.chars().any(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_address_counts() {
        let u = |s: &str| Url::parse(s).unwrap();
        let seen = Seen::default();
        seen.add(
            "a",
            urls_in("See https://example.com/a?b=1, and (http://x.org/y). Also News.site.com/today!", true),
        );
        for ok in [
            "https://example.com/a?b=1",
            "https://example.com/a?b=1#top",
            "http://x.org/y",
            "https://news.site.com/today",
        ] {
            assert!(seen.has("a", &u(ok)), "{ok}");
        }
        for no in ["https://example.com/a?b=2", "https://example.com/", "https://example.com/a?b=1&d=secret"]
        {
            assert!(!seen.has("a", &u(no)), "{no}");
        }
        assert!(!seen.has("b", &u("http://x.org/y")));
        seen.forget("a");
        assert!(!seen.has("a", &u("http://x.org/y")));
        assert!(urls_in("mail me@example.com about 1.5 or v2.0 at example.com", false).is_empty());
        assert_eq!(urls_in("mail me@example.com about 1.5", true), vec![]);
    }

    #[test]
    fn forgets_the_oldest() {
        let seen = Seen::default();
        let u = |i: usize| Url::parse(&format!("https://e.com/{i}")).unwrap();
        seen.add("a", (0..=MAX).map(u));
        assert!(!seen.has("a", &u(0)) && seen.has("a", &u(1)) && seen.has("a", &u(MAX)));
    }
}
