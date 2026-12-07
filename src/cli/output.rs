use serde_json::json;

use crate::code_index::CodeIndexStatus;
use crate::code_index::locate::LocateResponse;
use crate::commands;
use crate::commands::audit_md::{AuditMdReport, Finding, Severity};
use crate::commands::doctor::{Check, DoctorReport, Group, Status};
use crate::commands::import::ImportSummary;
use crate::commands::prune::{Report as PruneReport, Subject as PruneSubject};
use crate::commands::wrapup_policy::WrapupPolicyReport;
use crate::config::RetrievalMode;
use crate::models::{
    InitResult, NarrativeEntry, NarrativeKind, PendingWriteRecord, StatsSummary, StatusSummary,
};
use crate::retrieval::RecallResponse;

pub(crate) fn print_stats_human(s: &StatsSummary) {
    println!("memhub stats — project: {}", s.project_name);
    println!("Repo: {}", s.repo_root.display());
    println!("Window: {}", s.window_label);
    println!();
    println!("Totals");
    println!(
        "  Facts: {} ({} stale{})",
        s.facts,
        s.stale_facts,
        match s.stale_ratio {
            Some(r) => format!(", {:.0}% stale", r * 100.0),
            None => String::new(),
        }
    );
    println!("  Decisions: {}", s.decisions);
    println!("  Tasks: {} open / {} total", s.tasks_open, s.tasks_total);
    println!("  Commands: {}", s.commands);
    println!("  Commits: {}", s.commits);
    println!("  Files: {}", s.files);
    println!("  Search chunks: {}", s.chunks);
    println!("  Pending writes (open): {}", s.pending_writes_now);
    println!("  Writes logged (all time): {}", s.writes_logged_total);
    println!();
    println!("Activity ({})", s.window_label);
    println!("  Writes: {}", s.writes_in_window);
    if !s.writes_by_actor.is_empty() {
        println!("  By actor:");
        for row in &s.writes_by_actor {
            println!("    {:<24} {}", row.label, row.count);
        }
    }
    if !s.writes_by_table.is_empty() {
        println!("  By table:");
        for row in &s.writes_by_table {
            println!("    {:<24} {}", row.label, row.count);
        }
    }
    println!();
    println!("Pending writes ({})", s.window_label);
    println!("  Created: {}", s.pending_created_in_window);
    println!(
        "  Reviewed: {}{}",
        s.pending_reviewed_in_window,
        match s.review_rate {
            Some(r) => format!(" (review rate: {:.0}%)", r * 100.0),
            None => String::new(),
        }
    );
    if !s.pending_by_status.is_empty() {
        print!("  By status (all time):");
        for row in &s.pending_by_status {
            print!(" {}={}", row.label, row.count);
        }
        println!();
    }
    println!();
    if !s.top_command_kinds.is_empty() {
        println!("Top commands (by runs)");
        for c in &s.top_command_kinds {
            let conf = c
                .confidence
                .map(|v| format!("conf={:.2}", v))
                .unwrap_or_else(|| "conf=n/a".to_string());
            println!(
                "  {:<10} {}  ({}/{} runs)  {}",
                c.kind,
                conf,
                c.success_count,
                c.success_count + c.fail_count,
                c.cmdline,
            );
        }
        println!();
    }
    if !s.recent_facts.is_empty() {
        println!("Recent facts");
        for f in &s.recent_facts {
            let stamp = f.verified_at.as_deref().unwrap_or("never verified");
            let stale = if f.is_stale { " [stale]" } else { "" };
            println!("  {}  {}{}", stamp, f.key, stale);
        }
        println!();
    }
    println!(
        "Note: \"writes\" counts mutations recorded in writes_log. Read activity is not tracked in this slice; see PRD §17."
    );
}

pub(crate) fn print_stats_json(s: &StatsSummary) {
    let payload = json!({
        "project_name": s.project_name,
        "repo_root": s.repo_root.display().to_string(),
        "window": {
            "label": s.window_label,
            "days": s.window_days,
        },
        "totals": {
            "facts": s.facts,
            "stale_facts": s.stale_facts,
            "stale_ratio": s.stale_ratio,
            "decisions": s.decisions,
            "tasks_total": s.tasks_total,
            "tasks_open": s.tasks_open,
            "commands": s.commands,
            "commits": s.commits,
            "files": s.files,
            "chunks": s.chunks,
            "pending_writes_now": s.pending_writes_now,
            "writes_logged_total": s.writes_logged_total,
        },
        "activity": {
            "writes_in_window": s.writes_in_window,
            "writes_by_actor": s.writes_by_actor.iter().map(|r| json!({
                "label": r.label,
                "count": r.count,
            })).collect::<Vec<_>>(),
            "writes_by_table": s.writes_by_table.iter().map(|r| json!({
                "label": r.label,
                "count": r.count,
            })).collect::<Vec<_>>(),
        },
        "pending_writes": {
            "created_in_window": s.pending_created_in_window,
            "reviewed_in_window": s.pending_reviewed_in_window,
            "review_rate": s.review_rate,
            "by_status_all_time": s.pending_by_status.iter().map(|r| json!({
                "status": r.label,
                "count": r.count,
            })).collect::<Vec<_>>(),
        },
        "top_command_kinds": s.top_command_kinds.iter().map(|c| json!({
            "kind": c.kind,
            "cmdline": c.cmdline,
            "success_count": c.success_count,
            "fail_count": c.fail_count,
            "confidence": c.confidence,
            "last_run_at": c.last_run_at,
        })).collect::<Vec<_>>(),
        "recent_facts": s.recent_facts.iter().map(|f| json!({
            "key": f.key,
            "verified_at": f.verified_at,
            "is_stale": f.is_stale,
        })).collect::<Vec<_>>(),
        "notes": [
            "writes counts mutations recorded in writes_log; read activity is not tracked in this slice (PRD §17 read counter deferred)",
        ],
    });
    println!("{payload}");
}

pub(crate) fn pending_write_record_to_json(row: &PendingWriteRecord) -> serde_json::Value {
    json!({
        "id": row.id,
        "kind": row.kind,
        "status": row.status,
        "actor": row.actor,
        "actor_raw": row.actor_raw,
        "rationale": row.rationale,
        "payload_json": row.payload_json,
        "provenance_json": row.provenance_json,
        "created_at": row.created_at,
        "reviewed_at": row.reviewed_at,
    })
}

pub(crate) fn narrative_entry_to_json(
    kind: NarrativeKind,
    entry: &NarrativeEntry,
) -> serde_json::Value {
    json!({
        "kind": kind.as_str(),
        "id": entry.id,
        "body": entry.body,
        "actor": entry.actor,
        "actor_raw": entry.actor_raw,
        "created_at": entry.created_at,
    })
}

pub(crate) fn index_status_to_json(s: &commands::index::IndexStatusSummary) -> serde_json::Value {
    json!({
        "model": s.model,
        "mode": recall_mode_label(s.mode),
        "facts": { "total": s.facts_total, "embedded": s.facts_embedded },
        "decisions": { "total": s.decisions_total, "embedded": s.decisions_embedded },
        "tasks": { "total": s.tasks_total, "embedded": s.tasks_embedded },
        "doc_chunks": { "total": s.doc_chunks_total, "embedded": s.doc_chunks_embedded },
        "notes": { "total": s.notes_total, "embedded": s.notes_embedded },
        "arch_sections": { "total": s.arch_sections_total, "embedded": s.arch_sections_embedded },
        "total_embeddings": s.total_embeddings,
        "missing_count": s.missing_count,
        "stale_ratio": s.stale_ratio,
    })
}

pub(crate) fn print_index_status(s: &commands::index::IndexStatusSummary) {
    println!("Embedding model: {}", s.model);
    println!("Retrieval mode:  {}", recall_mode_label(s.mode));
    println!(
        "Facts:     {} embedded / {} total",
        s.facts_embedded, s.facts_total,
    );
    println!(
        "Decisions: {} embedded / {} total",
        s.decisions_embedded, s.decisions_total,
    );
    println!(
        "Tasks:     {} embedded / {} total",
        s.tasks_embedded, s.tasks_total,
    );
    println!(
        "Doc chunks:{} embedded / {} total",
        s.doc_chunks_embedded, s.doc_chunks_total,
    );
    println!(
        "Notes:     {} embedded / {} total",
        s.notes_embedded, s.notes_total,
    );
    println!(
        "Arch sections: {} embedded / {} total",
        s.arch_sections_embedded, s.arch_sections_total,
    );
    println!("Total embeddings: {}", s.total_embeddings);
    println!(
        "Missing: {} ({:.0}% of source rows lack embeddings)",
        s.missing_count,
        s.stale_ratio * 100.0,
    );
    if s.missing_count > 0 {
        println!("Run `memhub index rebuild` (or /reindex) to refresh.");
    }
}

