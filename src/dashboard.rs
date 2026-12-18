use super::{Capture, Inbox, MailboxProvider, MailboxTransport};
use laravel::config::{Config, Env, mail::MailerConfig};
use laravel::container::Registrar;
use laravel::foundation::ServiceProvider;
use laravel::mail::{self, Message, Transport};
use laravel::prelude::*;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::sync::{Arc, LazyLock};

/// Registers a persistent transport. Only local apps expose inbox routes.
pub struct Mailbox;

impl ServiceProvider for Mailbox {
    fn config(&self, config: &mut Config, env: &Env) {
        config
            .mail
            .add_mailer("mailbox", MailerConfig::custom("mailbox"));
        let default_path = if config.app.env.as_str() == "testing" {
            "app/mailbox/testing.sqlite"
        } else {
            "app/mailbox/inbox.sqlite"
        };
        let path = env
            .get::<String>("MAILBOX_DATABASE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| config.app.storage_path(default_path));
        config.set(Inbox::new(path));
    }

    fn register(&self, app: &mut Registrar) {
        let db = app.config().section::<Inbox>().clone();
        app.instance(db.clone());
        MailboxProvider::new(move |c| {
            let db = db.clone();
            async move { db.put(c).await }
        })
        .register(app);
        if !app.config().app.env.is_local() {
            return;
        }
        app.routing().assets("mailbox", laravel::embed!("dist"));
        app.routing().web(|route| {
            route.get("/mailbox", index);
            route.get("/mailbox/messages/{id}/attachments", files);
            route.get("/mailbox/attachments/{id}/download", download);
            route.get("/mailbox/attachments/{id}/inline", inline);
            route.post("/mailbox/test-email", sample);
            route.post("/mailbox/messages/{id}/seen", seen);
            route.delete("/mailbox/messages/{id}", remove);
            route.delete("/mailbox/messages", clear);
        });
    }
}

fn private(r: Response) -> Response {
    r.with_header("cache-control", "private, no-store")
        .with_header("x-content-type-options", "nosniff")
}

fn check(request: &Request) -> laravel::Result<()> {
    let token = request.session()?.token();
    if token.is_empty() || request.header("x-csrf-token") != Some(token.as_str()) {
        return Err(laravel::abort(403));
    }
    Ok(())
}

#[laravel::query]
pub struct Filters {
    #[default]
    search: String,
    page: Option<i64>,
    per_page: Option<i64>,
}

const FILES: &str = include_str!("files.sql");

fn attachments(data: String) -> laravel::Result<Vec<Value>> {
    let mut files: Vec<Value> = serde_json::from_str(&data)?;
    for file in &mut files {
        let base = format!(
            "/mailbox/attachments/{}",
            file["id"].as_str().unwrap_or_default()
        );
        file["is_inline"] = json!(!file["cid"].is_null());
        file["download_url"] = json!(format!("{base}/download"));
        file["inline_url"] = json!(format!("{base}/inline"));
    }
    Ok(files)
}

fn rewrite(body: Option<&str>, files: &[Value]) -> Option<String> {
    static CID: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)(<img\b[^>]*?\ssrc\s*=\s*["'])cid:([^"']+)(["'])"#).unwrap()
    });
    body.map(|html| {
        CID.replace_all(html, |caps: &regex::Captures<'_>| {
            match files
                .iter()
                .find(|f| f["cid"] == caps[2])
                .and_then(|f| f["inline_url"].as_str())
            {
                Some(url) => format!("{}{}{}", &caps[1], url, &caps[3]),
                None => caps[0].to_owned(),
            }
        })
        .into_owned()
    })
}

fn page_data(db: &mut rusqlite::Connection, filters: Filters) -> laravel::Result<Value> {
    let page = filters.page.unwrap_or(1).clamp(1, 100_000_000);
    let per = filters
        .per_page
        .filter(|n| *n != 0)
        .unwrap_or(20)
        .clamp(1, 100);
    let search = filters.search.trim();
    let needle = search.to_lowercase();
    let tx = db.transaction()?;
    let total: i64 = tx.query_row(
        "SELECT count(*) FROM messages WHERE instr(search,?)>0",
        [&needle],
        |r| r.get(0),
    )?;
    let mut stmt = tx.prepare(&format!(
        "SELECT snapshot,raw,created_at,seen_at,unixepoch(created_at),({FILES})
        FROM messages m WHERE instr(search,?)>0 ORDER BY seq DESC LIMIT ? OFFSET ?"
    ))?;
    let mut rows = stmt.query(params![needle, per, (page - 1) * per])?;
    let mut items = Vec::new();
    let mut latest: Option<i64> = None;
    while let Some(row) = rows.next()? {
        let c: Capture = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let raw: Vec<u8> = row.get(1)?;
        let created: String = row.get(2)?;
        let seen: Option<String> = row.get(3)?;
        if latest.is_none() {
            latest = Some(row.get(4)?)
        }
        let mut files = attachments(row.get(5)?)?;
        let html = rewrite(c.html.as_deref(), &files);
        for file in &mut files {
            if let Some(fields) = file.as_object_mut() {
                fields.remove("cid");
            }
        }
        let to: Vec<_> = c.to.iter().map(|a| a.email()).collect();
        let subject = if c.subject.is_empty() {
            "(No subject)"
        } else {
            &c.subject
        };
        items.push(json!({
            "id": c.id, "subject": subject, "from": c.from.email(), "to": to,
            "created_at": created, "seen_at": seen,
            "html_body": html,
            "text_body": c.text, "raw_body": String::from_utf8_lossy(&raw),
            "attachments": files,
        }));
    }
    Ok(json!({
        "messages": items,
        "pagination": {
            "total": total, "per_page": per, "current_page": page,
            "has_more": page * per < total, "latest_timestamp": latest,
        },
        "polling": {"enabled": true, "interval": 5000},
        "search": search, "mailboxPrefix": "mailbox", "title": "Mailbox for Laravel",
        "subtitle": "Capture and view emails in your Laravel application",
    }))
}

