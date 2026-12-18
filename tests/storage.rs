use laravel::mail::{self, Attachment, Message};
use laravel::testing::prelude::*;
use mailbox_for_laravel_rust::{Inbox, MailboxProvider};

fn create() -> Application {
    let dir = tempfile::tempdir().unwrap();
    let inbox = Inbox::new(dir.path().join("inbox.sqlite"));
    let sink = inbox.clone();
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_env("MAIL_MAILER", "mailbox")
        .with_providers(move |providers| {
            providers.add(MailboxProvider::new(move |c| {
                let sink = sink.clone();
                async move { sink.put(c).await }
            }));
        })
        .with_services(move |app| {
            app.instance(dir);
            app.instance(inbox);
        })
        .create()
}

#[laravel::test(app=create)]
async fn atomic_capture(app: Application) -> laravel::Result<()> {
    let dir = app.resolve::<tempfile::TempDir>().await;
    let db = Inbox::new(dir.path().join("inbox.sqlite"));
    mail::send(
        Message::new()
            .subject("plain")
            .text("hello")
            .to("user@example.test")
            .bcc("audit@example.test")
            .attach(Attachment::from_bytes(b"hello".to_vec(), "a.txt"))
            .attach(Attachment::from_bytes(b"world".to_vec(), "b.txt")),
    )
    .await?;
    let mut original = db.messages().await?.pop().unwrap();
    assert_eq!(original.bcc[0].email(), "audit@example.test");
    assert_eq!(original.attachments[1].data, b"world");
    let (a, b) = tokio::join!(db.put(original.clone()), db.put(original.clone()));
    a?;
    b?;
    assert_eq!(db.messages().await?.len(), 1);
    let conn = rusqlite::Connection::open(dir.path().join("inbox.sqlite"))?;
    conn.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON attachments WHEN NEW.filename='b.txt' BEGIN SELECT RAISE(ABORT,'disk failure'); END;")?;
    original.subject = "lost".into();
    assert!(db.put(original.clone()).await.is_err());
    let row = db.messages().await?.pop().unwrap();
    assert_eq!(row.subject, "plain");
    assert_eq!(row.attachments.len(), 2);
    original.attachments.clear();
    db.put(original).await?;
    assert!(db.messages().await?[0].attachments.is_empty());
    Ok(())
}
