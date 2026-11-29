//! Single-transaction atomic SQLite share-ingest coordinator for iOS `ShareExtension`.
//!
//! Eliminates memory/SQLite dual-write splits by persisting attachment blobs (`blobs`),
//! the Yjs V1 CRDT document update (`updates` + `clocks`), and an idempotency receipt
//! (`share_ingest_receipts`) inside one `BEGIN IMMEDIATE ... COMMIT` transaction.

use std::time::Duration;

use affine_store::sqlite::millis_to_naive_utc;
use blocksuite_playground_doc::{
    schema::{BlockSpec, ParagraphType},
    session::{PageDocSession, WorkspaceSession},
};
use serde::{Deserialize, Serialize};
use sqlx::{
    Connection, Row, SqliteConnection,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
};

use crate::workspace_store::{IosWorkspaceHandle, SQLITE_BUSY_TIMEOUT_MS, WorkspaceStoreError};

/// Canonical App Group identifier shared between the iOS app and ShareExtension.
pub const IOS_APP_GROUP_ID: &str = "group.app.affine.pro";

/// Maximum attachment payload size (`64 MiB`), matching `ShareInboxConstants.maxShareAttachmentBytes`.
pub const MAX_SHARE_ATTACHMENT_BYTES: usize = 64 * 1024 * 1024;

/// Supported ShareExtension payload kinds matching `ShareInboxContentKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharePayloadKind {
    Url,
    Text,
    Image,
    Pdf,
}

/// Metadata for one attachment slice inside the contiguous `blob_bytes` buffer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareIngestAttachmentSpec {
    pub blob_key: String,
    pub file_name: String,
    pub mime_type: String,
    pub byte_offset: usize,
    pub byte_len: usize,
}

/// Request payload serialized across the C ABI into `IosWorkspaceHandle::ingest_share_item`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareIngestRequest {
    pub share_id: String,
    #[serde(default)]
    pub import_attempt_id: String,
    pub doc_id: String,
    pub kind: SharePayloadKind,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub text_or_url: String,
    #[serde(default)]
    pub secondary_text: String,
    #[serde(default)]
    pub attachments: Vec<ShareIngestAttachmentSpec>,
    pub client_id: u64,
    pub now_ms: i64,
}

/// Result returned from the atomic SQLite share-ingest transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareIngestOutcome {
    pub already_committed: bool,
    pub doc_id: String,
    pub inserted_text: String,
    pub blob_keys: Vec<String>,
}

fn attempt_prefix(req: &ShareIngestRequest) -> String {
    let attempt = req.import_attempt_id.trim();
    if attempt.is_empty() {
        format!("share-{}", req.share_id.trim())
    } else {
        format!("share-{attempt}")
    }
}

fn validate_request<'a>(
    req: &'a ShareIngestRequest,
    blob_bytes: &'a [u8],
) -> Result<Vec<(&'a ShareIngestAttachmentSpec, &'a [u8])>, WorkspaceStoreError> {
    if req.share_id.trim().is_empty() {
        return Err(WorkspaceStoreError::InvalidSharePayload(
            "share_id must be non-empty".into(),
        ));
    }
    if req.doc_id.trim().is_empty() {
        return Err(WorkspaceStoreError::InvalidSharePayload(
            "doc_id must be non-empty".into(),
        ));
    }

    let mut slices = Vec::with_capacity(req.attachments.len());
    for att in &req.attachments {
        if att.blob_key.trim().is_empty() {
            return Err(WorkspaceStoreError::InvalidSharePayload(
                "attachment blob_key must be non-empty".into(),
            ));
        }
        if att.byte_len == 0 || att.byte_len > MAX_SHARE_ATTACHMENT_BYTES {
            return Err(WorkspaceStoreError::InvalidSharePayload(
                "attachment byte_len empty or exceeds 64 MiB limit".into(),
            ));
        }
        let end = att.byte_offset.checked_add(att.byte_len).ok_or_else(|| {
            WorkspaceStoreError::InvalidSharePayload("attachment slice overflow".into())
        })?;
        if end > blob_bytes.len() {
            return Err(WorkspaceStoreError::InvalidSharePayload(
                "attachment byte slice out of bounds".into(),
            ));
        }
        slices.push((att, &blob_bytes[att.byte_offset..end]));
    }

    match req.kind {
        SharePayloadKind::Url => {
            let url = req.text_or_url.trim();
            if !(url.starts_with("https://") || url.starts_with("http://")) {
                return Err(WorkspaceStoreError::InvalidSharePayload(
                    "share url must use http(s) scheme".into(),
                ));
            }
        }
        SharePayloadKind::Text => {
            if req.text_or_url.trim().is_empty() {
                return Err(WorkspaceStoreError::InvalidSharePayload(
                    "share text must be non-empty".into(),
                ));
            }
        }
        SharePayloadKind::Image | SharePayloadKind::Pdf => {
            if slices.is_empty() {
                return Err(WorkspaceStoreError::InvalidSharePayload(
                    "image/pdf share item requires at least one attachment blob".into(),
                ));
            }
        }
    }

    Ok(slices)
}