pub async fn index(
    db: Inject<Inbox>,
    Query(filters): Query<Filters>,
    request: Request,
) -> laravel::Result<Response> {
    let mut data = db.run(move |db| page_data(db, filters)).await?;
    data["csrfToken"] = json!(request.session()?.token());
    let response = if request.wants_json() {
        Json(data).into_response()
    } else {
        // Script elements are raw text even when their type is application/json.
        let safe = serde_json::to_string(&data)?
            .replace('<', "\\u003c")
            .replace('>', "\\u003e")
            .replace('&', "\\u0026");
        include_str!("../dashboard.html")
            .replace("__DATA__", &safe)
            .with_header("content-type", "text/html; charset=utf-8")
    };
    Ok(private(response)
        .with_header("vary", "Accept")
        .with_header("x-frame-options", "DENY"))
}

pub async fn files(db: Inject<Inbox>, Params(id): Params<String>) -> laravel::Result<Response> {
    let files = db
        .run(move |db| {
            let data = db
                .query_row(
                    &format!("SELECT ({FILES}) FROM messages m WHERE id=?"),
                    [id],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or_else(|| "[]".to_owned());
            attachments(data)
        })
        .await?;
    Ok(private(Json(json!({"attachments":files})).into_response()))
}

pub async fn download(db: Inject<Inbox>, Params(id): Params<String>) -> laravel::Result<Response> {
    file(&db, id, false).await
}
pub async fn inline(db: Inject<Inbox>, Params(id): Params<String>) -> laravel::Result<Response> {
    file(&db, id, true).await
}

fn image(kind: &str, bytes: &[u8]) -> bool {
    match kind {
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => bytes.starts_with(b"GIF89a") || bytes.starts_with(b"GIF87a"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

async fn file(inbox: &Inbox, id: String, inline: bool) -> laravel::Result<Response> {
    let (filename, mut kind, data): (String, String, Vec<u8>) = inbox
        .run(move |db| {
            db.query_row(
                "SELECT filename,mime_type,data FROM attachments WHERE id=?",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .or_abort(404)
        })
        .await?;
    let disposition = if inline && image(&kind, &data) {
        "inline"
    } else {
        if inline {
            kind = "application/octet-stream".into();
        }
        "attachment"
    };
    let name = filename.replace(|ch: char| ch.is_control() || ch == '/' || ch == '\\', "_");
    let value = format!(
        "{disposition}; filename=\"attachment\"; filename*=UTF-8''{}",
        utf8_percent_encode(&name, NON_ALPHANUMERIC)
    );
    Ok(private(Response::new(data))
        .with_header("content-type", kind)
        .with_header("content-disposition", value)
        .with_header("content-security-policy", "default-src 'none'; sandbox"))
}

pub async fn seen(
    db: Inject<Inbox>,
    Params(id): Params<String>,
    request: Request,
) -> laravel::Result<Response> {
    check(&request)?;
    const SQL: &str = "UPDATE messages
        SET seen_at=coalesce(seen_at,strftime('%Y-%m-%dT%H:%M:%fZ','now'))
        WHERE id=? RETURNING seen_at";
    let seen = db
        .run(move |db| {
            let timestamp: Option<String> = db.query_row(SQL, [&id], |r| r.get(0)).optional()?;
            Ok(timestamp.map(|value| json!({"id":id,"seen_at":value})))
        })
        .await?;
    Ok(private(match seen {
        Some(data) => Json(data).into_response(),
        None => Json(json!({"message":"Message not found."}))
            .into_response()
            .with_status(404),
    }))
}

pub async fn remove(
    db: Inject<Inbox>,
    Params(id): Params<String>,
    request: Request,
) -> laravel::Result<Response> {
    check(&request)?;
    let count = db
        .run(move |db| Ok(db.execute("DELETE FROM messages WHERE id=?", [id])?))
        .await?;
    if count == 0 {
        return Ok(private(
            Json(json!({
                "status":"error","title":"Message not found.",
                "description":"The message you are trying to delete does not exist.",
            }))
            .into_response()
            .with_status(404),
        ));
    }
    Ok(private(
        Json(json!({
            "status":"success","title":"Message deleted.",
            "description":"The message has been successfully deleted.",
        }))
        .into_response(),
    ))
}

pub async fn clear(db: Inject<Inbox>, request: Request) -> laravel::Result<Response> {
    check(&request)?;
    db.run(|db| {
        db.execute("DELETE FROM messages", [])?;
        Ok(())
    })
    .await?;
    Ok(private(
        Json(json!({
            "status":"success","title":"Mailbox cleared.",
            "description":"All messages have been successfully deleted.",
        }))
        .into_response(),
    ))
}

pub async fn sample(db: Inject<Inbox>, request: Request) -> laravel::Result<Response> {
    check(&request)?;
    let email = mail::render(
        Message::new()
            .from("hello@example.com")
            .to("recipient@example.com")
            .subject("Test Mailbox for Laravel")
            .text("Hello from Mailbox for Laravel. This is a test email.")
            .html("<h1>Hello from Mailbox for Laravel</h1><p>This is a test email.</p>"),
    )?;
    // Call this transport directly so even a host mailer override can never send sample mail.
    let sink = (*db).clone();
    let transport = MailboxTransport(Arc::new(move |c| {
        let sink = sink.clone();
        async move { sink.put(c).await }
    }));
    transport.send(&email).await?;
    Ok(private(
        Json(json!({"status":"stored","key":email.id()})).into_response(),
    ))
}
