//! The global write commits before the repo can mark a proposal accepted.
//! A receipt in the same global transaction makes that gap safe to retry.
use std::path::Path;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::Value;

use super::missing_payload_field;
use crate::commands::{decision, fact, global};
use crate::config::ProjectConfig;
use crate::db;
use crate::models::PendingWriteRecord;
use crate::retrieval::util::sha256_hex;
use crate::{MemhubError, Result};

/// The tuple order is part of the stored identity. Export/import preserves
/// these strings verbatim; the reviewer and review state can change.
fn fingerprint(pending: &PendingWriteRecord) -> Result<String> {
    Ok(sha256_hex(&serde_json::to_vec(&(
        "global-accept-v1",
        &pending.kind,
        &pending.payload_json,
        &pending.rationale,
        &pending.actor,
        &pending.actor_raw,
        &pending.provenance_json,
        &pending.created_at,
    ))?))
}

fn replay(
    tx: &Transaction<'_>,
    repo_key: &str,
    pending: &PendingWriteRecord,
    digest: &str,
) -> Result<Option<(i64, &'static str)>> {
    // An older receipt takes precedence: it cannot prove which proposal won.
    let receipt = tx
        .query_row(
            "SELECT durable_table, durable_id, proposal_sha256 = ''
             FROM global_accept_markers
             WHERE repo_key = ?1 AND pending_id = ?2 AND proposal_sha256 IN ('', ?3)
             ORDER BY proposal_sha256 LIMIT 1",
            params![repo_key, pending.id, digest],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((table, id, legacy)) = receipt else {
        return Ok(None);
    };
    let (kind, table, check) = match table.as_str() {
        "facts" => (
            "fact",
            "facts",
            "SELECT EXISTS(SELECT 1 FROM facts WHERE id = ?1)",
        ),
        "decisions" => (
            "decision",
            "decisions",
            "SELECT EXISTS(SELECT 1 FROM decisions WHERE id = ?1)",
        ),
        _ => {
            return Err(MemhubError::InvalidInput(format!(
                "global receipt for pending write {} points to an unexpected table",
                pending.id
            )));
        }
    };
    if legacy {
        return Err(MemhubError::InvalidInput(format!(
            "cannot verify pending write {pid}: an older global receipt without a proposal \
             fingerprint uses this ID. Compare `memhub review show {pid}` with \
             `memhub get-row {kind} {id} --scope global`. Reject the pending proposal if \
             already saved, or re-stage it under a new ID if needed.",
            pid = pending.id
        )));
    }
    if pending.kind != kind {
        return Err(MemhubError::InvalidInput(format!(
            "global receipt for pending write {} does not match its kind",
            pending.id
        )));
    }
    // Facts may have been updated since acceptance. Never replay the old
    // value over a later write, but don't report a missing row as saved.
    if !tx.query_row(check, [id], |r| r.get::<_, bool>(0))? {
        return Err(MemhubError::InvalidInput(format!(
            "global receipt for pending write {} points to missing {table} row {id}",
            pending.id
        )));
    }
    Ok(Some((id, table)))
}

pub(super) fn write(
    config: &ProjectConfig,
    repo_root: &Path,
    pending: &PendingWriteRecord,
    payload: &Value,
    derived_source: &str,
    actor: &str,
) -> Result<(i64, &'static str)> {
    global::ensure_enabled(config)?;
    let mode = config.retrieval.mode;
    let pending_id = pending.id;
    let repo_key = db::registry::canonical(repo_root);
    let digest = fingerprint(pending)?;
    let mut g = db::open_global()?;
    let gtx = g
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(saved) = replay(&gtx, &repo_key, pending, &digest)? {
        return Ok(saved);
    }

    let (durable_id, durable_table): (i64, &'static str) = match pending.kind.as_str() {
        "fact" => {
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| missing_payload_field(pending_id, "key"))?;
            let value = payload
                .get("value")
                .and_then(Value::as_str)
                .ok_or_else(|| missing_payload_field(pending_id, "value"))?;
            // Optional, unenforced tag staged by `propose_fact` (issue
            // #97). Named `fact_kind` to avoid shadowing this function's
            // own `kind: &str` pending-write-kind parameter.
            let fact_kind = payload.get("kind").and_then(Value::as_str);
            let (fact_id, _) = fact::add_with_kind_in_tx(
                &gtx,
                key,
                value,
                fact_kind,
                derived_source,
                actor,
                mode,
            )?;
            (fact_id, "facts")
        }
        "decision" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .ok_or_else(|| missing_payload_field(pending_id, "title"))?;
            let decision_id = decision::add_with_decided_at_in_tx(
                &gtx,
                title,
                &pending.rationale,
                None,
                None,
                derived_source,
                actor,
                mode,
            )?;
            (decision_id, "decisions")
        }
        other => {
            return Err(MemhubError::InvalidInput(format!(
                "pending write {pending_id} has unknown kind '{other}'"
            )));
        }
    };

    gtx.execute(
        "INSERT INTO global_accept_markers
            (repo_key, pending_id, proposal_sha256, durable_table, durable_id)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![repo_key, pending_id, digest, durable_table, durable_id],
    )?;

    db::log_write(
        &gtx,
        actor,
        durable_table,
        Some(durable_id),
        "promote",
        &format!("accept pending_write:{pending_id} → global"),
    )?;
    gtx.commit()?;
    Ok((durable_id, durable_table))
}