impl IosWorkspaceHandle {
    /// Read a non-deleted attachment blob by key from the workspace SQLite `blobs` table.
    pub fn read_blob(&self, key: &str) -> Result<Option<Vec<u8>>, WorkspaceStoreError> {
        let record = self.runtime.block_on(self.storage.get_blob(key))?;
        Ok(record.map(|r| r.data))
    }

    /// Atomically ingest one ShareExtension item into SQLite (`blobs` + `updates` + `clocks` +
    /// `share_ingest_receipts`) inside a single `BEGIN IMMEDIATE ... COMMIT` transaction.
    ///
    /// If `req.share_id` already exists in `share_ingest_receipts`, returns
    /// `already_committed = true` without writing duplicate blocks or blobs.
    pub fn ingest_share_item(
        &self,
        req: &ShareIngestRequest,
        blob_bytes: &[u8],
    ) -> Result<ShareIngestOutcome, WorkspaceStoreError> {
        if self.storage.is_closed() {
            return Err(WorkspaceStoreError::Database(
                "workspace storage is closed".into(),
            ));
        }
        let attachment_slices = validate_request(req, blob_bytes)?;

        let db_path = self.db_path.clone();
        let workspace_id = self.space_id.clone();
        self.runtime.block_on(async move {
            let opts = SqliteConnectOptions::new()
                .filename(&db_path)
                .foreign_keys(true)
                .synchronous(SqliteSynchronous::Full)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_millis(SQLITE_BUSY_TIMEOUT_MS));
            let mut conn = SqliteConnection::connect_with(&opts)
                .await
                .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

            sqlx::query(
                "CREATE TABLE IF NOT EXISTS share_ingest_receipts (\
                 share_id TEXT PRIMARY KEY NOT NULL,\
                 doc_id TEXT NOT NULL,\
                 committed_at INTEGER NOT NULL\
                 );",
            )
            .execute(&mut conn)
            .await
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

            sqlx::query("BEGIN IMMEDIATE;")
                .execute(&mut conn)
                .await
                .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

            let tx_result =
                run_share_ingest_tx(&mut conn, &workspace_id, req, &attachment_slices).await;

            match tx_result {
                Ok(outcome) => {
                    sqlx::query("COMMIT;")
                        .execute(&mut conn)
                        .await
                        .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
                    let _ = conn.close().await;
                    Ok(outcome)
                }
                Err(err) => {
                    let _ = sqlx::query("ROLLBACK;").execute(&mut conn).await;
                    let _ = conn.close().await;
                    Err(err)
                }
            }
        })
    }
}

fn derive_share_client_id(base_client_id: u64, share_id: &str, existing_updates: usize) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325 ^ base_client_id;
    for byte in share_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= existing_updates as u64;
    hash = hash.wrapping_mul(0x100000001b3);
    // Keep within JS Yjs 32-bit unsigned non-zero clientID range (1..=u32::MAX).
    let id = (hash & 0xffff_ffff) as u32;
    u64::from(if id == 0 { 1 } else { id })
}

