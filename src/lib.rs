//! Capture rendered Laravel mail without forwarding it.
use laravel::config::{Config, Env, mail::MailerConfig};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::mail::{Address, Email, SentMessage, Transport};
use std::sync::Arc;

pub mod dashboard;
mod storage;
pub use dashboard::Mailbox;
pub use storage::Inbox;

#[derive(Clone)]
pub struct Attachment {
    pub data: Vec<u8>,
    pub name: String,
    pub content_type: String,
    pub content_id: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Capture {
    pub id: String,
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub subject: String,
    pub html: Option<String>,
    pub text: Option<String>,
    pub headers: Vec<(String, String)>,
    pub tags: Vec<(String, String)>,
    #[serde(skip)]
    pub attachments: Vec<Attachment>,
    #[serde(skip)]
    pub raw: Vec<u8>,
}

pub struct MailboxProvider<F>(Arc<F>);
impl<F> MailboxProvider<F> {
    pub fn new(sink: F) -> Self {
        Self(Arc::new(sink))
    }
}

impl<F, Fut> ServiceProvider for MailboxProvider<F>
where
    F: Fn(Capture) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<()>> + Send + 'static,
{
    fn config(&self, config: &mut Config, _: &Env) {
        config
            .mail
            .add_mailer("mailbox", MailerConfig::custom("mailbox"));
    }
    fn register(&self, app: &mut Registrar) {
        let enabled = matches!(app.config().app.env.as_str(), "local" | "testing");
        let sink = self.0.clone();
        app.mail().extend("mailbox", move |_, _| {
            let sink = sink.clone();
            async move {
                if !enabled {
                    return Err(laravel::Error::msg(
                        "mailbox: capture is limited to local and testing environments",
                    ));
                }
                Ok(MailboxTransport(sink))
            }
        });
    }
}

struct MailboxTransport<F>(Arc<F>);
impl<F, Fut> Transport for MailboxTransport<F>
where
    F: Fn(Capture) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = laravel::Result<()>> + Send + 'static,
{
    async fn send(&self, email: &Email) -> laravel::Result<SentMessage> {
        // to_mime downloads remote attachments, so check every source first.
        if email.attachments().iter().any(|a| a.url().is_some()) {
            return Err(laravel::Error::msg("mailbox: URL attachments are disabled"));
        }
        let raw = email.to_mime().await?;
        // Laravel has already loaded all non-URL attachments into memory.
        let mut attachments = Vec::with_capacity(email.attachments().len());
        for a in email.attachments() {
            attachments.push(Attachment {
                name: a.file_name().to_owned(),
                content_type: a.mime_type().to_owned(),
                content_id: a.content_id().map(str::to_owned),
                data: a.bytes().await?.to_vec(),
            });
        }
        let capture = Capture {
            id: email.id().to_owned(),
            from: email.from().clone(),
            to: email.to().to_vec(),
            cc: email.cc().to_vec(),
            bcc: email.bcc().to_vec(),
            reply_to: email.reply_to().to_vec(),
            subject: email.subject().to_owned(),
            html: email.html().map(str::to_owned),
            text: email.text().map(str::to_owned),
            headers: email.headers().to_vec(),
            tags: email.tags().to_vec(),
            attachments,
            raw,
        };
        (self.0)(capture).await?;
        Ok(SentMessage::default())
    }
}
