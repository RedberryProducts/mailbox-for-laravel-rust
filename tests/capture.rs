use laravel::mail::{self, Attachment, Message};
use laravel::testing::prelude::*;
use mailbox_for_laravel_rust::{Capture, MailboxProvider};
use std::sync::Mutex;

#[derive(Default)]
struct Recorder(Mutex<Vec<Capture>>);

fn create() -> Application {
    let recorder = std::sync::Arc::new(Recorder::default());
    let sink = recorder.clone();
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("APP_ENV", "testing"), ("MAIL_MAILER", "mailbox")])
        .with_providers(move |providers| {
            providers.add(MailboxProvider::new(move |capture: Capture| {
                let sink = sink.clone();
                async move {
                    if capture.subject == "Fail" {
                        return Err(laravel::Error::msg("capture failed"));
                    }
                    sink.0.lock().unwrap().push(capture);
                    Ok(())
                }
            }));
        })
        .with_services(move |app| {
            app.instance_as(recorder);
        })
        .create()
}

fn order() -> Message {
    Message::new()
        .from("shop@example.test")
        .to("buyer@example.test")
        .bcc("audit@example.test")
        .subject("Order #42")
        .html(r#"<p>Order #42</p><img src="cid:logo">"#)
        .text("Order #42")
        .attach(
            Attachment::from_bytes(b"invoice".to_vec(), "ანგარიში.pdf")
                .content_type("application/pdf"),
        )
        .embed(
            "logo",
            Attachment::from_bytes(b"logo".to_vec(), "logo.png").content_type("image/png"),
        )
}

#[laravel::test(app = create)]
async fn capture_rendered_order(app: Application) -> laravel::Result<()> {
    mail::send(order()).await?;
    mail::mailer("log").send(order()).await?;
    let recorder = app.resolve::<Recorder>().await;
    let messages = recorder.0.lock().unwrap();
    assert_eq!(messages.len(), 1);
    let c = &messages[0];
    assert!(!c.id.is_empty());
    assert_eq!(c.from.email(), "shop@example.test");
    assert_eq!(c.to[0].email(), "buyer@example.test");
    assert_eq!(c.bcc[0].email(), "audit@example.test");
    assert_eq!(c.subject, "Order #42");
    assert_eq!(c.text.as_deref(), Some("Order #42"));
    assert!(c.html.as_ref().unwrap().contains("cid:logo"));
    assert_eq!(c.attachments.len(), 2);
    assert!(
        c.attachments
            .iter()
            .any(|a| a.name == "ანგარიში.pdf" && a.content_type == "application/pdf")
    );
    let mime = String::from_utf8_lossy(&c.raw).to_ascii_lowercase();
    assert!(mime.contains("content-id: <logo>"));
    assert!(!mime.contains("audit@example.test"));
    Ok(())
}

#[laravel::test(app = create)]
async fn rejects_urls_and_propagates_sink_errors(app: Application) -> laravel::Result<()> {
    let failure = mail::send(order().subject("Fail")).await.unwrap_err();
    assert!(format!("{failure:?}").contains("capture failed"));
    let remote = order().attach(Attachment::from_url("https://example.invalid/a.pdf"));
    let failure = mail::send(remote).await.unwrap_err();
    assert!(format!("{failure:?}").contains("URL attachments"));
    assert!(app.resolve::<Recorder>().await.0.lock().unwrap().is_empty());
    Ok(())
}