fn recall_mode_label(mode: RetrievalMode) -> &'static str {
    match mode {
        RetrievalMode::Fts => "fts",
        RetrievalMode::Hybrid => "hybrid",
    }
}

/// `full` adds each hit's whole stored text as `body` beside the compact
/// `text` (decision 235).
pub(crate) fn recall_response_to_json(response: &RecallResponse, full: bool) -> serde_json::Value {
    let results = response
        .results
        .iter()
        .map(|hit| {
            let mut hit_json = json!({
                "rank": hit.rank,
                "source_type": hit.source_type,
                "scope": hit.scope,
                "source_id": hit.source_id,
                "title": hit.title,
                "text": crate::retrieval::hit_text(&hit.body),
                "score": hit.score,
                "fts_score": hit.fts_score,
                "vector_score": hit.vector_score,
                "stale": hit.stale,
                "superseded_by": hit.superseded_by,
                "source": hit.source,
                "created_at": hit.created_at,
                "rerank_score": hit.rerank_score,
            });
            // Issue #97: `kind` is a fact-only, optional tag. Omitted
            // entirely (not present-as-null) when absent, unlike every
            // other Option field above -- the byte-identical guarantee
            // means an untagged corpus's recall JSON must match pre-#97
            // memhub exactly, and this is the one field new enough to
            // need that care.
            if let Some(kind) = &hit.kind {
                hit_json["kind"] = json!(kind);
            }
            // Task-only, omitted for every other row type like `kind`.
            if let Some(status) = &hit.status {
                hit_json["status"] = json!(status);
            }
            if full {
                hit_json["body"] = json!(hit.body);
            }
            hit_json
        })
        .collect::<Vec<_>>();
    let warnings = response
        .warnings
        .iter()
        .map(|w| {
            json!({
                "kind": w.kind,
                "stale_count": w.stale_count,
                "total_count": w.total_count,
                "reason": w.reason,
                "fix": w.fix,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "query": response.query,
        "mode": recall_mode_label(response.mode),
        "results": results,
        "candidate_count": response.candidate_count,
        "returned_count": response.returned_count,
        "available_docs": response.available_docs,
        "warnings": warnings,
        "provenance": {
            "matcher": response.matcher,
            "elapsed_ms": response.elapsed_ms,
        },
    })
}

pub(crate) fn stored_row_to_json(row: &crate::retrieval::StoredRow) -> serde_json::Value {
    let mut value = json!({
        "source_type": row.source_type,
        "scope": row.scope,
        "source_id": row.source_id,
        "title": row.title,
        "body": row.body,
        "created_at": row.created_at,
        "stale": row.stale,
        "superseded_by": row.superseded_by,
        "source": row.source,
    });
    if let Some(status) = &row.status {
        value["status"] = json!(status);
    }
    if let Some(kind) = &row.kind {
        value["kind"] = json!(kind);
    }
    value
}

pub(crate) fn print_stored_row_human(row: &crate::retrieval::StoredRow) {
    let mut tags = String::new();
    if row.scope == "global" {
        tags.push_str(" [global]");
    }
    if let Some(status) = &row.status {
        tags.push_str(&format!(" [{status}]"));
    }
    if row.stale {
        tags.push_str(" [stale]");
    }
    if let Some(new_id) = row.superseded_by {
        tags.push_str(&format!(" [superseded by #{new_id}]"));
    }
    if let Some(kind) = &row.kind {
        tags.push_str(&format!(" [kind:{kind}]"));
    }
    println!(
        "[{}:{}] {}{tags}  {}",
        row.source_type, row.source_id, row.title, row.created_at
    );
    if !row.source.is_empty() {
        println!("source: {}", row.source);
    }
    println!();
    println!("{}", row.body);
}

/// The "ingested doc chunks" note. `explain.docs_not_searched` is the true
/// not-searched count; a non-zero `available_docs` with none unsearched means
/// the chunks were searched (default inclusion) but did not make the bundle.
/// Before archiving all ingested chunks could count; now neither count
/// includes archived chunks.
fn doc_chunks_note(response: &RecallResponse) -> Option<String> {
    if response.explain.docs_not_searched > 0 {
        Some(format!(
            "Note: {} ingested doc chunk(s) not searched — re-run with --source-type doc to include them.",
            response.explain.docs_not_searched,
        ))
    } else if response.available_docs > 0 {
        Some(format!(
            "Note: {} ingested doc chunk(s) searched but not surfaced — re-run with --source-type doc to see more.",
            response.available_docs,
        ))
    } else {
        None
    }
}

/// `full` prints each hit's whole stored text instead of its compact text.
pub(crate) fn print_recall_human(response: &RecallResponse, full: bool) {
    println!(
        "Query: {}  (mode: {}, matcher: {}, elapsed: {} ms)",
        response.query,
        recall_mode_label(response.mode),
        response.matcher,
        response.elapsed_ms,
    );
    println!(
        "Candidates: {} | Returned: {}",
        response.candidate_count, response.returned_count,
    );
    if let Some(note) = doc_chunks_note(response) {
        println!("{note}");
    }
    if response.results.is_empty() {
        println!("No matches.");
    } else {
        println!();
        for hit in &response.results {
            let stale_tag = if hit.stale { " [stale]" } else { "" };
            // Annotate (never hide) a superseded hit with its replacement
            // id — the demote-with-link surface in recall output (Wave 3 L3).
            let superseded_tag = match hit.superseded_by {
                Some(new_id) => format!(" [superseded by #{new_id}]"),
                None => String::new(),
            };
            // Only annotate global provenance; repo is the unmarked
            // default so existing output stays visually unchanged.
            let scope_tag = if hit.scope == "global" {
                " [global]"
            } else {
                ""
            };
            // Fact-only optional tag (issue #97); empty for every other
            // source type and for an untagged fact, so an untagged
            // corpus's line stays byte-identical to pre-#97 output.
            let kind_tag = match &hit.kind {
                Some(k) => format!(" [kind:{k}]"),
                None => String::new(),
            };
            let status_tag = match &hit.status {
                Some(s) => format!(" [{s}]"),
                None => String::new(),
            };
            let rerank_label = match hit.rerank_score {
                Some(r) => format!(" rerank={r:.3}"),
                None => String::new(),
            };
            let source_label = if hit.source.is_empty() {
                String::new()
            } else {
                format!(" source={}", hit.source)
            };
            println!(
                "#{rank} [{stype}:{sid}] {title}{scope}{status}{stale}{superseded}{kind}{rerank}  score={score:.3} (fts={fts:.3}, vec={vec:.3}) {date}{src}",
                rank = hit.rank,
                stype = hit.source_type,
                sid = hit.source_id,
                scope = scope_tag,
                title = hit.title,
                status = status_tag,
                stale = stale_tag,
                superseded = superseded_tag,
                kind = kind_tag,
                rerank = rerank_label,
                score = hit.score,
                fts = hit.fts_score,
                vec = hit.vector_score,
                date = hit.created_at,
                src = source_label,
            );
            let text = if full {
                hit.body.clone()
            } else {
                crate::retrieval::hit_text(&hit.body)
            };
            if !text.is_empty() {
                println!("    {text}");
            }
        }
    }
    if !response.warnings.is_empty() {
        println!();
        println!("Warnings:");
        for warn in &response.warnings {
            // The counts mean nothing for this kind, and its reason already
            // names the fix.
            if warn.kind == "global_store_skipped" {
                println!("  {}: {}", warn.kind, warn.reason);
                continue;
            }
            println!(
                "  {} ({}/{}): {} — {}",
                warn.kind, warn.stale_count, warn.total_count, warn.reason, warn.fix,
            );
        }
    }
}

/// The `--explain` block of `memhub recall` (human output only).
pub(crate) fn print_recall_explain(e: &crate::retrieval::RecallExplain) {
    let yes_no = |b: bool| if b { "yes" } else { "no" };
    println!();
    println!("Explain:");
    println!("  re-ranker ran: {}", yes_no(e.reranker_ran));
    println!("  dropped by re-ranker cutoff: {}", e.dropped_by_cutoff);
    println!("  excluded by accepted-only: {}", e.accepted_only_excluded);
    println!("  superseded rows demoted: {}", e.superseded_demoted);
    println!(
        "  not sent to the re-ranker (pool / doc cap): {}",
        e.rerank_pool_cut
    );
    println!("  cut by result limit: {}", e.result_limit_cut);
    println!(
        "  doc chunks dropped (re-ranker did not run): {}",
        e.docs_dropped_no_rerank
    );
    println!("  doc chunks not searched: {}", e.docs_not_searched);
    println!(
        "  global store not searched (repo not opted in): {}",
        yes_no(e.global_store_not_searched)
    );
}

pub(crate) fn eval_summary_to_json(summary: &commands::eval::EvalSummary) -> serde_json::Value {
    let outcomes = summary
        .outcomes
        .iter()
        .map(|o| {
            json!({
                "id": o.id,
                "query": o.query,
                "kind": match o.kind {
                    commands::eval::GoldenKind::Match => "match",
                    commands::eval::GoldenKind::Empty => "empty",
                },
                "passed": o.passed,
                "matched_rank": o.matched_rank,
                "matched_score": o.matched_score,
                "returned_count": o.returned_count,
                "failure_reason": o.failure_reason,
            })
        })
        .collect::<Vec<_>>();
    let mut value = json!({
        "golden_path": summary.golden_path.display().to_string(),
        "mode": recall_mode_label(summary.mode),
        "k": summary.k,
        "totals": {
            "queries": summary.total_queries,
            "match_queries": summary.match_queries,
            "empty_queries": summary.empty_queries,
            "match_passes": summary.match_passes,
            "match_passes_at_1": summary.match_passes_at_1,
            "empty_passes": summary.empty_passes,
            "near_queries": summary.near_queries,
            "near_passes": summary.near_passes,
            "safety_failures": summary.safety_failures,
        },
        "settings": summary.settings,
        "recall_at_k": summary.recall_at_k,
        "recall_at_1": summary.recall_at_1,
        "elapsed_ms": summary.elapsed_ms,
        // Report-only (Wave 4 R10, issue #74): median per-query latency
        // after a throwaway warm-up call, never a pass/fail gate. See
        // `EvalSummary::warm_latency_p50_ms` for why "warm".
        "warm_latency_p50_ms": summary.warm_latency_p50_ms,
        "outcomes": outcomes,
    });
    if let Some(reason) = &summary.global_store_skipped {
        value["global_store_skipped"] = json!(reason);
    }
    value
}

pub(crate) fn print_eval_summary(summary: &commands::eval::EvalSummary) {
    println!(
        "memhub eval retrieval — {} ({} queries)",
        summary.golden_path.display(),
        summary.total_queries,
    );
    println!(
        "Mode: {}  |  K: {}  |  Elapsed: {} ms  |  Warm p50: {:.1} ms",
        recall_mode_label(summary.mode),
        summary.k,
        summary.elapsed_ms,
        summary.warm_latency_p50_ms,
    );
    if let Some(reason) = &summary.global_store_skipped {
        println!("Global store skipped (scored without global rows): {reason}");
    }
    println!(
        "Recall@{k}: {passes}/{total} = {pct:.1}%",
        k = summary.k,
        passes = summary.match_passes,
        total = summary.match_queries,
        pct = summary.recall_at_k * 100.0,
    );
    println!(
        "Recall@1: {passes}/{total} = {pct:.1}%",
        passes = summary.match_passes_at_1,
        total = summary.match_queries,
        pct = summary.recall_at_1 * 100.0,
    );
    println!(
        "Settings: {}",
        format_run_settings(summary.mode, Some(&summary.settings))
    );
    if summary.empty_queries > 0 {
        println!(
            "Safety: {pass}/{total} empty-query probes returned no results{failed}",
            pass = summary.empty_passes,
            total = summary.empty_queries,
            failed = if summary.safety_failures > 0 {
                format!("  [{} FAILED]", summary.safety_failures)
            } else {
                String::new()
            },
        );
    }
    if summary.near_queries > 0 {
        println!(
            "Near-topic: {pass}/{total} near- probes returned no results (reported only, not safety failures)",
            pass = summary.near_passes,
            total = summary.near_queries,
        );
    }
    println!();
    println!("Per-query outcomes:");
    for outcome in &summary.outcomes {
        let glyph = match outcome.passed {
            true => "PASS",
            false if commands::eval::is_near_probe(&outcome.id) => "NEAR",
            false => "FAIL",
        };
        let kind = match outcome.kind {
            commands::eval::GoldenKind::Match => "match",
            commands::eval::GoldenKind::Empty => "empty",
        };
        let detail = match outcome.matched_rank {
            Some(rank) => format!(
                "rank {rank}, score {score:.3}",
                rank = rank,
                score = outcome.matched_score.unwrap_or(0.0),
            ),
            None => match outcome.kind {
                commands::eval::GoldenKind::Empty => {
                    format!("{} hit(s) returned", outcome.returned_count)
                }
                commands::eval::GoldenKind::Match => {
                    format!("{} hit(s) returned, no match", outcome.returned_count)
                }
            },
        };
        println!("  [{glyph}] {id} ({kind}) — {detail}", id = outcome.id,);
        if let Some(reason) = &outcome.failure_reason {
            println!("        {reason}");
        }
    }
}

fn format_run_settings(
    mode: RetrievalMode,
    settings: Option<&commands::eval::RunSettings>,
) -> String {
    match settings {
        // Cutoff and pool only take effect when the re-ranker runs, so omit
        // them for reranker-off runs (the --json output still records them).
        Some(s) if s.reranker => format!(
            "mode {}, reranker on, rerank cutoff {}, rerank pool {}{}, variants {}",
            recall_mode_label(s.mode),
            s.rerank_cutoff,
            s.rerank_candidate_pool,
            // Absent from runs saved before the cap was recorded.
            s.rerank_doc_cap
                .map(|cap| format!(", rerank doc cap {cap}"))
                .unwrap_or_default(),
            if s.variants { "on" } else { "off" },
        ),
        Some(s) => format!(
            "mode {}, reranker off, variants {}",
            recall_mode_label(s.mode),
            if s.variants { "on" } else { "off" }
        ),
        None => format!(
            "mode {} (other settings not recorded)",
            recall_mode_label(mode)
        ),
    }
}

pub(crate) fn eval_comparison_to_json(c: &commands::eval::Comparison) -> serde_json::Value {
    serde_json::to_value(c).expect("Comparison serializes to JSON")
}

fn comparison_header(c: &commands::eval::Comparison) -> String {
    let plural = |n: usize, one: &'static str, many: &'static str| if n == 1 { one } else { many };
    format!(
        "memhub eval compare — K {}, {} match {}, {} empty {}",
        c.k,
        c.match_queries,
        plural(c.match_queries, "query", "queries"),
        c.empty_queries,
        plural(c.empty_queries, "probe", "probes"),
    )
}

pub(crate) fn print_eval_comparison(c: &commands::eval::Comparison) {
    println!("{}", comparison_header(c));
    for (label, run) in [("A", &c.a), ("B", &c.b)] {
        println!("Run {label}: {}", run.path);
        println!("  {}", format_run_settings(run.mode, run.settings.as_ref()));
    }
    for (title, r) in [
        ("Rank-1".to_string(), &c.rank_1),
        (format!("Found@{}", c.k), &c.found_at_k),
    ] {
        println!();
        println!(
            "{title}: A {}/{}  |  B {}/{}  |  McNemar exact p = {:.6}",
            r.passes_a, c.match_queries, r.passes_b, c.match_queries, r.p_value,
        );
        println!(
            "  only A passed ({}): {}",
            r.only_a.len(),
            join_ids(&r.only_a)
        );
        println!(
            "  only B passed ({}): {}",
            r.only_b.len(),
            join_ids(&r.only_b)
        );
    }
    println!();
    if c.empty_probe_diffs.is_empty() {
        println!("Empty probes: no differences");
    } else {
        println!("Empty probes that differ:");
        for d in &c.empty_probe_diffs {
            println!(
                "  {} — run {} returned a hit",
                d.id,
                d.hit_in.to_uppercase()
            );
        }
    }
}

fn join_ids(ids: &[String]) -> String {
    if ids.is_empty() {
        "-".to_string()
    } else {
        ids.join(", ")
    }
}

pub(crate) fn locate_eval_summary_to_json(
    summary: &commands::eval::LocateEvalSummary,
) -> serde_json::Value {
    let outcomes = summary
        .outcomes
        .iter()
        .map(|o| {
            json!({
                "id": o.id,
                "query": o.query,
                "kind": match o.kind {
                    commands::eval::GoldenKind::Match => "match",
                    commands::eval::GoldenKind::Empty => "empty",
                },
                "passed": o.passed,
                "passed_at_1": o.passed_at_1,
                "matched_rank": o.matched_rank,
                "matched_score": o.matched_score,
                "matched_rerank": o.matched_rerank,
                "returned_count": o.returned_count,
                "failure_reason": o.failure_reason,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "golden_path": summary.golden_path.display().to_string(),
        "mode": recall_mode_label(summary.mode),
        "k": summary.k,
        "reranked": summary.reranked,
        "min_rerank_score": summary.min_rerank_score,
        "totals": {
            "queries": summary.total_queries,
            "match_queries": summary.match_queries,
            "empty_queries": summary.empty_queries,
            "match_passes_at_1": summary.match_passes_at_1,
            "match_passes_at_k": summary.match_passes_at_k,
            "empty_passes": summary.empty_passes,
            "safety_failures": summary.safety_failures,
        },
        "recall_at_1": summary.recall_at_1,
        "recall_at_k": summary.recall_at_k,
        "elapsed_ms": summary.elapsed_ms,
        "outcomes": outcomes,
    })
}

pub(crate) fn print_locate_eval_summary(summary: &commands::eval::LocateEvalSummary) {
    println!(
        "memhub eval locate — {} ({} queries)",
        summary.golden_path.display(),
        summary.total_queries,
    );
    let floor = match summary.min_rerank_score {
        Some(f) if summary.reranked => format!("  |  Floor: {f:.2}"),
        _ => String::new(),
    };
    println!(
        "Mode: {}{}  |  K: {}{}  |  Elapsed: {} ms",
        recall_mode_label(summary.mode),
        if summary.reranked { " +rerank" } else { "" },
        summary.k,
        floor,
        summary.elapsed_ms,
    );
    println!(
        "Recall@1: {p1}/{total} = {pct1:.1}%   Recall@{k}: {pk}/{total} = {pctk:.1}%",
        p1 = summary.match_passes_at_1,
        pk = summary.match_passes_at_k,
        total = summary.match_queries,
        k = summary.k,
        pct1 = summary.recall_at_1 * 100.0,
        pctk = summary.recall_at_k * 100.0,
    );
    if summary.empty_queries > 0 {
        println!(
            "Safety: {pass}/{total} nonsense probes returned no results{failed}",
            pass = summary.empty_passes,
            total = summary.empty_queries,
            failed = if summary.safety_failures > 0 {
                format!("  [{} leaked]", summary.safety_failures)
            } else {
                String::new()
            },
        );
    }
    println!();
    println!("Per-query outcomes:");
    for outcome in &summary.outcomes {
        let glyph = if outcome.passed { "PASS" } else { "FAIL" };
        let kind = match outcome.kind {
            commands::eval::GoldenKind::Match => "match",
            commands::eval::GoldenKind::Empty => "empty",
        };
        let detail = match outcome.matched_rank {
            Some(rank) => format!(
                "rank {rank}, score {score:.3}{rerank}",
                score = outcome.matched_score.unwrap_or(0.0),
                rerank = match outcome.matched_rerank {
                    Some(r) => format!(", rerank {r:.2}"),
                    None => String::new(),
                },
            ),
            None => match outcome.kind {
                commands::eval::GoldenKind::Empty => {
                    format!("{} hit(s) returned", outcome.returned_count)
                }
                commands::eval::GoldenKind::Match => {
                    format!("{} hit(s) returned, no match", outcome.returned_count)
                }
            },
        };
        println!("  [{glyph}] {id} ({kind}) — {detail}", id = outcome.id);
        if let Some(reason) = &outcome.failure_reason {
            println!("        {reason}");
        }
    }
}

#[cfg(feature = "metrics")]
pub(crate) fn print_metrics_status_human(s: &commands::metrics::MetricsStatus) {
    let status_label = if s.config.enabled {
        "enabled"
    } else {
        "disabled"
    };
    println!("memhub metrics — {status_label}");
    println!(
        "  session_accounting: {}",
        if s.config.session_accounting {
            "on"
        } else {
            "off"
        }
    );
    println!("  tokenizer:          {}", s.config.tokenizer);
    if (s.config.calibration_factor - 1.0).abs() < f64::EPSILON {
        println!("  calibration:        uncalibrated (run `memhub metrics calibrate`)");
    } else {
        println!(
            "  calibration:        {:.4}x (vs Anthropic count_tokens)",
            s.config.calibration_factor
        );
    }
    println!(
        "  retention:          {}",
        if s.config.retention_days == 0 {
            "keep forever".to_string()
        } else {
            format!("{} days", s.config.retention_days)
        }
    );
    let transcripts = s
        .resolved_claude_transcripts_dir
        .as_deref()
        .unwrap_or("(unresolved)");
    println!("  claude transcripts: {transcripts}");
    println!();
    println!(
        "  Recall rows:  {} ({} attributed to sessions)",
        s.recall_rows, s.attributed_rows
    );
    println!("  Sessions:     {}", s.session_rows);
    if let Some(sess) = &s.current_session {
        let id = &sess.session_id[..sess.session_id.len().min(8)];
        println!();
        println!("  Current session ({id}):");
        println!(
            "    started:      {}",
            &sess.started_at[..sess.started_at.len().min(16)]
        );
        println!("    input tokens: {}", sess.input_tokens);
        println!("    output tokens:{}", sess.output_tokens);
        println!("    cache read:   {}", sess.cache_read_tokens);
        println!("    recalls:      {}", sess.recall_calls);
    }
    if let Some(t) = &s.token_totals_7d {
        println!();
        println!("  Last 7 days:");
        println!("    input tokens:         {}", t.input);
        println!("    output tokens:        {}", t.output);
        println!("    cache read tokens:    {}", t.cache_read);
        println!("    cache creation tokens:{}", t.cache_creation);
    }
    if let Some(t) = &s.token_totals {
        println!();
        println!("  Last 30 days:");
        println!("    input tokens:         {}", t.input);
        println!("    output tokens:        {}", t.output);
        println!("    cache read tokens:    {}", t.cache_read);
        println!("    cache creation tokens:{}", t.cache_creation);
    }
    if !s.recent_sessions.is_empty() {
        println!();
        println!("  Recent sessions (newest first):");
        for sess in &s.recent_sessions {
            let ended = sess.ended_at.as_deref().unwrap_or("(open)");
            println!(
                "    {}  agent={}  {}..{}  in={} out={} cread={} ccreate={} recalls={}",
                &sess.session_id[..sess.session_id.len().min(8)],
                sess.agent,
                &sess.started_at[..sess.started_at.len().min(19)],
                &ended[..ended.len().min(19)],
                sess.input_tokens,
                sess.output_tokens,
                sess.cache_read_tokens,
                sess.cache_creation_tokens,
                sess.recall_calls,
            );
        }
    }
    if s.recalls_pruned > 0 || s.sessions_pruned > 0 {
        println!();
        println!(
            "  Pruned this pass: {} recalls, {} sessions",
            s.recalls_pruned, s.sessions_pruned
        );
    }
}

#[cfg(feature = "metrics")]
pub(crate) fn metrics_status_to_json(s: &commands::metrics::MetricsStatus) -> serde_json::Value {
    let sessions: Vec<serde_json::Value> = s
        .recent_sessions
        .iter()
        .map(|sess| {
            json!({
                "session_id": sess.session_id,
                "agent": sess.agent,
                "started_at": sess.started_at,
                "ended_at": sess.ended_at,
                "input_tokens": sess.input_tokens,
                "output_tokens": sess.output_tokens,
                "cache_read_tokens": sess.cache_read_tokens,
                "cache_creation_tokens": sess.cache_creation_tokens,
                "recall_calls": sess.recall_calls,
            })
        })
        .collect();
    json!({
        "config": {
            "enabled": s.config.enabled,
            "session_accounting": s.config.session_accounting,
            "tokenizer": s.config.tokenizer,
            "calibration_factor": s.config.calibration_factor,
            "retention_days": s.config.retention_days,
            "claude_transcripts_dir": s.config.claude_transcripts_dir,
            "codex_transcripts_dir": s.config.codex_transcripts_dir,
        },
        "resolved_claude_transcripts_dir": s.resolved_claude_transcripts_dir,
        "stats": {
            "recall_rows": s.recall_rows,
            "attributed_rows": s.attributed_rows,
            "session_rows": s.session_rows,
        },
        "current_session": s.current_session.as_ref().map(|sess| json!({
            "session_id": sess.session_id,
            "agent": sess.agent,
            "started_at": sess.started_at,
            "ended_at": sess.ended_at,
            "input_tokens": sess.input_tokens,
            "output_tokens": sess.output_tokens,
            "cache_read_tokens": sess.cache_read_tokens,
            "cache_creation_tokens": sess.cache_creation_tokens,
            "recall_calls": sess.recall_calls,
        })),
        "token_totals_7d": s.token_totals_7d.as_ref().map(|t| json!({
            "input": t.input,
            "output": t.output,
            "cache_read": t.cache_read,
            "cache_creation": t.cache_creation,
        })),
        "token_totals_30d": s.token_totals.as_ref().map(|t| json!({
            "input": t.input,
            "output": t.output,
            "cache_read": t.cache_read,
            "cache_creation": t.cache_creation,
        })),
        "recent_sessions": sessions,
        "pruned": {
            "recalls": s.recalls_pruned,
            "sessions": s.sessions_pruned,
        },
    })
}

pub(crate) fn print_init_result(result: &InitResult) {
    println!("Initialized memhub at {}", result.repo_root.display());
    println!("Database: {}", result.db_path.display());
    println!(
        "Config created: {}",
        if result.config_created { "yes" } else { "no" }
    );
    println!(
        ".memhub existed already: {}",
        if result.memhub_preexisting {
            "yes"
        } else {
            "no"
        }
    );
    println!(
        ".gitignore updated: {}",
        if result.gitignore_updated {
            "yes"
        } else {
            "no"
        }
    );
    if result.migrations_applied.is_empty() {
        println!("Migrations applied: none");
    } else {
        println!(
            "Migrations applied: {}",
            result.migrations_applied.join(", ")
        );
    }
}

/// Shared by `import` and `init --from-backup` (both funnel through
/// `commands::import::run`). `retained_doc_chunks` is only ever nonzero
/// when importing into a target that already had docs ingested (tracker
/// X2) — a fresh `init --from-backup` target is always 0, but the hint
/// still needs to fire there so a fresh machine is told docs are not
/// carried, not just silently left with none.
pub(crate) fn print_retained_docs_hint(retained_doc_chunks: usize) {
    if retained_doc_chunks > 0 {
        println!(
            "  retained doc chunks: {retained_doc_chunks} (pre-existing ingested docs on this \
             target were left untouched — import neither carries nor wipes docs; re-run \
             `memhub doc add` to refresh them)"
        );
    } else {
        println!(
            "  docs: not carried by import — ingested reference docs are excluded from the \
             export/import format; re-run `memhub doc add <path>` to re-ingest them here"
        );
    }
}

/// Loud, non-blocking warning (issue #148 / audit C3): nonzero means the
/// target's pre-existing `writes_log` audit trail was destroyed by this
/// import's wipe. `writes_log` isn't counted by the no-`--force` emptiness
/// guard (a docs-only target must still pass it, decisions 86/90), so this
/// is the only place that loss ever surfaces -- printed unconditionally,
/// forced or not, since forcing doesn't make the loss less real.
pub(crate) fn print_overwritten_writes_log_warning(overwritten: usize) {
    if overwritten > 0 {
        let plural = if overwritten == 1 { "entry" } else { "entries" };
        println!(
            "WARNING: {overwritten} pre-existing writes_log {plural} on this target were \
             overwritten by this import — its audit trail from before this import is gone."
        );
    }
}

/// Tracker X2: the export/import format is deliberately narrow (decisions
/// 86/90 and friends) — printed after every successful `import` and
/// `init --from-backup` so a fresh machine knows what it still needs to
/// set up rather than discovering the gaps one command at a time.
///
/// Every bullet must name a subcommand that actually exists in the running
/// binary (issue: onboarding surfaces must not offer hibernated toggles) —
/// the metrics bullet is gated behind the `metrics` feature so a default
/// build never tells a user to run `memhub metrics enable` when `metrics`
/// isn't even a recognized subcommand.
pub(crate) fn not_carried_checklist_lines() -> Vec<String> {
    let mut lines = vec![
        "  - Ingested reference docs: re-add via `memhub doc add <path>`".to_string(),
        "  - Machine-global memory store (~/.memhub/global.sqlite): opt in via `memhub global enable`".to_string(),
    ];
    if cfg!(feature = "metrics") {
        lines.push(
            "  - Metrics collection: enable via `memhub metrics enable` ([metrics] in .memhub/config.toml)".to_string(),
        );
    }
    lines.push(
        "  - Drive sync: enable via `memhub sync enable` ([sync] in .memhub/config.toml)"
            .to_string(),
    );
    lines.push("  - Code index: run `memhub code index` to build it here".to_string());
    lines
}

pub(crate) fn print_not_carried_checklist() {
    println!();
    println!("Not carried by export/import — set these up on this machine if needed:");
    for line in not_carried_checklist_lines() {
        println!("{line}");
    }
}

pub(crate) fn init_result_to_json(result: &InitResult) -> serde_json::Value {
    json!({
        "repo_root": result.repo_root.display().to_string(),
        "db_path": result.db_path.display().to_string(),
        "config_created": result.config_created,
        "gitignore_updated": result.gitignore_updated,
        "memhub_preexisting": result.memhub_preexisting,
        "migrations_applied": result.migrations_applied,
    })
}

pub(crate) fn import_summary_to_json(summary: &ImportSummary) -> serde_json::Value {
    json!({
        "source": summary.source.display().to_string(),
        "target_root": summary.target_root.display().to_string(),
        "forced": summary.forced,
        "facts": summary.facts,
        "decisions": summary.decisions,
        "tasks": summary.tasks,
        "commands": summary.commands,
        "pending_writes": summary.pending_writes,
        "writes_log": summary.writes_log,
        "session_notes": summary.session_notes,
        "project_state": summary.project_state,
        "project_arch": summary.project_arch,
        "retained_doc_chunks": summary.retained_doc_chunks,
        "overwritten_writes_log": summary.overwritten_writes_log,
        // null in an fts-mode target (no embeddings written).
        "embedded": summary.embedded,
    })
}

pub(crate) fn status_summary_to_json(
    s: &StatusSummary,
    prune_review_count: usize,
) -> serde_json::Value {
    json!({
        "project_name": s.project_name,
        "repo_root": s.repo_root.display().to_string(),
        "db_path": s.db_path.display().to_string(),
        "config_path": s.config_path.display().to_string(),
        "schema_version": s.schema_version,
        "facts": s.facts,
        "stale_facts": s.stale_facts,
        "decisions": s.decisions,
        "tasks_open": s.tasks_open,
        "tasks_total": s.tasks_total,
        "commands": s.commands,
        "commits": s.commits,
        "files": s.files,
        "chunks": s.chunks,
        "pending_writes": s.pending_writes,
        "writes_logged": s.writes_logged,
        "deny_patterns": s.deny_patterns,
        "prune_review_count": prune_review_count,
        // Compatibility key; the old queue itself is now an alias of prune scan.
        "stale_queue": prune_review_count,
    })
}

/// Subsystem-state checks (issue #22) as a JSON array, same per-check
/// shape as `doctor --json`'s own `checks` array (via the shared
/// `check_to_json`) — a superset-compatible addition alongside
/// `status_summary_to_json`'s existing keys, not a replacement.
pub(crate) fn status_checks_to_json(checks: &[Check]) -> serde_json::Value {
    json!(checks.iter().map(check_to_json).collect::<Vec<_>>())
}

/// Human-readable subsystem-state lines for `status` (issue #22).
/// Unlike `print_doctor_report_human`, `Skipped` checks are omitted
/// entirely rather than shown with a `·` glyph — `status` is the quick
/// overview, so a not-applicable/disabled subsystem (sync/metrics
/// disabled, embeddings n/a in fts mode, ...) says nothing rather than
/// spraying placeholder lines. Nothing is printed at all if every check
/// is skipped.
pub(crate) fn print_status_checks_human(checks: &[Check]) {
    let visible: Vec<&Check> = checks
        .iter()
        .filter(|c| c.status != Status::Skipped)
        .collect();
    if visible.is_empty() {
        return;
    }

    println!();
    println!("Subsystems:");
    for c in visible {
        println!("  {} {}: {}", status_glyph(c.status), c.id, c.message);
        if let Some(detail) = &c.detail {
            println!("      {detail}");
        }
    }
}

pub(crate) fn locate_response_to_json(response: &LocateResponse) -> serde_json::Value {
    let results = response
        .results
        .iter()
        .map(|hit| {
            json!({
                "rank": hit.rank,
                "path": hit.path,
                "start_line": hit.start_line,
                "end_line": hit.end_line,
                "symbol": hit.symbol,
                "kind": hit.kind,
                "score": hit.score,
                "fts_score": hit.fts_score,
                "vector_score": hit.vector_score,
                "rerank_score": hit.rerank_score,
                "snippet": hit.snippet,
                "content": {
                    "algorithm": "sha256",
                    "snippet_sha256": hit.content.snippet_sha256,
                    "indexed_chunk_sha256": hit.content.indexed_chunk_sha256,
                    "indexed_file_sha256": hit.content.indexed_file_sha256,
                    "worktree_file_sha256": hit.content.worktree_file_sha256,
                    "verification": match hit.content.verification {
                        crate::code_index::locate::LocateContentVerification::IndexedOnly =>
                            "indexed_only",
                        crate::code_index::locate::LocateContentVerification::WorktreeFileHash =>
                            "worktree_file_hash",
                    },
                },
            })
        })
        .collect::<Vec<_>>();
    json!({
        "query": response.query,
        "mode": recall_mode_label(response.mode),
        "results": results,
        "candidate_count": response.candidate_count,
        "returned_count": response.returned_count,
        "reranked": response.reranked,
        "files_total": response.files_total,
        "chunks_total": response.chunks_total,
        "head": response.head,
        "index": {
            "db_path": response.index_path,
            "indexed_head": response.head,
            "freshness": {
                "basis": match response.freshness_basis {
                    crate::code_index::locate::LocateFreshnessBasis::MetadataWithHashOnChange =>
                        "metadata_with_hash_on_change",
                    crate::code_index::locate::LocateFreshnessBasis::IndexedCacheOnly =>
                        "indexed_cache_only",
                },
                "atomic_tree_snapshot": response.atomic_tree_snapshot,
                "refresh_skipped_files": response.refresh_skipped_files,
                "incomplete": response.refresh_skipped_files > 0
                    || response.omissions.total() > 0,
                "omitted_hits": {
                    "total": response.omissions.total(),
                    "unreadable": response.omissions.unreadable,
                    "changed_since_index": response.omissions.changed_since_index,
                    "escaped_root": response.omissions.escaped_root,
                    "index_mismatch": response.omissions.index_mismatch,
                },
            },
        },
        "corrupt_embeddings": response.corrupt_embeddings,
        "elapsed_ms": response.elapsed_ms,
    })
}

pub(crate) fn print_locate(response: &LocateResponse) {
    println!(
        "locate \"{}\" — mode: {}{} ({} files, {} chunks indexed)",
        response.query,
        recall_mode_label(response.mode),
        if response.reranked { " +rerank" } else { "" },
        response.files_total,
        response.chunks_total,
    );
    if response.corrupt_embeddings > 0 {
        println!(
            "Note: {} corrupt-length embedding(s) in scope were skipped — re-run `memhub code index --rebuild` to refresh.",
            response.corrupt_embeddings,
        );
    }
    if response.refresh_skipped_files > 0 || response.omissions.total() > 0 {
        println!(
            "Note: result is incomplete ({} refresh-skipped file(s), {} omitted hit(s)); the lookup is not an atomic tree snapshot.",
            response.refresh_skipped_files,
            response.omissions.total(),
        );
    }
    if response.results.is_empty() {
        println!("  no matches.");
        return;
    }
    for hit in &response.results {
        let symbol = hit.symbol.as_deref().unwrap_or("—");
        println!(
            "{:>2}. {}:{}-{}  [{} {}]  score {:.3}{}",
            hit.rank,
            hit.path,
            hit.start_line,
            hit.end_line,
            hit.kind,
            symbol,
            hit.score,
            match hit.rerank_score {
                Some(s) => format!("  rerank {s:.2}"),
                None => String::new(),
            },
        );
        for line in hit.snippet.lines() {
            println!("      {line}");
        }
    }
    println!(
        "({} of {} candidates, {} ms)",
        response.returned_count, response.candidate_count, response.elapsed_ms
    );
}

pub(crate) fn code_status_to_json(status: &CodeIndexStatus) -> serde_json::Value {
    json!({
        "db_path": status.db_path,
        "exists": status.exists,
        "schema_version": status.schema_version,
        "mode": recall_mode_label(status.mode),
        "files_total": status.files_total,
        "chunks_total": status.chunks_total,
        "embeddings_total": status.embeddings_total,
        "last_head": status.last_head,
        "current_head": status.current_head,
        "head_stale": status.head_stale(),
    })
}

pub(crate) fn print_code_status(status: &CodeIndexStatus) {
    println!("Code index: {}", status.db_path.display());
    if !status.exists {
        println!("  not built yet — run `memhub code index` or `memhub locate <query>`.");
        return;
    }
    println!(
        "  schema version: {}",
        status
            .schema_version
            .map(|v| v.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    );
    println!("  mode:           {}", recall_mode_label(status.mode));
    println!("  files:          {}", status.files_total);
    println!("  chunks:         {}", status.chunks_total);
    println!("  embeddings:     {}", status.embeddings_total);
    println!(
        "  indexed HEAD:   {}",
        status.last_head.as_deref().unwrap_or("(none)")
    );
    println!(
        "  current HEAD:   {}",
        status.current_head.as_deref().unwrap_or("(none)")
    );
    if status.head_stale() {
        println!("  staleness:      HEAD moved since last index — run `memhub code index`.");
    } else {
        println!("  staleness:      up to date with HEAD");
    }
}

pub(crate) fn doctor_report_to_json(r: &DoctorReport) -> serde_json::Value {
    json!({
        "project": r.project,
        "overall": r.overall.as_str(),
        "exit_code": r.exit_code,
        "counts": {
            "ok": r.counts.ok,
            "warn": r.counts.warn,
            "error": r.counts.error,
            "skipped": r.counts.skipped,
        },
        "checks": r.checks.iter().map(check_to_json).collect::<Vec<_>>(),
    })
}

fn check_to_json(c: &Check) -> serde_json::Value {
    let mut v = json!({
        "id": c.id,
        "group": c.group.as_str(),
        "status": c.status.as_str(),
        "message": c.message,
    });
    if let Some(detail) = &c.detail {
        v["detail"] = json!(detail);
    }
    v
}

fn status_glyph(status: Status) -> &'static str {
    match status {
        Status::Ok => "\u{2714}",      // ✔
        Status::Warn => "\u{26A0}",    // ⚠
        Status::Error => "\u{2716}",   // ✖
        Status::Skipped => "\u{00B7}", // ·
    }
}

const DOCTOR_GROUP_ORDER: &[Group] = &[
    Group::Project,
    Group::Config,
    Group::Integrity,
    Group::RetrievalMetrics,
    Group::Integrations,
];

fn group_heading(group: Group) -> &'static str {
    match group {
        Group::Project => "Project",
        Group::Config => "Config",
        Group::Integrity => "Integrity",
        Group::RetrievalMetrics => "Retrieval / Metrics",
        Group::Integrations => "Integrations",
    }
}

pub(crate) fn print_doctor_report_human(r: &DoctorReport) {
    println!("memhub doctor — project: {}", r.project);
    println!();

    for &group in DOCTOR_GROUP_ORDER {
        let in_group: Vec<&Check> = r.checks.iter().filter(|c| c.group == group).collect();
        if in_group.is_empty() {
            continue;
        }
        println!("{}", group_heading(group));
        for c in in_group {
            println!("  {} {}: {}", status_glyph(c.status), c.id, c.message);
            if let Some(detail) = &c.detail {
                println!("      {detail}");
            }
        }
        println!();
    }

    println!(
        "Summary: {} ok · {} warn · {} error → exit {}",
        r.counts.ok, r.counts.warn, r.counts.error, r.exit_code
    );
}

/// `{"audit_md": {...}}` — the wrapped noun-keyed shape (Q29), matching
/// `doctor`'s own `{"doctor": {...}}` sibling. `count` is redundant with
/// `findings.len()` but is included as a cheap convenience for scripts
/// that only want to check "any findings?" without counting the array.
pub(crate) fn audit_md_report_to_json(r: &AuditMdReport) -> serde_json::Value {
    json!({
        "exit_code": r.exit_code,
        "count": r.findings.len(),
        "findings": r.findings.iter().map(finding_to_json).collect::<Vec<_>>(),
    })
}

fn finding_to_json(f: &Finding) -> serde_json::Value {
    let mut v = json!({
        "id": f.id,
        "severity": f.severity.as_str(),
        "message": f.message,
    });
    if let Some(detail) = &f.detail {
        v["detail"] = json!(detail);
    }
    v
}

fn severity_glyph(severity: Severity) -> &'static str {
    match severity {
        Severity::Warn => "\u{26A0}",  // ⚠
        Severity::Error => "\u{2716}", // ✖
    }
}

pub(crate) fn print_audit_md_report_human(r: &AuditMdReport) {
    println!("memhub audit md");
    println!();

    if r.findings.is_empty() {
        println!("No findings.");
        return;
    }

    for f in &r.findings {
        println!(
            "  {} {} [{}]: {}",
            severity_glyph(f.severity),
            f.id,
            f.severity.as_str(),
            f.message
        );
        if let Some(detail) = &f.detail {
            println!("      {detail}");
        }
    }
    println!();
    println!(
        "Summary: {} finding(s) → exit {}",
        r.findings.len(),
        r.exit_code
    );
}

pub(crate) fn print_prune_report(r: &PruneReport, as_json: bool, envelope: &str) {
    if as_json {
        println!("{}", json!({ envelope: r }));
        return;
    }

    println!("Prune review: {} candidate(s)", r.total);
    if let Some(warning) = &r.backup_warning {
        println!("  {}", warning.escape_debug());
    }
    if let Some(warning) = &r.similarity_warning {
        println!("  {}", warning.escape_debug());
    }
    for (&category, count) in r.counts.iter().filter(|(_, count)| count.total != 0) {
        println!(
            "\n{} ({}, {} more)",
            category.heading(),
            count.total,
            count.overflow
        );
        for item in r.items.iter().filter(|i| i.category == category) {
            println!("  {}: {}", item.id, item.reason.escape_debug());
            for subject in &item.subjects {
                match subject {
                    PruneSubject::Fact { id, key } => println!("    fact #{id}: {key:?}"),
                    PruneSubject::Task { id, title } => println!("    task #{id}: {title:?}"),
                    PruneSubject::Document { id, path } => println!("    document #{id}: {path:?}"),
                    PruneSubject::Decision { id, title } => {
                        println!("    decision #{id}: {title:?}")
                    }
                    PruneSubject::ArchitectureSection { id, heading } => {
                        println!("    arch_section #{id} heading context (derived): {heading:?}");
                    }
                    PruneSubject::DocumentChunk {
                        id,
                        document_id,
                        path,
                        title,
                        heading,
                    } => {
                        println!(
                            "    doc_chunk #{id} (document #{document_id}, title {title:?}): {path:?}; heading context (derived): {heading:?}"
                        );
                    }
                    PruneSubject::BackupFiles { directory, files } => {
                        println!("    {directory:?}:");
                        for file in files {
                            println!("      {file:?}");
                        }
                    }
                }
            }
            if let Some(excerpts) = &item.excerpts {
                for (label, source) in excerpts.labeled() {
                    println!(
                        "    {label} ({} #{}, recorded {}):",
                        source.source_type,
                        source.source_id,
                        source
                            .recorded_at
                            .as_deref()
                            .unwrap_or("unknown")
                            .escape_debug(),
                    );
                    if let Some(why) = source.original_wording_unavailable {
                        println!("      Original wording unavailable: {why}");
                    }
                    let field = match source.source_type {
                        "fact" => "Stored value",
                        "decision" => "Stored rationale",
                        "task" => "Stored title",
                        "arch_section" => "Stored indexed section",
                        _ => "Stored chunk",
                    };
                    print_prune_text(field, &source.text);
                    if let Some(summary) = &source.summary {
                        print_prune_text("Stored summary", summary);
                    }
                    if let Some(notes) = &source.notes {
                        print_prune_text("Stored notes", notes);
                    }
                    if let Some(arch) = &source.architecture_source {
                        println!(
                            "    Architecture #{} full source (matched stored section ordinal {}, zero-based):",
                            arch.architecture_id, arch.section_ordinal
                        );
                        if arch.text == source.text {
                            println!("      (same as matched text above)");
                        } else {
                            for line in arch.text.split('\n') {
                                println!("      {}", line.escape_debug());
                            }
                        }
                    }
                }
            }
            for action in &item.actions {
                // Keep multiline/control-character arguments reviewable via exact JSON argv.
                let command = if action
                    .command
                    .iter()
                    .any(|arg| arg.chars().any(char::is_control))
                {
                    format!("argv {}", json!(action.command))
                } else {
                    render_prune_command(&action.command)
                };
                println!("    {}: {command}", action.action);
            }
        }
    }
}

fn print_prune_text(field: &str, text: &str) {
    println!("      {field}:");
    // No clipping: version qualifiers can occur anywhere in a stored field.
    for line in text.split('\n') {
        println!("      {}", line.escape_debug());
    }
}

/// A reporting failure must not turn an already committed write into failure.
#[derive(serde::Serialize)]
pub(crate) struct CorrectionOutput {
    #[serde(flatten)]
    report: Option<PruneReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub(crate) fn post_change_correction(
    start: &std::path::Path,
    source_type: &str,
    id: i64,
) -> CorrectionOutput {
    match commands::prune::correction_sweep(start, source_type, id) {
        Ok(report) => CorrectionOutput {
            report: Some(report),
            error: None,
        },
        Err(error) => CorrectionOutput {
            report: None,
            error: Some(error.to_string()),
        },
    }
}

pub(crate) fn print_correction_report(output: &CorrectionOutput) {
    println!("Correction sweep (report only; change already committed)");
    if let Some(report) = &output.report {
        print_prune_report(report, false, "correction_sweep");
    }
    if let Some(error) = &output.error {
        println!("  Correction sweep unavailable: {}", error.escape_debug());
    }
}

fn render_prune_command(argv: &[String]) -> String {
    let command = argv
        .iter()
        .map(|arg| quote_prune_arg(arg))
        .collect::<Vec<_>>()
        .join(" ");
    #[cfg(windows)]
    if argv.iter().any(|arg| needs_legacy_native_quotes(arg)) {
        // Only the enclosing script block uses legacy native argv conversion.
        // 5.1 always does so; PowerShell 7 otherwise preserves the extra quotes.
        return format!("& {{ $PSNativeCommandArgumentPassing = 'Legacy'; {command} }}");
    }
    command
}

#[cfg(windows)]
fn needs_legacy_native_quotes(arg: &str) -> bool {
    arg.is_empty()
        || arg.contains('"')
        || arg.eq_ignore_ascii_case("--%")
        || (arg.ends_with('\\') && arg.chars().any(char::is_whitespace))
}

#[cfg(windows)]
fn quote_legacy_native_arg(arg: &str) -> String {
    // Encode one Windows native argv element before quoting the result for
    // PowerShell's parser. Double runs of slashes before quotes or the end.
    let mut encoded = String::from("\"");
    let mut slashes = 0;
    for c in arg.chars() {
        if c == '\\' {
            slashes += 1;
        } else {
            let count = if c == '"' { slashes * 2 + 1 } else { slashes };
            encoded.extend(std::iter::repeat_n('\\', count));
            encoded.push(c);
            slashes = 0;
        }
    }
    encoded.extend(std::iter::repeat_n('\\', slashes * 2));
    encoded.push('"');
    encoded
}

fn quote_prune_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_=./:".contains(&b))
    {
        return arg.into();
    }
    #[cfg(windows)]
    let escaped = {
        let native = if needs_legacy_native_quotes(arg) {
            quote_legacy_native_arg(arg)
        } else {
            arg.into()
        };
        let mut escaped = String::new();
        for c in native.chars() {
            if matches!(c, '\'' | '‘' | '’' | '‚' | '‛') {
                escaped.push(c);
            }
            escaped.push(c);
        }
        escaped
    };
    #[cfg(not(windows))]
    let escaped = arg.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// `{"wrapup_policy": {...}}` — the wrapped noun-keyed shape (Q29),
/// matching `doctor`/`audit_md`/`review_stale`'s own siblings.
/// `verbosity` serializes via `WrapUpVerbosity`'s `rename_all =
/// "lowercase"` derive, so this stays byte-identical to `.as_str()`.
pub(crate) fn wrapup_policy_report_to_json(r: &WrapupPolicyReport) -> serde_json::Value {
    json!({
        "verbosity": r.verbosity.as_str(),
        "instructions": r.instructions,
    })
}

pub(crate) fn print_wrapup_policy_human(r: &WrapupPolicyReport) {
    println!("Level: {}", r.verbosity.as_str());
    println!();
    print!("{}", r.instructions);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retrieval::RecallHit;

    fn settings(mode: RetrievalMode, reranker: bool) -> commands::eval::RunSettings {
        commands::eval::RunSettings {
            mode,
            reranker,
            rerank_cutoff: 0.5,
            rerank_candidate_pool: 20,
            rerank_doc_cap: Some(5),
            variants: false,
        }
    }

    #[test]
    fn run_settings_line_shows_cutoff_and_pool_only_when_reranker_on() {
        let on = format_run_settings(
            RetrievalMode::Hybrid,
            Some(&settings(RetrievalMode::Hybrid, true)),
        );
        assert!(on.contains("reranker on"), "{on}");
        assert!(on.contains("rerank cutoff 0.5"), "{on}");
        assert!(on.contains("rerank pool 20"), "{on}");
        assert!(on.contains("rerank doc cap 5"), "{on}");
        for mode in [RetrievalMode::Hybrid, RetrievalMode::Fts] {
            let off = format_run_settings(mode, Some(&settings(mode, false)));
            assert!(off.contains("reranker off"), "{off}");
            assert!(!off.contains("cutoff") && !off.contains("pool"), "{off}");
        }
    }

    #[test]
    fn comparison_header_singularizes_counts_of_one() {
        let run = || commands::eval::RunInfo {
            path: "x.json".to_string(),
            mode: RetrievalMode::Fts,
            settings: None,
        };
        let header = |m, e| {
            comparison_header(&commands::eval::Comparison {
                k: 3,
                a: run(),
                b: run(),
                match_queries: m,
                empty_queries: e,
                rank_1: Default::default(),
                found_at_k: Default::default(),
                empty_probe_diffs: vec![],
            })
        };
        assert!(header(1, 1).ends_with("1 match query, 1 empty probe"));
        assert!(header(0, 2).ends_with("0 match queries, 2 empty probes"));
        assert!(header(5, 11).ends_with("5 match queries, 11 empty probes"));
    }

    /// Issue #237: session notes' counts appear in `index status --json`
    /// alongside the other source types.
    #[test]
    fn index_status_json_reports_notes_counts() {
        let s = commands::index::IndexStatusSummary {
            model: "m".to_string(),
            mode: RetrievalMode::Fts,
            facts_total: 0,
            facts_embedded: 0,
            decisions_total: 0,
            decisions_embedded: 0,
            tasks_total: 0,
            tasks_embedded: 0,
            doc_chunks_total: 0,
            doc_chunks_embedded: 0,
            notes_total: 4,
            notes_embedded: 3,
            arch_sections_total: 0,
            arch_sections_embedded: 0,
            total_embeddings: 0,
            missing_count: 1,
            lacking_count: 1,
            stale_ratio: 0.0,
        };
        let v = index_status_to_json(&s);
        assert_eq!(v["notes"]["total"], 4);
        assert_eq!(v["notes"]["embedded"], 3);
    }

    fn untagged_hit() -> RecallHit {
        RecallHit {
            rank: 1,
            source_type: "fact".to_string(),
            scope: "repo".to_string(),
            source_id: 1,
            title: "build-command".to_string(),
            body: "cargo build".to_string(),
            score: 0.5,
            fts_score: 0.5,
            vector_score: 0.0,
            stale: false,
            superseded_by: None,
            status: None,
            source: "user".to_string(),
            created_at: "2026-01-01".to_string(),
            rerank_score: None,
            kind: None,
        }
    }

    fn response_with(hit: RecallHit) -> RecallResponse {
        RecallResponse {
            query: "q".to_string(),
            mode: RetrievalMode::Fts,
            results: vec![hit],
            candidate_count: 1,
            returned_count: 1,
            warnings: Vec::new(),
            matcher: "recall:fts".to_string(),
            elapsed_ms: 0,
            available_docs: 0,
            explain: Default::default(),
        }
    }

    #[test]
    fn doc_chunks_note_distinguishes_not_searched_from_not_surfaced() {
        let mut response = response_with(untagged_hit());
        assert_eq!(doc_chunks_note(&response), None);

        // Docs out of scope: nothing was searched.
        response.available_docs = 3;
        response.explain.docs_not_searched = 3;
        let note = doc_chunks_note(&response).expect("note");
        assert!(
            note.contains("3 ingested doc chunk(s) not searched"),
            "{note}"
        );
        assert!(note.contains("--source-type doc"), "{note}");

        // Docs in the default bundle: searched, just not surfaced.
        response.explain.docs_not_searched = 0;
        let note = doc_chunks_note(&response).expect("note");
        assert!(!note.contains("not searched"), "{note}");
        assert!(note.contains("searched but not surfaced"), "{note}");
    }

    // Issue #97 byte-identical guarantee, snapshot-style (in the spirit of
    // the L6/R11 no-op proofs): an untagged fact's recall JSON must be
    // pinned exactly to the shape recall produced before `kind` existed --
    // the key is omitted entirely, not present-as-null like every other
    // Option field on this hit (e.g. `superseded_by`, `rerank_score`).
    #[test]
    fn recall_json_omits_kind_key_when_absent() {
        let response = response_with(untagged_hit());
        let json = recall_response_to_json(&response, false);
        let hit_json = &json["results"][0];

        assert!(
            hit_json.get("kind").is_none(),
            "untagged fact must omit the \"kind\" key entirely, got: {hit_json}"
        );
        let expected = json!({
            "rank": 1,
            "source_type": "fact",
            "scope": "repo",
            "source_id": 1,
            "title": "build-command",
            "text": "cargo build",
            "score": 0.5,
            "fts_score": 0.5,
            "vector_score": 0.0,
            "stale": false,
            "superseded_by": null,
            "source": "user",
            "created_at": "2026-01-01",
            "rerank_score": null,
        });
        assert_eq!(
            hit_json, &expected,
            "untagged hit JSON must be byte-identical to pre-#97 shape"
        );
    }

    #[test]
    fn recall_json_carries_compact_text_status_and_body_only_when_full() {
        let mut hit = untagged_hit();
        hit.source_type = "task".to_string();
        hit.status = Some("open".to_string());
        hit.body = "x".repeat(400);
        let compact = recall_response_to_json(&response_with(hit.clone()), false);
        let compact = &compact["results"][0];
        assert_eq!(compact["status"], "open");
        let text = compact["text"].as_str().expect("text");
        assert_eq!(text.chars().count(), crate::retrieval::HIT_TEXT_MAX_CHARS);
        assert!(text.ends_with('…'), "{text}");
        assert!(compact.get("body").is_none(), "{compact}");
        assert!(compact.get("low_confidence").is_none(), "{compact}");

        let full = recall_response_to_json(&response_with(hit.clone()), true);
        assert_eq!(full["results"][0]["body"], hit.body);
    }

    #[test]
    fn recall_json_includes_kind_key_when_present() {
        let mut hit = untagged_hit();
        hit.kind = Some("gotcha".to_string());
        let response = response_with(hit);

        let json = recall_response_to_json(&response, false);
        assert_eq!(json["results"][0]["kind"], "gotcha");
    }

    // A default build has no `Metrics` subcommand at all (it's gated
    // `#[cfg(feature = "metrics")]` in `cli::args`), so the not-carried
    // checklist printed after `import` / `init --from-backup` must never
    // instruct a default build to run `memhub metrics enable`. This test
    // runs under `cargo test --lib` (default features, no `metrics`), so
    // the `cfg!(feature = "metrics")` branch below always takes the "off"
    // path here -- it fails if the metrics bullet is ever re-added
    // unconditionally.
    #[test]
    fn not_carried_checklist_never_names_a_hibernated_metrics_command_in_default_build() {
        let lines = not_carried_checklist_lines();
        let names_metrics_enable = lines.iter().any(|l| l.contains("memhub metrics enable"));

        if cfg!(feature = "metrics") {
            assert!(
                names_metrics_enable,
                "a `metrics`-feature build should still tell the user how to \
                 enable metrics, since the subcommand exists in this binary"
            );
        } else {
            assert!(
                !names_metrics_enable,
                "default-build not-carried checklist must not instruct \
                 `memhub metrics enable` -- that subcommand doesn't exist \
                 in a default build. Got: {lines:?}"
            );
        }
    }
}
