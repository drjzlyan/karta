//! Channel-neutral messaging from tools back to the human.
//!
//! Every turn knows its [`Origin`]: which agent, which channel, which chat.
//! Tools like `show_preview` and `request_secret` use a [`Notifier`] to post
//! into that same chat without knowing anything about Telegram.

use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Origin {
    /// "telegram", "cli", ...
    pub channel: String,
    /// Agent that is handling the turn.
    pub agent: String,
    /// Channel-specific chat id (Telegram chat id as a string).
    pub chat: String,
}

impl Origin {
    pub fn new(channel: impl Into<String>, agent: impl Into<String>, chat: impl Into<String>) -> Self {
        Self { channel: channel.into(), agent: agent.into(), chat: chat.into() }
    }

    /// Conversation key used for history.
    pub fn key(&self) -> String {
        format!("{}:{}", self.channel, self.chat)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Button {
    /// Opens a URL. May carry one-time tokens, so it only ever goes to the channel.
    Url { label: String, url: String },
    /// Sends `data` back to the channel's callback handler.
    Callback { label: String, data: String },
}

#[derive(Debug, Clone, Default)]
pub struct Notice {
    pub text: String,
    /// Rows of buttons.
    pub buttons: Vec<Vec<Button>>,
    /// Optional PNG/JPEG shown with the text (e.g. a preview screenshot).
    pub photo: Option<Vec<u8>>,
}

#[async_trait]
pub trait Notifier: Send + Sync {
    async fn notify(&self, origin: &Origin, notice: Notice) -> anyhow::Result<()>;

    /// Like `notify`, and says whether the photo arrived too.
    async fn show(&self, origin: &Origin, notice: Notice) -> anyhow::Result<bool> {
        let photo = notice.photo.is_some();
        self.notify(origin, notice).await.map(|()| photo)
    }
}

/// Prints notices to stderr (used by `karta chat` and tests).
pub struct StderrNotifier;

#[async_trait]
impl Notifier for StderrNotifier {
    async fn notify(&self, _origin: &Origin, n: Notice) -> anyhow::Result<()> {
        eprintln!("\n📣 {}", n.text);
        for row in n.buttons {
            for b in row {
                match b {
                    Button::Url { label, url } => eprintln!("   [{label}] {url}"),
                    Button::Callback { label, .. } => eprintln!("   [{label}]"),
                }
            }
        }
        if n.photo.is_some() {
            eprintln!("   (screenshot attached)");
        }
        Ok(())
    }
}
