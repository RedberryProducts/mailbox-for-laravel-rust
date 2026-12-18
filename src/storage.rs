use crate::{Attachment, Capture};
use rusqlite::{Connection, params};
use std::{fs, path::PathBuf, time::Duration};

#[derive(Clone)]
pub struct Inbox {
    path: PathBuf,
}

impl Inbox {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub(crate) async fn run<T, F>(&self, operation: F) -> laravel::Result<T>
    where
        F: FnOnce(&mut Connection) -> laravel::Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent() {
                let mut dirs = fs::DirBuilder::new();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    dirs.mode(0o700);
                }
                dirs.recursive(true).create(parent)?;
            }
            let mut opts = fs::OpenOptions::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.create(true).append(true).open(&path)?;
            let mut db = Connection::open(path)?;
            db.busy_timeout(Duration::from_secs(5))?;
            db.execute_batch(include_str!("schema.sql"))?;
            operation(&mut db)
        })
        .await?
    }

    pub async fn put(&self, capture: Capture) -> laravel::Result<()> {
        self.run(move |db| Self::store(db, capture)).await
    }

    fn store(db: &mut Connection, capture: Capture) -> laravel::Result<()> {
        let mut fields = vec![
            capture.subject.clone(),
            capture.from.to_string(),
            capture.html.clone().unwrap_or_default(),
            capture.text.clone().unwrap_or_default(),
        ];
        fields.extend(capture.to.iter().map(ToString::to_string));
        let snapshot = serde_json::to_string(&capture)?;
        let tx = db.transaction()?;
        const UPSERT: &str = "INSERT INTO messages(id,snapshot,raw,search) VALUES(?,?,?,?)
            ON CONFLICT(id) DO UPDATE SET snapshot=excluded.snapshot,
                raw=excluded.raw, search=excluded.search";
        tx.execute(
            UPSERT,
            params![
                capture.id,
                snapshot,
                capture.raw,
                fields.join("\n").to_lowercase()
            ],
        )?;
        tx.execute("DELETE FROM attachments WHERE message_id=?", [&capture.id])?;
        for file in capture.attachments {
            tx.execute(
                "INSERT INTO attachments(message_id,filename,mime_type,cid,data) VALUES(?,?,?,?,?)",
                params![
                    capture.id,
                    file.name,
                    file.content_type,
                    file.content_id.unwrap_or_default(),
                    file.data
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Private test reader. The dashboard uses its own projection without Bcc.
    pub async fn messages(&self) -> laravel::Result<Vec<Capture>> {
        self.run(|db| {
            let mut stmt = db.prepare(
                "SELECT m.id,m.snapshot,m.raw,a.filename,a.mime_type,a.cid,a.data FROM messages m
                 LEFT JOIN attachments a ON a.message_id=m.id ORDER BY m.seq DESC,a.rowid",
            )?;
            let mut rows = stmt.query([])?;
            let mut out: Vec<Capture> = Vec::new();
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                if out.last().is_none_or(|c| c.id != id) {
                    let mut c: Capture = serde_json::from_str(&row.get::<_, String>(1)?)?;
                    c.raw = row.get(2)?;
                    out.push(c);
                }
                if let Some(name) = row.get::<_, Option<String>>(3)? {
                    out.last_mut().unwrap().attachments.push(Attachment {
                        name,
                        content_type: row.get(4)?,
                        content_id: row.get::<_, Option<String>>(5)?.filter(|s| !s.is_empty()),
                        data: row.get(6)?,
                    });
                }
            }
            Ok(out)
        })
        .await
    }
}