async fn append_doc_update_and_clock(
    conn: &mut SqliteConnection,
    doc_id: &str,
    delta: &[u8],
    base_ts: chrono::NaiveDateTime,
) -> Result<(), WorkspaceStoreError> {
    let existing_clock: Option<chrono::NaiveDateTime> =
        sqlx::query("SELECT timestamp FROM clocks WHERE doc_id = $1;")
            .bind(doc_id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?
            .map(|row| row.try_get("timestamp"))
            .transpose()
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
    let effective_ts = match existing_clock {
        Some(clock_ts) if clock_ts >= base_ts => clock_ts + chrono::Duration::milliseconds(1),
        _ => base_ts,
    };

    sqlx::query("INSERT INTO updates (doc_id, data, created_at) VALUES ($1, $2, $3);")
        .bind(doc_id)
        .bind(delta)
        .bind(effective_ts)
        .execute(&mut *conn)
        .await
        .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

    sqlx::query(
        "INSERT INTO clocks (doc_id, timestamp) VALUES ($1, $2) \
         ON CONFLICT(doc_id) DO UPDATE SET timestamp = MAX(clocks.timestamp, excluded.timestamp);",
    )
    .bind(doc_id)
    .bind(effective_ts)
    .execute(&mut *conn)
    .await
    .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

    Ok(())
}

async fn register_page_in_workspace_root(
    conn: &mut SqliteConnection,
    workspace_id: &str,
    req: &ShareIngestRequest,
    page_title: &str,
    base_ts: chrono::NaiveDateTime,
) -> Result<(), WorkspaceStoreError> {
    if workspace_id.is_empty() || workspace_id == req.doc_id {
        return Ok(());
    }

    let root_snapshot_row = sqlx::query("SELECT data FROM snapshots WHERE doc_id = $1;")
        .bind(workspace_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
    let root_update_rows =
        sqlx::query("SELECT data FROM updates WHERE doc_id = $1 ORDER BY created_at;")
            .bind(workspace_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

    let root_is_new = root_snapshot_row.is_none() && root_update_rows.is_empty();
    let root_share_tag = format!("root:{}", req.share_id);
    let root_client_id =
        derive_share_client_id(req.client_id, &root_share_tag, root_update_rows.len());
    let mut ws_session = WorkspaceSession::new(workspace_id, root_client_id)?;
    if let Some(row) = root_snapshot_row {
        let bin: Vec<u8> = row
            .try_get("data")
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
        if !bin.is_empty() && bin != [0, 0] {
            ws_session.apply_root_update_v1(&bin)?;
        }
    }
    for row in root_update_rows {
        let bin: Vec<u8> = row
            .try_get("data")
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
        if !bin.is_empty() && bin != [0, 0] {
            ws_session.apply_root_update_v1(&bin)?;
        }
    }

    if ws_session
        .list_all_pages()?
        .iter()
        .any(|p| p.id == req.doc_id)
    {
        return Ok(());
    }

    let root_sv_before = if root_is_new {
        Vec::new()
    } else {
        ws_session.encode_state_vector_v1(workspace_id)?
    };
    if root_is_new {
        ws_session.initialize_meta()?;
    }
    ws_session.create_page(&req.doc_id, page_title, req.now_ms)?;

    let root_delta = if root_is_new {
        ws_session
            .root()
            .encode_update_v1()
            .map_err(blocksuite_playground_doc::DocError::from)?
    } else {
        ws_session.encode_diff_v1(workspace_id, &root_sv_before)?
    };
    append_doc_update_and_clock(conn, workspace_id, &root_delta, base_ts).await
}

async fn run_share_ingest_tx(
    conn: &mut SqliteConnection,
    workspace_id: &str,
    req: &ShareIngestRequest,
    attachment_slices: &[(&ShareIngestAttachmentSpec, &[u8])],
) -> Result<ShareIngestOutcome, WorkspaceStoreError> {
    if let Some(row) = sqlx::query("SELECT doc_id FROM share_ingest_receipts WHERE share_id = $1;")
        .bind(&req.share_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?
    {
        let existing_doc_id: String = row
            .try_get("doc_id")
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
        return Ok(ShareIngestOutcome {
            already_committed: true,
            doc_id: existing_doc_id,
            inserted_text: String::new(),
            blob_keys: Vec::new(),
        });
    }

    let mut blob_keys = Vec::with_capacity(attachment_slices.len());
    for &(spec, data) in attachment_slices {
        sqlx::query(
            "INSERT INTO blobs (key, data, mime, size) VALUES ($1, $2, $3, $4) \
             ON CONFLICT(key) DO UPDATE SET data = $2, mime = $3, size = $4, deleted_at = NULL;",
        )
        .bind(&spec.blob_key)
        .bind(data)
        .bind(&spec.mime_type)
        .bind(data.len() as i64)
        .execute(&mut *conn)
        .await
        .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
        blob_keys.push(spec.blob_key.clone());
    }

    let snapshot_row = sqlx::query("SELECT data FROM snapshots WHERE doc_id = $1;")
        .bind(&req.doc_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
    let update_rows =
        sqlx::query("SELECT data FROM updates WHERE doc_id = $1 ORDER BY created_at;")
            .bind(&req.doc_id)
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

    let is_new_doc = snapshot_row.is_none() && update_rows.is_empty();
    let session_client_id = derive_share_client_id(req.client_id, &req.share_id, update_rows.len());
    let mut session = PageDocSession::new(&req.doc_id, session_client_id)?;
    if let Some(row) = snapshot_row {
        let bin: Vec<u8> = row
            .try_get("data")
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
        if !bin.is_empty() && bin != [0, 0] {
            session.apply_remote_update_v1(&bin)?;
        }
    }
    for row in update_rows {
        let bin: Vec<u8> = row
            .try_get("data")
            .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;
        if !bin.is_empty() && bin != [0, 0] {
            session.apply_remote_update_v1(&bin)?;
        }
    }

    let sv_before = if is_new_doc {
        Vec::new()
    } else {
        session.encode_state_vector_v1()?
    };

    let now_u64 = req.now_ms.max(0) as u64;
    let default_title = if req.title.trim().is_empty() {
        req.doc_id.clone()
    } else {
        req.title.trim().to_string()
    };
    let prefix = attempt_prefix(req);
    let page_block_id = format!("{prefix}-page");
    let surface_block_id = format!("{prefix}-surface");
    let default_note_id = format!("{prefix}-note");

    let (note_id, page_title) = if is_new_doc {
        session.add_block(
            &page_block_id,
            BlockSpec::Page {
                title: default_title.clone(),
            },
            None,
            None,
            now_u64,
        )?;
        session.add_block(
            &surface_block_id,
            BlockSpec::Surface,
            Some(&page_block_id),
            None,
            now_u64.saturating_add(1),
        )?;
        session.add_block(
            &default_note_id,
            BlockSpec::Note {
                xywh: Some("[0,0,800,600]".into()),
            },
            Some(&page_block_id),
            None,
            now_u64.saturating_add(2),
        )?;
        (default_note_id, default_title)
    } else {
        let snap = session.read_page_snapshot()?;
        let resolved_title = if snap.title().trim().is_empty() {
            default_title
        } else {
            snap.title().to_string()
        };
        let existing_note = snap
            .root
            .iter()
            .chain(snap.detached.iter())
            .flat_map(blocksuite_playground_doc::read::BlockNode::walk)
            .find(|n| n.flavour == "affine:note")
            .map(|n| n.id.clone());
        if let Some(id) = existing_note {
            (id, resolved_title)
        } else {
            let root_id = snap
                .root
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or(page_block_id);
            if snap.root.is_none() {
                session.add_block(
                    &root_id,
                    BlockSpec::Page {
                        title: resolved_title.clone(),
                    },
                    None,
                    None,
                    now_u64,
                )?;
                session.add_block(
                    &surface_block_id,
                    BlockSpec::Surface,
                    Some(&root_id),
                    None,
                    now_u64.saturating_add(1),
                )?;
            }
            session.add_block(
                &default_note_id,
                BlockSpec::Note {
                    xywh: Some("[0,0,800,600]".into()),
                },
                Some(&root_id),
                None,
                now_u64.saturating_add(2),
            )?;
            (default_note_id, resolved_title)
        }
    };

    let inserted_text = author_share_blocks(
        &mut session,
        &note_id,
        &prefix,
        req,
        attachment_slices,
        now_u64.saturating_add(3),
    )?;

    let delta = if is_new_doc {
        session.encode_update_v1()?
    } else {
        session.encode_diff_v1(&sv_before)?
    };

    let base_ts = millis_to_naive_utc(req.now_ms);
    append_doc_update_and_clock(conn, &req.doc_id, &delta, base_ts).await?;
    register_page_in_workspace_root(conn, workspace_id, req, &page_title, base_ts).await?;

    sqlx::query(
        "INSERT INTO share_ingest_receipts (share_id, doc_id, committed_at) VALUES ($1, $2, $3);",
    )
    .bind(&req.share_id)
    .bind(&req.doc_id)
    .bind(req.now_ms)
    .execute(&mut *conn)
    .await
    .map_err(|e| WorkspaceStoreError::Database(e.to_string()))?;

    Ok(ShareIngestOutcome {
        already_committed: false,
        doc_id: req.doc_id.clone(),
        inserted_text,
        blob_keys,
    })
}

fn author_share_blocks(
    session: &mut PageDocSession,
    note_id: &str,
    prefix: &str,
    req: &ShareIngestRequest,
    attachment_slices: &[(&ShareIngestAttachmentSpec, &[u8])],
    mut ts: u64,
) -> Result<String, WorkspaceStoreError> {
    let title = req.title.trim();
    let title_opt = (!title.is_empty()).then(|| title.to_string());
    let primary = req.text_or_url.trim();
    let secondary = req.secondary_text.trim();

    match req.kind {
        SharePayloadKind::Url => {
            session.add_block(
                &format!("{prefix}-bookmark"),
                BlockSpec::Bookmark {
                    url: primary.to_string(),
                    title: title_opt,
                    description: None,
                },
                Some(note_id),
                None,
                ts,
            )?;
            ts = ts.saturating_add(1);
            if !secondary.is_empty() {
                session.add_block(
                    &format!("{prefix}-selected-text"),
                    BlockSpec::Paragraph {
                        paragraph_type: ParagraphType::Quote,
                        text: secondary.to_string(),
                    },
                    Some(note_id),
                    None,
                    ts,
                )?;
            }
            Ok(primary.to_string())
        }
        SharePayloadKind::Text => {
            session.add_block(
                &format!("{prefix}-selected-text"),
                BlockSpec::Paragraph {
                    paragraph_type: ParagraphType::Quote,
                    text: primary.to_string(),
                },
                Some(note_id),
                None,
                ts,
            )?;
            ts = ts.saturating_add(1);
            if secondary.starts_with("https://") || secondary.starts_with("http://") {
                session.add_block(
                    &format!("{prefix}-source-link"),
                    BlockSpec::Bookmark {
                        url: secondary.to_string(),
                        title: title_opt,
                        description: None,
                    },
                    Some(note_id),
                    None,
                    ts,
                )?;
            }
            Ok(primary.to_string())
        }
        SharePayloadKind::Image | SharePayloadKind::Pdf => {
            if !secondary.is_empty() {
                session.add_block(
                    &format!("{prefix}-selected-text"),
                    BlockSpec::Paragraph {
                        paragraph_type: ParagraphType::Quote,
                        text: secondary.to_string(),
                    },
                    Some(note_id),
                    None,
                    ts,
                )?;
                ts = ts.saturating_add(1);
            }
            if primary.starts_with("https://") || primary.starts_with("http://") {
                session.add_block(
                    &format!("{prefix}-source-link"),
                    BlockSpec::Bookmark {
                        url: primary.to_string(),
                        title: title_opt,
                        description: None,
                    },
                    Some(note_id),
                    None,
                    ts,
                )?;
                ts = ts.saturating_add(1);
            }
            let mut summary_keys = Vec::with_capacity(attachment_slices.len());
            for (idx, &(spec, data)) in attachment_slices.iter().enumerate() {
                let block_id = match (req.kind, idx) {
                    (SharePayloadKind::Image, 0) => format!("{prefix}-image"),
                    (SharePayloadKind::Image, n) => format!("{prefix}-image-{n}"),
                    (_, 0) => format!("{prefix}-attachment"),
                    (_, n) => format!("{prefix}-attachment-{n}"),
                };
                let block_spec = match req.kind {
                    SharePayloadKind::Image => BlockSpec::Image {
                        source_id: spec.blob_key.clone(),
                        caption: String::new(),
                        width: 0.0,
                        height: 0.0,
                        xywh: None,
                    },
                    _ => BlockSpec::Attachment {
                        name: spec.file_name.clone(),
                        size: data.len() as i64,
                        mime_type: spec.mime_type.clone(),
                        source_id: spec.blob_key.clone(),
                        caption: String::new(),
                        embed: true,
                    },
                };
                session.add_block(&block_id, block_spec, Some(note_id), None, ts)?;
                ts = ts.saturating_add(1);
                summary_keys.push(spec.blob_key.clone());
            }
            Ok(summary_keys.join("\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "affine-ios-share-ingest-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_share_ingest_persists_blob_and_doc_and_dedupes_on_retry() {
        let docs = unique_temp_dir("atomic");
        let allowlist = vec!["ws-share".to_string()];
        let ws =
            IosWorkspaceHandle::open(&docs, "workspace", "local", "ws-share", Some(&allowlist))
                .unwrap();

        let pdf_bytes = b"%PDF-1.4\n";
        assert_eq!(pdf_bytes.len(), 9);
        let req = ShareIngestRequest {
            share_id: "item-pdf-1".into(),
            import_attempt_id: "attempt-pdf-1".into(),
            doc_id: "doc-shared-1".into(),
            kind: SharePayloadKind::Pdf,
            title: "Spec PDF".into(),
            text_or_url: String::new(),
            secondary_text: String::new(),
            attachments: vec![ShareIngestAttachmentSpec {
                blob_key: "share-item-pdf-1-x.pdf".into(),
                file_name: "x.pdf".into(),
                mime_type: "application/pdf".into(),
                byte_offset: 0,
                byte_len: pdf_bytes.len(),
            }],
            client_id: 7,
            now_ms: 1_795_880_000_000,
        };

        let first = ws.ingest_share_item(&req, pdf_bytes).unwrap();
        assert!(!first.already_committed);
        assert_eq!(first.blob_keys, vec!["share-item-pdf-1-x.pdf"]);
        assert!(first.inserted_text.contains("share-item-pdf-1-x.pdf"));

        // Second & third distinct items into the SAME doc_id with the same client_id & timestamp.
        let url_req = ShareIngestRequest {
            share_id: "item-url-2".into(),
            import_attempt_id: "attempt-url-2".into(),
            doc_id: "doc-shared-1".into(),
            kind: SharePayloadKind::Url,
            title: "AFFiNE".into(),
            text_or_url: "https://affine.pro".into(),
            secondary_text: "Quoted excerpt".into(),
            attachments: Vec::new(),
            client_id: 7,
            now_ms: 1_795_880_000_000,
        };
        let second = ws.ingest_share_item(&url_req, &[]).unwrap();
        assert!(!second.already_committed);
        assert!(second.inserted_text.contains("https://affine.pro"));

        let text_req = ShareIngestRequest {
            share_id: "item-text-3".into(),
            import_attempt_id: "attempt-text-3".into(),
            doc_id: "doc-shared-1".into(),
            kind: SharePayloadKind::Text,
            title: "Note".into(),
            text_or_url: "Third shared item".into(),
            secondary_text: String::new(),
            attachments: Vec::new(),
            client_id: 7,
            now_ms: 1_795_880_000_000,
        };
        let third = ws.ingest_share_item(&text_req, &[]).unwrap();
        assert!(!third.already_committed);
        assert_eq!(third.inserted_text, "Third shared item");

        // Retry after simulated checkpoint failure / crash MUST hit share_ingest_receipts
        // and avoid inserting any duplicate block into doc-shared-1.
        let retry = ws.ingest_share_item(&req, pdf_bytes).unwrap();
        assert!(retry.already_committed);
        assert!(retry.inserted_text.is_empty());

        ws.checkpoint().unwrap();
        ws.close();

        // Reopen workspace from disk and verify exact 9-byte blob + real Attachment/Bookmark/Quote blocks.
        let reopened =
            IosWorkspaceHandle::open(&docs, "workspace", "local", "ws-share", Some(&allowlist))
                .unwrap();
        let stored_blob = reopened
            .read_blob("share-item-pdf-1-x.pdf")
            .unwrap()
            .expect("blob must persist in SQLite blobs table");
        assert_eq!(stored_blob, pdf_bytes);

        let snap = reopened
            .read_page_snapshot_json("doc-shared-1", 7)
            .unwrap()
            .expect("doc snapshot must exist");
        assert_eq!(
            snap.matches("share-item-pdf-1-x.pdf").count(),
            1,
            "retry must not duplicate attachment block: {snap}"
        );
        assert!(
            snap.contains("\"flavour\":\"affine:attachment\"")
                && snap.contains("\"flavour\":\"affine:bookmark\"")
                && snap.contains("https://affine.pro")
                && snap.contains("Quoted excerpt")
                && snap.contains("Third shared item"),
            "expected real affine:attachment, affine:bookmark, and quote blocks: {snap}"
        );

        // Verify the newly created shared doc is registered in workspace root `meta.pages`
        // (not an orphan page) with the exact title and no duplicate entries across 3 ingests.
        let root_bin = reopened
            .read_doc_binary("ws-share")
            .unwrap()
            .expect("workspace root doc must be written in the same transaction");
        let mut ws_root = WorkspaceSession::new("ws-share", 99).unwrap();
        ws_root.apply_root_update_v1(&root_bin).unwrap();
        let pages = ws_root.list_pages().unwrap();
        assert_eq!(
            pages.len(),
            1,
            "expected exactly 1 page in meta.pages: {pages:?}"
        );
        assert_eq!(pages[0].id, "doc-shared-1");
        assert_eq!(pages[0].title, "Spec PDF");
        assert_eq!(pages[0].create_date, 1_795_880_000_000);

        reopened.close();
        let _ = std::fs::remove_dir_all(&docs);
    }

    #[test]
    fn corrupted_workspace_root_aborts_share_ingest_atomically() {
        let docs = unique_temp_dir("corrupt-root");
        let allowlist = vec!["ws-share".to_string()];
        let ws =
            IosWorkspaceHandle::open(&docs, "workspace", "local", "ws-share", Some(&allowlist))
                .unwrap();

        // Inject invalid Yjs bytes into workspace root `ws-share`.
        ws.runtime
            .block_on(
                ws.storage
                    .push_update("ws-share", [0xff_u8, 0xff, 0xff], 1_795_880_000_000),
            )
            .unwrap();

        let pdf_bytes = b"%PDF-1.4\n";
        let req = ShareIngestRequest {
            share_id: "item-corrupt-1".into(),
            import_attempt_id: "attempt-corrupt-1".into(),
            doc_id: "doc-shared-corrupt".into(),
            kind: SharePayloadKind::Pdf,
            title: "Should Rollback".into(),
            text_or_url: String::new(),
            secondary_text: String::new(),
            attachments: vec![ShareIngestAttachmentSpec {
                blob_key: "blob-corrupt-1".into(),
                file_name: "c.pdf".into(),
                mime_type: "application/pdf".into(),
                byte_offset: 0,
                byte_len: pdf_bytes.len(),
            }],
            client_id: 7,
            now_ms: 1_795_880_000_000,
        };
        assert!(
            ws.ingest_share_item(&req, pdf_bytes).is_err(),
            "corrupted workspace root must fail closed, never swallow decode error"
        );
        // Entire BEGIN IMMEDIATE transaction must have rolled back: no blob and no orphan page.
        assert!(ws.read_blob("blob-corrupt-1").unwrap().is_none());
        assert!(ws.read_doc_binary("doc-shared-corrupt").unwrap().is_none());

        ws.close();
        let _ = std::fs::remove_dir_all(&docs);
    }

    #[test]
    fn rejects_invalid_url_scheme_without_writing_receipt() {
        let docs = unique_temp_dir("bad-url");
        let allowlist = vec!["ws-share".to_string()];
        let ws =
            IosWorkspaceHandle::open(&docs, "workspace", "local", "ws-share", Some(&allowlist))
                .unwrap();

        let req = ShareIngestRequest {
            share_id: "bad-url-1".into(),
            import_attempt_id: "attempt-bad-1".into(),
            doc_id: "doc-shared-1".into(),
            kind: SharePayloadKind::Url,
            title: "Bad".into(),
            text_or_url: "javascript:alert(1)".into(),
            secondary_text: String::new(),
            attachments: Vec::new(),
            client_id: 1,
            now_ms: 1_795_880_000_000,
        };
        assert!(ws.ingest_share_item(&req, &[]).is_err());
        assert!(ws.read_doc_binary("doc-shared-1").unwrap().is_none());
        ws.close();
        let _ = std::fs::remove_dir_all(&docs);
    }
}
